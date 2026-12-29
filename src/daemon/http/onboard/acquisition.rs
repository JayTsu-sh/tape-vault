use super::*;
use crate::library_acquire::{AcquireTarget, PreparedLibraryAcquire};
use crate::managed_catalog::{LibraryHandoff, LibraryHandoffPhase};

pub(super) fn state_changed() -> Response {
    reply(
        StatusCode::CONFLICT,
        json!({
            "error":"acquisition_state_changed","detail":"带库状态已改变，请重新准备取得请求"
        }),
    )
}

fn catalog_failure(error: CatalogError) -> Response {
    match error.domain() {
        CatalogError::LibraryHandoffBusy(operations) => reply(
            StatusCode::CONFLICT,
            json!({"error":"busy","operations":operations}),
        ),
        CatalogError::OwnerFenced | CatalogError::Invalid(_) => state_changed(),
        _ => catalog_error_response(error),
    }
}

pub(super) async fn prepare(
    State(state): State<Arc<OnboardState>>,
    Path(serial): Path<String>,
) -> Response {
    match state
        .config
        .catalog
        .prepared_library_acquire_target(&serial)
        .await
    {
        Ok(AcquireTarget::Busy {
            namespace,
            operation,
        }) => {
            let id = crate::library_task_id::LibraryTaskId {
                serial,
                namespace,
                operation: Some(operation),
            };
            reply(
                StatusCode::CONFLICT,
                json!({"error":"busy","task_id":id.to_string()}),
            )
        }
        Ok(target) => reply(StatusCode::OK, json!(target)),
        Err(error) => catalog_failure(error),
    }
}

pub(super) async fn submit(
    State(state): State<Arc<OnboardState>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let Ok(body) = axum::body::to_bytes(request.into_body(), MAX_ONBOARD_BODY_BYTES).await else {
        return invalid_request("取得请求体过长或读取失败");
    };
    let Ok(intent) = serde_json::from_slice::<PreparedLibraryAcquire>(&body) else {
        return invalid_request("取得请求 JSON 无效");
    };
    if intent.serial != serial {
        return invalid_request("请求中的机械手序列号与路径不符");
    }
    if let Err(detail) = intent.validate() {
        return invalid_request(detail);
    }
    let config = &state.config;
    match intent.target {
        AcquireTarget::Initial { .. } | AcquireTarget::Onboarding { .. } => {
            let binding = match intent.target {
                AcquireTarget::Initial { previous } => OnboardBinding {
                    namespace: intent.operation,
                    initial_generation: Some(previous),
                },
                AcquireTarget::Onboarding { namespace } => OnboardBinding {
                    namespace,
                    initial_generation: None,
                },
                _ => unreachable!(),
            };
            let id = intent.task_id().expect("onboarding task");
            let response = submit_onboard(
                config,
                serial,
                LibraryOnboardOptions {
                    name: intent.name,
                    auto_resume: intent.auto_resume,
                    changer_target_port: None,
                },
                Some(binding),
            )
            .await;
            if !response.status().is_success() {
                return response;
            }
            let status = response.status();
            match axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            {
                Some(mut value) => {
                    value["task_id"] = json!(id.to_string());
                    value["kind"] = json!("library-onboard");
                    reply(status, value)
                }
                None => catalog_error_response(CatalogError::Incomplete),
            }
        }
        AcquireTarget::Released { namespace, release }
        | AcquireTarget::Loading {
            namespace, release, ..
        } => {
            let id = intent.task_id().expect("handoff task");
            let operation = id.operation.expect("handoff operation");
            match config
                .catalog
                .library_handoff_receipt(&serial, namespace, operation)
                .await
            {
                Ok(Some(receipt)) if receipt.release == Some(release) => {
                    if receipt.phase != LibraryHandoffPhase::Blocked
                        || !matches!(
                            config.catalog.prepared_library_acquire_target(&serial).await,
                            Ok(AcquireTarget::Loading { namespace: ns, operation: op, release: origin })
                                if ns == namespace && op == operation && origin == release
                        )
                    {
                        return handoff_response(receipt, id);
                    }
                }
                Ok(Some(_)) => return state_changed(),
                Ok(None) if matches!(intent.target, AcquireTarget::Loading { .. }) => {
                    return state_changed();
                }
                Ok(None) => {}
                Err(error) => return catalog_failure(error),
            }
            let Some(route) = config
                .acquire_writer
                .as_ref()
                .and_then(|registry| registry.route(&serial))
            else {
                return reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"error":"acquisition_writer_unavailable","detail":"本节点没有该带库的 FDB writer 路由"}),
                );
            };
            if route.route.namespace != namespace {
                return state_changed();
            }
            match config
                .catalog
                .begin_library_acquire(&serial, route, operation, release)
                .await
            {
                Ok(receipt) => handoff_response(receipt, id),
                Err(error) => catalog_failure(error),
            }
        }
        AcquireTarget::Online { namespace, .. } => {
            match config
                .catalog
                .prepared_library_acquire_target(&serial)
                .await
            {
                Ok(target) if target == intent.target => reply(
                    StatusCode::OK,
                    json!({"status":"already_online","library_serial":serial,"namespace":namespace}),
                ),
                Ok(_) => state_changed(),
                Err(error) => catalog_failure(error),
            }
        }
        AcquireTarget::Busy { .. } => invalid_request("带库交还尚未完成"),
    }
}

fn invalid_request(detail: &str) -> Response {
    reply(
        StatusCode::BAD_REQUEST,
        json!({"error":"invalid_request","detail":detail}),
    )
}

fn handoff_response(
    receipt: LibraryHandoff,
    id: crate::library_task_id::LibraryTaskId,
) -> Response {
    let status = if receipt.phase == LibraryHandoffPhase::Acquiring {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    };
    let mut value = json!(receipt);
    value["task_id"] = json!(id.to_string());
    value["kind"] = json!("library-acquire");
    reply(status, value)
}
