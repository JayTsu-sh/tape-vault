//! Loopback only. Never contact the configured gateway or any device.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
    time::Duration,
};
use uuid::Uuid;

fn run(
    args: &[&str],
    domain: Uuid,
    checkpoint: &std::path::Path,
) -> (String, Value, std::process::Output) {
    run_with_gateway(args, domain, checkpoint, Gateway::Return("expired"))
}

enum Gateway<'a> {
    Return(&'static str),
    WaitingReturn {
        original: &'a Value,
        expect_cancel: bool,
    },
}

fn run_with_gateway(
    args: &[&str],
    domain: Uuid,
    checkpoint: &std::path::Path,
    gateway: Gateway<'_>,
) -> (String, Value, std::process::Output) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = server.local_addr().unwrap();
    let (phase, claim, expect_cancel) = match gateway {
        Gateway::Return(phase) => (phase, None, false),
        Gateway::WaitingReturn {
            original,
            expect_cancel,
        } => {
            let claim = json!({
                "operation": original["request"], "deposit_generation": original["generation"],
                "physical_library": original["serial"], "logical_library": original["logical"],
                "barcode": original["barcode"], "pool": original["pool"],
                "source": 101, "target": null, "execution": {"phase": "waiting_resource"}
            });
            ("waiting_resource", Some(claim), expect_cancel)
        }
    };
    // 保留监听直到 CLI 退出，检查查询后是否还有取消连接排队。
    let pending = (claim.is_some() && !expect_cancel).then(|| server.try_clone().unwrap());
    let responder = std::thread::spawn(move || {
        server.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        let accept = || loop {
            if let Ok((socket, _)) = server.accept() {
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                break socket;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        };
        if let Some(receipt) = &claim {
            let mut socket = accept();
            let mut stream = BufReader::new(&socket);
            let mut line = String::new();
            stream.read_line(&mut line).unwrap();
            assert!(line.starts_with(&format!(
                "GET /libraries/MOCK01/admin/ie-intakes/{}?",
                receipt["operation"].as_str().unwrap()
            )));
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let body = receipt.to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            if !expect_cancel {
                return (String::new(), Value::Null);
            }
        }
        let mut socket = accept();
        let mut stream = BufReader::new(&socket);
        let mut line = String::new();
        stream.read_line(&mut line).unwrap();
        let mut len = 0;
        loop {
            let mut header = String::new();
            assert_ne!(stream.read_line(&mut header).unwrap(), 0);
            if header == "\r\n" {
                break;
            }
            if let Some(n) = header.to_lowercase().strip_prefix("content-length:") {
                len = n.trim().parse().unwrap()
            }
        }
        let mut body = vec![0; len];
        stream.read_exact(&mut body).unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        let (status, reply) = if line.contains("/return?") {
            (
                202,
                json!({"operation":request["request_id"],"pool":request["pool"],"execution":{"phase":phase},"barcode":"T001","source":101,"target":(phase=="refused").then_some(1),"physical_library":"MOCK01","logical_library":null,"deposit_generation":request["handoff_generation"]}),
            )
        } else if line.contains("/cancel?") {
            let mut result = claim.unwrap();
            result["execution"]["phase"] = json!("cancelled");
            (200, result)
        } else if line.contains("/move-batches/recover") {
            // Older gateways match /{batch_id} and reject POST with 405.
            (405, json!({}))
        } else {
            (409, json!({"error":"original_binding_missing"}))
        };
        let body = reply.to_string();
        write!(
            socket,
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        (line, request)
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &endpoint.to_string(),
            "--management-domain",
            &domain.to_string(),
            "-l",
            "MOCK01",
            "tape",
        ])
        .args(args)
        .arg("--request")
        .arg(checkpoint)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("CLI did not terminate after the original receipt");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.success(),
        expect_cancel,
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (line, request) = responder.join().unwrap();
    if let Some(listener) = pending {
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    (line, request, out)
}

#[test]
fn return_preserves_pool_and_stops_on_expired() {
    let domain = Uuid::new_v4();
    let pool = Uuid::new_v4();
    let generation = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    let (_, request, out) = run(
        &[
            "move",
            "T001",
            "-L",
            "homeslot",
            "--handoff-generation",
            &generation.to_string(),
            "--pool",
            &pool.to_string(),
        ],
        domain,
        &path,
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let refused = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "--management-domain",
            &domain.to_string(),
            "-l",
            "MOCK01",
            "tape",
            "move",
            "T001",
            "-L",
            "homeslot",
            "--handoff-generation",
            &generation.to_string(),
            "--pool",
            &Uuid::new_v4().to_string(),
            "--request",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8(refused.stderr)
            .unwrap()
            .contains("原请求参数")
    );
    let (_, replay, _) = run(
        &[
            "move",
            "-L",
            "homeslot",
            "--handoff-generation",
            &generation.to_string(),
        ],
        domain,
        &path,
    );
    assert_eq!(replay, request);
    std::fs::remove_file(path).unwrap();
    assert_eq!(request["pool"], json!(pool));
    assert_eq!(saved["pool"], json!(pool));
    assert!(String::from_utf8(out.stderr).unwrap().contains("过期"));
}

#[test]
fn unbound_draft_recovers_only_the_original_proof() {
    let domain = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    for (command, route, body) in [
        (
            "move",
            "/admin/move-batches/recover",
            json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001"],"library":"MOCK01","location":"ieslot","pool":null}),
        ),
        (
            "intake",
            "/admin/ie-intakes/recover",
            json!({"domain":domain,"request":Uuid::new_v4(),"barcode":"T001","library":"MOCK01","physical_library":null,"deposit_generation":null}),
        ),
    ] {
        std::fs::write(&path, body.to_string()).unwrap();
        let (line, _, out) = run(&[command], domain, &path);
        let saved = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(line, format!("POST {route} HTTP/1.1\r\n"));
        assert_eq!(saved, body.to_string());
        assert!(
            String::from_utf8(out.stderr)
                .unwrap()
                .contains("先核实原请求状态和现场介质")
        );
    }
}

#[test]
fn legacy_parent_and_child_are_both_bound() {
    let domain = Uuid::new_v4();
    let child = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    let (_, body, _) = run(
        &[
            "move",
            "T001",
            "-L",
            "ieslot",
            "--logical-library",
            &child.to_string(),
        ],
        domain,
        &path,
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(body["library"], format!("MOCK01/{child}"));
    assert_eq!(saved["library"], body["library"]);
}

#[test]
fn cancel_waiting_return_uses_the_original_checkpoint() {
    let domain = Uuid::new_v4();
    let operation = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    let original = json!({"domain":domain, "serial":"MOCK01","logical":null,
        "request":operation,"barcode":"T001","pool":Uuid::new_v4(),"generation":Uuid::new_v4()});
    let cancel = |checkpoint: &Value, expect_cancel| {
        let saved = checkpoint.to_string();
        std::fs::write(&path, &saved).unwrap();
        let result = run_with_gateway(
            &["intake", "--cancel"],
            domain,
            &path,
            Gateway::WaitingReturn {
                original: &original,
                expect_cancel,
            },
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        result
    };
    let mut tampered = original.clone();
    tampered["pool"] = json!(Uuid::new_v4());
    let (_, _, out) = cancel(&tampered, false);
    assert!(String::from_utf8_lossy(&out.stderr).contains("原收回请求与等待认领不符，未发送取消"));

    let (line, body, _) = cancel(&original, true);
    assert_eq!(
        line,
        format!(
            "POST /libraries/MOCK01/admin/ie-intakes/{operation}/cancel?management_domain={domain} HTTP/1.1\r\n"
        )
    );
    assert_eq!(body, json!({}));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn conflicting_targets_and_unsupported_pool_fail_before_discovery() {
    let path = std::env::temp_dir().join(Uuid::new_v4().to_string());
    for (verb, option, value, expected) in [
        ("intake", "--library", "B", "--library"),
        ("deposit", "-l", "B", "--library"),
        ("move", "-p", "B", "--pool"),
        ("intake", "-p", "B", "--pool"),
        ("deposit", "-p", "B", "--pool"),
        ("pickup", "-p", "B", "--pool"),
        ("inspect-remove", "-p", "B", "--pool"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ltfsctl"));
        cmd.env_remove("TAPE_RS_MANAGEMENT_DOMAIN").args([
            "-e",
            &format!("unix:{}", path.display()),
            "-lA",
        ]);
        if verb == "move" {
            cmd.arg("--pool=A");
        }
        let out = cmd
            .args(["tape", verb, option, value, "--request"])
            .arg(&path)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(expected),
            "{verb} {option}: {err}"
        );
        assert!(!path.exists());
    }
}

#[test]
fn batch_actions_do_not_ignore_library_or_duplicate_domains() {
    for verb in ["show", "cancel"] {
        for (option, value, expected) in [
            ("--library", "MOCK01", "--library"),
            (
                "--management-domain",
                "1c8da5b5-2740-4895-82fa-148bd9f3d853",
                "--management-domain",
            ),
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args([
                    "-e",
                    "invalid",
                    "--management-domain",
                    &Uuid::new_v4().to_string(),
                    "task",
                    verb,
                    &format!("batch-{}", Uuid::new_v4()),
                    option,
                    value,
                ])
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(expected),
                "{output:?}"
            );
        }
    }
}

#[test]
fn full_escaped_move_batch_recovers_the_original_draft() {
    let domain = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    let barcodes: Vec<String> = (0..32)
        .map(|i| {
            format!("{}{:05b}", "\\".repeat(59), i)
                .replace('0', "\\")
                .replace('1', "\"")
        })
        .collect();
    let mut args = vec!["move", "-L", "homeslot"];
    args.extend(barcodes.iter().map(String::as_str));
    let (line, original, _) = run(&args, domain, &path);
    assert_eq!(line, "POST /admin/move-batches/prepare HTTP/1.1\r\n");
    assert_eq!(original["barcodes"], json!(barcodes));
    let saved = std::fs::read(&path).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), original);
    let (line, recovered, _) = run(&["move"], domain, &path);
    assert_eq!(line, "POST /admin/move-batches/recover HTTP/1.1\r\n");
    assert_eq!(recovered, original);
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn over_limit_move_does_not_publish_an_unusable_draft() {
    let domain = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "--management-domain",
            &domain.to_string(),
            "tape",
            "move",
            "-L",
            "homeslot",
            "--request",
        ])
        .arg(&path)
        .args((0..33).map(|i| format!("{}{i:02}", "\\".repeat(62))))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!path.exists());
}

#[test]
fn prepared_replay_requires_parent_sync_before_contacting_gateway() {
    use std::os::unix::fs::PermissionsExt;
    let domain = Uuid::new_v4();
    let id = Uuid::new_v4();
    let dir = std::env::temp_dir().join(domain.to_string());
    std::fs::create_dir(&dir).unwrap();
    // Lookup succeeds, opening the directory for sync fails unless DAC is bypassed.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    if std::fs::File::open(&dir).is_ok() {
        std::fs::remove_dir(dir).unwrap();
        eprintln!("当前身份可绕过目录权限，跳过同步失败注入");
        return;
    }
    let path = dir.join("prepared.json");
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let generation = Uuid::new_v4().to_string();
    for (action, extra, checkpoint) in [
        (
            "deposit",
            &[][..],
            json!({"version":1,"domain":domain,"serial":"MOCK01","request":id,"export":null}),
        ),
        (
            "move",
            &[
                "T001",
                "-L",
                "homeslot",
                "--handoff-generation",
                generation.as_str(),
            ][..],
            json!({"domain":domain,"serial":"MOCK01","request":id,"generation":generation,"barcode":"T001"}),
        ),
        (
            "move",
            &[][..],
            json!({"request":{"management_domain":domain,"request_id":id,
            "barcodes":["T001"],"location":"ieslot","library":"MOCK01"},
            "receipt":{"request_id":id,"batch_id":format!("batch-{id}"),
            "items":[{"item_id":Uuid::new_v4(),"barcode":"T001","state":"prepared","scope":{"library_serial":"MOCK01"},"source":1001}],
            "source_proofs":{"T001":Uuid::new_v4()}}}),
        ),
        (
            "intake",
            &[][..],
            json!({"physical_library":"MOCK01","management_domain":domain,
            "request_id":id,"barcode":"T001","deposit_generation":Uuid::new_v4(),
            "source":101,"source_proofs":{"T001":Uuid::new_v4()}}),
        ),
    ] {
        std::fs::write(&path, checkpoint.to_string()).unwrap();
        assert!(std::fs::File::open(&path).is_ok());
        let mut child = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args([
                "-e",
                &server.local_addr().unwrap().to_string(),
                "--management-domain",
                &domain.to_string(),
                "-l",
                "MOCK01",
                "tape",
                action,
            ])
            .args(extra)
            .arg("--request")
            .arg(&path)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if server.accept().is_ok() || std::time::Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{action} contacted gateway or timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = child.wait_with_output().unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && error.contains("同步"), "{error}");
        assert!(server.accept().is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            checkpoint.to_string()
        );
    }
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn refused_return_does_not_claim_command_was_never_sent() {
    let domain = Uuid::new_v4();
    let path = std::env::temp_dir().join(format!("{domain}.json"));
    let (_, _, out) = run_with_gateway(
        &[
            "move",
            "T001",
            "-L",
            "homeslot",
            "--handoff-generation",
            &Uuid::new_v4().to_string(),
        ],
        domain,
        &path,
        Gateway::Return("refused"),
    );
    std::fs::remove_file(path).unwrap();
    let error = String::from_utf8(out.stderr).unwrap();
    assert!(
        error.contains("结清") && !error.contains("未发令"),
        "{error}"
    );
}

#[test]
fn native_commands_ignore_invalid_gateway_domain_environment() {
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .env("TAPE_RS_MANAGEMENT_DOMAIN", "invalid")
        .args(["-e", "127.0.0.1:0", "-p", "unused", "library", "list"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("不接受 --pool")
    );
}
