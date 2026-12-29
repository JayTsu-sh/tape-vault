//! Dedicated Unix ingress for authenticated physical I/E administration.

use crate::managed_catalog::{
    CatalogError, DoorRequest, DoorScope, HistoryReview, IntakeRequest, ManagedCatalog,
    MoveBatchScope, PrepareIntake, PrepareMoveBatch, RemovalReconciliation, SharedIeHandoffRequest,
    SharedIeLayoutIntent,
};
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
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use uuid::Uuid;

pub(in crate::daemon) const AUTH_TIMEOUT: Duration = Duration::from_secs(3);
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
    #[serde(skip)]
    local_root: Option<Uuid>,
}

impl SharedIeGatewayConfig {
    fn local(listen: PathBuf, management_domain: Uuid, operator: Uuid) -> io::Result<Self> {
        if !listen.is_absolute() {
            return Err(io::Error::other("内置共享 I/E 需要绝对 socket 路径"));
        }
        Ok(Self {
            listen,
            gateway_uid: 0,
            authorizer: PathBuf::new(),
            authorizer_uid: 0,
            management_domain,
            local_root: Some(operator),
        })
    }

    pub async fn load_offline(path: &FilePath, catalog: &ManagedCatalog) -> io::Result<Self> {
        Self::load(path, catalog, false)
            .await
            .map(|(config, _)| config)
    }

    async fn load(
        path: &FilePath,
        catalog: &ManagedCatalog,
        online: bool,
    ) -> io::Result<(Self, Option<Endpoint>)> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Local {
            listen: PathBuf,
            local_root: bool,
        }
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
        if let Ok(local) = serde_json::from_slice::<Local>(&bytes) {
            if !local.local_root
                || !local.listen.is_absolute()
                || !nix::unistd::Uid::effective().is_root()
            {
                return Err(io::Error::other(
                    "内置共享 I/E 仅允许 root 使用绝对 socket 路径",
                ));
            }
            let endpoint = online.then(|| Endpoint::bind(&local.listen)).transpose()?;
            let (domain, operator) = catalog
                .local_ie_identity(online)
                .await
                .map_err(io::Error::other)?;
            return Ok((Self::local(local.listen, domain, operator)?, endpoint));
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
        let endpoint = online.then(|| Endpoint::bind(&config.listen)).transpose()?;
        if online {
            catalog
                .bind_shared_ie_management_domain(config.management_domain)
                .await
                .map_err(io::Error::other)?;
        } else {
            catalog
                .check_external_ie_domain(config.management_domain)
                .await
                .map_err(io::Error::other)?;
        }
        Ok((config, endpoint))
    }

    pub(crate) fn inventory_policy(&self) -> (Uuid, bool) {
        (self.management_domain, self.local_root.is_some())
    }

    pub(crate) fn management_domain(&self) -> Uuid {
        self.management_domain
    }

    pub(crate) async fn authorize_move(
        &self,
        principal: Uuid,
        scope: &MoveBatchScope,
    ) -> crate::error::Result<bool> {
        self.authorize_media("move", principal, scope).await
    }

    pub(crate) async fn authorize_media(
        &self,
        action: &'static str,
        principal: Uuid,
        scope: &MoveBatchScope,
    ) -> crate::error::Result<bool> {
        match authorize_scopes(self, principal, action, std::slice::from_ref(scope)).await {
            Ok(()) => Ok(true),
            Err((StatusCode::FORBIDDEN, _)) => Ok(false),
            Err((_, code)) => Err(crate::error::TapeError::NotReady(format!(
                "共享出库授权不可用（{code}）"
            ))),
        }
    }

    pub(crate) async fn verify_issuance(
        &self,
        principal: Uuid,
        scope: Option<serde_json::Value>,
    ) -> crate::error::Result<bool> {
        let Some(scope) = scope else { return Ok(true) };
        match authorize_scopes(self, principal, "attest_new_ie_medium", &[scope]).await {
            Ok(()) => Ok(true),
            Err((StatusCode::FORBIDDEN, _)) => Ok(false),
            Err((_, code)) => Err(crate::error::TapeError::NotReady(format!(
                "入库来源核验不可用（{code}）"
            ))),
        }
    }

    pub(crate) async fn authorize_door(
        &self,
        principal: Uuid,
        action: &'static str,
        scope: &DoorScope,
    ) -> crate::error::Result<bool> {
        match authorize_scopes(self, principal, action, std::slice::from_ref(scope)).await {
            Ok(()) => Ok(true),
            Err((StatusCode::FORBIDDEN, _)) => Ok(false),
            Err((_, code)) => Err(crate::error::TapeError::NotReady(format!(
                "共享 I/E 站门授权不可用（{code}）"
            ))),
        }
    }

    async fn attest_layout_history(
        &self,
        principal: Uuid,
        serial: &str,
        intent: &SharedIeLayoutIntent,
    ) -> Result<(), Rejection> {
        if !intent.has_history_manifest() {
            return Ok(());
        }
        authorize_scopes(
            self,
            principal,
            "attest_ie_history_manifest",
            &[json!({"library_serial":serial,"request":intent})],
        )
        .await
    }

    pub(crate) async fn authorize_layout_change(
        &self,
        principal: Uuid,
        serial: &str,
        intent: &SharedIeLayoutIntent,
    ) -> crate::error::Result<()> {
        self.attest_layout_history(principal, serial, intent)
            .await
            .map_err(|(_, code)| crate::error::TapeError::Refused {
                reason: format!("未取得共享 I/E 历史清单见证（{code}）"),
            })?;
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
    registry: super::DynamicLibraryRegistry,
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

struct Endpoint(std::os::unix::net::UnixListener, SocketPath);

impl Endpoint {
    fn bind(path: &FilePath) -> io::Result<Self> {
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        let metadata = std::fs::symlink_metadata(path)?;
        let guard = SocketPath {
            path: path.to_owned(),
            identity: (metadata.dev(), metadata.ino()),
        };
        listener.set_nonblocking(true)?;
        Ok(Self(listener, guard))
    }
}

pub struct Gateway(SharedIeGatewayConfig, Endpoint);
impl Gateway {
    pub fn prepare(path: &FilePath, catalog: &ManagedCatalog) -> io::Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (config, endpoint) = rt.block_on(SharedIeGatewayConfig::load(path, catalog, true))?;
        Ok(Self(
            config,
            endpoint.expect("online gateway binds a socket"),
        ))
    }
    pub fn config(&self) -> SharedIeGatewayConfig {
        self.0.clone()
    }
    pub fn serve(
        self,
        catalog: Arc<ManagedCatalog>,
        registry: super::DynamicLibraryRegistry,
    ) -> io::Result<()> {
        let Self(config, Endpoint(listener, socket_path)) = self;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let listener = {
            let _entered = runtime.enter();
            tokio::net::UnixListener::from_std(listener)?
        };
        let gateway_uid = config.gateway_uid;
        let app = router(Arc::new(Context {
            config,
            catalog,
            registry,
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
                                    super::serve_connection(
                                        conn,
                                        app,
                                        super::ListenerKind::SharedIe,
                                    )
                                    .await;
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
}

async fn local_domain(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    if ctx.config.local_root.is_none() {
        return error(StatusCode::NOT_FOUND, "local_gateway_disabled");
    }
    if let Err((status, code)) = trusted_principal(&ctx, &request) {
        return error(status, code);
    }
    super::json_reply(
        StatusCode::OK,
        json!({"management_domain":ctx.config.management_domain}),
    )
}

fn router(ctx: Arc<Context>) -> Router {
    Router::new()
        .route("/admin/shared-ie/domain", get(local_domain))
        .route("/libraries/{serial}/admin/shared-ie", get(inspect))
        .route(
            "/libraries/{serial}/admin/shared-ie/layout-intents",
            post(prepare_layout),
        )
        .route(
            "/libraries/{serial}/admin/shared-ie/media-history",
            post(review_history),
        )
        .route("/admin/ie-intakes/prepare", post(prepare_intake))
        .route(
            "/libraries/{serial}/admin/tapes/{barcode}/intake/prepare",
            post(prepare_scoped_intake),
        )
        .route("/admin/move-batches/prepare", post(prepare_batch))
        .route("/admin/move-batches", post(submit_batch))
        .route("/admin/move-batches/{batch}", get(read_batch))
        .route("/admin/move-batches/{batch}/cancel", post(cancel_batch))
        .route("/admin/move-batches/{batch}/items/{item}", get(read_batch))
        .route(
            "/admin/move-batches/{batch}/items/{item}/cancel",
            post(cancel_batch),
        )
        .route("/libraries/{serial}/admin/ie-pickups", post(request_pickup))
        .route(
            "/libraries/{serial}/admin/ie-deposits",
            post(request_deposit),
        )
        .route(
            "/libraries/{serial}/admin/ie-door-operations/{operation}",
            get(door_status),
        )
        .route(
            "/libraries/{serial}/admin/tapes/{barcode}/intake",
            post(request_intake),
        )
        .route(
            "/libraries/{serial}/admin/ie-intakes/{operation}",
            get(intake_status),
        )
        .route(
            "/libraries/{serial}/admin/ie-intakes/{operation}/cancel",
            post(intake_status),
        )
        .route(
            "/libraries/{serial}/admin/shared-ie/handoff-manifests",
            post(prepare_handoff_manifest),
        )
        .route(
            "/libraries/{serial}/admin/ie-reconciliations/{case}/removals",
            post(request_inspect_remove),
        )
        .route(
            "/libraries/{serial}/admin/tapes/{barcode}/return",
            post(request_return),
        )
        .route(
            "/libraries/{serial}/admin/ie-reconciliations",
            post(reconcile_removal),
        )
        .route(
            "/libraries/{serial}/admin/ie-reconciliations/{case}/restore-pickup",
            post(restore_pickup),
        )
        .route(
            "/libraries/{serial}/admin/legacy-drive-exports/{operation}/reconciliation",
            post(reconcile_legacy_export),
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

fn trusted_principal(ctx: &Context, request: &Request) -> Result<Uuid, Rejection> {
    if !request
        .extensions()
        .get::<PeerUid>()
        .is_some_and(|uid| uid.0 == ctx.config.gateway_uid)
    {
        return Err((StatusCode::UNAUTHORIZED, "untrusted_gateway"));
    }
    if let Some(root) = ctx.config.local_root {
        if request.headers().contains_key(PRINCIPAL) {
            return Err((StatusCode::UNAUTHORIZED, "invalid_principal"));
        }
        return Ok(root);
    }
    let Some(principal) = principal(request.headers()) else {
        return Err((StatusCode::UNAUTHORIZED, "invalid_principal"));
    };
    Ok(principal)
}

fn request_principal(ctx: &Context, serial: &str, request: &Request) -> Result<Uuid, Rejection> {
    let principal = trusted_principal(ctx, request)?;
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
    authorize_scopes(
        config,
        principal,
        action,
        &[MoveBatchScope {
            library_serial: serial.to_owned(),
            logical_library: None,
        }],
    )
    .await
}

async fn authorize_scopes<T: Serialize + Sync>(
    config: &SharedIeGatewayConfig,
    principal: Uuid,
    action: &'static str,
    scopes: &[T],
) -> Result<(), Rejection> {
    if let Some(root) = config.local_root {
        // Local administrative authority never certifies physical evidence.
        return if principal == root
            && matches!(
                action,
                "inspect_shared_ie"
                    | "configure_shared_ie"
                    | "handoff_shared_ie"
                    | "reconcile_shared_ie"
                    | "move"
                    | "query_move"
                    | "cancel_move"
                    | "pickup"
                    | "deposit"
                    | "inspect_remove"
                    | "intake"
                    | "cancel_intake"
            ) {
            Ok(())
        } else {
            Err((StatusCode::FORBIDDEN, "shared_ie_forbidden"))
        };
    }
    let decision = tokio::time::timeout(AUTH_TIMEOUT, authorize(config, principal, action, scopes))
        .await
        .unwrap_or_else(|error| Err(io::Error::new(io::ErrorKind::TimedOut, error)));
    match decision {
        Ok(true) => Ok(()),
        Ok(false) => Err((StatusCode::FORBIDDEN, "shared_ie_forbidden")),
        Err(failure) => {
            log::warn!("共享 I/E 授权 {action} 失败: {failure}");
            Err((StatusCode::SERVICE_UNAVAILABLE, "authorizer_unavailable"))
        }
    }
}

async fn shared_ie_read_route(
    ctx: &Context,
    serial: &str,
) -> Result<crate::managed_catalog::ActiveLibraryRoute, Rejection> {
    match ctx.catalog.get_active_managed_library(serial).await {
        Ok(Some((library, route)))
            if library.changer_serial == serial && library.namespace == route.route.namespace =>
        {
            Ok(route)
        }
        Ok(None) => ctx
            .registry
            .route(serial)
            .ok_or((StatusCode::NOT_FOUND, "library_not_found")),
        Ok(Some(_)) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "shared_ie_catalog_unavailable",
        )),
        Err(error) => {
            log::warn!("查询带库 {serial} 的共享 I/E 目录失败: {error}");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "shared_ie_catalog_unavailable",
            ))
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
    let route = match shared_ie_read_route(&ctx, &serial).await {
        Ok(route) => route,
        Err((status, code)) => return error(status, code),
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
    let Some(route) = ctx.registry.route(&serial) else {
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
    if let Err((status, code)) = ctx
        .config
        .attest_layout_history(principal, &serial, &intent)
        .await
    {
        return error(status, code);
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

async fn review_history(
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
    let Some(route) = ctx.registry.route(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "review_ie_history").await
    {
        return error(status, code);
    }
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_history");
    };
    let Ok(input) = serde_json::from_slice::<HistoryReview>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_history");
    };
    let evidence = json!({"library_serial":serial,"request":input});
    if let Err((status, code)) =
        authorize_scopes(&ctx.config, principal, "attest_ie_history", &[evidence]).await
    {
        return error(status, code);
    }
    match ctx
        .catalog
        .review_ie_history(
            &serial,
            route,
            ctx.config.management_domain,
            principal,
            &input,
        )
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
        Err(failure) => door_error(&serial, input.request_id, "review_history", failure),
    }
}

async fn prepare_handoff_manifest(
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
    let Some(route) = ctx.registry.route(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "handoff_shared_ie").await
    {
        return error(status, code);
    }
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), MAX_LAYOUT_INTENT_BYTES),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_handoff_manifest");
    };
    let Ok(input) = serde_json::from_slice::<SharedIeHandoffRequest>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_handoff_manifest");
    };
    match ctx
        .catalog
        .prepare_shared_ie_handoff(
            &serial,
            route,
            ctx.config.management_domain,
            principal,
            &input,
        )
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::ACCEPTED, receipt),
        Err(failure) => door_error(&serial, input.release, "prepare_handoff", failure),
    }
}

async fn request_pickup(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    request_door(&ctx, &serial, request, true, None).await
}

async fn request_deposit(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    request_door(&ctx, &serial, request, false, None).await
}

async fn restore_pickup(
    State(ctx): State<Arc<Context>>,
    Path((serial, case)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    use crate::managed_catalog::RestorePickupReconciliation;
    let principal = match request_principal(&ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Some(route) = ctx.registry.route(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "reconcile_shared_ie").await
    {
        return error(status, code);
    }
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_reconciliation");
    };
    let Ok(input) = serde_json::from_slice::<RestorePickupReconciliation>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_reconciliation");
    };
    match ctx
        .catalog
        .restore_ie_pickup(
            ctx.config.management_domain,
            &serial,
            route,
            principal,
            case,
            &input,
        )
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
        Err(failure) => door_error(&serial, input.request_id, "restore_pickup", failure),
    }
}

async fn reconcile_legacy_export(
    State(ctx): State<Arc<Context>>,
    Path((serial, operation)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    use crate::managed_catalog::LegacyMoveReconciliation;
    let principal = match request_principal(&ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Some(route) = ctx.registry.route(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "reconcile_shared_ie").await
    {
        return error(status, code);
    }
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_legacy_move_reconciliation",
        );
    };
    let Ok(input) = serde_json::from_slice::<LegacyMoveReconciliation>(&bytes) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_legacy_move_reconciliation",
        );
    };
    let domain = ctx.config.management_domain;
    let evidence = match ctx
        .catalog
        .inspect_legacy_move_reconciliation(domain, principal, &serial, route, operation, &input)
        .await
    {
        Ok(evidence) => evidence,
        Err(failure) => return door_error(&serial, operation, "preview_legacy", failure),
    };
    if let Err((status, code)) = authorize_scopes(
        &ctx.config,
        principal,
        "attest_legacy_drive_export",
        &[&evidence],
    )
    .await
    {
        return error(status, code);
    }
    match ctx
        .catalog
        .settle_attested_legacy_move(domain, principal, &serial, route, &input, &evidence)
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
        Err(failure) => door_error(&serial, operation, "settle_legacy", failure),
    }
}

async fn reconcile_removal(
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
    let Some(route) = ctx.registry.route(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_reconciliation");
    };
    use crate::managed_catalog::{
        ExportPickupPreview, ExportPickupReconciliation, ExportPositionReview, InboundPreview,
        InboundReconciliation,
    };
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Reconciliation {
        Removal(RemovalReconciliation),
        UnconfirmedExport(ExportPickupReconciliation),
        VerifyExport(ExportPositionReview),
        Inbound(InboundReconciliation),
    }
    let Ok(input) = serde_json::from_slice::<Reconciliation>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_reconciliation");
    };
    if let Err((status, code)) =
        authorize_action(&ctx.config, principal, &serial, "reconcile_shared_ie").await
    {
        return error(status, code);
    }
    let domain = ctx.config.management_domain;
    let input = match input {
        Reconciliation::Removal(input) => input,
        Reconciliation::Inbound(input) => {
            let evidence = match ctx
                .catalog
                .preview_inbound_reconciliation(domain, principal, &serial, route, &input)
                .await
            {
                Ok(InboundPreview::Settled(receipt)) => {
                    return super::json_reply(StatusCode::OK, receipt);
                }
                Ok(InboundPreview::Pending(evidence)) => evidence,
                Err(failure) => {
                    return door_error(&serial, input.request_id, "preview_inbound", failure);
                }
            };
            if let Err((status, code)) =
                authorize_scopes(&ctx.config, principal, "attest_ie_inbound", &[&*evidence]).await
            {
                return error(status, code);
            }
            return match ctx
                .catalog
                .settle_inbound_reconciliation(domain, principal, route, &evidence)
                .await
            {
                Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
                Err(failure) => door_error(&serial, input.request_id, "settle_inbound", failure),
            };
        }
        Reconciliation::VerifyExport(input) => {
            let evidence = json!({"library_serial":serial,"request":input});
            if let Err((status, code)) =
                authorize_scopes(&ctx.config, principal, "verify_export", &[evidence]).await
            {
                return error(status, code);
            }
            return match ctx
                .catalog
                .verify_export_position(domain, principal, &serial, route, &input)
                .await
            {
                Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
                Err(failure) => door_error(&serial, input.request_id, "verify_export", failure),
            };
        }
        Reconciliation::UnconfirmedExport(input) => {
            let evidence = match ctx
                .catalog
                .preview_export_pickup_reconciliation(domain, principal, &serial, route, &input)
                .await
            {
                Ok(ExportPickupPreview::Settled(receipt)) => {
                    return super::json_reply(StatusCode::OK, receipt);
                }
                Ok(ExportPickupPreview::Pending(evidence)) => evidence,
                Err(failure) => {
                    return door_error(&serial, input.request_id, "preview_pickup", failure);
                }
            };
            if let Err((status, code)) = authorize_scopes(
                &ctx.config,
                principal,
                "attest_shared_ie_export_pickup",
                &[&*evidence],
            )
            .await
            {
                return error(status, code);
            }
            return match ctx
                .catalog
                .settle_export_pickup_reconciliation(domain, principal, route, &evidence)
                .await
            {
                Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
                Err(failure) => door_error(&serial, input.request_id, "settle_pickup", failure),
            };
        }
    };
    match ctx
        .catalog
        .reconcile_ie_removal(
            ctx.config.management_domain,
            &serial,
            route,
            principal,
            &input,
        )
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
        Err(failure) => door_error(&serial, input.request_id, "settle_removal", failure),
    }
}

async fn request_inspect_remove(
    State(ctx): State<Arc<Context>>,
    Path((serial, case)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    request_door(&ctx, &serial, request, false, Some(case)).await
}

async fn request_door(
    ctx: &Context,
    serial: &str,
    request: Request,
    pickup: bool,
    case: Option<Uuid>,
) -> Response {
    let principal = match request_principal(ctx, serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Some(route) = ctx.registry.route(serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_door_request");
    };
    let Ok(mut input) = serde_json::from_slice::<DoorRequest>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_door_request");
    };
    if input.case.is_some() && input.case != case {
        return error(StatusCode::BAD_REQUEST, "invalid_door_request");
    }
    input.case = case;
    if !input.valid(pickup) {
        return error(StatusCode::BAD_REQUEST, "invalid_door_request");
    }
    let task = match ctx
        .catalog
        .door_request_preview(
            ctx.config.management_domain,
            serial,
            route,
            principal,
            &input,
        )
        .await
    {
        Ok(task) => task,
        Err(failure) => {
            return unscoped_door_error(serial, input.request_id, "preview_door", failure);
        }
    };
    if let Err((status, code)) = authorize_scopes(
        &ctx.config,
        principal,
        task.action(),
        std::slice::from_ref(&task.scope),
    )
    .await
    {
        return error(status, code);
    }
    if case.is_some()
        && let Err((status, code)) = authorize_scopes(
            &ctx.config,
            principal,
            "pickup",
            std::slice::from_ref(&task.scope),
        )
        .await
    {
        return error(status, code);
    }
    match ctx.catalog.request_ie_door(route, &task).await {
        Ok(receipt) => super::json_reply(StatusCode::ACCEPTED, receipt),
        Err(failure) => door_error(serial, input.request_id, "request_door", failure),
    }
}

async fn door_status(
    State(ctx): State<Arc<Context>>,
    Path((serial, operation)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    let principal = match request_principal(&ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let route = match shared_ie_read_route(&ctx, &serial).await {
        Ok(route) => route,
        Err((status, code)) => return error(status, code),
    };
    let task = match ctx
        .catalog
        .ie_door_status(
            ctx.config.management_domain,
            &serial,
            route,
            principal,
            operation,
        )
        .await
    {
        Ok(Some(task)) => task,
        Ok(None) => return error(StatusCode::NOT_FOUND, "door_operation_not_found"),
        Err(failure) => return unscoped_door_error(&serial, operation, "door_status", failure),
    };
    if let Err((status, code)) = authorize_scopes(
        &ctx.config,
        principal,
        task.action(),
        std::slice::from_ref(&task.scope),
    )
    .await
    {
        return error(status, code);
    }
    super::json_reply(StatusCode::OK, task.receipt())
}

// A failed lookup cannot establish the station or logical scope needed for
// authorization. Log the original cause but withhold the conflict category.
fn unscoped_door_error(serial: &str, id: Uuid, stage: &str, failure: CatalogError) -> Response {
    let response = door_error(serial, id, stage, failure);
    if response.status() == StatusCode::CONFLICT {
        return error(StatusCode::CONFLICT, "shared_ie_door_conflict");
    }
    response
}

fn door_error(serial: &str, id: Uuid, stage: &str, failure: CatalogError) -> Response {
    log::warn!("共享 I/E 操作 {id} 目标 {serial:?} 阶段 {stage} 失败 {failure}");
    let (code, retryable) = match failure.domain() {
        CatalogError::IntakeLibraryMismatch => ("intake_library_mismatch", false),
        CatalogError::IdempotencyMismatch => ("shared_ie_request_conflict", false),
        CatalogError::OwnerFenced => ("shared_ie_owner_unverified", true),
        CatalogError::PoolBusy => ("shared_ie_busy", true),
        CatalogError::Invalid(_) | CatalogError::HomeConflict => ("shared_ie_door_conflict", false),
        _ => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "shared_ie_catalog_unavailable",
            );
        }
    };
    super::json_reply(
        StatusCode::CONFLICT,
        json!({"error":code,"retryable":retryable}),
    )
}

async fn request_intake(
    State(ctx): State<Arc<Context>>,
    Path((serial, barcode)): Path<(String, String)>,
    request: Request,
) -> Response {
    request_ie_inbound(&ctx, serial, barcode, request, false).await
}

async fn request_return(
    State(ctx): State<Arc<Context>>,
    Path((serial, barcode)): Path<(String, String)>,
    request: Request,
) -> Response {
    request_ie_inbound(&ctx, serial, barcode, request, true).await
}

async fn request_ie_inbound(
    ctx: &Context,
    serial: String,
    barcode: String,
    request: Request,
    returning: bool,
) -> Response {
    let principal = match request_principal(ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Some(route) = ctx.registry.route(&serial) else {
        return error(StatusCode::NOT_FOUND, "library_not_found");
    };
    let Ok(Ok(bytes)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_intake");
    };
    let Ok(mut input) = serde_json::from_slice::<IntakeRequest>(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_intake");
    };
    let valid_version = match input.version {
        None | Some(1) => input.management_domain.is_none() && input.source_proofs.is_none(),
        Some(2) => {
            !returning
                && input.management_domain == Some(ctx.config.management_domain)
                && input.source_proofs.as_ref().is_some_and(|proofs| {
                    proofs.len() == 1 && proofs.get(&barcode).is_some_and(|id| !id.is_nil())
                })
        }
        _ => false,
    };
    if !valid_version
        || returning != input.handoff_generation.is_some()
        || returning == input.deposit_generation.is_some()
        || input.deposit_generation.is_some_and(|id| id.is_nil())
    {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_intake");
    }
    if input.version == Some(1) {
        input.version = None
    }
    let intake = match ctx
        .catalog
        .ie_intake_preview(
            &serial,
            route,
            ctx.config.management_domain,
            principal,
            &barcode,
            &input,
        )
        .await
    {
        Ok(intake) => intake,
        Err(failure) => {
            let scope = MoveBatchScope {
                library_serial: serial.clone(),
                logical_library: input.logical_library,
            };
            if let Err((status, code)) = authorize_scopes(
                &ctx.config,
                principal,
                if returning { "move" } else { "intake" },
                &[scope],
            )
            .await
            {
                return error(status, code);
            }
            return door_error(&serial, input.request_id, "preview_intake", failure);
        }
    };
    if let Err((status, code)) = authorize_scopes(
        &ctx.config,
        principal,
        intake.action(),
        std::slice::from_ref(intake.scope()),
    )
    .await
    {
        return error(status, code);
    }
    if let Some(scope) = intake.issuance_scope()
        && let Err((status, code)) =
            authorize_scopes(&ctx.config, principal, "attest_new_ie_medium", &[scope]).await
    {
        return error(status, code);
    }
    match ctx.catalog.request_ie_intake(route, &intake).await {
        Ok(receipt) => super::json_reply(StatusCode::ACCEPTED, receipt),
        Err(failure) => door_error(&serial, input.request_id, "request_intake", failure),
    }
}

async fn intake_status(
    State(ctx): State<Arc<Context>>,
    Path((serial, operation)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    let principal = match request_principal(&ctx, &serial, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let cancel = request.method() == axum::http::Method::POST;
    let route = if cancel {
        let Some(route) = ctx.registry.route(&serial) else {
            return error(StatusCode::NOT_FOUND, "library_not_found");
        };
        route
    } else {
        match shared_ie_read_route(&ctx, &serial).await {
            Ok(route) => route,
            Err((status, code)) => return error(status, code),
        }
    };
    let intake = match ctx
        .catalog
        .ie_intake_status(
            &serial,
            route,
            ctx.config.management_domain,
            principal,
            operation,
        )
        .await
    {
        Ok(Some(intake)) => intake,
        Ok(None) => return error(StatusCode::NOT_FOUND, "intake_not_found"),
        Err(failure) => return unscoped_door_error(&serial, operation, "intake_status", failure),
    };
    if let Err((status, code)) = authorize_scopes(
        &ctx.config,
        principal,
        intake.action(),
        std::slice::from_ref(intake.scope()),
    )
    .await
    {
        return error(status, code);
    }
    if cancel {
        if let Err((status, code)) = authorize_scopes(
            &ctx.config,
            principal,
            "cancel_intake",
            std::slice::from_ref(intake.scope()),
        )
        .await
        {
            return error(status, code);
        }
        return match ctx.catalog.cancel_intake_claim(route, &intake).await {
            Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
            Err(failure) => door_error(&serial, operation, "cancel_intake", failure),
        };
    }
    super::json_reply(StatusCode::OK, intake.receipt())
}

fn move_batch_error(failure: CatalogError) -> Response {
    match failure.domain() {
        CatalogError::IdempotencyMismatch => error(StatusCode::CONFLICT, "move_request_conflict"),
        CatalogError::OwnerFenced => error(StatusCode::CONFLICT, "move_source_changed"),
        CatalogError::Invalid(_) => error(StatusCode::BAD_REQUEST, "invalid_move_batch"),
        _ => {
            log::warn!("共享 I/E MOVE 批次失败: {failure}");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "shared_ie_catalog_unavailable",
            )
        }
    }
}

async fn prepare_scoped_intake(
    State(ctx): State<Arc<Context>>,
    Path((serial, barcode)): Path<(String, String)>,
    request: Request,
) -> Response {
    if let Err((status, code)) = request_principal(&ctx, &serial, &request) {
        return error(status, code);
    }
    prepare_inbound(&ctx, request, Some((serial, barcode))).await
}

async fn prepare_intake(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    prepare_inbound(&ctx, request, None).await
}

async fn prepare_inbound(
    ctx: &Context,
    request: Request,
    path: Option<(String, String)>,
) -> Response {
    let principal = match trusted_principal(ctx, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Ok(Ok(body)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), 4096),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_intake");
    };
    let Ok(request) = serde_json::from_slice::<PrepareIntake>(&body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_ie_intake");
    };
    if request.management_domain != ctx.config.management_domain {
        return error(StatusCode::BAD_REQUEST, "management_domain_mismatch");
    }
    let routes = ctx.registry.routes_snapshot();
    let scope = match ctx.catalog.intake_scope(&routes, &request).await {
        Ok(scope) => scope,
        Err(e) => {
            return unscoped_door_error(
                &request.library,
                request.request_id,
                "resolve_intake_scope",
                e,
            );
        }
    };
    if path.is_some_and(|(serial, barcode)| {
        scope.library_serial != serial || request.barcode != barcode
    }) {
        return error(StatusCode::BAD_REQUEST, "intake_scope_mismatch");
    }
    if let Err((status, code)) = authorize_scopes(
        &ctx.config,
        principal,
        "intake",
        std::slice::from_ref(&scope),
    )
    .await
    {
        return error(status, code);
    }
    match ctx
        .catalog
        .prepare_intake(&routes, principal, &request, &scope)
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
        Err(e) => door_error(
            &scope.library_serial,
            request.request_id,
            "prepare_intake",
            e,
        ),
    }
}

async fn prepare_batch(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    let principal = match trusted_principal(&ctx, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Ok(Ok(body)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), MAX_LAYOUT_INTENT_BYTES),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch");
    };
    let Ok(mut request) = serde_json::from_slice::<PrepareMoveBatch>(&body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch");
    };
    if request.management_domain != ctx.config.management_domain {
        return error(StatusCode::BAD_REQUEST, "management_domain_mismatch");
    }
    if request.normalize().is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch");
    }
    let routes = ctx.registry.routes_snapshot();
    let preview = match ctx
        .catalog
        .preview_move_batch(&routes, principal, &request)
        .await
    {
        Ok(preview) => preview,
        Err(failure) => return move_batch_error(failure),
    };
    let mut denied = BTreeSet::new();
    let scopes = preview.scopes().into_iter().collect::<Vec<_>>();
    let explicit_logical = request
        .library
        .as_ref()
        .is_some_and(|name| !routes.contains_key(name));
    if explicit_logical && scopes.is_empty() {
        return error(StatusCode::FORBIDDEN, "shared_ie_forbidden");
    }
    if preview.replay || explicit_logical {
        if !scopes.is_empty()
            && let Err((status, code)) =
                authorize_scopes(&ctx.config, principal, "move", &scopes).await
        {
            return error(status, code);
        }
    } else {
        for scope in scopes {
            match authorize_scopes(&ctx.config, principal, "move", std::slice::from_ref(&scope))
                .await
            {
                Ok(()) => {}
                Err((StatusCode::FORBIDDEN, _)) => {
                    denied.insert(scope);
                }
                Err((status, code)) => return error(status, code),
            }
        }
    }
    match ctx
        .catalog
        .prepare_move_batch(&routes, principal, &request, &preview, &denied)
        .await
    {
        Ok(receipt) => super::json_reply(StatusCode::OK, receipt),
        Err(failure) => move_batch_error(failure),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmitMoveBatch {
    management_domain: Uuid,
    request_id: Uuid,
    barcodes: Vec<String>,
    location: String,
    library: Option<String>,
    pool: Option<Uuid>,
    #[serde(default)]
    source_proofs: BTreeMap<String, Uuid>,
}

async fn submit_batch(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    let principal = match trusted_principal(&ctx, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let Ok(Ok(body)) = tokio::time::timeout(
        AUTH_TIMEOUT,
        axum::body::to_bytes(request.into_body(), MAX_LAYOUT_INTENT_BYTES),
    )
    .await
    else {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch");
    };
    let Ok(wire) = serde_json::from_slice::<SubmitMoveBatch>(&body) else {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch");
    };
    let mut request = PrepareMoveBatch {
        management_domain: wire.management_domain,
        request_id: wire.request_id,
        barcodes: wire.barcodes,
        location: wire.location,
        library: wire.library,
        pool: wire.pool,
    };
    if request.management_domain != ctx.config.management_domain {
        return error(StatusCode::BAD_REQUEST, "management_domain_mismatch");
    }
    if request.normalize().is_err() {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch");
    }
    let preview = match ctx
        .catalog
        .preview_prepared_move_batch(principal, &request)
        .await
    {
        Ok(preview) => preview,
        Err(failure) => return move_batch_error(failure),
    };
    let scopes = preview.scopes().into_iter().collect::<Vec<_>>();
    if !scopes.is_empty()
        && let Err((status, code)) = authorize_scopes(&ctx.config, principal, "move", &scopes).await
    {
        return error(status, code);
    }
    match ctx
        .catalog
        .submit_move_batch(
            &ctx.registry.routes_snapshot(),
            principal,
            &request,
            &preview,
            &wire.source_proofs,
        )
        .await
    {
        Ok((receipt, replay)) => {
            // The committing attempt may have retried after another submit won.
            if replay
                && !scopes.is_empty()
                && let Err((status, code)) =
                    authorize_scopes(&ctx.config, principal, "query_move", &scopes).await
            {
                return error(status, code);
            }
            super::json_reply(StatusCode::ACCEPTED, receipt)
        }
        Err(failure) => move_batch_error(failure),
    }
}

#[derive(Deserialize)]
struct MoveBatchPath {
    batch: String,
    item: Option<Uuid>,
}

async fn read_batch(
    State(ctx): State<Arc<Context>>,
    Path(path): Path<MoveBatchPath>,
    request: Request,
) -> Response {
    batch_status(&ctx, path, request, false).await
}

async fn cancel_batch(
    State(ctx): State<Arc<Context>>,
    Path(path): Path<MoveBatchPath>,
    request: Request,
) -> Response {
    batch_status(&ctx, path, request, true).await
}

async fn batch_status(
    ctx: &Context,
    path: MoveBatchPath,
    request: Request,
    cancel: bool,
) -> Response {
    let principal = match trusted_principal(ctx, &request) {
        Ok(principal) => principal,
        Err((status, code)) => return error(status, code),
    };
    let domain = request
        .uri()
        .query()
        .and_then(|query| query.strip_prefix("management_domain="))
        .and_then(canonical_uuid);
    let Some(domain) = domain.filter(|&domain| domain == ctx.config.management_domain) else {
        return error(StatusCode::BAD_REQUEST, "management_domain_mismatch");
    };
    let Some(batch) = path.batch.strip_prefix("batch-").and_then(canonical_uuid) else {
        return error(StatusCode::BAD_REQUEST, "invalid_move_batch_id");
    };
    let Ok(_permit) = ctx.requests.try_acquire() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "http_busy");
    };
    let scopes = match ctx
        .catalog
        .move_batch_scopes(domain, principal, batch, path.item)
        .await
    {
        Ok(Some(scopes)) => scopes.into_iter().collect::<Vec<_>>(),
        Ok(None) => return error(StatusCode::NOT_FOUND, "move_batch_not_found"),
        Err(failure) => return move_batch_error(failure),
    };
    if !scopes.is_empty() {
        if let Err((status, code)) =
            authorize_scopes(&ctx.config, principal, "query_move", &scopes).await
        {
            return error(status, code);
        }
        if cancel
            && let Err((status, code)) =
                authorize_scopes(&ctx.config, principal, "cancel_move", &scopes).await
        {
            return error(status, code);
        }
    }
    let result = if cancel {
        ctx.catalog
            .cancel_move_batch(domain, principal, batch, path.item)
            .await
    } else {
        ctx.catalog
            .get_move_batch(domain, principal, batch, path.item)
            .await
    };
    match result {
        Ok(Some(receipt)) => super::json_reply(StatusCode::OK, receipt),
        Ok(None) => error(StatusCode::NOT_FOUND, "move_batch_not_found"),
        Err(failure) => move_batch_error(failure),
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

async fn authorize<T: Serialize + Sync>(
    config: &SharedIeGatewayConfig,
    principal: Uuid,
    action: &'static str,
    scopes: &[T],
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
        "scopes":scopes});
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
