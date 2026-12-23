//! Native upload admission on an independently fenced drive.
use super::*;
use crate::daemon::drive::{DriveAccessError, DriveHandle, DriveRouting};
use crate::daemon::drive_upload_spool::DriveSpool;
use crate::daemon::{
    executor::{ExecRequest, ReadError},
    runtime::RuntimeContext,
};
use crate::managed_catalog::{ActiveFileRequest, DriveReadOwner, PublishOutcome};
use std::time::Duration;

const DESTINATION: &str = "x-tapers-native-drive-write";

pub(super) async fn write(
    ctx: &Context,
    route: ActiveLibraryRoute,
    intent: ActiveFileRequest,
    mut request: Request,
    drives: &[DriveHandle],
    budget: crate::daemon::media_read::ReadStorageBudget,
) -> Response {
    let serial = &intent.library_serial;
    let pool_id = intent.pool_id.expect("validated pool");
    let Some(runtime) = &ctx.owner else {
        return unavailable("未启用 FDB writer");
    };
    let Ok(permit) = runtime.requests.clone().try_acquire_owned() else {
        return unavailable("http_busy");
    };
    if let Some(response) = completed(ctx, route, &intent).await {
        return response;
    }
    if let Err(error) = ctx.catalog.drive_ha_admitting(serial, route).await {
        return catalog_error(error);
    }
    let pool = match ctx
        .catalog
        .active_pool_for_route(serial, route, pool_id)
        .await
    {
        Ok(Some(pool)) => pool,
        Ok(None) => return reply(StatusCode::NOT_FOUND, json!({"error":"pool_not_found"})),
        Err(error) => return catalog_error(error),
    };
    let original = match ctx.catalog.active_file_attempt(&intent, route).await {
        Ok(original) => original,
        Err(error) => return catalog_error(error),
    };
    let routing = DriveRouting {
        catalog: &ctx.catalog,
        serial,
        route,
        drives,
    };
    let forwarded = request.headers().contains_key("x-tapers-forwarded");
    let selected = select_loaded(
        &routing,
        &pool,
        &intent,
        original.as_ref().map(|attempt| attempt.volume_id),
        request.headers(),
    )
    .await;
    let (drive, owner) = match selected {
        Ok(Some(target)) => target,
        Ok(None) if forwarded || original.is_some() => {
            return unavailable("原上传目标正在等待驱动器或原尝试恢复");
        }
        Ok(None) => match routing
            .recall_write_volume(
                &pool,
                None,
                intent.barcode.as_deref(),
                Some(intent.operation_id),
                Duration::from_secs(600),
            )
            .await
        {
            Ok(Some((drive, owner, _))) => (drive, owner),
            Ok(None) => return unavailable("池内暂无可用写驱和追加卷"),
            Err(error) => return access_error(error),
        },
        Err(error) => return catalog_error(error),
    };
    let local = match drive.ready_node(&owner) {
        Ok(node) => node,
        Err(error) => return access_error(error),
    };
    if local != u64::from(owner.claim.node) {
        if forwarded {
            return unavailable("转发期间写驱 owner 已变化");
        }
        let Some(address) = runtime.peers.get(&u64::from(owner.claim.node)) else {
            return unavailable("未配置目标写驱的 HTTP 地址");
        };
        request.headers_mut().insert(
            DESTINATION,
            tag(drive, &owner).parse().expect("validated drive"),
        );
        return match tokio::time::timeout(
            drive.context.wait_timeout,
            proxy::forward_request(request, address, permit, serial),
        )
        .await
        {
            Ok(response) => response,
            Err(_) => pending(),
        };
    }
    if drive
        .context
        .files
        .serving_deadline(owner.claim.round)
        .is_none()
    {
        return unavailable("目标写驱尚未取得多数派 Serving 许可");
    }

    let catalog = ctx.catalog.clone();
    let context = drive.context.clone();
    let timeout = context.wait_timeout;
    let work = tokio::spawn(async move {
        let _permit = permit;
        write_local(
            &catalog,
            route,
            &context,
            owner,
            intent,
            request.into_body(),
            budget,
        )
        .await
    });
    match tokio::time::timeout(timeout, work).await {
        Ok(Ok(Ok(version))) => committed(version),
        Ok(Ok(Err(problem))) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":"upload_unconfirmed","detail":problem.to_string()}),
        ),
        Ok(Err(_)) => unavailable("上传任务异常，请查询原请求结果"),
        Err(_) => pending(),
    }
}

async fn select_loaded<'a>(
    routing: &DriveRouting<'a, '_>,
    pool: &crate::managed_catalog::PoolRecord,
    intent: &ActiveFileRequest,
    original_volume: Option<uuid::Uuid>,
    headers: &axum::http::HeaderMap,
) -> Result<Option<(&'a DriveHandle, DriveReadOwner)>, CatalogError> {
    let forwarded = headers.contains_key("x-tapers-forwarded");
    let mut candidates = Vec::new();
    for drive in routing
        .drives
        .iter()
        .filter(|drive| drive.library == routing.serial)
    {
        let Some(candidate) = routing
            .catalog
            .loaded_write_candidate(routing.serial, routing.route, &drive.drive, pool)
            .await?
        else {
            continue;
        };
        if original_volume.is_some_and(|volume| volume != candidate.owner.volume)
            || intent
                .barcode
                .as_ref()
                .is_some_and(|barcode| barcode != &candidate.barcode)
            || !crate::daemon::scheduling::barcode_density(&candidate.barcode).is_some_and(
                |density| candidate.densities & crate::daemon::drive::recall_density(density) != 0,
            )
            || drive.ready_node(&candidate.owner).is_err()
            || forwarded
                && headers
                    .get(DESTINATION)
                    .is_none_or(|value| value.as_bytes() != tag(drive, &candidate.owner).as_bytes())
        {
            continue;
        }
        candidates.push((drive, candidate));
    }
    candidates.sort_by(|(left_drive, left), (right_drive, right)| {
        left.pending
            .cmp(&right.pending)
            .then_with(|| right.bound.cmp(&left.bound))
            .then_with(|| left_drive.drive.cmp(&right_drive.drive))
    });
    Ok(candidates
        .into_iter()
        .next()
        .map(|(drive, candidate)| (drive, candidate.owner)))
}

async fn write_local(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    context: &Arc<RuntimeContext>,
    owner: DriveReadOwner,
    intent: ActiveFileRequest,
    body: Body,
    budget: crate::daemon::media_read::ReadStorageBudget,
) -> Result<u64, ReadError> {
    let busy = |error: &dyn std::fmt::Display| ReadError::Busy(error.to_string());
    let ContentDigest::Sha256(digest) = intent.expected_digest else {
        return Err(ReadError::Failed("原请求缺少 SHA-256".into()));
    };
    let scratch = context.files.spool_dir();
    let spool = DriveSpool::stage_member(scratch).map_err(|e| busy(&e))?;
    let file = crate::local_read_storage::retained_upload_file(
        &spool.body(),
        intent.expected_size,
        budget,
    )
    .map_err(|e| busy(&e))?;
    let file = http::upload::receive(
        body,
        file,
        intent.expected_size,
        digest,
        context.wait_timeout,
    )
    .await?;
    let round = owner.claim.round;
    if context.files.serving_deadline(round).is_none() {
        return Err(ReadError::Busy("目标写驱许可已变化".into()));
    }
    if let Some(outcome) = catalog
        .active_upload_result(&intent, route)
        .await
        .map_err(|e| busy(&e))?
    {
        return match outcome {
            PublishOutcome::AlreadyApplied(version) => Ok(version),
            other => Err(ReadError::Failed(format!("原上传已结清：{other:?}"))),
        };
    }
    // The receiving drive may change during intake. Recheck any durable
    // binding before acquiring a writer epoch or sending the original body.
    if catalog
        .active_file_attempt(&intent, route)
        .await
        .map_err(|e| busy(&e))?
        .is_some_and(|attempt| attempt.volume_id != owner.volume)
    {
        return Err(ReadError::Busy("该原请求已绑定另一卷".into()));
    }
    let context = context.clone();
    let scratch = scratch.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let epoch = context.execute(|reply| ExecRequest::ClaimLoadedWriter {
            round,
            volume: owner.volume,
            reply,
        })?;
        let (file, mut spool) = spool
            .seal_member(&scratch, file, &intent)
            .map_err(|e| busy(&e))?;
        let result = context.execute(|reply| ExecRequest::WriteLoadedDrive {
            round,
            epoch,
            intent: Box::new(intent),
            body: file.into(),
            reply,
        });
        if result.is_ok()
            && let Some(spool) = &mut spool
        {
            spool.settled();
        }
        result
    })
    .await
    .map_err(|e| busy(&e))?
}

async fn completed(
    ctx: &Context,
    route: ActiveLibraryRoute,
    intent: &ActiveFileRequest,
) -> Option<Response> {
    match ctx.catalog.active_upload_result(intent, route).await {
        Ok(None) => None,
        Ok(Some(PublishOutcome::AlreadyApplied(version))) => Some(committed(version)),
        Ok(Some(other)) => Some(reply(
            StatusCode::CONFLICT,
            json!({"error":"upload_terminal","detail":format!("{other:?}")}),
        )),
        Err(error) => Some(catalog_error(error)),
    }
}

fn committed(version: u64) -> Response {
    reply(
        StatusCode::CREATED,
        json!({"status":"committed","version":version}),
    )
}

fn pending() -> Response {
    reply(
        StatusCode::GATEWAY_TIMEOUT,
        json!({"error":"upload_indeterminate"}),
    )
}

fn tag(drive: &DriveHandle, owner: &DriveReadOwner) -> String {
    format!(
        "{}/{}/{}/{}",
        drive.drive, owner.claim.node, owner.claim.round, owner.volume
    )
}

fn access_error(error: DriveAccessError) -> Response {
    match error {
        DriveAccessError::Catalog(error) => catalog_error(error),
        DriveAccessError::Unavailable(reason) => unavailable(&reason),
    }
}
