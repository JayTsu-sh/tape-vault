//! Route each ordinary S3 upload to an exact loaded drive and volume.
use super::write::{PutOwner, put};
use super::*;

async fn recall_write_volume<'a>(
    s: &'a FdbS3,
    serial: &str,
    pool: &crate::managed_catalog::PoolRecord,
    avoid_node: Option<u8>,
) -> S3Result<Option<(&'a LoadedDriveReader, DriveReadOwner, String)>> {
    let route = s.routes[serial];
    let mut density_mask = 0;
    let mut loaded = std::collections::BTreeSet::new();
    for drive in s
        .loaded_drives
        .iter()
        .filter(|drive| drive.library == serial)
    {
        if let Some(idle) = s
            .catalog
            .write_recall_drive(serial, route, &drive.drive, pool.id, false)
            .await
            .map_err(catalog_error)?
            && Some(idle.claim.node) != avoid_node
        {
            density_mask |= idle.densities;
        }
        if let Some(owner) = s
            .catalog
            .active_drive_read_owner(serial, route, &drive.drive)
            .await
            .map_err(catalog_error)?
        {
            loaded.insert(owner.volume);
        }
    }
    if density_mask == 0 {
        return Ok(None);
    }
    let mut after = None;
    let (volume, barcode) = loop {
        let page = s
            .catalog
            .appendable_pool_volumes(serial, route, pool, after.as_deref(), None)
            .await
            .map_err(catalog_error)?;
        if let Some(found) = page.items.into_iter().find(|(volume, barcode)| {
            !loaded.contains(volume)
                && crate::daemon::scheduling::barcode_density(barcode).is_some_and(|density| {
                    density_mask & crate::daemon::drive_read::recall_density(density) != 0
                })
        }) {
            break found;
        }
        after = page.next;
        if after.is_none() {
            return Ok(None);
        }
    };
    let (drive, owner) = wait_for_recall(
        s,
        serial,
        pool.id,
        volume,
        Some(WriteRecall {
            avoid_node,
            resume: None,
            member: None,
            rotate_writer: false,
        }),
    )
    .await?;
    if Some(owner.claim.node) == avoid_node {
        return Ok(None);
    }
    Ok(Some((drive, owner, barcode)))
}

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
    let forwarded = req.headers().contains_key("x-tapers-forwarded");
    let policy = s
        .catalog
        .active_pool_for_route(serial, s.routes[serial], pool)
        .await
        .map_err(catalog_error)?
        .ok_or_else(|| unavailable("目标写入池不可用"))?;
    let mut candidates = Vec::new();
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
        if !crate::daemon::scheduling::barcode_density(&candidate.barcode).is_some_and(|density| {
            candidate.densities & crate::daemon::drive_read::recall_density(density) != 0
        }) {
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
        && primary.is_none_or(|primary| primary.1.pending)
    {
        let avoid_node = primary.map(|selected| selected.1.owner.claim.node);
        let selected = tokio::time::timeout(
            s.gateway.wait_timeout,
            recall_write_volume(s, serial, &policy, avoid_node),
        )
        .await
        .unwrap_or_else(|_| Err(unavailable("等待兼容的追加卷超时")));
        match selected {
            Ok(recalled) => recalled,
            Err(error) if primary.is_some() => {
                log::debug!("第二写卷尚不可用，HTTP {}", error.status);
                None
            }
            Err(error) => return Err(error),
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
            let (drive, candidate, local) = second
                .or(primary)
                .ok_or_else(|| unavailable("池内暂无可用写驱和追加卷"))?;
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
            crate::daemon::gateway::forward_request(req, address, permit, "s3-fdb"),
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
                loaded: Some((&owner, &barcode)),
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
