//! Pool-scoped upload preparation. No reservation or medium move is performed.
use super::*;
use crate::managed_catalog::ActiveUploadSpec;
use uuid::Uuid;

pub(super) async fn prepare(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    if ctx.upload_budget.is_none() {
        return unavailable("未启用 FDB writer");
    }
    let route = match super::upload::local_upload_route(&ctx, &serial).await {
        Ok(route) => route,
        Err(response) => return response,
    };
    if request.uri().query().unwrap_or("").split('&').any(|item| {
        !matches!(
            item.split_once('=').map(|(key, _)| key),
            Some("pool" | "path")
        )
    }) {
        return invalid("准备上传只支持 pool 和 path 查询参数");
    }
    let (path, pool, _) = match content_scope(&request) {
        Ok(scope) => scope,
        Err(error) => return invalid(error),
    };
    let Some(owner) = &ctx.owner else {
        return unavailable("未启用 owner");
    };
    if ctx.drives_for_library(&serial).is_empty() {
        return super::upload::not_dispatched();
    }
    let Ok(_permit) = owner.requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    let logical =
        match require_file_pool_scope(&ctx, &serial, route, &pool, request.headers()).await {
            Ok(logical) => logical,
            Err(error) => return *error,
        };
    let body = match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        axum::body::to_bytes(request.into_body(), 8192),
    )
    .await
    {
        Ok(Ok(body)) => body,
        _ => return invalid("上传准备正文超过限制、被截断或超时"),
    };
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return invalid("上传准备需要 JSON"),
    };
    let fields = ["operation", "size", "sha256", "previous", "barcode"];
    if !value.as_object().is_some_and(|obj| {
        obj.len() == fields.len() && obj.keys().all(|k| fields.contains(&k.as_str()))
    }) || body.as_ref() != value.to_string().as_bytes()
    {
        return invalid("上传准备字段不匹配或不是规范 JSON");
    }
    let Some(operation) = value["operation"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| !id.is_nil())
    else {
        return invalid("operation UUID 无效");
    };
    let Some(size) = value["size"].as_u64() else {
        return invalid("size 无效");
    };
    if size > crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES {
        return reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error":"upload_too_large"}),
        );
    }
    let Some(sha) = value["sha256"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return invalid("SHA-256 无效");
    };
    let mut digest = [0; 32];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sha[i * 2..i * 2 + 2], 16).expect("validated hex");
    }
    if size == 0 && digest != <[u8; 32]>::from(<sha2::Sha256 as sha2::Digest>::digest([])) {
        return invalid("空对象 SHA-256 无效");
    }
    let previous = if value["previous"].is_null() {
        None
    } else {
        match value["previous"].as_u64() {
            Some(v) if v > 0 && v != u64::MAX => Some(v),
            _ => return invalid("previous 无效"),
        }
    };
    let barcode = match &value["barcode"] {
        Value::Null => None,
        Value::String(s)
            if !s.is_empty()
                && s.len() <= 64
                && s.bytes().all(|b| (b'!'..=b'~').contains(&b) && b != b'/') =>
        {
            Some(s.clone())
        }
        _ => return invalid("barcode 无效"),
    };
    let spec = ActiveUploadSpec {
        pool_id: Uuid::parse_str(&pool).expect("validated pool"),
        path: path.into_bytes(),
        operation_id: operation,
        expected_version: previous,
        size,
        digest: ContentDigest::Sha256(digest),
    };
    match ctx
        .catalog
        .prepare_drive_upload(&serial, route, barcode.as_deref(), &spec)
        .await
    {
        Ok(request) => prepared(&serial, &pool, logical, &request),
        Err(error @ CatalogError::Invalid(_)) => {
            reply(StatusCode::CONFLICT, json!({"error":error.to_string()}))
        }
        Err(error) => catalog_error(error),
    }
}

fn prepared(
    serial: &str,
    pool: &str,
    logical: Option<Uuid>,
    request: &crate::managed_catalog::ActiveFileRequest,
) -> Response {
    let mut value = json!({
        "version":2, "library":serial, "pool":pool,
        "path":URL_SAFE_NO_PAD.encode(request.ltfs_path().expect("validated path")),
        "namespace":request.namespace.to_string(),
        "metadata":http::upload::encode_intent(request).expect("validated intent"),
    });
    if let Some(logical) = logical {
        value["logical_library"] = json!(logical);
    }
    reply(StatusCode::OK, value)
}
