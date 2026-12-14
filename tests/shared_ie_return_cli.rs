//! Public ltfsctl against a private Unix socket. No FDB or device access.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixListener,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

fn run(pool_at: Option<usize>, phases: &[&str]) {
    let dir = std::env::temp_dir().join(format!("ie-cli-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let socket = dir.join("gateway");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let id = Uuid::new_v4().to_string();
    let mut args = vec![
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
    if let Some(pos) = pool_at {
        args.splice(pos..pos, ["--pool", &id]);
    }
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
        let body =
            json!({"operation":operation,"execution":{"phase":phases[requests]}}).to_string();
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
    assert!(!output.status.success());
    if let Some(phase) = phases.last() {
        assert!(saved);
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap()["execution"]["phase"],
            *phase,
            "{err}"
        );
    } else {
        assert!(!saved && err.contains("--pool"), "{err}");
    }
}

#[test]
fn pool_conflicts_before_any_checkpoint_or_request() {
    for pos in [0, 1, 2] {
        run(Some(pos), &[]);
    }
}

#[test]
fn terminal_return_receipts_stop_post_and_poll() {
    for phase in ["cancelled", "expired", "claim_ended"] {
        run(None, &[phase]);
        run(None, &["waiting_resource", phase]);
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
