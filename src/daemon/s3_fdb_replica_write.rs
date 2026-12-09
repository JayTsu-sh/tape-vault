//! Execute S3 archive members on the fenced owners of their data drives.
use super::*;
use crate::daemon::drive_upload_spool::DriveSpool;
use crate::daemon::executor::ReadError;
use crate::daemon::fdb_http::replica_files::{execute, receive, try_member_permit};
use crate::managed_catalog::{PoolRecord, ReplicaUpload};

const DRIVE: &str = "x-tapers-write-drive";
const ROUND: &str = "x-tapers-write-drive-round";
const VOLUME: &str = "x-tapers-write-volume";

#[derive(Clone, Copy)]
struct Member {
    parent: Uuid,
    archive: Uuid,
    pool: Uuid,
}

impl Member {
    async fn upload(self, s: &FdbS3) -> S3Result<Option<ReplicaUpload>> {
        s.catalog
            .replica_upload(self.parent, self.archive, self.pool, &s.routes)
            .await
            .map_err(catalog_error)
    }
}

struct Destination<'a> {
    drive: &'a LoadedDriveReader,
    owner: DriveReadOwner,
    barcode: String,
}

async fn loaded_destination<'a>(
    s: &'a FdbS3,
    serial: &str,
    pool: &PoolRecord,
    upload: &ReplicaUpload,
    named: Option<&str>,
) -> S3Result<Option<Destination<'a>>> {
    for drive in s
        .loaded_drives
        .iter()
        .filter(|drive| drive.library == serial && named.is_none_or(|name| name == drive.drive))
    {
        let Some(candidate) = s
            .catalog
            .loaded_write_candidate(serial, s.routes[serial], &drive.drive, pool)
            .await
            .map_err(catalog_error)?
        else {
            continue;
        };
        if !upload.matches_volume(candidate.owner.volume, &candidate.barcode)
            || ready_drive_node(drive, &candidate.owner).is_err()
            || !crate::daemon::scheduling::barcode_density(&candidate.barcode).is_some_and(
                |density| {
                    candidate.densities & crate::daemon::drive_read::recall_density(density) != 0
                },
            )
        {
            continue;
        }
        return Ok(Some(Destination {
            drive,
            owner: candidate.owner,
            barcode: candidate.barcode,
        }));
    }
    Ok(None)
}

async fn choose_destination<'a>(
    s: &'a FdbS3,
    member: Member,
    rotate: bool,
) -> S3Result<Option<Destination<'a>>> {
    let Some(upload) = member.upload(s).await? else {
        return Ok(None);
    };
    if upload.attempt_pending {
        return Err(unavailable("原成员写带等待确认"));
    }
    let serial = &upload.serial;
    let route = s.routes[serial];
    let pool = s
        .catalog
        .active_pool_for_route(serial, route, member.pool)
        .await
        .map_err(catalog_error)?
        .ok_or_else(|| unavailable("原底层池不可用"))?;
    let chosen = loaded_destination(s, serial, &pool, &upload, None).await?;
    if chosen.is_some() || !s.recalls.contains(serial) {
        return Ok(chosen);
    }

    // The parallel pass asks only for an idle drive. The serial pass may
    // rotate another cartridge using the durable settled-eviction protocol.
    let mut densities = 0;
    for drive in s
        .loaded_drives
        .iter()
        .filter(|drive| drive.library == *serial)
    {
        if let Some(candidate) = s
            .catalog
            .write_recall_drive(serial, route, &drive.drive, pool.id, rotate)
            .await
            .map_err(catalog_error)?
        {
            densities |= candidate.densities;
        }
    }
    if densities == 0 {
        return Ok(None);
    }
    let mut after = None;
    let (volume, barcode) = loop {
        let page = s
            .catalog
            .appendable_pool_volumes(
                serial,
                route,
                &pool,
                after.as_deref(),
                Some(upload.spec.operation_id),
            )
            .await
            .map_err(catalog_error)?;
        if let Some(candidate) = page.items.into_iter().find(|(volume, barcode)| {
            upload.matches_volume(*volume, barcode)
                && crate::daemon::scheduling::barcode_density(barcode).is_some_and(|density| {
                    densities & crate::daemon::drive_read::recall_density(density) != 0
                })
        }) {
            break candidate;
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
            avoid_node: None,
            resume: None,
            member: Some(upload.spec.operation_id),
            rotate_writer: rotate,
        }),
    )
    .await?;
    Ok(Some(Destination {
        drive,
        owner,
        barcode,
    }))
}

pub(super) async fn write_members(
    s: &FdbS3,
    parent: Uuid,
    archive: Uuid,
    pools: &[Uuid],
    staged: &write::StagedUpload,
    permit: Arc<OwnedSemaphorePermit>,
) -> bool {
    let mut timed_out = false;
    for wave in pools.chunks(2) {
        let mut ready = Vec::new();
        let mut waiting = Vec::new();
        for pool in wave {
            let member = Member {
                parent,
                archive,
                pool: *pool,
            };
            if !s.libraries.is_empty()
                && member
                    .upload(s)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|upload| s.libraries.contains_key(&upload.serial))
            {
                match replica::write_legacy_members(s, parent, archive, vec![member.pool], staged)
                    .await
                {
                    Ok(wait) => timed_out |= wait,
                    Err(error) => timed_out |= error.status == 504,
                }
                continue;
            }
            match choose_destination(s, member, false).await {
                Ok(Some(destination)) => ready.push((member, destination)),
                Ok(None) => waiting.push(member),
                Err(error) => timed_out |= error.status == 504,
            }
        }
        let mut ready = ready.into_iter();
        if let Some((member, destination)) = ready.next() {
            let first = send_member(s, member, destination, staged, permit.clone());
            if let Some((member, destination)) = ready.next() {
                let (left, right) = tokio::join!(
                    first,
                    send_member(s, member, destination, staged, permit.clone()),
                );
                timed_out |= left || right;
            } else {
                timed_out |= first.await;
            }
        }
        for member in waiting {
            match choose_destination(s, member, true).await {
                Ok(Some(destination)) => {
                    timed_out |= send_member(s, member, destination, staged, permit.clone()).await
                }
                Ok(None) => {}
                Err(error) => timed_out |= error.status == 504,
            }
        }
    }
    timed_out
}

async fn send_member(
    s: &FdbS3,
    member: Member,
    destination: Destination<'_>,
    staged: &write::StagedUpload,
    permit: Arc<OwnedSemaphorePermit>,
) -> bool {
    let submit = async {
        let node = ready_drive_node(destination.drive, &destination.owner)?;
        let mut req =
            replica::member_request(member.parent, member.archive, member.pool, staged).await?;
        if node == u64::from(destination.owner.claim.node) {
            return run_member(s, member, destination, req).await;
        }
        let peer = s
            .peers
            .get(&u64::from(destination.owner.claim.node))
            .ok_or_else(|| unavailable("未配置副本写驱 S3 地址"))?;
        req.headers_mut().insert(
            DRIVE,
            destination.drive.drive.parse().expect("驱动器序列号"),
        );
        req.headers_mut().insert(
            ROUND,
            destination
                .owner
                .claim
                .round
                .to_string()
                .parse()
                .expect("驱动器代次"),
        );
        req.headers_mut().insert(
            VOLUME,
            destination
                .owner
                .volume
                .to_string()
                .parse()
                .expect("卷 UUID"),
        );
        let response = tokio::time::timeout(
            s.gateway.wait_timeout,
            crate::daemon::gateway::forward_request(req, peer, permit, &destination.drive.library),
        )
        .await
        .map_err(|_| unconfirmed())?;
        if response.status().as_u16() == 504 {
            return Err(unconfirmed());
        }
        Ok(())
    };
    match submit.await {
        Ok(()) => false,
        Err(error) => {
            log::debug!(
                "归档 {} 成员 {} 等待写入，HTTP {}",
                member.archive,
                member.pool,
                error.status
            );
            error.status == 504
        }
    }
}

pub(super) async fn forwarded_member(
    State(s): State<FdbS3>,
    axum::extract::Path((parent, archive, pool)): axum::extract::Path<(Uuid, Uuid, Uuid)>,
    req: Request,
) -> Response {
    let result = async {
        if !req.headers().contains_key("x-tapers-forwarded") {
            return Err(unavailable("副本写驱入口需要原转发目标"));
        }
        let member = Member {
            parent,
            archive,
            pool,
        };
        let Some(upload) = member.upload(&s).await? else {
            return Ok(());
        };
        let serial = &upload.serial;
        let policy = s
            .catalog
            .active_pool_for_route(serial, s.routes[serial], pool)
            .await
            .map_err(catalog_error)?
            .ok_or_else(|| unavailable("原底层池不可用"))?;
        let named = header_text(req.headers(), DRIVE)?.ok_or_else(|| unavailable("缺少原写驱"))?;
        let destination = loaded_destination(&s, serial, &policy, &upload, Some(named))
            .await?
            .filter(|dest| {
                let round = dest.owner.claim.round.to_string();
                let volume = dest.owner.volume.to_string();
                req.headers()
                    .get(ROUND)
                    .is_some_and(|value| value == round.as_str())
                    && req
                        .headers()
                        .get(VOLUME)
                        .is_some_and(|value| value == volume.as_str())
                    && local_round(&dest.drive.context) == Some(dest.owner.claim.round)
            })
            .ok_or_else(|| unavailable("转发期间原副本写驱、卷或代次已变化"))?;
        run_member(&s, member, destination, req).await
    }
    .await;
    match result {
        Ok(()) => xml_response(200, "", true),
        Err(error) => error.response(false),
    }
}

fn unconfirmed() -> S3Error {
    S3Error::new(504, "RequestTimeout", "原副本写入结果待确认")
}

async fn run_member(
    s: &FdbS3,
    member: Member,
    destination: Destination<'_>,
    req: Request,
) -> S3Result<()> {
    let Some(upload) = member.upload(s).await? else {
        return Ok(());
    };
    if upload.attempt_pending {
        return Err(unconfirmed());
    }
    let serial = &destination.drive.library;
    let route = s.routes[serial];
    s.catalog
        .drive_ha_admitting(serial, route)
        .await
        .map_err(catalog_error)?;
    if upload.serial != *serial
        || !upload.matches_volume(destination.owner.volume, &destination.barcode)
        || req.headers().get_all(header::CONTENT_LENGTH).iter().count() != 1
        || header_text(req.headers(), "content-length")?.and_then(|value| value.parse::<u64>().ok())
            != Some(upload.spec.size)
        || req.headers().contains_key(header::TRANSFER_ENCODING)
        || req.headers().contains_key(header::RANGE)
        || req.headers().contains_key(header::CONTENT_RANGE)
        || req.uri().query().is_some()
    {
        return Err(unavailable("成员上传与原目标或长度不一致"));
    }
    let ContentDigest::Sha256(digest) = upload.spec.digest else {
        return Err(unavailable("原成员缺少 SHA-256"));
    };
    let context = destination.drive.context.clone();
    let timeout = s.gateway.wait_timeout;
    let budget = s.storage;
    let catalog = s.catalog.clone();
    let serial = serial.clone();
    let permit =
        try_member_permit(&s.replica).ok_or_else(|| unavailable("副本写入并发已达上限"))?;
    let s = s.clone();
    let Destination { owner, barcode, .. } = destination;
    let pending = tokio::spawn(async move {
        let _permit = permit;
        let scratch = context.files.spool_dir();
        let spool = DriveSpool::stage_member(scratch)
            .map_err(|error| unavailable(format!("成员暂存不可用：{error}")))?;
        let file = crate::local_read_storage::retained_upload_file(
            &spool.body(),
            upload.spec.size,
            budget,
        )
        .map_err(|error| unavailable(error.to_string()))?;
        let file = receive(req.into_body(), file, upload.spec.size, digest, timeout)
            .await
            .map_err(|error| unavailable(error.to_string()))?;
        if local_round(&context) != Some(owner.claim.round) {
            return Err(unavailable("原副本写驱许可已变化"));
        }
        let epoch = write::PutOwner {
            context: &context,
            epoch: 0,
            loaded: Some((&owner, &barcode)),
        }
        .activate(&s, &serial)
        .await?
        .epoch;
        let identity = if let Some(request) = upload.request {
            request
        } else {
            let intent = catalog
                .prepare_active_upload(&serial, route, epoch, &barcode, &upload.spec)
                .await
                .map_err(catalog_error)?;
            let request = catalog
                .pin_drive_replica_upload(member.parent, member.archive, &intent, route)
                .await
                .map_err(catalog_error)?;
            if request
                .barcode
                .as_deref()
                .is_some_and(|pinned| pinned != barcode)
            {
                return Err(unavailable("原成员已固定到另一写卷"));
            }
            request
        };
        let scratch = scratch.to_owned();
        let (file, mut spool, identity) = tokio::task::spawn_blocking(move || {
            let (file, spool) = spool.seal_member(&scratch, file, &identity)?;
            Ok::<_, std::io::Error>((file, spool, identity))
        })
        .await
        .map_err(|error| unavailable(error.to_string()))?
        .map_err(|error| unavailable(format!("保存原成员暂存失败：{error}")))?;
        let round = owner.claim.round;
        let result = tokio::task::spawn_blocking(move || {
            execute(&context, |reply| ExecRequest::WriteLoadedDrive {
                round,
                epoch,
                intent: Box::new(identity),
                file,
                reply,
            })
        })
        .await
        .map_err(|_| unconfirmed())?;
        match result {
            Ok(_) => {
                if let Some(spool) = &mut spool {
                    spool.settled();
                }
                Ok(())
            }
            Err(ReadError::Lost(_)) => Err(unconfirmed()),
            Err(error) => Err(unavailable(error.to_string())),
        }
    });
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok(result)) => result,
        _ => Err(unconfirmed()),
    }
}
