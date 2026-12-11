//! HTTP 控制入口和按库选择目标后的单次转发。
//! 每次请求只选择一次目标；发送后无论何种错误都不重发请求体。
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderName, header},
    response::Response,
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::sync::Semaphore;

use super::http::{self, HttpContext};
use super::multilib::LibrariesConfig;
use super::node::SharedStatus;

mod control_only;
mod native_barrier;

/// 显式无业务模式仅提供本地控制观察。
pub use control_only::router as control_only_router;

const HOP: &str = "x-tapers-forwarded";

#[derive(Clone)]
struct Gateway {
    config: LibrariesConfig,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    requests: Arc<Semaphore>,
}

/// 原生初始化只开放 Raft 屏障与本节点证据查询。
pub fn serve_catalog_bootstrap(
    listen: &str,
    config: LibrariesConfig,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        catalog_bootstrap_router(config, libraries, gateway, peers),
    )
}

pub fn catalog_bootstrap_router(
    config: LibrariesConfig,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
) -> Router {
    Router::new()
        .fallback(dispatch_catalog_bootstrap)
        .with_state(Gateway {
            config,
            libraries,
            gateway,
            peers,
            requests: Arc::new(Semaphore::new(32)),
        })
}

async fn dispatch_catalog_bootstrap(State(g): State<Gateway>, mut req: Request) -> Response {
    const PREFIX: &str = "/admin/catalog/current";
    let path = req.uri().path();
    if req.method() == "GET" && path == "/cluster" {
        return cluster_response(&g.config, &g.gateway.status, |serial| {
            g.libraries.get(serial).map(|library| &library.status)
        });
    }
    if req.method() == "GET" && path == "/readyz" {
        return response(
            503,
            json!({"mode":"catalog_bootstrap","business_ready":false}),
        );
    }
    let Some((selector, action)) = path
        .strip_prefix("/libraries/")
        .and_then(|path| path.split_once('/'))
        .and_then(|(serial, path)| {
            path.strip_prefix("admin/catalog/current")
                .map(|action| (serial, action))
        })
    else {
        return response(404, json!({"error":"not_found"}));
    };
    let selector = http::percent_decode(selector);
    let Some(library) = g.config.resolve_library(&selector) else {
        return response(
            404,
            json!({"error":"library_not_found","library_id":selector}),
        );
    };
    let serial = &library.changer_serial;
    let ctx = g.libraries[serial].clone();
    if action == "/native-barrier" {
        let mut devices = library.drive_serials.clone();
        devices.push(serial.clone());
        devices.sort_unstable();
        return native_barrier::respond(serial, &g.peers, ctx, g.requests, req, Some(devices))
            .await;
    }
    let status = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let target = match (req.method().as_str(), action) {
        ("GET", "" | "/audit") => status.id,
        ("POST", "/quiesce" | "/freeze") => status.leader,
        _ => return response(404, json!({"error":"not_found"})),
    };
    if target != 0 && target == status.id {
        *req.uri_mut() = format!("{PREFIX}{action}").parse().unwrap();
        return http::dispatch_catalog_context(ctx, g.requests, req).await;
    }
    let Some(address) = g.peers.get(&target) else {
        return response(
            503,
            json!({"error":"not_serving","detail":"目录控制 Leader 未就绪"}),
        );
    };
    if req.headers().contains_key(HOP) {
        return response(
            503,
            json!({"error":"not_serving","detail":"目录控制 Leader 已变化"}),
        );
    }
    let Ok(permit) = g.requests.try_acquire_owned() else {
        return response(503, json!({"error":"http_busy"}));
    };
    let uri = format!(
        "/libraries/{}{PREFIX}{action}",
        crate::client::encode_query(serial)
    );
    *req.uri_mut() = uri.parse().unwrap();
    forward_request(req, address, permit, serial).await
}

/// FDB 模式只共享只读控制发现，不开放旧目录和文件写入路由。
pub fn control_router(
    config: LibrariesConfig,
    libraries: BTreeMap<String, SharedStatus>,
    gateway: SharedStatus,
) -> Router {
    let config = Arc::new(config);
    let libraries = Arc::new(libraries);
    Router::new().route(
        "/cluster",
        axum::routing::get(move || async move {
            cluster_response(&config, &gateway, |serial| libraries.get(serial))
        }),
    )
}

fn cluster_response<'a>(
    config: &LibrariesConfig,
    gateway: &SharedStatus,
    library_status: impl Fn(&str) -> Option<&'a SharedStatus>,
) -> Response {
    let status = gateway.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let libraries: Vec<_> = config
        .libraries
        .iter()
        .map(|library| {
            let status = library_status(&library.changer_serial)
                .map(|status| status.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .unwrap_or_default();
            super::management::library_inventory_view(
                &library.changer_serial,
                &library.drive_serials,
                &status,
            )
        })
        .collect();
    response(
        200,
        json!({"id":status.id,"role":status.role,"leader":status.leader,"term":status.term,"applied_index":status.applied_index,"default_library":config.default_library,"gateway":{"executor":status.executor.as_ref().map(|e|json!({"node":e.node,"round":e.round,"fenced":e.fenced})),"executor_ready":status.executor_ready},"vips":status.vips.iter().map(|(a,r)|json!({"address":a.to_string(),"token":r.token,"holder":r.holder.as_ref().map(|h|json!({"node":h.node,"round":h.round}))})).collect::<Vec<_>>(),"libraries":libraries}),
    )
}

fn response(code: u16, value: serde_json::Value) -> Response {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
}

/// 已选择目标的单次转发。调用方负责库作用域、环路检查与并发准入。
pub(super) async fn forward_request(
    mut req: Request,
    address: &str,
    permit: impl Send + Unpin + 'static,
    id: &str,
) -> Response {
    let read_only = req.method() == axum::http::Method::GET;
    strip_hop_headers(req.headers_mut());
    // 入口的 HTTP/1.1 连接已处理 100 Continue；owner 必须把它当作普通请求体。
    // 否则入口先发 100、owner 随后拒绝准入时，客户端会在发送正文中遇到断管。
    req.headers_mut().remove(header::EXPECT);
    req.headers_mut()
        .insert(HeaderName::from_static(HOP), "1".parse().unwrap());
    let connection = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect(address),
    )
    .await;
    let stream = match connection {
        Ok(Ok(s)) => s,
        _ => {
            return response(
                503,
                json!({"error":"not_serving","detail":"无法连接目标带库节点，请稍后重试","library_id":id}),
            );
        }
    };
    let handshake = tokio::time::timeout(
        Duration::from_secs(5),
        hyper::client::conn::http1::handshake(TokioIo::new(stream)),
    )
    .await;
    let (mut sender, connection) = match handshake {
        Ok(Ok(c)) => c,
        _ => {
            return response(
                503,
                json!({"error":"not_serving","detail":"目标节点连接未就绪"}),
            );
        }
    };
    tokio::spawn(async move {
        let _ = connection.await;
    });
    // 一旦调用 send_request，写入可能已到达 owner。失败必须返回结果未定。
    match sender.send_request(req).await {
        Ok(mut upstream) => {
            strip_hop_headers(upstream.headers_mut());
            let (parts, body) = upstream.into_parts();
            Response::from_parts(
                parts,
                Body::new(ProxyBody {
                    body,
                    _permit: permit,
                }),
            )
        }
        Err(_) if read_only => response(
            503,
            json!({"error":"read_unavailable","detail":"读取转发中断，请稍后重试","library_id":id}),
        ),
        Err(_) => response(
            504,
            json!({"error":"indeterminate","status":"indeterminate","detail":"转发连接中断，操作结果未定；请查询后决定是否重发","library_id":id}),
        ),
    }
}

fn strip_hop_headers(headers: &mut axum::http::HeaderMap) {
    if let Some(connection) = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    {
        for field in connection.split(',').map(str::trim) {
            if let Ok(name) = HeaderName::from_bytes(field.as_bytes()) {
                headers.remove(name);
            }
        }
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "te",
        "trailer",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

struct ProxyBody<P> {
    body: hyper::body::Incoming,
    _permit: P,
}
impl<P: Unpin> hyper::body::Body for ProxyBody<P> {
    type Data = axum::body::Bytes;
    type Error = hyper::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fdb_control_discovery_exposes_only_local_read_only_routes() {
        use super::super::node::NodeStatus;
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::sync::Mutex;
        let gateway = Arc::new(Mutex::new(NodeStatus {
            id: 2,
            leader: 1,
            ..Default::default()
        }));
        let changer = Arc::new(Mutex::new(NodeStatus {
            applied_index: 42,
            ..Default::default()
        }));
        let config = LibrariesConfig::parse(&json!({"default_library":"L", "libraries":[{"changer_serial":"L","drive_serials":["D"]}]})).unwrap();
        let router = control_router(config, BTreeMap::from([("L".into(), changer)]), gateway);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = runtime.spawn(async move { axum::serve(listener, router).await.unwrap() });
        for (method, path, expected) in [
            ("GET", "/cluster", 200),
            ("GET", "/admin/libraries", 404),
            ("POST", "/cluster", 405),
            ("PUT", "/files/test", 404),
            ("POST", "/admin/pools", 404),
            ("GET", "/admin/status", 404),
        ] {
            let mut stream = TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            write!(stream,"{method} {path} HTTP/1.1\r\nHost: local\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            let at = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let header = String::from_utf8_lossy(&bytes[..at]);
            assert_eq!(
                header
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u16>()
                    .unwrap(),
                expected,
                "{method} {path}"
            );
            if expected == 200 {
                let value: serde_json::Value = serde_json::from_slice(&bytes[at + 4..]).unwrap();
                assert_eq!(value["id"], 2);
                assert_eq!(value["libraries"][0]["changer_serial"], "L");
                assert_eq!(value["libraries"][0]["applied_index"], 42);
            }
        }
        server.abort();
    }

    #[test]
    fn native_barriers_are_bound_to_the_selected_library_and_local_physical_node() {
        use crate::daemon::{
            directory::Directory,
            files::{BatchPolicy, FileService},
            node::NodeStatus,
            state::{Command, ControlState},
        };
        use http_body_util::BodyExt;
        use std::sync::{Mutex, mpsc};
        let root = std::env::temp_dir().join(format!("native-barrier-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("directory.db");
        let mut directory = Directory::open(&path).unwrap();
        let mut ctl = ControlState::default();
        for (index, cmd) in [
            (1, Command::CatalogQuiesce),
            (2, Command::CatalogFreeze { quiesce_index: 1 }),
        ] {
            let outcome = ctl.apply(index, &cmd);
            directory.apply(index, &cmd, &outcome).unwrap();
        }
        let files =
            FileService::with_options(root.join("spool"), BatchPolicy::default(), Some(path))
                .unwrap();
        let (exec, execution) = mpsc::channel();
        let (node, received) = mpsc::channel();
        let ctx = Arc::new(HttpContext {
            files,
            status: Arc::new(Mutex::new(NodeStatus {
                id: 2,
                leader: 1,
                term: 7,
                role: "Follower".into(),
                applied_index: 2,
                catalog_quiesce_index: Some(1),
                catalog_frozen_index: Some(2),
                ..Default::default()
            })),
            exec: Mutex::new(exec),
            node: Mutex::new(node),
            client_addrs: HashMap::from([
                (1, "10.0.0.100:7401".into()),
                (2, "10.0.0.100:7401".into()),
                (3, "10.0.0.100:7401".into()),
            ]),
            wait_timeout: Duration::from_secs(1),
        });
        let g=Gateway{config:LibrariesConfig::parse(&json!({"default_library":"LIB-B","libraries":[{"changer_serial":"LIB-B","drive_serials":["D"]}]})).unwrap(),
            libraries:BTreeMap::from([("LIB-B".into(),ctx.clone())]),gateway:ctx.clone(),
            peers:HashMap::from([(1,"127.0.0.1:8011".into()),(2,"127.0.0.1:8012".into()),(3,"127.0.0.1:8013".into())]),requests:Arc::new(Semaphore::new(1))};
        let challenge = uuid::Uuid::new_v4();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let path = format!(
                "/libraries/LIB-B/admin/catalog/current/native-barrier?challenge={challenge}"
            );
            let mut replies = Vec::new();
            for id in [1, 2, 3] {
                {
                    let mut status = ctx.status.lock().unwrap();
                    status.id = id;
                    status.role = if id == 1 { "Leader" } else { "Follower" }.into();
                }
                let request = Request::builder().uri(&path).body(Body::empty()).unwrap();
                let response = dispatch_catalog_bootstrap(State(g.clone()), request).await;
                assert_eq!(response.status(), 200);
                let v: serde_json::Value = serde_json::from_slice(
                    &response.into_body().collect().await.unwrap().to_bytes(),
                )
                .unwrap();
                assert_eq!(v["node_id"], id);
                assert_eq!(v["library_serial"], "LIB-B");
                assert_eq!(v["devices"], json!(["D", "LIB-B"]));
                assert_eq!(v["members"][id.to_string()], g.peers[&id]);
                replies.push(v);
            }
            #[cfg(feature = "fdb")]
            {
                assert!(
                    crate::managed_catalog::verify_native_barriers("LIB-B", challenge, &replies)
                        .is_ok()
                );
                assert!(
                    crate::managed_catalog::verify_native_barriers("LIB-A", challenge, &replies)
                        .is_err()
                );
            }
            for query in [
                "".to_owned(),
                "?challenge=00000000-0000-0000-0000-000000000000".into(),
                format!("?challenge={challenge}&challenge={challenge}"),
                format!("?challenge={challenge}&extra=x"),
            ] {
                let request = Request::builder()
                    .uri(format!(
                        "/libraries/LIB-B/admin/catalog/current/native-barrier{query}"
                    ))
                    .body(Body::empty())
                    .unwrap();
                assert_eq!(
                    dispatch_catalog_bootstrap(State(g.clone()), request)
                        .await
                        .status(),
                    400
                );
            }
            let request = Request::builder()
                .method("POST")
                .uri(&path)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                dispatch_catalog_bootstrap(State(g.clone()), request)
                    .await
                    .status(),
                405
            );
            let request = Request::builder()
                .uri(&path)
                .header(header::CONTENT_LENGTH, "1")
                .body(Body::from("x"))
                .unwrap();
            assert_eq!(
                dispatch_catalog_bootstrap(State(g.clone()), request)
                    .await
                    .status(),
                400
            );
            let request = Request::builder()
                .uri(path.replace("LIB-B", "LIB-A"))
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                dispatch_catalog_bootstrap(State(g.clone()), request)
                    .await
                    .status(),
                404
            );
        });
        assert!(execution.try_recv().is_err());
        assert!(received.try_recv().is_err());
        drop(g);
        drop(ctx);
        drop(directory);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_broken_forwarded_write_is_indeterminate_and_is_never_sent_twice() {
        use std::io::Read;
        use std::sync::mpsc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (observed, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            loop {
                let mut byte = [0u8; 1];
                stream.read_exact(&mut byte).unwrap();
                bytes.push(byte[0]);
                if bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let mut body = [0u8; 4];
            stream.read_exact(&mut body).unwrap();
            observed
                .send((String::from_utf8(bytes).unwrap(), body))
                .unwrap();
            // 写入已经被接收；没有发送任何结论即断开。
            drop(stream);
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err());
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let request = Request::builder()
                .method("PUT")
                .uri("/v1/fdb/libraries/a/upload")
                .header("host", "vip")
                .header("content-length", "4")
                .header("expect", "100-continue")
                .body(Body::from("once"))
                .unwrap();
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            let response = forward_request(request, &addr, permit, "a").await;
            assert_eq!(response.status(), 504);
            use http_body_util::BodyExt;
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["error"],
                "indeterminate"
            );
        });
        let (headers, body) = rx.recv().unwrap();
        assert!(headers.starts_with("PUT /v1/fdb/libraries/a/upload HTTP/1.1"));
        assert!(
            !headers.to_ascii_lowercase().contains("expect:"),
            "网关已接受请求体后，转发给 owner 时不能再次使用延迟准入"
        );
        assert_eq!(&body, b"once");
        server.join().unwrap();
    }
}

/// 启动显式 control-only 观察接口。
pub fn serve_control_only(
    listen: &str,
    config: LibrariesConfig,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        control_only_router(config, libraries, gateway, peers),
    )
}

#[cfg(test)]
pub(crate) async fn native_barrier_test_adapter(
    serial: &str,
    members: &HashMap<u64, String>,
    ctx: Arc<HttpContext>,
) -> u16 {
    let request = Request::builder()
        .uri(format!(
            "/admin/catalog/native-barrier?challenge={}",
            uuid::Uuid::new_v4()
        ))
        .body(Body::empty())
        .unwrap();
    native_barrier::respond(
        serial,
        members,
        ctx,
        Arc::new(Semaphore::new(1)),
        request,
        None,
    )
    .await
    .status()
    .as_u16()
}
