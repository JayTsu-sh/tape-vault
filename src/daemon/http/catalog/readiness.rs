//! 检查活动目录路由、设备交还状态及逐驱许可。
use super::*;

pub(super) async fn ready(State(ctx): State<Arc<Context>>, request: Request) -> Response {
    // 内部单库探测只检查该库，避免双库 owner 分散时互相探测整个集群。
    let scope = match request.uri().query() {
        None => None,
        Some(query) => match query.strip_prefix("library=") {
            Some(serial) if !serial.is_empty() && !serial.contains('&') => Some(serial),
            _ => return invalid("readyz 查询只支持单个 library 序列号"),
        },
    };
    let routes = ctx.routes_snapshot();
    let missing = match scope {
        Some(serial) if routes.contains_key(serial) => Vec::new(),
        Some(serial) if ctx.owner.is_some() => {
            match ctx.catalog.get_managed_library(serial).await {
                Ok(Some(_)) => vec![serial.to_owned()],
                Ok(None) => Vec::new(),
                Err(error) => return catalog_error(error),
            }
        }
        None if ctx.owner.is_some() || routes.is_empty() => {
            match ctx.catalog.list_managed_libraries().await {
                Ok(managed) => managed
                    .into_iter()
                    .map(|lib| lib.changer_serial)
                    .filter(|serial| !routes.contains_key(serial))
                    .collect(),
                Err(error) => return catalog_error(error),
            }
        }
        _ => Vec::new(),
    };
    if !missing.is_empty() {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "ready": false,
                "error": "libraries_unattached",
                "detail": format!("本地尚未挂载 FDB 受管带库：{}", missing.join(", ")),
                "missing_libraries": missing,
            }),
        );
    }
    if scope.is_some_and(|serial| !routes.contains_key(serial)) {
        return reply(StatusCode::NOT_FOUND, json!({"error":"library_not_found"}));
    }
    for (serial, expected) in routes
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
        let serials: Vec<_> = routes
            .keys()
            .map(String::as_str)
            .filter(|serial| scope.is_none_or(|id| id == *serial))
            .collect();
        match ctx.catalog.first_pending_library_onboard(&serials).await {
            Ok(Some(record)) => {
                return reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({
                        "ready": false,
                        "error": "library_onboard_pending",
                        "detail": "带库尚未完成首次在线纳管",
                        "library": record.changer_serial,
                        "phase": record.phase,
                    }),
                );
            }
            Ok(None) => {}
            Err(error) => return catalog_error(error),
        }
        let all_drives = ctx.drives_snapshot();
        for (serial, route) in routes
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
            if all_drives.iter().any(|drive| drive.library == *serial) {
                let drives = &all_drives;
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
                            if proxy::forward_request(probe, address, permit, serial)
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
            return unavailable("带库当前没有配置的逐驱执行器");
        }
    }
    reply(
        StatusCode::OK,
        json!({"ready": true, "mode": if ctx.upload_budget.is_some() { "fdb-owner-writable" } else if ctx.owner.is_some() { "fdb-owner-readonly" } else { "fdb-metadata-readonly" }}),
    )
}
