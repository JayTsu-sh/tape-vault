//! Route each ordinary S3 upload to an exact loaded drive and volume.
use super::write::{PutOwner, put};
use super::*;

pub(super) async fn dispatch_loaded_put(
    s: &FdbS3,
    serial: &str,
    pool: Uuid,
    path: &str,
    mut req: Request,
    permit: OwnedSemaphorePermit,
) -> S3Result<Response> {
    const DRIVE: &str = "x-tapers-write-drive";
    const ROUND: &str = "x-tapers-write-drive-round";
    const VOLUME: &str = "x-tapers-write-volume";
    let identity = super::write::operation_identity(&req, serial, pool, path)?;
    let original = super::write::original_upload(s, serial, identity).await?;
    if let Some(request) = original.as_ref()
        && let Some(response) =
            super::write::original_response(s, serial, request, req.headers()).await?
    {
        return Ok(response);
    }
    let required_barcode = original
        .as_ref()
        .and_then(|request| request.barcode.as_deref());
    s.catalog
        .drive_ha_admitting(serial, s.routes[serial])
        .await
        .map_err(catalog_error)?;
    let required_bytes = super::write::upload_length(&req)?;
    let forwarded = req.headers().contains_key("x-tapers-forwarded");
    let policy = s
        .catalog
        .active_pool_for_route(serial, s.routes[serial], pool)
        .await
        .map_err(catalog_error)?
        .ok_or_else(|| unavailable("目标写入池不可用"))?;
    let mut candidates = Vec::new();
    let mut new_file = original
        .as_ref()
        .map(|request| request.expected_version.is_none());
    for drive in s.loaded_drives.iter().filter(|d| d.library == serial) {
        if forwarded
            && req
                .headers()
                .get(DRIVE)
                .is_none_or(|header| header != drive.drive.as_str())
        {
            continue;
        }
        let Some(candidate) = s
            .catalog
            .loaded_write_candidate(serial, s.routes[serial], &drive.drive, &policy)
            .await
            .map_err(catalog_error)?
        else {
            continue;
        };
        if required_barcode.is_some_and(|barcode| barcode != candidate.barcode)
            || candidate
                .remaining
                .is_some_and(|bytes| bytes < required_bytes)
            || !crate::daemon::scheduling::barcode_density(&candidate.barcode).is_some_and(
                |density| candidate.densities & crate::daemon::drive::recall_density(density) != 0,
            )
        {
            continue;
        }
        let status = drive
            .context
            .status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if status.shutting_down
            || status.catalog_pending
            || !status.executor_ready
            || status.executor.as_ref().is_none_or(|e| {
                !e.fenced
                    || e.node != u64::from(candidate.owner.claim.node)
                    || e.round != candidate.owner.claim.round
            })
        {
            continue;
        }
        if let Some(shared) = candidate.paged_continuation {
            if path
                .rsplit_once('/')
                .is_none_or(|(parent, name)| !parent.is_empty() || name.len() > 128)
                || !crate::daemon::media_write::paged_route_size_selected(required_bytes, shared)
            {
                continue;
            }
            if new_file.is_none() {
                new_file = Some(super::write::route_new_file(s, serial, pool, path).await?);
            }
            if new_file != Some(true) {
                continue;
            }
        }
        candidates.push((drive, candidate, status.id));
    }
    candidates.sort_by(|left, right| {
        right
            .1
            .bound
            .cmp(&left.1.bound)
            .then_with(|| left.0.drive.cmp(&right.0.drive))
    });
    let primary = candidates.first();
    let second = primary
        .filter(|primary| primary.1.pending)
        .and_then(|primary| {
            candidates.iter().find(|candidate| {
                !candidate.1.pending && candidate.1.owner.claim.node != primary.1.owner.claim.node
            })
        });
    let recalled = if !forwarded
        && s.recalls.contains(serial)
        && second.is_none()
        && primary.is_none_or(|primary| primary.1.pending && primary.1.paged_continuation.is_none())
    {
        let avoid_node = primary.map(|selected| selected.1.owner.claim.node);
        let selected = tokio::time::timeout(
            s.gateway.wait_timeout,
            read_routing(s, serial).recall_write_volume(
                &policy,
                avoid_node,
                required_barcode,
                identity.map(|(operation, _)| operation),
                required_bytes,
                s.gateway.wait_timeout,
            ),
        )
        .await
        .unwrap_or_else(|_| Err(DriveAccessError::Unavailable("等待兼容的追加卷超时".into())));
        match selected {
            Ok(recalled) => recalled,
            Err(error) if primary.is_some() => {
                log::debug!(
                    "第二写卷尚不可用，HTTP {}",
                    drive_access_error(error).status
                );
                None
            }
            Err(error) => return Err(drive_access_error(error)),
        }
    } else {
        None
    };
    let (drive, owner, barcode, local) = match recalled {
        Some((drive, owner, barcode)) => {
            let local = drive
                .context
                .status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .id;
            (drive, owner, barcode, local)
        }
        None => {
            let (drive, candidate, local) = second.or(primary).ok_or_else(|| {
                if forwarded {
                    unavailable("池内暂无可用写驱和追加卷")
                } else {
                    S3Error::new(503, "SlowDown", "池内暂无可用写驱和追加卷")
                }
            })?;
            (
                *drive,
                candidate.owner.clone(),
                candidate.barcode.clone(),
                *local,
            )
        }
    };
    let deadline = s.gateway.wait_timeout;
    let expected = owner.claim.round.to_string();
    let volume = owner.volume.to_string();
    if forwarded
        && (req
            .headers()
            .get(ROUND)
            .is_none_or(|header| header != expected.as_str())
            || req
                .headers()
                .get(VOLUME)
                .is_none_or(|header| header != volume.as_str()))
    {
        return Err(unavailable("转发期间写驱代次已改变"));
    }
    if local != u64::from(owner.claim.node) {
        if forwarded {
            return Err(unavailable("转发期间写驱 owner 已改变"));
        }
        let address = s
            .peers
            .get(&u64::from(owner.claim.node))
            .ok_or_else(|| unavailable("未配置写驱 owner S3 地址"))?;
        req.headers_mut()
            .insert(DRIVE, drive.drive.parse().expect("驱动器序列号"));
        req.headers_mut()
            .insert(ROUND, expected.parse().expect("驱动器代次"));
        req.headers_mut()
            .insert(VOLUME, volume.parse().expect("卷 UUID"));
        return tokio::time::timeout(
            deadline,
            crate::daemon::http::proxy::forward_request(req, address, permit, "s3-fdb"),
        )
        .await
        .map_err(|_| S3Error::new(504, "RequestTimeout", "写驱转发结果未定"));
    }
    let s = s.clone();
    let serial = serial.to_owned();
    let path = path.to_owned();
    let context = drive.context.clone();
    let pending = tokio::spawn(async move {
        let _permit = permit;
        if local_round(&context) != Some(owner.claim.round) {
            return Err(unavailable("目标写驱没有多数派许可"));
        }
        put(
            &s,
            &serial,
            pool,
            &path,
            PutOwner {
                context: &context,
                epoch: 0,
                drive: &owner,
                barcode: &barcode,
            },
            req,
        )
        .await
    });
    match tokio::time::timeout(deadline, pending).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(unavailable(error.to_string())),
        Err(_) => Err(S3Error::new(504, "RequestTimeout", "原 S3 上传结果未定")),
    }
}
