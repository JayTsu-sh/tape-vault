//! Dedicated Unix ingress for authenticated physical I/E administration.

use crate::managed_catalog::{ActiveLibraryRoute, ManagedCatalog, SharedIeLayoutIntent};
use axum::body::Bytes;
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::{
    Router,
    routing::{get, post},
};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use uuid::Uuid;

const AUTH_TIMEOUT: Duration = Duration::from_secs(3);
const PRINCIPAL: &str = "x-tapers-principal";
const MAX_LAYOUT_INTENT_BYTES: usize = 64 * 1024;

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedIeGatewayConfig {
    listen: PathBuf,
    gateway_uid: u32,
    authorizer: PathBuf,
    authorizer_uid: u32,
    management_domain: Uuid,
}

impl SharedIeGatewayConfig {
    pub fn load(path: &FilePath) -> io::Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(8193)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "共享 I/E 网关配置过大",
            ));
        }
        let config: Self = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        if !config.listen.is_absolute()
            || !config.authorizer.is_absolute()
            || config.listen == config.authorizer
            || config.management_domain.is_nil()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "共享 I/E 网关 socket 或管理域无效",
            ));
        }
        Ok(config)
    }

    pub(crate) fn management_domain(&self) -> Uuid {
        self.management_domain
    }

    pub(crate) async fn authorize_layout_change(
        &self,
        principal: Uuid,
        serial: &str,
    ) -> crate::error::Result<()> {
        authorize_action(self, principal, serial, "configure_shared_ie")
            .await
            .map_err(|(_, code)| crate::error::TapeError::Refused {
                reason: format!("共享 I/E 布局变更授权未取得（{code}）"),
            })
    }
}

struct Context {
    config: SharedIeGatewayConfig,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    requests: Semaphore,
}

#[derive(Clone, Copy)]
struct PeerUid(u32);

struct SocketPath {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && (metadata.dev(), metadata.ino()) == self.identity
            && let Err(error) = std::fs::remove_file(&self.path)
        {
            log::warn!("清理共享 I/E 监听 socket {:?} 失败: {error}", self.path);
        }
    }
}

pub fn serve(
    config: SharedIeGatewayConfig,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    // Occupy the configured endpoint before committing its management domain.
    let listener = std::os::unix::net::UnixListener::bind(&config.listen)?;
    let metadata = std::fs::symlink_metadata(&config.listen)?;
    let socket_path = SocketPath {
        path: config.listen.clone(),
        identity: (metadata.dev(), metadata.ino()),
    };
    listener.set_nonblocking(true)?;
    let listener = {
        let _entered = runtime.enter();
        tokio::net::UnixListener::from_std(listener)?
    };
    runtime
        .block_on(catalog.bind_shared_ie_management_domain(config.management_domain))
        .map_err(io::Error::other)?;
    let gateway_uid = config.gateway_uid;
    let app = router(Arc::new(Context {
        config,
        catalog,
        routes,
        requests: Semaphore::new(32),
    }));
    std::thread::Builder::new()
        .name("ltfsd-ie-gateway".into())
        .spawn(move || {
            let _socket_path = socket_path;
            let app = app.layer(axum::Extension(PeerUid(gateway_uid)));
            runtime.block_on(async move {
                let connections = Arc::new(Semaphore::new(super::MAX_CONNECTIONS));
                loop {
                    match listener.accept().await {
                        Ok((conn, _)) => {
                            match conn.peer_cred() {
                                Ok(credentials) if credentials.uid() == gateway_uid => {}
                                Ok(_) => continue,
                                Err(error) => {
                                    log::warn!("共享 I/E 网关无法识别连接身份: {error}");
                                    continue;
                                }
                            }
                            let Ok(permit) = connections.clone().try_acquire_owned() else {
                                continue;
                            };
                            let app = app.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                super::serve_connection(conn, app, false).await;
                            });
                        }
                        Err(error) => {
                            log::warn!("共享 I/E 网关接受连接失败: {error}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        })?;
    Ok(())
}

fn router(ctx: Arc<Context>) -> Router {
    Router::new()
        .route("/libraries/{serial}/admin/shared-ie", get(inspect))
        .route(
            "/libraries/{serial}/admin/shared-ie/layout-intents",
            post(prepare_layout),
        )
        .with_state(ctx)
}

fn error(status: StatusCode, code: &'static str) -> Response {
    super::json_reply(status, json!({"error":code}))
}

fn canonical_uuid(text: &str) -> Option<Uuid> {
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
}

fn principal(headers: &HeaderMap) -> Option<Uuid> {
    let mut values = headers.get_all(PRINCIPAL).iter();
    let id = canonical_uuid(values.next()?.to_str().ok()?)?;
    values.next().is_none().then_some(id)
}

type Rejection = (StatusCode, &'static str);

fn request_principal(ctx: &Context, serial: &str, request: &Request) -> Result<Uuid, Rejection> {
    if !request
        .extensions()
        .get::<PeerUid>()
        .is_some_and(|uid| uid.0 == ctx.config.gateway_uid)
    {
        return Err((StatusCode::UNAUTHORIZED, "untrusted_gateway"));
    }
    let Some(principal) = principal(request.headers()) else {
        return Err((StatusCode::UNAUTHORIZED, "invalid_principal"));
    };
    let domain = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix("management_domain="))
        .and_then(canonical_uuid);
    if domain != Some(ctx.config.management_domain) {
        return Err((StatusCode::BAD_REQUEST, "management_domain_mismatch"));
    }
    if crate::managed_catalog::validate_physical_serial(serial).is_err() {
        return Err((StatusCode::BAD_REQUEST, "invalid_library_serial"));
    }
    Ok(principal)
}

async fn authorize_action(
    config: &SharedIeGatewayConfig,
    principal: Uuid,
    serial: &str,
    action: &'static str,
) -> Result<(), Rejection> {
    let decision = tokio::time::timeout(AUTH_TIMEOUT, authorize(config, principal, serial, action))
        .await
        .unwrap_or_else(|error| Err(io::Error::new(io::ErrorKind::TimedOut, error)));
    match decision {
        Ok(true) => Ok(()),
        Ok(false) => Err((StatusCode::FORBIDDEN, "shared_ie_forbidden")),
        Err(failure) => {
            log::warn!("带库 {serial} 的共享 I/E 授权 {action} 失败: {failure}");
            Err((StatusCode::SERVICE_UNAVAILABLE, "authorizer_unavailable"))
        }
    }
}

async fn inspect(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let principal = match request_principal(&ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "inspect_shared_ie").await
    {
        return error(status, code);
    }
    let Some(&route) = ctx.routes.get(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    match ctx
        .catalog
        .shared_ie_physical_view(&serial, route, ctx.config.management_domain)
        .await
    {
        Ok(value) => super::json_reply(StatusCode::OK, value),
        Err(error) => {
            log::warn!("查询带库 {serial} 的共享 I/E 状态失败: {error}");
            self::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "shared_ie_catalog_unavailable",
            )
        }
    }
}

async fn prepare_layout(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let principal = match request_principal(&ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "configure_shared_ie").await
    {
        return error(status, code);
    }
    let Some(&route) = ctx.routes.get(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    let Ok(Ok(body)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), MAX_LAYOUT_INTENT_BYTES),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_layout_intent_body");
    };
    let Ok(mut intent) = serde_json::from_slice::<SharedIeLayoutIntent>(&body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_layout_intent");
    };
    if intent.normalize().is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid_layout_intent");
    }
    match ctx
        .catalog
        .prepare_shared_ie_layout(
            &serial,
            route,
            ctx.config.management_domain,
            principal,
            intent,
        )
        .await
    {
        Ok(Some(receipt)) => super::json_reply(StatusCode::ACCEPTED, receipt),
        Ok(None) => error(StatusCode::CONFLICT, "layout_intent_conflict"),
        Err(failure) => {
            log::warn!("带库 {serial} 受理共享 I/E 布局申请失败: {failure}");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "shared_ie_catalog_unavailable",
            )
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    version: u8,
    check_id: Uuid,
    allow: bool,
}

struct AuthorizationConnection(tokio::task::JoinHandle<()>);

impl Drop for AuthorizationConnection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn authorize(
    config: &SharedIeGatewayConfig,
    principal: Uuid,
    serial: &str,
    action: &'static str,
) -> io::Result<bool> {
    let socket = UnixStream::connect(&config.authorizer)
        .await
        .map_err(|error| {
            io::Error::other(format!("连接授权服务 {:?}: {error}", config.authorizer))
        })?;
    if socket.peer_cred()?.uid() != config.authorizer_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "授权服务 UID 不匹配",
        ));
    }
    let (mut sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .map_err(|error| io::Error::other(format!("授权 HTTP 握手: {error}")))?;
    let _connection = AuthorizationConnection(tokio::spawn(async move {
        let _ = driver.await;
    }));
    let id = Uuid::new_v4();
    let body = json!({"version":1,"check_id":id,"principal":principal,
        "management_domain":config.management_domain,"action":action,
        "scopes":[{"library_serial":serial}]});
    let request = hyper::Request::post("/v1/authorize")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .map_err(io::Error::other)?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|error| io::Error::other(format!("提交授权请求 {id}: {error}")))?;
    if response.status() != StatusCode::OK {
        return Err(io::Error::other(format!(
            "授权请求 {id} 返回 HTTP {}",
            response.status()
        )));
    }
    let bytes = Limited::new(response.into_body(), 4096)
        .collect()
        .await
        .map_err(|error| io::Error::other(format!("读取授权请求 {id} 的响应: {error}")))?
        .to_bytes();
    let decision: Decision = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::other(format!("解析授权请求 {id} 的响应: {error}")))?;
    if decision.version != 1 || decision.check_id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("授权请求 {id} 的响应无法关联"),
        ));
    }
    Ok(decision.allow)
}

#[cfg(test)]
mod tests;
