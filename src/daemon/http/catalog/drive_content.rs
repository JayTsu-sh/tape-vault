//! Native HTTP reads through the same drive selection and recall as S3.
use super::*;
use crate::daemon::drive::{DriveAccessError, DriveHandle, DriveRouting};
use crate::daemon::executor::LoadedRead;
use uuid::Uuid;

fn access_error(error: DriveAccessError) -> Response {
    match error {
        DriveAccessError::Catalog(error) => catalog_error(error),
        DriveAccessError::Unavailable(reason) => unavailable(&reason),
    }
}

pub(super) async fn read(
    ctx: &Context,
    serial: &str,
    path: String,
    pool: String,
    range: Option<String>,
    mut request: Request,
    drives: &[DriveHandle],
) -> Response {
    const DESTINATION: &str = "x-tapers-native-drive-read";
    const FORWARDED: &str = "x-tapers-forwarded";
    let local = ctx.route(serial);
    let route = match local {
        Some(route) => route,
        None => match queries::file_route(ctx, serial, "library_not_found").await {
            Ok(route) => route,
            Err(response) => return response,
        },
    };
    let pool_id = Uuid::parse_str(&pool).expect("validated pool");
    let Some(runtime) = &ctx.owner else {
        return unavailable("未启用 owner 内容读取");
    };
    let Ok(permit) = runtime.requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    if let Err(error) = require_file_pool_scope(ctx, serial, route, &pool, request.headers()).await
    {
        return *error;
    }
    let metadata = match ctx
        .catalog
        .resolve_active_metadata_for_route(serial, path.as_bytes(), route)
        .await
    {
        Ok(Some(value)) => value,
        Ok(None) => return reply(StatusCode::NOT_FOUND, json!({"error":"not_found"})),
        Err(error) => return catalog_error(error),
    };
    let (file, head, volume) = match &metadata {
        ResolvedPath::File {
            id,
            head,
            copy,
            placement,
            ..
        } if placement.pool_id == pool_id => {
            if copy
                .media
                .as_ref()
                .is_some_and(|media| media.native_symlink)
            {
                return reply(StatusCode::CONFLICT, json!({"error":"is_symlink"}));
            }
            (*id, head, copy.volume_id)
        }
        ResolvedPath::Directory { .. } => {
            return reply(StatusCode::CONFLICT, json!({"error":"is_directory"}));
        }
        _ => return reply(StatusCode::NOT_FOUND, json!({"error":"not_found"})),
    };
    // A catalog route can establish existence, never authorize device I/O.
    if local.is_none() || drives.is_empty() {
        return unavailable("本节点未挂载带库或驱动器当前不可达");
    }
    let (version, size) = (head.version, head.size);
    let bounds = match range
        .as_deref()
        .and_then(|range| download::parse_range(range, size))
    {
        Some(Err(())) => {
            let mut response = reply(
                StatusCode::RANGE_NOT_SATISFIABLE,
                json!({"error":"bad_range","length":size}),
            );
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{size}").parse().unwrap(),
            );
            return response;
        }
        bounds => bounds.and_then(Result::ok),
    };

    let dispatch = DriveRouting {
        catalog: &ctx.catalog,
        serial,
        route,
        drives,
    };
    let forwarded = request.headers().contains_key(FORWARDED);
    let (drive, owner) = match dispatch.loaded_target(volume).await {
        Ok(Some(target)) => target,
        Ok(None) if forwarded => return unavailable("目标驱动器已不再装载原卷"),
        Ok(None) => {
            if let Err(error) = ctx
                .catalog
                .require_cold_read_layout(route.route.namespace, file, head)
                .await
            {
                return catalog_error(error);
            }
            match dispatch
                .wait_for_recall(
                    pool_id,
                    volume,
                    None,
                    std::time::Duration::from_secs(600),
                    ctx.upload_budget.is_some(),
                )
                .await
            {
                Ok(target) => target,
                Err(error) => return access_error(error),
            }
        }
        Err(error) => return access_error(error),
    };
    let local = match drive.ready_node(&owner) {
        Ok(node) => node,
        Err(error) => return access_error(error),
    };
    let target = format!(
        "{}/{}/{}/{}/{file}/{version}",
        drive.drive, owner.claim.node, owner.claim.round, volume
    );
    if forwarded
        && (local != u64::from(owner.claim.node)
            || request
                .headers()
                .get(DESTINATION)
                .is_none_or(|value| value.as_bytes() != target.as_bytes()))
    {
        return unavailable("转发期间驱动器、卷或文件版本已变化");
    }
    if local != u64::from(owner.claim.node) {
        let Some(address) = runtime.peers.get(&u64::from(owner.claim.node)) else {
            return unavailable("未配置目标驱动器 owner 的 HTTP 地址");
        };
        request.headers_mut().insert(
            DESTINATION,
            target.parse().expect("validated drive and version"),
        );
        return match tokio::time::timeout(
            drive.context.wait_timeout,
            proxy::forward_request(request, address, permit, serial),
        )
        .await
        {
            Ok(response) => response,
            Err(_) => reply(StatusCode::GATEWAY_TIMEOUT, json!({"error":"read_timeout"})),
        };
    }

    let check = async || {
        if drive.ready_node(&owner).ok() != Some(local)
            || drive
                .context
                .files
                .serving_deadline(owner.claim.round)
                .is_none()
        {
            return Err(unavailable("驱动器 owner 或多数派许可已变化"));
        }
        ctx.catalog
            .require_drive_read_owner(serial, route, &owner)
            .await
            .map_err(catalog_error)
    };
    if let Err(response) = check().await {
        return response;
    }
    let permit = Arc::new(permit);
    let streamed = match bounds
        .filter(|(start, end)| end - start <= crate::daemon::media_read::range::MAX_RANGE_BYTES)
    {
        Some((start, end)) => {
            read_range_content(
                &drive.context,
                drive.read_control.as_ref(),
                &path,
                pool_id,
                &owner,
                crate::daemon::media_read::range::RangeRequest {
                    file,
                    version,
                    start,
                    end,
                },
                size,
                permit.clone(),
            )
            .await
        }
        None => None,
    };
    let response = match streamed {
        Some(response) => response,
        None => {
            read_loaded_content(
                drive.context.clone(),
                drive.read_control.as_ref(),
                owner.clone(),
                LoadedRead::File {
                    path: path.clone(),
                    pool: pool_id,
                    object: None,
                },
                range,
                permit,
            )
            .await
        }
    };
    if !matches!(
        response.status(),
        StatusCode::OK | StatusCode::PARTIAL_CONTENT
    ) {
        return response;
    }

    match ctx
        .catalog
        .resolve_active_metadata_for_route(serial, path.as_bytes(), route)
        .await
    {
        Ok(Some(current)) if current == metadata => {}
        Ok(_) => {
            return reply(
                StatusCode::CONFLICT,
                json!({"error":"file_version_changed"}),
            );
        }
        Err(error) => return catalog_error(error),
    }
    if let Err(response) = check().await {
        return response;
    }
    let (start, end) = bounds.unwrap_or((0, size));
    if response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        != Some(end - start)
    {
        return unavailable("读取暂存长度与 FDB 文件记录不符");
    }
    response
}
