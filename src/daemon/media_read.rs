//! Owner-fenced managed reads through sealed physical plans. The anonymous
//! body escapes only after medium, digest and final catalog checks succeed.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use md5::Md5;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{Result, TapeError};
use crate::ltfs::label::LtfsLabel;
use crate::ltfs::recovery::{
    RecoveryBudget, capture_complete_index_source, capture_recorded_construct_source,
    capture_recorded_index_source, verify_takeover_head,
};
use crate::ltfs::volume::{
    CommittedIndexConstruct, read_cached_file_to_writer, read_extent_plan_to_writer,
    read_label_only,
};
use crate::managed_catalog::{
    ActiveFileRequest, ActiveIndexIdentity, ActiveLibraryRoute, ActiveLoadedVolumeHead,
    ActiveReadSource, ContentDigest, DriveMoveRecovery, DriveReadOwner, ManagedCatalog,
    ReadCatalogFence, ReadMetadata, ReclaimFile, ReclaimFileMetadata, ReclaimNodeMetadata,
    ReclaimNodeReadRequest, ReclaimReservation, ReclaimSourceInventory, ReclaimSourceRead,
    ReplicaRead, VerifiedExistingCopyLayout, VerifiedPhysicalPlan,
};
use crate::scsi::reservation::{ReservationKey, verify_holder};
use crate::scsi::transport::ScsiTransport;
use crate::tape::commands::TapeDrive;

use super::permission::{Permission, Phase};
pub use crate::local_read_storage::ReadStorageBudget;
use crate::local_read_storage::{download_file, reclaim_cache_space, retry_after_space_reclaim};

mod session;
pub(in crate::daemon) const MAX_FOLLOWING_READS: usize = 2;
pub(crate) use session::{FollowerDelivery, FollowingRead, MountedReadLabel, ReadSession};
pub(crate) mod range;
mod raw_reclaim;
mod reclaim_session;

mod group_read;
pub(crate) use group_read::ReclaimGroupMemberReadback;
mod source_group_read;

pub struct ActiveMediaRead {
    pub metadata: ReadMetadata,
    pub physical: VerifiedPhysicalPlan,
    /// Exact current medium head proved by this read. The file's historical
    /// source may predate it and must not be substituted as a health proof.
    pub verified_head: crate::managed_catalog::ActiveIndexIdentity,
    pub file: File,
}

/// The executor must serialize access to this drive for the entire call.
/// Reads can register derived range checksums after verifying the full body.
pub struct ActiveMediaReader<'a> {
    pub catalog: &'a ManagedCatalog,
    pub device: &'a dyn ScsiTransport,
    pub serial: &'a str,
    pub route: ActiveLibraryRoute,
    pub key: ReservationKey,
    pub permission: &'a Permission,
    pub storage: ReadStorageBudget,
    pub reclaim: Option<ReclaimDriveRead<'a>>,
}

/// A reclaim reader has its own device credential and shares only the
/// catalog epoch of the fixed source/destination pair.
#[derive(Clone, Copy)]
pub struct ReclaimDriveRead<'a> {
    pub(in crate::daemon) epoch: u64,
    pub(in crate::daemon) serial: &'a str,
    pub(in crate::daemon) claim: crate::managed_catalog::DeviceClaim,
}

#[derive(Clone, Copy)]
enum ReadTarget<'a> {
    Published(&'a [u8]),
    LoadedDrive(&'a [u8], &'a DriveReadOwner, Option<(Uuid, u64)>),
    Replica(&'a ReplicaRead, Option<&'a DriveReadOwner>),
    ReclaimSource(&'a ReclaimReservation, &'a ReclaimFile, &'a [u8]),
    ReclaimDestination(&'a ReclaimReservation, &'a [u8]),
    Reclaim(&'a ReclaimReservation, &'a ActiveFileRequest),
}
#[derive(Clone, Copy)]
enum ReadAuthority<'a> {
    Published,
    LoadedDrive(&'a DriveReadOwner),
    RejectedUnload(&'a DriveReadOwner),
    RecalledDrive(&'a DriveReadOwner),
    Reclaim(&'a ReclaimReservation, Uuid),
}

impl<'a> ReadAuthority<'a> {
    fn catalog_fence(self, reader: &ActiveMediaReader<'a>) -> ReadCatalogFence<'a> {
        match self {
            Self::LoadedDrive(owner) | Self::RejectedUnload(owner) => {
                ReadCatalogFence::Drive(owner)
            }
            Self::RecalledDrive(owner) => ReadCatalogFence::Recalled(owner),
            Self::Published => ReadCatalogFence::Library(reader.key.round()),
            Self::Reclaim(parent, volume) => match reader.reclaim {
                Some(drive) => ReadCatalogFence::Reclaim(
                    parent,
                    drive.epoch,
                    volume,
                    drive.serial,
                    drive.claim,
                ),
                None => ReadCatalogFence::Library(reader.key.round()),
            },
        }
    }
}

type VerifiedMediaBounds = crate::ltfs::recovery::VerifiedDpIpHead;
impl<'a> ReadTarget<'a> {
    fn authority(self, volume: Uuid) -> ReadAuthority<'a> {
        match self {
            Self::Published(_) | Self::Replica(_, None) => ReadAuthority::Published,
            Self::LoadedDrive(_, owner, _) | Self::Replica(_, Some(owner)) => {
                ReadAuthority::LoadedDrive(owner)
            }
            Self::ReclaimSource(parent, _, _)
            | Self::ReclaimDestination(parent, _)
            | Self::Reclaim(parent, _) => ReadAuthority::Reclaim(parent, volume),
        }
    }
    async fn resolve(self, reader: &ActiveMediaReader<'_>) -> Result<Option<ActiveReadSource>> {
        let result = match self {
            Self::Published(path) => {
                reader.check_readable().await?;
                reader
                    .catalog
                    .resolve_active_read_source_for_owner(
                        reader.serial,
                        path,
                        reader.route,
                        reader.key.round(),
                    )
                    .await
            }
            Self::LoadedDrive(path, owner, _) => {
                reader
                    .check_readable_for(ReadAuthority::LoadedDrive(owner))
                    .await?;
                reader
                    .catalog
                    .resolve_active_read_source_for_drive(reader.serial, path, reader.route, owner)
                    .await
            }
            Self::ReclaimSource(parent, _, path) | Self::ReclaimDestination(parent, path) => {
                reader
                    .catalog
                    .resolve_reclaim_file_source(parent, reader.reclaim_epoch(), path)
                    .await
            }
            Self::Replica(selection, Some(owner)) => {
                reader
                    .check_readable_for(ReadAuthority::LoadedDrive(owner))
                    .await?;
                reader
                    .catalog
                    .resolve_replica_read_on_drive(selection, reader.route, owner)
                    .await
                    .map(Some)
            }
            Self::Replica(selection, None) => {
                reader.check_readable().await?;
                reader
                    .catalog
                    .resolve_replica_read(selection, reader.route, reader.key.round())
                    .await
                    .map(Some)
            }
            Self::Reclaim(reservation, request) => reader
                .catalog
                .reclaim_read_source(reservation, reader.reclaim_epoch(), request)
                .await
                .map(|read| Some(read.into_source())),
        };
        let result = result.map_err(|error| TapeError::Catalog(error.to_string()))?;
        if let Some(source) = result.as_ref().filter(|source| {
            matches!(
                source.copy().origin,
                crate::managed_catalog::CopyOrigin::DeferredBody { .. }
            )
        }) {
            #[cfg(feature = "fdb")]
            let allowed = source.layout_binding().is_some()
                && match (self, reader.reclaim) {
                    (Self::LoadedDrive(..) | Self::Replica(_, Some(_)), _) => true,
                    // Reclaim reads a sealed source under the paired drive fence.
                    // Never fall back to discovering a deferred layout on tape.
                    (Self::ReclaimSource(parent, ..) | Self::Reclaim(parent, _), Some(drive))
                        if !source.needs_marker_upgrade()
                            && drive.claim.reservation() == reader.key
                            && source.copy().volume_id == parent.spec().volume() =>
                    {
                        reader
                            .catalog
                            .require_reclaim_source_drive_claim(
                                parent,
                                drive.epoch,
                                drive.serial,
                                drive.claim,
                            )
                            .await
                            .map_err(|e| TapeError::Catalog(e.to_string()))?;
                        true
                    }
                    _ => false,
                };
            #[cfg(not(feature = "fdb"))]
            let allowed = false;
            if !allowed {
                return Err(TapeError::Refused {
                    reason: "延迟正文读取要求当前装载的原副本及 FDB 布局".into(),
                });
            }
        }
        if let Self::LoadedDrive(_, _, Some(expected)) = self
            && let Some(source) = &result
            && (source.metadata().id, source.metadata().head.version) != expected
        {
            return Err(TapeError::ReadIntegrity("读带前对象版本已变化"));
        }
        if let Self::ReclaimSource(parent, file, _) = self
            && let Some(source) = &result
            && (source.copy().volume_id != parent.spec().volume()
                || source.copy().version != file.version()
                || source.copy().size != file.size())
        {
            return Err(TapeError::Catalog("回收实读已不是原当前源副本".into()));
        }
        Ok(result)
    }
}

impl ActiveMediaReader<'_> {
    fn reclaim_epoch(&self) -> u64 {
        self.reclaim
            .map_or_else(|| self.key.round(), |drive| drive.epoch)
    }

    async fn check_reclaim_actor(&self, parent: &ReclaimReservation) -> Result<()> {
        if let Some(drive) = self.reclaim {
            if drive.claim.reservation() != self.key {
                return Err(TapeError::NotReady("回收读取设备与原独立预留不符".into()));
            }
            self.catalog
                .require_reclaim_drive_claim(parent, drive.epoch, drive.serial, drive.claim)
                .await
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
        }
        Ok(())
    }
    /// Read the current source before sealing its copy request. In particular,
    /// an EE file without a recorded digest must acquire its SHA from bytes.
    pub async fn read_reclaim_file_with_cache(
        &self,
        reservation: &ReclaimReservation,
        file: &ReclaimFile,
        inventory: &ReclaimSourceInventory<'_>,
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<(ActiveMediaRead, ReclaimSourceRead)> {
        if reservation.intent()["library"] != self.serial
            || reservation.intent()["namespace"] != self.route.route.namespace.to_string()
        {
            return Err(TapeError::Catalog("源读取不属于当前带库或命名空间".into()));
        }
        self.catalog
            .reserved_reclaim_status(reservation, self.reclaim_epoch())
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let spec = reservation.spec();
        let path = format!("/{}{}", spec.pool(), file.path());
        let _activity = self.permission.begin_device_activity(self.key.round())?;
        let checked = crate::daemon::executor::operation_guard::Guard::new(self.device, || {
            futures_executor::block_on(
                self.check_readable_for(ReadAuthority::Reclaim(reservation, spec.volume())),
            )
        });
        let reader = ActiveMediaReader {
            device: &checked,
            ..*self
        };
        let mut read = reader
            .read_target_with_cache(
                ReadTarget::ReclaimSource(reservation, file, path.as_bytes()),
                Some(spec.pool()),
                cache_dir,
                spool_dir,
            )
            .await?
            .ok_or_else(|| TapeError::Catalog("回收源文件不存在".into()))?;
        // Hash the exact anonymous spool returned by the checked reader, never
        // a caller-supplied pathname. Rewind before returning it to the writer.
        read.file.rewind()?;
        let mut sha = Sha256::new();
        let expected_md5 = inventory
            .expected_read_md5(read.metadata.copy.ltfs_file_uid)
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let mut md5 = expected_md5.map(|_| Md5::new());
        let mut buffer = vec![0; 1024 * 1024];
        let mut remaining = read.metadata.copy.size;
        loop {
            let count = read.file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            remaining = remaining
                .checked_sub(count as u64)
                .ok_or_else(|| TapeError::Catalog("源暂存正文超过已核验长度".into()))?;
            sha.update(&buffer[..count]);
            if let Some(hash) = md5.as_mut() {
                hash.update(&buffer[..count]);
            }
        }
        if remaining != 0 {
            return Err(TapeError::Catalog("源暂存正文短于已核验长度".into()));
        }
        let md5 = md5.map(|hash| <[u8; 16]>::from(hash.finalize()));
        if md5 != expected_md5 {
            return Err(TapeError::Catalog(
                "回收源实读 MD5 与原始数据节点不一致".into(),
            ));
        }
        read.file.rewind()?;
        checked.verify_proof()?;
        self.check_device_owner()?;
        self.catalog
            .reserved_reclaim_status(reservation, self.reclaim_epoch())
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let evidence = inventory
            .bind_verified_read_plan(
                reservation,
                file,
                &read.metadata,
                &read.physical,
                read.verified_head,
                sha.finalize().into(),
                md5,
            )
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        Ok((read, evidence))
    }

    /// Read the destination bytes and its current raw metadata under the same
    /// serialized drive lease. Failed capture/ownership checks yield no proof.
    pub async fn read_reclaim_metadata_with_cache(
        &self,
        reservation: &ReclaimReservation,
        request: &ActiveFileRequest,
        inventory: &ReclaimSourceInventory<'_>,
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<(ActiveMediaRead, ReclaimFileMetadata)> {
        if request.library_serial != self.serial
            || request.namespace != self.route.route.namespace
            || reservation.intent()["library"] != self.serial
            || reservation.intent()["namespace"] != request.namespace.to_string()
        {
            return Err(TapeError::Catalog(
                "元数据读取不属于当前带库或命名空间".into(),
            ));
        }
        let source = self
            .catalog
            .reclaim_read_source(reservation, self.reclaim_epoch(), request)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let pool = request
            .pool_id
            .ok_or_else(|| TapeError::Catalog("回收元数据缺少原池".into()))?;
        let path = crate::managed_catalog::pool_catalog_path(
            pool,
            request
                .ltfs_path()
                .map_err(|e| TapeError::Catalog(e.to_string()))?
                .as_bytes(),
        )
        .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let current = self
            .catalog
            .resolve_reclaim_file_source(reservation, self.reclaim_epoch(), &path)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?
            .ok_or_else(|| TapeError::Catalog("回收目的文件不存在".into()))?;
        let authority = ReadAuthority::Reclaim(reservation, current.copy().volume_id);
        let _activity = self.permission.begin_device_activity(self.key.round())?;
        let checked = crate::daemon::executor::operation_guard::Guard::new(self.device, || {
            futures_executor::block_on(self.check_readable_for(authority))
        });
        let reader = ActiveMediaReader {
            device: &checked,
            ..*self
        };
        let read = reader
            .read_target_with_cache(
                ReadTarget::ReclaimDestination(reservation, &path),
                Some(pool),
                cache_dir,
                spool_dir,
            )
            .await?
            .ok_or_else(|| TapeError::Catalog("回收目的文件不存在".into()))?;
        self.check_device_owner()?;
        let label = read_label_only(reader.device)?;
        let mut budget = RecoveryBudget::default();
        budget.max_index_bytes = budget
            .max_index_bytes
            .min(usize::try_from(self.storage.index_bytes).unwrap_or(usize::MAX));
        budget.index_scratch.directory = spool_dir.to_path_buf();
        budget.index_scratch.max_bytes = self.storage.index_bytes;
        budget.index_scratch.headroom_bytes = self.storage.headroom_bytes;
        let captured = retry_after_space_reclaim(
            || capture_complete_index_source(&TapeDrive::new(reader.device), &label, &budget),
            || reclaim_cache_space(cache_dir, self.storage),
        )?;
        let (_, head, _) = reader
            .verify_media_head(
                &read.metadata.placement.barcode,
                read.metadata.copy.volume_id,
                spool_dir,
                authority,
                || reclaim_cache_space(cache_dir, self.storage),
            )
            .await?;
        if head.index != read.verified_head {
            return Err(TapeError::Catalog("目的索引在元数据读取期间改变".into()));
        }
        let final_source = self
            .catalog
            .reclaim_read_source(reservation, self.reclaim_epoch(), request)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        if final_source != source {
            return Err(TapeError::Catalog("原回收来源在元数据读取期间改变".into()));
        }
        self.check_device_owner()?;
        let evidence = inventory
            .bind_verified_metadata_plan(
                reservation,
                request,
                source.source().copy(),
                (&read.metadata, &read.physical, read.verified_head),
                &captured,
            )
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        checked.verify_proof()?;
        Ok((read, evidence))
    }

    /// Observe 1..32 nodes using one actual capture of an already loaded tape.
    /// The whole batch validates before any evidence is returned. No data body,
    /// media loading, metadata change or erase authority is produced here.
    pub async fn read_reclaim_node_metadata(
        &self,
        reservation: &ReclaimReservation,
        inventory: &ReclaimSourceInventory<'_>,
        requests: &[ReclaimNodeReadRequest],
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<Vec<ReclaimNodeMetadata>> {
        if !(1..=32).contains(&requests.len()) {
            return Err(TapeError::Catalog(
                "原始节点实读批次必须为 1..=32 项".into(),
            ));
        }
        let volume = requests[0].destination.volume;
        let mut targets = std::collections::HashSet::new();
        if reservation.intent()["library"] != self.serial
            || reservation.intent()["namespace"] != self.route.route.namespace.to_string()
            || volume == reservation.spec().volume()
            || volume.is_nil()
            || requests.iter().any(|request| {
                request.destination.volume != volume
                    || request.destination.uid == 0
                    || !targets.insert(request.destination.uid)
            })
        {
            return Err(TapeError::Catalog(
                "原始节点批次作用域、目的或重复 UID 无效".into(),
            ));
        }
        let uids: Vec<_> = requests
            .iter()
            .map(|request| request.original.uid())
            .collect();
        let before_source = self
            .catalog
            .reclaim_source_nodes(reservation, self.reclaim_epoch(), inventory, &uids)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        if before_source
            .iter()
            .zip(requests)
            .any(|(source, request)| source != &request.original)
        {
            return Err(TapeError::Catalog(
                "原始节点批次不属于本任务完整封存清单".into(),
            ));
        }
        let placement = self
            .catalog
            .volume_placement(volume)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?
            .ok_or_else(|| TapeError::Catalog("原始节点目的磁带未分配".into()))?;
        if placement.namespace != self.route.route.namespace
            || placement.library_serial != self.serial
            || placement.pool_id != reservation.spec().pool()
        {
            return Err(TapeError::Catalog("原始节点目的磁带不属于原回收池".into()));
        }
        let authority = ReadAuthority::Reclaim(reservation, volume);
        let _activity = self.permission.begin_device_activity(self.key.round())?;
        let checked = crate::daemon::executor::operation_guard::Guard::new(self.device, || {
            futures_executor::block_on(self.check_readable_for(authority))
        });
        let reader = ActiveMediaReader {
            device: &checked,
            ..*self
        };
        self.check_device_owner()?;
        let (label, before, _) = reader
            .verify_media_head(&placement.barcode, volume, spool_dir, authority, || {
                reclaim_cache_space(cache_dir, self.storage)
            })
            .await?;
        let mut budget = RecoveryBudget::default();
        budget.max_index_bytes = budget
            .max_index_bytes
            .min(usize::try_from(self.storage.index_bytes).unwrap_or(usize::MAX));
        budget.index_scratch.directory = spool_dir.to_path_buf();
        budget.index_scratch.max_bytes = self.storage.index_bytes;
        budget.index_scratch.headroom_bytes = self.storage.headroom_bytes;
        let captured = retry_after_space_reclaim(
            || capture_complete_index_source(&TapeDrive::new(reader.device), &label, &budget),
            || reclaim_cache_space(cache_dir, self.storage),
        )?;
        let (_, after, _) = reader
            .verify_media_head(&placement.barcode, volume, spool_dir, authority, || {
                reclaim_cache_space(cache_dir, self.storage)
            })
            .await?;
        let after_placement = self
            .catalog
            .volume_placement(volume)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let after_source = self
            .catalog
            .reclaim_source_nodes(reservation, self.reclaim_epoch(), inventory, &uids)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        self.check_readable_for(authority).await?;
        self.check_device_owner()?;
        if before != after
            || after_placement.as_ref() != Some(&placement)
            || after_source != before_source
        {
            return Err(TapeError::Catalog(
                "原始节点实读期间来源、目的归属或索引改变".into(),
            ));
        }
        let mut observations = Vec::with_capacity(requests.len());
        for request in requests {
            observations.push(
                inventory
                    .bind_verified_node_metadata(
                        reservation,
                        &request.original,
                        request.destination,
                        &placement,
                        after.index,
                        &captured,
                    )
                    .map_err(|e| TapeError::Catalog(e.to_string()))?,
            );
        }
        self.check_readable_for(authority).await?;
        self.check_device_owner()?;
        checked.verify_proof()?;
        Ok(observations)
    }

    fn check_device_permission(&self) -> Result<()> {
        let round = self.key.round();
        if !self.key.is_ours()
            || !(self.permission.allows(round, Phase::Execution)
                || self.permission.allows(round, Phase::Serving))
            || self.device.execution_guard()
                != Some((round, self.permission as *const Permission as usize))
        {
            return Err(TapeError::NotReady(
                "FDB 读取缺少当前轮次的多数派许可设备守护".into(),
            ));
        }
        Ok(())
    }

    fn check_device_owner(&self) -> Result<()> {
        self.check_device_permission()?;
        verify_holder(self.device, self.key)
    }

    async fn check_readable(&self) -> Result<()> {
        self.check_published_read_catalog().await?;
        self.check_device_owner()
    }

    async fn check_published_read_catalog(&self) -> Result<()> {
        self.catalog
            .require_active_library_readable(self.serial, self.route, self.key.round())
            .await
            .map_err(|error| {
                if matches!(
                    error.domain(),
                    crate::managed_catalog::CatalogError::PoolBusy
                ) {
                    TapeError::MaintenanceBusy {
                        library: self.serial.into(),
                    }
                } else {
                    TapeError::Catalog(error.to_string())
                }
            })
    }

    async fn check_readable_for(&self, authority: ReadAuthority<'_>) -> Result<()> {
        self.check_read_catalog_for(authority).await?;
        self.check_device_owner()
    }

    async fn check_read_catalog_for(&self, authority: ReadAuthority<'_>) -> Result<()> {
        match authority {
            ReadAuthority::Published => self.check_published_read_catalog().await,
            ReadAuthority::LoadedDrive(owner)
            | ReadAuthority::RejectedUnload(owner)
            | ReadAuthority::RecalledDrive(owner) => {
                if owner.claim.reservation() != self.key {
                    return Err(TapeError::NotReady("驱动器读取不属于本轮执行许可".into()));
                }
                match authority {
                    ReadAuthority::RecalledDrive(_) => {
                        self.catalog
                            .require_recalled_drive(self.serial, self.route, owner)
                            .await
                    }
                    _ => {
                        self.catalog
                            .require_drive_read_owner(self.serial, self.route, owner)
                            .await
                    }
                }
                .map_err(|error| TapeError::Catalog(error.to_string()))
            }
            ReadAuthority::Reclaim(parent, volume) => {
                self.check_reclaim_read_lane(parent, volume).await
            }
        }
    }

    async fn check_reclaim_read_lane(
        &self,
        parent: &ReclaimReservation,
        volume: Uuid,
    ) -> Result<()> {
        if parent.namespace() != self.route.route.namespace || parent.serial() != self.serial {
            return Err(TapeError::Catalog("回收读取授权不属于当前带库".into()));
        }
        self.check_reclaim_actor(parent).await?;
        self.catalog
            .require_reclaim_read_lane(parent, self.reclaim_epoch(), volume)
            .await
            .map_err(|e| TapeError::Catalog(e.to_string()))
    }

    pub(crate) async fn verify_reclaim_destination_head(
        &self,
        parent: &ReclaimReservation,
        destination: &crate::managed_catalog::ReclaimDriveBinding,
        spool: &Path,
    ) -> Result<ActiveIndexIdentity> {
        let authority = ReadAuthority::Reclaim(parent, destination.volume);
        let checked = crate::daemon::executor::operation_guard::Guard::new(self.device, || {
            futures_executor::block_on(self.check_readable_for(authority))
        });
        let reader = ActiveMediaReader {
            device: &checked,
            ..*self
        };
        let (_, head, _) = reader
            .verify_media_head(
                &destination.barcode,
                destination.volume,
                spool,
                authority,
                || Ok(false),
            )
            .await?;
        checked.verify_proof()?;
        Ok(head.index)
    }

    async fn verify_media_head(
        &self,
        barcode: &str,
        volume: Uuid,
        spool_dir: &Path,
        authority: ReadAuthority<'_>,
        reclaim: impl FnOnce() -> Result<bool>,
    ) -> Result<(LtfsLabel, ActiveLoadedVolumeHead, VerifiedMediaBounds)> {
        self.verify_media_head_with_prior_label(
            barcode, volume, spool_dir, authority, reclaim, None, None,
        )
        .await
    }

    async fn verify_media_head_with_prior_label(
        &self,
        barcode: &str,
        volume: Uuid,
        spool_dir: &Path,
        authority: ReadAuthority<'_>,
        reclaim: impl FnOnce() -> Result<bool>,
        prior_label: Option<&LtfsLabel>,
        records: Option<&crate::ltfs::recovery::TakeoverRecords>,
    ) -> Result<(LtfsLabel, ActiveLoadedVolumeHead, VerifiedMediaBounds)> {
        let head = self
            .catalog
            .active_loaded_volume_head_with_fence(
                self.serial,
                barcode,
                self.route,
                authority.catalog_fence(self),
            )
            .await
            .map_err(|error| TapeError::Catalog(error.to_string()))?
            .ok_or_else(|| TapeError::Catalog("FDB 读取卷未绑定当前带库".into()))?;
        self.check_readable_for(authority).await?;
        // Only a durable rejection tied to this exact volume can finish
        // recovery while offline. Reads never supply this checkpoint.
        let settling_rejection = matches!(authority, ReadAuthority::RejectedUnload(_));
        if head.blacklisted || (!head.online && !settling_rejection) {
            return Err(TapeError::MediaUnavailable {
                barcode: barcode.into(),
            });
        }
        let label = match prior_label {
            Some(label) => label.clone(),
            None => read_label_only(self.device)?,
        };
        if label.volume_uuid != head.volume_id || label.volume_uuid != volume {
            return Err(TapeError::Catalog(
                "FDB 读取介质标签与文件副本不一致".into(),
            ));
        }
        let drive = TapeDrive::new(self.device);
        let mut budget = RecoveryBudget::default();
        budget.index_scratch.directory = spool_dir.to_path_buf();
        budget.index_scratch.max_bytes = self.storage.index_bytes;
        budget.index_scratch.headroom_bytes = self.storage.headroom_bytes;
        let proof = retry_after_space_reclaim(
            || {
                verify_takeover_head(
                    &drive,
                    &label,
                    CommittedIndexConstruct {
                        volume_uuid: head.index.volume_uuid,
                        generation: head.index.generation,
                        location: head.index.location,
                        sha256: head.index.sha256,
                        incremental: head.index.incremental,
                    },
                    &budget,
                    records,
                )
            },
            reclaim,
        )?;
        let label = if prior_label.is_some() {
            // The source group already has a bracketed label from its first
            // endpoint. Finish DP and IP reads before rereading it on P0.
            let current = read_label_only(self.device)?;
            if current.volume_uuid != label.volume_uuid {
                return Err(TapeError::Catalog(
                    "FDB 读取介质标签与文件副本不一致".into(),
                ));
            }
            if current.to_xml()? != label.to_xml()? {
                return Err(TapeError::Catalog("回收组首尾实际源卷标签不同".into()));
            }
            current
        } else {
            label
        };
        self.catalog
            .verify_active_index_predecessors_with_fence(
                self.serial,
                self.route,
                authority.catalog_fence(self),
                head.index,
                &proof
                    .predecessors
                    .iter()
                    .copied()
                    .map(ActiveIndexIdentity::from)
                    .collect::<Vec<_>>(),
            )
            .await
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        self.check_readable_for(authority).await?;
        Ok((label, head, proof))
    }

    /// Read through the FDB layout or freshly capture its original source.
    /// The compatibility cache argument is never used to serve metadata.
    pub async fn read_with_cache(
        &self,
        path: &[u8],
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<Option<ActiveMediaRead>> {
        self.read_with_cache_scoped(path, None, cache_dir, spool_dir)
            .await
    }

    pub(crate) async fn read_with_cache_scoped(
        &self,
        path: &[u8],
        pool: Option<Uuid>,
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<Option<ActiveMediaRead>> {
        self.read_target_with_cache(ReadTarget::Published(path), pool, cache_dir, spool_dir)
            .await
    }

    async fn read_loaded_drive(
        &self,
        owner: &DriveReadOwner,
        path: &[u8],
        pool: Uuid,
        spool_dir: &Path,
        object: Option<(Uuid, u64)>,
    ) -> Result<Option<ActiveMediaRead>> {
        self.read_scoped(
            ReadTarget::LoadedDrive(path, owner, object),
            Some(pool),
            spool_dir,
            spool_dir,
            None,
        )
        .await
    }

    pub(crate) async fn read_loaded_replica(
        &self,
        owner: &DriveReadOwner,
        selection: &ReplicaRead,
        spool_dir: &Path,
    ) -> Result<Option<File>> {
        self.read_scoped(
            ReadTarget::Replica(selection, Some(owner)),
            Some(selection.pool),
            spool_dir,
            spool_dir,
            None,
        )
        .await
        .map(|read| read.map(|value| value.file))
    }

    pub(crate) async fn verify_loaded_drive(
        &self,
        owner: &DriveReadOwner,
        barcode: &str,
        label: &LtfsLabel,
        spool_dir: &Path,
        recovery: DriveMoveRecovery,
        records: Option<&crate::ltfs::recovery::TakeoverRecords>,
    ) -> Result<(ActiveIndexIdentity, VerifiedMediaBounds)> {
        let authority = match recovery {
            DriveMoveRecovery::RejectedUnload(volume) if volume == owner.volume => {
                ReadAuthority::RejectedUnload(owner)
            }
            DriveMoveRecovery::Normal => ReadAuthority::LoadedDrive(owner),
            _ => return Err(TapeError::Catalog("驱动器恢复检查点与已装卷不符".into())),
        };
        self.verify_media_head_with_prior_label(
            barcode,
            owner.volume,
            spool_dir,
            authority,
            || Ok(false),
            Some(label),
            records,
        )
        .await
        .map(|(_, head, proof)| (head.index, proof))
    }

    pub(crate) async fn check_recalled_volume(
        &self,
        owner: &DriveReadOwner,
        barcode: &str,
        label: &LtfsLabel,
    ) -> Result<()> {
        let authority = ReadAuthority::RecalledDrive(owner);
        self.catalog_read_head(barcode, owner.volume, authority, label)
            .await?;
        Ok(())
    }

    async fn catalog_read_head(
        &self,
        barcode: &str,
        volume: Uuid,
        authority: ReadAuthority<'_>,
        label: &LtfsLabel,
    ) -> Result<ActiveLoadedVolumeHead> {
        self.check_readable_for(authority).await?;
        let head = self
            .catalog
            .active_loaded_volume_head_with_fence(
                self.serial,
                barcode,
                self.route,
                authority.catalog_fence(self),
            )
            .await
            .map_err(|error| TapeError::Catalog(error.to_string()))?
            .ok_or_else(|| TapeError::Catalog("FDB 读取卷未绑定当前带库".into()))?;
        if label.volume_uuid != volume || head.volume_id != volume {
            return Err(TapeError::ReadIntegrity("实际 LTFS 卷身份与 FDB 不符"));
        }
        if !head.online || head.blacklisted {
            return Err(TapeError::MediaUnavailable {
                barcode: barcode.into(),
            });
        }
        Ok(head)
    }

    async fn prepare_catalog_body_plan(
        &self,
        authority: ReadAuthority<'_>,
        source: &ActiveReadSource,
        label: &LtfsLabel,
        spool_dir: &Path,
        reclaim: impl FnOnce() -> Result<bool>,
    ) -> Result<VerifiedPhysicalPlan> {
        let binding = source
            .layout_binding()
            .filter(|_| !source.needs_marker_upgrade())
            .ok_or(TapeError::ReadIntegrity("副本缺少已发布的 FDB 正文布局"))?;
        self.catalog
            .require_copy_not_quarantined(binding)
            .await
            .map_err(|error| {
                if matches!(
                    error.domain(),
                    crate::managed_catalog::CatalogError::MediaUnavailable
                ) {
                    TapeError::ReadIntegrity("原副本已隔离，需通过维护恢复")
                } else {
                    TapeError::Catalog(format!("核对副本隔离状态失败: {error}"))
                }
            })?;
        if source.copy().content_digest == ContentDigest::Unknown {
            return Err(TapeError::ReadIntegrity("副本缺少已发布的 FDB 正文摘要"));
        }
        let budget = ReadStorageBudget {
            download_bytes: self.storage.index_bytes,
            ..self.storage
        };
        let plan = if let Some(plan) = source
            .prepare_inline_body_plan(self.catalog, budget.index_bytes)
            .await?
        {
            plan
        } else {
            let temporary = retry_after_space_reclaim(
                || download_file(spool_dir, binding.encoded_bytes(), budget),
                reclaim,
            )?;
            source
                .prepare_body_plan(self.catalog, temporary, budget.index_bytes)
                .await?
        };
        if plan.volume() != label.volume_uuid
            || plan.uid() != source.copy().ltfs_file_uid
            || plan.length() != source.copy().size
            || plan.block_size() != label.blocksize
            || plan.partitions() != [label.index_partition, label.data_partition]
        {
            return Err(self
                .reject_read_integrity(authority, source, "FDB 正文布局与实际介质或副本不一致")
                .await);
        }
        Ok(plan)
    }

    async fn reject_read_integrity(
        &self,
        authority: ReadAuthority<'_>,
        source: &ActiveReadSource,
        reason: &'static str,
    ) -> TapeError {
        if let ReadAuthority::LoadedDrive(owner) = authority {
            let outcome = async {
                self.check_device_owner()?;
                self.catalog
                    .quarantine_read_copy(self.route, owner, source)
                    .await
                    .map_err(|error| TapeError::Catalog(error.to_string()))
            }
            .await;
            if let Err(error) = outcome {
                log::warn!(
                    "副本 {} 正文不符，隔离未确认: {reason}: {error}",
                    source.metadata().head.copy_id
                );
                return TapeError::ReadIntegrity("副本正文校验失败，持久隔离未确认");
            }
        }
        TapeError::ReadIntegrity(reason)
    }

    pub(crate) async fn read_replica(
        &self,
        selection: &ReplicaRead,
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<Option<ActiveMediaRead>> {
        self.read_target_with_cache(
            ReadTarget::Replica(selection, None),
            Some(selection.pool),
            cache_dir,
            spool_dir,
        )
        .await
    }

    pub async fn read_reclaim_with_cache(
        &self,
        reservation: &ReclaimReservation,
        request: &ActiveFileRequest,
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<Option<ActiveMediaRead>> {
        let _activity = self.permission.begin_device_activity(self.key.round())?;
        let checked = crate::daemon::executor::operation_guard::Guard::new(self.device, || {
            futures_executor::block_on(self.check_readable_for(ReadAuthority::Reclaim(
                reservation,
                reservation.spec().volume(),
            )))
        });
        let reader = ActiveMediaReader {
            device: &checked,
            ..*self
        };
        let result = reader
            .read_target_with_cache(
                ReadTarget::Reclaim(reservation, request),
                request.pool_id,
                cache_dir,
                spool_dir,
            )
            .await?;
        checked.verify_proof()?;
        Ok(result)
    }

    async fn read_target_with_cache(
        &self,
        target: ReadTarget<'_>,
        pool: Option<Uuid>,
        cache_dir: &Path,
        spool_dir: &Path,
    ) -> Result<Option<ActiveMediaRead>> {
        // The cache directory is retained in the public API for compatible
        // storage reclamation, never as a source of managed business metadata.
        self.read_scoped(target, pool, cache_dir, spool_dir, Some(cache_dir))
            .await
    }

    /// Read one published file into an unlinked 0600 temporary file. No bytes
    /// escape before checksum and final route/epoch/copy/head checks pass.
    /// A missing layout requires fresh verification of the original source.
    pub async fn read(
        &self,
        path: &[u8],
        cache_path: &Path,
        spool_dir: &Path,
    ) -> Result<Option<ActiveMediaRead>> {
        self.read_scoped(
            ReadTarget::Published(path),
            None,
            cache_path,
            spool_dir,
            None,
        )
        .await
    }

    async fn read_scoped(
        &self,
        target: ReadTarget<'_>,
        pool: Option<Uuid>,
        _cache_path: &Path,
        spool_dir: &Path,
        managed_cache: Option<&Path>,
    ) -> Result<Option<ActiveMediaRead>> {
        if !matches!(target, ReadTarget::Published(_)) {
            self.check_device_owner()?;
        }
        // Drive owners can verify the recorded index and read its extents, but
        // cannot materialize or backfill a layout under the whole-library fence.
        let drive_scoped = self.reclaim.is_some()
            || matches!(
                target,
                ReadTarget::LoadedDrive(..) | ReadTarget::Replica(_, Some(_))
            );
        let Some(mut source) = target.resolve(self).await? else {
            return Ok(None);
        };
        if !drive_scoped
            && (source.layout_binding().is_none() || source.needs_marker_upgrade())
            && !source.has_existing_snapshot()
        {
            self.catalog
                .materialize_legacy_layout_source(
                    self.serial,
                    self.route,
                    self.key.round(),
                    &source,
                )
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            let refreshed = target
                .resolve(self)
                .await?
                .ok_or_else(|| TapeError::Catalog("原读取副本在归并后消失".into()))?;
            if !source.same_selection(&refreshed) || !refreshed.has_existing_snapshot() {
                return Err(TapeError::Catalog(
                    "原读取副本在归并期间改变或缺少真实 R".into(),
                ));
            }
            source = refreshed;
        }
        let metadata = source.metadata();
        require_pool(pool, metadata.placement.pool_id)?;
        let authority = target.authority(metadata.copy.volume_id);
        let reclaim = || match managed_cache {
            Some(directory) => reclaim_cache_space(directory, self.storage),
            None => Ok(false),
        };
        let file = retry_after_space_reclaim(
            || download_file(spool_dir, metadata.copy.size, self.storage),
            reclaim,
        )?;
        let catalog_only = self.reclaim.is_none()
            && matches!(
                target,
                ReadTarget::LoadedDrive(..) | ReadTarget::Replica(_, Some(_))
            );
        let (label, head) = if catalog_only {
            self.check_readable_for(authority).await?;
            let label = read_label_only(self.device)?;
            let head = self
                .catalog_read_head(
                    &metadata.placement.barcode,
                    source.source.volume_uuid,
                    authority,
                    &label,
                )
                .await?;
            if head.pool_id != metadata.placement.pool_id
                || head.index.generation < source.source.generation
                || (head.index.generation == source.source.generation
                    && head.index != source.source)
            {
                return Err(TapeError::ReadIntegrity("读取来源与 FDB 当前卷头不一致"));
            }
            (label, head)
        } else {
            let (label, head, _) = self
                .verify_media_head(
                    &metadata.placement.barcode,
                    source.source.volume_uuid,
                    spool_dir,
                    authority,
                    reclaim,
                )
                .await?;
            (label, head)
        };

        let mut captured_plan = None;
        if !catalog_only && (source.layout_binding().is_none() || source.needs_marker_upgrade()) {
            let mut budget = RecoveryBudget::default();
            budget.index_scratch.directory = spool_dir.to_path_buf();
            budget.index_scratch.max_bytes = self.storage.index_bytes;
            budget.index_scratch.headroom_bytes = self.storage.headroom_bytes;
            let captured = if let Some(identity) = &source.baseline {
                capture_recorded_index_source(
                    &TapeDrive::new(self.device),
                    &label,
                    identity,
                    &budget,
                )?
            } else {
                capture_recorded_construct_source(
                    &TapeDrive::new(self.device),
                    &label,
                    CommittedIndexConstruct {
                        volume_uuid: source.source.volume_uuid,
                        generation: source.source.generation,
                        location: source.source.location,
                        sha256: source.source.sha256,
                        incremental: source.source.incremental,
                    },
                    &budget,
                )?
            };
            if drive_scoped {
                self.check_readable_for(authority).await?;
                captured_plan = Some(VerifiedPhysicalPlan::from_recorded_capture(
                    &source,
                    &captured,
                    &label,
                    spool_dir,
                    self.storage,
                )?);
            } else {
                self.check_device_owner()?;
                let proof = if source.is_retained() {
                    VerifiedExistingCopyLayout::from_retained_captured(&source, &captured, &label)
                } else {
                    VerifiedExistingCopyLayout::from_captured(&source, &captured, &label)
                }
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
                let attached = self
                    .catalog
                    .backfill_existing_body_layout(
                        self.serial,
                        self.route,
                        self.key.round(),
                        &proof,
                    )
                    .await
                    .map_err(|e| TapeError::Catalog(e.to_string()))?;
                self.check_device_owner()?;
                let refreshed = target
                    .resolve(self)
                    .await?
                    .ok_or_else(|| TapeError::Catalog("回填后原读取副本消失".into()))?;
                if !source.same_selection(&refreshed)
                    || refreshed.layout_binding() != Some(&attached)
                {
                    return Err(TapeError::Catalog("回填后原读取副本或绑定改变".into()));
                }
                source = refreshed;
            }
        }
        let physical = if catalog_only {
            self.prepare_catalog_body_plan(authority, &source, &label, spool_dir, reclaim)
                .await?
        } else {
            match captured_plan {
                Some(plan) => plan,
                None => {
                    let binding = source
                        .layout_binding()
                        .ok_or_else(|| TapeError::Catalog("原副本缺少完整 FDB 正文布局".into()))?;
                    let temporary = retry_after_space_reclaim(
                        || {
                            download_file(
                                spool_dir,
                                binding.encoded_bytes(),
                                ReadStorageBudget {
                                    download_bytes: self.storage.index_bytes,
                                    ..self.storage
                                },
                            )
                        },
                        reclaim,
                    )?;
                    source
                        .prepare_body_plan(self.catalog, temporary, self.storage.index_bytes)
                        .await?
                }
            }
        };
        if physical.volume() != source.source.volume_uuid
            || physical.uid() != metadata.copy.ltfs_file_uid
            || physical.length() != metadata.copy.size
            || physical.block_size() != label.blocksize
            || physical.partitions() != [label.index_partition, label.data_partition]
        {
            return Err(TapeError::Catalog("正文布局与实际介质或副本不一致".into()));
        }
        if !catalog_only
            && let Some(identity) = source.baseline.as_ref().filter(|identity| {
                identity.head().incremental
                    || ActiveIndexIdentity::from(identity.head()) != head.index
            })
        {
            crate::ltfs::recovery::verify_recorded_source_constructs(
                &TapeDrive::new(self.device),
                &label,
                identity,
                &RecoveryBudget::default(),
            )?;
            self.check_device_owner()?;
        }

        let mut writer = DigestingFile {
            file,
            remaining: metadata.copy.size,
            digest: match metadata.copy.content_digest {
                ContentDigest::Unknown => ReadDigest::Unknown,
                ContentDigest::Md5(_) => ReadDigest::Md5(Md5::new()),
                ContentDigest::Sha256(_) => ReadDigest::Sha256(Sha256::new()),
            },
            range_checksums: None,
            timing: None,
        };
        let lease = if let (true, ReadAuthority::LoadedDrive(owner), Some(binding)) =
            (catalog_only, authority, source.layout_binding())
        {
            Some(self.start_loaded_read_lease(owner, binding, None)?)
        } else {
            None
        };
        let reservation = crate::scsi::reservation::ReadHolderCheck::default();
        let checked = crate::daemon::executor::operation_guard::Guard::new(self.device, || {
            let Some(lease) = &lease else {
                return futures_executor::block_on(self.check_readable_for(authority));
            };
            let check_local = || {
                lease.check()?;
                self.check_device_permission()
            };
            reservation.verify(self.device, self.key, check_local)?;
            check_local()
        });
        let device = if catalog_only { &checked } else { self.device };
        read_extent_plan_to_writer(
            device,
            &label,
            physical.path(),
            physical.length(),
            physical.extents(),
            &mut writer,
        )?;
        if writer.remaining != 0 {
            return Err(read_integrity(target, "FDB 文件读取长度不足"));
        }
        let actual = match writer.digest {
            ReadDigest::Unknown => ContentDigest::Unknown,
            ReadDigest::Md5(hash) => ContentDigest::Md5(hash.finalize().into()),
            ReadDigest::Sha256(hash) => ContentDigest::Sha256(hash.finalize().into()),
        };
        if actual != metadata.copy.content_digest {
            if catalog_only {
                return Err(self
                    .reject_read_integrity(authority, &source, "FDB 文件读取摘要不符")
                    .await);
            }
            return Err(read_integrity(target, "FDB 文件读取摘要不符"));
        }
        self.check_device_owner()?;
        let final_source = target.resolve(self).await?;
        let final_head = self
            .catalog
            .active_loaded_volume_head_with_fence(
                self.serial,
                &metadata.placement.barcode,
                self.route,
                authority.catalog_fence(self),
            )
            .await
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        if final_source.as_ref() != Some(&source) || final_head != Some(head) {
            return Err(TapeError::Catalog("FDB 文件或卷头在读取期间改变".into()));
        }
        if let ReadTarget::Replica(selection, _) = target {
            writer.file.rewind()?;
            let mut hash = Sha256::new();
            let length = std::io::copy(&mut writer.file, &mut hash)?;
            if length != selection.size || <[u8; 32]>::from(hash.finalize()) != selection.digest {
                return Err(self
                    .reject_read_integrity(authority, &source, "多副本文件正文摘要或长度不匹配")
                    .await);
            }
        }
        self.check_readable_for(authority).await?;
        if let Some(lease) = &lease {
            checked.verify_proof()?;
            lease.check()?;
        }
        writer.file.rewind()?;
        Ok(Some(ActiveMediaRead {
            metadata,
            physical,
            verified_head: head.index,
            file: writer.file,
        }))
    }
}

fn read_integrity(target: ReadTarget<'_>, reason: &'static str) -> TapeError {
    if matches!(
        target,
        ReadTarget::Replica(..) | ReadTarget::LoadedDrive(..)
    ) {
        TapeError::ReadIntegrity(reason)
    } else {
        TapeError::Catalog(reason.into())
    }
}

fn require_pool(expected: Option<Uuid>, actual: Uuid) -> Result<()> {
    if expected.is_some_and(|expected| expected != actual) {
        return Err(TapeError::Refused {
            reason: "FDB 文件不属于请求的池".into(),
        });
    }
    Ok(())
}

enum ReadDigest {
    Unknown,
    Md5(Md5),
    Sha256(Sha256),
}

struct DigestingFile {
    file: File,
    remaining: u64,
    digest: ReadDigest,
    range_checksums: Option<crate::managed_catalog::RangeChecksumBuilder>,
    timing: Option<BodyWriteTiming>,
}

#[derive(Default)]
struct BodyWriteTiming {
    spool: Duration,
    digest: Duration,
}

impl Write for DigestingFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "读取内容超过预留长度",
            ));
        }
        let spool_start = self.timing.as_ref().map(|_| Instant::now());
        let count = self.file.write(bytes)?;
        let digest_start = self.timing.as_ref().map(|_| Instant::now());
        self.remaining -= count as u64;
        if self
            .range_checksums
            .as_mut()
            .is_some_and(|builder| !builder.record(&bytes[..count]))
        {
            self.range_checksums = None;
        }
        match &mut self.digest {
            ReadDigest::Unknown => {}
            ReadDigest::Md5(hash) => hash.update(&bytes[..count]),
            ReadDigest::Sha256(hash) => hash.update(&bytes[..count]),
        }
        if let (Some(timing), Some(spool_start), Some(digest_start)) =
            (&mut self.timing, spool_start, digest_start)
        {
            timing.spool += digest_start - spool_start;
            timing.digest += digest_start.elapsed();
        }
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}
