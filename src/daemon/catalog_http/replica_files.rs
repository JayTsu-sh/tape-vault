//! Native file data plane. Only opaque catalog selections reach the executor.
use super::*;
use crate::daemon::drive_read::LoadedDriveReader;
use crate::managed_catalog::{ReplicaFile, ReplicaUpload};
use crate::replicated_pool::ReplicatedArchive;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

pub(in crate::daemon) const BASE: &str = "/v1/fdb/replicated-pools";

pub(super) fn router(ctx: Arc<Context>) -> Router {
    Router::new()
        .route("/v1/fdb/replicated-pools/{id}/stat", get(stat))
        .route("/v1/fdb/replicated-pools/{id}/children", get(children))
        .route("/v1/fdb/replicated-pools/{id}/file", get(content))
        .route(
            "/v1/fdb/replicated-pools/{id}/archives",
            axum::routing::post(admit),
        )
        .route(
            "/v1/fdb/replicated-pools/{id}/archives/{operation}",
            get(status).delete(cancel),
        )
        .route(
            "/v1/fdb/replicated-pools/{id}/archives/{operation}/members/{member}",
            get(recovery_content).put(upload_member),
        )
        .with_state(ctx)
}

fn not_found() -> Response {
    reply(StatusCode::NOT_FOUND, json!({"error":"not_found"}))
}

fn error(error: CatalogError) -> Response {
    match error.domain() {
        CatalogError::IdempotencyMismatch | CatalogError::Invalid(_) => reply(
            StatusCode::CONFLICT,
            json!({"error":"archive_conflict","detail":error.domain().to_string()}),
        ),
        CatalogError::PoolBusy
        | CatalogError::PoolImporting
        | CatalogError::LogicalInventoryBlocked(_) => unavailable(&error.domain().to_string()),
        _ => catalog_error(error),
    }
}

async fn admit(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let Some(budget) = ctx.upload_budget else {
        return unavailable("未启用 FDB writer");
    };
    let Ok(_permit) = ctx.admin_requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    let Ok(Ok(body)) = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        axum::body::to_bytes(request.into_body(), 8192),
    )
    .await
    else {
        return invalid("多副本原请求过长或超时");
    };
    let Ok(input) = serde_json::from_slice::<ReplicatedArchive>(&body) else {
        return invalid("多副本原请求 JSON 无效");
    };
    if input.size > budget.download_bytes {
        return reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error":"upload_too_large"}),
        );
    }
    match ctx
        .catalog
        .admit_replica_archive(id, &input, &ctx.routes)
        .await
    {
        Ok(value) => archive_response(value),
        Err(problem) => error(problem),
    }
}

fn archive_response(value: Value) -> Response {
    let status = if matches!(value["status"].as_str(), Some("committed" | "cancelled")) {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    reply(status, value)
}

async fn archive_status(ctx: &Context, id: Uuid, operation: Uuid, cancel: bool) -> Response {
    let Ok(_permit) = ctx.admin_requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    match ctx
        .catalog
        .replica_archive_status(id, operation, cancel, &ctx.routes)
        .await
    {
        Ok(Some(value)) => archive_response(value),
        Ok(None) => not_found(),
        Err(problem) => error(problem),
    }
}

async fn status(
    State(ctx): State<Arc<Context>>,
    Path((id, operation)): Path<(Uuid, Uuid)>,
) -> Response {
    archive_status(&ctx, id, operation, false).await
}

async fn cancel(
    State(ctx): State<Arc<Context>>,
    Path((id, operation)): Path<(Uuid, Uuid)>,
) -> Response {
    if ctx.upload_budget.is_none() {
        return unavailable("未启用 FDB writer");
    }
    archive_status(&ctx, id, operation, true).await
}

pub(in crate::daemon) fn try_member_permit(ctx: &Context) -> Option<OwnedSemaphorePermit> {
    ctx.owner
        .as_ref()?
        .requests
        .clone()
        .try_acquire_owned()
        .ok()
}

pub(in crate::daemon) async fn upload_member(
    State(ctx): State<Arc<Context>>,
    Path((id, operation, member)): Path<(Uuid, Uuid, Uuid)>,
    request: Request,
) -> Response {
    let Some(budget) = ctx.upload_budget else {
        return unavailable("未启用 FDB writer");
    };
    // Reconcile a possibly lost S4 response before considering this request body.
    match ctx
        .catalog
        .replica_archive_status(id, operation, false, &ctx.routes)
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(problem) => return error(problem),
    }
    let planned = match ctx
        .catalog
        .replica_upload(id, operation, member, &ctx.routes)
        .await
    {
        Ok(Some(planned)) => planned,
        Ok(None) => return archive_status(&ctx, id, operation, false).await,
        Err(problem) => return error(problem),
    };
    if !replica_drive_write::valid_body_headers(&request, planned.spec.size) {
        return invalid("副本上传需要与原请求一致的唯一 Content-Length");
    }
    if planned.spec.size > budget.download_bytes {
        return reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error":"upload_too_large"}),
        );
    }
    let Some(drives) = request
        .extensions()
        .get::<Arc<Vec<LoadedDriveReader>>>()
        .cloned()
    else {
        return unavailable("原副本写驱不可用");
    };
    let Some(drive) = drives.iter().find(|drive| drive.library == planned.serial) else {
        return unavailable("原副本写驱不可用");
    };
    let io = replica_drive_write::MemberIo {
        ctx: &ctx,
        drives: &drives,
        budget,
        timeout: drive.context.wait_timeout,
    };
    let member = replica_drive_write::Member {
        parent: id,
        archive: operation,
        pool: member,
    };
    write_drive_member(io, member, planned, request).await
}

async fn write_drive_member(
    io: replica_drive_write::MemberIo<'_>,
    member: replica_drive_write::Member,
    planned: ReplicaUpload,
    mut request: Request,
) -> Response {
    use replica_drive_write::{self as drive_write, MemberError};

    let Some(permit) = try_member_permit(io.ctx) else {
        return unavailable("http_busy");
    };
    let result = async {
        if planned.attempt_pending {
            return Err(MemberError::Indeterminate);
        }
        let forwarded = request.headers().contains_key("x-tapers-forwarded");
        let destination = if forwarded {
            drive_write::forwarded_destination(&io, &planned, request.headers()).await?
        } else {
            drive_write::choose_destination(&io, &planned, true, true)
                .await?
                .ok_or_else(|| MemberError::Unavailable("原副本写驱尚未就绪".into()))?
        };
        let node = u64::from(destination.owner.claim.node);
        if destination.drive.ready_node(&destination.owner)? != node {
            if forwarded {
                return Err(MemberError::Unavailable("原副本写驱 owner 已变化".into()));
            }
            let address = io
                .ctx
                .owner
                .as_ref()
                .and_then(|owner| owner.peers.get(&node))
                .ok_or_else(|| {
                    MemberError::Unavailable("未配置原副本写驱 owner 的 HTTP 地址".into())
                })?;
            drive_write::pin_destination(request.headers_mut(), &destination);
            return Ok(Some(
                forward(request, address, permit, &planned.serial, io.timeout).await,
            ));
        }
        drive_write::run_member(&io, member, destination, request, permit).await?;
        Ok(None)
    }
    .await;
    match result {
        Ok(Some(response)) => response,
        Ok(None) => archive_status(io.ctx, member.parent, member.archive, false).await,
        Err(MemberError::Catalog(problem)) => error(problem),
        Err(MemberError::Invalid(detail)) => reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error":"member_rejected", "member":member.pool, "detail":detail}),
        ),
        Err(MemberError::Unavailable(detail)) => unavailable(&detail),
        Err(MemberError::Indeterminate) => reply(
            StatusCode::GATEWAY_TIMEOUT,
            json!({"error":"archive_indeterminate", "operation_id":member.archive, "member":member.pool}),
        ),
    }
}

pub(in crate::daemon) async fn receive(
    mut body: Body,
    file: std::fs::File,
    size: u64,
    expected: [u8; 32],
    timeout: std::time::Duration,
) -> Result<std::fs::File, ReadError> {
    let busy = |err: std::io::Error| ReadError::Busy(err.to_string());
    let mut file = tokio::fs::File::from_std(file);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut remaining = size;
    let mut sha = Sha256::new();
    while let Some(frame) = tokio::time::timeout_at(deadline, body.frame())
        .await
        .map_err(|_| ReadError::Busy("副本上传正文超时".into()))?
    {
        let data = frame
            .ok()
            .and_then(|frame| frame.into_data().ok())
            .ok_or_else(|| ReadError::Failed("副本上传正文不完整".into()))?;
        remaining = remaining
            .checked_sub(data.len() as u64)
            .ok_or_else(|| ReadError::Failed("副本上传超过声明长度".into()))?;
        sha.update(&data);
        file.write_all(&data).await.map_err(busy)?;
    }
    if remaining != 0 {
        return Err(ReadError::Failed("副本上传正文长度不足".into()));
    }
    if <[u8; 32]>::from(sha.finalize()) != expected {
        return Err(ReadError::Failed(
            "副本上传 SHA-256 与原归档请求不符".into(),
        ));
    }
    file.flush().await.map_err(busy)?;
    Ok(file.into_std().await)
}

pub(in crate::daemon) fn execute<T>(
    library: &HttpContext,
    make_request: impl FnOnce(std::sync::mpsc::Sender<Result<T, ReadError>>) -> ExecRequest,
) -> Result<T, ReadError> {
    let (tx, rx) = std::sync::mpsc::channel();
    library
        .exec
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .send(make_request(tx))
        .map_err(|_| ReadError::Busy("owner 执行线程已停止".into()))?;
    rx.recv()
        .map_err(|_| ReadError::Busy("owner 回执已断开".into()))?
}

pub(super) async fn forward(
    request: Request,
    addr: &str,
    permit: impl Send + Unpin + 'static,
    serial: &str,
    timeout: std::time::Duration,
) -> Response {
    match tokio::time::timeout(
        timeout,
        gateway::forward_request(request, addr, permit, serial),
    )
    .await
    {
        Ok(response) => response,
        Err(_) => reply(
            StatusCode::GATEWAY_TIMEOUT,
            json!({"error":"owner_timeout"}),
        ),
    }
}

fn path(request: &Request) -> Result<String, &'static str> {
    decoded_path(request).map(|value| String::from_utf8(value).expect("validated UTF-8"))
}

async fn stat(State(ctx): State<Arc<Context>>, Path(id): Path<Uuid>, request: Request) -> Response {
    let Ok(_permit) = ctx.admin_requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    let path = match path(&request) {
        Ok(path) => path,
        Err(reason) => return invalid(reason),
    };
    match ctx.catalog.replica_file(id, &path, &ctx.routes).await {
        Ok(Some(mut file)) => {
            file.info["id"] = json!(id);
            reply(StatusCode::OK, file.info)
        }
        Ok(None) => not_found(),
        Err(problem) => error(problem),
    }
}

async fn children(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    let Ok(_permit) = ctx.admin_requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    let path = match path(&request) {
        Ok(path) => path,
        Err(reason) => return invalid(reason),
    };
    let after = match query_value(&request, "after").and_then(|after| {
        after
            .map(|value| {
                if value.len() > 512 {
                    return Err("目录游标过长");
                }
                URL_SAFE_NO_PAD
                    .decode(value)
                    .ok()
                    .and_then(|raw| String::from_utf8(raw).ok())
                    .ok_or("目录游标无效")
            })
            .transpose()
    }) {
        Ok(after) => after,
        Err(reason) => return invalid(reason),
    };
    match ctx
        .catalog
        .replica_children(id, &path, after.as_deref(), &ctx.routes)
        .await
    {
        Ok(Some(value)) => reply(StatusCode::OK, value),
        Ok(None) => not_found(),
        Err(problem) => error(problem),
    }
}

async fn content(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<Uuid>,
    request: Request,
) -> Response {
    if request.method() != axum::http::Method::GET {
        return invalid("副本正文需要 GET");
    }
    let range = match request
        .headers()
        .get(header::RANGE)
        .map(|value| value.to_str())
        .transpose()
    {
        Ok(range) => range,
        Err(_) => return invalid("Range 无效"),
    };
    let path = match path(&request) {
        Ok(path) => path,
        Err(reason) => return invalid(reason),
    };
    let member = match query_value(&request, "member").and_then(|value| {
        value
            .map(|value| Uuid::parse_str(value).map_err(|_| "成员 UUID 无效"))
            .transpose()
    }) {
        Ok(member) => member,
        Err(reason) => return invalid(reason),
    };
    let expected = match query_value(&request, "version").and_then(|value| {
        value
            .map(|value| value.parse::<u64>().map_err(|_| "文件版本无效"))
            .transpose()
    }) {
        Ok(expected) => expected,
        Err(reason) => return invalid(reason),
    };
    let file = match ctx.catalog.replica_file(id, &path, &ctx.routes).await {
        Ok(Some(file)) => file,
        Ok(None) => return not_found(),
        Err(problem) => return error(problem),
    };
    let version = file.info["file_version"].as_u64().expect("catalog version");
    if expected.is_some_and(|expected| expected != version) || file.info["kind"] != "file" {
        return reply(
            StatusCode::CONFLICT,
            json!({"error":"file_version_or_kind_conflict"}),
        );
    }
    let route = |pool| {
        format!(
            "{BASE}/{id}/file?path={}&version={version}&member={pool}",
            URL_SAFE_NO_PAD.encode(&path)
        )
    };
    read_http_file(
        &ctx,
        file,
        member,
        request.headers(),
        request.extensions(),
        range,
        route,
    )
    .await
}

async fn recovery_content(
    State(ctx): State<Arc<Context>>,
    Path((id, operation, member)): Path<(Uuid, Uuid, Uuid)>,
    request: Request,
) -> Response {
    if request.method() != axum::http::Method::GET || request.headers().contains_key(header::RANGE)
    {
        return invalid("恢复副本需要完整 GET");
    }
    let file = match ctx
        .catalog
        .replica_recovery_file(id, operation, &ctx.routes)
        .await
    {
        Ok(Some(file)) => file,
        Ok(None) => return not_found(),
        Err(problem) => return error(problem),
    };
    read_http_file(
        &ctx,
        file,
        Some(member),
        request.headers(),
        request.extensions(),
        None,
        |pool| format!("{BASE}/{id}/archives/{operation}/members/{pool}"),
    )
    .await
}

async fn read_http_file(
    ctx: &Context,
    file: ReplicaFile,
    member: Option<Uuid>,
    headers: &axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
    range: Option<&str>,
    route: impl Fn(Uuid) -> String,
) -> Response {
    let Some(drives) = extensions.get::<Arc<Vec<LoadedDriveReader>>>() else {
        return unavailable("原副本驱动器不可用");
    };
    replica_drive_read::read(ctx, drives, file, member, headers, range, route).await
}

pub(super) fn file_version(info: &Value) -> String {
    info["file_version"]
        .as_u64()
        .expect("catalog version")
        .to_string()
}

pub(super) fn with_version(mut response: Response, version: &str) -> Response {
    response.headers_mut().insert(
        "x-tapers-file-version",
        version.parse().expect("numeric version"),
    );
    response
}
