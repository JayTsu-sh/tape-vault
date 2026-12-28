//! An explicit upload carries stable identity across retries and owner changes.
use super::*;
use crate::managed_catalog::{ActiveFileRequest, PublishOutcome};
use uuid::Uuid;

const INTENT_HEADER: &str = "x-tapers-fdb-write";

pub(super) fn parse(
    request: &Request,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<ActiveFileRequest, &'static str> {
    if request
        .headers()
        .get_all("x-tapers-catalog-namespace")
        .iter()
        .count()
        > 1
    {
        return Err("namespace 请求头重复");
    }
    if let Some(value) = request.headers().get("x-tapers-catalog-namespace")
        && value.to_str().ok().and_then(|s| Uuid::parse_str(s).ok()) != Some(route.route.namespace)
    {
        return Err("保存的上传命名空间与当前路由不一致");
    }
    if request.uri().query().unwrap_or("").split('&').any(|item| {
        !matches!(
            item.split_once('=').map(|(key, _)| key),
            Some("pool" | "path")
        )
    }) {
        return Err("上传只支持 pool 和 path 查询参数");
    }
    let (path, pool, _) = content_scope(request)?;
    let path = path.trim_start_matches('/');
    let (parent_path, name) = path.rsplit_once('/').unwrap_or(("", path));
    if request.headers().get_all(INTENT_HEADER).iter().count() != 1 {
        return Err("上传必须包含唯一 x-tapers-fdb-write");
    }
    let raw = request.headers()[INTENT_HEADER]
        .to_str()
        .map_err(|_| "上传身份无效")?;
    if raw.len() > 4096 {
        return Err("上传身份过长");
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| "上传身份不是 Base64URL")?;
    let value: Value = serde_json::from_slice(&decoded).map_err(|_| "上传身份不是 JSON")?;
    let object = value.as_object().ok_or("上传身份必须是对象")?;
    if decoded != value.to_string().as_bytes() {
        return Err("上传身份必须使用规范 JSON，禁止重复字段");
    }
    let fields = [
        "version",
        "namespace",
        "operation",
        "epoch",
        "parent",
        "file",
        "previous",
        "barcode",
        "size",
        "sha256",
    ];
    if value["version"].as_u64() != Some(2) {
        return Err("上传身份版本无效");
    }
    if value["namespace"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        != Some(route.route.namespace)
    {
        return Err("上传命名空间与当前路由不一致");
    }
    if object.len() != fields.len() || object.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err("上传身份字段不匹配");
    }
    let id = |field: &str| {
        value[field]
            .as_str()
            .and_then(|v| Uuid::parse_str(v).ok())
            .ok_or("上传 UUID 无效")
    };
    let number = |field: &str| value[field].as_u64().ok_or("上传数值无效");
    let sha = value["sha256"].as_str().ok_or("上传 SHA-256 无效")?;
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("上传 SHA-256 无效");
    }
    let mut digest = [0; 32];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sha[i * 2..i * 2 + 2], 16).map_err(|_| "上传 SHA-256 无效")?;
    }
    let intent = ActiveFileRequest {
        namespace: route.route.namespace,
        parent: id("parent")?,
        parent_path: format!("/{parent_path}").into_bytes(),
        name: name.as_bytes().to_vec(),
        file_id: id("file")?,
        expected_version: if value["previous"].is_null() {
            None
        } else {
            Some(number("previous")?)
        },
        operation_id: id("operation")?,
        request_epoch: number("epoch")?,
        library_serial: serial.into(),
        pool_id: Some(Uuid::parse_str(&pool).map_err(|_| "池 UUID 无效")?),
        barcode: match &value["barcode"] {
            Value::Null => None,
            Value::String(value) => Some(value.clone()),
            _ => return Err("上传条码约束无效"),
        },
        expected_size: number("size")?,
        expected_digest: ContentDigest::Sha256(digest),
    };
    intent.ltfs_path().map_err(|_| "上传路径或身份无效")?;
    // Require canonical path bytes, including the leading slash; never let
    // distinct URLs silently name the same on-medium operation.
    if intent.ltfs_path().unwrap().as_bytes() != decoded_path(request)? {
        return Err("上传路径必须是规范绝对路径");
    }
    Ok(intent)
}

pub(super) async fn write(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    dispatch(ctx, serial, request).await
}

pub(super) async fn status(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    if request.method() != axum::http::Method::GET {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"method_not_allowed"}),
        );
    }
    let route = match queries::file_route(&ctx, &serial, "library_not_found").await {
        Ok(route) => route,
        Err(error) => return error,
    };
    let intent = match parse(&request, &serial, route) {
        Ok(intent) => intent,
        Err(error) => return invalid(error),
    };
    let pool = intent
        .pool_id
        .expect("wire write requires a pool")
        .to_string();
    if let Err(error) =
        require_file_pool_scope(&ctx, &serial, route, &pool, request.headers()).await
    {
        return *error;
    }
    use crate::managed_catalog::ActiveUploadProgress::*;
    let (status, phase, version) = match ctx.catalog.active_upload_progress(&intent, route).await {
        Ok(Terminal(PublishOutcome::AlreadyApplied(version))) => {
            (StatusCode::OK, "published", Some(version))
        }
        Ok(Terminal(result)) => {
            return reply(StatusCode::CONFLICT, json!({"error":format!("{result:?}")}));
        }
        Ok(Ready) => (StatusCode::ACCEPTED, "ready", None),
        Ok(Pending) => (StatusCode::ACCEPTED, "pending", None),
        Err(error) => return catalog_error(error),
    };
    let mut value = json!({
        "status":if version.is_some() {"committed"} else {"unconfirmed"},
        "mode":"whole-v1", "phase":phase, "operation":intent.operation_id,
        "epoch":intent.request_epoch,"size":intent.expected_size,
        "confirmed_bytes":if version.is_some(){intent.expected_size}else{0},
        "retry_allowed":phase=="ready",
    });
    if let Some(version) = version {
        value["version"] = json!(version);
    }
    reply(status, value)
}

/// Read immutable original S4 evidence without an executor or current path.
pub(super) async fn receipt(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    use crate::managed_catalog::UploadReceiptOutcome;
    if request.method() != axum::http::Method::GET {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"method_not_allowed"}),
        );
    }
    let route = match queries::file_route(&ctx, &serial, "library_not_found").await {
        Ok(route) => route,
        Err(error) => return error,
    };
    let intent = match parse(&request, &serial, route) {
        Ok(value) => value,
        Err(error) => return invalid(error),
    };
    let pool = intent
        .pool_id
        .expect("wire write requires a pool")
        .to_string();
    if let Err(error) =
        require_file_pool_scope(&ctx, &serial, route, &pool, request.headers()).await
    {
        return *error;
    }
    let original = match ctx
        .catalog
        .active_upload_receipt(&intent, route, 8 << 20)
        .await
    {
        Ok(UploadReceiptOutcome::Committed(value)) => value,
        Ok(UploadReceiptOutcome::Unconfirmed) => {
            return reply(StatusCode::ACCEPTED, json!({"status":"unconfirmed"}));
        }
        Ok(UploadReceiptOutcome::Rejected(result)) => {
            return reply(StatusCode::CONFLICT, json!({"error":format!("{result:?}")}));
        }
        Err(error) => return catalog_error(error),
    };
    let r = original.receipt;
    let attributes = original.attributes;
    let path = intent.ltfs_path().expect("validated");
    let kind = if original.native_symlink {
        "symlink"
    } else {
        "file"
    };
    let exact = json!({"schema_version":1,"library_serial":serial,"namespace":r.namespace.to_string(),
        "pool_id":r.pool_id.map(|id|id.to_string()),"path":path,"id":r.file_id.to_string(),
        "version":original.version,"kind":kind,"attributes_digest":hex(&attributes.digest()),
        "metadata":attributes.meta(),"xattrs":attributes.xattrs(),
        "symlink_target":if original.native_symlink { attributes.symlink() } else { None }});
    let value = json!({"schema_version":1,"status":"committed","library_serial":serial,
        "namespace":r.namespace.to_string(),"pool_id":r.pool_id.map(|id|id.to_string()),"path":path,
        "operation":r.operation_id.to_string(),"epoch":r.request_epoch,"parent":r.parent.to_string(),
        "id":r.file_id.to_string(),"version":original.version,"copy":r.copy_id.to_string(),
        "volume":r.volume_id.to_string(),"generation":r.volume_generation,"scan":r.volume_scan_id.to_string(),
        "file_uid":r.ltfs_file_uid,"barcode":original.barcode,"size":r.size,
        "sha256":match r.content_digest { ContentDigest::Sha256(value)=>hex(&value), _=>return unavailable("上传回执缺少 SHA-256") },
        "attributes":exact});
    let bytes = value.to_string();
    if bytes.len() > 64 << 20 {
        return unavailable("原上传回执超过 JSON 响应预算");
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        bytes,
    )
        .into_response()
}

// This response is reserved for local rejection before handing the
// original request to any writer. Other 503s can follow a dispatched write.
pub(super) fn not_dispatched() -> Response {
    reply(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":"upload_route_unavailable","dispatched":false}),
    )
}

pub(super) async fn local_upload_route(
    ctx: &Context,
    serial: &str,
) -> Result<ActiveLibraryRoute, Response> {
    if let Some(route) = ctx.route(serial) {
        return Ok(route);
    }
    queries::file_route(ctx, serial, "library_not_found").await?;
    Err(not_dispatched())
}

async fn dispatch(ctx: Arc<Context>, serial: String, request: Request) -> Response {
    let Some(budget) = ctx.upload_budget else {
        return unavailable("未启用 FDB writer");
    };
    let route = match local_upload_route(&ctx, &serial).await {
        Ok(route) => route,
        Err(response) => return response,
    };
    let intent = match parse(&request, &serial, route) {
        Ok(intent) => intent,
        Err(error) => return invalid(error),
    };
    let pool = intent
        .pool_id
        .expect("wire write requires a pool")
        .to_string();
    if let Err(error) =
        require_file_pool_scope(&ctx, &serial, route, &pool, request.headers()).await
    {
        return *error;
    }
    if request.headers().contains_key(header::TRANSFER_ENCODING)
        || request
            .headers()
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .count()
            != 1
        || request.headers()[header::CONTENT_LENGTH]
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            != Some(intent.expected_size)
    {
        return invalid("上传需要与身份大小一致的唯一 Content-Length");
    }
    if request.headers().contains_key(header::IF_MATCH)
        || request.headers().contains_key(header::IF_NONE_MATCH)
        || request.headers().contains_key(header::IF_MODIFIED_SINCE)
        || request.headers().contains_key(header::IF_UNMODIFIED_SINCE)
        || request.headers().contains_key(header::IF_RANGE)
        || request.headers().contains_key(header::CONTENT_RANGE)
        || request.headers().contains_key(header::RANGE)
    {
        return invalid("上传条件请使用身份中的 previous，不支持 Range 或条件请求头");
    }
    if intent.expected_size > budget.download_bytes {
        return reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({"error":"upload_too_large"}),
        );
    }
    let drives = ctx.drives_for_library(&serial);
    if drives.is_empty() {
        return not_dispatched();
    }
    super::drive_upload::write(&ctx, route, intent, request, &drives, budget).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::http::upload::encode_intent;
    use crate::managed_catalog::PreparedLibraryRoute;

    #[test]
    fn upload_identity_roundtrip_binds_path_pool_and_original_request() {
        let namespace = Uuid::new_v4();
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace,
                revision: 1,
            },
            frozen_index: 10,
            certificate_sha256: [1; 32],
            initial_owner_epoch: 1,
        };
        let intent = crate::managed_catalog::ActiveFileIntent {
            barcode_constraint: None,
            namespace,
            parent: Uuid::nil(),
            parent_path: b"/".to_vec(),
            name: b"a".to_vec(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            library_serial: "SIM".into(),
            pool_id: Some(Uuid::new_v4()),
            owner_epoch: 1,
            volume_id: Uuid::new_v4(),
            volume_generation: 2,
            volume_scan_id: Uuid::new_v4(),
            expected_size: 3,
            expected_digest: ContentDigest::Sha256([7; 32]),
        };
        let encoded = encode_intent(&intent.request()).unwrap();
        let request = |path: &[u8], metadata: &str| {
            Request::builder()
                .uri(format!(
                    "/v1/fdb/files/SIM?pool={}&path={}",
                    intent.pool_id.unwrap(),
                    URL_SAFE_NO_PAD.encode(path)
                ))
                .header(INTENT_HEADER, metadata)
                .body(Body::empty())
                .unwrap()
        };
        let original = intent.request();
        assert_eq!(
            parse(&request(b"/a", &encoded), "SIM", route).unwrap(),
            original
        );
        let mut mismatched: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&encoded).unwrap()).unwrap();
        mismatched["namespace"] = json!(Uuid::new_v4().to_string());
        assert!(
            parse(
                &request(b"/a", &URL_SAFE_NO_PAD.encode(mismatched.to_string())),
                "SIM",
                route
            )
            .is_err()
        );
        mismatched["namespace"] = json!(namespace.to_string());
        mismatched["version"] = json!(99);
        assert!(
            parse(
                &request(b"/a", &URL_SAFE_NO_PAD.encode(mismatched.to_string())),
                "SIM",
                route
            )
            .is_err(),
            "只接受当前协议版本"
        );
        for path in [b"//a".as_slice(), b"/a/../b", b"/", b"a"] {
            assert!(parse(&request(path, &encoded), "SIM", route).is_err());
        }
        let mut duplicate = request(b"/a", &encoded);
        duplicate
            .headers_mut()
            .append(INTENT_HEADER, encoded.parse().unwrap());
        assert!(parse(&duplicate, "SIM", route).is_err());
        let mut json: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&encoded).unwrap()).unwrap();
        json["ignored"] = json!(true);
        assert!(
            parse(
                &request(b"/a", &URL_SAFE_NO_PAD.encode(json.to_string())),
                "SIM",
                route
            )
            .is_err()
        );
        let raw = URL_SAFE_NO_PAD.decode(&encoded).unwrap();
        let raw = String::from_utf8(raw)
            .unwrap()
            .replace("{", "{\"version\":1,");
        assert!(parse(&request(b"/a", &URL_SAFE_NO_PAD.encode(raw)), "SIM", route).is_err());
    }
}
