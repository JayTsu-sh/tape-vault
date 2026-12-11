//! 空库原生初始化的 Raft 目录屏障与本地审计。
use std::io::Read;
use std::sync::{Arc, mpsc::channel};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::header,
    response::Response,
};
use http_body_util::BodyExt;
use log::warn;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::daemon::http::{proxy::FORWARDED_HEADER, with_permit};
use crate::daemon::{
    net::{AdminReply, NodeInput},
    runtime::RuntimeContext,
    state::Command,
};

const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const REJECTED_BODY_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const REJECTED_BODY_DRAIN_LIMIT: u64 = 64 * 1024 * 1024;

pub(super) async fn dispatch(
    ctx: Arc<RuntimeContext>,
    requests: Arc<Semaphore>,
    req: Request,
) -> Response {
    let Ok(permit) = requests.try_acquire_owned() else {
        return json_response(
            503,
            json!({"error":"http_busy", "detail":"HTTP 并发请求已达上限"}),
        );
    };
    let (parts, body) = req.into_parts();
    let forwarded = parts.headers.contains_key(FORWARDED_HEADER);
    let content_length = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    // 不对在途写操作套整体超时：连接消失不意味着设备操作已取消。
    match tokio::task::spawn_blocking(move || {
        let mut response = Response::new(Body::empty());
        let mut reader = BodyReader {
            body,
            pending: Bytes::new(),
            consumed: 0,
            deadline: None,
        };
        if let Err(e) = handle(
            parts.method.as_str(),
            parts.uri.path(),
            content_length,
            &mut reader,
            &mut response,
            &ctx,
        ) {
            warn!("HTTP 请求出错: {}", e);
            response = json_response(400, json!({"error":"bad_request", "detail":e.to_string()}));
        }
        // VIP 已可能向客户端发出 100 Continue。owner 若提前拒绝，先读完已声明的
        // 请求体再返回错误，避免入口在客户端写正文时关闭连接。排空必须有总时间
        // 和字节上限：转发标记来自请求头，不能视为可信身份。
        if forwarded
            && response.status().as_u16() >= 400
            && let Some(remaining) = content_length.map(|len| len.saturating_sub(reader.consumed))
            && remaining > 0
        {
            reader.deadline = Some(std::time::Instant::now() + REJECTED_BODY_DRAIN_TIMEOUT);
            let _ = std::io::copy(
                &mut (&mut reader).take(remaining.min(REJECTED_BODY_DRAIN_LIMIT)),
                &mut std::io::sink(),
            );
        }
        let (parts, body) = response.into_parts();
        Response::from_parts(parts, with_permit(body, permit))
    })
    .await
    {
        Ok(response) => response,
        Err(e) => {
            warn!("HTTP 请求任务失败: {}", e);
            json_response(
                500,
                json!({"error":"indeterminate", "status":"indeterminate", "detail":"HTTP 请求任务异常，操作结果未定"}),
            )
        }
    }
}

/// 只在 spawn_blocking 内跨接异步请求体；逐帧读取受限的初始化请求体。
struct BodyReader {
    body: Body,
    pending: Bytes,
    consumed: u64,
    deadline: Option<std::time::Instant>,
}

impl Read for BodyReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            let timeout = match self.deadline {
                Some(deadline) => deadline
                    .checked_duration_since(std::time::Instant::now())
                    .filter(|remaining| !remaining.is_zero())
                    .ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP 拒绝正文排空超时")
                    })?
                    .min(BODY_IDLE_TIMEOUT),
                None => BODY_IDLE_TIMEOUT,
            };
            if !self.pending.is_empty() {
                break;
            }
            let frame = tokio::runtime::Handle::current()
                .block_on(async { tokio::time::timeout(timeout, self.body.frame()).await })
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP 内容接收超时")
                })?;
            match frame {
                None => return Ok(0),
                Some(Err(e)) => return Err(std::io::Error::other(e)),
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        self.pending = data;
                    }
                }
            }
        }
        let n = out.len().min(self.pending.len());
        out[..n].copy_from_slice(&self.pending.split_to(n));
        self.consumed = self.consumed.saturating_add(n as u64);
        Ok(n)
    }
}

pub(in crate::daemon::http) fn json_response(code: u16, v: Value) -> Response {
    let mut response = Response::new(Body::empty());
    respond_json(&mut response, code, "", v).expect("固定 HTTP 响应头合法");
    response
}

fn respond(
    conn: &mut Response,
    code: u16,
    _reason: &str,
    ctype: &str,
    body: Vec<u8>,
) -> std::io::Result<()> {
    *conn = Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::CONNECTION, "close")
        .body(Body::from(body))
        .map_err(std::io::Error::other)?;
    Ok(())
}

fn respond_json(conn: &mut Response, code: u16, reason: &str, v: Value) -> std::io::Result<()> {
    let mut body = v.to_string().into_bytes();
    body.push(b'\n');
    respond(conn, code, reason, "application/json", body)
}

fn admin(conn: &mut Response, ctx: &RuntimeContext, cmd: Command) -> std::io::Result<()> {
    let (tx, rx) = channel();
    if ctx
        .node
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send(NodeInput::Admin { cmd, reply: tx })
        .is_err()
    {
        return respond_json(
            conn,
            503,
            "Service Unavailable",
            json!({"error": "node_gone"}),
        );
    }
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(AdminReply::Ok(result)) => {
            let value = serde_json::from_str(&result).map_err(std::io::Error::other)?;
            respond_json(conn, 200, "", value)
        }
        Ok(AdminReply::Rejected(why)) => respond_json(
            conn,
            409,
            "Conflict",
            json!({"error": "rejected", "detail": why}),
        ),
        Ok(AdminReply::NotLeader(leader)) => {
            let url = ctx
                .client_addrs
                .get(&leader)
                .map(|a| format!("http://{}", a));
            respond_json(
                conn,
                503,
                "Service Unavailable",
                json!({"error": "not_leader", "detail": "管理命令只由 Raft Leader 受理", "leader": leader, "leader_url": url}),
            )
        }
        // 超时或 Leader 身份中途丢失：命令可能已提交也可能没有，请调用方核对目录暂停或冻结水位
        Err(_) => respond_json(
            conn,
            504,
            "Gateway Timeout",
            json!({"error": "indeterminate", "detail": "命令结论未知，请查询后决定是否重发"}),
        ),
    }
}

fn handle(
    method: &str,
    path: &str,
    length: Option<u64>,
    reader: &mut dyn Read,
    conn: &mut Response,
    ctx: &RuntimeContext,
) -> std::io::Result<()> {
    if method == "GET"
        && matches!(
            path,
            "/admin/catalog/current" | "/admin/catalog/current/audit"
        )
    {
        let s = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if path.ends_with("/audit") {
            match ctx.files.catalog_cutover_audit() {
                Ok(audit) => respond_json(
                    conn,
                    200,
                    "",
                    json!({"source":"local_sqlite","answered_by":s.id,
                        "control_applied_index":s.applied_index,
                        "directory_applied_index":audit.applied_index,
                        "quiesce_index":s.catalog_quiesce_index,
                        "frozen_index":s.catalog_frozen_index,
                        "projected_frozen_index":audit.frozen_index,
                        "executor_present":s.executor.is_some(),
                        "catalog_pending":s.catalog_pending,
                        "has_staging":audit.has_staging,
                        "has_unresolved_file_tasks":audit.has_unresolved_file_tasks,
                        "frozen_projection_caught_up":s.catalog_frozen_index.is_some_and(|index| audit.frozen_index == Some(index) && audit.applied_index >= index)}),
                )?,
                Err(e) => respond_json(
                    conn,
                    503,
                    "",
                    json!({"error":"catalog_unavailable","detail":e.to_string()}),
                )?,
            }
            return Ok(());
        }
        return respond_json(
            conn,
            200,
            "",
            json!({"authority":"raft_sqlite","quiesce_index":s.catalog_quiesce_index,"frozen_index":s.catalog_frozen_index}),
        );
    }
    if method == "POST"
        && matches!(
            path,
            "/admin/catalog/current/quiesce" | "/admin/catalog/current/freeze"
        )
    {
        let len = length.unwrap_or(0);
        if len > 16384 {
            respond_json(
                conn,
                413,
                "",
                json!({"error":"too_large","detail":"管理请求体最多 16 KiB"}),
            )?;
            return Ok(());
        }
        let mut bytes = vec![0; len as usize];
        reader.read_exact(&mut bytes)?;
        let params = if bytes.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice::<Value>(&bytes) {
                Ok(p) if p.is_object() => p,
                _ => {
                    respond_json(
                        conn,
                        400,
                        "",
                        json!({"error":"bad_json","detail":"请求体必须是 JSON 对象"}),
                    )?;
                    return Ok(());
                }
            }
        };
        if params["confirm"] != true {
            return respond_json(
                conn,
                400,
                "",
                json!({"error":"confirmation_required","detail":"目录初始化操作须显式 confirm=true"}),
            );
        }
        let command = if path.ends_with("/quiesce") {
            Command::CatalogQuiesce
        } else {
            let Some(quiesce_index) = params["quiesce_index"].as_u64().filter(|i| *i > 0) else {
                return respond_json(
                    conn,
                    400,
                    "",
                    json!({"error":"bad_request","detail":"冻结目录须提供有效的 quiesce_index"}),
                );
            };
            Command::CatalogFreeze { quiesce_index }
        };
        return admin(conn, ctx, command);
    }
    respond_json(conn, 404, "", json!({"error":"not_found"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::{file_service::FileService, node::RaftNodeStatus};
    use axum::http::StatusCode;
    use std::{collections::HashMap, sync::Mutex, thread};

    fn test_context() -> Arc<RuntimeContext> {
        let dir = std::env::temp_dir().join(format!("http-axum-{}", uuid::Uuid::new_v4()));
        let files = FileService::new(dir).unwrap();
        let (exec, _) = channel();
        let (node, _) = channel();
        Arc::new(RuntimeContext {
            files,
            status: Arc::new(Mutex::new(RaftNodeStatus::default())),
            exec: Mutex::new(exec),
            node: Mutex::new(node),
            client_addrs: HashMap::new(),
            wait_timeout: Duration::from_secs(1),
        })
    }

    #[test]
    fn catalog_audit_without_local_directory_fails_closed() {
        let ctx = test_context();
        let mut response = Response::new(Body::empty());
        handle(
            "GET",
            "/admin/catalog/current/audit",
            None,
            &mut std::io::Cursor::new(&[]),
            &mut response,
            &ctx,
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn catalog_quiesce_and_freeze_require_confirmation_and_a_quiesce_index() {
        let ctx = test_context();
        let (node, input) = channel();
        *ctx.node.lock().unwrap() = node;
        let mut response = Response::new(Body::empty());
        let body = br#"{"confirm":false}"#;
        handle(
            "POST",
            "/admin/catalog/current/quiesce",
            Some(body.len() as u64),
            &mut std::io::Cursor::new(body),
            &mut response,
            &ctx,
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let worker = thread::spawn(move || {
            let NodeInput::Admin { cmd, reply } = input.recv().unwrap() else {
                panic!("应收到目录暂停命令");
            };
            assert_eq!(cmd, Command::CatalogQuiesce);
            reply
                .send(AdminReply::Ok(r#"{"quiesce_index":42}"#.into()))
                .unwrap();
            let NodeInput::Admin { cmd, reply } = input.recv().unwrap() else {
                panic!("应收到目录冻结命令");
            };
            assert_eq!(cmd, Command::CatalogFreeze { quiesce_index: 42 });
            reply
                .send(AdminReply::Ok(r#"{"frozen_index":43}"#.into()))
                .unwrap();
        });
        let body = br#"{"confirm":true}"#;
        handle(
            "POST",
            "/admin/catalog/current/quiesce",
            Some(body.len() as u64),
            &mut std::io::Cursor::new(body),
            &mut response,
            &ctx,
        )
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for (body, status) in [
            (
                br#"{"confirm":false,"quiesce_index":42}"#.as_slice(),
                StatusCode::BAD_REQUEST,
            ),
            (
                br#"{"confirm":true,"quiesce_index":0}"#.as_slice(),
                StatusCode::BAD_REQUEST,
            ),
            (
                br#"{"confirm":true,"quiesce_index":42}"#.as_slice(),
                StatusCode::OK,
            ),
        ] {
            handle(
                "POST",
                "/admin/catalog/current/freeze",
                Some(body.len() as u64),
                &mut std::io::Cursor::new(body),
                &mut response,
                &ctx,
            )
            .unwrap();
            assert_eq!(response.status(), status);
        }
        worker.join().unwrap();
    }
}
