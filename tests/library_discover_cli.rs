//! Loopback HTTP 契约测试：验证 Rust 客户端 `discover_libraries` 与 `ltfsctl library discover`。
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::{Value, json};
use tape_rs::client::{Client, ClientError, fdb::FdbClient};

fn serve_once(
    expected_path: &str,
    status: u16,
    body: &str,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let expected = expected_path.to_owned();
    let body = body.to_owned();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let matched = line.split_whitespace().nth(1) == Some(expected.as_str());
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header == "\r\n" || header.is_empty() {
                break;
            }
        }
        let (code, body) = if matched {
            (status, body.as_str())
        } else {
            (404, r#"{"error":"wrong_path"}"#)
        };
        write!(
            stream,
            "HTTP/1.1 {code} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    (address, handle)
}

fn sample_discovery_payload() -> String {
    json!({
        "candidates": [
            {
                "changer_serial": "CH-OK",
                "vendor": "IBM",
                "product": "03592E08",
                "revision": "1.0",
                "drive_serials": ["DR-1", "DR-2"],
                "changer_target_ports": ["0x500507630f001111"],
                "nodes": [
                    {
                        "node_id": 1,
                        "endpoint": "10.0.0.1:7401",
                        "changer_visible": true,
                        "changer_paths": ["/dev/sg1"],
                        "changer_target_ports": ["0x500507630f001111"],
                        "multipath_ambiguous": false,
                        "visible_drives": ["DR-1", "DR-2"],
                        "missing_drives": []
                    }
                ],
                "pr_status": [
                    {"serial": "CH-OK", "kind": "changer", "visible": true, "pr_occupied": false, "pr_unsupported": false, "keys": []},
                    {"serial": "DR-1", "kind": "drive", "visible": true, "pr_occupied": false, "pr_unsupported": false, "keys": []},
                    {"serial": "DR-2", "kind": "drive", "visible": true, "pr_occupied": false, "pr_unsupported": false, "keys": []}
                ],
                "eligible": true,
                "blocking_reasons": []
            },
            {
                "changer_serial": "CH-BLOCKED",
                "vendor": "IBM",
                "product": "TS4300",
                "revision": "2.0",
                "drive_serials": ["DR-9"],
                "changer_target_ports": ["0x500507630f00aaaa", "0x500507630f00bbbb"],
                "nodes": [
                    {
                        "node_id": 1,
                        "endpoint": "10.0.0.1:7401",
                        "changer_visible": true,
                        "changer_paths": ["/dev/sg5", "/dev/sg6"],
                        "changer_target_ports": ["0x500507630f00aaaa", "0x500507630f00bbbb"],
                        "multipath_ambiguous": true,
                        "visible_drives": ["DR-9"],
                        "missing_drives": []
                    }
                ],
                "pr_status": [
                    {"serial": "CH-BLOCKED", "kind": "changer", "visible": true, "pr_occupied": false, "pr_unsupported": false, "keys": []},
                    {"serial": "DR-9", "kind": "drive", "visible": true, "pr_occupied": true, "pr_unsupported": false, "keys": ["0x0000111122223333"], "holder_key": "0x0000111122223333", "holder_type": 3}
                ],
                "eligible": false,
                "blocking_reasons": [
                    {"code": "changer_multipath_ambiguous", "message": "机械手存在多条控制路径", "device_serial": "CH-BLOCKED"},
                    {"code": "pr_occupied", "message": "驱动器 DR-9 存在外部 PR 占用", "device_serial": "DR-9"}
                ]
            }
        ],
        "node_errors": [
            {
                "node_id": 3,
                "endpoint": "10.0.0.3:7401",
                "code": "timeout",
                "message": "节点 3 发现请求超过 10000ms 超时"
            }
        ],
        "scanned_nodes": [1],
        "warnings": []
    })
    .to_string()
}

#[test]
fn client_and_fdb_client_discover_libraries_call_admin_discover_and_verify_shape() {
    let payload = sample_discovery_payload();

    let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload);
    let mut client = Client::new([&addr]).with_library("EXISTING").unwrap();
    let res = client.discover_libraries().unwrap();
    server.join().unwrap();
    assert_eq!(res["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(res["node_errors"].as_array().unwrap().len(), 1);

    let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload);
    let fdb_client = FdbClient::new([&addr]).unwrap();
    let res = fdb_client.discover_libraries().unwrap();
    server.join().unwrap();
    assert_eq!(res["candidates"][0]["changer_serial"], "CH-OK");

    let (addr, server) = serve_once("/admin/libraries/discover", 200, r#"{"unexpected":true}"#);
    let mut client = Client::new([&addr]);
    let err = client.discover_libraries().unwrap_err();
    server.join().unwrap();
    assert!(
        matches!(err, ClientError::Verification(_)),
        "expected Verification error, got {err:?}"
    );
}

#[test]
fn cli_library_discover_table_and_node_errors_warning() {
    let payload = sample_discovery_payload();
    let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr, "library", "discover"])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("Changer serial"), "{stdout}");
    assert!(stdout.contains("CH-OK"), "{stdout}");
    assert!(stdout.contains("DR-1,DR-2"), "{stdout}");
    assert!(stdout.contains("0x500507630f001111"), "{stdout}");
    assert!(stdout.contains("CH-BLOCKED"), "{stdout}");
    assert!(stdout.contains("occupied"), "{stdout}");
    assert!(stdout.contains("pr_occupied"), "{stdout}");
    assert!(stdout.contains("changer_multipath_ambiguous"), "{stdout}");

    assert!(stderr.contains("10.0.0.3:7401"), "{stderr}");
    assert!(stderr.contains("timeout"), "{stderr}");
}

#[test]
fn cli_library_discover_json_and_jsonpp_emit_valid_json_and_stderr_warning() {
    let payload = sample_discovery_payload();

    let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr, "library", "discover", "--json"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(out.status.success());
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("valid compact json");
    assert_eq!(parsed["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(parsed["node_errors"].as_array().unwrap().len(), 1);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("timeout"), "{stderr}");

    let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr, "library", "discover", "--jsonpp"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().count() > 5,
        "jsonpp should be pretty-printed"
    );
    let parsed: Value = serde_json::from_str(&stdout).expect("valid pretty json");
    assert_eq!(parsed["candidates"][1]["changer_serial"], "CH-BLOCKED");

    let empty_candidates = json!({"candidates": [], "node_errors": parsed["node_errors"]});
    let (addr, server) = serve_once(
        "/admin/libraries/discover",
        200,
        &empty_candidates.to_string(),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr, "library", "discover", "--json"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        empty_candidates
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("timeout"));
}

#[test]
fn cli_library_discover_fails_on_http_error() {
    let (addr, server) = serve_once("/admin/libraries/discover", 500, r#"{"error":"boom"}"#);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr, "library", "discover"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(!out.status.success(), "HTTP 500 必须让 CLI 返回失败");
}

#[test]
fn cli_library_discover_distinguishes_unknown_and_unsupported_pr_states() {
    let payload = json!({
        "candidates": [
            {
                "changer_serial": "CH-INVIS",
                "vendor": "IBM",
                "product": "TS4300",
                "revision": "1.0",
                "drive_serials": ["DR-MISSING"],
                "changer_target_ports": [],
                "nodes": [
                    {
                        "node_id": 1,
                        "endpoint": "10.0.0.1:7401",
                        "changer_visible": true,
                        "changer_paths": ["/dev/sg1"],
                        "changer_target_ports": [],
                        "multipath_ambiguous": false,
                        "visible_drives": [],
                        "missing_drives": ["DR-MISSING"]
                    }
                ],
                "pr_status": [
                    {"serial": "CH-INVIS", "kind": "changer", "visible": true, "pr_occupied": false, "pr_unsupported": false, "keys": []},
                    {"serial": "DR-MISSING", "kind": "drive", "visible": false, "pr_occupied": false, "pr_unsupported": false, "keys": []}
                ],
                "eligible": false,
                "blocking_reasons": [
                    {"code": "drive_not_visible", "message": "驱动器 DR-MISSING 不可见", "device_serial": "DR-MISSING"}
                ]
            },
            {
                "changer_serial": "CH-NOPR",
                "vendor": "IBM",
                "product": "TS4300",
                "revision": "1.0",
                "drive_serials": ["DR-OK"],
                "changer_target_ports": [],
                "nodes": [
                    {
                        "node_id": 1,
                        "endpoint": "10.0.0.1:7401",
                        "changer_visible": true,
                        "changer_paths": ["/dev/sg2"],
                        "changer_target_ports": [],
                        "multipath_ambiguous": false,
                        "visible_drives": ["DR-OK"],
                        "missing_drives": []
                    }
                ],
                "pr_status": [
                    {"serial": "CH-NOPR", "kind": "changer", "visible": true, "pr_occupied": false, "pr_unsupported": true, "keys": []},
                    {"serial": "DR-OK", "kind": "drive", "visible": true, "pr_occupied": false, "pr_unsupported": false, "keys": []}
                ],
                "eligible": false,
                "blocking_reasons": [
                    {"code": "pr_unsupported", "message": "设备不支持 PR IN", "device_serial": "CH-NOPR"}
                ]
            }
        ],
        "node_errors": [],
        "scanned_nodes": [1],
        "warnings": []
    })
    .to_string();

    let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr, "library", "discover"])
        .output()
        .unwrap();
    server.join().unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let invis_line = stdout
        .lines()
        .find(|line| line.contains("CH-INVIS"))
        .unwrap_or_else(|| panic!("missing CH-INVIS row in:\n{stdout}"));
    assert!(invis_line.contains("unknown"), "{invis_line}");
    assert!(!invis_line.contains("clear"), "{invis_line}");

    let nopr_line = stdout
        .lines()
        .find(|line| line.contains("CH-NOPR"))
        .unwrap_or_else(|| panic!("missing CH-NOPR row in:\n{stdout}"));
    assert!(nopr_line.contains("unsupported"), "{nopr_line}");
    assert!(!nopr_line.contains("clear"), "{nopr_line}");
}

#[test]
fn cli_library_discover_shows_scan_warnings_with_no_candidates() {
    let warning = "节点 2 (10.0.0.2:7401) 打开 /dev/sg7 失败";
    let payload = json!({
        "candidates": [], "node_errors": [], "scanned_nodes": [2], "warnings": [warning]
    });
    for format in [None, Some("--json"), Some("--jsonpp")] {
        let (addr, server) = serve_once("/admin/libraries/discover", 200, &payload.to_string());
        let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args(["-e", &addr, "library", "discover"])
            .args(format)
            .output()
            .unwrap();
        server.join().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        if format.is_some() {
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout).unwrap(),
                payload
            );
        } else {
            assert!(String::from_utf8_lossy(&out.stderr).contains(warning));
        }
    }
}
