//! Shared execution of a durable replica member on its fenced drive.
use super::{
    replica_files::{execute, receive},
    *,
};
use crate::daemon::drive_read::{DriveAccessError, DriveReadRouting, LoadedDriveReader};
use crate::daemon::drive_upload_spool::DriveSpool;
use crate::managed_catalog::{DriveReadOwner, PoolRecord, ReplicaUpload, WriteRecall};
use std::time::Duration;
use uuid::Uuid;

pub(in crate::daemon) enum MemberError {
    Catalog(CatalogError),
    Invalid(String),
    Unavailable(String),
    Indeterminate,
}

impl From<DriveAccessError> for MemberError {
    fn from(error: DriveAccessError) -> Self {
        match error {
            DriveAccessError::Catalog(error) => Self::Catalog(error),
            DriveAccessError::Unavailable(detail) => Self::Unavailable(detail),
        }
    }
}

pub(in crate::daemon) struct MemberIo<'a> {
    pub(in crate::daemon) ctx: &'a Context,
    pub(in crate::daemon) drives: &'a [LoadedDriveReader],
    pub(in crate::daemon) budget: super::super::media_read::ReadStorageBudget,
    pub(in crate::daemon) timeout: Duration,
}

pub(super) const DRIVE: &str = "x-tapers-write-drive";
const ROUND: &str = "x-tapers-write-drive-round";
const VOLUME: &str = "x-tapers-write-volume";

#[derive(Clone, Copy)]
pub(in crate::daemon) struct Member {
    pub(in crate::daemon) parent: Uuid,
    pub(in crate::daemon) archive: Uuid,
    pub(in crate::daemon) pool: Uuid,
}

impl Member {
    pub(in crate::daemon) async fn upload(
        self,
        ctx: &Context,
    ) -> Result<Option<ReplicaUpload>, MemberError> {
        ctx.catalog
            .replica_upload(self.parent, self.archive, self.pool, &ctx.routes)
            .await
            .map_err(MemberError::Catalog)
    }
}

pub(in crate::daemon) struct Destination<'a> {
    pub(in crate::daemon) drive: &'a LoadedDriveReader,
    pub(in crate::daemon) owner: DriveReadOwner,
    barcode: String,
}

async fn loaded_destination<'a>(
    io: &MemberIo<'a>,
    serial: &str,
    pool: &PoolRecord,
    upload: &ReplicaUpload,
    named: Option<&str>,
) -> Result<Option<Destination<'a>>, MemberError> {
    for drive in io
        .drives
        .iter()
        .filter(|drive| drive.library == serial && named.is_none_or(|name| name == drive.drive))
    {
        let Some(candidate) = io
            .ctx
            .catalog
            .loaded_write_candidate(serial, io.ctx.routes[serial], &drive.drive, pool)
            .await
            .map_err(MemberError::Catalog)?
        else {
            continue;
        };
        if !upload.matches_volume(candidate.owner.volume, &candidate.barcode)
            || drive.ready_node(&candidate.owner).is_err()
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

pub(in crate::daemon) async fn choose_destination<'a>(
    io: &MemberIo<'a>,
    upload: &ReplicaUpload,
    rotate: bool,
    allow_recall: bool,
) -> Result<Option<Destination<'a>>, MemberError> {
    let serial = &upload.serial;
    let route = io.ctx.routes[serial];
    let pool = io
        .ctx
        .catalog
        .active_pool_for_route(serial, route, upload.spec.pool_id)
        .await
        .map_err(MemberError::Catalog)?
        .ok_or_else(|| MemberError::Unavailable("原底层池不可用".into()))?;
    let chosen = loaded_destination(io, serial, &pool, upload, None).await?;
    if chosen.is_some() || !allow_recall {
        return Ok(chosen);
    }

    // The parallel pass asks only for an idle drive. The serial pass may
    // rotate another cartridge using the durable settled-eviction protocol.
    let mut densities = 0;
    for drive in io.drives.iter().filter(|drive| drive.library == *serial) {
        if let Some(candidate) = io
            .ctx
            .catalog
            .write_recall_drive(serial, route, &drive.drive, pool.id, rotate)
            .await
            .map_err(MemberError::Catalog)?
        {
            densities |= candidate.densities;
        }
    }
    if densities == 0 {
        return Ok(None);
    }
    let mut after = None;
    let (volume, barcode) = loop {
        let page = io
            .ctx
            .catalog
            .appendable_pool_volumes(
                serial,
                route,
                &pool,
                after.as_deref(),
                Some(upload.spec.operation_id),
            )
            .await
            .map_err(MemberError::Catalog)?;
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
    let routing = DriveReadRouting {
        catalog: &io.ctx.catalog,
        drives: io.drives,
        serial,
        route,
    };
    let (drive, owner) = routing
        .wait_for_recall(
            pool.id,
            volume,
            Some(WriteRecall {
                avoid_node: None,
                resume: None,
                member: Some(upload.spec.operation_id),
                node_epoch: None,
                rotate_writer: rotate,
            }),
            io.timeout,
            false,
        )
        .await
        .map_err(MemberError::from)?;
    Ok(Some(Destination {
        drive,
        owner,
        barcode,
    }))
}

pub(in crate::daemon) fn pin_destination(
    headers: &mut axum::http::HeaderMap,
    dest: &Destination<'_>,
) {
    headers.insert(DRIVE, dest.drive.drive.parse().expect("validated drive"));
    headers.insert(ROUND, dest.owner.claim.round.into());
    headers.insert(VOLUME, dest.owner.volume.to_string().parse().expect("UUID"));
}

pub(in crate::daemon) async fn forwarded_destination<'a>(
    io: &MemberIo<'a>,
    upload: &ReplicaUpload,
    headers: &axum::http::HeaderMap,
) -> Result<Destination<'a>, MemberError> {
    let exact_header = |name| {
        if headers.get_all(name).iter().count() != 1 {
            return None;
        }
        headers.get(name).and_then(|value| value.to_str().ok())
    };
    let Some(named) = exact_header(DRIVE) else {
        return Err(MemberError::Unavailable("缺少唯一原写驱".into()));
    };
    let serial = &upload.serial;
    let pool_id = upload.spec.pool_id;
    let pool = io
        .ctx
        .catalog
        .active_pool_for_route(serial, io.ctx.routes[serial], pool_id)
        .await
        .map_err(MemberError::Catalog)?
        .ok_or_else(|| MemberError::Unavailable("原底层池不可用".into()))?;
    loaded_destination(io, serial, &pool, upload, Some(named))
        .await?
        .filter(|dest| {
            exact_header(ROUND).and_then(|v| v.parse().ok()) == Some(dest.owner.claim.round)
                && exact_header(VOLUME).and_then(|v| v.parse().ok()) == Some(dest.owner.volume)
                && dest.drive.ready_node(&dest.owner).ok() == Some(u64::from(dest.owner.claim.node))
        })
        .ok_or_else(|| MemberError::Unavailable("转发期间原副本写驱、卷或代次已变化".into()))
}

pub(in crate::daemon) async fn run_member(
    io: &MemberIo<'_>,
    member: Member,
    destination: Destination<'_>,
    req: Request,
    permit: OwnedSemaphorePermit,
) -> Result<(), MemberError> {
    let Some(upload) = member.upload(io.ctx).await? else {
        return Ok(());
    };
    if upload.attempt_pending {
        return Err(MemberError::Indeterminate);
    }
    let serial = &destination.drive.library;
    let route = io.ctx.routes[serial];
    io.ctx
        .catalog
        .drive_ha_admitting(serial, route)
        .await
        .map_err(MemberError::Catalog)?;
    if upload.serial != *serial
        || !upload.matches_volume(destination.owner.volume, &destination.barcode)
        || !valid_body_headers(&req, upload.spec.size)
    {
        return Err(MemberError::Invalid("成员上传与原目标或长度不一致".into()));
    }
    let ContentDigest::Sha256(digest) = upload.spec.digest else {
        return Err(MemberError::Invalid("原成员缺少 SHA-256".into()));
    };
    let context = destination.drive.context.clone();
    let timeout = io.timeout;
    let budget = io.budget;
    let catalog = io.ctx.catalog.clone();
    let serial = serial.clone();
    let Destination { owner, barcode, .. } = destination;
    if context.files.serving_deadline(owner.claim.round).is_none() {
        return Err(MemberError::Unavailable("原副本写驱尚未就绪".into()));
    }
    let pending = tokio::spawn(async move {
        let _permit = permit;
        let scratch = context.files.spool_dir();
        let spool = DriveSpool::stage_member(scratch)
            .map_err(|error| MemberError::Unavailable(format!("成员暂存不可用：{error}")))?;
        let file = crate::local_read_storage::retained_upload_file(
            &spool.body(),
            upload.spec.size,
            budget,
        )
        .map_err(|error| MemberError::Unavailable(error.to_string()))?;
        let file = receive(req.into_body(), file, upload.spec.size, digest, timeout)
            .await
            .map_err(|error| match error {
                ReadError::Failed(detail) => MemberError::Invalid(detail),
                other => MemberError::Unavailable(other.to_string()),
            })?;
        if context.files.serving_deadline(owner.claim.round).is_none() {
            return Err(MemberError::Unavailable("原副本写驱许可已变化".into()));
        }
        let epoch = match catalog
            .current_loaded_writer(&serial, route, &owner)
            .await
            .map_err(MemberError::Catalog)?
        {
            Some(epoch) => epoch,
            None => {
                let context = context.clone();
                let (round, volume) = (owner.claim.round, owner.volume);
                tokio::task::spawn_blocking(move || {
                    execute(&context, |reply| ExecRequest::ClaimLoadedWriter {
                        round,
                        volume,
                        reply,
                    })
                })
                .await
                .map_err(|err| MemberError::Unavailable(err.to_string()))?
                .map_err(|err| MemberError::Unavailable(err.to_string()))?
            }
        };
        let identity = if let Some(request) = upload.request {
            request
        } else {
            let intent = catalog
                .prepare_active_upload(&serial, route, epoch, &barcode, &upload.spec)
                .await
                .map_err(MemberError::Catalog)?;
            let request = catalog
                .pin_drive_replica_upload(member.parent, member.archive, &intent, route)
                .await
                .map_err(MemberError::Catalog)?;
            if request
                .barcode
                .as_deref()
                .is_some_and(|pinned| pinned != barcode)
            {
                return Err(MemberError::Unavailable("原成员已固定到另一写卷".into()));
            }
            request
        };
        let scratch = scratch.to_owned();
        let (file, mut spool, identity) = tokio::task::spawn_blocking(move || {
            let (file, spool) = spool.seal_member(&scratch, file, &identity)?;
            Ok::<_, std::io::Error>((file, spool, identity))
        })
        .await
        .map_err(|error| MemberError::Unavailable(error.to_string()))?
        .map_err(|error| MemberError::Unavailable(format!("保存原成员暂存失败：{error}")))?;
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
        .map_err(|_| MemberError::Indeterminate)?;
        match result {
            Ok(_) => {
                if let Some(spool) = &mut spool {
                    spool.settled();
                }
                Ok(())
            }
            Err(ReadError::Lost(_)) => Err(MemberError::Indeterminate),
            Err(error) => Err(MemberError::Unavailable(error.to_string())),
        }
    });
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok(result)) => result,
        _ => Err(MemberError::Indeterminate),
    }
}

pub(super) fn valid_body_headers(request: &Request, size: u64) -> bool {
    let headers = request.headers();
    headers.get_all(header::CONTENT_LENGTH).iter().count() == 1
        && headers[header::CONTENT_LENGTH]
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            == Some(size)
        && !headers.contains_key(header::TRANSFER_ENCODING)
        && !headers.contains_key(header::RANGE)
        && !headers.contains_key(header::CONTENT_RANGE)
        && request.uri().query().is_none()
}
