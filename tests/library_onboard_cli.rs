//! Loopback HTTP CLI 契约测试：验证 `ltfsctl library onboard` 与 `ltfsctl library onboard-status`。
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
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
            if status == 0 {
                continue;
            }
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

fn receipt(namespace: Uuid, phase: &str, auto_resume: bool) -> String {
    json!({
        "changer_serial": "IBM-01",
        "namespace": namespace,
        "name": "Vault",
        "drive_serials": ["DRIVE-1"],
        "phase": phase,
        "auto_resume": auto_resume,
        "reason": (phase == "blocked").then_some("等待驱动器"),
        "updated_at_millis": 1
    })
    .to_string()
}

fn cli(endpoint: &str, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", endpoint, "library"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_discover_displays_pr_status_alongside_onboarding_status() {
    let report = json!({
        "candidates": [{
            "changer_serial": "IBM-01",
            "eligible": false,
            "pr_status": [{
                "serial": "IBM-01",
                "pr_occupied": true,
                "holder_key": "0x42",
                "holder_type": 3
            }]
        }],
        "visible_changers": [
            {"changer_serial": "IBM-02", "managed": true},
            {"changer_serial": "IBM-03", "managed": false}
        ],
        "node_errors": []
    });
    let (address, _, task) = serve_sequence(vec![(200, report.to_string())]);
    let output = cli(&address, &["discover"]);
    task.join().unwrap();
    assert!(output.status.success());
    let table = String::from_utf8(output.stdout).unwrap();
    assert!(table.lines().next().unwrap().contains("PR_STATUS"));
    let row = |serial: &str| table.lines().find(|line| line.starts_with(serial)).unwrap();
    let status_columns = |serial| {
        row(serial)
            .split_whitespace()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        status_columns("IBM-01"),
        ["-", "纳管受阻", "reserved"],
        "{table}"
    );
    assert_eq!(
        status_columns("IBM-02"),
        ["-", "已纳管", "registered"],
        "{table}"
    );
    assert!(row("IBM-03").contains("unknown"), "{table}");
}

#[test]
fn cli_onboards_and_retries_by_serial_with_original_namespace() {
    let namespace = Uuid::new_v4();
    let (address, requests, task) = serve_sequence(vec![
        (202, receipt(namespace, "onboarding", true)),
        (200, receipt(namespace, "online", true)),
        (200, receipt(namespace, "online", true)),
    ]);
    let submitted = cli(
        &address,
        &[
            "onboard",
            "IBM-01",
            "--name",
            "Vault",
            "--auto-resume",
            "--json",
        ],
    );
    let replayed = cli(&address, &["onboard", "IBM-01", "--json"]);
    let status = cli(&address, &["onboard-status", "IBM-01", "--json"]);
    for result in [submitted, replayed, status] {
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let value: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(value["namespace"], namespace.to_string());
        assert!(value.get("operation").is_none());
    }
    task.join().unwrap();
    let requests = requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .all(|req| req.path == "/admin/libraries/IBM-01/onboarding")
    );
    assert_eq!(requests[0].method, "PUT");
    assert_eq!(
        serde_json::from_str::<Value>(&requests[0].body).unwrap(),
        json!({"name": "Vault", "auto_resume": true})
    );
    assert_eq!(requests[1].body, "{}");
    assert_eq!(requests[2].method, "GET");
    assert!(requests[2].body.is_empty());
}

#[test]
fn cli_reports_status_and_distinguishes_absent_route_from_absent_record() {
    let namespace = Uuid::new_v4();
    let (metadata, _, metadata_task) = serve_sequence(vec![(404, String::new())]);
    let (address, requests, task) = serve_sequence(vec![
        (200, receipt(namespace, "blocked", false)),
        (404, json!({"error":"onboard_not_found"}).to_string()),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &metadata,
            "-e",
            &address,
            "library",
            "onboard-status",
            "IBM-01",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("等待驱动器"));
    let missing = cli(&address, &["onboard-status", "IBM-01"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("找不到机械手 IBM-01"));
    task.join().unwrap();
    metadata_task.join().unwrap();
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|req| req.method == "GET")
    );
}

#[test]
fn cli_preserves_admission_conflict_detail() {
    let (address, _, task) = serve_sequence(vec![(
        409,
        json!({"error":"onboard_conflict","detail":"原自动续跑策略冲突"}).to_string(),
    )]);
    let output = cli(&address, &["onboard", "IBM-01", "--auto-resume"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("原自动续跑策略冲突"));
    task.join().unwrap();
}

#[test]
fn cli_rejects_removed_request_file_and_requires_the_serial() {
    for args in [
        vec!["onboard", "IBM-01", "--request", "onboard.json"],
        vec!["onboard-status", "--request", "onboard.json"],
        vec!["onboard"],
        vec!["onboard-status"],
        vec!["onboard", "invalid/path"],
    ] {
        assert!(!cli("127.0.0.1:1", &args).status.success(), "{args:?}");
    }
}

#[test]
fn cli_rejects_global_library_for_onboard_and_status() {
    for command in ["onboard", "onboard-status"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args([
                "-e",
                "127.0.0.1:1",
                "--library",
                "OTHER",
                "library",
                command,
                "IBM-01",
            ])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("--library"));
    }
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
fn cli_rejects_manual_onboard_target_port() {
    let help = cli("127.0.0.1:1", &["onboard", "--help"]);
    assert!(help.status.success());
    assert!(!String::from_utf8_lossy(&help.stdout).contains("--changer-target-port"));

    let output = cli(
        "127.0.0.1:1",
        &[
            "onboard",
            "IBM-01",
            "--changer-target-port",
            "0x5000a00000000001",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--changer-target-port"));
}

#[test]
fn cli_validates_requested_and_effective_ports_after_rebind() {
    let original = "0x5000a00000000001";
    let mut body: serde_json::Value =
        serde_json::from_str(&receipt(Uuid::new_v4(), "online", false)).unwrap();
    body["requested_changer_target_port"] = json!(original);
    for (port, success) in [
        (json!(false), false),
        (json!("0x0000000000000000"), false),
        (json!("0x5000a00000000002"), true),
    ] {
        body["changer_target_port"] = port;
        let (address, _, task) =
            serve_sequence(vec![(200, body.to_string()), (200, body.to_string())]);
        for args in [
            &["onboard", "IBM-01"][..],
            &["onboard-status", "IBM-01"][..],
        ] {
            let out = cli(&address, args);
            assert_eq!(
                out.status.success(),
                success,
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        task.join().unwrap();
    }
}

#[test]
fn cli_rejects_blocked_without_reason() {
    let mut response: serde_json::Value =
        serde_json::from_str(&receipt(Uuid::new_v4(), "blocked", false)).unwrap();
    response.as_object_mut().unwrap().remove("reason");
    let (endpoint, _, task) = serve_sequence(vec![(200, response.to_string())]);
    let result = cli(&endpoint, &["onboard-status", "IBM-01"]);
    task.join().unwrap();
    assert!(!result.status.success());
}

#[test]
fn task_show_reads_the_original_onboard_receipt() {
    let namespace = Uuid::new_v4();
    let id = format!("onboard:IBM-01:{namespace}");
    let original: Value = serde_json::from_str(&receipt(namespace, "blocked", true)).unwrap();
    let mut task = original.clone();
    task["task_id"] = json!(id);
    task["kind"] = json!("library-onboard");
    let (address, captured, server) = serve_sequence(vec![(200, task.to_string())]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &address, "task", "show", &id])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap();
    assert_eq!(
        captured.lock().unwrap()[0].path,
        format!("/admin/library-tasks/{id}")
    );
    let shown: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(shown["phase"], original["phase"]);
    assert_eq!(shown["reason"], original["reason"]);
    assert_eq!(shown["task_id"], id);
}

#[test]
fn filtered_task_list_includes_lifecycle_tasks_without_an_active_route() {
    let namespace = Uuid::new_v4();
    let id = format!("onboard:IBM-01:{namespace}");
    let mut task: Value = serde_json::from_str(&receipt(namespace, "blocked", false)).unwrap();
    task["kind"] = json!("library-onboard");
    task["task_id"] = json!(id);
    let (address, requests, server) = serve_sequence(vec![
        (
            200,
            json!({"version":1,"library_serial":"IBM-01","active_management":false,"management_namespace":null,"items":[],"next":"next-page"})
                .to_string(),
        ),
        (
            200,
            json!({"version":1,"library_serial":"IBM-01","active_management":false,"management_namespace":null,"items":[task],"next":null}).to_string(),
        ),
    ]);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &address, "task", "list", "-l", "IBM-01"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    server.join().unwrap();
    let shown: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(shown, json!({"version":1,"items":[task]}));
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests[0].path,
        "/admin/libraries/IBM-01/lifecycle-tasks?scope=global"
    );
    assert_eq!(
        requests[1].path,
        "/admin/libraries/IBM-01/lifecycle-tasks?after=next-page"
    );
    assert_eq!(requests.len(), 2);
}

#[test]
fn task_show_reads_old_handoff_receipt_by_original_identity() {
    let namespace = Uuid::new_v4();
    let operation = Uuid::new_v4();
    let id = format!("handoff:IBM-01:{namespace}:{operation}");
    let record = json!({
        "library_serial":"IBM-01", "namespace":namespace, "operation":operation, "release":null,
        "phase":"released", "detail":"已交还", "kind":"library-release","task_id":id
    });
    let (address, requests, server) = serve_sequence(vec![(200, record.to_string())]);
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &address, "task", "show", &id])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    server.join().unwrap();
    assert_eq!(
        requests.lock().unwrap()[0].path,
        format!("/admin/library-tasks/{id}")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        record
    );
}

#[test]
fn task_show_can_continue_past_a_metadata_node_without_the_library_scope() {
    let namespace = Uuid::new_v4();
    let id = format!("onboard:IBM-01:{namespace}");
    let mut record: Value = serde_json::from_str(&receipt(namespace, "online", false)).unwrap();
    record["task_id"] = json!(id);
    record["kind"] = json!("library-onboard");
    let (scoped, _, scoped_server) = serve_sequence(vec![(
        404,
        json!({"error":"library_task_scope_unavailable"}).to_string(),
    )]);
    let (global, _, global_server) = serve_sequence(vec![(200, record.to_string())]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &scoped, "-e", &global, "task", "show", &id])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    scoped_server.join().unwrap();
    global_server.join().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        record
    );
}

#[test]
fn task_list_does_not_report_success_for_a_missing_continuation_page() {
    let (endpoint, _, server) = serve_sequence(vec![
        (
            200,
            json!({"version":1,"library_serial":"IBM-01","active_management":false,"management_namespace":null,"items":[],"next":"next"}).to_string(),
        ),
        (404, json!({"error":"library_task_not_found"}).to_string()),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &endpoint, "-l", "IBM-01", "task", "list"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("后续分页不可用"));
}

#[test]
fn unified_acquire_prepares_once_and_replays_the_saved_request() {
    let dir = std::env::temp_dir().join(format!("tape-294-request-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let request_file = dir.join("acquire.json");
    let (address, requests, server) = serve_sequence(vec![
        (200, json!({"kind":"initial"}).to_string()),
        (0, String::new()),
        (
            409,
            json!({"error":"acquisition_state_changed"}).to_string(),
        ),
    ]);
    for (attempt, args) in [
        vec!["acquire", "IBM-01", "--request"],
        vec!["acquire", "--request"],
    ]
    .into_iter()
    .enumerate()
    {
        let mut args = args;
        args.push(request_file.to_str().unwrap());
        let output = cli(&address, &args);
        assert!(!output.status.success());
        let message = String::from_utf8_lossy(&output.stderr);
        assert!(
            message.contains(if attempt == 0 {
                "结果未定"
            } else {
                "acquisition_state_changed"
            }),
            "{message}"
        );
    }
    server.join().unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        ["GET", "PUT", "PUT"]
    );
    assert!(
        requests
            .iter()
            .all(|request| request.path == "/admin/libraries/IBM-01/acquisition")
    );
    assert_eq!(requests[1].body, requests[2].body);
    assert_eq!(
        requests[1].body.as_bytes(),
        std::fs::read(request_file).unwrap()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn acquire_distinguishes_an_explicit_refusal_from_an_unknown_result() {
    use std::time::Duration;
    use tape_rs::client::{ClientError, fdb::FdbClient};
    use tape_rs::library_acquire::{AcquireTarget, PreparedLibraryAcquire};

    let request = PreparedLibraryAcquire {
        serial: "IBM-01".into(),
        operation: Uuid::new_v4(),
        target: AcquireTarget::Initial { previous: None },
        name: None,
        auto_resume: None,
    };
    let path = std::path::Path::new("acquire.json");
    let refusal = json!({"error":"acquisition_writer_unavailable"}).to_string();
    let (endpoint, _, server) = serve_sequence(vec![(503, refusal.clone())]);
    let client = FdbClient::new([endpoint])
        .unwrap()
        .with_timeouts(Duration::ZERO, Duration::from_secs(2));
    assert!(matches!(
        client.submit_library_acquire(&request, path),
        Err(ClientError::Rejected { status: 503, body }) if body == refusal
    ));
    server.join().unwrap();

    let (unknown, _, first) = serve_sequence(vec![(503, String::new())]);
    let (unavailable, _, second) = serve_sequence(vec![(503, refusal)]);
    let client = FdbClient::new([unknown, unavailable])
        .unwrap()
        .with_timeouts(Duration::ZERO, Duration::from_secs(2));
    assert!(matches!(
        client.submit_library_acquire(&request, path),
        Err(ClientError::Indeterminate(_))
    ));
    first.join().unwrap();
    second.join().unwrap();
}

#[test]
fn release_force_still_displays_replica_impact_and_preserves_busy_rejection() {
    let dir = std::env::temp_dir().join(format!("tape-295-release-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let request_file = dir.join("release.json");
    let namespace = Uuid::new_v4();
    let basis = json!({"cluster":"11".repeat(32),"namespace":namespace,"previous":null,"replica_scope":"00".repeat(32)});
    let preview = json!({"serial":"IBM-01","basis":basis,"replicated_pools":[{
        "id":Uuid::new_v4(),"name":"archive-dual","local_members":["primary"],
        "other_libraries":["IBM-02"]
    }]});
    let (address, requests, server) = serve_sequence(vec![
        (200, preview.to_string()),
        (
            409,
            json!({"error":"busy","operations":[Uuid::new_v4()]}).to_string(),
        ),
    ]);
    let output = cli(
        &address,
        &[
            "release",
            "IBM-01",
            "--force",
            "--request",
            request_file.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("archive-dual") && stderr.contains("IBM-02") && stderr.contains("busy"),
        "{stderr}"
    );
    server.join().unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(
        requests[0].path,
        "/libraries/IBM-01/admin/library/release-preview"
    );
    assert_eq!(requests[1].method, "PUT");
    assert_eq!(
        serde_json::from_str::<Value>(&requests[1].body).unwrap()["preview"],
        basis
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn task_list_retries_ordinary_queries_on_the_node_that_serves_the_library() {
    let namespace = Uuid::new_v4();
    let missing = json!({"error":"library_not_found"}).to_string();
    let (scoped, scoped_requests, scoped_server) = serve_sequence(vec![
        (
            404,
            json!({"error":"library_task_scope_unavailable"}).to_string(),
        ),
        (
            404,
            json!({"error":"library_task_scope_unavailable"}).to_string(),
        ),
        (404, missing.clone()),
        (404, missing),
    ]);
    let (global, global_requests, global_server) = serve_sequence(vec![
        (200, json!({"version":1,"libraries":["IBM-01"],"next":null}).to_string()),
        (200, json!({"version":1,"library_serial":"IBM-01","active_management":true,"management_namespace":namespace,"items":[],"next":null}).to_string()),
        (200, json!({"version":1,"library_serial":"IBM-01","namespace":namespace,"window":{"accepting":1}}).to_string()),
        (200, json!({"library_serial":"IBM-01","namespace":namespace,"items":[],"next":null}).to_string()),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &scoped, "-e", &global, "task", "list"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let scoped_log = scoped_requests.lock().unwrap();
    assert_eq!(scoped_log.len(), 4);
    assert_eq!(
        scoped_log[1].path,
        "/admin/libraries/IBM-01/lifecycle-tasks?scope=global"
    );
    assert_eq!(
        global_requests.lock().unwrap()[3].path,
        "/libraries/IBM-01/admin/tasks?limit=100"
    );
    scoped_server.join().unwrap();
    global_server.join().unwrap();
}

#[test]
fn task_list_reads_every_library_discovery_page() {
    let (endpoint, requests, server) = serve_sequence(vec![
        (200, json!({"version":1,"libraries":["IBM-01"],"next":"IBM-01"}).to_string()),
        (200, json!({"version":1,"libraries":["IBM-02"],"next":null}).to_string()),
        (200, json!({"version":1,"library_serial":"IBM-01","active_management":false,"management_namespace":null,"items":[],"next":null}).to_string()),
        (200, json!({"version":1,"library_serial":"IBM-02","active_management":false,"management_namespace":null,"items":[],"next":null}).to_string()),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &endpoint, "task", "list"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        requests.lock().unwrap()[1].path,
        "/admin/library-tasks?after=IBM-01"
    );
    server.join().unwrap();
}
