use super::*;
use crate::managed_catalog::{LibraryHandoff, LibraryHandoffPhase};
use uuid::Uuid;

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case", deny_unknown_fields)]
enum Change {
    Release {
        #[serde(default)]
        preview: Option<crate::library_release::ReleaseBasis>,
    },
    Acquire {
        release: Uuid,
    },
}

fn receipt(value: LibraryHandoff) -> Response {
    let status = match value.phase {
        LibraryHandoffPhase::Releasing | LibraryHandoffPhase::Acquiring => StatusCode::ACCEPTED,
        _ => StatusCode::OK,
    };
    reply(status, json!(value))
}

fn prepared_release_receipt(value: LibraryHandoff) -> Response {
    let status = if value.phase == LibraryHandoffPhase::Releasing {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    let id = crate::library_task_id::LibraryTaskId {
        serial: value.library_serial.clone(),
        namespace: value.namespace,
        operation: Some(value.operation),
    };
    let mut body = json!(value);
    body["task_id"] = json!(id.to_string());
    body["kind"] = json!("library-release");
    reply(status, body)
}

pub(super) async fn preview(
    State(ctx): State<Arc<Context>>,
    Path(serial): Path<String>,
) -> Response {
    let (_permit, route) = match queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(error) => return *error,
    };
    match ctx.catalog.preview_drive_ha_release(&serial, route).await {
        Ok(value) => reply(StatusCode::OK, json!(value)),
        Err(error) => catalog_error_domain(error),
    }
}

pub(super) async fn status(
    State(ctx): State<Arc<Context>>,
    Path((serial, operation)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    let (_permit, route) = match queries::scoped_metadata(&ctx, &serial).await {
        Ok(scope) => scope,
        Err(error) => return *error,
    };
    if let Err(error) = management::header_scope(&request, route) {
        return error;
    }
    match ctx
        .catalog
        .library_handoff(&serial, route, Some(operation))
        .await
    {
        Ok(Some(value)) => reply(StatusCode::OK, json!(value)),
        Ok(None) => reply(
            StatusCode::NOT_FOUND,
            json!({"error":"带库交还或加载请求不存在"}),
        ),
        Err(error) => catalog_error(error),
    }
}

pub(super) async fn submit(
    State(ctx): State<Arc<Context>>,
    Path((serial, operation)): Path<(String, Uuid)>,
    request: Request,
) -> Response {
    let route = match nodes::local_writer_route(&ctx, &serial).await {
        Ok(route) => route,
        Err(error) => return error,
    };
    if let Err(error) = management::header_scope(&request, route) {
        return error;
    }
    if operation.is_nil() {
        return invalid("操作 ID 不能为零");
    }
    let split = match ctx.catalog.drive_ha_devices(&serial, route).await {
        Ok(devices) => devices.is_some(),
        Err(error) => return catalog_error(error),
    };
    if ctx.upload_budget.is_none() || !split {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({"error":"带库交还与加载需要逐驱动器 FDB writer"}),
        );
    }
    let body = request.into_body();
    let Ok(bytes) = axum::body::to_bytes(body, 1024).await else {
        return invalid("交还或加载请求体过长");
    };
    let Ok(change) = serde_json::from_slice::<Change>(&bytes) else {
        return invalid("请求必须是交还或加载 JSON 对象");
    };
    let (release, preview) = match change {
        Change::Release { preview } => (None, preview),
        Change::Acquire { release } => (Some(release), None),
    };
    if release.is_some_and(|id| id.is_nil() || id == operation) {
        return invalid("加载须引用不同的有效交还回执 ID");
    }
    if preview.is_none() {
        match ctx
            .catalog
            .library_handoff(&serial, route, Some(operation))
            .await
        {
            Ok(Some(value)) if value.release == release => {
                if value.phase != LibraryHandoffPhase::Blocked {
                    return receipt(value);
                }
            }
            Ok(Some(_)) => return invalid("操作 ID 已由不同请求使用"),
            Ok(None) => {}
            Err(error) => return catalog_error(error),
        }
    }
    if release.is_none() && preview.is_none() {
        return reply(
            StatusCode::CONFLICT,
            json!({"error":"release_preview_required","detail":"提交新交还任务须携带已确认的交还预览"}),
        );
    }
    let result = match release {
        Some(release) => {
            ctx.catalog
                .begin_library_acquire(&serial, route, operation, release)
                .await
        }
        None => {
            ctx.catalog
                .begin_drive_ha_release_with_preview(&serial, route, operation, preview.as_ref())
                .await
        }
    };
    match result {
        Ok(value) if preview.is_some() => prepared_release_receipt(value),
        Ok(value) => receipt(value),
        Err(error) => catalog_error_domain(error),
    }
}

fn catalog_error_domain(error: CatalogError) -> Response {
    match error.domain() {
        CatalogError::OnboardPaused => reply(
            StatusCode::CONFLICT,
            json!({"error":"onboarding_pending","detail":"首次上线完成前不能交还带库"}),
        ),
        CatalogError::IdempotencyMismatch => reply(
            StatusCode::CONFLICT,
            json!({"error":"release_operation_mismatch","detail":"交还操作 ID 已绑定另一份请求"}),
        ),
        CatalogError::ReleasePreviewChanged => reply(
            StatusCode::CONFLICT,
            json!({"error":"release_preview_changed","detail":error.to_string()}),
        ),
        CatalogError::LibraryHandoffBusy(operations) => reply(
            StatusCode::CONFLICT,
            json!({"error":"busy","operations":operations}),
        ),
        CatalogError::PoolBusy => reply(
            StatusCode::CONFLICT,
            json!({"error":"busy","detail":error.to_string()}),
        ),
        CatalogError::Invalid(detail) => invalid(detail),
        _ => catalog_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_handoff_is_a_conflict() {
        assert_eq!(
            catalog_error_domain(CatalogError::OnboardPaused).status(),
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn handoff_actions_require_explicit_valid_shapes() {
        assert!(matches!(
            serde_json::from_str::<Change>(r#"{"action":"release"}"#),
            Ok(Change::Release { preview: None })
        ));
        assert!(matches!(
            serde_json::from_str::<Change>(
                r#"{"action":"acquire","release":"11111111-1111-4111-8111-111111111111"}"#
            ),
            Ok(Change::Acquire { .. })
        ));
        for body in [
            r#"{}"#,
            r#"{"release":null}"#,
            r#"{"action":"acquire"}"#,
            r#"{"action":"release","release":null}"#,
        ] {
            assert!(serde_json::from_str::<Change>(body).is_err(), "{body}");
        }
    }
}
