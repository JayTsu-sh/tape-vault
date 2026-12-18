//! Loopback HTTP CLI 契约测试：验证 `ltfsctl library onboard` 与 `ltfsctl library onboard-status`。
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tape_rs::client::fdb::PreparedLibraryOnboard;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    body: String,
}

fn serve_sequence(
    responses: Vec<(u16, String)>,
) -> (
    String,
    Arc<Mutex<Vec<CapturedRequest>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let log = captured.clone();
    let handle = std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((k, v)) = header.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut req_body = vec![0u8; content_length];
            if content_length > 0 {
                reader.read_exact(&mut req_body).unwrap();
            }
            log.lock().unwrap().push(CapturedRequest {
                method,
                path,
                body: String::from_utf8_lossy(&req_body).into_owned(),
            });
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (address, captured, handle)
}

fn serve_echo_onboard(
    responses: Vec<(u16, &'static str, Option<&'static str>)>,
) -> (
    String,
    Arc<Mutex<Vec<CapturedRequest>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let log = captured.clone();
    let handle = std::thread::spawn(move || {
        for (status, phase, reason) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("").to_owned();
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((k, v)) = header.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut req_body = vec![0u8; content_length];
            if content_length > 0 {
                reader.read_exact(&mut req_body).unwrap();
            }
            let body_str = String::from_utf8_lossy(&req_body).into_owned();
            log.lock().unwrap().push(CapturedRequest {
                method: method.clone(),
                path: path.clone(),
                body: body_str.clone(),
            });

            let op = path.rsplit('/').next().unwrap_or("");
            let req_json: Value = serde_json::from_str(&body_str).unwrap_or(json!({}));
            let mut reply = json!({
                "operation": op,
                "changer_serial": req_json["changer_serial"],
                "namespace": req_json["namespace"],
                "drive_serials": ["DR-1", "DR-2"],
                "phase": phase,
                "updated_at_millis": 1_700_000_000_000u64,
            });
            if let Some(name) = req_json.get("name").filter(|v| !v.is_null()) {
                reply["name"] = name.clone();
            }
            if let Some(port) = req_json.get("changer_target_port").filter(|v| !v.is_null()) {
                reply["changer_target_port"] = port.clone();
                reply["requested_changer_target_port"] = port.clone();
            }
            if let Some(reason) = reason {
                reply["reason"] = json!(reason);
            }
            let reply_str = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_str}",
                reply_str.len()
            )
            .unwrap();
        }
    });
    (address, captured, handle)
}

#[test]
fn cli_library_onboard_persists_request_before_put_and_supports_idempotent_retry() {
    let dir = std::env::temp_dir().join(format!("ltfsctl-onboard-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let req_path = dir.join("onboard.json");

    // 1. Initial submit -> 202 Accepted (onboarding), persists request file first
    // 2. Retry with --request alone -> 200 OK (online) using identical operation & namespace UUIDs
    let (addr, captured, server) =
        serve_echo_onboard(vec![(202, "onboarding", None), (200, "online", None)]);

    let out1 = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard",
            "CH-100",
            "--name",
            "Primary Vault",
            "--changer-target-port",
            "500507630F001234",
            "--request",
            req_path.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(req_path.is_file());
    assert_eq!(
        fs::metadata(&req_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved = PreparedLibraryOnboard::load(&req_path).unwrap();
    assert_eq!(saved.changer_serial(), "CH-100");
    assert_eq!(saved.name(), Some("Primary Vault"));
    assert_eq!(saved.changer_target_port(), Some("0x500507630f001234"));

    let json1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(json1["operation"], saved.operation().to_string());
    assert_eq!(json1["namespace"], saved.namespace().to_string());
    assert_eq!(json1["phase"], "onboarding");

    // Attempting to submit a new request to the same existing file path must fail without overwriting
    let overwrite = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard",
            "CH-OTHER",
            "--request",
            req_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!overwrite.status.success(), "已存在请求文件不得被覆盖");
    assert_eq!(
        PreparedLibraryOnboard::load(&req_path).unwrap(),
        saved,
        "原请求文件内容必须保持不变"
    );

    // Retry with --request alone -> sends exact same operation UUID & payload
    let out2 = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard",
            "--request",
            req_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout2.contains("CH-100"), "{stdout2}");
    assert!(stdout2.contains("online"), "{stdout2}");
    assert!(stdout2.contains("DR-1,DR-2"), "{stdout2}");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "PUT");
    assert_eq!(
        reqs[0].path,
        format!("/admin/libraries/onboard/{}", saved.operation())
    );
    assert_eq!(reqs[1].method, "PUT");
    assert_eq!(reqs[1].path, reqs[0].path);
    assert_eq!(reqs[1].body, reqs[0].body);

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn onboard_creates_and_uses_the_default_request_directory() {
    let root = std::env::temp_dir().join(format!("ltfsctl-onboard-state-{}", Uuid::new_v4()));
    let (addr, captured, server) = serve_echo_onboard(vec![(202, "onboarding", None)]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .env("XDG_STATE_HOME", &root)
        .args(["-e", &addr, "library", "onboard", "CH-STATE"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    let files: Vec<_> = fs::read_dir(root.join("tape-rs/management"))
        .unwrap()
        .collect();
    assert_eq!(files.len(), 1);
    let path = files.into_iter().next().unwrap().unwrap().path();
    let saved = PreparedLibraryOnboard::load(&path).unwrap();
    assert!(
        captured.lock().unwrap()[0]
            .path
            .ends_with(&saved.operation().to_string())
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cli_library_onboard_rejects_conflicting_and_invalid_arguments_without_network() {
    let dir = std::env::temp_dir().join(format!("ltfsctl-onboard-args-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let req_path = dir.join("saved.json");
    let saved = PreparedLibraryOnboard::new("CH-100", Some("Vault".into()), None).unwrap();
    saved.save_new(&req_path).unwrap();

    // Missing both changer_serial and --request
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", "127.0.0.1:1", "library", "onboard"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // Resume with --request while trying to override --name
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "library",
            "onboard",
            "--request",
            req_path.to_str().unwrap(),
            "--name",
            "Override",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("覆盖"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Resume with --request while trying to override --changer-target-port
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "library",
            "onboard",
            "--request",
            req_path.to_str().unwrap(),
            "--changer-target-port",
            "0x500507630f001111",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // Invalid changer_target_port rejected before writing request file
    let bad_req = dir.join("should-not-exist.json");
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "library",
            "onboard",
            "CH-100",
            "--changer-target-port",
            "not-a-wwpn",
            "--request",
            bad_req.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!bad_req.exists(), "非法参数不得写入请求文件");

    // onboard-status with neither UUID nor --request
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", "127.0.0.1:1", "library", "onboard-status"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // onboard-status with both UUID and --request
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "library",
            "onboard-status",
            &saved.operation().to_string(),
            "--request",
            req_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // onboard-status with nil UUID
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "library",
            "onboard-status",
            &Uuid::nil().to_string(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_library_onboard_handles_4xx_and_preserves_request_file() {
    let dir = std::env::temp_dir().join(format!("ltfsctl-onboard-4xx-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let req_path = dir.join("onboard-412.json");

    let (addr, _captured, server) = serve_sequence(vec![(
        412,
        json!({
            "error": "preflight_failed",
            "detail": "驱动器 DR-1 存在外部持久预留（PR）占用",
            "blocking_reasons": [{
                "code": "pr_occupied",
                "message": "驱动器 DR-1 存在外部持久预留（PR）占用",
                "device_serial": "DR-1"
            }]
        })
        .to_string(),
    )]);

    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard",
            "CH-PR",
            "--request",
            req_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(!out.status.success(), "HTTP 412 必须让 CLI 返回失败");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("412") || stderr.contains("preflight_failed"),
        "{stderr}"
    );
    assert!(req_path.is_file(), "请求文件在发送前已落盘");

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cli_library_onboard_status_displays_progress_blocked_reason_online_receipt_and_json() {
    let dir = std::env::temp_dir().join(format!("ltfsctl-onboard-status-{}", Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let req_path = dir.join("req.json");
    let saved = PreparedLibraryOnboard::new("CH-200", Some("TapeLab".into()), None).unwrap();
    saved.save_new(&req_path).unwrap();

    let blocked_receipt = json!({
        "operation": saved.operation().to_string(),
        "changer_serial": "CH-200",
        "namespace": saved.namespace().to_string(),
        "name": "TapeLab",
        "drive_serials": ["DR-A"],
        "phase": "blocked",
        "reason": "等待 Raft 提交新带库配置超时",
        "updated_at_millis": 1_700_000_001_000u64,
    })
    .to_string();

    let online_receipt = json!({
        "operation": saved.operation().to_string(),
        "changer_serial": "CH-200",
        "namespace": saved.namespace().to_string(),
        "name": "TapeLab",
        "drive_serials": ["DR-A"],
        "phase": "online",
        "updated_at_millis": 1_700_000_002_000u64,
    })
    .to_string();

    let (addr, captured, server) = serve_sequence(vec![
        (200, blocked_receipt),
        (200, online_receipt),
        (
            404,
            r#"{"error":"onboard_not_found","detail":"纳管操作记录不存在"}"#.into(),
        ),
    ]);

    // 1. Readable output via --request showing blocked reason
    let out1 = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard-status",
            "--request",
            req_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(stdout1.contains("CH-200"), "{stdout1}");
    assert!(stdout1.contains("blocked"), "{stdout1}");
    assert!(
        stdout1.contains("等待 Raft 提交新带库配置超时"),
        "{stdout1}"
    );
    assert!(stdout1.contains("DR-A"), "{stdout1}");

    // 2. Pretty JSON output via operation UUID showing online receipt
    let out2 = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard-status",
            &saved.operation().to_string(),
            "--jsonpp",
        ])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(parsed["phase"], "online");
    assert_eq!(parsed["changer_serial"], "CH-200");

    // 3. 404 Not Found fails with non-zero exit
    let out3 = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &addr,
            "library",
            "onboard-status",
            &saved.operation().to_string(),
        ])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(!out3.status.success(), "HTTP 404 必须返回失败");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    for r in reqs.iter() {
        assert_eq!(r.method, "GET");
        assert_eq!(
            r.path,
            format!("/admin/libraries/onboard/{}", saved.operation())
        );
    }

    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn onboard_status_skips_a_generic_not_found_and_preserves_unknown_result() {
    let operation = Uuid::new_v4().to_string();
    let (metadata, first_log, first) = serve_sequence(vec![(404, "not found".into())]);
    let body = json!({
        "operation": operation,
        "changer_serial": "CH-FAILOVER",
        "namespace": Uuid::new_v4().to_string(),
        "drive_serials": ["D1"],
        "phase": "online",
        "updated_at_millis": 1,
    });
    let (owner, owner_log, second) = serve_sequence(vec![(200, body.to_string())]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &metadata,
            "-e",
            &owner,
            "library",
            "onboard-status",
            &operation,
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        body
    );
    let path = format!("/admin/libraries/onboard/{operation}");
    assert_eq!(first_log.lock().unwrap()[0].path, path);
    assert_eq!(owner_log.lock().unwrap()[0].path, path);

    let (metadata, _, server) = serve_sequence(vec![(404, r#"{"error":"not_found"}"#.into())]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &metadata, "library", "onboard-status", &operation])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("操作结果尚未确认"));
}

#[test]
fn cli_rejects_removed_fdb_init_and_native_barrier_subcommands() {
    for argv in [
        &[
            "-e",
            "127.0.0.1:1",
            "--library",
            "CH-1",
            "fdb",
            "init",
            "--cluster-file",
            "/tmp/fdb.cluster",
            "--namespace",
            "00000000-0000-0000-0000-000000000001",
        ][..],
        &[
            "-e",
            "127.0.0.1:1",
            "--library",
            "CH-1",
            "library",
            "native-barrier",
            "--challenge",
            "00000000-0000-0000-0000-000000000001",
        ][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args(argv)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "legacy subcommand {argv:?} must be rejected"
        );
    }
}

#[test]
fn cli_rejects_global_library_before_saving_or_connecting() {
    let root = std::env::temp_dir().join(format!("ltfsctl-onboard-scope-{}", Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let new_path = root.join("new.json");
    let saved_path = root.join("saved.json");
    let saved = PreparedLibraryOnboard::new("CH-B", None, None).unwrap();
    saved.save_new(&saved_path).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    for args in [
        vec!["onboard", "CH-B", "--request", new_path.to_str().unwrap()],
        vec!["onboard", "--request", saved_path.to_str().unwrap()],
        vec!["onboard-status", "--request", saved_path.to_str().unwrap()],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args(["-e", &endpoint, "--library", "CH-A", "library"])
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("不接受 --library"));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    assert!(!new_path.exists());
    assert_eq!(PreparedLibraryOnboard::load(&saved_path).unwrap(), saved);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cli_matches_raw_name_and_requested_wwpn_when_loading_a_saved_request() {
    let root = std::env::temp_dir().join(format!("ltfsctl-onboard-receipt-{}", Uuid::new_v4()));
    fs::create_dir(&root).unwrap();
    let operation = Uuid::new_v4();
    let namespace = Uuid::new_v4();
    let port = "0x500507630f001234";
    let receipt = json!({
        "operation": operation, "namespace": namespace, "changer_serial": "CH-B",
        "phase": "online", "drive_serials": ["DR-01"], "updated_at_millis": 1,
        "name": "Original Vault", "changer_target_port": port, "requested_changer_target_port": port,
    });
    let auto_receipt = {
        let mut response = receipt.clone();
        response
            .as_object_mut()
            .unwrap()
            .remove("requested_changer_target_port");
        response
    };
    for (index, name, requested, response, command, expected_error) in [
        (
            0,
            Some("Original Vault"),
            Some(port),
            &receipt,
            "onboard-status",
            None,
        ),
        (
            1,
            Some("Other Vault"),
            Some(port),
            &receipt,
            "onboard-status",
            Some("名称与原请求不符"),
        ),
        (
            2,
            None,
            Some(port),
            &receipt,
            "onboard-status",
            Some("名称与原请求不符"),
        ),
        (
            3,
            Some("Original Vault"),
            None,
            &receipt,
            "onboard-status",
            Some("FC 目标端口不符"),
        ),
        (
            4,
            Some("Original Vault"),
            Some(port),
            &auto_receipt,
            "onboard-status",
            Some("FC 目标端口不符"),
        ),
        (
            5,
            Some("Original Vault"),
            None,
            &auto_receipt,
            "onboard-status",
            None,
        ),
        (
            6,
            Some("Original Vault"),
            None,
            &receipt,
            "onboard",
            Some("FC 目标端口不符"),
        ),
    ] {
        let saved = PreparedLibraryOnboard::with_ids(
            operation,
            namespace,
            "CH-B",
            name.map(str::to_owned),
            requested.map(str::to_owned),
        )
        .unwrap();
        let path = root.join(format!("{index}.json"));
        saved.save_new(&path).unwrap();
        let (addr, captured, server) = serve_sequence(vec![(200, response.to_string())]);
        let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args([
                "-e",
                &addr,
                "library",
                command,
                "--request",
                path.to_str().unwrap(),
                "--json",
            ])
            .output()
            .unwrap();
        server.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 1);
        if let Some(error) = expected_error {
            assert!(!out.status.success(), "冲突的原请求不能接受回执");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(stderr.contains(error), "{stderr}");
        } else {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout).unwrap(),
                *response
            );
        }
    }
    fs::remove_dir_all(root).unwrap();
}
