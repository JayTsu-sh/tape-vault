//! FDB metadata and explicitly enabled owner reads. Metadata-only mode never
//! opens a tape; owner content is released only after complete media verification.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Router, body::Body};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, ContentDigest, ManagedCatalog, ResolvedPath,
};

use crate::daemon::http::{
    self, download, drive_download::*, json_reply as reply, proxy, replica_write, upload::hex,
};
#[cfg(test)]
use crate::daemon::runtime::RuntimeContext;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

mod logical_libraries;
mod notify;

mod pools;
mod replica_drive_read;
pub(super) mod replica_files;
mod replicated_pools;

mod drive_content;
mod drive_upload;
mod handoff;
mod inventory;
mod library_tasks;
mod lifecycle;
mod management;
mod nodes;
mod objects;
mod prepare;
mod queries;
mod range_upload;
#[cfg(test)]
pub(in crate::daemon) use range_upload::fixture_range_body_with_window;
#[cfg(test)]
pub(crate) use range_upload::{fixture_range_body, fixture_range_reader_with_abort};
mod readiness;
mod renames;
mod upload;

#[derive(Clone)]
pub(super) struct Context {
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    owner: Option<DeviceRuntime>,
    discover_replica_member_routes: bool,
    notify_streams: Arc<Semaphore>,
    notify_requests: Arc<Semaphore>,
    admin_requests: Arc<Semaphore>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
    range_uploads: range_upload::Registry,
}

impl Context {
    pub(super) fn route(&self, serial: &str) -> Option<ActiveLibraryRoute> {
        self.registry.route(serial)
    }

    pub(super) fn contains_route(&self, serial: &str) -> bool {
        self.registry.contains_route(serial)
    }

    pub(super) fn routes_snapshot(&self) -> BTreeMap<String, ActiveLibraryRoute> {
        self.registry.routes_snapshot()
    }

    async fn catalog_routes(&self) -> Result<BTreeMap<String, ActiveLibraryRoute>, CatalogError> {
        let mut routes = self.routes_snapshot();
        if self.owner.is_some() || self.discover_replica_member_routes {
            routes.extend(
                self.catalog
                    .list_active_managed_libraries()
                    .await?
                    .into_iter()
                    .map(|(library, route)| (library.changer_serial, route)),
            );
        }
        Ok(routes)
    }

    pub(super) fn changer(&self, serial: &str) -> Option<crate::daemon::node::SharedStatus> {
        self.registry.changer(serial)
    }

    pub(super) fn drives_snapshot(&self) -> Vec<crate::daemon::drive::DriveHandle> {
        self.registry.drives_snapshot()
    }

    pub(super) fn drives_for_library(
        &self,
        serial: &str,
    ) -> Vec<crate::daemon::drive::DriveHandle> {
        self.registry.drives_for_library(serial)
    }

    async fn refresh_metadata_routes(&self) -> Result<(), CatalogError> {
        if self.owner.is_some() {
            return Ok(());
        }
        for (managed, route) in self.catalog.list_active_managed_libraries().await? {
            self.registry
                .upsert_metadata_route(managed.to_library_config(), route, managed.name);
        }
        Ok(())
    }

    async fn refresh_metadata_route(&self, serial: &str) -> Result<(), CatalogError> {
        if self.owner.is_none()
            && !self.registry.contains_route(serial)
            && let Some((managed, route)) = self.catalog.get_active_managed_library(serial).await?
        {
            self.registry
                .upsert_metadata_route(managed.to_library_config(), route, managed.name);
        }
        Ok(())
    }
}

fn path_library_serial(path: &str) -> Option<&str> {
    let mut segs = path.trim_start_matches('/').split('/');
    match (segs.next(), segs.next(), segs.next(), segs.next()) {
        (Some("libraries"), Some(serial), ..) if !serial.is_empty() => Some(serial),
        (
            Some("v1"),
            Some("fdb"),
            Some(
                "stat" | "uploads" | "upload-receipts" | "attributes" | "children" | "objects"
                | "nodes" | "renames",
            ),
            Some(serial),
        ) if !serial.is_empty() => Some(serial),
        _ => None,
    }
}

async fn refresh_metadata_only_routes_middleware(
    State((ctx, scope)): State<(Arc<Context>, Option<String>)>,
    request: Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    // The rescan handler can reject this write without resolving a route.
    if request.method() == axum::http::Method::POST
        && path
            .strip_prefix("/libraries/")
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(serial, tail)| !serial.is_empty() && tail == "admin/library/rescan")
    {
        return next.run(request).await;
    }
    let notify = path.starts_with("/admin/notify/");
    let scoped_query = notify || matches!(path, "/readyz" | "/admin/libraries");
    let selected = if scoped_query {
        match query_value(&request, "library") {
            Ok(value) => value.map(|name| {
                if notify {
                    http::percent_decode(name)
                } else {
                    name.to_owned()
                }
            }),
            Err(error) => return invalid(error),
        }
    } else {
        path_library_serial(path).map(http::percent_decode)
    };
    let target = scope.as_deref().or(selected.as_deref());
    let readiness = path == "/readyz";
    if !readiness && target.is_none_or(|serial| ctx.contains_route(serial)) {
        return next.run(request).await;
    }
    let permit = match pools::budget(&ctx) {
        Ok(permit) => permit,
        Err(error) => return *error,
    };
    let refresh = if let Some(serial) = target {
        ctx.refresh_metadata_route(serial).await
    } else {
        ctx.refresh_metadata_routes().await
    };
    if let Err(error) = refresh {
        return catalog_error(error);
    }
    // Readiness needs the permit through its handler. Other handlers acquire
    // their own budget after the point lookup, even with a single slot.
    if !readiness {
        drop(permit);
    }
    next.run(request).await
}

#[derive(Clone)]
struct DeviceRuntime {
    peers: HashMap<u64, String>,
    requests: Arc<Semaphore>,
}

fn invalid(reason: &str) -> Response {
    reply(StatusCode::BAD_REQUEST, json!({"error": reason}))
}

fn unavailable(reason: &str) -> Response {
    reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": reason}))
}

fn catalog_error(error: CatalogError) -> Response {
    match error {
        CatalogError::Invalid(_) => invalid(&error.to_string()),
        _ => unavailable(&format!("FDB 目录不可用：{error}")),
    }
}

fn query_value<'a>(request: &'a Request, key: &str) -> Result<Option<&'a str>, &'static str> {
    let mut found = None;
    for item in request.uri().query().unwrap_or("").split('&') {
        if item.is_empty() {
            continue;
        }
        let (name, value) = item.split_once('=').ok_or("查询参数格式无效")?;
        if name == key && found.replace(value).is_some() {
            return Err("查询参数重复");
        }
    }
    Ok(found)
}

fn decoded_path(request: &Request) -> Result<Vec<u8>, &'static str> {
    let encoded = query_value(request, "path")?.ok_or("缺少 path")?;
    if encoded.len() > 4096 {
        return Err("路径过长");
    }
    let path = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "path 不是有效的 Base64URL")?;
    if path.len() > 2048 || std::str::from_utf8(&path).is_err() {
        return Err("路径必须是长度不超过 2048 的 UTF-8");
    }
    Ok(path)
}

async fn require_file_pool_scope(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
    pool: &str,
    headers: &axum::http::HeaderMap,
) -> Result<Option<uuid::Uuid>, Box<Response>> {
    let logical = pools::logical_scope(headers)?;
    let pool = uuid::Uuid::parse_str(pool).expect("content scope validates UUID");
    check_file_pool_scope(ctx, serial, route, pool, logical).await?;
    ctx.catalog
        .require_independent_file_pool(route.route.namespace, pool)
        .await
        .map_err(|error| Box::new(catalog_error(error)))?;
    Ok(logical)
}

async fn check_file_pool_scope(
    ctx: &Context,
    serial: &str,
    route: ActiveLibraryRoute,
    pool: uuid::Uuid,
    logical: Option<uuid::Uuid>,
) -> Result<(), Box<Response>> {
    ctx.catalog
        .require_logical_pool_scope(serial, route, pool, logical)
        .await
        .map_err(|error| {
            Box::new(match error.domain() {
                CatalogError::Invalid(_) => reply(
                    StatusCode::NOT_FOUND,
                    json!({"error":"pool_not_found","detail":"池不属于请求的逻辑带库范围"}),
                ),
                _ => catalog_error(error),
            })
        })
}

async fn stat(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let expected = match queries::file_route(&ctx, &serial, "带库未配置").await {
        Ok(route) => route,
        Err(error) => return error,
    };
    let (path, pool, _) = match content_scope(&request) {
        Ok(scope) => scope,
        Err(error) => return invalid(error),
    };
    if let Err(error) =
        require_file_pool_scope(&ctx, &serial, expected, &pool, request.headers()).await
    {
        return *error;
    }
    let path = match crate::managed_catalog::pool_catalog_path(
        uuid::Uuid::parse_str(&pool).expect("validated pool"),
        path.as_bytes(),
    ) {
        Ok(path) => path,
        Err(e) => return invalid(&e.to_string()),
    };
    match ctx
        .catalog
        .resolve_active_metadata_for_route(&serial, &path, expected)
        .await
    {
        Ok(Some(ResolvedPath::Directory { id, version, .. })) => reply(
            StatusCode::OK,
            json!({"kind":"directory", "id":id.to_string(), "version":version, "library_serial":serial,
                "namespace":expected.route.namespace.to_string(), "pool_id":pool}),
        ),
        Ok(Some(ResolvedPath::File {
            id,
            head,
            copy,
            placement,
            ..
        })) => {
            let digest = match copy.content_digest {
                ContentDigest::Unknown => json!(null),
                ContentDigest::Md5(bytes) => json!({"algorithm":"md5", "hex":hex(&bytes)}),
                ContentDigest::Sha256(bytes) => {
                    json!({"algorithm":"sha256", "hex":hex(&bytes)})
                }
            };
            reply(
                StatusCode::OK,
                json!({"kind":if copy.media.as_ref().is_some_and(|media| media.native_symlink) {"symlink"} else {"file"}, "id":id.to_string(), "library_serial":serial,
                    "namespace":expected.route.namespace.to_string(), "pool_id":placement.pool_id.to_string(),
                    "size":head.size, "version":head.version,
                    "volume_id":copy.volume_id.to_string(), "generation":copy.volume_generation, "barcode":placement.barcode,
                    "digest":digest}),
            )
        }
        Ok(None) => reply(StatusCode::NOT_FOUND, json!({"error":"路径不存在"})),
        Err(error) => catalog_error(error),
    }
}

async fn children(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let expected = match queries::file_route(&ctx, &serial, "带库未配置").await {
        Ok(route) => route,
        Err(error) => return error,
    };
    let (path, pool, _) = match content_scope(&request) {
        Ok(scope) => scope,
        Err(error) => return invalid(error),
    };
    if let Err(error) =
        require_file_pool_scope(&ctx, &serial, expected, &pool, request.headers()).await
    {
        return *error;
    }
    let path = match crate::managed_catalog::pool_catalog_path(
        uuid::Uuid::parse_str(&pool).expect("validated pool"),
        path.as_bytes(),
    ) {
        Ok(path) => path,
        Err(e) => return invalid(&e.to_string()),
    };
    let limit = match query_value(&request, "limit") {
        Ok(Some(value)) => match value.parse::<usize>() {
            Ok(value @ 1..=100) => value,
            _ => return invalid("limit 必须在 1..=100"),
        },
        Ok(None) => 100,
        Err(error) => return invalid(error),
    };
    let after = match query_value(&request, "after") {
        Ok(Some(value)) if value.len() <= 1024 => match URL_SAFE_NO_PAD.decode(value) {
            Ok(value) => Some(value),
            Err(_) => return invalid("after 不是有效的 Base64URL"),
        },
        Ok(Some(_)) => return invalid("after 过长"),
        Ok(None) => None,
        Err(error) => return invalid(error),
    };
    match ctx
        .catalog
        .list_active_children_for_route(&serial, &path, after.as_deref(), limit, expected)
        .await
    {
        Ok(Some(page)) => reply(
            StatusCode::OK,
            json!({"library_serial":serial, "namespace":expected.route.namespace.to_string(), "pool_id":pool,
                "items":page.items.iter().map(|child| json!({
                    "name":std::str::from_utf8(&child.name).ok(),
                    "name_b64":URL_SAFE_NO_PAD.encode(&child.name),
                    "id":child.id.to_string(),
                })).collect::<Vec<_>>(),
                "next":page.next.map(|cursor| URL_SAFE_NO_PAD.encode(cursor))}),
        ),
        Ok(None) => reply(StatusCode::NOT_FOUND, json!({"error":"目录不存在"})),
        Err(error) => catalog_error(error),
    }
}

fn metadata_router(ctx: Arc<Context>) -> Router {
    Router::new()
        .route(
            "/admin/replicated-pools",
            axum::routing::post(replicated_pools::create),
        )
        .route(
            "/admin/replicated-pools/{id}",
            get(replicated_pools::status),
        )
        .route(
            "/admin/replicated-pools/{id}/files",
            get(replicated_pools::files),
        )
        .route(
            "/admin/replicated-pools/{id}/resolve",
            axum::routing::post(replicated_pools::resolve),
        )
        .route("/admin/libraries", get(queries::libraries))
        .route("/admin/library-tasks", get(library_tasks::libraries))
        .route("/admin/library-tasks/{id}", get(library_tasks::show))
        .route(
            "/admin/libraries/{serial}/lifecycle-tasks",
            get(library_tasks::list),
        )
        .route("/libraries/{serial}/admin/library", get(queries::library))
        .route("/libraries/{serial}/admin/drives", get(queries::drives))
        .route(
            "/libraries/{serial}/admin/drives/{target}",
            get(queries::drive),
        )
        .route(
            "/libraries/{serial}/admin/nodes",
            get(queries::participants),
        )
        .route(
            "/libraries/{serial}/admin/nodes/{target}",
            get(queries::participant),
        )
        .route(
            "/libraries/{serial}/admin/library/rescan",
            axum::routing::post(pools::rescan),
        )
        .route(
            "/libraries/{serial}/admin/library/release-preview",
            get(handoff::preview),
        )
        .route(
            "/libraries/{serial}/admin/library/handoffs/{operation}",
            get(handoff::status).put(handoff::submit),
        )
        .route(
            "/libraries/{serial}/admin/tapes/{barcode}/move",
            axum::routing::post(pools::tape_move),
        )
        .route(
            "/libraries/{serial}/admin/tapes/{barcode}/assign",
            axum::routing::post(pools::tape_assign),
        )
        .route("/libraries/{serial}/admin/tapes", get(queries::tapes))
        .route(
            "/libraries/{serial}/admin/tapes/{barcode}",
            get(queries::tape),
        )
        .route("/libraries/{serial}/admin/context", get(pools::context))
        .route(
            "/libraries/{serial}/admin/logical-libraries",
            get(logical_libraries::list).post(logical_libraries::create),
        )
        .route(
            "/libraries/{serial}/admin/logical-libraries/{selector}",
            get(logical_libraries::show)
                .patch(logical_libraries::replace)
                .delete(logical_libraries::delete),
        )
        .route(
            "/libraries/{serial}/admin/logical-libraries/{selector}/changes/{operation}",
            get(logical_libraries::change_status),
        )
        .route(
            "/libraries/{serial}/admin/logical-libraries/activation/{operation}",
            get(logical_libraries::activation_status),
        )
        .route(
            "/libraries/{serial}/admin/pools",
            get(pools::list).post(pools::create),
        )
        .route(
            "/libraries/{serial}/admin/pool-create/preview",
            axum::routing::post(pools::preview_create),
        )
        .route(
            "/libraries/{serial}/admin/pool-create/{id}",
            get(pools::create_status),
        )
        .route(
            "/libraries/{serial}/admin/pools/{selector}",
            get(pools::show).patch(pools::set).delete(pools::delete),
        )
        .route("/libraries/{serial}/admin/tasks", get(pools::tasks))
        .route(
            "/libraries/{serial}/admin/tasks/{epoch}/{operation}",
            get(pools::task),
        )
        .route(
            "/libraries/{serial}/admin/tasks/{epoch}/{operation}/cancel",
            axum::routing::post(pools::cancel),
        )
        .route("/readyz", get(readiness::ready))
        .route(
            "/admin/notify/events/inject",
            axum::routing::post(notify::inject),
        )
        .route("/admin/notify/consumers", get(notify::list))
        .route(
            "/admin/notify/consumers/{id}",
            get(notify::show).put(notify::create).delete(notify::delete),
        )
        .route(
            "/admin/notify/consumers/{id}/ack",
            axum::routing::post(notify::ack),
        )
        .route("/admin/notify/consumers/{id}/events", get(notify::batch))
        .route("/admin/notify/consumers/{id}/stream", get(notify::stream))
        .route("/v1/fdb/stat/{serial}", get(stat))
        .route("/v1/fdb/uploads/{serial}", get(upload::status))
        .route("/v1/fdb/upload-receipts/{serial}", get(upload::receipt))
        .route("/v1/fdb/attributes/{serial}", get(nodes::attributes))
        .route("/v1/fdb/children/{serial}", get(children))
        .route("/v1/fdb/objects/{serial}", get(objects::list))
        .route(
            "/v1/fdb/nodes/{serial}/prepare",
            axum::routing::post(nodes::prepare),
        )
        .route(
            "/v1/fdb/nodes/{serial}/requests",
            axum::routing::post(nodes::admit),
        )
        .route(
            "/v1/fdb/nodes/{serial}/requests/{epoch}/{operation}",
            get(nodes::status).delete(nodes::cancel),
        )
        .route(
            "/v1/fdb/renames/{serial}/prepare",
            axum::routing::post(renames::prepare),
        )
        .route(
            "/v1/fdb/renames/{serial}/requests",
            axum::routing::post(renames::admit),
        )
        .route(
            "/v1/fdb/renames/{serial}/requests/{epoch}/{operation}",
            get(renames::status).delete(renames::cancel),
        )
        .route("/admin/tapes", get(inventory::tapes))
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes",
            get(queries::pool_tapes),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}",
            get(queries::pool_tape),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/import",
            axum::routing::post(inventory::pool_import),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/assign",
            axum::routing::post(lifecycle::assign),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/unassign",
            axum::routing::post(lifecycle::unassign),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/online",
            axum::routing::post(lifecycle::online),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/offline",
            axum::routing::post(lifecycle::offline),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/set",
            axum::routing::post(lifecycle::set),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/validate",
            axum::routing::post(lifecycle::validate),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/reclaim",
            axum::routing::post(lifecycle::reclaim),
        )
        .route(
            "/libraries/{serial}/admin/pools/{pool}/tapes/{barcode}/move",
            axum::routing::post(lifecycle::move_tape),
        )
        .route(
            "/libraries/{serial}/admin/requests/prepare",
            axum::routing::post(management::prepare),
        )
        .route(
            "/libraries/{serial}/admin/requests",
            axum::routing::post(management::admit),
        )
        .route("/libraries/{serial}/admin/policy", get(management::policy))
        .with_state(ctx)
}

pub fn metadata_only_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
) -> Router {
    metadata_only_scoped_router(catalog, routes, None)
}

pub fn metadata_only_scoped_router(
    catalog: Arc<ManagedCatalog>,
    mut routes: BTreeMap<String, ActiveLibraryRoute>,
    scope: Option<String>,
) -> Router {
    if let Some(serial) = scope.as_deref() {
        routes.retain(|id, _| id == serial);
    }
    let ctx = Arc::new(Context {
        catalog,
        registry: http::DynamicLibraryRegistry::from_routes(routes),
        owner: None,
        discover_replica_member_routes: scope.is_none(),
        notify_streams: Arc::new(Semaphore::new(64)),
        notify_requests: Arc::new(Semaphore::new(64)),
        admin_requests: Arc::new(Semaphore::new(32)),
        upload_budget: None,
        range_uploads: Default::default(),
    });
    metadata_router(ctx.clone()).layer(axum::middleware::from_fn_with_state(
        (ctx, scope),
        refresh_metadata_only_routes_middleware,
    ))
}

pub fn serve(
    listen: &str,
    catalog: ManagedCatalog,
    routes: BTreeMap<String, ActiveLibraryRoute>,
) -> std::io::Result<()> {
    serve_metadata_scoped(listen, catalog, routes, None)
}

pub fn serve_metadata_scoped(
    listen: &str,
    catalog: ManagedCatalog,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    scope: Option<String>,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        metadata_only_scoped_router(Arc::new(catalog), routes, scope),
    )
}

pub fn loaded_drive_status_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    drives: Vec<crate::daemon::drive::DriveHandle>,
) -> Router {
    let registry = http::DynamicLibraryRegistry::from_static(
        routes,
        BTreeMap::new(),
        drives,
        std::collections::BTreeSet::new(),
        Vec::new(),
        String::new(),
    );
    metadata_router(Arc::new(Context {
        catalog,
        registry,
        owner: None,
        discover_replica_member_routes: false,
        notify_streams: Arc::new(Semaphore::new(64)),
        notify_requests: Arc::new(Semaphore::new(64)),
        admin_requests: Arc::new(Semaphore::new(32)),
        upload_budget: None,
        range_uploads: Default::default(),
    }))
}

pub(super) fn owner_context(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    peers: HashMap<u64, String>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
) -> Arc<Context> {
    owner_context_with_registry(
        catalog,
        http::DynamicLibraryRegistry::from_routes(routes),
        peers,
        upload_budget,
    )
}

pub(super) fn owner_context_with_registry(
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    peers: HashMap<u64, String>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
) -> Arc<Context> {
    Arc::new(Context {
        catalog,
        registry,
        discover_replica_member_routes: false,
        upload_budget,
        range_uploads: Default::default(),
        notify_requests: Arc::new(Semaphore::new(64)),
        admin_requests: Arc::new(Semaphore::new(32)),
        notify_streams: Arc::new(Semaphore::new(64)),
        owner: Some(DeviceRuntime {
            peers,
            requests: Arc::new(Semaphore::new(32)),
        }),
    })
}

fn router_with_owner(ctx: Arc<Context>) -> std::io::Result<Router> {
    let upload_budget = ctx.upload_budget;
    let files = if upload_budget.is_some() {
        get(content).put(upload::write)
    } else {
        get(content)
    };
    let router = metadata_router(ctx.clone())
        .merge(replica_files::router(ctx.clone()))
        .merge(
            Router::new()
                .route("/v1/fdb/files/{serial}", files)
                .with_state(ctx.clone()),
        );
    if upload_budget.is_some() {
        Ok(router.merge(
            Router::new()
                .route(
                    "/v1/fdb/uploads/{serial}/prepare",
                    axum::routing::post(prepare::prepare),
                )
                .route(
                    "/v1/fdb/range-uploads/{serial}",
                    get(range_upload::capabilities)
                        .post(range_upload::create)
                        .put(range_upload::put)
                        .delete(range_upload::cancel),
                )
                .with_state(ctx),
        ))
    } else {
        Ok(router)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn serve_drive_ha(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    peers: HashMap<u64, String>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
    control: Router,
    drives: Vec<crate::daemon::drive::DriveHandle>,
    changers: BTreeMap<String, crate::daemon::node::SharedStatus>,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        drive_ha_router(catalog, routes, peers, upload_budget, drives, changers)?.merge(control),
    )
}

/// 原生 HTTP 数据由驱动器执行，机械操作由各库的独立机械手执行。
pub fn drive_ha_writer_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    peers: HashMap<u64, String>,
    budget: crate::daemon::media_read::ReadStorageBudget,
    drives: Vec<crate::daemon::drive::DriveHandle>,
    changers: BTreeMap<String, crate::daemon::node::SharedStatus>,
) -> std::io::Result<Router> {
    drive_ha_router(catalog, routes, peers, Some(budget), drives, changers)
}

#[allow(clippy::too_many_arguments)]
pub fn serve_drive_ha_with_registry(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    peers: HashMap<u64, String>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
    control: Router,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        drive_ha_router_with_registry(catalog, registry, peers, upload_budget)?.merge(control),
    )
}

pub fn drive_ha_router_with_registry(
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    peers: HashMap<u64, String>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
) -> std::io::Result<Router> {
    let ctx = owner_context_with_registry(catalog, registry, peers, upload_budget);
    router_with_owner(ctx)
}

pub fn drive_ha_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    peers: HashMap<u64, String>,
    upload_budget: Option<crate::daemon::media_read::ReadStorageBudget>,
    drives: Vec<crate::daemon::drive::DriveHandle>,
    changers: BTreeMap<String, crate::daemon::node::SharedStatus>,
) -> std::io::Result<Router> {
    let registry = http::DynamicLibraryRegistry::from_static(
        routes,
        changers,
        drives,
        std::collections::BTreeSet::new(),
        Vec::new(),
        String::new(),
    );
    drive_ha_router_with_registry(catalog, registry, peers, upload_budget)
}

fn content_scope(request: &Request) -> Result<(String, String, Option<String>), &'static str> {
    let path = String::from_utf8(decoded_path(request)?).map_err(|_| "路径不是 UTF-8")?;
    let pool = query_value(request, "pool")?.ok_or("缺少池 UUID pool")?;
    let pool = uuid::Uuid::parse_str(pool)
        .map_err(|_| "pool 必须是 UUID")?
        .to_string();
    if request.headers().get_all(header::RANGE).iter().count() > 1 {
        return Err("Range 重复");
    }
    // 无 validator 可供核对 If-Range 时，安全地返回完整内容。
    let range = if request.headers().contains_key(header::IF_RANGE) {
        None
    } else {
        request
            .headers()
            .get(header::RANGE)
            .map(|value| value.to_str().map(str::to_owned).map_err(|_| "Range 无效"))
            .transpose()?
    };
    Ok((path, pool, range))
}

async fn content(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    // axum 的 get 会自动接受 HEAD；此阶段不因 HEAD 触发整盘索引核验或读带。
    if request.method() != axum::http::Method::GET {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"method_not_allowed"}),
        );
    }
    let (path, pool, range) = match content_scope(&request) {
        Ok(scope) => scope,
        Err(error) => return invalid(error),
    };
    let path = match crate::managed_catalog::pool_catalog_path(
        uuid::Uuid::parse_str(&pool).expect("validated pool"),
        path.as_bytes(),
    ) {
        Ok(path) => String::from_utf8(path).expect("UTF-8 path"),
        Err(e) => return invalid(&e.to_string()),
    };
    let drives = ctx.drives_for_library(&serial);
    drive_content::read(&ctx, &serial, path, pool, range, request, &drives).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_or_corrupt_catalog_reference_is_service_unavailable() {
        for error in [CatalogError::Incomplete, CatalogError::Corrupt("测试损坏")] {
            assert_eq!(
                catalog_error(error).status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }

    #[test]
    fn content_requires_explicit_pool_and_unambiguous_path_and_range() {
        let pool = uuid::Uuid::new_v4();
        let request = |query: &str| {
            Request::builder()
                .uri(format!("/v1/fdb/files/S?{query}"))
                .body(Body::empty())
                .unwrap()
        };
        let query = format!("pool={pool}&path=L2E");
        assert_eq!(
            content_scope(&request(&query)).unwrap(),
            ("/a".into(), pool.to_string(), None)
        );
        for query in [
            "path=L2E".into(),
            "pool=bad&path=L2E".into(),
            format!("{query}&path=L2I"),
            format!("{query}&pool={pool}"),
            format!("pool={pool}&path=_w"),
        ] {
            assert!(content_scope(&request(&query)).is_err(), "{query}");
        }
        let mut repeated = request(&query);
        repeated
            .headers_mut()
            .append(header::RANGE, "bytes=0-1".parse().unwrap());
        repeated
            .headers_mut()
            .append(header::RANGE, "bytes=2-3".parse().unwrap());
        assert!(content_scope(&repeated).is_err());
        repeated.headers_mut().remove(header::RANGE);
        repeated
            .headers_mut()
            .insert(header::RANGE, "bytes=0-1".parse().unwrap());
        repeated
            .headers_mut()
            .insert(header::IF_RANGE, "unverifiable".parse().unwrap());
        assert_eq!(content_scope(&repeated).unwrap().2, None);
    }
}

#[cfg(test)]
mod notify_tests;

#[cfg(test)]
mod pools_tests;

#[cfg(test)]
mod queries_tests;
