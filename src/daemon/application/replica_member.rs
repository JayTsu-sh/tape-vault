//! 多副本归档的成员写入用例，协调原请求、暂存和逐驱执行。
use std::collections::BTreeMap;
use std::fs::File;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::OwnedSemaphorePermit;

use crate::daemon::drive::{DriveAccessError, DriveHandle, DriveRouting};
use crate::daemon::executor::{
    ExecRequest, ReadError,
    write_queue::{DirectSender, WriteBody},
};
use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, ContentDigest, DriveReadOwner, ManagedCatalog, PoolRecord,
    ReplicaUpload, WriteRecall,
};
use std::time::Duration;
use uuid::Uuid;

pub(in crate::daemon) enum MemberInput {
    Staged(File),
    Direct(DirectSender),
}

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

/// 按现有带库路由和设备权限执行一个原归档的成员。
pub(in crate::daemon) struct MemberWriter<'a> {
    catalog: &'a Arc<ManagedCatalog>,
    routes: &'a BTreeMap<String, ActiveLibraryRoute>,
    drives: &'a [DriveHandle],
    budget: crate::daemon::media_read::ReadStorageBudget,
    pub(in crate::daemon) timeout: Duration,
}

#[derive(Clone, Copy)]
pub(in crate::daemon) struct Member {
    pub(in crate::daemon) parent: Uuid,
    pub(in crate::daemon) archive: Uuid,
    pub(in crate::daemon) pool: Uuid,
}

pub(in crate::daemon) struct Destination<'a> {
    pub(in crate::daemon) drive: &'a DriveHandle,
    pub(in crate::daemon) owner: DriveReadOwner,
    barcode: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::daemon) enum RecallPolicy {
    LoadedOnly,
    IdleDrive,
    RotateWriter,
}

impl<'a> MemberWriter<'a> {
    pub(in crate::daemon) fn new(
        catalog: &'a Arc<ManagedCatalog>,
        routes: &'a BTreeMap<String, ActiveLibraryRoute>,
        drives: &'a [DriveHandle],
        budget: crate::daemon::media_read::ReadStorageBudget,
        timeout: Duration,
    ) -> Self {
        Self {
            catalog,
            routes,
            drives,
            budget,
            timeout,
        }
    }

    pub(in crate::daemon) async fn pending_upload(
        &self,
        member: Member,
    ) -> Result<Option<ReplicaUpload>, MemberError> {
        self.catalog
            .replica_upload(member.parent, member.archive, member.pool, self.routes)
            .await
            .map_err(MemberError::Catalog)
    }

    pub(in crate::daemon) async fn choose_destination(
        &self,
        upload: &ReplicaUpload,
        recall: RecallPolicy,
    ) -> Result<Option<Destination<'a>>, MemberError> {
        let serial = &upload.serial;
        let route = self.routes[serial];
        let pool = self
            .catalog
            .active_pool_for_route(serial, route, upload.spec.pool_id)
            .await
            .map_err(MemberError::Catalog)?
            .ok_or_else(|| MemberError::Unavailable("原底层池不可用".into()))?;
        let chosen = self.loaded_destination(serial, &pool, upload, None).await?;
        if chosen.is_some() || recall == RecallPolicy::LoadedOnly {
            return Ok(chosen);
        }
        let rotate = recall == RecallPolicy::RotateWriter;

        // The parallel pass asks only for an idle drive. The serial pass may
        // rotate another cartridge using the durable settled-eviction protocol.
        let mut densities = 0;
        for drive in self.drives.iter().filter(|drive| drive.library == *serial) {
            if let Some(candidate) = self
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
            let page = self
                .catalog
                .appendable_pool_volumes(
                    serial,
                    route,
                    &pool,
                    after.as_deref(),
                    Some(upload.spec.operation_id),
                    upload.spec.size,
                )
                .await
                .map_err(MemberError::Catalog)?;
            if let Some(candidate) = page.items.into_iter().find(|(volume, barcode)| {
                upload.matches_volume(*volume, barcode)
                    && crate::daemon::scheduling::barcode_density(barcode).is_some_and(|density| {
                        densities & crate::daemon::drive::recall_density(density) != 0
                    })
            }) {
                break candidate;
            }
            after = page.next;
            if after.is_none() {
                return Ok(None);
            }
        };
        let routing = DriveRouting {
            catalog: self.catalog,
            drives: self.drives,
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
                    upload: None,
                    node_epoch: None,
                    rotate_writer: rotate,
                    capacity_required: None,
                }),
                self.timeout,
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

    pub(in crate::daemon) async fn forwarded_destination(
        &self,
        upload: &ReplicaUpload,
        named: &str,
        round: Option<u64>,
        volume: Option<Uuid>,
    ) -> Result<Destination<'a>, MemberError> {
        let serial = &upload.serial;
        let pool_id = upload.spec.pool_id;
        let pool = self
            .catalog
            .active_pool_for_route(serial, self.routes[serial], pool_id)
            .await
            .map_err(MemberError::Catalog)?
            .ok_or_else(|| MemberError::Unavailable("原底层池不可用".into()))?;
        self.loaded_destination(serial, &pool, upload, Some(named))
            .await?
            .filter(|dest| {
                round == Some(dest.owner.claim.round)
                    && volume == Some(dest.owner.volume)
                    && dest.drive.ready_node(&dest.owner).ok()
                        == Some(u64::from(dest.owner.claim.node))
            })
            .ok_or_else(|| MemberError::Unavailable("转发期间原副本写驱、卷或代次已变化".into()))
    }

    /// `receive` fills the supplied bounded spool and verifies the original length
    /// and digest. A response timeout leaves the task holding its permit until
    /// the underlying attempt returns.
    pub(in crate::daemon) async fn write_member<F>(
        &self,
        member: Member,
        destination: Destination<'_>,
        declared_size: Option<u64>,
        direct: bool,
        receive: impl FnOnce(MemberInput, u64, [u8; 32], Duration) -> F + Send + 'static,
        permit: OwnedSemaphorePermit,
    ) -> Result<(), MemberError>
    where
        F: Future<Output = Result<Option<File>, ReadError>> + Send + 'static,
    {
        let Some(upload) = self.pending_upload(member).await? else {
            return Ok(());
        };
        if upload.attempt_pending {
            return Err(MemberError::Indeterminate);
        }
        let serial = &destination.drive.library;
        let route = self.routes[serial];
        self.catalog
            .drive_ha_admitting(serial, route)
            .await
            .map_err(MemberError::Catalog)?;
        if upload.serial != *serial
            || !upload.matches_volume(destination.owner.volume, &destination.barcode)
            || declared_size != Some(upload.spec.size)
        {
            return Err(MemberError::Invalid("成员上传与原目标或长度不一致".into()));
        }
        let ContentDigest::Sha256(digest) = upload.spec.digest else {
            return Err(MemberError::Invalid("原成员缺少 SHA-256".into()));
        };
        if direct {
            #[cfg(feature = "hardware-fault-tests")]
            let enabled =
                crate::daemon::media_write::deferred_experiment_enabled(destination.owner.volume)
                    && crate::daemon::media_write::deferred_put_name_selected(
                        destination.owner.volume,
                        upload
                            .spec
                            .path
                            .strip_prefix(b"/")
                            .unwrap_or(&upload.spec.path),
                    )
                    && upload.spec.size != 0
                    && upload
                        .spec
                        .size
                        .is_multiple_of(crate::tape::commands::BATCH_RECORD_BYTES as u64)
                    && upload.spec.size <= crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES;
            #[cfg(not(feature = "hardware-fault-tests"))]
            let enabled = false;
            if !enabled {
                return Err(MemberError::Unavailable(
                    "原副本直写卷或正文条件不满足".into(),
                ));
            }
        }
        let context = destination.drive.context.clone();
        let timeout = self.timeout;
        let budget = self.budget;
        let catalog = self.catalog.clone();
        let serial = serial.clone();
        let Destination { owner, barcode, .. } = destination;
        if context.files.serving_deadline(owner.claim.round).is_none() {
            return Err(MemberError::Unavailable("原副本写驱尚未就绪".into()));
        }
        // Staging can outlive another completion or a change of member binding.
        let recheck = (!direct).then(|| self.routes.clone());
        let pending = tokio::spawn(async move {
            let _permit = permit;
            let (body, transfer) = if direct {
                let (body, sender) = WriteBody::try_stream()
                    .map_err(|error| MemberError::Unavailable(error.to_string()))?;
                (
                    body,
                    Some(receive(
                        MemberInput::Direct(sender),
                        upload.spec.size,
                        digest,
                        timeout,
                    )),
                )
            } else {
                let file =
                    crate::local_read_storage::volatile_upload_file(upload.spec.size, budget)
                        .map_err(|error| MemberError::Unavailable(error.to_string()))?;
                let file = receive(MemberInput::Staged(file), upload.spec.size, digest, timeout)
                    .await
                    .map_err(|error| match error {
                        ReadError::Failed(detail) => MemberError::Invalid(detail),
                        other => MemberError::Unavailable(other.to_string()),
                    })?
                    .ok_or_else(|| MemberError::Invalid("成员暂存接收缺少文件".into()))?;
                (file.into(), None)
            };
            if context.files.serving_deadline(owner.claim.round).is_none() {
                return Err(MemberError::Unavailable("原副本写驱许可已变化".into()));
            }
            let upload = if let Some(routes) = recheck {
                let Some(current) = catalog
                    .replica_upload(member.parent, member.archive, member.pool, &routes)
                    .await
                    .map_err(MemberError::Catalog)?
                else {
                    return Ok(());
                };
                if current.attempt_pending {
                    return Err(MemberError::Indeterminate);
                }
                if current.serial != serial
                    || !current.matches_volume(owner.volume, &barcode)
                    || current.spec.operation_id != upload.spec.operation_id
                    || current.spec.size != upload.spec.size
                    || current.spec.digest != upload.spec.digest
                    || current.spec.path != upload.spec.path
                    || (upload.request.is_some() && current.request != upload.request)
                {
                    return Err(MemberError::Invalid(
                        "接收期间副本原请求或目标发生变化".into(),
                    ));
                }
                current
            } else {
                upload
            };
            let epoch = match catalog
                .current_volume_writer(&serial, route, &owner)
                .await
                .map_err(MemberError::Catalog)?
            {
                Some(epoch) => epoch,
                None => {
                    let context = context.clone();
                    let (round, volume) = (owner.claim.round, owner.volume);
                    tokio::task::spawn_blocking(move || {
                        context.execute(|reply| ExecRequest::ClaimLoadedWriter {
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
            let round = owner.claim.round;
            let writer = tokio::task::spawn_blocking(move || {
                context.execute(|reply| ExecRequest::WriteLoadedDrive {
                    round,
                    epoch,
                    intent: Box::new(identity),
                    body,
                    queue: crate::daemon::executor::write_queue::WriteArrival {
                        independent: false,
                        parent_plan_free: false,
                        at: std::time::Instant::now(),
                    },
                    reply,
                })
            });
            let (received, result) = tokio::join!(
                async move {
                    if let Some(transfer) = transfer {
                        transfer.await.map(|_| ())
                    } else {
                        Ok(())
                    }
                },
                writer
            );
            let result = result.map_err(|_| MemberError::Indeterminate)?;
            match result {
                Ok(_) => received.map_err(|error| MemberError::Invalid(error.to_string())),
                Err(ReadError::Lost(_)) => Err(MemberError::Indeterminate),
                Err(error) => Err(MemberError::Unavailable(error.to_string())),
            }
        });
        match tokio::time::timeout(timeout, pending).await {
            Ok(Ok(result)) => result,
            _ => Err(MemberError::Indeterminate),
        }
    }

    async fn loaded_destination(
        &self,
        serial: &str,
        pool: &PoolRecord,
        upload: &ReplicaUpload,
        named: Option<&str>,
    ) -> Result<Option<Destination<'a>>, MemberError> {
        for drive in self
            .drives
            .iter()
            .filter(|drive| drive.library == serial && named.is_none_or(|name| name == drive.drive))
        {
            let Some(candidate) = self
                .catalog
                .loaded_write_candidate(serial, self.routes[serial], &drive.drive, pool)
                .await
                .map_err(MemberError::Catalog)?
            else {
                continue;
            };
            if !upload.matches_volume(candidate.owner.volume, &candidate.barcode)
                || candidate
                    .remaining
                    .is_some_and(|remaining| remaining < upload.spec.size)
                || drive.ready_node(&candidate.owner).is_err()
                || !crate::daemon::scheduling::barcode_density(&candidate.barcode).is_some_and(
                    |density| {
                        candidate.densities & crate::daemon::drive::recall_density(density) != 0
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
}
