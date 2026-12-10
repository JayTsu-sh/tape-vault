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

use super::{
    executor::{ExecRequest, ReadError},
    gateway,
    http::{self, HttpContext},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[path = "fdb_http_logical_libraries.rs"]
mod logical_libraries;
#[path = "fdb_http_notify.rs"]
mod notify;

#[path = "fdb_http_pools.rs"]
mod pools;
#[path = "fdb_http_replica_files.rs"]
pub(super) mod replica_files;
#[path = "fdb_http_replicated_pools.rs"]
mod replicated_pools;

#[path = "fdb_http_prepare.rs"]
mod prepare;
#[path = "fdb_http_queries.rs"]
mod queries;
#[path = "fdb_http_upload.rs"]
mod upload;
pub use upload::encode_intent as encode_upload_intent;
#[path = "fdb_http_handoff.rs"]
mod handoff;
#[path = "fdb_http_inventory.rs"]
mod inventory;
#[path = "fdb_http_lifecycle.rs"]
mod lifecycle;
#[path = "fdb_http_management.rs"]
mod management;
#[path = "fdb_http_nodes.rs"]
mod nodes;
#[path = "fdb_http_objects.rs"]
mod objects;
#[path = "fdb_http_renames.rs"]
mod renames;

#[derive(Clone)]
pub(super) struct Context {
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    owner: Option<OwnerRuntime>,
    notify_streams: Arc<Semaphore>,
    notify_requests: Arc<Semaphore>,
    admin_requests: Arc<Semaphore>,
    upload_budget: Option<super::fdb_read::ReadStorageBudget>,
}

#[derive(Clone)]
struct OwnerRuntime {
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    requests: Arc<Semaphore>,
}

fn reply(status: StatusCode, value: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        value.to_string(),
    )
        .into_response()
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

async fn ready(
    State(ctx): State<Arc<Context>>,
    loaded: Option<axum::Extension<Arc<Vec<super::drive_read::LoadedDriveReader>>>>,
    request: Request,
) -> Response {
    // 内部单库探测只检查该库，避免双库 owner 分散时互相探测整个集群。
    let scope = match request.uri().query() {
        None => None,
        Some(query) => match query.strip_prefix("library=") {
            Some(serial) if !serial.is_empty() && !serial.contains('&') => Some(serial),
            _ => return invalid("readyz 查询只支持单个 library 序列号"),
        },
    };
    if scope.is_some_and(|serial| !ctx.routes.contains_key(serial)) {
        return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"}));
    }
    for (serial, expected) in ctx
        .routes
        .iter()
        .filter(|(serial, _)| scope.is_none_or(|id| id == serial.as_str()))
    {
        match ctx.catalog.active_library_route(serial).await {
            Ok(Some(actual)) if actual == *expected => {}
            Ok(None) => return unavailable("带库尚未激活 FDB 路由"),
            Ok(Some(_)) => return unavailable("带库 FDB 路由已改变，需要重新启动只读服务"),
            Err(error) => return unavailable(&format!("FDB 路由不可用：{error}")),
        }
    }
    if let Some(owner) = &ctx.owner {
        for (serial, route) in ctx
            .routes
            .iter()
            .filter(|(serial, _)| scope.is_none_or(|id| id == serial.as_str()))
        {
            match ctx.catalog.library_handoff(serial, *route, None).await {
                Ok(Some(value))
                    if value.phase != crate::managed_catalog::LibraryHandoffPhase::Online =>
                {
                    return unavailable("带库设备正在交还、已交还或正在重新加载");
                }
                Ok(_) => {}
                Err(error) => return catalog_error(error),
            }
            if let Some(drives) = loaded
                .as_ref()
                .filter(|list| list.iter().any(|drive| drive.library == *serial))
            {
                let mut available = false;
                let mut remote = std::collections::BTreeSet::new();
                for drive in drives.iter().filter(|drive| drive.library == *serial) {
                    let claim = match ctx
                        .catalog
                        .active_drive_read_owner(serial, *route, &drive.drive)
                        .await
                    {
                        Ok(Some(owner)) => Some(owner.claim),
                        Ok(None) => match ctx
                            .catalog
                            .idle_read_drive(serial, *route, &drive.drive)
                            .await
                        {
                            Ok(claim) => claim,
                            Err(error) => return catalog_error(error),
                        },
                        Err(error) => return catalog_error(error),
                    };
                    let status = drive
                        .context
                        .status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if let Some(executor) = status.executor.as_ref().filter(|executor| {
                        status.executor_ready
                            && !status.shutting_down
                            && !status.catalog_pending
                            && executor.fenced
                            && claim.is_some_and(|claim| {
                                u64::from(claim.node) == executor.node
                                    && claim.round == executor.round
                            })
                    }) {
                        if executor.node == status.id {
                            available |= drive
                                .context
                                .files
                                .serving_deadline(executor.round)
                                .is_some();
                        } else {
                            remote.insert(executor.node);
                        }
                    }
                }
                if !available && !request.headers().contains_key("x-tapers-forwarded") {
                    available = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                        for node in remote {
                            let Some(address) = owner.peers.get(&node) else {
                                continue;
                            };
                            let Ok(permit) = owner.requests.clone().try_acquire_owned() else {
                                break;
                            };
                            let Ok(probe) = Request::builder()
                                .uri(format!("/readyz?library={serial}"))
                                .header(header::HOST, address)
                                .body(Body::empty())
                            else {
                                continue;
                            };
                            if gateway::forward_request(probe, address, permit, serial)
                                .await
                                .status()
                                == StatusCode::OK
                            {
                                return true;
                            }
                        }
                        false
                    })
                    .await
                    .unwrap_or(false);
                }
                if !available {
                    return unavailable("带库当前没有可服务驱动器");
                }
                continue;
            }
            let Some(library) = owner.libraries.get(serial) else {
                return unavailable("带库 owner 未配置");
            };
            let status = library
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let Some(executor) = status.executor.as_ref().filter(|executor| {
                !status.shutting_down
                    && status.executor_ready
                    && executor.fenced
                    && executor.node != 0
                    && status.catalog_frozen_index == Some(route.frozen_index)
            }) else {
                return unavailable("带库 owner 尚未完成恢复");
            };
            if executor.node == status.id {
                if library.files.serving_deadline(executor.round).is_none() {
                    return unavailable("带库 owner 多数派 Serving 许可已失效");
                }
            } else {
                if request.headers().contains_key("x-tapers-forwarded") {
                    return unavailable("带库 owner 已变化，请稍后重试");
                }
                let Some(address) = owner.peers.get(&executor.node) else {
                    return unavailable("owner HTTP 地址未配置");
                };
                let Ok(permit) = owner.requests.clone().try_acquire_owned() else {
                    return unavailable("http_busy");
                };
                let Ok(probe) = Request::builder()
                    .uri(format!("/readyz?library={serial}"))
                    .header(header::HOST, address)
                    .body(Body::empty())
                else {
                    return unavailable("owner HTTP 地址无效");
                };
                let result = tokio::time::timeout(
                    library.wait_timeout.min(std::time::Duration::from_secs(5)),
                    gateway::forward_request(probe, address, permit, serial),
                )
                .await;
                match result {
                    Ok(response) if response.status() == StatusCode::OK => {}
                    // 503 仍拒绝就绪；保留 owner 的原诊断及其有界转发正文，
                    // 不把机械维护暂忙误写成所有权丢失。
                    Ok(response) if response.status() == StatusCode::SERVICE_UNAVAILABLE => {
                        return response;
                    }
                    Ok(response) => {
                        return unavailable(&format!(
                            "带库 owner 就绪探测返回 HTTP {}",
                            response.status().as_u16()
                        ));
                    }
                    Err(_) => return unavailable("带库 owner 就绪探测超时"),
                }
            }
            match ctx.catalog.active_library_owner(serial).await {
                Ok(Some(actual)) if actual == (*route, executor.round) => {}
                _ => return unavailable("FDB owner epoch 尚未就绪"),
            }
            if let Err(error) = ctx
                .catalog
                .require_active_library_readable(serial, *route, executor.round)
                .await
            {
                if matches!(error.domain(), CatalogError::PoolBusy) {
                    return reply(
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"ready":false,"reason":"library_busy","retryable":true,
                            "library_serial":serial,"owner":executor.node,"round":executor.round,
                            "error":format!("带库设备暂不可读：{error}")}),
                    );
                }
                return unavailable(&format!("带库设备暂不可读：{error}"));
            }
        }
    }
    reply(
        StatusCode::OK,
        json!({"ready": true, "mode": if ctx.upload_budget.is_some() { "fdb-owner-writable" } else if ctx.owner.is_some() { "fdb-owner-readonly" } else { "fdb-metadata-readonly" }}),
    )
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
    let Some(&expected) = ctx.routes.get(&serial) else {
        return reply(StatusCode::NOT_FOUND, json!({"error": "带库未配置"}));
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

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut result, "{byte:02x}").expect("写入 String");
    }
    result
}

async fn children(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let Some(&expected) = ctx.routes.get(&serial) else {
        return reply(StatusCode::NOT_FOUND, json!({"error": "带库未配置"}));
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
        .route("/readyz", get(ready))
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

pub fn serve(
    listen: &str,
    catalog: ManagedCatalog,
    routes: BTreeMap<String, ActiveLibraryRoute>,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        metadata_router(Arc::new(Context {
            catalog: Arc::new(catalog),
            routes,
            owner: None,
            notify_streams: Arc::new(Semaphore::new(64)),
            notify_requests: Arc::new(Semaphore::new(64)),
            admin_requests: Arc::new(Semaphore::new(32)),
            upload_budget: None,
        })),
    )
}

/// 原生 owner 入口：文件内容只读，池元数据通过FDB持久事务管理；不开放旧目录写入API。
pub fn owner_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
) -> std::io::Result<Router> {
    owner_router_inner(catalog, routes, libraries, peers, None)
}

pub fn loaded_drive_status_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    drives: Vec<super::drive_read::LoadedDriveReader>,
) -> Router {
    metadata_router(Arc::new(Context {
        catalog,
        routes,
        owner: None,
        notify_streams: Arc::new(Semaphore::new(64)),
        notify_requests: Arc::new(Semaphore::new(64)),
        admin_requests: Arc::new(Semaphore::new(32)),
        upload_budget: None,
    }))
    .layer(axum::Extension(Arc::new(drives)))
}

pub fn writer_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    budget: super::fdb_read::ReadStorageBudget,
) -> std::io::Result<Router> {
    owner_router_inner(catalog, routes, libraries, peers, Some(budget))
}

pub(super) fn owner_context(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    upload_budget: Option<super::fdb_read::ReadStorageBudget>,
) -> Arc<Context> {
    Arc::new(Context {
        catalog,
        routes,
        upload_budget,
        notify_requests: Arc::new(Semaphore::new(64)),
        admin_requests: Arc::new(Semaphore::new(32)),
        notify_streams: Arc::new(Semaphore::new(64)),
        owner: Some(OwnerRuntime {
            libraries,
            peers,
            requests: Arc::new(Semaphore::new(32)),
        }),
    })
}

fn owner_router_inner(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    upload_budget: Option<super::fdb_read::ReadStorageBudget>,
) -> std::io::Result<Router> {
    let ctx = owner_context(catalog, routes, libraries, peers, upload_budget);
    pools::start_worker(&ctx)?;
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
                .with_state(ctx),
        ))
    } else {
        Ok(router)
    }
}

pub fn serve_owner(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    control: Router,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        owner_router(catalog, routes, libraries, peers)?.merge(control),
    )
}

pub fn serve_writer(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    budget: super::fdb_read::ReadStorageBudget,
    control: Router,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        writer_router(catalog, routes, libraries, peers, budget)?.merge(control),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn serve_writer_with_drive_ha(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    peers: HashMap<u64, String>,
    budget: super::fdb_read::ReadStorageBudget,
    control: Router,
    drives: Vec<super::drive_read::LoadedDriveReader>,
) -> std::io::Result<()> {
    http::serve_router(
        listen,
        writer_router(catalog, routes, libraries, peers, budget)?
            .layer(axum::Extension(Arc::new(drives)))
            .merge(control),
    )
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

fn held_file<P: Send + Unpin + 'static>(
    file: std::fs::File,
    range: Option<&str>,
    permit: P,
) -> Response {
    let mut response = Response::new(Body::empty());
    if let Err(error) = http::respond_file(&mut response, file, range) {
        return reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"read_failed", "detail":error.to_string()}),
        );
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(http::LimitedBody {
            body,
            _permit: permit,
        }),
    )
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
    let Some(&route) = ctx.routes.get(&serial) else {
        return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"}));
    };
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
    let Some(owner) = &ctx.owner else {
        return unavailable("未启用 owner 内容读取");
    };
    let Some(library) = owner.libraries.get(&serial) else {
        return unavailable("带库 owner 未配置");
    };
    let Ok(permit) = owner.requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    if let Err(error) =
        require_file_pool_scope(&ctx, &serial, route, &pool, request.headers()).await
    {
        return *error;
    }
    let status = library
        .status
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    let Some(executor) = status.executor.as_ref().filter(|executor| {
        !status.shutting_down
            && status.executor_ready
            && executor.fenced
            && executor.node != 0
            && status.catalog_frozen_index == Some(route.frozen_index)
    }) else {
        return unavailable("带库 owner 尚未完成恢复");
    };
    if executor.node != status.id {
        if request.headers().contains_key("x-tapers-forwarded") {
            return unavailable("带库 owner 已变化，请稍后重试");
        }
        let Some(address) = owner.peers.get(&executor.node) else {
            return unavailable("owner HTTP 地址未配置");
        };
        return match tokio::time::timeout(
            library.wait_timeout,
            gateway::forward_request(request, address, permit, &serial),
        )
        .await
        {
            Ok(response) => response,
            Err(_) => reply(StatusCode::GATEWAY_TIMEOUT, json!({"error":"read_timeout"})),
        };
    }
    // FDB 目录负责区分缺失、目录和错池；执行线程会在读带前后重新解析并核对副本。
    match ctx
        .catalog
        .resolve_active_metadata_for_route(&serial, path.as_bytes(), route)
        .await
    {
        Ok(Some(ResolvedPath::File {
            placement, copy, ..
        })) if placement.pool_id.to_string() == pool => {
            if copy
                .media
                .as_ref()
                .is_some_and(|media| media.native_symlink)
            {
                return reply(StatusCode::CONFLICT, json!({"error":"is_symlink"}));
            }
        }
        Ok(Some(ResolvedPath::Directory { .. })) => {
            return reply(StatusCode::CONFLICT, json!({"error":"is_directory"}));
        }
        Ok(_) => return reply(StatusCode::NOT_FOUND, json!({"error":"not_found"})),
        Err(error) => return catalog_error(error),
    }
    read_content(library.clone(), path, pool, range, permit).await
}

pub(super) async fn read_range_content(
    context: &Arc<HttpContext>,
    path: &str,
    pool: uuid::Uuid,
    owner: Option<crate::managed_catalog::DriveReadOwner>,
    request: super::fdb_read::range::RangeRequest,
    total: u64,
    permit: Arc<OwnedSemaphorePermit>,
) -> Option<Response> {
    use super::fdb_read::range::{RangeBody, RangeFrame, pipe};
    let (output, mut receiver) = pipe(permit.clone(), context.wait_timeout);
    if context
        .exec
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .send(ExecRequest::FdbReadRange {
            path: path.into(),
            pool,
            owner: owner.map(|owner| (owner.claim.round, owner.volume)),
            request,
            output,
        })
        .is_err()
    {
        return Some(unavailable("范围读取的设备线程已停止"));
    }
    let first = match tokio::time::timeout(context.wait_timeout, receiver.recv()).await {
        Ok(Some(RangeFrame::Data(first))) => first,
        Ok(Some(RangeFrame::Failed(error))) => return Some(unavailable(&error.to_string())),
        Ok(Some(RangeFrame::Unsupported)) => return None,
        Ok(None) => return Some(unavailable("范围读取未收到设备回执")),
        Err(_) => {
            return Some(reply(
                StatusCode::GATEWAY_TIMEOUT,
                json!({"error":"read_timeout"}),
            ));
        }
    };
    let len = request.end - request.start;
    let mut response = Response::new(Body::new(RangeBody {
        first: Some(first),
        receiver,
        remaining: len,
        _permit: permit,
    }));
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, len.into());
    response.headers_mut().insert(
        header::CONTENT_RANGE,
        format!("bytes {}-{}/{total}", request.start, request.end - 1)
            .parse()
            .unwrap(),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    Some(response)
}

pub(super) async fn read_content<P: Send + Unpin + 'static>(
    library: Arc<HttpContext>,
    path: String,
    pool: String,
    range: Option<String>,
    permit: P,
) -> Response {
    let timeout = library.wait_timeout;
    // 超时或断开不取消已经执行的 CDB。阻塞任务仍持有许可直到执行器回执，
    // 防止慢设备使 HTTP 超时后不断向无界 mpsc 队列追加请求。
    let pending = tokio::task::spawn_blocking(move || {
        let result = (|| {
            let file = library
                .files
                .read_spool()
                .map_err(|error| ReadError::Busy(format!("读取暂存不可用: {error}")))?;
            let (reply, received) = std::sync::mpsc::channel();
            library
                .exec
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .send(ExecRequest::Scoped {
                    pool,
                    lane: 0,
                    request: Box::new(ExecRequest::ReadTo { path, file, reply }),
                })
                .map_err(|_| ReadError::Busy("owner 执行线程已停止".into()))?;
            received
                .recv()
                .map_err(|_| ReadError::Busy("owner 读取回执已断开".into()))?
        })();
        (result, permit)
    });
    read_completion(timeout, pending, range).await
}

pub(super) async fn read_loaded_content<P: Send + Unpin + 'static>(
    drive: Arc<HttpContext>,
    owner: crate::managed_catalog::DriveReadOwner,
    target: super::executor::LoadedRead,
    range: Option<String>,
    permit: P,
) -> Response {
    let timeout = drive.wait_timeout;
    let pending = tokio::task::spawn_blocking(move || {
        let (reply, received) = std::sync::mpsc::channel();
        let result = drive
            .exec
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(ExecRequest::ReadLoadedDrive {
                round: owner.claim.round,
                volume: owner.volume,
                target,
                reply,
            })
            .map_err(|_| ReadError::Busy("驱动器执行线程已停止".into()))
            .and_then(|_| {
                received
                    .recv()
                    .map_err(|_| ReadError::Busy("驱动器读取回执已断开".into()))?
            });
        (result, permit)
    });
    read_completion(timeout, pending, range).await
}

async fn read_completion<P: Send + Unpin + 'static>(
    timeout: std::time::Duration,
    pending: tokio::task::JoinHandle<(std::result::Result<std::fs::File, ReadError>, P)>,
    range: Option<String>,
) -> Response {
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok((Ok(file), permit))) => held_file(file, range.as_deref(), permit),
        Ok(Ok((Err(error), _permit))) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"read_unavailable", "detail":error.to_string()}),
        ),
        Ok(Err(_)) => unavailable("owner 读取任务异常"),
        Err(_) => reply(StatusCode::GATEWAY_TIMEOUT, json!({"error":"read_timeout"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt as _;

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

    #[test]
    fn timed_out_read_keeps_its_queue_slot_until_executor_finishes() {
        use std::sync::{Mutex, mpsc};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root =
                std::env::temp_dir().join(format!("fdb-http-timeout-{}", uuid::Uuid::new_v4()));
            let files = super::super::files::FileService::new(root.clone()).unwrap();
            let (exec, received) = mpsc::channel();
            let (node, _) = mpsc::channel();
            let library = Arc::new(HttpContext {
                files,
                status: Arc::new(Mutex::new(Default::default())),
                exec: Mutex::new(exec),
                node: Mutex::new(node),
                client_addrs: HashMap::new(),
                wait_timeout: std::time::Duration::from_millis(30),
            });
            let slots = Arc::new(Semaphore::new(1));
            let response = read_content(
                library,
                "/a".into(),
                uuid::Uuid::new_v4().to_string(),
                None,
                slots.clone().try_acquire_owned().unwrap(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(
                slots.available_permits(),
                0,
                "HTTP 超时不能释放尚在执行器中的请求名额"
            );
            let request = received
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let ExecRequest::Scoped { request, .. } = request else {
                panic!("没有池作用域");
            };
            let ExecRequest::ReadTo { reply, .. } = *request else {
                panic!("没有返回文件的读取");
            };
            reply.send(Err(ReadError::Busy("完成".into()))).unwrap();
            let returned = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                slots.clone().acquire_owned(),
            )
            .await
            .unwrap()
            .unwrap();
            drop(returned);
            assert_eq!(slots.available_permits(), 1);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[test]
    fn verified_file_range_holds_admission_through_download() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let root =
                std::env::temp_dir().join(format!("fdb-http-range-{}", uuid::Uuid::new_v4()));
            let files = super::super::files::FileService::new(root.clone()).unwrap();
            for (range, code, expected, content_range) in [
                (None, 200, &b"abcdef"[..], None),
                (Some("bytes=1-3"), 206, &b"bcd"[..], Some("bytes 1-3/6")),
                (Some("bytes=-2"), 206, &b"ef"[..], Some("bytes 4-5/6")),
                (Some("bytes=6-"), 416, &b""[..], Some("bytes */6")),
            ] {
                use std::io::Write as _;
                let mut file = files.read_spool().unwrap();
                file.write_all(b"abcdef").unwrap();
                let slots = Arc::new(Semaphore::new(1));
                let permit = slots.clone().try_acquire_owned().unwrap();
                let response = held_file(file, range, permit);
                assert_eq!(response.status().as_u16(), code);
                assert_eq!(
                    response
                        .headers()
                        .get(header::CONTENT_RANGE)
                        .map(|v| v.to_str().unwrap()),
                    content_range
                );
                assert_eq!(slots.available_permits(), 0);
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                if code != 416 {
                    assert_eq!(&bytes[..], expected);
                }
                assert_eq!(slots.available_permits(), 1);
            }
            std::fs::remove_dir_all(root).unwrap();
        });
    }
}

#[cfg(test)]
#[path = "fdb_http_notify_tests.rs"]
mod notify_tests;

#[cfg(test)]
#[path = "fdb_http_pools_tests.rs"]
mod pools_tests;

#[cfg(test)]
#[path = "fdb_http_queries_tests.rs"]
mod queries_tests;
