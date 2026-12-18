//! Public ltfsctl against private Unix and loopback TCP sockets. No FDB or device access.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

fn run(phases: &[&str]) {
    let dir = std::env::temp_dir().join(format!("ie-cli-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let socket = dir.join("gateway");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let id = Uuid::new_v4().to_string();
    let args = vec![
        "tape",
        "move",
        "T001L8",
        "-l",
        "LIB",
        "-L",
        "homeslot",
        "--handoff-generation",
        &id,
        "--request",
        "checkpoint.json",
    ];

    let mut child = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .current_dir(&dir)
        .args([
            "-e",
            &format!("unix:{}", socket.display()),
            "--management-domain",
            &Uuid::new_v4().to_string(),
        ])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut requests = 0;
    let mut operation = Value::Null;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        if requests >= phases.len() {
            requests += 1;
            let _ = child.kill();
            break;
        }
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(
            line.starts_with(if requests == 0 { "POST " } else { "GET " }),
            "{line}"
        );
        let mut len = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                len = n.trim().parse().unwrap();
            }
        }
        if requests == 0 {
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            operation = serde_json::from_slice::<Value>(&body).unwrap()["request_id"].clone();
        }
        let phase = phases[requests];
        let wrong = phase == "wrong";
        let changed = phase == "changed";
        let logical = if changed { Some(Uuid::new_v4()) } else { None };
        let body = json!({"operation":operation,"source":101,"target":(!matches!(phase,"waiting_resource"|"expired"|"claim_ended"|"cancelled")).then_some(1001),"physical_library":if wrong {"OTHER"} else {"LIB"},
            "logical_library":logical,"barcode":if phase=="label" {"OTHER1L8"} else {"T001L8"},
            "deposit_generation":if phase=="generation" {Uuid::new_v4().to_string()} else {id.clone()},
            "reason":if phases[requests]=="refused" {"device_rejected"} else {""},"execution":{"phase":if wrong || changed || matches!(phase,"label"|"generation") {"succeeded"} else {phase}}})
        .to_string();
        let status = if requests == 0 { 202 } else { 200 };
        write!(
            stream,
            "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        requests += 1;
    }
    let output = child.wait_with_output().unwrap();
    let saved = dir.join("checkpoint.json").exists();
    std::fs::remove_dir_all(dir).unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(requests, phases.len(), "{err}");
    assert_eq!(
        output.status.success(),
        phases.last() == Some(&"succeeded"),
        "{err}"
    );
    if let Some(phase) = phases.last() {
        assert!(saved);
        if *phase == "refused" {
            assert!(err.contains("未成功，已结清"), "{err}");
        }
        if matches!(*phase, "wrong" | "changed" | "label" | "generation") {
            assert!(err.contains("回执"), "{err}");
            return;
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap()["execution"]["phase"],
            *phase,
            "{err}"
        );
    }
}

#[test]
fn polling_survives_a_stalled_first_gateway() {
    check_polling(false);
}

#[test]
fn slow_healthy_gateways_can_use_a_full_polling_round() {
    check_polling(true);
}

fn check_polling(slow: bool) {
    use std::net::TcpListener;
    for single in [true, false] {
        let dir = std::env::temp_dir().join(format!("ie-poll-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let bind = || {
            let socket = TcpListener::bind("127.0.0.1:0").unwrap();
            socket.set_nonblocking(true).unwrap();
            socket
        };
        let first = bind();
        let second = bind();
        let domain = Uuid::new_v4();
        let generation = Uuid::new_v4();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ltfsctl"));
        cmd.current_dir(&dir).args([
            "-e",
            &first.local_addr().unwrap().to_string(),
            "-e",
            &second.local_addr().unwrap().to_string(),
            "--management-domain",
            &domain.to_string(),
            "tape",
            "move",
            "T001L8",
            "-l",
            "LIB",
            "-L",
            "homeslot",
            "--request",
            "checkpoint.json",
        ]);
        if single {
            cmd.args(["--handoff-generation", &generation.to_string()]);
        }
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut held = Vec::new();
        let mut served = 0;
        let mut operation = Value::Null;
        let mut batch = json!({"batch_id":format!("batch-{}",Uuid::new_v4()),"source_proofs":{"T001L8":Uuid::new_v4()},
            "items":[{"item_id":Uuid::new_v4(),"barcode":"T001L8","state":"prepared","scope":{"library_serial":"LIB"},"source":101,"target":1001}]});
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                break;
            }
            let (mut stream, healthy) = if let Ok((stream, _)) = first.accept() {
                (stream, false)
            } else if let Ok((stream, _)) = second.accept() {
                (stream, true)
            } else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let get = line.starts_with("GET ");
            let prepare = line.contains("/move-batches/prepare");
            let mut len = 0;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            if get && !healthy && !slow {
                held.push(stream);
                continue;
            }
            if get {
                served += 1;
                if slow {
                    std::thread::sleep(Duration::from_secs(2));
                }
            } else {
                assert!(!healthy);
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).unwrap();
                operation = serde_json::from_slice::<Value>(&bytes).unwrap()["request_id"].clone();
            }
            let body=if single{
                json!({"operation":operation,"source":101,"target":1001,"physical_library":"LIB","logical_library":null,"barcode":"T001L8",
                    "deposit_generation":generation,"execution":{"phase":if get {"succeeded"}else{"locking"}}})
            } else {
                batch["request_id"]=operation.clone();
                if !prepare {
                    batch["status"]=json!(if get {"succeeded"} else {"in_progress"});
                    batch["items"][0]["state"]=json!(if get {"succeeded"}else{"waiting_resource"});
                }
                batch.clone()
            }.to_string();
            let status = if get || prepare { 200 } else { 202 };
            write!(
                stream,
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        let out = child.wait_with_output().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(
            out.status.success(),
            "single={single} {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!((held.len(), served), (usize::from(!slow), 1));
    }
}

#[test]
fn terminal_return_receipts_stop_post_and_poll() {
    for phase in ["cancelled", "expired", "claim_ended", "refused"] {
        run(&[phase]);
        run(&["waiting_resource", phase]);
    }
}

#[test]
fn scoped_batch_queries_and_cancellations_never_contact_gateway() {
    let dir = std::env::temp_dir().join(format!("scope-cli-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let socket = dir.join("gateway");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    for action in ["show", "cancel"] {
        for selected in [true, false] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_ltfsctl"));
            command.args([
                "-e",
                &format!("unix:{}", socket.display()),
                "--management-domain",
                &Uuid::new_v4().to_string(),
                "task",
                action,
                &format!("batch-{}", Uuid::new_v4()),
                "-l",
                "LIB",
            ]);
            if selected {
                command.args(["--item", &Uuid::new_v4().to_string()]);
            }
            let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while child.try_wait().unwrap().is_none() {
                if listener.accept().is_ok() || Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("批次 {action} 未在本地拒绝 -l");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("批次任务不接受 -l"));
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reject_wrong_return_on_submission_and_poll() {
    for mismatch in ["wrong", "label", "generation"] {
        run(&[mismatch]);
        run(&["locking", mismatch]);
    }
    run(&["locking", "succeeded"]);
    run(&["locking", "changed"]);
    run(&["waiting_resource", "changed"]);
}

#[test]
fn shared_commands_reject_pool_before_domain_discovery() {
    let dir = std::env::temp_dir().join(format!("ie-pool-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    for command in ["intake", "pickup", "deposit", "inspect-remove"] {
        for flag in ["-p", "--pool"] {
            let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .current_dir(&dir)
                .args([
                    "-e",
                    &format!("unix:{}/missing", dir.display()),
                    "tape",
                    command,
                    flag,
                    &Uuid::new_v4().to_string(),
                    "--request",
                    "checkpoint.json",
                ])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && err.contains("--pool"),
                "{command} {flag} {err}"
            );
            assert!(!dir.join("checkpoint.json").exists());
        }
    }
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn repeated_shared_targets_fail_before_discovery_or_checkpoint() {
    let dir = std::env::temp_dir().join(format!("ie-targets-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let id = Uuid::new_v4().to_string();
    for cmd in ["move", "intake", "pickup", "deposit", "inspect-remove"] {
        for (first, second, name) in [
            (
                "--library=LIB".to_string(),
                "-lOTHER".to_string(),
                "--library",
            ),
            (
                format!("--pool={id}"),
                format!("-p{}", Uuid::new_v4()),
                "--pool",
            ),
            (
                format!("--management-domain={id}"),
                format!("--management-domain={}", Uuid::new_v4()),
                "--management-domain",
            ),
        ] {
            let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .current_dir(&dir)
                .args([
                    "-e",
                    "unix:/missing",
                    &first,
                    "tape",
                    cmd,
                    &second,
                    "--request",
                    "original.json",
                ])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                !out.status.success() && err.contains(name) && err.contains("一次"),
                "{cmd} {name} {err}"
            );
            assert!(!dir.join("original.json").exists());
        }
    }
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn cancel_verifies_return_and_deposit_before_reporting_success() {
    let dir = std::env::temp_dir().join(format!("cancel-ie-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let socket = dir.join("gateway");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let domain = Uuid::new_v4();
    let request = Uuid::new_v4();
    let generation = Uuid::new_v4();
    let logical = Uuid::new_v4();
    let file = dir.join("original.json");
    for kind in ["return", "prepared", "intake", "physical-return"] {
        let mut original = json!({"domain":domain,"serial":"LIB","logical":logical,"request":request,"barcode":"T001L8"});
        match kind {
            "return" | "physical-return" => {
                original["generation"] = json!(generation);
                if kind == "physical-return" {
                    original["logical"] = Value::Null;
                }
            }
            "prepared" => {
                original = json!({"physical_library":"LIB","logical_library":logical,"management_domain":domain,
                "request_id":request,"barcode":"T001L8","deposit_generation":generation,"source":101,"source_proofs":{"T001L8":Uuid::new_v4()}})
            }
            _ => original["deposit_generation"] = json!(generation),
        }
        std::fs::write(&file, original.to_string()).unwrap();
        for field in [
            "physical_library",
            "barcode",
            "deposit_generation",
            "logical_library",
            "phase",
            "target",
            "missing_target",
            "valid",
        ] {
            let mut reply = json!({"physical_library":"LIB","logical_library":logical,"operation":request,
                "barcode":"T001L8","deposit_generation":generation,"source":101,"target":null,"execution":{"phase":"cancelled"}});
            if kind == "physical-return" {
                reply["logical_library"] = Value::Null;
            }
            let mut waiting = reply.clone();
            waiting["execution"]["phase"] = json!("waiting_resource");
            match field {
                "valid" => (),
                "target" => reply[field] = json!(1002),
                "missing_target" => {
                    reply.as_object_mut().unwrap().remove("target");
                }
                "phase" => reply["execution"]["phase"] = json!("waiting_resource"),
                "logical_library" if kind == "physical-return" => reply[field] = json!("bad"),
                _ => reply[field] = json!(Uuid::new_v4()),
            };
            let mut child = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .current_dir(&dir)
                .args([
                    "-e",
                    &format!("unix:{}", socket.display()),
                    "--management-domain",
                    &domain.to_string(),
                    "tape",
                    "intake",
                    "--cancel",
                    "--request",
                    "original.json",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let mut calls = 0;
            let until = Instant::now() + Duration::from_secs(4);
            while child.try_wait().unwrap().is_none() {
                if let Ok((mut stream, _)) = listener.accept() {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = BufReader::new(&stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let expected = match calls {
                        0 => format!("GET /libraries/LIB/admin/ie-intakes/{request}?"),
                        1 => format!("POST /libraries/LIB/admin/ie-intakes/{request}/cancel?"),
                        _ => panic!("unexpected request {line}"),
                    };
                    assert!(line.starts_with(&expected), "{line}");
                    loop {
                        line.clear();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let body = if calls == 0 {
                        waiting.to_string()
                    } else {
                        let mut body = [0; 2];
                        reader.read_exact(&mut body).unwrap();
                        assert_eq!(&body, b"{}");
                        reply.to_string()
                    };
                    calls += 1;
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(5));
            }
            let out = child.wait_with_output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(calls, 2, "{kind} {field} {err}");
            assert_eq!(
                out.status.success(),
                field == "valid",
                "{kind} {field} {err}"
            );
            if field != "valid" {
                assert!(err.contains("回执") && out.stdout.is_empty(), "{err}");
            }
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                original.to_string()
            );
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}
