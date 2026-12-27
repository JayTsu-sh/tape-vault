//! HTTP 监听和请求传输。各入口在自己的模块中组装路由。

use std::net::TcpListener;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::thread;
use std::time::Duration;

use axum::{Router, body::Body, http::header, response::Response};
#[cfg(feature = "fdb")]
use axum::{http::StatusCode, response::IntoResponse};
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use log::{info, warn};
#[cfg(feature = "fdb")]
use serde_json::Value;
use tokio::sync::Semaphore;

#[cfg(feature = "fdb")]
pub mod catalog;
pub mod control;
pub mod discover;
#[cfg(any(feature = "fdb", test))]
mod download;
#[cfg(feature = "fdb")]
mod drive_download;
#[cfg(feature = "fdb")]
pub mod onboard;
mod proxy;
pub mod registry;
pub use registry::DynamicLibraryRegistry;
#[cfg(feature = "fdb")]
mod replica_write;
pub mod s3;
#[cfg(feature = "fdb")]
pub mod shared_ie_gateway;
#[cfg(test)]
pub(super) mod test_readiness;
#[cfg(feature = "fdb")]
mod upload;
#[cfg(all(test, feature = "fdb"))]
pub(super) use upload::receive_stream;

const MAX_CONNECTIONS: usize = 256;
const MAX_BLOCKING_THREADS: usize = 40;

#[derive(Clone, Copy)]
enum ListenerKind {
    Native,
    #[cfg(feature = "fdb")]
    S3,
    #[cfg(feature = "fdb")]
    SharedIe,
}

pub(crate) fn serve_router(listen: &str, app: Router) -> std::io::Result<()> {
    serve_http_listener(listen, app, ListenerKind::Native)
}

#[cfg(feature = "fdb")]
pub(super) fn serve_s3_router(listen: &str, app: Router) -> std::io::Result<()> {
    // S3 SDK 对 x-amz-meta-* 的映射解析依赖小写字段名。
    serve_http_listener(listen, app, ListenerKind::S3)
}

fn serve_http_listener(listen: &str, app: Router, kind: ListenerKind) -> std::io::Result<()> {
    // 绑定与运行时创建在调用线程完成，启动失败仍同步返回给调用方。
    let listener = TcpListener::bind(listen)?;
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(MAX_BLOCKING_THREADS)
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
                        serve_connection(conn, app, kind).await;
                    });
                }
            });
        })?;
    Ok(())
}

async fn serve_connection(
    conn: impl tokio::io::AsyncRead
    + tokio::io::AsyncWrite
    + std::os::fd::AsRawFd
    + Unpin
    + Send
    + 'static,
    app: Router,
    kind: ListenerKind,
) {
    let mut http = hyper::server::conn::http1::Builder::new();
    http.keep_alive(false)
        .title_case_headers(matches!(kind, ListenerKind::Native))
        .max_buf_size(32 * 1024)
        .max_header_size(32 * 1024)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(30));
    let service = TowerToHyperService::new(app);
    #[cfg(feature = "fdb")]
    let service = {
        use hyper::service::{Service, service_fn};
        let peer = matches!(kind, ListenerKind::S3).then(|| s3::PutPeer(conn.as_raw_fd()));
        service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
            if let Some(peer) = peer
                && req.method() == hyper::Method::PUT
            {
                req.extensions_mut().insert(peer);
            }
            service.call(req)
        })
    };
    if let Err(e) = http.serve_connection(TokioIo::new(conn), service).await {
        warn!("HTTP 连接出错: {}", e);
    }
}

/// 许可随响应体一起存活，慢下载也计入并发上限。
struct PermitBody<B, P> {
    body: B,
    _permit: P,
}

fn with_permit<B, P>(body: B, permit: P) -> Body
where
    B: HttpBody<Data = axum::body::Bytes> + Send + Unpin + 'static,
    B::Error: Into<axum::BoxError>,
    P: Send + Unpin + 'static,
{
    Body::new(PermitBody {
        body,
        _permit: permit,
    })
}

impl<B: HttpBody + Unpin, P: Unpin> HttpBody for PermitBody<B, P> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

fn percent_decode(s: &str) -> String {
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

fn plain_json(code: u16, value: serde_json::Value) -> Response {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

#[cfg(feature = "fdb")]
fn json_reply(status: StatusCode, value: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        value.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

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
                    tokio::time::timeout(
                        Duration::from_secs(3),
                        serve_connection(conn, app, ListenerKind::Native),
                    )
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
}
