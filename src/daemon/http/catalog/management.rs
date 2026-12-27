#![allow(clippy::result_large_err)]
//! Durable metadata operations. Admission only queues; the device actor applies
//! changes between media requests and resumes pending work after takeover.
use super::*;
use crate::managed_catalog::ManagementRequest;

fn scope(serial: &str, route: ActiveLibraryRoute) -> Value {
    json!({"library_serial":serial,"namespace":route.route.namespace.to_string()})
}
pub(super) fn header_scope(request: &Request, route: ActiveLibraryRoute) -> Result<(), Response> {
    if request
        .headers()
        .get_all("x-tapers-catalog-namespace")
        .iter()
        .count()
        != 1
        || request
            .headers()
            .get("x-tapers-catalog-namespace")
            .and_then(|v| v.to_str().ok())
            != Some(route.route.namespace.to_string().as_str())
    {
        return Err(reply(
            StatusCode::CONFLICT,
            json!({"error":"请求 namespace 缺失、重复或已改变"}),
        ));
    }
    Ok(())
}
pub(super) const MAX_REQUEST_BODY: usize = 4096;

pub(super) async fn body(request: Request) -> Result<ManagementRequest, Response> {
    let bytes = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BODY)
        .await
        .map_err(|_| invalid("管理请求体无效或超过 4 KiB"))?;
    decode_body(&bytes)
}

pub(super) fn decode_body(bytes: &[u8]) -> Result<ManagementRequest, Response> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid("管理请求不是 JSON"))?;
    if value.to_string().as_bytes() != bytes {
        return Err(invalid("管理请求须为规范 JSON，禁止重复字段"));
    }
    ManagementRequest::parse(value).map_err(catalog_error)
}
pub(super) async fn prepare(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let route = match queries::file_route(&ctx, &serial, "library_not_found").await {
        Ok(route) => route,
        Err(r) => return r,
    };
    if let Err(error) = header_scope(&request, route) {
        return error;
    }
    let request = match body(request).await {
        Ok(request) => request,
        Err(r) => return r,
    };
    if let Err(error) = ManagementRequest::parse(request.value().clone()) {
        return catalog_error(error);
    }
    if request.namespace() != route.route.namespace || request.value()["library"] != serial {
        return invalid("管理请求与带库或 namespace 不符");
    }
    let window = match ctx.catalog.active_management_window(&serial, route).await {
        Ok(window) => window,
        Err(e) => return catalog_error(e),
    };
    if request.epoch() != window.accepting {
        return reply(StatusCode::CONFLICT, json!({"error":"管理请求代次已改变"}));
    }
    let mut value = scope(&serial, route);
    value["request"] = request.value().clone();
    reply(StatusCode::OK, value)
}
pub(super) async fn admit(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let route = match nodes::local_writer_route(&ctx, &serial).await {
        Ok(route) => route,
        Err(r) => return r,
    };
    if let Err(response) = header_scope(&request, route) {
        return response;
    }
    let Ok(_permit) = ctx.admin_requests.clone().try_acquire_owned() else {
        return nodes::writer_unavailable("管理并发已达上限");
    };
    let intent = match body(request).await {
        Ok(intent) => intent,
        Err(response) => return response,
    };
    let kind = intent.value()["change"]["kind"].as_str();
    if ctx.upload_budget.is_none()
        && !matches!(
            kind,
            Some(
                "pool"
                    | "pool-delete"
                    | "tape"
                    | "drive"
                    | "library-rescan"
                    | "media-assign"
                    | "media-move"
            )
        )
    {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"请求写入需要 FDB writer"}),
        );
    }
    let result = match kind {
        Some("pool" | "pool-delete") => {
            ctx.catalog
                .admit_drive_pool_management(&serial, route, &intent)
                .await
        }
        Some("tape" | "drive") => {
            ctx.catalog
                .admit_drive_policy(&serial, route, &intent)
                .await
        }
        Some("media-reclaim") => {
            ctx.catalog
                .admit_drive_reclaim(&serial, route, &intent)
                .await
        }
        Some("media-import") => {
            ctx.catalog
                .admit_drive_media_import(&serial, route, &intent)
                .await
        }
        Some("media-validate" | "media-online" | "media-unassign") => {
            ctx.catalog
                .admit_drive_device_management(&serial, route, &intent)
                .await
        }
        Some("media-assign") => {
            ctx.catalog
                .admit_drive_assign(&serial, route, &intent)
                .await
        }
        Some("media-move") => {
            ctx.catalog
                .admit_changer_move(&serial, route, &intent)
                .await
        }
        _ => {
            use crate::managed_catalog::RescanAdmission;
            if ctx.owner.is_none() {
                return pools::rescan_metadata_only();
            }
            match ctx
                .catalog
                .admit_changer_rescan(&serial, route, &intent)
                .await
            {
                Ok(RescanAdmission::Accepted(task)) => Ok(task),
                Ok(RescanAdmission::InProgress(task)) => return pools::rescan_conflict(&task),
                Err(error) => Err(error),
            }
        }
    };
    match result {
        Ok(task) => reply(
            if task["status"] == "queued" {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            task,
        ),
        Err(error) => catalog_error(error),
    }
}

pub(super) async fn policy(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let (_permit, route) = match queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(error) => return *error,
    };
    // The SDK supports unpinned policy reads. Honor any explicit pin.
    if request.headers().contains_key("x-tapers-catalog-namespace")
        && let Err(error) = header_scope(&request, route)
    {
        return error;
    }
    let kind = match query_value(&request, "kind") {
        Ok(Some(kind)) => kind,
        _ => return invalid("缺少策略 kind"),
    };
    let target = match query_value(&request, "target") {
        Ok(Some(raw)) if raw.len() <= 512 => match URL_SAFE_NO_PAD
            .decode(raw)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
        {
            Some(target) => target,
            None => return invalid("策略 target 无效"),
        },
        _ => return invalid("缺少策略 target"),
    };
    match ctx
        .catalog
        .active_resource_policy(&serial, route, kind, &target)
        .await
    {
        Ok(policy) => {
            let mut value = scope(&serial, route);
            value["kind"] = json!(kind);
            value["target"] = json!(target);
            value["policy"] = policy;
            reply(StatusCode::OK, value)
        }
        Err(e) => catalog_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn native_reclaim_requires_complete_original_request_and_explicit_consent() {
        let value = json!({"version":1,"namespace":uuid::Uuid::new_v4().to_string(),"library":"HTTP-RECLAIM-LIB","epoch":1,
            "operation":uuid::Uuid::new_v4().to_string(),"change":{"kind":"media-reclaim","pool":uuid::Uuid::new_v4().to_string(),
            "barcode":"TEST00L8","volume":uuid::Uuid::new_v4().to_string(),"revision":1,"confirm_format":true,"unassign":false}});
        let request = body(Request::new(axum::body::Body::from(value.to_string())))
            .await
            .unwrap();
        assert_eq!(request.value(), &value);
        for invalid_consent in [json!(false), json!("true"), Value::Null] {
            let mut invalid = value.clone();
            invalid["change"]["confirm_format"] = invalid_consent;
            assert!(
                body(Request::new(axum::body::Body::from(invalid.to_string())))
                    .await
                    .is_err()
            );
        }
    }
}
