//! HTTP 控制入口和按库选择目标后的单次转发。
//! 每次请求只选择一次目标；发送后无论何种错误都不重发请求体。
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::{
    Router,
    extract::{Request, State},
    http::header,
    response::Response,
};
use serde_json::json;
use tokio::sync::Semaphore;

use super::{plain_json as response, proxy::FORWARDED_HEADER, serve_router};
use crate::daemon::{multilib::LibrariesConfig, node::SharedStatus, runtime::RuntimeContext};

mod control_only;
mod native_barrier;

/// 显式无业务模式仅提供本地控制观察。
pub use control_only::router as control_only_router;

#[derive(Clone)]
struct Gateway {
    config: LibrariesConfig,
    libraries: BTreeMap<String, Arc<RuntimeContext>>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    requests: Arc<Semaphore>,
}

/// FDB 模式只共享只读控制发现，不开放旧目录和文件写入路由。
pub fn control_router(
    config: LibrariesConfig,
    libraries: BTreeMap<String, SharedStatus>,
    gateway: SharedStatus,
) -> Router {
    let registry = super::DynamicLibraryRegistry::from_control(
        config.default_library,
        config.libraries,
        libraries,
    );
    dynamic_control_router(registry, gateway)
}

/// 可热更新的 `/cluster` 控制发现路由；动态纳管新带库后无需重启即可反映最新列表。
pub fn dynamic_control_router(
    registry: super::DynamicLibraryRegistry,
    gateway: SharedStatus,
) -> Router {
    Router::new().route(
        "/cluster",
        axum::routing::get(move || {
            let registry = registry.clone();
            let gateway = gateway.clone();
            async move {
                let (default_library, libraries, statuses) = registry.control_snapshot();
                cluster_response_parts(
                    &default_library,
                    &libraries,
                    &gateway,
                    |serial| statuses.get(serial),
                    |serial| registry.library_name(serial),
                )
            }
        }),
    )
}

fn cluster_response_parts<'a>(
    default_library: &str,
    libraries: &[crate::daemon::multilib::LibraryConfig],
    gateway: &SharedStatus,
    library_status: impl Fn(&str) -> Option<&'a SharedStatus>,
    library_name: impl Fn(&str) -> Option<String>,
) -> Response {
    let status = gateway.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let libraries: Vec<_> = libraries
        .iter()
        .map(|library| {
            let status = library_status(&library.changer_serial)
                .map(|status| status.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .unwrap_or_default();
            let mut view = crate::daemon::management::library_inventory_view(
                &library.changer_serial,
                &library.drive_serials,
                &status,
            );
            if let Some(name) = library_name(&library.changer_serial) {
                view["name"] = json!(name);
            }
            view
        })
        .collect();
    response(
        200,
        json!({"id":status.id,"role":status.role,"leader":status.leader,"term":status.term,"applied_index":status.applied_index,"default_library":default_library,"gateway":{"executor":status.executor.as_ref().map(|e|json!({"node":e.node,"round":e.round,"fenced":e.fenced})),"executor_ready":status.executor_ready},"vips":status.vips.iter().map(|(a,r)|json!({"address":a.to_string(),"token":r.token,"holder":r.holder.as_ref().map(|h|json!({"node":h.node,"round":h.round}))})).collect::<Vec<_>>(),"libraries":libraries}),
    )
}

#[cfg(test)]
mod tests {
    use super::super::proxy::forward_request;
    use super::*;
    use axum::body::Body;
    use std::time::Duration;

    #[test]
    fn control_discovery_exposes_only_local_read_only_routes() {
        use crate::daemon::node::RaftNodeStatus;
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::sync::Mutex;
        let gateway = Arc::new(Mutex::new(RaftNodeStatus {
            id: 2,
            leader: 1,
            ..Default::default()
        }));
        let changer = Arc::new(Mutex::new(RaftNodeStatus {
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
    libraries: BTreeMap<String, Arc<RuntimeContext>>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
) -> std::io::Result<()> {
    serve_router(
        listen,
        control_only_router(config, libraries, gateway, peers),
    )
}
