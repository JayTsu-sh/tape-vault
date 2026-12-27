//! Exercise the public CLI against loopback HTTP; no tape or FDB access.
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

fn query(args: &[&str], expected_path: &str, status: u16, body: &str) -> std::process::Output {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let expected = expected_path.to_owned();
    let body = body.to_owned();
    let server = std::thread::spawn(move || {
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
            (404, "{}")
        };
        write!(
            stream,
            "HTTP/1.1 {code} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let output = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &address,
            "-l",
            "B",
            "-p",
            "11111111-1111-4111-8111-111111111111",
        ])
        .args(args)
        .output()
        .unwrap();
    server.join().unwrap();
    output
}

#[test]
fn public_stat_reads_fdb_and_missing_paths_fail() {
    let route = "/v1/fdb/stat/B?path=L2ZpbGU&pool=11111111-1111-4111-8111-111111111111";
    let body = r#"{"library_serial":"B","namespace":"22222222-2222-4222-8222-222222222222","pool_id":"11111111-1111-4111-8111-111111111111","kind":"file","id":"33333333-3333-4333-8333-333333333333","version":3,"size":4,"generation":2,"barcode":"TESTL8","volume_id":"44444444-4444-4444-8444-444444444444","digest":null}"#;
    let out = query(&["stat", "/file"], route, 200, body);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("TESTL8"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let missing = query(&["stat", "/file"], route, 404, "{}");
    assert!(
        !missing.status.success(),
        "missing stat must return failure"
    );
}

#[test]
fn failed_public_get_does_not_create_or_truncate_output() {
    let root = std::env::temp_dir().join(format!("acceptance-get-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let output = root.join("out");
    let out = query(
        &["get", "/file", output.to_str().unwrap()],
        "/unused",
        404,
        "{}",
    );
    assert!(!out.status.success());
    assert!(!output.exists(), "failed GET published an empty output");
    std::fs::write(&output, b"keep original").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            "127.0.0.1:1",
            "-l",
            "B",
            "-p",
            "11111111-1111-4111-8111-111111111111",
            "get",
            "/file",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(std::fs::read(&output).unwrap(), b"keep original");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cluster_uses_node_discovery_and_errors_are_not_null_success() {
    let out = query(&["cluster"], "/cluster", 200, r#"{"id":2,"libraries":[]}"#);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("\"id\":2"));
    let failed = query(&["cluster"], "/cluster", 500, r#"{"error":"unavailable"}"#);
    assert!(
        !failed.status.success(),
        "cluster HTTP failure must fail CLI"
    );
}

#[tokio::test]
async fn all_library_rescan_continues_after_a_conflict_without_request_files() {
    use axum::{
        Router,
        extract::Path,
        http::StatusCode,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::{process::Stdio, sync::Arc, time::Duration};
    use tokio::sync::{Notify, oneshot};

    const A: &str = "22222222-2222-4222-8222-222222222222:A:1:33333333-3333-4333-8333-333333333333";
    const B: &str = "22222222-2222-4222-8222-222222222222:B:1:44444444-4444-4444-8444-444444444444";
    let release_second = Arc::new(Notify::new());
    let response_gate = release_second.clone();
    let router = Router::new()
        .route(
            "/admin/libraries",
            get(|| async {
                json!({"items":[{"library_serial":"A"},{"library_serial":"B"}]}).to_string()
            }),
        )
        .route(
            "/libraries/{serial}/admin/library/rescan",
            post(move |Path(serial): Path<String>, body: axum::body::Bytes| {
                let response_gate = response_gate.clone();
                async move {
                    assert!(body.is_empty());
                    match serial.as_str() {
                        "A" => (
                            StatusCode::CONFLICT,
                            json!({"error":"rescan_in_progress","task_id":A}).to_string(),
                        ),
                        "B" => {
                            response_gate.notified().await;
                            (StatusCode::ACCEPTED, json!({"task_id":B}).to_string())
                        }
                        _ => panic!("未预期的带库 {serial}"),
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let state = std::env::temp_dir().join(format!("rescan-cli-{}", uuid::Uuid::new_v4()));
    let state_dir = state.clone();
    #[cfg(target_os = "linux")]
    let listener_endpoint = endpoint.clone();
    let (progress, first_line) = oneshot::channel();
    let child = tokio::task::spawn_blocking(move || {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .env("XDG_STATE_HOME", state_dir)
            .args(["-e", &endpoint, "library", "rescan"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        stderr.read_line(&mut line).unwrap();
        let _ = progress.send(line);
        (
            child.wait_with_output().unwrap(),
            stderr.lines().collect::<Result<Vec<_>, _>>().unwrap(),
        )
    });
    let before_second = tokio::time::timeout(Duration::from_secs(5), first_line).await;
    release_second.notify_one();
    let (out, remaining_stderr) = child.await.unwrap();
    let first_line = before_second
        .expect("第二库响应前应输出第一库任务号")
        .unwrap();
    assert!(first_line.contains(A) && first_line.contains("已有"));
    assert!(
        remaining_stderr
            .iter()
            .any(|line| line.contains(B) && line.contains("已受理"))
    );
    assert!(!out.status.success());
    let result: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("{}", remaining_stderr.join("\n")));
    assert_eq!(
        result["requests"],
        json!([
            {"library":"A","error":"rescan_in_progress","task_id":A},
            {"library":"B","task_id":B}
        ])
    );
    assert!(!state.exists());
    #[cfg(target_os = "linux")]
    {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        release_second.notify_one();
        let out = tokio::task::spawn_blocking(move || {
            Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .env("XDG_STATE_HOME", state)
                .args(["-e", &listener_endpoint, "library", "rescan"])
                .stderr(full)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        let actual: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
            panic!(
                "进度写入失败后应输出带库汇总，进程状态 {}：{error}",
                out.status
            )
        });
        assert_eq!(actual, result);
        assert_eq!(out.status.code(), Some(1));
    }
    server.abort();
}
