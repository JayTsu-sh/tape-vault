//! HTTP/1.1 连接、下载响应及空库初始化请求的公共实现。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::net::TcpListener;
use std::pin::Pin;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use log::{info, warn};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::io::ReaderStream;

use super::executor::ExecRequest;
use super::files::FileService;
use super::net::{AdminReply, NodeInput};
use super::node::{NodeStatus, SharedStatus};
use super::state::Command;

#[path = "http_catalog.rs"]
mod catalog;

pub struct HttpContext {
    pub files: Arc<FileService>,
    pub status: SharedStatus,
    pub exec: Mutex<Sender<ExecRequest>>,
    /// 通往 Raft 循环，用来提交管理命令
    pub node: Mutex<Sender<NodeInput>>,
    /// 节点编号 → 客户端接口地址，用来给出控制 Leader / 数据 owner 提示
    pub client_addrs: HashMap<u64, String>,
    pub wait_timeout: Duration,
}

/// VIP 与 HTTP 就绪检查共用资格判定，不以控制 Leader 或可写磁带作为条件。
pub(super) fn ready_owner(
    s: &NodeStatus,
    files: &FileService,
) -> Option<(u64, std::time::Instant)> {
    let owner = s.executor.as_ref()?;
    if s.shutting_down
        || s.catalog_quiesce_index.is_some()
        || !s.executor_ready
        || owner.node != s.id
        || !owner.fenced
    {
        return None;
    }
    files
        .serving_deadline(owner.round)
        .map(|deadline| (owner.round, deadline))
}

// 固定内部资源上限，不把 HTTP 并发映射为设备并发。
const MAX_CONNECTIONS: usize = 256;
const MAX_REQUESTS: usize = 32;
const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const REJECTED_BODY_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const REJECTED_BODY_DRAIN_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
struct HttpState {
    ctx: Arc<HttpContext>,
    requests: Arc<Semaphore>,
}

pub(crate) fn serve_router(listen: &str, app: Router) -> std::io::Result<()> {
    serve_router_case(listen, app, true)
}

#[cfg(feature = "fdb")]
pub(super) fn serve_s3_router(listen: &str, app: Router) -> std::io::Result<()> {
    // S3 SDK 对 x-amz-meta-* 的映射解析依赖小写字段名。
    serve_router_case(listen, app, false)
}

fn serve_router_case(listen: &str, app: Router, title_case: bool) -> std::io::Result<()> {
    // 绑定与运行时创建在调用线程完成，启动失败仍同步返回给调用方。
    let listener = TcpListener::bind(listen)?;
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(MAX_REQUESTS + 8)
        .enable_all()
        .build()?;
    info!("客户端接口监听 {}", listen);
    thread::Builder::new()
        .name("ltfsd-http".into())
        .spawn(move || {
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(e) => {
                        warn!("HTTP 监听器启动失败: {}", e);
                        return;
                    }
                };
                let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
                loop {
                    let (conn, _) = match listener.accept().await {
                        Ok(conn) => conn,
                        Err(e) => {
                            warn!("HTTP 接受连接失败: {}", e);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let Ok(permit) = connections.clone().try_acquire_owned() else {
                        // 不为超限连接创建等待任务。
                        drop(conn);
                        continue;
                    };
                    let app = app.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        serve_connection(conn, app, title_case).await;
                    });
                }
            });
        })?;
    Ok(())
}

async fn serve_connection(conn: tokio::net::TcpStream, app: Router, title_case: bool) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.keep_alive(false)
        .title_case_headers(title_case)
        .max_buf_size(32 * 1024)
        .max_header_size(32 * 1024)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30));
    if let Err(e) = http
        .serve_connection(TokioIo::new(conn), TowerToHyperService::new(app))
        .await
    {
        warn!("HTTP 连接出错: {}", e);
    }
}

/// 许可随响应体一起存活，慢下载也计入并发上限。
pub(super) struct LimitedBody<P = OwnedSemaphorePermit> {
    pub(super) body: Body,
    pub(super) _permit: P,
}

impl<P: Unpin> HttpBody for LimitedBody<P> {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

async fn dispatch_catalog(state: HttpState, req: Request) -> Response {
    let Ok(permit) = state.requests.try_acquire_owned() else {
        return json_response(
            503,
            json!({"error":"http_busy", "detail":"HTTP 并发请求已达上限"}),
        );
    };
    let (parts, body) = req.into_parts();
    let forwarded = parts.headers.contains_key("x-tapers-forwarded");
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
        if let Err(e) = catalog::handle(
            parts.method.as_str(),
            parts.uri.path(),
            content_length,
            &mut reader,
            &mut response,
            &state.ctx,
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
        Response::from_parts(
            parts,
            Body::new(LimitedBody {
                body,
                _permit: permit,
            }),
        )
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

/// 多库入口复用同一个有界业务执行入口。
pub(super) async fn dispatch_catalog_context(
    ctx: Arc<HttpContext>,
    requests: Arc<Semaphore>,
    req: Request,
) -> Response {
    dispatch_catalog(HttpState { ctx, requests }, req).await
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

fn json_response(code: u16, v: Value) -> Response {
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

/// 暂存文件若在发送中意外截断，必须报告错误，不能把短内容当作成功结束。
struct DownloadFile(tokio::io::Take<tokio::fs::File>);

impl tokio::io::AsyncRead for DownloadFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let has_room = buf.remaining() > 0;
        match Pin::new(&mut self.0).poll_read(cx, buf) {
            Poll::Ready(Ok(()))
                if has_room && buf.filled().len() == before && self.0.limit() != 0 =>
            {
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "下载暂存内容不完整",
                )))
            }
            result => result,
        }
    }
}

/// 磁带读完后再发送；Range 从磁盘切片，内存不随文件大小增长。
pub(super) fn respond_file(
    conn: &mut Response,
    mut file: std::fs::File,
    range: Option<&str>,
) -> std::io::Result<()> {
    let total = file.metadata()?.len();
    let (start, end, partial) = match range.and_then(|r| parse_range(r, total)) {
        Some(Err(())) => {
            respond_json(
                conn,
                416,
                "Range Not Satisfiable",
                json!({"error":"bad_range", "length":total}),
            )?;
            conn.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{total}").parse().unwrap(),
            );
            return Ok(());
        }
        Some(Ok((start, end))) => (start, end, true),
        None => (0, total, false),
    };
    file.seek(SeekFrom::Start(start))?;
    let file = tokio::fs::File::from_std(file);
    let stream = ReaderStream::with_capacity(
        DownloadFile(tokio::io::AsyncReadExt::take(file, end - start)),
        256 * 1024,
    );
    let mut response = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, end - start)
        .header(header::CONNECTION, "close");
    if partial {
        response = response.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end - 1, total),
        );
    }
    *conn = response
        .body(Body::from_stream(stream))
        .map_err(std::io::Error::other)?;
    Ok(())
}

/// 单段 `Range: bytes=a-b` / `bytes=a-` / `bytes=-n`，按全长 `total` 解析成 `[start, end)`。
/// 多段或写法不认识时返回 `None`（按 RFC 9110 可以当没有 Range，回整个文件）；
/// 起点越过文件末尾时返回 `Some(Err(()))`（416）。
pub fn parse_range(v: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = v.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        if n == 0 || total == 0 {
            return Some(Err(()));
        }
        return Some(Ok((total.saturating_sub(n), total)));
    }
    let start: u64 = a.parse().ok()?;
    let end = if b.is_empty() {
        total
    } else {
        b.parse::<u64>().ok()?.saturating_add(1).min(total)
    };
    if start >= total || end <= start {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

fn respond_json(conn: &mut Response, code: u16, reason: &str, v: Value) -> std::io::Result<()> {
    let mut body = v.to_string().into_bytes();
    body.push(b'\n');
    respond(conn, code, reason, "application/json", body)
}

pub(super) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && s.is_char_boundary(i + 1)
            && s.is_char_boundary(i + 3)
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn admin(conn: &mut Response, ctx: &HttpContext, cmd: Command) -> std::io::Result<()> {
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

#[cfg(test)]
fn ready_response(ctx: &HttpContext) -> Response {
    let s = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let owner = s.executor.as_ref();
    let ready = ready_owner(&s, &ctx.files).is_some();
    json_response(
        if ready { 200 } else { 503 },
        json!({
            "ready": ready, "id": s.id,
            "owner": owner.map(|e| e.node), "round": owner.map(|e| e.round),
            "shutting_down": s.shutting_down,
            "vips": s.vips.iter().map(|(a,r)| json!({"address":a.to_string(),"token":r.token,"holder":r.holder.as_ref().map(|h|json!({"node":h.node,"round":h.round}))})).collect::<Vec<_>>(),
        }),
    )
}

#[cfg(test)]
pub(super) fn serve_test_readiness(listen: &str, ctx: Arc<HttpContext>) -> std::io::Result<()> {
    serve_router(
        listen,
        Router::new().route(
            "/readyz",
            axum::routing::get(move || {
                let ctx = ctx.clone();
                async move { ready_response(&ctx) }
            }),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::super::permission::{Permission, Phase};
    use super::super::state::Executor;
    use super::*;
    use std::io::Write;
    use std::time::Instant;

    fn test_context() -> Arc<HttpContext> {
        let dir = std::env::temp_dir().join(format!("http-axum-{}", uuid::Uuid::new_v4()));
        let files = FileService::new(dir).unwrap();
        let (exec, _) = channel();
        let (node, _) = channel();
        Arc::new(HttpContext {
            files,
            status: Arc::new(Mutex::new(NodeStatus::default())),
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
        catalog::handle(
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
        catalog::handle(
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
        catalog::handle(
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
            catalog::handle(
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

    // 使用生产连接配置，且每次只接一条连接，测试结束后回收运行时。
    fn exchange(app: Router, request: &[u8]) -> String {
        use std::net::TcpStream;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        thread::scope(|scope| {
            scope.spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                    let (conn, _) = listener.accept().await.unwrap();
                    tokio::time::timeout(Duration::from_secs(3), serve_connection(conn, app, true))
                        .await
                        .unwrap();
                });
            });
            let mut conn = TcpStream::connect(address).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            conn.write_all(request).unwrap();
            let mut response = String::new();
            conn.read_to_string(&mut response).unwrap();
            response
        })
    }

    #[test]
    fn protocol_limits_reject_conflicting_lengths_and_oversized_headers() {
        let response = exchange(
            Router::new(),
            b"POST /admin/catalog/current/freeze HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
        );
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        let request = format!(
            "GET /cluster HTTP/1.1\r\nHost: x\r\nX-Large: {}\r\n\r\n",
            "a".repeat(40 * 1024)
        );
        let response = exchange(Router::new(), request.as_bytes());
        assert!(response.starts_with("HTTP/1.1 431"), "{response}");
    }

    #[test]
    fn truncated_download_is_an_error_instead_of_clean_eof() {
        let path = std::env::temp_dir().join(format!("http-spool-{}", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        file.write_all(b"0123456789").unwrap();
        let truncator = file.try_clone().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut response = Response::new(Body::empty());
            respond_file(&mut response, file, None).unwrap();
            assert_eq!(response.headers()[header::CONTENT_LENGTH], "10");
            truncator.set_len(5).unwrap();
            let error = axum::body::to_bytes(response.into_body(), 100)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("下载暂存内容不完整"), "{error}");
        });
    }

    fn readiness(ctx: &HttpContext) -> (u16, Value) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let response = ready_response(ctx);
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap())
        })
    }

    #[test]
    fn readiness_requires_a_recovered_local_owner_and_live_serving_permission() {
        let dir = std::env::temp_dir().join(format!("http-ready-{}", uuid::Uuid::new_v4()));
        let files = FileService::new(dir.clone()).unwrap();
        let (exec, _exec_rx) = channel();
        let (node, _node_rx) = channel();
        let ctx = HttpContext {
            files: files.clone(),
            status: Arc::new(Mutex::new(NodeStatus::default())),
            exec: Mutex::new(exec),
            node: Mutex::new(node),
            client_addrs: HashMap::new(),
            wait_timeout: Duration::from_secs(1),
        };
        assert_eq!(readiness(&ctx).0, 503, "启动阶段不可就绪");
        {
            let mut s = ctx.status.lock().unwrap();
            s.id = 1;
            s.leader = 3;
            s.role = "Follower".into();
            s.executor = Some(Executor {
                node: 1,
                term: 1,
                round: 4,
                fenced: true,
            });
            s.executor_ready = true;
        }
        assert_eq!(readiness(&ctx).0, 503, "未绑定许可的旧协议不可持有 VIP");
        let permission = Arc::new(Permission::default());
        files.set_permission(permission.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        for phase in [Phase::Fencing, Phase::Execution] {
            assert!(permission.renew(4, phase, deadline));
            assert_eq!(readiness(&ctx).0, 503, "隔离/恢复阶段不可就绪");
        }
        assert!(permission.renew(4, Phase::Serving, deadline));
        let (code, body) = readiness(&ctx);
        assert_eq!(code, 200, "follower owner 即使没有可写磁带也应就绪");
        assert_eq!(body["ready"], true);
        assert_eq!(body["owner"], 1);
        assert_eq!(body["round"], 4);
        {
            ctx.status.lock().unwrap().executor_ready = false;
        }
        assert_eq!(readiness(&ctx).0, 503);
        ctx.status.lock().unwrap().executor_ready = true;
        ctx.status.lock().unwrap().executor.as_mut().unwrap().fenced = false;
        assert_eq!(readiness(&ctx).0, 503);
        ctx.status.lock().unwrap().executor.as_mut().unwrap().fenced = true;
        ctx.status.lock().unwrap().shutting_down = true;
        assert_eq!(readiness(&ctx).0, 503, "停机收尾仍有许可，但不应持有 VIP");
        ctx.status.lock().unwrap().shutting_down = false;
        ctx.status.lock().unwrap().id = 3;
        ctx.status.lock().unwrap().role = "Leader".into();
        assert_eq!(readiness(&ctx).0, 503, "控制 Leader 不等于设备 owner");
        ctx.status.lock().unwrap().id = 1;
        ctx.status.lock().unwrap().executor.as_mut().unwrap().round = 5;
        assert_eq!(readiness(&ctx).0, 503, "旧轮次许可不能授权新 owner");
        ctx.status.lock().unwrap().executor.as_mut().unwrap().round = 4;
        permission.close(4);
        assert_eq!(readiness(&ctx).0, 503, "关闭许可立即反映到 HTTP");
        assert!(permission.renew(
            5,
            Phase::Serving,
            Instant::now() + Duration::from_millis(30)
        ));
        ctx.status.lock().unwrap().executor.as_mut().unwrap().round = 5;
        assert_eq!(readiness(&ctx).0, 200);
        thread::sleep(Duration::from_millis(40));
        assert_eq!(readiness(&ctx).0, 503, "状态快照未刷新也不能延长许可");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn range_forms() {
        assert_eq!(parse_range("bytes=0-9", 100), Some(Ok((0, 10))));
        assert_eq!(parse_range("bytes=90-", 100), Some(Ok((90, 100))));
        assert_eq!(
            parse_range("bytes=95-200", 100),
            Some(Ok((95, 100))),
            "终点越过末尾就截到末尾"
        );
        assert_eq!(parse_range("bytes=-5", 100), Some(Ok((95, 100))));
        assert_eq!(parse_range("bytes=-500", 100), Some(Ok((0, 100))));
        assert_eq!(parse_range("bytes=100-", 100), Some(Err(())), "起点在末尾");
        assert_eq!(parse_range("bytes=5-2", 100), Some(Err(())));
        assert_eq!(parse_range("bytes=-0", 100), Some(Err(())));
        assert_eq!(parse_range("bytes=-5", 0), Some(Err(())));
        assert_eq!(parse_range("bytes=0-", 0), Some(Err(())));
        assert_eq!(parse_range("bytes=0-1,5-6", 100), None, "多段当没有 Range");
        assert_eq!(parse_range("items=0-1", 100), None);
    }
}
