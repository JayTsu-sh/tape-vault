//! Native upload admission on an independently fenced drive.
use super::*;
use crate::daemon::drive::{DriveAccessError, DriveHandle, DriveRouting};
use crate::daemon::{
    executor::{ExecRequest, ReadError, write_queue::UploadWindow},
    runtime::RuntimeContext,
};
use crate::managed_catalog::{
    ActiveFileRequest, ActiveUploadProgress, DriveReadOwner, PublishOutcome,
};
use std::time::Duration;

const DESTINATION: &str = "x-tapers-native-drive-write";

pub(super) async fn write(
    ctx: &Context,
    route: ActiveLibraryRoute,
    intent: ActiveFileRequest,
    request: Request,
    drives: &[DriveHandle],
    budget: crate::daemon::media_read::ReadStorageBudget,
) -> Response {
    write_inner(ctx, route, intent, request, drives, budget, None).await
}

pub(super) async fn write_range(
    ctx: &Context,
    route: ActiveLibraryRoute,
    intent: ActiveFileRequest,
    request: Request,
    drives: &[DriveHandle],
    budget: crate::daemon::media_read::ReadStorageBudget,
    permit: OwnedSemaphorePermit,
    window: UploadWindow,
) -> Response {
    write_inner(
        ctx,
        route,
        intent,
        request,
        drives,
        budget,
        Some((permit, window)),
    )
    .await
}

async fn write_inner(
    ctx: &Context,
    route: ActiveLibraryRoute,
    intent: ActiveFileRequest,
    mut request: Request,
    drives: &[DriveHandle],
    budget: crate::daemon::media_read::ReadStorageBudget,
    range_permit: Option<(OwnedSemaphorePermit, UploadWindow)>,
) -> Response {
    let range_only = range_permit.is_some();
    let serial = &intent.library_serial;
    let pool_id = intent.pool_id.expect("validated pool");
    let Some(runtime) = &ctx.owner else {
        return unavailable("未启用 FDB writer");
    };
    let (permit, window) = match range_permit {
        Some((permit, window)) => (permit, Some(window)),
        None => match runtime.requests.clone().try_acquire_owned() {
            Ok(permit) => (permit, None),
            Err(_) => return unavailable("http_busy"),
        },
    };
    if let Some(response) = preflight(ctx, route, &intent).await {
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
    let routing = DriveRouting {
        catalog: &ctx.catalog,
        serial,
        route,
        drives,
    };
    let forwarded = request.headers().contains_key("x-tapers-forwarded");
    let selected = select_loaded(&routing, &pool, &intent, request.headers(), range_only).await;
    let (drive, owner, writer_epoch) = match selected {
        Ok(Some(target)) => target,
        Ok(None) if forwarded => {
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
            Ok(Some((drive, owner, _))) => (drive, owner, None),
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
        if range_only {
            return unavailable("并发区间会话需要本节点持有写驱");
        }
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
            writer_epoch,
            intent,
            request.into_body(),
            budget,
            range_only,
            window,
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
    headers: &axum::http::HeaderMap,
    local_only: bool,
) -> Result<Option<(&'a DriveHandle, DriveReadOwner, Option<u64>)>, CatalogError> {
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
        let ready = drive.ready_node(&candidate.owner);
        if local_only && ready.as_ref().ok().copied() != Some(u64::from(candidate.owner.claim.node))
        {
            continue;
        }
        if intent
            .barcode
            .as_ref()
            .is_some_and(|barcode| barcode != &candidate.barcode)
            || !crate::daemon::scheduling::barcode_density(&candidate.barcode).is_some_and(
                |density| candidate.densities & crate::daemon::drive::recall_density(density) != 0,
            )
            || ready.is_err()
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
        .map(|(drive, candidate)| (drive, candidate.owner, candidate.writer_epoch)))
}

pub(super) fn supports_direct(intent: &ActiveFileRequest) -> bool {
    intent.expected_version.is_none()
        && intent.parent_path == b"/"
        && (crate::tape::commands::BATCH_RECORD_BYTES as u64
            ..=crate::managed_catalog::MAX_UPLOAD_DIGEST_BYTES)
            .contains(&intent.expected_size)
}

async fn write_local(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    context: &Arc<RuntimeContext>,
    owner: DriveReadOwner,
    writer_epoch: Option<u64>,
    intent: ActiveFileRequest,
    body: Body,
    budget: crate::daemon::media_read::ReadStorageBudget,
    range_only: bool,
    window: Option<UploadWindow>,
) -> Result<u64, ReadError> {
    let busy = |error: &dyn std::fmt::Display| ReadError::Busy(error.to_string());
    let ContentDigest::Sha256(digest) = intent.expected_digest else {
        return Err(ReadError::Failed("原请求缺少 SHA-256".into()));
    };
    use crate::daemon::executor::write_queue::{WriteArrival, WriteBody};
    let timeout = context.wait_timeout;
    let size = intent.expected_size;
    let stream = supports_direct(&intent);
    #[cfg(feature = "fdb")]
    let deferred =
        crate::daemon::media_write::deferred_put_name_selected(owner.volume, &intent.name)
            && (!range_only
                || crate::daemon::media_write::deferred_experiment_enabled(owner.volume))
            && size.is_multiple_of(crate::tape::commands::BATCH_RECORD_BYTES as u64);
    #[cfg(not(feature = "fdb"))]
    let deferred = false;
    #[cfg(feature = "fdb")]
    let stream = stream
        && (!crate::daemon::media_write::deferred_experiment_enabled(owner.volume)
            || !crate::daemon::media_write::deferred_put_name_selected(owner.volume, &intent.name)
            || deferred);
    let arrival = WriteArrival {
        independent: (!range_only || deferred)
            && intent.expected_version.is_none()
            && intent.parent_path == b"/",
        // The supplied original may be a replay. Intake progress alone
        // establishes no plan-free parent identity.
        parent_plan_free: false,
        at: std::time::Instant::now(),
    };
    if range_only && !stream {
        return Err(ReadError::Failed("并发区间会话需要直写路径".into()));
    }
    let (source, mut transfer) = if stream {
        let (source, sender) = match window {
            Some(window) => WriteBody::stream_with_window(window),
            None => WriteBody::try_stream().map_err(|error| busy(&error))?,
        };
        (
            source,
            Some(Box::pin(http::upload::receive_stream(
                body, sender, size, digest, timeout,
            ))),
        )
    } else {
        let file =
            crate::local_read_storage::volatile_upload_file(size, budget).map_err(|e| busy(&e))?;
        (
            http::upload::receive(body, file, size, digest, timeout)
                .await?
                .into(),
            None,
        )
    };
    if range_only {
        // A later range must not occupy the drive actor while the earliest
        // record is missing. Prime the same direct buffer off the actor;
        // its subsequent prime is idempotent and no bytes are copied here.
        let crate::daemon::media_write::UploadSource::Direct(direct) = source.media_source() else {
            return Err(ReadError::Failed("区间直写正文无效".into()));
        };
        let mut prime = tokio::task::spawn_blocking(move || direct.prime());
        if let Some(intake) = transfer.as_mut() {
            tokio::select! {
                result = &mut prime => result.map_err(|e| busy(&e))?.map_err(|e| busy(&e))?,
                result = intake => {
                    prime.await.map_err(|e| busy(&e))?.map_err(|e| busy(&e))?;
                    result?;
                    transfer = None;
                }
            }
        }
    }
    let round = owner.claim.round;
    if context.files.serving_deadline(round).is_none() {
        return Err(ReadError::Busy("目标写驱许可已变化".into()));
    }
    // Intake can outlive a change of owner or a concurrent replay. Observe
    // the receipt and physical attempt at the same FDB read version.
    match catalog
        .active_upload_progress(&intent, route)
        .await
        .map_err(|e| busy(&e))?
    {
        ActiveUploadProgress::Ready => {}
        ActiveUploadProgress::Pending => {
            return Err(ReadError::Lost(
                "原上传已有物理尝试，请查询原请求结果".into(),
            ));
        }
        ActiveUploadProgress::Terminal(PublishOutcome::AlreadyApplied(version)) => {
            return Ok(version);
        }
        ActiveUploadProgress::Terminal(other) => {
            return Err(ReadError::Failed(format!("原上传已结清：{other:?}")));
        }
    }
    let context = context.clone();
    let mut writer = tokio::task::spawn_blocking(move || {
        // Selection already observed the current writer at the mounted owner.
        // The actor still rejects stale epochs and revalidates the admission.
        let epoch = match writer_epoch.filter(|_| !range_only || deferred) {
            Some(epoch) => epoch,
            None => context.execute(|reply| ExecRequest::ClaimLoadedWriter {
                round,
                volume: owner.volume,
                reply,
            })?,
        };
        context.execute(|reply| ExecRequest::WriteLoadedDrive {
            round,
            epoch,
            intent: Box::new(intent),
            body: source,
            queue: arrival,
            reply,
        })
    });
    if let Some(transfer) = transfer {
        // A concurrent original receipt may finish before the first byte.
        // If intake fails, the sender drops and wakes the reader. Drain the
        // executor before releasing the permit, even after a disconnect.
        tokio::select! {
            result=&mut writer => return result.map_err(|e|busy(&e))?,
            received=transfer => {
                let outcome=writer.await.map_err(|e|busy(&e))?;
                return match (received,outcome) {
                    (_,Ok(version))=>Ok(version),
                    (Err(e),Err(_))=>Err(e),
                    (Ok(()),Err(e))=>Err(e),
                };
            }
        }
    }
    writer.await.map_err(|e| busy(&e))?
}

async fn preflight(
    ctx: &Context,
    route: ActiveLibraryRoute,
    intent: &ActiveFileRequest,
) -> Option<Response> {
    match ctx.catalog.active_upload_progress(intent, route).await {
        Ok(ActiveUploadProgress::Ready) => None,
        Ok(ActiveUploadProgress::Pending) => Some(pending()),
        Ok(ActiveUploadProgress::Terminal(PublishOutcome::AlreadyApplied(version))) => {
            Some(committed(version))
        }
        Ok(ActiveUploadProgress::Terminal(other)) => Some(reply(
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
