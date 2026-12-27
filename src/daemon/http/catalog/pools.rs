//! Native operational metadata, bound to one library and catalog namespace.
//! No SQLite projection or SCSI access belongs in this module.
use super::*;
use axum::http::HeaderMap;
use uuid::Uuid;

const NAMESPACE: &str = "x-tapers-catalog-namespace";
const LOGICAL_LIBRARY: &str = "x-tapers-logical-library";

fn boxed_reply(status: StatusCode, body: Value) -> Box<Response> {
    Box::new(reply(status, body))
}
fn bad(reason: &str) -> Box<Response> {
    Box::new(invalid(reason))
}
fn busy(reason: &str) -> Box<Response> {
    Box::new(unavailable(reason))
}
pub(super) fn route(ctx: &Context, serial: &str) -> Result<ActiveLibraryRoute, Box<Response>> {
    ctx.route(serial).ok_or_else(library_not_found)
}
pub(super) fn library_not_found() -> Box<Response> {
    boxed_reply(
        StatusCode::NOT_FOUND,
        json!({"error":"library_not_found","detail":"带库未配置"}),
    )
}
pub(super) fn namespace(
    headers: &HeaderMap,
    route: ActiveLibraryRoute,
) -> Result<(), Box<Response>> {
    if headers.get_all(NAMESPACE).iter().count() != 1
        || headers.get(NAMESPACE).and_then(|v| v.to_str().ok())
            != Some(route.route.namespace.to_string().as_str())
    {
        return Err(boxed_reply(
            StatusCode::CONFLICT,
            json!({"error":"namespace_changed","detail":"目录命名空间缺失、重复或已改变；请核对原请求"}),
        ));
    }
    Ok(())
}
pub(super) fn logical_scope(headers: &HeaderMap) -> Result<Option<Uuid>, Box<Response>> {
    let mut values = headers.get_all(LOGICAL_LIBRARY).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(bad("逻辑带库范围不能重复"));
    }
    canonical_id(value.to_str().map_err(|_| bad("逻辑带库范围无效"))?).map(Some)
}

fn scoped_response(mut value: Value, logical: Option<Uuid>) -> Value {
    if let Some(logical) = logical {
        value["logical_library"] = json!(logical);
    }
    value
}

fn cursor_prefix(serial: &str, expected: ActiveLibraryRoute, logical: Option<Uuid>) -> Vec<u8> {
    let mut prefix = b"P1/".to_vec();
    prefix.extend_from_slice(&(serial.len() as u64).to_be_bytes());
    prefix.extend_from_slice(serial.as_bytes());
    prefix.extend_from_slice(expected.route.namespace.as_bytes());
    prefix.push(u8::from(logical.is_some()));
    if let Some(logical) = logical {
        prefix.extend_from_slice(logical.as_bytes());
    }
    prefix
}
pub(super) fn pool_cursor(
    serial: &str,
    expected: ActiveLibraryRoute,
    logical: Option<Uuid>,
    raw: &[u8],
) -> String {
    let mut bytes = cursor_prefix(serial, expected, logical);
    bytes.extend_from_slice(raw);
    URL_SAFE_NO_PAD.encode(bytes)
}
pub(super) fn decode_pool_cursor(
    serial: &str,
    expected: ActiveLibraryRoute,
    logical: Option<Uuid>,
    encoded: &str,
) -> Result<Vec<u8>, Box<Response>> {
    if encoded.len() > 4096 {
        return Err(bad("池分页游标过长"));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| bad("池分页游标无效"))?;
    let prefix = cursor_prefix(serial, expected, logical);
    bytes
        .strip_prefix(prefix.as_slice())
        .filter(|v| !v.is_empty())
        .map(<[u8]>::to_vec)
        .ok_or_else(|| bad("池分页游标的物理库、逻辑库或命名空间不符"))
}
pub(super) fn failure(error: CatalogError) -> Response {
    let domain = error.domain();
    let (status, kind) = match domain {
        CatalogError::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
        CatalogError::IdempotencyMismatch => (StatusCode::CONFLICT, "request_conflict"),
        CatalogError::ManagementQueueFull => (StatusCode::TOO_MANY_REQUESTS, "queue_full"),
        CatalogError::Corrupt(_) | CatalogError::Cache(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "catalog_corrupt")
        }
        _ => (StatusCode::SERVICE_UNAVAILABLE, "catalog_unavailable"),
    };
    reply(
        status,
        json!({"error":kind,"detail":domain.to_string(),"retryable":matches!(status,StatusCode::SERVICE_UNAVAILABLE|StatusCode::TOO_MANY_REQUESTS)}),
    )
}
pub(super) fn budget(ctx: &Context) -> Result<OwnedSemaphorePermit, Box<Response>> {
    ctx.admin_requests
        .clone()
        .try_acquire_owned()
        .map_err(|_| busy("管理并发已达上限，请稍后重试"))
}
pub(super) async fn context(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
) -> Response {
    let _permit = match budget(&ctx) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let expected = match super::queries::read_library_route(&ctx, &serial).await {
        Ok(Some(route)) => route,
        Ok(None) => return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"})),
        Err(error) => return failure(error),
    };
    match ctx
        .catalog
        .active_management_window(&serial, expected)
        .await
    {
        Ok(w) => reply(
            StatusCode::OK,
            json!({"version":1,"library_serial":serial,"namespace":expected.route.namespace.to_string(),"window":{"first_retained":w.first_retained,"accepting":w.accepting}}),
        ),
        Err(e) => failure(e),
    }
}
pub(super) async fn list(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let (_permit, expected) = match super::queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let logical = match logical_scope(request.headers()) {
        Ok(logical) => logical,
        Err(error) => return *error,
    };
    let limit = match query_value(&request, "limit") {
        Ok(None) => 100,
        Ok(Some(text)) => match text.parse::<usize>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => return invalid("池分页limit须在1..=100"),
        },
        Err(e) => return invalid(e),
    };
    let after = match query_value(&request, "after") {
        Ok(None) => None,
        Ok(Some(text)) => match decode_pool_cursor(&serial, expected, logical, text) {
            Ok(raw) => Some(raw),
            Err(response) => return *response,
        },
        Err(e) => return invalid(e),
    };
    match ctx
        .catalog
        .admin_pool_page(&serial, expected, logical, after.as_deref(), limit)
        .await
    {
        Ok(page) => {
            let items: std::result::Result<Vec<_>, _> =
                page.items.iter().map(|p| p.to_json()).collect();
            match items {
                Ok(items) => reply(
                    StatusCode::OK,
                    scoped_response(
                        json!({"library_serial":serial,"namespace":expected.route.namespace.to_string(),"items":items,"next":page.next.map(|v|pool_cursor(&serial,expected,logical,&v))}),
                        logical,
                    ),
                ),
                Err(e) => failure(e),
            }
        }
        Err(e) => failure(e),
    }
}
pub(super) async fn resolve(
    ctx: &Context,
    serial: &str,
    expected: ActiveLibraryRoute,
    selector: &str,
) -> Result<Option<crate::managed_catalog::PoolRecord>, Box<Response>> {
    // UUID selectors never fall through to a different pool's name.
    let result = match Uuid::parse_str(selector) {
        Ok(id) => {
            if id.is_nil() || id.to_string() != selector {
                return Err(Box::new(invalid("池UUID须规范且非零")));
            }
            ctx.catalog
                .active_pool_for_route(serial, expected, id)
                .await
        }
        Err(_) => {
            ctx.catalog
                .active_pool_named_for_route(serial, expected, selector)
                .await
        }
    };
    result.map_err(|error| Box::new(failure(error)))
}

pub(super) async fn show(
    State(ctx): State<Arc<Context>>,
    Path((serial, selector)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (_permit, expected) = match super::queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let logical = match logical_scope(request.headers()) {
        Ok(logical) => logical,
        Err(error) => return *error,
    };
    let result = ctx
        .catalog
        .admin_pool(&serial, expected, logical, &selector)
        .await;
    match result {
        Ok(Some(pool)) => match pool.to_json() {
            Ok(p) => reply(
                StatusCode::OK,
                scoped_response(
                    json!({"library_serial":serial,"namespace":expected.route.namespace.to_string(),"pool":p}),
                    logical,
                ),
            ),
            Err(e) => failure(e),
        },
        Ok(None) => reply(
            StatusCode::NOT_FOUND,
            json!({"error":"pool_not_found","detail":"目标带库中没有该池"}),
        ),
        Err(e) => failure(e),
    }
}

async fn body<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Box<Response>> {
    body_with_limit(request, 4096).await
}

pub(super) async fn body_with_limit<T: serde::de::DeserializeOwned>(
    request: Request,
    limit: usize,
) -> Result<T, Box<Response>> {
    let bytes = read_body(request, limit).await?;
    serde_json::from_slice(&bytes).map_err(|_| bad("管理JSON字段无效、重复或超出类型范围"))
}

pub(super) const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn read_body(request: Request, limit: usize) -> Result<axum::body::Bytes, Box<Response>> {
    tokio::time::timeout(
        BODY_READ_TIMEOUT,
        axum::body::to_bytes(request.into_body(), limit),
    )
    .await
    .map_err(|_| {
        boxed_reply(
            StatusCode::REQUEST_TIMEOUT,
            json!({"error":"body_timeout","detail":"管理请求体读取超时"}),
        )
    })?
    .map_err(|_| bad("管理请求体读取失败或超过大小上限"))
}
pub(super) fn canonical_id(text: &str) -> Result<Uuid, Box<Response>> {
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
        .ok_or_else(|| bad("标识须为规范的非零UUID"))
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPolicy {
    media_restriction: String,
    mount_limit: u16,
    low_space_warning_enabled: bool,
    low_space_warning_threshold: u16,
    no_space_warning_enabled: bool,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NewPool {
    version: u8,
    id: String,
    name: String,
    file_limit: u64,
    created_at_millis: u64,
    policy: NewPolicy,
    #[serde(default)]
    tapes: Vec<String>,
    #[serde(default)]
    confirm_format: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewCreate {
    version: u8,
    name: String,
    file_limit: u64,
    tapes: Vec<String>,
}

pub(super) async fn preview_create(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let (_permit, expected) = match super::queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    if let Err(response) = namespace(request.headers(), expected) {
        return *response;
    }
    let logical = match logical_scope(request.headers()) {
        Ok(logical) => logical,
        Err(response) => return *response,
    };
    let input: PreviewCreate = match body_with_limit(request, 16 * 1024).await {
        Ok(input) => input,
        Err(response) => return *response,
    };
    if input.version != 1 {
        return invalid("池创建预检请求版本无效");
    }
    match ctx
        .catalog
        .preview_pool_create(
            &serial,
            expected,
            logical,
            &input.name,
            input.file_limit,
            &input.tapes,
        )
        .await
    {
        Ok(preview) => reply(StatusCode::OK, preview),
        Err(error) => failure(error),
    }
}

pub(super) async fn create(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    use crate::managed_catalog::{ActivePoolCreation, PoolPolicy, PoolRecord};
    let _permit = match budget(&ctx) {
        Ok(p) => p,
        Err(_) => return nodes::writer_unavailable("管理并发已达上限"),
    };
    let expected = match super::queries::read_library_route(&ctx, &serial).await {
        Ok(Some(route)) => route,
        Ok(None) => return *library_not_found(),
        Err(error) => return failure(error),
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let logical = match logical_scope(request.headers()) {
        Ok(logical) => logical,
        Err(error) => return *error,
    };
    let input: NewPool = match body_with_limit(request, 16 * 1024).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if input.version != 1 {
        return invalid("池创建请求版本无效");
    }
    let id = match canonical_id(&input.id) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let pool = PoolRecord {
        id,
        library_serial: serial.clone(),
        name: input.name,
        file_limit: input.file_limit,
        created_at_millis: input.created_at_millis,
        revision: 1,
        policy: PoolPolicy {
            media_restriction: input.policy.media_restriction,
            mount_limit: input.policy.mount_limit,
            low_space_warning_enabled: input.policy.low_space_warning_enabled,
            low_space_warning_threshold: input.policy.low_space_warning_threshold,
            no_space_warning_enabled: input.policy.no_space_warning_enabled,
        },
    };
    if let Err(e) = pool.to_json() {
        return failure(e);
    }
    if ctx.upload_budget.is_none() && !input.tapes.is_empty() {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"选带建池需要 FDB writer"}),
        );
    }
    if !input.tapes.is_empty() {
        if ctx.route(&serial) != Some(expected) {
            return nodes::writer_unavailable("选带建池需要本地挂载当前带库");
        }
        let result = ctx
            .catalog
            .admit_drive_selected_pool(expected, logical, &pool, &input.tapes, input.confirm_format)
            .await;
        return match result {
            Ok(value) => reply(
                if value.get("id_available").is_some() {
                    StatusCode::CONFLICT
                } else if matches!(
                    value["status"].as_str(),
                    Some("succeeded" | "blocked" | "failed" | "cancelled")
                ) {
                    StatusCode::OK
                } else {
                    StatusCode::ACCEPTED
                },
                value,
            ),
            Err(error) => failure(error),
        };
    }
    if input.confirm_format {
        return invalid("只有指定磁带的创建请求可以确认初始化");
    }
    let result = ctx
        .catalog
        .create_drive_admin_pool(&serial, expected, logical, &pool)
        .await;
    match result {
        Ok(result) => {
            let (pool, created) = match result {
                ActivePoolCreation::Created(p) => (p, true),
                ActivePoolCreation::AlreadyExists(p) => (p, false),
                ActivePoolCreation::IdConflict
                | ActivePoolCreation::NameConflict
                | ActivePoolCreation::Retired => {
                    return reply(
                        StatusCode::CONFLICT,
                        json!({"error":"pool_conflict","id":id.to_string(),"detail":"池ID、名称或退役状态冲突；请查询原UUID，不要重新生成ID"}),
                    );
                }
            };
            match pool.to_json() {
                Ok(p) => reply(
                    if created {
                        StatusCode::CREATED
                    } else {
                        StatusCode::OK
                    },
                    scoped_response(
                        json!({"library_serial":serial,"namespace":expected.route.namespace.to_string(),"created":created,"pool":p}),
                        logical,
                    ),
                ),
                Err(e) => failure(e),
            }
        }
        Err(error) => failure(error),
    }
}

pub(super) async fn create_status(
    State(ctx): State<Arc<Context>>,
    Path((serial, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (_permit, expected) = match super::queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    if let Err(response) = namespace(request.headers(), expected) {
        return *response;
    }
    let logical = match logical_scope(request.headers()) {
        Ok(logical) => logical,
        Err(response) => return *response,
    };
    let id = match canonical_id(&id) {
        Ok(id) => id,
        Err(response) => return *response,
    };
    match ctx
        .catalog
        .selected_pool_create_status(&serial, expected, logical, id)
        .await
    {
        Ok(Some(value)) => reply(StatusCode::OK, value),
        Ok(None) => reply(
            StatusCode::NOT_FOUND,
            json!({
                "error":"pool_creation_not_found","detail":"指定带库范围内没有该建池请求"
            }),
        ),
        Err(error) => failure(error),
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum ReadOnlyChange {
    #[serde(rename = "library-rescan")]
    LibraryRescan {},
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct RescanEnvelope {
    version: u8,
    library: String,
    namespace: String,
    epoch: u64,
    operation: String,
    change: ReadOnlyChange,
}
/// HTTP only admits the immutable intent; the guarded device thread executes it.
pub(super) async fn rescan(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    use crate::managed_catalog::RescanAdmission;
    use crate::management_task_id::ManagementTaskId;

    if ctx.owner.is_none() {
        return rescan_metadata_only();
    }
    let _permit = match budget(&ctx) {
        Ok(p) => p,
        Err(_) => return nodes::writer_unavailable("管理并发已达上限"),
    };
    let expected = match nodes::local_writer_route_with_lookup_error(&ctx, &serial, |error| {
        rescan_preflight_failure(error, catalog_error)
    })
    .await
    .map_err(Box::new)
    {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let supplied_namespace = request.headers().contains_key(NAMESPACE);
    if supplied_namespace && let Err(response) = namespace(request.headers(), expected) {
        return *response;
    }
    let bytes = match read_body(request, 4096).await {
        Ok(bytes) => bytes,
        Err(response) => return *response,
    };
    let simple = bytes.is_empty();
    let value = if simple {
        let window = match ctx
            .catalog
            .active_management_window(&serial, expected)
            .await
        {
            Ok(window) => window,
            Err(error) => return rescan_preflight_failure(error, failure),
        };
        let id = match ManagementTaskId::new(
            expected.route.namespace,
            &serial,
            window.accepting,
            Uuid::new_v4(),
        ) {
            Ok(id) => id,
            Err(error) => return invalid(error),
        };
        json!({"version":1,"library":serial,"namespace":id.namespace,"epoch":id.epoch,
            "operation":id.operation,"change":{"kind":"library-rescan"}})
    } else {
        if !supplied_namespace {
            return reply(
                StatusCode::CONFLICT,
                json!({"error":"namespace_changed","detail":"完整扫描请求须携带目录命名空间"}),
            );
        }
        let envelope: RescanEnvelope = match serde_json::from_slice(&bytes) {
            Ok(envelope) => envelope,
            Err(_) => return invalid("管理JSON字段无效、重复或超出类型范围"),
        };
        serde_json::to_value(envelope).expect("validated envelope serializes")
    };
    let intent = match crate::managed_catalog::ManagementRequest::parse(value) {
        Ok(v) => v,
        Err(e) => return failure(e),
    };
    match ctx
        .catalog
        .admit_changer_rescan(&serial, expected, &intent)
        .await
    {
        Ok(RescanAdmission::Accepted(task)) if !simple => reply(StatusCode::ACCEPTED, task),
        Ok(RescanAdmission::Accepted(task)) => rescan_task_response(StatusCode::ACCEPTED, &task),
        Ok(RescanAdmission::InProgress(task)) => rescan_conflict(&task),
        Err(error) => failure(error),
    }
}

fn rescan_preflight_failure(
    error: CatalogError,
    fallback: impl FnOnce(CatalogError) -> Response,
) -> Response {
    let fdb_error = match error.domain() {
        CatalogError::Client(error) => Some(*error),
        CatalogError::Fdb(error) => error.get_fdb_error(),
        _ => None,
    };
    // Both lookups are read-only. Once admission begins, do not assert that
    // an FDB error left the request undispatched.
    const FDB_TRANSACTION_TIMED_OUT: i32 = 1031;
    if fdb_error.is_some_and(|error| {
        error.code() == FDB_TRANSACTION_TIMED_OUT || error.is_retryable_not_committed()
    }) {
        return nodes::writer_unavailable(&error.domain().to_string());
    }
    fallback(error)
}

pub(super) fn rescan_metadata_only() -> Response {
    reply(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":"writer_route_unavailable","dispatched":false,
            "reason":"metadata_only","detail":"扫描提交需要带库 owner 服务"}),
    )
}

pub(super) fn rescan_conflict(task: &Value) -> Response {
    rescan_task_response(StatusCode::CONFLICT, task)
}

fn rescan_task_response(status: StatusCode, task: &Value) -> Response {
    let id = match crate::management_task_id::ManagementTaskId::from_receipt(task) {
        Ok(id) => id.to_string(),
        Err(_) => return failure(CatalogError::Corrupt("扫描任务回执缺少有效任务号")),
    };
    if status == StatusCode::CONFLICT {
        return reply(status, json!({"error":"rescan_in_progress","task_id":id}));
    }
    reply(status, json!({"task_id":id}))
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum MechanicalChange {
    #[serde(rename = "media-assign")]
    Assign {
        barcode: String,
        pool: String,
        volume: String,
        confirm_format: bool,
        force_format: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_library: Option<String>,
    },
    #[serde(rename = "media-move")]
    Move {
        barcode: String,
        destination: String,
        pool: Value,
        volume: Value,
        revision: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_library: Option<String>,
    },
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct MechanicalEnvelope {
    version: u8,
    library: String,
    namespace: String,
    epoch: u64,
    operation: String,
    change: MechanicalChange,
}
/// Admission only. No request handler opens or controls a hardware device.
pub(super) async fn tape_move(
    State(ctx): State<Arc<Context>>,
    Path((serial, barcode)): Path<(String, String)>,
    request: Request,
) -> Response {
    tape_mechanical(ctx, serial, barcode, request, "media-move").await
}
pub(super) async fn tape_assign(
    State(ctx): State<Arc<Context>>,
    Path((serial, barcode)): Path<(String, String)>,
    request: Request,
) -> Response {
    tape_mechanical(ctx, serial, barcode, request, "media-assign").await
}
async fn tape_mechanical(
    ctx: Arc<Context>,
    serial: String,
    barcode: String,
    request: Request,
    kind: &str,
) -> Response {
    let _permit = match budget(&ctx) {
        Ok(p) => p,
        Err(_) => return nodes::writer_unavailable("管理并发已达上限"),
    };
    let expected = match nodes::local_writer_route(&ctx, &serial)
        .await
        .map_err(Box::new)
    {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let envelope: MechanicalEnvelope = match body(request).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let value = serde_json::to_value(envelope).expect("mechanical envelope serializes");
    if value["change"]["barcode"] != barcode || value["change"]["kind"] != kind {
        return invalid("介质请求条码或种类与HTTP路径不符");
    }
    let intent = match crate::managed_catalog::ManagementRequest::parse(value) {
        Ok(v) => v,
        Err(e) => return failure(e),
    };
    let admitted = match kind {
        "media-move" => {
            ctx.catalog
                .admit_changer_move(&serial, expected, &intent)
                .await
        }
        _ => {
            ctx.catalog
                .admit_drive_assign(&serial, expected, &intent)
                .await
        }
    };
    match admitted {
        Ok(task) => reply(StatusCode::ACCEPTED, task),
        Err(error) => failure(error),
    }
}

#[derive(serde::Serialize)]
struct UniquePatch(std::collections::BTreeMap<String, Value>);
impl<'de> serde::Deserialize<'de> for UniquePatch {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PatchVisitor;
        impl<'de> serde::de::Visitor<'de> for PatchVisitor {
            type Value = UniquePatch;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("不含重复字段的池策略对象")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut result = std::collections::BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    if result.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("池策略字段重复"));
                    }
                }
                Ok(UniquePatch(result))
            }
        }
        deserializer.deserialize_map(PatchVisitor)
    }
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum PoolChange {
    #[serde(rename = "pool")]
    Policy {
        id: String,
        revision: u64,
        patch: UniquePatch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_library: Option<String>,
    },
    #[serde(rename = "pool-delete")]
    Delete {
        id: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        logical_library: Option<String>,
    },
}
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    library: String,
    namespace: String,
    epoch: u64,
    operation: String,
    change: PoolChange,
}
async fn admit(
    ctx: Arc<Context>,
    serial: String,
    id: String,
    request: Request,
    delete: bool,
) -> Response {
    use crate::managed_catalog::ManagementRequest;
    let _permit = match budget(&ctx) {
        Ok(p) => p,
        Err(_) => return nodes::writer_unavailable("管理并发已达上限"),
    };
    let expected = match nodes::local_writer_route(&ctx, &serial)
        .await
        .map_err(Box::new)
    {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let logical = match logical_scope(request.headers()) {
        Ok(logical) => logical,
        Err(error) => return *error,
    };
    let target = match canonical_id(&id) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let envelope: Envelope = match body(request).await {
        Ok(v) => v,
        Err(r) => return *r,
    };
    let envelope = serde_json::to_value(envelope).expect("validated envelope serializes");
    if envelope["change"]["id"] != target.to_string()
        || envelope["change"]["logical_library"] != json!(logical)
        || envelope["change"]["kind"] != if delete { "pool-delete" } else { "pool" }
    {
        return invalid("请求操作、池UUID或逻辑带库与HTTP范围不符");
    }
    let intent = match ManagementRequest::parse(envelope) {
        Ok(v) => v,
        Err(e) => return failure(e),
    };
    match ctx
        .catalog
        .admit_drive_pool_management(&serial, expected, &intent)
        .await
    {
        Ok(task) => reply(StatusCode::ACCEPTED, task),
        Err(error) => failure(error),
    }
}

pub(super) async fn set(
    State(ctx): State<Arc<Context>>,
    Path((serial, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    admit(ctx, serial, id, request, false).await
}
pub(super) async fn delete(
    State(ctx): State<Arc<Context>>,
    Path((serial, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    admit(ctx, serial, id, request, true).await
}
fn task_id(epoch: &str, id: &str) -> Result<(u64, Uuid), Box<Response>> {
    let number = epoch
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0 && v.to_string() == epoch)
        .ok_or_else(|| bad("管理请求代次必须为规范正整数"))?;
    Ok((number, canonical_id(id)?))
}
pub(super) async fn task(
    State(ctx): State<Arc<Context>>,
    Path((serial, epoch, id)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    let (_permit, expected) = match super::queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let (epoch, id) = match task_id(&epoch, &id) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    match ctx
        .catalog
        .management_task(&serial, expected, epoch, id)
        .await
    {
        Ok(Some(task)) => reply(StatusCode::OK, task),
        Ok(None) => reply(StatusCode::NOT_FOUND, json!({"error":"task_not_found"})),
        Err(e) => failure(e),
    }
}
pub(super) async fn tasks(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let (_permit, expected) = match super::queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(response) => return *response,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let limit = match query_value(&request, "limit") {
        Ok(None) => 100,
        Ok(Some(s)) => match s.parse::<usize>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => return invalid("任务分页limit须在1..=100"),
        },
        Err(e) => return invalid(e),
    };
    let after = match query_value(&request, "after") {
        Ok(None) => None,
        Ok(Some(s)) => match URL_SAFE_NO_PAD.decode(s) {
            Ok(v) if !v.is_empty() => Some(v),
            _ => return invalid("任务分页游标无效"),
        },
        Err(e) => return invalid(e),
    };
    match ctx
        .catalog
        .list_management_tasks(&serial, expected, after.as_deref(), limit)
        .await
    {
        Ok(page) => reply(
            StatusCode::OK,
            json!({"library_serial":serial,"namespace":expected.route.namespace.to_string(),"items":page.items,"next":page.next.map(|v|URL_SAFE_NO_PAD.encode(v))}),
        ),
        Err(e) => failure(e),
    }
}
pub(super) async fn cancel(
    State(ctx): State<Arc<Context>>,
    Path((serial, epoch, id)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    let _permit = match budget(&ctx) {
        Ok(p) => p,
        Err(_) => return nodes::writer_unavailable("管理并发已达上限"),
    };
    let expected = match nodes::local_writer_route(&ctx, &serial)
        .await
        .map_err(Box::new)
    {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if let Err(r) = namespace(request.headers(), expected) {
        return *r;
    }
    let (epoch, id) = match task_id(&epoch, &id) {
        Ok(v) => v,
        Err(r) => return *r,
    };
    if ctx.upload_budget.is_none() {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"取消请求需要 FDB writer"}),
        );
    }
    match ctx
        .catalog
        .cancel_drive_management(&serial, expected, epoch, id)
        .await
    {
        Ok(task) => reply(StatusCode::OK, task),
        Err(error) => failure(error),
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;
    #[tokio::test]
    async fn rescan_preflight_marks_only_temporary_fdb_errors_as_undispatched() {
        for (error, status, kind) in [
            (
                CatalogError::Client(foundationdb::FdbError::from_code(1031)),
                StatusCode::SERVICE_UNAVAILABLE,
                "writer_route_unavailable",
            ),
            (
                CatalogError::Client(foundationdb::FdbError::from_code(1007)),
                StatusCode::SERVICE_UNAVAILABLE,
                "writer_route_unavailable",
            ),
            (
                CatalogError::Invalid("参数无效"),
                StatusCode::BAD_REQUEST,
                "invalid_request",
            ),
            (
                CatalogError::Corrupt("管理窗口损坏"),
                StatusCode::INTERNAL_SERVER_ERROR,
                "catalog_corrupt",
            ),
            (
                CatalogError::Incomplete,
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
            ),
        ] {
            let response = rescan_preflight_failure(error, failure);
            assert_eq!(response.status(), status);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], kind);
            if kind == "writer_route_unavailable" {
                assert_eq!(body["dispatched"], false);
            } else {
                assert!(body.get("dispatched").is_none());
            }
        }
    }

    #[test]
    fn move_body_requires_explicit_nulls_and_rejects_duplicate_fields() {
        let body = json!({"version":1,"library":"LIB1","namespace":Uuid::new_v4().to_string(),"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-move","barcode":"TEST01L8","destination":"ieslot","pool":null,"volume":null,"revision":null}});
        assert!(serde_json::from_value::<MechanicalEnvelope>(body.clone()).is_ok());
        for field in ["pool", "volume", "revision", "barcode", "destination"] {
            let mut absent = body.clone();
            absent["change"].as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<MechanicalEnvelope>(absent).is_err(),
                "{field}"
            );
        }
        for (from, to) in [
            ("\"barcode\":", "\"barcode\":\"OTHER01L8\",\"barcode\":"),
            ("\"pool\":", "\"pool\":null,\"pool\":"),
            ("\"version\":", "\"version\":1,\"version\":"),
        ] {
            assert!(
                serde_json::from_str::<MechanicalEnvelope>(&body.to_string().replacen(from, to, 1))
                    .is_err()
            );
        }
    }
}
