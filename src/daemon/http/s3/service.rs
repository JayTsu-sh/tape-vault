//! Anonymous S3 over the Active FDB catalog; writes require an explicit writable owner.
use super::{RequestLimit, bucket_name, logical_bucket_name};
use crate::daemon::drive::{DriveAccessError, DriveHandle, DriveRouting};
use crate::daemon::executor::{ExecRequest, ReadError};
use crate::daemon::http::{self, download};
use crate::daemon::runtime::RuntimeContext;
use crate::ltfs::index::{XATTR_MD5, Xattr};
use crate::ltfs::volume::FileMetadata;
use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, ContentDigest, DriveReadOwner, ManagedCatalog,
    ObjectListRequest, ResolvedPath, WriteRecall,
};
use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, header},
    response::Response,
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use md5::Md5;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use uuid::Uuid;

#[cfg(test)]
mod admission_tests;
mod drive_write;
mod rename;
mod replica;
mod replica_write;
mod write;

mod checksum;
use checksum::UploadChecksum;

const NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const HEADERS_XATTR: &str = "tapers.s3.headers";
const REGION: &str = "us-east-1";

type S3Result<T> = Result<T, S3Error>;

#[derive(Clone)]
struct FdbS3 {
    writable: bool,
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    routes: Arc<BTreeMap<String, ActiveLibraryRoute>>,
    dynamic_routes: bool,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    requests: Arc<RequestLimit>,
    parent_writes: Arc<write::ParentWrites>,
    storage: crate::daemon::media_read::ReadStorageBudget,
    member_requests: Arc<Semaphore>,
    loaded_drives: Arc<Vec<DriveHandle>>,
    recalls: Arc<std::collections::BTreeSet<String>>,
    drive_writes: bool,
}

impl FdbS3 {
    fn refresh_devices(&mut self, serial: Option<&str>) {
        (self.loaded_drives, self.recalls) = self.registry.s3_devices(serial);
    }

    async fn refresh_catalog_routes(&mut self) -> S3Result<()> {
        if self.dynamic_routes {
            self.routes = Arc::new(self.catalog_routes().await?);
        }
        Ok(())
    }

    async fn refresh_replica_routes(&mut self, pool: Uuid) -> S3Result<()> {
        let routes = self
            .catalog
            .replica_bucket_routes(pool, (!self.dynamic_routes).then_some(self.routes.as_ref()))
            .await
            .map_err(catalog_error)?
            .ok_or_else(|| S3Error::new(404, "NoSuchBucket", "指定 bucket 不存在"))?;
        self.routes = Arc::new(routes);
        Ok(())
    }

    async fn catalog_routes(&self) -> S3Result<BTreeMap<String, ActiveLibraryRoute>> {
        Ok(self
            .catalog
            .list_active_managed_libraries()
            .await
            .map_err(catalog_error)?
            .into_iter()
            .map(|(library, route)| (library.changer_serial, route))
            .collect())
    }
}

pub fn loaded_drive_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    drives: Vec<DriveHandle>,
) -> Router {
    build_router(
        catalog,
        routes,
        gateway,
        peers,
        false,
        drives,
        Default::default(),
        false,
        Default::default(),
    )
}

/// Same normal S3 GET, with cold recalls in the listed libraries.
pub fn drive_recall_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    drives: Vec<DriveHandle>,
    recalls: std::collections::BTreeSet<String>,
) -> Router {
    build_router(
        catalog,
        routes,
        gateway,
        peers,
        false,
        drives,
        recalls,
        false,
        Default::default(),
    )
}

/// Isolated drive-owner S3 runtime for ordinary PUT and GET.
pub fn drive_write_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    drives: Vec<DriveHandle>,
    recalls: std::collections::BTreeSet<String>,
) -> Router {
    build_router(
        catalog,
        routes,
        gateway,
        peers,
        false,
        drives,
        recalls,
        true,
        Default::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    loaded_drives: Vec<DriveHandle>,
    recalls: std::collections::BTreeSet<String>,
    drive_writes: bool,
    storage: crate::daemon::media_read::ReadStorageBudget,
) -> Router {
    let registry = http::DynamicLibraryRegistry::from_static(
        routes,
        BTreeMap::new(),
        loaded_drives,
        recalls,
        Vec::new(),
        String::new(),
    );
    build_router_with_registry(
        catalog,
        registry,
        gateway,
        peers,
        writable,
        drive_writes,
        storage,
        false,
        Arc::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_router_with_registry(
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    drive_writes: bool,
    storage: crate::daemon::media_read::ReadStorageBudget,
    dynamic_routes: bool,
    requests: Arc<RequestLimit>,
) -> Router {
    let routes = if dynamic_routes {
        Arc::default()
    } else {
        registry.s3_routes()
    };
    let mut router = Router::new();
    if drive_writes {
        router = router.route(
            "/v1/fdb/replicated-pools/{pool}/archives/{operation}/members/{member}",
            axum::routing::put(replica_write::forwarded_member),
        );
    }
    router.fallback(dispatch).with_state(FdbS3 {
        writable,
        catalog,
        registry,
        routes,
        dynamic_routes,
        gateway,
        peers,
        requests,
        parent_writes: Default::default(),
        storage,
        member_requests: Arc::new(Semaphore::new(32)),
        loaded_drives: Arc::default(),
        recalls: Arc::default(),
        drive_writes,
    })
}

/// Dynamic hot-updatable S3 router backed by a shared `DynamicLibraryRegistry`.
#[allow(clippy::too_many_arguments)]
pub fn drive_ha_router_with_registry(
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    storage: crate::daemon::media_read::ReadStorageBudget,
) -> Router {
    build_router_with_registry(
        catalog,
        registry,
        gateway,
        peers,
        writable,
        writable,
        storage,
        true,
        Arc::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn serve_with_drive_ha_registry(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    storage: crate::daemon::media_read::ReadStorageBudget,
) -> std::io::Result<()> {
    serve_with_drive_ha_registry_limited(
        listen,
        catalog,
        registry,
        gateway,
        peers,
        writable,
        storage,
        Arc::default(),
    )
}

/// Starts the dynamic registry listener with its own configurable request budget.
#[allow(clippy::too_many_arguments)]
pub fn serve_with_drive_ha_registry_limited(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    registry: http::DynamicLibraryRegistry,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    storage: crate::daemon::media_read::ReadStorageBudget,
    requests: Arc<RequestLimit>,
) -> std::io::Result<()> {
    let router = build_router_with_registry(
        catalog, registry, gateway, peers, writable, writable, storage, true, requests,
    );
    http::serve_s3_router(listen, router)
}

#[allow(clippy::too_many_arguments)]
pub fn serve_with_drive_ha(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<RuntimeContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    storage: crate::daemon::media_read::ReadStorageBudget,
    loaded_drives: Vec<DriveHandle>,
    recalls: std::collections::BTreeSet<String>,
) -> std::io::Result<()> {
    let drive_writes = writable && !loaded_drives.is_empty();
    let router = build_router(
        catalog,
        routes,
        gateway,
        peers,
        writable,
        loaded_drives,
        recalls,
        drive_writes,
        storage,
    );
    http::serve_s3_router(listen, router)
}
fn unavailable(reason: impl Into<String>) -> S3Error {
    S3Error::new(503, "ServiceUnavailable", reason)
}
fn catalog_error(error: CatalogError) -> S3Error {
    match error {
        CatalogError::Invalid(reason) => S3Error::new(400, "InvalidArgument", reason),
        _ => unavailable(format!("FDB 目录暂不可用：{error}")),
    }
}

#[derive(Clone)]
struct Bucket {
    serial: Option<String>,
    pool: Uuid,
    logical_library: Option<Uuid>,
    created_at_millis: u64,
}

fn insert_visible_bucket(
    all: &mut BTreeMap<String, Bucket>,
    name: String,
    bucket: Bucket,
) -> S3Result<()> {
    if all.len() >= 4096 {
        return Err(unavailable("S3 bucket 列表超过本入口上限"));
    }
    if all.insert(name, bucket).is_some() {
        return Err(unavailable("S3 bucket 身份冲突"));
    }
    Ok(())
}

async fn physical_buckets(s: &FdbS3) -> S3Result<BTreeMap<String, Bucket>> {
    let mut all = BTreeMap::new();
    for (serial, route) in s.routes.iter() {
        let mut after = None;
        loop {
            let page = s
                .catalog
                .list_active_pools_for_route(serial, *route, after.as_deref(), 100)
                .await
                .map_err(catalog_error)?;
            let scopes = s
                .catalog
                .active_pool_business_scopes(serial, *route, page.items)
                .await
                .map_err(catalog_error)?;
            for (pool, logical_library) in scopes {
                let name = match logical_library {
                    Some(logical) => logical_bucket_name(serial, logical, pool.id),
                    None => bucket_name(serial, &pool.id.to_string()),
                };
                let bucket = Bucket {
                    serial: Some(serial.clone()),
                    pool: pool.id,
                    logical_library,
                    created_at_millis: pool.created_at_millis,
                };
                insert_visible_bucket(&mut all, name, bucket)?;
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
    }
    Ok(all)
}

async fn buckets(s: &FdbS3) -> S3Result<BTreeMap<String, Bucket>> {
    let mut all = physical_buckets(s).await?;
    let mut after = None;
    loop {
        let page = s
            .catalog
            .replicated_buckets(&s.routes, after.as_deref())
            .await
            .map_err(catalog_error)?;
        for (pool, created_at_millis) in page.items {
            let bucket = Bucket {
                serial: None,
                pool,
                logical_library: None,
                created_at_millis,
            };
            insert_visible_bucket(&mut all, format!("replica-{pool}"), bucket)?;
        }
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    check_routes(s).await?;
    Ok(all)
}

fn replica_pool(name: &str) -> Option<Uuid> {
    let id = name.strip_prefix("replica-")?;
    Uuid::parse_str(id)
        .ok()
        .filter(|pool| pool.to_string() == id)
}

fn require_ordinary_bucket_name(name: &str) -> S3Result<()> {
    if !name.strip_prefix("pool-").is_some_and(|hash| {
        hash.len() == 56
            && hash
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(S3Error::new(404, "NoSuchBucket", "指定 bucket 不存在"));
    }
    Ok(())
}

async fn ordinary_bucket(s: &mut FdbS3, name: &str) -> S3Result<Bucket> {
    require_ordinary_bucket_name(name)?;
    let found = s
        .catalog
        .indexed_s3_bucket(name, (!s.dynamic_routes).then_some(s.routes.as_ref()))
        .await
        .map_err(catalog_error)?;
    use crate::managed_catalog::S3BucketLookup;
    let missing = || S3Error::new(404, "NoSuchBucket", "指定 bucket 不存在");
    let (pool, logical_library) = match found {
        S3BucketLookup::Found(pool, logical, route) => {
            if s.dynamic_routes {
                s.routes = Arc::new(BTreeMap::from([(pool.library_serial.clone(), route)]));
            }
            (pool, logical)
        }
        S3BucketLookup::MissingIndex => {
            s.refresh_catalog_routes().await?;
            s.catalog
                .legacy_s3_bucket(name, &s.routes)
                .await
                .map_err(catalog_error)?
                .ok_or_else(missing)?
        }
        S3BucketLookup::Ineligible => return Err(missing()),
    };
    Ok(Bucket {
        serial: Some(pool.library_serial),
        pool: pool.id,
        logical_library,
        created_at_millis: pool.created_at_millis,
    })
}

async fn check_routes(s: &FdbS3) -> S3Result<()> {
    if s.dynamic_routes {
        if &s.catalog_routes().await? != s.routes.as_ref() {
            return Err(unavailable("FDB Active 路由已改变，请重试"));
        }
        return Ok(());
    }
    for (serial, route) in s.routes.iter() {
        if s.catalog
            .active_library_route(serial)
            .await
            .map_err(catalog_error)?
            != Some(*route)
        {
            return Err(unavailable("FDB Active 路由已改变，需要重新启动 S3 入口"));
        }
    }
    Ok(())
}
fn local_round(ctx: &RuntimeContext) -> Option<u64> {
    let status = ctx.status.lock().unwrap_or_else(|e| e.into_inner());
    let owner = status.executor.as_ref()?;
    if status.shutting_down
        || status.catalog_pending
        || !status.executor_ready
        || !owner.fenced
        || owner.node != status.id
    {
        return None;
    }
    // The legacy catalog stays quiesced after Active cutover. FDB qualification
    // is the exact frozen route plus owner epoch, checked separately below.
    ctx.files.serving_deadline(owner.round).map(|_| owner.round)
}
async fn dispatch(State(s): State<FdbS3>, req: Request) -> Response {
    let head = req.method() == "HEAD";
    let allowed = if s.writable || s.drive_writes {
        "GET, HEAD, PUT, DELETE"
    } else {
        "GET, HEAD"
    };
    match dispatch_inner(s, req).await {
        Ok(response) => response,
        Err(error) => {
            let mut response = error.response(head);
            if error.status == 405 {
                response
                    .headers_mut()
                    .insert(header::ALLOW, allowed.parse().unwrap());
            }
            response
        }
    }
}
async fn dispatch_inner(s: FdbS3, mut req: Request) -> S3Result<Response> {
    let peer = req.extensions_mut().remove::<super::PutPeer>();
    let q = query(req.uri().query().unwrap_or(""))?;
    let is_rename = q.contains_key("renameObject");
    let drive_mutation = s.drive_writes && matches!(req.method().as_str(), "DELETE" | "PUT");
    if !matches!(req.method().as_str(), "GET" | "HEAD")
        && !(matches!(req.method().as_str(), "PUT" | "DELETE") && s.writable)
        && !drive_mutation
    {
        return Err(S3Error::new(
            405,
            "MethodNotAllowed",
            "此 FDB S3 owner 不提供该写入操作",
        ));
    }
    if is_rename {
        if req.method() != "PUT" {
            return Err(S3Error::new(
                405,
                "MethodNotAllowed",
                "RenameObject 必须使用 PUT",
            ));
        }
        rename::validate(&req, &q)?;
    } else {
        supported_request_with_time(req.headers(), &q, true)?;
        if matches!(req.method().as_str(), "PUT" | "DELETE") {
            write::validate(&req, &q)?;
        }
    }
    let (bucket, key) = req
        .uri()
        .path()
        .strip_prefix('/')
        .unwrap_or(req.uri().path())
        .split_once('/')
        .unwrap_or((req.uri().path().trim_start_matches('/'), ""));
    let bucket = bucket.to_owned();
    let key = key.to_owned();
    let forwarded = req.headers().contains_key(http::proxy::FORWARDED_HEADER);
    let operation = req.headers().contains_key(replica::OPERATION);
    let ordinary_put = req.method() == "PUT"
        && !is_rename
        && !forwarded
        && !bucket.is_empty()
        && replica_pool(&bucket).is_none();
    if ordinary_put {
        require_ordinary_bucket_name(&bucket)?;
        if !s.drive_writes {
            return Err(S3Error::new(405, "MethodNotAllowed", "此带库当前为只读"));
        }
        if key.is_empty() {
            return Err(S3Error::new(
                501,
                "NotImplemented",
                "对象请求需要对象键且不支持此查询参数",
            ));
        }
        crate::managed_catalog::validate_pool_relative_path(object_path(&key)?.as_bytes())
            .map_err(catalog_error)?;
        write::preflight(&mut req, s.storage.download_bytes)?;
    } else if req.method() == "PUT" && !is_rename && !key.is_empty() {
        let limit = if replica_pool(&bucket).is_some() {
            crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES
        } else {
            s.storage.download_bytes
        };
        write::preflight(&mut req, limit)?;
    }
    if operation && req.method() == "PUT" && !is_rename && !key.is_empty() {
        let invalid_message = if replica_pool(&bucket).is_some() {
            "归档操作 UUID 无效"
        } else {
            "上传操作 UUID 无效"
        };
        supplied_upload_operation(req.headers(), invalid_message)?;
    }
    // A caller-supplied operation can identify an unresolved original PUT.
    // Give only fresh ordinary uploads the short wait and safe retry hint.
    let permit = if ordinary_put && !operation {
        let Some(permit) = acquire_put(&s.requests, peer).await? else {
            let mut response = error_response(503, "SlowDown", "S3 上传等待已达上限", false);
            response.headers_mut().insert(header::RETRY_AFTER, 1.into());
            return Ok(response);
        };
        permit
    } else {
        s.requests.acquire().ok_or_else(|| {
            if req.method() == "PUT" && (forwarded || operation) {
                unavailable("S3 并发请求已达上限，请核实原操作结果")
            } else {
                S3Error::new(503, "SlowDown", "S3 并发请求已达上限")
            }
        })?
    };
    dispatch_bucket_request(s, req, q, bucket, key, permit).await
}

async fn acquire_put(
    requests: &RequestLimit,
    peer: Option<super::PutPeer>,
) -> S3Result<Option<OwnedSemaphorePermit>> {
    use futures_util::FutureExt;
    use nix::libc;
    let mut admission = std::pin::pin!(requests.acquire_put());
    let Some(peer) = peer else {
        return Ok(admission.await);
    };
    if let Some(immediate) = admission.as_mut().now_or_never() {
        return Ok(immediate);
    }
    // Hyper deliberately stops reading while the body is unpolled (notably
    // with Expect). Check only socket hangup, including before accepting a
    // wakeup, without consuming any bytes or initiating 100 Continue.
    let check = || {
        let mut fd = libc::pollfd {
            fd: peer.0,
            events: libc::POLLRDHUP,
            revents: 0,
        };
        loop {
            // SAFETY: fd is one writable pollfd. No socket ownership is taken.
            match unsafe { libc::poll(&mut fd, 1, 0) } {
                0 => return Ok(()),
                -1 if nix::errno::Errno::last() == nix::errno::Errno::EINTR => continue,
                -1 => return Err(unavailable("无法核实上传连接状态")),
                _ => return Err(S3Error::new(400, "IncompleteBody", "上传连接已中断")),
            }
        }
    };
    loop {
        check()?;
        tokio::select! {
            permit = &mut admission => {
                check()?;
                return Ok(permit);
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    }
}

async fn dispatch_bucket_request(
    mut s: FdbS3,
    req: Request,
    q: BTreeMap<String, String>,
    bucket: String,
    key: String,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    if let Some(pool) = replica_pool(&bucket) {
        s.refresh_replica_routes(pool).await?;
        if !key.is_empty() {
            s.refresh_devices(None);
        }
        return replica::dispatch(&s, pool, &bucket, &key, &q, req, permit).await;
    }
    let scope = if bucket.is_empty() {
        None
    } else {
        Some(ordinary_bucket(&mut s, &bucket).await?)
    };
    if req.headers().contains_key(replica::OPERATION)
        && (!s.drive_writes
            || req.method() != "PUT"
            || scope.as_ref().is_none_or(|bucket| bucket.serial.is_none()))
    {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "上传操作 UUID 需要可写池 PUT",
        ));
    }
    if let Some(Bucket {
        serial: Some(serial),
        pool,
        logical_library,
        ..
    }) = &scope
    {
        let drive_mutation = s.drive_writes && matches!(req.method().as_str(), "DELETE" | "PUT");
        if !matches!(req.method().as_str(), "GET" | "HEAD") && !drive_mutation {
            return Err(S3Error::new(405, "MethodNotAllowed", "此带库当前为只读"));
        }
        if key.is_empty() && matches!(req.method().as_str(), "GET" | "HEAD") {
            return bucket_metadata(&s, serial, *pool, &bucket, &q, req.method() == "HEAD").await;
        }
        if q.contains_key("renameObject") {
            let input = rename::input(&req, &bucket, serial, s.routes[serial], *pool)?;
            rename::empty_body(req, s.gateway.wait_timeout).await?;
            return rename::execute(&s, &input, s.routes[serial].initial_owner_epoch).await;
        }
        if key.is_empty() || q.keys().any(|key| key != "x-id") {
            return Err(S3Error::new(
                501,
                "NotImplemented",
                "对象请求需要对象键且不支持此查询参数",
            ));
        }
        let path = object_path(&key)?;
        if s.drive_writes && req.method() == "PUT" {
            s.refresh_devices(Some(serial));
            let operation = write::operation_identity(&req, serial, *pool, &path)?;
            let response =
                drive_write::dispatch_loaded_put(&s, serial, *pool, &path, req, permit).await;
            if let Some((operation, _)) = operation {
                let mut response = response.unwrap_or_else(|error| error.response(false));
                response.headers_mut().insert(
                    replica::OPERATION,
                    operation.to_string().parse().expect("UUID"),
                );
                return Ok(response);
            }
            return response;
        }
        s.catalog
            .drive_ha_admitting(serial, s.routes[serial])
            .await
            .map_err(catalog_error)?;
        if req.method() == "DELETE" {
            return write::delete_on_drive(&s, serial, *pool, &path, req).await;
        }
        let path = format!("/{pool}{path}");
        return dispatch_loaded(&mut s, serial, *pool, *logical_library, &path, req, permit).await;
    }
    let ctx = s.gateway.clone();
    let status = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let owner = status
        .executor
        .as_ref()
        .filter(|e| {
            status.executor_ready
                && !status.shutting_down
                && !status.catalog_pending
                && e.fenced
                && e.node != 0
        })
        .ok_or_else(|| unavailable("S3 owner 正在恢复"))?;
    if owner.node != status.id {
        if req.headers().contains_key("x-tapers-forwarded") {
            return Err(unavailable("S3 owner 已变化，请重试"));
        }
        let address = s
            .peers
            .get(&owner.node)
            .ok_or_else(|| unavailable("未配置 owner S3 地址"))?;
        let response = tokio::time::timeout(
            ctx.wait_timeout,
            crate::daemon::http::proxy::forward_request(req, address, permit, "s3-fdb"),
        )
        .await
        .map_err(|_| S3Error::new(504, "RequestTimeout", "S3 转发超时"))?;
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
        {
            return Err(unavailable("S3 owner 转发失败"));
        }
        return Ok(response);
    }
    let round = owner.round;
    if req.method() != "GET" || q.keys().any(|k| k != "x-id") {
        return Err(S3Error::new(501, "NotImplemented", "仅支持 ListBuckets"));
    }
    s.refresh_catalog_routes().await?;
    let all = buckets(&s).await?;
    if local_round(&ctx) != Some(round) {
        return Err(unavailable("统一入口多数派许可已失效"));
    }
    let mut names = String::new();
    for (name, bucket) in all {
        let time = chrono::DateTime::from_timestamp_millis(bucket.created_at_millis as i64)
            .ok_or_else(|| unavailable("池创建时间无效"))?
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        names.push_str(&format!(
            "<Bucket><Name>{}</Name><CreationDate>{time}</CreationDate></Bucket>",
            xml(&name)
        ));
    }
    Ok(xml_response(
        200,
        &format!(
            "<ListAllMyBucketsResult xmlns=\"{NS}\"><Owner><ID>tape-rs</ID><DisplayName>tape-rs</DisplayName></Owner><Buckets>{names}</Buckets></ListAllMyBucketsResult>"
        ),
        false,
    ))
}

async fn bucket_metadata(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    bucket: &str,
    q: &BTreeMap<String, String>,
    head: bool,
) -> S3Result<Response> {
    if head {
        return Ok(xml_response(200, "", true));
    }
    if q.contains_key("location") {
        if q.keys()
            .any(|key| !matches!(key.as_str(), "location" | "x-id"))
        {
            return Err(S3Error::new(
                400,
                "InvalidArgument",
                "location 不接受列举参数",
            ));
        }
        return Ok(xml_response(
            200,
            &format!("<LocationConstraint xmlns=\"{NS}\"/>"),
            false,
        ));
    }
    list(s, Some(serial), pool, bucket, q).await
}

fn tag(namespace: Uuid, id: Uuid, version: u64) -> String {
    format!("\"fdb-{}-{}-{version}\"", namespace.simple(), id.simple())
}
fn token(bucket: &str, namespace: Uuid, prefix: &str, delimiter: &str, last: &str) -> String {
    URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&(2, bucket, namespace.to_string(), prefix, delimiter, last)).unwrap(),
    )
}
fn cursor(
    value: &str,
    bucket: &str,
    namespace: Uuid,
    prefix: &str,
    delimiter: &str,
) -> S3Result<String> {
    let bad = || {
        S3Error::new(
            400,
            "InvalidArgument",
            "续页 token 不属于本次查询或 Active namespace",
        )
    };
    if value.len() > 16384 {
        return Err(bad());
    }
    let bytes = URL_SAFE_NO_PAD.decode(value).map_err(|_| bad())?;
    let (version, b, ns, p, d, last): (u8, String, String, String, String, String) =
        serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if version != 2
        || b != bucket
        || ns != namespace.to_string()
        || p != prefix
        || d != delimiter
        || last.len() > 2048
        || last.contains('\0')
    {
        return Err(bad());
    }
    Ok(last)
}
async fn list(
    s: &FdbS3,
    serial: Option<&str>,
    pool: Uuid,
    bucket: &str,
    q: &BTreeMap<String, String>,
) -> S3Result<Response> {
    let v2 = match q.get("list-type").map(String::as_str) {
        None => false,
        Some("2") => true,
        _ => return Err(S3Error::new(400, "InvalidArgument", "list-type 须为 2")),
    };
    if q.keys().any(|k| {
        !matches!(
            k.as_str(),
            "list-type"
                | "max-keys"
                | "prefix"
                | "delimiter"
                | "encoding-type"
                | "continuation-token"
                | "start-after"
                | "marker"
                | "fetch-owner"
                | "x-id"
        )
    }) || (v2 && q.contains_key("marker"))
        || (!v2 && (q.contains_key("continuation-token") || q.contains_key("start-after")))
        || q.get("fetch-owner")
            .is_some_and(|v| !matches!(v.as_str(), "true" | "false"))
    {
        return Err(S3Error::new(400, "InvalidArgument", "列举参数组合无效"));
    }
    let max = q
        .get("max-keys")
        .map(|s| {
            s.parse::<usize>()
                .ok()
                .filter(|n| *n <= 1000)
                .ok_or_else(|| S3Error::new(400, "InvalidArgument", "max-keys 须为 0..1000"))
        })
        .transpose()?
        .unwrap_or(1000);
    let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
    let delimiter = q.get("delimiter").map(String::as_str).unwrap_or("");
    if !matches!(delimiter, "" | "/") {
        return Err(S3Error::new(501, "NotImplemented", "delimiter 只支持 /"));
    }
    let encoded = match q.get("encoding-type").map(String::as_str) {
        None => false,
        Some("url") => true,
        _ => {
            return Err(S3Error::new(
                400,
                "InvalidArgument",
                "encoding-type 须为 url",
            ));
        }
    };
    let namespace = serial.map_or(pool, |serial| s.routes[serial].route.namespace);
    let start = q
        .get(if v2 { "start-after" } else { "marker" })
        .map(String::as_str)
        .unwrap_or("");
    let after = q
        .get("continuation-token")
        .map(|t| cursor(t, bucket, namespace, prefix, delimiter))
        .transpose()?
        .unwrap_or_else(|| start.to_owned());
    if !encoded
        && [prefix, delimiter, start]
            .iter()
            .any(|v| !v.chars().all(xml_character))
    {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "列举参数含非法 XML 字符，请使用 encoding-type=url",
        ));
    }
    let query = ObjectListRequest {
        pool,
        prefix,
        delimiter,
        max_keys: max,
        start_after: &after,
    };
    let page = match serial {
        Some(serial) => {
            s.catalog
                .list_active_objects_for_route(serial, s.routes[serial], query)
                .await
        }
        None => s.catalog.list_replica_objects(&s.routes, query).await,
    }
    .map_err(catalog_error)?;
    let esc = |v: &str| {
        xml(&if encoded {
            crate::client::encode_query(v)
        } else {
            v.to_owned()
        })
    };
    let mut body = format!(
        "<ListBucketResult xmlns=\"{NS}\"><Name>{}</Name><Prefix>{}</Prefix><MaxKeys>{max}</MaxKeys><IsTruncated>{}</IsTruncated>",
        xml(bucket),
        esc(prefix),
        page.next.is_some()
    );
    if !delimiter.is_empty() {
        body.push_str(&format!("<Delimiter>{}</Delimiter>", esc(delimiter)));
    }
    if encoded {
        body.push_str("<EncodingType>url</EncodingType>");
    }
    if v2 {
        body.push_str(&format!("<KeyCount>{}</KeyCount>", page.items.len()));
        if let Some(t) = q.get("continuation-token") {
            body.push_str(&format!(
                "<ContinuationToken>{}</ContinuationToken>",
                xml(t)
            ));
        }
        if !start.is_empty() {
            body.push_str(&format!("<StartAfter>{}</StartAfter>", esc(start)));
        }
        if let Some(next) = &page.next {
            let last = std::str::from_utf8(next).map_err(|_| unavailable("非 UTF-8 对象游标"))?;
            body.push_str(&format!(
                "<NextContinuationToken>{}</NextContinuationToken>",
                token(bucket, namespace, prefix, delimiter, last)
            ));
        }
    } else {
        body.push_str(&format!("<Marker>{}</Marker>", esc(start)));
        if let Some(next) = &page.next {
            body.push_str(&format!(
                "<NextMarker>{}</NextMarker>",
                esc(std::str::from_utf8(next).map_err(|_| unavailable("非 UTF-8 对象游标"))?)
            ));
        }
    }
    for item in page.items {
        if !encoded && !item.key.chars().all(xml_character) {
            return Err(S3Error::new(
                400,
                "InvalidArgument",
                "对象名含非法 XML 字符，请使用 encoding-type=url",
            ));
        }
        if let Some((id, head)) = item.file {
            body.push_str(&format!("<Contents><Key>{}</Key><ETag>{}</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass>",esc(&item.key),xml(&tag(namespace,id,head.version)),head.size));
            if let Some(time) = item
                .modified
                .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            {
                body.push_str(&format!(
                    "<LastModified>{}</LastModified>",
                    time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                ));
            }
            if !v2 || q.get("fetch-owner").is_some_and(|v| v == "true") {
                body.push_str("<Owner><ID>tape-rs</ID><DisplayName>tape-rs</DisplayName></Owner>");
            }
            body.push_str("</Contents>");
        } else {
            body.push_str(&format!(
                "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>",
                esc(&item.key)
            ));
        }
    }
    body.push_str("</ListBucketResult>");
    Ok(xml_response(200, &body, false))
}

async fn metadata(s: &FdbS3, serial: &str, pool: Uuid, path: &str) -> S3Result<ResolvedPath> {
    let resolved = s
        .catalog
        .resolve_active_metadata_for_route(serial, path.as_bytes(), s.routes[serial])
        .await
        .map_err(catalog_error)?;
    object_metadata(resolved, serial, pool)
}

fn object_metadata(
    resolved: Option<ResolvedPath>,
    serial: &str,
    pool: Uuid,
) -> S3Result<ResolvedPath> {
    match resolved {
        Some(mut value @ ResolvedPath::File { .. }) => {
            let ResolvedPath::File {
                ref placement,
                ref copy,
                ref mut attributes,
                ..
            } = value
            else {
                unreachable!()
            };
            if placement.pool_id != pool || placement.library_serial != serial {
                return Err(S3Error::new(404, "NoSuchKey", "指定池中不存在此对象"));
            }
            if copy.media.as_ref().is_some_and(|m| m.native_symlink) {
                return Err(S3Error::new(
                    409,
                    "InvalidObjectState",
                    "S3 不跟随原生符号链接",
                ));
            }
            // Catalog materialization can change how filesystem attributes are
            // carried in this snapshot. S3 response checks use object metadata.
            *attributes = None;
            Ok(value)
        }
        _ => Err(S3Error::new(404, "NoSuchKey", "对象不存在或是目录")),
    }
}

fn http_time(value: &str) -> Option<i64> {
    let time = match httpdate::parse_http_date(value) {
        Ok(time) => time,
        Err(_) => {
            return chrono::DateTime::parse_from_rfc2822(value)
                .ok()
                .filter(|date| date.timestamp() < 0)
                .map(|date| date.timestamp());
        }
    };
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(time) => i64::try_from(time.as_secs()).ok(),
        Err(error) => i64::try_from(error.duration().as_secs())
            .ok()
            .map(|time| -time),
    }
}

fn condition_status(headers: &HeaderMap, etag: &str, modified: Option<i64>) -> S3Result<u16> {
    let if_match = header_text(headers, "if-match")?;
    let if_none = header_text(headers, "if-none-match")?;
    let matches = |value: &str, weak: bool| {
        value.split(',').any(|tag| {
            let tag = tag.trim();
            tag == "*" || tag == etag || (weak && tag.strip_prefix("W/") == Some(etag))
        })
    };
    if let Some(value) = if_match {
        if !matches(value, false) {
            return Ok(412);
        }
    } else if let Some(date) = header_text(headers, "if-unmodified-since")?.and_then(http_time)
        && modified.ok_or_else(|| unavailable("对象修改时间缺失"))? > date
    {
        return Ok(412);
    }
    if let Some(value) = if_none {
        if matches(value, true) {
            return Ok(304);
        }
    } else if let Some(date) = header_text(headers, "if-modified-since")?.and_then(http_time)
        && modified.ok_or_else(|| unavailable("对象修改时间缺失"))? <= date
    {
        return Ok(304);
    }
    Ok(200)
}
#[derive(Clone, Copy)]
enum ReadDestination<'a> {
    Metadata,
    Loaded(&'a DriveHandle, &'a DriveReadOwner),
}

impl ReadDestination<'_> {
    async fn check(self, s: &FdbS3, serial: &str) -> S3Result<()> {
        match self {
            Self::Metadata => s
                .catalog
                .drive_ha_admitting(serial, s.routes[serial])
                .await
                .map_err(catalog_error),
            Self::Loaded(drive, owner) => {
                if local_round(&drive.context) != Some(owner.claim.round) {
                    return Err(unavailable("目标驱动器 owner 或多数派许可已变化"));
                }
                s.catalog
                    .require_drive_read_owner(serial, s.routes[serial], owner)
                    .await
                    .map_err(catalog_error)
            }
        }
    }
}

fn read_routing<'a, 'b>(s: &'a FdbS3, serial: &'b str) -> DriveRouting<'a, 'b> {
    DriveRouting {
        catalog: &s.catalog,
        drives: &s.loaded_drives,
        serial,
        route: s.routes[serial],
    }
}

fn drive_access_error(error: DriveAccessError) -> S3Error {
    match error {
        DriveAccessError::Catalog(error) => catalog_error(error),
        DriveAccessError::Unavailable(detail) => unavailable(detail),
    }
}

async fn loaded_target<'a>(
    s: &'a FdbS3,
    serial: &str,
    volume: Uuid,
) -> S3Result<Option<(&'a DriveHandle, DriveReadOwner)>> {
    read_routing(s, serial)
        .loaded_target(volume)
        .await
        .map_err(drive_access_error)
}

async fn wait_for_recall<'a>(
    s: &'a FdbS3,
    serial: &str,
    pool: Uuid,
    volume: Uuid,
    write: Option<WriteRecall>,
) -> S3Result<(&'a DriveHandle, DriveReadOwner)> {
    read_routing(s, serial)
        .wait_for_recall(pool, volume, write, s.gateway.wait_timeout, s.drive_writes)
        .await
        .map_err(drive_access_error)
}

fn ready_drive_node(drive: &DriveHandle, owner: &DriveReadOwner) -> S3Result<u64> {
    drive.ready_node(owner).map_err(drive_access_error)
}

async fn dispatch_loaded(
    s: &mut FdbS3,
    serial: &str,
    pool: Uuid,
    logical_library: Option<Uuid>,
    path: &str,
    mut request: Request,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    use crate::daemon::media_read::range::PreparedWholeRead;
    const EXPECTED: &str = "x-tapers-loaded-drive-round";
    let head_only = request.method() == "HEAD";
    let (before, loaded) = if head_only {
        (metadata(s, serial, pool, path).await?, Ok(None))
    } else {
        s.refresh_devices(Some(serial));
        let names: Vec<_> = s
            .loaded_drives
            .iter()
            .filter(|drive| drive.library == serial)
            .map(|drive| drive.drive.as_str())
            .collect();
        let route = s.routes[serial];
        let headers = request.headers();
        let (resolved, loaded) = s
            .catalog
            .admit_loaded_object_read(
                serial,
                path.as_bytes(),
                route,
                logical_library,
                &names,
                |resolved| {
                    let ResolvedPath::File {
                        id,
                        head,
                        object_metadata,
                        ..
                    } = resolved
                    else {
                        return false;
                    };
                    let etag = tag(route.route.namespace, *id, head.version);
                    let modified = object_metadata.as_ref().and_then(|meta| meta.modified);
                    parse_get(headers, &etag, modified, head.size, false)
                        .is_ok_and(|parsed| parsed.status == 200 && parsed.bounds != Some(Err(())))
                },
            )
            .await
            .map_err(catalog_error)?;
        (object_metadata(resolved, serial, pool)?, loaded)
    };
    let ResolvedPath::File {
        id,
        head,
        copy,
        object_metadata,
        ..
    } = &before
    else {
        unreachable!()
    };
    let etag = tag(s.routes[serial].route.namespace, *id, head.version);
    let modified = object_metadata.as_ref().and_then(|meta| meta.modified);
    let parsed = parse_get(request.headers(), &etag, modified, head.size, head_only)?;
    if head_only || parsed.status != 200 || parsed.bounds == Some(Err(())) {
        return get(
            s,
            serial,
            pool,
            path,
            request.headers(),
            head_only,
            Some(before),
            ReadDestination::Metadata,
            None,
            permit,
        )
        .await;
    }
    let cold = s.recalls.contains(serial)
        && request.method() == axum::http::Method::GET
        && !request.headers().contains_key("x-tapers-forwarded");
    let ((drive, owner), prepared) = if let Some(owner) = loaded.map_err(catalog_error)? {
        let drive = s
            .loaded_drives
            .iter()
            .find(|drive| drive.library == serial && drive.drive == owner.drive)
            .ok_or_else(|| unavailable("目标驱动器执行器尚未就绪"))?;
        ((drive, owner), None)
    } else if cold {
        let namespace = s.routes[serial].route.namespace;
        s.catalog
            .require_cold_read_layout(namespace, *id, head)
            .await
            .map_err(catalog_error)?;
        let prepare = async {
            if parsed.bounds.is_some() {
                return None;
            }
            let (binding, checksums) = s
                .catalog
                .prefetch_whole_checksums(namespace, *id, head)
                .await
                .ok()??;
            PreparedWholeRead::new(binding, checksums, head.size).ok()
        };
        let (target, prepared) = tokio::join!(
            wait_for_recall(s, serial, pool, copy.volume_id, None),
            tokio::time::timeout(std::time::Duration::from_secs(1), prepare),
        );
        (target?, prepared.ok().flatten())
    } else {
        return Err(unavailable("目标卷尚未在可用驱动器中装载"));
    };
    let local = ready_drive_node(drive, &owner)?;
    let expected = owner.claim.round.to_string();
    if request.headers().contains_key("x-tapers-forwarded")
        && request
            .headers()
            .get(EXPECTED)
            .is_none_or(|value| value.as_bytes() != expected.as_bytes())
    {
        return Err(unavailable("转发期间驱动器 owner 已变化"));
    }
    if local != u64::from(owner.claim.node) {
        drop(prepared);
        if request.headers().contains_key("x-tapers-forwarded") {
            return Err(unavailable("目标驱动器 owner 已变化"));
        }
        let address = s
            .peers
            .get(&u64::from(owner.claim.node))
            .ok_or_else(|| unavailable("未配置驱动器 owner S3 地址"))?;
        request
            .headers_mut()
            .insert(EXPECTED, expected.parse().expect("数字代次"));
        let response = tokio::time::timeout(
            drive.context.wait_timeout,
            crate::daemon::http::proxy::forward_request(request, address, permit, "s3-fdb"),
        )
        .await
        .map_err(|_| S3Error::new(504, "RequestTimeout", "驱动器读取转发超时"))?;
        if response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
        {
            return Err(unavailable("目标驱动器 owner 转发失败"));
        }
        return Ok(response);
    }
    get(
        s,
        serial,
        pool,
        path,
        request.headers(),
        head_only,
        Some(before),
        ReadDestination::Loaded(drive, &owner),
        prepared,
        permit,
    )
    .await
}

struct ParsedGet<'a> {
    status: u16,
    range: Option<&'a str>,
    bounds: Option<Result<(u64, u64), ()>>,
}

fn parse_get<'a>(
    headers: &'a HeaderMap,
    etag: &str,
    modified: Option<i64>,
    total: u64,
    head_only: bool,
) -> S3Result<ParsedGet<'a>> {
    for name in [
        header::RANGE,
        header::IF_MATCH,
        header::IF_NONE_MATCH,
        header::IF_MODIFIED_SINCE,
        header::IF_UNMODIFIED_SINCE,
    ] {
        if headers.get_all(name).iter().count() > 1 {
            return Err(S3Error::new(
                400,
                "InvalidArgument",
                "条件或 Range 请求头重复",
            ));
        }
    }
    if header_text(headers, "x-amz-checksum-mode")?.is_some_and(|v| v != "ENABLED") {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "checksum-mode 须为 ENABLED",
        ));
    }
    let status = condition_status(headers, etag, modified)?;
    let range = header_text(headers, "range")?;
    let parsed = range
        .filter(|_| status == 200)
        .map(|r| {
            download::parse_range(r, total)
                .ok_or_else(|| S3Error::new(400, "InvalidArgument", "只支持单个字节 Range"))
        })
        .transpose()?;
    if !head_only
        && let Some(Ok((start, end))) = parsed
        && end - start > crate::daemon::media_read::range::MAX_RANGE_BYTES
    {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            format!(
                "单次 Range 读取上限为 {} MiB",
                crate::daemon::media_read::range::MAX_RANGE_MIB
            ),
        ));
    }
    Ok(ParsedGet {
        status,
        range,
        bounds: parsed,
    })
}

#[allow(clippy::too_many_arguments)]
async fn get(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    headers: &HeaderMap,
    head_only: bool,
    before: Option<ResolvedPath>,
    destination: ReadDestination<'_>,
    prepared: Option<crate::daemon::media_read::range::PreparedWholeRead>,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    let before = match before {
        Some(before) => before,
        None => metadata(s, serial, pool, path).await?,
    };
    let ResolvedPath::File {
        id,
        ref head,
        ref object_metadata,
        ..
    } = before
    else {
        unreachable!()
    };
    let etag = tag(s.routes[serial].route.namespace, id, head.version);
    let modified = object_metadata.as_ref().and_then(|meta| meta.modified);
    let ParsedGet {
        status,
        range,
        bounds: parsed,
    } = parse_get(headers, &etag, modified, head.size, head_only)?;
    let mut response = if status == 412 {
        S3Error::new(412, "PreconditionFailed", "对象不满足请求条件").response(head_only)
    } else if status == 304 {
        xml_response(304, "", true)
    } else if parsed == Some(Err(())) {
        let mut r = S3Error::new(416, "InvalidRange", "请求范围超出对象长度").response(head_only);
        r.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes */{}", head.size).parse().unwrap(),
        );
        r
    } else if head_only {
        let mut r = xml_response(200, "", true);
        let (start, end) = parsed.and_then(Result::ok).unwrap_or((0, head.size));
        r.headers_mut()
            .insert(header::CONTENT_LENGTH, (end - start).into());
        if parsed.is_some() {
            *r.status_mut() = axum::http::StatusCode::PARTIAL_CONTENT;
            r.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{}/{}", end - 1, head.size)
                    .parse()
                    .unwrap(),
            );
        }
        r
    } else {
        destination.check(s, serial).await?;
        let permit = Arc::new(permit);
        let ReadDestination::Loaded(drive, owner) = &destination else {
            unreachable!("metadata request cannot read");
        };
        use crate::daemon::media_read::range::StreamReadRequest;
        let request = if let Some(Ok((start, end))) = parsed {
            StreamReadRequest::S3Range { start, end }
        } else {
            StreamReadRequest::Whole {
                object: Some((id, head.version)),
                length: head.size,
            }
        };
        let streamed = crate::daemon::http::drive_download::stream_loaded_content(
            &drive.context,
            drive.read_control.as_ref(),
            owner,
            crate::daemon::executor::LoadedRead::File {
                path: path.into(),
                pool,
                object: Some((id, head.version)),
            },
            request,
            prepared,
            head.size,
            permit.clone(),
        )
        .await;
        let r = if let Some(streamed) = streamed {
            streamed
        } else {
            match destination {
                ReadDestination::Metadata => unreachable!("metadata request cannot read"),
                ReadDestination::Loaded(drive, owner) => {
                    crate::daemon::http::drive_download::read_loaded_content(
                        drive.context.clone(),
                        drive.read_control.as_ref(),
                        owner.clone(),
                        crate::daemon::executor::LoadedRead::File {
                            path: path.into(),
                            pool,
                            object: Some((id, head.version)),
                        },
                        range.map(str::to_owned),
                        permit,
                    )
                    .await
                }
            }
        };
        if !matches!(r.status().as_u16(), 200 | 206) {
            return Err(S3Error::new(
                if r.status().as_u16() == 504 { 504 } else { 503 },
                "ServiceUnavailable",
                "FDB owner 内容读取失败，请重试",
            ));
        }
        if metadata(s, serial, pool, path).await? != before {
            return Err(S3Error::new(
                409,
                "OperationAborted",
                "读取期间对象版本已改变，请重试",
            ));
        }
        let (start, end) = parsed.and_then(Result::ok).unwrap_or((0, head.size));
        if r.headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            != Some(end - start)
        {
            return Err(unavailable("响应正文长度与 FDB 对象记录不符"));
        }
        r
    };
    destination.check(s, serial).await?;
    response
        .headers_mut()
        .insert(header::ETAG, etag.parse().unwrap());
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    response.headers_mut().insert(
        "x-amz-request-id",
        Uuid::new_v4().simple().to_string().parse().unwrap(),
    );
    if let Some(time) = modified.and_then(|time| chrono::DateTime::from_timestamp(time, 0)) {
        response.headers_mut().insert(
            header::LAST_MODIFIED,
            time.format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
                .parse()
                .expect("HTTP date"),
        );
    }
    if response.status().as_u16() == 304 {
        response.headers_mut().remove(header::CONTENT_LENGTH);
        response.headers_mut().remove(header::CONTENT_TYPE);
        if let Some(metadata) = object_metadata {
            for name in ["cache-control", "expires"] {
                if let Some(value) = metadata.headers.get(name) {
                    response.headers_mut().insert(
                        axum::http::HeaderName::from_static(name),
                        value.parse().expect("validated metadata value"),
                    );
                }
            }
        }
    }
    if matches!(response.status().as_u16(), 200 | 206) {
        // The internal download policy is not stored S3 object metadata.
        response.headers_mut().remove(header::CACHE_CONTROL);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/octet-stream".parse().unwrap(),
        );
        if let Some(metadata) = object_metadata {
            for (name, value) in &metadata.headers {
                if name.starts_with("x-amz-checksum-") {
                    continue;
                }
                response.headers_mut().insert(
                    axum::http::HeaderName::from_bytes(name.as_bytes())
                        .expect("validated metadata name"),
                    value.parse().expect("validated metadata value"),
                );
            }
        }
        if range.is_none()
            && header_text(headers, "x-amz-checksum-mode")? == Some("ENABLED")
            && let ResolvedPath::File { ref copy, .. } = before
            && let ContentDigest::Sha256(bytes) = copy.content_digest
        {
            if let Some(crc32) = object_metadata
                .as_ref()
                .and_then(|metadata| checksum::stored_crc32(&metadata.headers, &bytes))
            {
                response
                    .headers_mut()
                    .insert("x-amz-checksum-crc32", crc32.parse().expect("Base64"));
            } else {
                response.headers_mut().insert(
                    "x-amz-checksum-sha256",
                    STANDARD.encode(bytes).parse().unwrap(),
                );
            }
        }
    }
    Ok(response)
}

#[derive(Debug)]
struct S3Error {
    status: u16,
    code: &'static str,
    message: String,
}
impl S3Error {
    fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }
    fn response(&self, head: bool) -> Response {
        error_response(self.status, self.code, &self.message, head)
    }
}
fn error_response(status: u16, code: &str, message: &str, head: bool) -> Response {
    xml_response(
        status,
        &format!(
            "<Error><Code>{}</Code><Message>{}</Message></Error>",
            xml(code),
            xml(message)
        ),
        head,
    )
}
fn xml_response(status: u16, value: &str, head: bool) -> Response {
    let body = if head {
        String::new()
    } else {
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>{value}")
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/xml")
        .header(header::CONTENT_LENGTH, body.len())
        .header(header::CONNECTION, "close")
        .header(
            "x-amz-request-id",
            uuid::Uuid::new_v4().simple().to_string(),
        )
        .header("x-amz-bucket-region", REGION)
        .body(Body::from(body))
        .unwrap()
}
fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
fn xml_character(c: char) -> bool {
    matches!(c, '\u{9}' | '\u{a}' | '\u{d}' | '\u{20}'..='\u{d7ff}'
        | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}
fn decode(value: &str) -> Result<String, S3Error> {
    let mut out = Vec::with_capacity(value.len());
    let mut bytes = value.as_bytes().iter().copied();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let digit = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
            let a = bytes.next().and_then(digit);
            let b = bytes.next().and_then(digit);
            let (Some(a), Some(b)) = (a, b) else {
                return Err(S3Error::new(400, "InvalidURI", "百分号编码非法"));
            };
            out.push(a * 16 + b);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).map_err(|_| S3Error::new(400, "InvalidURI", "对象名须为 UTF-8"))
}
fn query(value: &str) -> Result<BTreeMap<String, String>, S3Error> {
    let mut out = BTreeMap::new();
    for field in value.split('&').filter(|v| !v.is_empty()) {
        let (k, v) = field.split_once('=').unwrap_or((field, ""));
        if out.insert(decode(k)?, decode(v)?).is_some() {
            return Err(S3Error::new(400, "InvalidArgument", "查询参数重复"));
        }
    }
    Ok(out)
}
fn supported_request(headers: &HeaderMap, query: &BTreeMap<String, String>) -> Result<(), S3Error> {
    supported_request_with_time(headers, query, false)
}

fn supported_request_with_time(
    headers: &HeaderMap,
    query: &BTreeMap<String, String>,
    time_conditions: bool,
) -> Result<(), S3Error> {
    if (!time_conditions
        && (headers.contains_key(header::IF_MODIFIED_SINCE)
            || headers.contains_key(header::IF_UNMODIFIED_SINCE)))
        || headers.contains_key(header::IF_RANGE)
        || headers
            .keys()
            .any(|k| k.as_str().starts_with("x-amz-if-match-"))
    {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "暂不支持时间、大小或 If-Range 条件，请勿依赖这些条件执行操作",
        ));
    }
    if query.keys().any(|k| {
        !matches!(
            k.as_str(),
            "x-id"
                | "list-type"
                | "prefix"
                | "delimiter"
                | "max-keys"
                | "continuation-token"
                | "start-after"
                | "encoding-type"
                | "fetch-owner"
                | "marker"
                | "location"
        )
    }) {
        return Err(S3Error::new(501, "NotImplemented", "此 S3 子操作尚未实现"));
    }
    if headers.contains_key(header::TRANSFER_ENCODING)
        || headers.contains_key("x-amz-trailer")
        || headers
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(',')
                    .any(|s| s.trim().eq_ignore_ascii_case("aws-chunked"))
            })
        || headers
            .get("x-amz-content-sha256")
            .is_some_and(|v| v.as_bytes().starts_with(b"STREAMING-"))
    {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "上传须使用 Content-Length；不支持 aws-chunked 或 trailer",
        ));
    }
    if headers.keys().any(|k| {
        k.as_str().starts_with("x-amz-rename-")
            || k.as_str() == "x-amz-client-token"
            || k.as_str().starts_with("x-amz-server-side-encryption")
            || k.as_str().starts_with("x-amz-grant-")
            || matches!(
                k.as_str(),
                "x-amz-acl"
                    | "x-amz-copy-source"
                    | "x-amz-tagging"
                    | "x-amz-website-redirect-location"
                    | "x-amz-write-offset-bytes"
                    | "x-amz-expected-bucket-owner"
                    | "x-amz-request-payer"
                    | "x-amz-object-lock-mode"
                    | "x-amz-object-lock-retain-until-date"
                    | "x-amz-object-lock-legal-hold"
            )
    }) {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "不支持 ACL、复制、标签、加密或存储策略",
        ));
    }
    if headers
        .get("x-amz-storage-class")
        .is_some_and(|v| v != "STANDARD")
    {
        return Err(S3Error::new(
            501,
            "NotImplemented",
            "仅支持 STANDARD 存储类别",
        ));
    }
    Ok(())
}
fn object_path(key: &str) -> Result<String, S3Error> {
    let key = decode(key)?;
    decoded_object_path(&key)
}
fn decoded_object_path(key: &str) -> Result<String, S3Error> {
    if key.is_empty()
        || key.chars().any(|c| c.is_control() || !xml_character(c))
        || key
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        || key.split('/').next() == Some(".tapers")
    {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "对象名必须能无损映射到普通相对文件路径",
        ));
    }
    Ok(format!("/{key}"))
}

fn supplied_upload_operation(headers: &HeaderMap, invalid_message: &str) -> S3Result<Option<Uuid>> {
    header_text(headers, replica::OPERATION)?
        .map(|value| {
            Uuid::parse_str(value)
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or_else(|| S3Error::new(400, "InvalidArgument", invalid_message))
        })
        .transpose()
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, S3Error> {
    headers
        .get(name)
        .map(|v| {
            v.to_str()
                .map_err(|_| S3Error::new(400, "InvalidArgument", format!("请求头 {name} 非法")))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_or_corrupt_catalog_reference_is_service_unavailable() {
        for error in [CatalogError::Incomplete, CatalogError::Corrupt("测试损坏")] {
            let error = catalog_error(error);
            assert_eq!(error.code, "ServiceUnavailable");
            assert_eq!(
                error.response(false).status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(
                error.response(true).status(),
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }

    #[test]
    fn s3_object_metadata_is_stable_when_filesystem_attributes_materialize() {
        use crate::managed_catalog::{
            ContentDigest, CopyOrigin, FileHead, NodeAttributes, PhysicalCopy, VolumePlacement,
        };

        let serial = "SIM";
        let pool = Uuid::new_v4();
        let volume = Uuid::new_v4();
        let published = ResolvedPath::File {
            id: Uuid::new_v4(),
            head: FileHead {
                version: 1,
                size: 1024,
                copy_id: Uuid::new_v4(),
            },
            copy: Box::new(PhysicalCopy {
                version: 1,
                origin: CopyOrigin::FileRequest { request_epoch: 1 },
                volume_id: volume,
                volume_generation: 1,
                volume_scan_id: Uuid::new_v4(),
                ltfs_file_uid: 2,
                size: 1024,
                content_digest: ContentDigest::Sha256([7; 32]),
                media: None,
            }),
            placement: VolumePlacement {
                namespace: Uuid::new_v4(),
                pool_id: pool,
                library_serial: serial.into(),
                barcode: "T001L8".into(),
                volume_id: volume,
            },
            attributes: None,
            object_metadata: None,
        };
        let mut materialized = published.clone();
        let ResolvedPath::File { attributes, .. } = &mut materialized else {
            unreachable!()
        };
        *attributes = Some(
            NodeAttributes::new(
                crate::ltfs::index::NodeMeta {
                    file_uid: 2,
                    ..Default::default()
                },
                vec![],
                None,
            )
            .unwrap(),
        );
        let view = object_metadata(Some(published), serial, pool).unwrap();
        assert_eq!(
            object_metadata(Some(materialized.clone()), serial, pool).unwrap(),
            view
        );
        let ResolvedPath::File { head, .. } = &mut materialized else {
            unreachable!()
        };
        head.version += 1;
        assert_ne!(
            object_metadata(Some(materialized), serial, pool).unwrap(),
            view
        );
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
    async fn ordinary_s3_bucket_survives_unrelated_route_admission() {
        use crate::logical_library::{CreateLogicalLibrary, LogicalLibraryResources};
        use crate::managed_catalog::{
            DeviceClaim, InitialRegistrationUpdate, LogicalLibraryCreation, PoolPolicy, PoolRecord,
        };
        use crate::scsi::reservation::PrStatus;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let ns = Uuid::new_v4();
        let serial = format!("S3-A-{ns}");
        let drive = format!("S3-D-{ns}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let claim = DeviceClaim { node: 1, round: 1 };
        catalog
            .begin_recall_changer(
                &serial,
                route,
                claim,
                &PrStatus {
                    generation: 0,
                    keys: vec![],
                    holder: None,
                },
            )
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        for update in [
            InitialRegistrationUpdate::Issue,
            InitialRegistrationUpdate::Confirm,
        ] {
            catalog
                .update_initial_registration(&serial, route, &serial, claim, issue, update)
                .await
                .unwrap();
        }
        catalog
            .confirm_recall_changer(&serial, route, claim)
            .await
            .unwrap();
        catalog.record_changer_inventory(&serial, route, claim, &serde_json::json!({
            "library_serial":serial, "owner":1, "round":1,
            "observed_at":crate::ltfs::label::ltfs_time_now(),
            "volumes":[], "drives":[{"serial":drive,"address":1,"barcode":null}],
            "num_of_slots":1, "num_of_ieslots":0, "slot_layout":{"storage_start":1001,"ie_start":0},
            "scsi_vendor_id":"IBM", "scsi_product_id":"TEST", "scsi_firmware_revision":"1",
        })).await.unwrap();
        let logical = Uuid::new_v4();
        assert!(matches!(
            catalog
                .create_logical_library(
                    &serial,
                    route,
                    None,
                    CreateLogicalLibrary {
                        version: 1,
                        id: logical,
                        name: "logical-a".into(),
                        resources: LogicalLibraryResources {
                            drives: vec![drive],
                            storage_slots: vec![1001],
                            ie_slots: vec![]
                        },
                    }
                )
                .await
                .unwrap(),
            LogicalLibraryCreation::Created(_)
        ));
        let pool = PoolRecord {
            id: Uuid::new_v4(),
            library_serial: serial.clone(),
            name: "pool-a".into(),
            created_at_millis: 1,
            file_limit: 100,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        catalog
            .create_drive_admin_pool(&serial, route, Some(logical), &pool)
            .await
            .unwrap();

        let spool = std::env::temp_dir().join(format!("tape-s3-race-{ns}"));
        let gateway = Arc::new(RuntimeContext {
            status: Default::default(),
            files: crate::daemon::file_service::FileService::new(spool.clone()).unwrap(),
            exec: std::sync::Mutex::new(std::sync::mpsc::channel().0),
            node: std::sync::Mutex::new(std::sync::mpsc::channel().0),
            client_addrs: Default::default(),
            wait_timeout: std::time::Duration::from_secs(1),
        });
        let mut s = FdbS3 {
            catalog: catalog.clone(),
            registry: http::DynamicLibraryRegistry::new_empty(),
            routes: Default::default(),
            dynamic_routes: true,
            gateway,
            peers: Default::default(),
            writable: false,
            drive_writes: false,
            requests: {
                let limit = Arc::new(RequestLimit::default());
                limit.set(1).unwrap();
                limit
            },
            parent_writes: Default::default(),
            storage: Default::default(),
            member_requests: Arc::new(Semaphore::new(1)),
            loaded_drives: Default::default(),
            recalls: Default::default(),
        };
        s.refresh_catalog_routes().await.unwrap();
        check_routes(&s).await.unwrap();
        let b_ns = Uuid::new_v4();
        let b_serial = format!("S3-B-{b_ns}");
        catalog.onboard_test_library(&b_serial, b_ns).await.unwrap();
        assert_eq!(check_routes(&s).await.unwrap_err().status, 503);
        let bucket = logical_bucket_name(&serial, logical, pool.id);
        // A full registry scan would fail on B. Indexed requests only use A,
        // including when the local registry has not attached any route yet.
        let b_active = catalog
            .replace_s3_test_active_row(&b_serial, None)
            .await
            .unwrap();
        let head_replica = async |state: FdbS3, id: Uuid| {
            let req = Request::builder()
                .method("HEAD")
                .uri(format!("/replica-{id}"))
                .body(Body::empty())
                .unwrap();
            dispatch(State(state), req).await.status()
        };
        let missing = Uuid::new_v4();
        assert_eq!(head_replica(s.clone(), missing).await, 404);
        assert!(s.clone().refresh_catalog_routes().await.is_err());
        for count in [0, 6400] {
            use crate::daemon::http::registry::S3_DEVICE_SNAPSHOTS;

            let mut unattached = s.clone();
            unattached.routes = Arc::default();
            let unrelated = (0..count)
                .map(|i| DriveHandle {
                    library: format!("UNRELATED-{}", i / 64),
                    drive: format!("DRIVE-{i}"),
                    context: s.gateway.clone(),
                    read_control: None,
                })
                .collect();
            unattached.registry = http::DynamicLibraryRegistry::from_static(
                BTreeMap::new(),
                BTreeMap::new(),
                unrelated,
                Default::default(),
                Vec::new(),
                String::new(),
            );
            let head = || {
                Request::builder()
                    .method("HEAD")
                    .uri(format!("/{bucket}"))
                    .body(Body::empty())
                    .unwrap()
            };
            S3_DEVICE_SNAPSHOTS.with(|count| count.set(0));
            assert_eq!(
                dispatch(State(unattached.clone()), head()).await.status(),
                200
            );
            let permit = unattached.requests.acquire().unwrap();
            assert_eq!(dispatch(State(unattached), head()).await.status(), 503);
            drop(permit);
            S3_DEVICE_SNAPSHOTS.with(|count| assert_eq!(count.get(), 0));
        }
        catalog
            .replace_s3_test_active_row(&b_serial, Some(b_active))
            .await;
        assert_eq!(head_replica(s.clone(), missing).await, 404);
        let send = async |state: FdbS3, method: &str, q| {
            let request = Request::builder()
                .method(method)
                .uri(format!("/{bucket}"))
                .body(Body::empty())
                .unwrap();
            let permit = state.requests.acquire().unwrap();
            dispatch_bucket_request(state, request, q, bucket.clone(), String::new(), permit).await
        };
        for (method, query) in [("HEAD", ""), ("GET", "location")] {
            assert_eq!(
                send(s.clone(), method, super::query(query).unwrap())
                    .await
                    .unwrap()
                    .status(),
                200
            );
        }
        Arc::make_mut(&mut s.routes).retain(|library, _| library == &serial);
        // A missing name in a fully indexed namespace never falls back to scanning its pools.
        assert!(
            catalog
                .legacy_s3_bucket(&bucket, s.routes.as_ref())
                .await
                .unwrap()
                .is_none()
        );
        // Reopen a pool created before the bucket index existed.
        catalog.forget_s3_bucket_index_for_test(&bucket, ns).await;
        assert_eq!(
            ordinary_bucket(&mut s, &bucket).await.unwrap().pool,
            pool.id
        );
        assert!(matches!(
            catalog
                .indexed_s3_bucket(&bucket, Some(s.routes.as_ref()))
                .await
                .unwrap(),
            crate::managed_catalog::S3BucketLookup::Found(_, _, _)
        ));
        Arc::make_mut(&mut s.routes).retain(|library, _| library == &serial);
        let create = async |n| {
            let new_pool = PoolRecord {
                id: Uuid::new_v4(),
                name: format!("other-{n}"),
                ..pool.clone()
            };
            assert!(matches!(
                catalog
                    .create_drive_admin_pool(&serial, route, Some(logical), &new_pool)
                    .await
                    .unwrap(),
                crate::managed_catalog::ActivePoolCreation::Created(_)
            ));
        };
        let id_prefix = ns.as_u128() & !0xffff;
        for start in (0..4094).step_by(32) {
            let mut batch = tokio::task::JoinSet::new();
            for n in start..(start + 32).min(4094) {
                let catalog = catalog.clone();
                let serial = serial.clone();
                let new_pool = PoolRecord {
                    id: Uuid::from_u128(id_prefix + n),
                    name: format!("other-{n}"),
                    ..pool.clone()
                };
                batch.spawn(async move {
                    assert!(matches!(
                        catalog
                            .create_drive_admin_pool(&serial, route, Some(logical), &new_pool)
                            .await
                            .unwrap(),
                        crate::managed_catalog::ActivePoolCreation::Created(_)
                    ));
                });
            }
            while let Some(result) = batch.join_next().await {
                result.unwrap();
            }
        }
        let parent = Uuid::new_v4();
        catalog
            .admit_replicated_pool(
                &crate::replicated_pool::CreateReplicatedPool {
                    version: 1,
                    id: parent,
                    name: format!("replica-{parent}"),
                    created_at_millis: 1,
                    members: (4094..4096)
                        .map(|n| crate::replicated_pool::ReplicatedPoolMember {
                            library_serial: serial.clone(),
                            namespace: ns,
                            logical_library: Some(logical),
                            pool_id: Uuid::from_u128(id_prefix + n),
                            name: format!("hidden-{n}"),
                            tapes: Vec::new(),
                            confirm_format: false,
                        })
                        .collect(),
                },
                &s.routes,
            )
            .await
            .unwrap();
        catalog.publish_test_replicated_pool(parent).await;
        let unrelated = catalog.replace_s3_test_active_row(&b_serial, None).await;
        assert_eq!(head_replica(s.clone(), parent).await, 200);
        let member = catalog.replace_s3_test_active_row(&serial, None).await;
        assert_eq!(head_replica(s.clone(), parent).await, 503);
        catalog.replace_s3_test_active_row(&serial, member).await;
        catalog
            .replace_s3_test_active_row(&b_serial, unrelated)
            .await;
        s.refresh_catalog_routes().await.unwrap();
        let listed = buckets(&s).await.unwrap();
        assert_eq!(listed.len(), 4096);
        assert!(listed.contains_key(&format!("replica-{parent}")));
        create(4094).await;
        assert_eq!(buckets(&s).await.err().unwrap().status, 503);
        for (method, query) in [("HEAD", ""), ("GET", "location")] {
            assert_eq!(
                send(s.clone(), method, super::query(query).unwrap())
                    .await
                    .unwrap()
                    .status(),
                200
            );
        }
        assert_eq!(
            send(s.clone(), "PUT", BTreeMap::new())
                .await
                .unwrap_err()
                .status,
            405
        );
        s.dynamic_routes = false;
        Arc::make_mut(&mut s.routes)
            .get_mut(&serial)
            .unwrap()
            .route
            .revision += 1;
        assert_eq!(
            send(s, "HEAD", BTreeMap::new()).await.unwrap_err().status,
            503
        );
        std::fs::remove_dir_all(spool).unwrap();
    }

    #[test]
    fn keys_and_queries_are_decoded_once_without_path_aliases() {
        assert_eq!(
            object_path("%E4%B8%AD%E6%96%87/a%20b+%252F").unwrap(),
            "/中文/a b+%2F"
        );
        for key in [
            "/a",
            "a//b",
            "a/",
            "a/../b",
            "%2Etapers/a",
            "%00",
            "%FF",
            "%2",
            "a%0Ab",
            "%EF%BF%BE",
            "%EF%BF%BF",
        ] {
            assert!(object_path(key).is_err(), "{key}");
        }
        assert!(query("prefix=a&prefix=b").is_err());
        assert_eq!(query("prefix=a+b").unwrap()["prefix"], "a+b");
    }
    #[test]
    fn unsupported_requests_are_rejected_before_upload() {
        for route in ["uploads", "uploadId=x", "acl", "versionId=x", "delete"] {
            assert!(supported_request(&HeaderMap::new(), &query(route).unwrap()).is_err());
        }
        for (name, value) in [
            ("content-encoding", "gzip, aws-chunked"),
            ("transfer-encoding", "chunked"),
            ("x-amz-trailer", "x-amz-checksum-crc32"),
            ("x-amz-copy-source", "/b/k"),
            ("x-amz-acl", "public-read"),
            ("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT"),
            ("if-modified-since", "Thu, 01 Jan 1970 00:00:00 GMT"),
            ("if-range", "\"old-etag\""),
            ("x-amz-if-match-last-modified-time", "1970-01-01T00:00:00Z"),
            ("x-amz-if-match-size", "123"),
        ] {
            let mut h = HeaderMap::new();
            h.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
            assert!(supported_request(&h, &BTreeMap::new()).is_err());
        }
    }

    #[test]
    fn explicit_get_range_accepts_exactly_256_mib() {
        let mut headers = HeaderMap::new();
        let limit = 256 << 20;
        let total = limit + 10;
        headers.insert(header::RANGE, format!("bytes=1-{limit}").parse().unwrap());
        let accepted = parse_get(&headers, "\"etag\"", None, total, false).unwrap();
        assert!(matches!(accepted.bounds, Some(Ok((1, end))) if end == limit + 1));
        headers.insert(header::RANGE, format!("bytes=0-{limit}").parse().unwrap());
        let error = parse_get(&headers, "\"etag\"", None, total, false)
            .err()
            .unwrap();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("256 MiB"));
        assert!(parse_get(&headers, "\"etag\"", None, total, true).is_ok());
    }

    #[test]
    fn date_conditions_obey_etag_precedence_and_second_precision() {
        let tag = "\"opaque\"";
        let date = "Sat, 31 Oct 2026 01:02:03 GMT";
        let old = "Thu, 01 Jan 1970 00:00:00 GMT";
        let now = http_time(date).unwrap();
        for (headers, expected) in [
            (vec![("if-modified-since", date)], 304),
            (vec![("if-modified-since", old)], 200),
            (vec![("if-unmodified-since", date)], 200),
            (vec![("if-unmodified-since", old)], 412),
            (vec![("if-match", tag), ("if-unmodified-since", old)], 200),
            (
                vec![("if-match", "\"wrong\""), ("if-modified-since", date)],
                412,
            ),
            (
                vec![("if-none-match", tag), ("if-modified-since", old)],
                304,
            ),
            (
                vec![("if-none-match", "\"wrong\""), ("if-modified-since", date)],
                200,
            ),
            (vec![("if-none-match", "W/\"opaque\"")], 304),
            (vec![("if-match", "W/\"opaque\"")], 412),
            (vec![("if-modified-since", "invalid")], 200),
        ] {
            let map = headers
                .into_iter()
                .map(|(name, value)| {
                    (
                        axum::http::HeaderName::from_static(name),
                        value.parse().unwrap(),
                    )
                })
                .collect();
            assert_eq!(condition_status(&map, tag, Some(now)).unwrap(), expected);
        }
        let map = [(header::IF_MODIFIED_SINCE, date.parse().unwrap())]
            .into_iter()
            .collect();
        assert!(condition_status(&map, tag, None).is_err());
        assert_eq!(http_time("Sat Oct 31 01:02:03 2026"), Some(now));
        assert_eq!(http_time("Saturday, 31-Oct-26 01:02:03 GMT"), Some(now));
        assert_eq!(http_time("Wed, 31 Dec 1969 23:59:59 GMT"), Some(-1));
    }
    #[test]
    fn listing_tokens_bind_namespace_bucket_prefix_and_delimiter() {
        let ns = Uuid::new_v4();
        let t = token("bucket", ns, "a", "/", "a/b");
        assert_eq!(cursor(&t, "bucket", ns, "a", "/").unwrap(), "a/b");
        assert!(cursor(&t, "other", ns, "a", "/").is_err());
        assert!(cursor(&t, "bucket", Uuid::new_v4(), "a", "/").is_err());
        assert!(cursor(&t, "bucket", ns, "b", "/").is_err());
        assert!(cursor(&t, "bucket", ns, "a", "").is_err());
        let legacy = URL_SAFE_NO_PAD.encode(br#"[1,"bucket","a","/","a/b"]"#);
        assert!(cursor(&legacy, "bucket", ns, "a", "/").is_err());
        assert!(cursor("broken", "bucket", ns, "a", "/").is_err());
        assert_ne!(tag(ns, Uuid::nil(), 1), tag(ns, Uuid::nil(), 2));
    }
}
