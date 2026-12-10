//! Anonymous S3 over the Active FDB catalog; writes require an explicit writable owner.
use super::*;
use crate::daemon::drive_read::LoadedDriveReader;
use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, ContentDigest, DriveReadOwner, ManagedCatalog,
    ObjectListRequest, RecallRequest, ResolvedPath, WriteRecall,
};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

#[path = "s3_fdb_drive_write.rs"]
mod drive_write;
#[path = "s3_fdb_rename.rs"]
mod rename;
#[path = "s3_fdb_replica.rs"]
mod replica;
#[path = "s3_fdb_replica_write.rs"]
mod replica_write;
#[path = "s3_fdb_write.rs"]
mod write;

type S3Result<T> = Result<T, S3Error>;

#[derive(Clone)]
struct FdbS3 {
    writable: bool,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    requests: Arc<Semaphore>,
    parent_writes: Arc<write::ParentWrites>,
    storage: super::super::fdb_read::ReadStorageBudget,
    replica: Arc<super::super::fdb_http::Context>,
    loaded_drives: Arc<Vec<LoadedDriveReader>>,
    recalls: Arc<std::collections::BTreeSet<String>>,
    drive_writes: bool,
}

pub fn router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    writable: bool,
) -> Router {
    build_router(
        catalog,
        routes,
        libraries,
        gateway,
        peers,
        writable,
        Vec::new(),
        Default::default(),
        false,
    )
}

/// Normal S3 routes with a read-only, preloaded drive runtime for the supplied libraries.
pub fn loaded_drive_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    drives: Vec<LoadedDriveReader>,
) -> Router {
    build_router(
        catalog,
        routes,
        BTreeMap::new(),
        gateway,
        peers,
        false,
        drives,
        Default::default(),
        false,
    )
}

/// Same normal S3 GET, with cold recalls in the listed libraries.
pub fn drive_recall_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    drives: Vec<LoadedDriveReader>,
    recalls: std::collections::BTreeSet<String>,
) -> Router {
    build_router(
        catalog,
        routes,
        BTreeMap::new(),
        gateway,
        peers,
        false,
        drives,
        recalls,
        false,
    )
}

/// Isolated drive-owner S3 runtime for ordinary PUT and GET.
pub fn drive_write_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    drives: Vec<LoadedDriveReader>,
    recalls: std::collections::BTreeSet<String>,
) -> Router {
    build_router(
        catalog,
        routes,
        BTreeMap::new(),
        gateway,
        peers,
        false,
        drives,
        recalls,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_router(
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    writable: bool,
    loaded_drives: Vec<LoadedDriveReader>,
    recalls: std::collections::BTreeSet<String>,
    drive_writes: bool,
) -> Router {
    let storage = Default::default();
    let replica = super::super::fdb_http::owner_context(
        catalog.clone(),
        routes.clone(),
        libraries.clone(),
        HashMap::new(),
        writable.then_some(storage),
    );
    let router = Router::new().fallback(dispatch);
    let router = if drive_writes {
        router.route(
            "/v1/fdb/replicated-pools/{pool}/archives/{operation}/members/{member}",
            axum::routing::put(replica_write::forwarded_member),
        )
    } else {
        router
    };
    router.with_state(FdbS3 {
        writable,
        catalog,
        routes,
        libraries,
        gateway,
        peers,
        requests: Arc::new(Semaphore::new(8)),
        parent_writes: Default::default(),
        storage,
        replica,
        loaded_drives: Arc::new(loaded_drives),
        recalls: Arc::new(recalls),
        drive_writes,
    })
}
#[allow(clippy::too_many_arguments)]
pub fn serve(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    native_peers: HashMap<u64, String>,
    writable: bool,
    storage: super::super::fdb_read::ReadStorageBudget,
) -> std::io::Result<()> {
    serve_with_drive_ha(
        listen,
        catalog,
        routes,
        libraries,
        gateway,
        peers,
        native_peers,
        writable,
        storage,
        Vec::new(),
        Default::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn serve_with_drive_ha(
    listen: &str,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
    libraries: BTreeMap<String, Arc<HttpContext>>,
    gateway: Arc<HttpContext>,
    peers: HashMap<u64, String>,
    native_peers: HashMap<u64, String>,
    writable: bool,
    storage: super::super::fdb_read::ReadStorageBudget,
    loaded_drives: Vec<LoadedDriveReader>,
    recalls: std::collections::BTreeSet<String>,
) -> std::io::Result<()> {
    let replica = super::super::fdb_http::owner_context(
        catalog.clone(),
        routes.clone(),
        libraries.clone(),
        native_peers,
        writable.then_some(storage),
    );
    let drive_writes = writable && !loaded_drives.is_empty();
    let router = if drive_writes {
        Router::new().route(
            "/v1/fdb/replicated-pools/{pool}/archives/{operation}/members/{member}",
            axum::routing::put(replica_write::forwarded_member),
        )
    } else {
        Router::new()
    };
    http::serve_s3_router(
        listen,
        router.fallback(dispatch).with_state(FdbS3 {
            writable,
            catalog,
            routes,
            libraries,
            gateway,
            peers,
            requests: Arc::new(Semaphore::new(8)),
            parent_writes: Default::default(),
            storage,
            replica,
            loaded_drives: Arc::new(loaded_drives),
            recalls: Arc::new(recalls),
            drive_writes,
        }),
    )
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

async fn buckets(s: &FdbS3) -> S3Result<BTreeMap<String, Bucket>> {
    let mut all = BTreeMap::new();
    for (serial, route) in &s.routes {
        let mut after = None;
        loop {
            let page = s
                .catalog
                .list_active_pools_for_route(serial, *route, after.as_deref(), 100)
                .await
                .map_err(catalog_error)?;
            if all.len() + page.items.len() > 4096 {
                return Err(unavailable("S3 bucket 列表超过本入口上限"));
            }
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
                if all.insert(name, bucket).is_some() {
                    return Err(unavailable("S3 bucket 身份冲突"));
                }
            }
            after = page.next;
            if after.is_none() {
                break;
            }
        }
    }
    let mut after = None;
    loop {
        let page = s
            .catalog
            .replicated_buckets(&s.routes, after.as_deref())
            .await
            .map_err(catalog_error)?;
        if all.len() + page.items.len() > 4096 {
            return Err(unavailable("S3 bucket 列表超过本入口上限"));
        }
        for (pool, created_at_millis) in page.items {
            let bucket = Bucket {
                serial: None,
                pool,
                logical_library: None,
                created_at_millis,
            };
            if all.insert(format!("replica-{pool}"), bucket).is_some() {
                return Err(unavailable("S3 bucket 身份冲突"));
            }
        }
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    check_routes(s).await?;
    Ok(all)
}
async fn check_routes(s: &FdbS3) -> S3Result<()> {
    for (serial, route) in &s.routes {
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
fn local_round(ctx: &HttpContext) -> Option<u64> {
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
async fn check_owner(s: &FdbS3, serial: &str, round: u64) -> S3Result<()> {
    let ctx = s
        .libraries
        .get(serial)
        .ok_or_else(|| unavailable("目标库未配置执行器"))?;
    let status = ctx.status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let route = s.routes[serial];
    if status.catalog_pending
        || status.catalog_frozen_index != Some(route.frozen_index)
        || local_round(ctx) != Some(round)
        || s.catalog
            .active_library_owner(serial)
            .await
            .map_err(catalog_error)?
            != Some((route, round))
    {
        return Err(unavailable("FDB owner 或多数派 Serving 许可已改变"));
    }
    Ok(())
}

async fn dispatch(State(s): State<FdbS3>, req: Request) -> Response {
    let head = req.method() == "HEAD";
    let allowed = if s.writable {
        "GET, HEAD, PUT, DELETE"
    } else if s.drive_writes {
        "GET, HEAD, PUT"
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
async fn dispatch_inner(s: FdbS3, req: Request) -> S3Result<Response> {
    let q = query(req.uri().query().unwrap_or(""))?;
    let is_rename = q.contains_key("renameObject");
    let drive_put = s.drive_writes && req.method() == "PUT" && !is_rename;
    if !matches!(req.method().as_str(), "GET" | "HEAD")
        && !(matches!(req.method().as_str(), "PUT" | "DELETE") && s.writable)
        && !drive_put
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
    let permit = s
        .requests
        .clone()
        .try_acquire_owned()
        .map_err(|_| S3Error::new(503, "SlowDown", "S3 并发请求已达上限"))?;
    if let Some(id) = bucket.strip_prefix("replica-")
        && let Ok(pool) = Uuid::parse_str(id)
        && pool.to_string() == id
    {
        if !s
            .catalog
            .replica_bucket_exists(pool, &s.routes)
            .await
            .map_err(catalog_error)?
        {
            return Err(S3Error::new(404, "NoSuchBucket", "指定 bucket 不存在"));
        }
        return replica::dispatch(&s, pool, &bucket, &key, &q, req, permit).await;
    }
    let all = buckets(&s).await?;
    let scope = if bucket.is_empty() {
        None
    } else {
        Some(
            all.get(&bucket)
                .cloned()
                .ok_or_else(|| S3Error::new(404, "NoSuchBucket", "指定 bucket 不存在"))?,
        )
    };
    if req.headers().contains_key(replica::OPERATION) {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            "归档操作 UUID 需要多副本池",
        ));
    }
    if let Some(Bucket {
        serial: Some(serial),
        pool,
        logical_library,
        ..
    }) = &scope
        && s.loaded_drives.iter().any(|drive| drive.library == *serial)
    {
        if !matches!(req.method().as_str(), "GET" | "HEAD") && !drive_put {
            return Err(S3Error::new(
                405,
                "MethodNotAllowed",
                "驱动器级 HA 支持 GET、HEAD 和 PUT",
            ));
        }
        s.catalog
            .require_logical_pool_scope(serial, s.routes[serial], *pool, *logical_library)
            .await
            .map_err(catalog_error)?;
        if key.is_empty() && matches!(req.method().as_str(), "GET" | "HEAD") {
            return bucket_metadata(&s, serial, *pool, &bucket, &q, req.method() == "HEAD").await;
        }
        if key.is_empty() || q.keys().any(|key| key != "x-id") {
            return Err(S3Error::new(
                501,
                "NotImplemented",
                "对象请求需要对象键且不支持此查询参数",
            ));
        }
        s.catalog
            .drive_ha_admitting(serial, s.routes[serial])
            .await
            .map_err(catalog_error)?;
        let path = object_path(&key)?;
        if drive_put {
            return drive_write::dispatch_loaded_put(&s, serial, *pool, &path, req, permit).await;
        }
        let path = format!("/{pool}{path}");
        return dispatch_loaded(&s, serial, *pool, &path, req, permit).await;
    }
    let ctx = match &scope {
        None => s.gateway.clone(),
        Some(bucket) => s
            .libraries
            .get(bucket.serial.as_ref().expect("ordinary bucket"))
            .cloned()
            .ok_or_else(|| unavailable("目标带库未配置"))?,
    };
    let rename_input = if is_rename {
        let target = scope
            .as_ref()
            .ok_or_else(|| S3Error::new(400, "InvalidArgument", "RenameObject 缺少 bucket"))?;
        let serial = target.serial.as_deref().expect("ordinary bucket");
        Some(rename::input(
            &req,
            &bucket,
            serial,
            s.routes[serial],
            target.pool,
        )?)
    } else {
        None
    };
    let req = if is_rename {
        rename::empty_body(req, ctx.wait_timeout).await?
    } else {
        req
    };
    if let Some(input) = &rename_input
        && let Some(response) = rename::known(&s, input).await?
    {
        return Ok(response);
    }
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
            super::super::gateway::forward_request(req, address, permit, "s3-fdb"),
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
    if let Some(Bucket {
        serial: Some(serial),
        pool,
        logical_library,
        ..
    }) = scope
    {
        check_owner(&s, &serial, round).await?;
        s.catalog
            .require_logical_pool_scope(&serial, s.routes[&serial], pool, logical_library)
            .await
            .map_err(|error| match error.domain() {
                CatalogError::Invalid(_) => {
                    S3Error::new(404, "NoSuchBucket", "指定 bucket 范围已改变")
                }
                _ => catalog_error(error),
            })?;
        if let Some(input) = &rename_input {
            return rename::execute(&s, input, round).await;
        }
        if matches!(req.method().as_str(), "PUT" | "DELETE") {
            if key.is_empty() {
                return Err(S3Error::new(
                    501,
                    "NotImplemented",
                    "请通过管理接口维护 pool",
                ));
            }
            let path = object_path(&key)?;
            return write::execute(s, serial, pool, path, round, req, permit).await;
        }
        let response = if key.is_empty() {
            bucket_metadata(&s, &serial, pool, &bucket, &q, req.method() == "HEAD").await?
        } else {
            if q.keys().any(|k| k != "x-id") {
                return Err(S3Error::new(
                    501,
                    "NotImplemented",
                    "对象请求不支持此查询参数",
                ));
            }
            return get(
                &s,
                &serial,
                pool,
                &format!("/{pool}{}", object_path(&key)?),
                req.headers(),
                req.method() == "HEAD",
                None,
                ReadDestination::Library(round),
                permit,
            )
            .await;
        };
        check_owner(&s, &serial, round).await?;
        Ok(response)
    } else {
        if req.method() != "GET" || q.keys().any(|k| k != "x-id") {
            return Err(S3Error::new(501, "NotImplemented", "仅支持 ListBuckets"));
        }
        if local_round(&ctx) != Some(round) {
            return Err(unavailable("统一入口多数派许可已失效"));
        }
        let mut names = String::new();
        for (name, bucket) in &all {
            let time = chrono::DateTime::from_timestamp_millis(bucket.created_at_millis as i64)
                .ok_or_else(|| unavailable("池创建时间无效"))?
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            names.push_str(&format!(
                "<Bucket><Name>{}</Name><CreationDate>{time}</CreationDate></Bucket>",
                xml(name)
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
    match s
        .catalog
        .resolve_active_metadata_for_route(serial, path.as_bytes(), s.routes[serial])
        .await
        .map_err(catalog_error)?
    {
        Some(value @ ResolvedPath::File { .. }) => {
            let ResolvedPath::File {
                ref placement,
                ref copy,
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
    Library(u64),
    Loaded(&'a LoadedDriveReader, &'a DriveReadOwner),
}

impl ReadDestination<'_> {
    async fn check(self, s: &FdbS3, serial: &str) -> S3Result<()> {
        match self {
            Self::Metadata => s
                .catalog
                .drive_ha_admitting(serial, s.routes[serial])
                .await
                .map_err(catalog_error),
            Self::Library(round) => check_owner(s, serial, round).await,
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

async fn loaded_target<'a>(
    s: &'a FdbS3,
    serial: &str,
    volume: Uuid,
) -> S3Result<Option<(&'a LoadedDriveReader, DriveReadOwner)>> {
    let mut target = None;
    for drive in s
        .loaded_drives
        .iter()
        .filter(|drive| drive.library == serial)
    {
        let Some(owner) = s
            .catalog
            .active_drive_read_owner(serial, s.routes[serial], &drive.drive)
            .await
            .map_err(catalog_error)?
            .filter(|owner| owner.volume == volume)
        else {
            continue;
        };
        if target.replace((drive, owner)).is_some() {
            return Err(unavailable("目标卷出现多台驱动器绑定"));
        }
    }
    Ok(target)
}

async fn wait_for_recall<'a>(
    s: &'a FdbS3,
    serial: &str,
    pool: Uuid,
    volume: Uuid,
    write: Option<WriteRecall>,
) -> S3Result<(&'a LoadedDriveReader, DriveReadOwner)> {
    let route = s.routes[serial];
    let drives: Vec<_> = s
        .loaded_drives
        .iter()
        .filter(|d| d.library == serial)
        .map(|d| d.drive.as_str())
        .collect();
    let id = Uuid::new_v4();
    let timeout = s.gateway.wait_timeout;
    let yield_after = (write.is_none() && s.drive_writes)
        .then_some((timeout / 2).min(Duration::from_secs(5)))
        .filter(|delay| delay.as_millis() != 0 && delay.as_millis() < timeout.as_millis());
    let recall = RecallRequest {
        id,
        pool,
        volume,
        timeout,
        yield_after,
        write,
    };
    let mut pending = None;
    let result = tokio::time::timeout(timeout, async {
        loop {
            if let Some(target) = loaded_target(s, serial, volume).await? {
                return Ok(target);
            }
            pending = s
                .catalog
                .request_drive_recall(serial, route, &recall, &drives)
                .await
                .map_err(catalog_error)?;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => {
            if let Some(original) = &pending {
                if original.id == id {
                    // This cleanup cannot erase an issued command.
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        s.catalog.cancel_unstarted_recall(serial, route, id),
                    )
                    .await;
                }
                let phase = match original.phase.state() {
                    "unconfirmed" => "结果未确认",
                    "recovering" => "驱动器正在核验",
                    _ => "正在等待可用设备",
                };
                return Err(unavailable(format!("冷读操作 {} {phase}", original.id)));
            }
            Err(unavailable("冷读正在等待可用设备"))
        }
    }
}

fn ready_drive_node(drive: &LoadedDriveReader, owner: &DriveReadOwner) -> S3Result<u64> {
    let status = drive
        .context
        .status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if status.shutting_down
        || status.catalog_pending
        || !status.executor_ready
        || status.executor.as_ref().is_none_or(|e| {
            !e.fenced || e.node != u64::from(owner.claim.node) || e.round != owner.claim.round
        })
    {
        return Err(unavailable("目标驱动器 owner 正在恢复"));
    }
    Ok(status.id)
}

async fn dispatch_loaded(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    mut request: Request,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    const EXPECTED: &str = "x-tapers-loaded-drive-round";
    let before = metadata(s, serial, pool, path).await?;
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
    let head_only = request.method() == "HEAD";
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
            permit,
        )
        .await;
    }
    let cold = s.recalls.contains(serial)
        && request.method() == axum::http::Method::GET
        && !request.headers().contains_key("x-tapers-forwarded");
    let (drive, owner) = if let Some(target) = loaded_target(s, serial, copy.volume_id).await? {
        target
    } else if cold {
        wait_for_recall(s, serial, pool, copy.volume_id, None).await?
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
            super::super::gateway::forward_request(request, address, permit, "s3-fdb"),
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
            http::parse_range(r, total)
                .ok_or_else(|| S3Error::new(400, "InvalidArgument", "只支持单个字节 Range"))
        })
        .transpose()?;
    if !head_only
        && let Some(Ok((start, end))) = parsed
        && end - start > super::super::fdb_read::range::MAX_RANGE_BYTES
    {
        return Err(S3Error::new(
            400,
            "InvalidArgument",
            format!(
                "单次 Range 读取上限为 {} MiB",
                super::super::fdb_read::range::MAX_RANGE_MIB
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
        let streamed = if let Some(Ok((start, end))) = parsed {
            let (context, owner) = match &destination {
                ReadDestination::Metadata => unreachable!("metadata request cannot read"),
                ReadDestination::Library(_) => (&s.libraries[serial], None),
                ReadDestination::Loaded(drive, owner) => (&drive.context, Some((*owner).clone())),
            };
            super::super::fdb_http::read_range_content(
                context,
                path,
                pool,
                owner,
                super::super::fdb_read::range::RangeRequest {
                    file: id,
                    version: head.version,
                    start,
                    end,
                },
                head.size,
                permit.clone(),
            )
            .await
        } else {
            None
        };
        let r = if let Some(streamed) = streamed {
            streamed
        } else {
            match destination {
                ReadDestination::Metadata => unreachable!("metadata request cannot read"),
                ReadDestination::Library(_) => {
                    super::super::fdb_http::read_content(
                        s.libraries[serial].clone(),
                        path.into(),
                        pool.to_string(),
                        range.map(str::to_owned),
                        permit,
                    )
                    .await
                }
                ReadDestination::Loaded(drive, owner) => {
                    super::super::fdb_http::read_loaded_content(
                        drive.context.clone(),
                        owner.clone(),
                        crate::daemon::executor::LoadedRead::File {
                            path: path.into(),
                            pool,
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
            return Err(unavailable("读取暂存长度与 FDB 对象记录不符"));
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn fdb_tokens_bind_namespace_bucket_prefix_and_delimiter() {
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
