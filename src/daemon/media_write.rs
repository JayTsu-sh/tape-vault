//! Owner-fenced LTFS S4 path for an Active FDB file batch.
//!
//! This consumes the mounted volume on every error. In particular, a failed
//! FDB operation after appending data must never leave a dirty volume in a
//! caller that might later call `sync_batch` or `unmount`. The next owner must
//! inspect the medium and FDB reservation/batch records before proceeding.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::BufReader;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::daemon::permission::{Permission, Phase};
use crate::error::{Result, TapeError};
use crate::ltfs::index::{DirectoryNode, IndexEntry, LtfsIndex};
use crate::ltfs::recovery::TailKind;
use crate::ltfs::volume::{
    CommittedIndexConstruct, FileMetadata, LtfsVolume, TailPolicy, XATTR_EMPTY_RECOVERY,
    empty_recovery_marker,
};
use crate::managed_catalog::{
    ActiveBatchOutcome, ActiveBatchPhase, ActiveCompactionOutcome, ActiveFileIntent,
    ActiveFinalizationOutcome, ActiveIndexIdentity, ActiveIndexOutcome, ActiveLibraryRoute,
    ActiveMaterializationOutcome, ActiveOwnerOutcome, ActivePreparationOutcome,
    ActivePublicationOutcome, ActiveRecoveryOutcome, BodyAppendAdmission, CommitReceipt,
    CommittedLayoutSource, ContentDigest, ManagedCatalog, PreparedActiveFile, PublishOutcome,
    ResolvedPath, UploadChunkDigests, pool_catalog_path, prepare_active_file,
    prepare_committed_active_file,
};
use crate::scsi::reservation::ReservationKey;

mod reclaim_batch_media;
mod upload_prefetch;
pub(in crate::daemon) use reclaim_batch_media::{
    ReclaimCheckpointSession, commit_reclaim_media_checkpoint,
};

mod reclaim_attempt_media;
pub(in crate::daemon) use reclaim_attempt_media::{
    CapturedAttemptEvidence, probe_original_attempt,
};

mod reclaim_original_checkpoint;
pub(in crate::daemon) use reclaim_original_checkpoint::{
    publish_original_reclaim_checkpoint, resume_original_reclaim_checkpoint,
};

#[cfg(feature = "hardware-fault-tests")]
mod s4_gate;

#[derive(Debug)]
pub struct ActiveMediaUpload {
    pub intent: ActiveFileIntent,
    pub source: UploadSource,
}

#[derive(Debug, Clone)]
pub enum UploadSource {
    Spool(PathBuf),
    Direct(crate::daemon::executor::write_queue::DirectBody),
}

impl From<PathBuf> for UploadSource {
    fn from(path: PathBuf) -> Self {
        Self::Spool(path)
    }
}

fn write_batch_cap_mib() -> usize {
    match std::env::var("TAPE_RS_WRITE_BATCH_MIB").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        Ok("4") => 4,
        _ => 8,
    }
}

pub(in crate::daemon) fn direct_transfer_bytes(length: u64) -> usize {
    use crate::tape::commands::BATCH_RECORD_BYTES;
    let fixed = crate::ltfs::volume::managed_write_batch_bytes(
        BATCH_RECORD_BYTES as u32,
        length,
        write_batch_cap_mib(),
    );
    upload_prefetch::batch_bytes(BATCH_RECORD_BYTES, length, fixed)
}

impl UploadSource {
    fn direct(&self) -> Option<&crate::daemon::executor::write_queue::DirectBody> {
        match self {
            Self::Spool(_) => None,
            Self::Direct(body) => Some(body),
        }
    }

    pub(in crate::daemon) fn is_direct(&self) -> bool {
        self.direct().is_some()
    }

    // Reclaim only accepts rewindable local input.
    fn open_spool(&self) -> std::io::Result<File> {
        match self {
            Self::Spool(path) => File::open(path),
            Self::Direct(_) => Err(std::io::Error::other("直接上传不能进入回收路径")),
        }
    }

    fn require_live(&self) -> std::io::Result<()> {
        match self {
            Self::Spool(_) => Ok(()),
            Self::Direct(body) => body.require_live(),
        }
    }

    fn open_body(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        match self {
            Self::Spool(path) => Ok(Box::new(BufReader::new(File::open(path)?))),
            Self::Direct(body) => body.open(),
        }
    }
}

pub struct ActiveMediaRecovered<'a> {
    volume: LtfsVolume<'a>,
    index: ActiveIndexIdentity,
}

impl<'a> ActiveMediaRecovered<'a> {
    pub fn into_volume(self) -> LtfsVolume<'a> {
        self.volume
    }
    pub fn volume(&self) -> &LtfsVolume<'a> {
        &self.volume
    }

    pub fn index(&self) -> ActiveIndexIdentity {
        self.index
    }
}

/// Reconcile an interrupted, unsealed write after the new owner fenced the
/// drive and mounted the same medium with a PR guard. A clean unchanged mount
/// cancels Q/I and clears the gate; a persisted T1/T2 tail is discarded into
/// a no-file S4 generation. A failed close-tail is indeterminate and leaves
/// the FDB gate durable for the next owner to retry.
pub async fn recover_active_media_tail<'a>(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    serial: &str,
    owner_epoch: u64,
) -> Result<ActiveMediaRecovered<'a>> {
    let mounted = ActiveIndexIdentity::from(volume.verified_recovery_index_construct()?);
    let observed = catalog
        .observed_active_volume_index(serial, mounted.volume_uuid)
        .await
        .map_err(|error| catalog_error("恢复前核对 FDB 索引", error))?;
    let tail = volume.recovery().dp.tail;
    let route = catalog
        .active_library_route(serial)
        .await
        .map_err(|error| catalog_error("恢复前查询活动路由", error))?
        .ok_or_else(|| TapeError::NotReady("活动带库不存在".into()))?;
    if !catalog
        .verify_acquired_drive_volume(
            serial,
            route,
            owner_epoch,
            mounted,
            tail == TailKind::Complete,
        )
        .await
        .map_err(|error| catalog_error("核对重新加载卷", error))?
    {
        return Err(TapeError::MediaImportRequired {
            volume: mounted.volume_uuid,
            observed_generation: observed.generation,
            media_generation: mounted.generation,
        });
    }
    let already_closed = Some(mounted.generation) == observed.generation.checked_add(1)
        && tail == TailKind::Complete
        && volume.root_xattr(XATTR_EMPTY_RECOVERY)
            == Some(
                empty_recovery_marker(crate::ltfs::volume::CommittedIndexConstruct {
                    volume_uuid: observed.volume_uuid,
                    generation: observed.generation,
                    location: observed.location,
                    sha256: observed.sha256,
                    incremental: observed.incremental,
                })
                .as_str(),
            );
    if !(mounted == observed
        && matches!(
            tail,
            TailKind::Complete | TailKind::UnindexedData | TailKind::TruncatedIndex
        ))
        && !already_closed
    {
        return Err(TapeError::Catalog(
            "FDB 恢复时介质与已观察索引不符或存在未知 S4".into(),
        ));
    }
    if !already_closed && matches!(tail, TailKind::UnindexedData | TailKind::TruncatedIndex) {
        require_media_io(catalog, serial, route, owner_epoch, mounted.volume_uuid).await?;
    }
    expect_outcome(
        "冻结卷预约",
        catalog
            .begin_active_volume_recovery(serial, owner_epoch, observed)
            .await
            .map_err(|error| catalog_error("冻结卷预约", error))?,
        &[
            ActiveRecoveryOutcome::Begun,
            ActiveRecoveryOutcome::AlreadyBegun,
        ],
    )?;
    let recovered = if already_closed {
        Some(mounted)
    } else if matches!(tail, TailKind::UnindexedData | TailKind::TruncatedIndex) {
        let report = volume.close_tail(TailPolicy::Discard)?;
        if report.salvaged.is_some() {
            return Err(TapeError::Catalog("空收尾意外恢复出文件".into()));
        }
        let current = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
        if Some(current.generation) != observed.generation.checked_add(1)
            || volume.root_xattr(XATTR_EMPTY_RECOVERY)
                != Some(
                    empty_recovery_marker(crate::ltfs::volume::CommittedIndexConstruct {
                        volume_uuid: observed.volume_uuid,
                        generation: observed.generation,
                        location: observed.location,
                        sha256: observed.sha256,
                        incremental: observed.incremental,
                    })
                    .as_str(),
                )
        {
            return Err(TapeError::Catalog("空收尾介质证明不一致".into()));
        }
        Some(current)
    } else {
        None
    };

    if let Some(batch) = catalog
        .active_batch_status(serial, observed.volume_uuid, observed.generation + 1)
        .await
        .map_err(|error| catalog_error("核对未封存批次", error))?
    {
        if batch.completed || batch.phase == ActiveBatchPhase::Sealed {
            return Err(TapeError::Catalog("收尾遇到已封存批次".into()));
        }
        expect_outcome(
            "中止未封存批次",
            catalog
                .abort_open_active_batch(
                    serial,
                    observed.volume_uuid,
                    observed.generation + 1,
                    batch.batch_id,
                    owner_epoch,
                )
                .await
                .map_err(|error| catalog_error("中止未封存批次", error))?,
            &[
                ActiveBatchOutcome::Aborted,
                ActiveBatchOutcome::AlreadyAborted,
            ],
        )?;
    }

    loop {
        let page = catalog
            .pending_active_volume_reservations(
                serial,
                observed.volume_uuid,
                observed
                    .generation
                    .checked_add(1)
                    .ok_or_else(|| TapeError::Catalog("卷代数溢出".into()))?,
                None,
                100,
            )
            .await
            .map_err(|error| catalog_error("列举卷预约", error))?;
        if page.items.is_empty() {
            break;
        }
        for mut intent in page.items {
            intent.owner_epoch = owner_epoch;
            expect_outcome(
                "取消未封存预约",
                catalog
                    .cancel_recovering_active_file(&intent)
                    .await
                    .map_err(|error| catalog_error("取消未封存预约", error))?,
                &[
                    PublishOutcome::RequestCancelled,
                    PublishOutcome::AttemptDiscarded,
                ],
            )?;
        }
    }
    loop {
        let page = catalog
            .pending_active_volume_upgrades(
                serial,
                observed.volume_uuid,
                observed
                    .generation
                    .checked_add(1)
                    .ok_or_else(|| TapeError::Catalog("卷代数溢出".into()))?,
                None,
                100,
            )
            .await
            .map_err(|error| catalog_error("列举升级收据", error))?;
        if page.items.is_empty() {
            break;
        }
        for mut intent in page.items {
            intent.owner_epoch = owner_epoch;
            expect_outcome(
                "取消未封存升级收据",
                catalog
                    .cancel_recovering_active_file(&intent)
                    .await
                    .map_err(|error| catalog_error("取消未封存升级收据", error))?,
                &[
                    PublishOutcome::RequestCancelled,
                    PublishOutcome::AttemptDiscarded,
                ],
            )?;
        }
    }
    if ActiveIndexIdentity::from(volume.verified_committed_index_construct()?)
        != recovered.unwrap_or(observed)
    {
        return Err(TapeError::Catalog(
            "空收尾登记前介质索引或设备预留已改变".into(),
        ));
    }
    expect_outcome(
        "完成空收尾",
        catalog
            .finish_active_volume_recovery(serial, owner_epoch, observed, recovered)
            .await
            .map_err(|error| catalog_error("完成空收尾", error))?,
        if recovered.is_some() {
            &[
                ActiveRecoveryOutcome::Recorded,
                ActiveRecoveryOutcome::AlreadyRecorded,
            ]
        } else {
            &[ActiveRecoveryOutcome::Cleared]
        },
    )?;
    Ok(ActiveMediaRecovered {
        volume,
        index: recovered.unwrap_or(observed),
    })
}

// Keep recovery-future construction outside reconcile's poll frame. Its
// mutually exclusive branches must not retain large constructor temporaries
// while the selected branch polls the catalog recovery chain.
#[inline(never)]
fn recover_tail_phase<'a: 'b, 'b>(
    catalog: &'b ManagedCatalog,
    volume: LtfsVolume<'a>,
    serial: &'b str,
    owner_epoch: u64,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ActiveMediaRecovered<'a>>> + 'b>> {
    Box::pin(recover_active_media_tail(
        catalog,
        volume,
        serial,
        owner_epoch,
    ))
}

#[inline(never)]
fn recover_sealed_phase<'a: 'b, 'b>(
    catalog: &'b ManagedCatalog,
    volume: LtfsVolume<'a>,
    serial: &'b str,
    owner_epoch: u64,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ActiveMediaRecovered<'a>>> + 'b>> {
    Box::pin(async move {
        let committed =
            recover_sealed_active_media_batch(catalog, volume, serial, owner_epoch).await?;
        let committed = publish_active_media_batch(catalog, committed).await?;
        Ok(ActiveMediaRecovered {
            index: committed.current,
            volume: committed.volume,
        })
    })
}

#[cfg(feature = "fdb")]
pub(crate) enum WriterBodyRecovery {
    Ordinary,
    Deferred(ActiveFileIntent),
    Shared(ActiveIndexIdentity),
}

#[cfg(feature = "fdb")]
pub(crate) async fn discover_writer_body_recovery(
    catalog: &ManagedCatalog,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume: Uuid,
    key: ReservationKey,
) -> Result<WriterBodyRecovery> {
    if let Some(index) = catalog
        .pending_confirmed_shared_recovery(serial, route, epoch, volume, key)
        .await
        .map_err(|error| catalog_error("接任读取原共享预约", error))?
    {
        return Ok(WriterBodyRecovery::Shared(index));
    }
    Ok(
        match catalog
            .pending_deferred_body(serial, route, epoch, volume, key)
            .await
            .map_err(|error| catalog_error("接任读取原正文预约", error))?
        {
            Some(intent) => WriterBodyRecovery::Deferred(intent),
            None => WriterBodyRecovery::Ordinary,
        },
    )
}

/// Shared takeover has a single read-only destination. Never let an unknown
/// SRR1 or inconsistent mount fall through to tail repair or node mutation.
#[cfg(feature = "fdb")]
pub(crate) async fn recover_confirmed_shared_writer<'a>(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    expected: ActiveIndexIdentity,
) -> Result<ActiveMediaRecovered<'a>> {
    if ActiveIndexIdentity::from(volume.verified_committed_index_construct()?) != expected
        || volume.recovery().dp.tail != TailKind::Complete
    {
        return Err(TapeError::ReadIntegrity("共享接管介质未确认原 S4"));
    }
    if !catalog
        .verify_acquired_drive_volume(serial, route, epoch, expected, true)
        .await
        .map_err(|error| catalog_error("接任核对重新加载共享卷", error))?
    {
        return Err(TapeError::ReadIntegrity("共享接管重新加载卷尚未核验"));
    }
    recover_sealed_phase(catalog, volume, serial, epoch).await
}

/// The takeover decision for one PR-fenced mounted volume. Select the
/// recovery path from the physical DP generation and FDB observation, never
/// from an in-memory task status. Every branch consumes the volume; failure
/// leaves no caller with a mutable session that could append or checkpoint.
pub fn reconcile_active_media_on_takeover<'a: 'b, 'b>(
    catalog: &'b ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    serial: &'b str,
    owner_epoch: u64,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ActiveMediaRecovered<'a>>> + 'b>> {
    Box::pin(async move {
        let current = ActiveIndexIdentity::from(volume.verified_recovery_index_construct()?);
        let observed = catalog
            .observed_active_volume_index(serial, current.volume_uuid)
            .await
            .map_err(|error| catalog_error("接任核对已观察索引", error))?;
        let route = catalog
            .active_library_route(serial)
            .await
            .map_err(|error| catalog_error("接任查询活动路由", error))?
            .ok_or_else(|| TapeError::NotReady("活动带库不存在".into()))?;
        if !catalog
            .verify_acquired_drive_volume(
                serial,
                route,
                owner_epoch,
                current,
                volume.recovery().dp.tail == TailKind::Complete,
            )
            .await
            .map_err(|error| catalog_error("接任核对重新加载卷", error))?
        {
            return Err(TapeError::MediaImportRequired {
                volume: current.volume_uuid,
                observed_generation: observed.generation,
                media_generation: current.generation,
            });
        }
        // An explicit import must remain possible when an external clean Full
        // replaced the observed head. Do not cancel or bypass any owned work.
        let expected_empty_close = observed.generation.checked_add(1) == Some(current.generation)
            && volume.root_xattr(XATTR_EMPTY_RECOVERY)
                == Some(
                    empty_recovery_marker(crate::ltfs::volume::CommittedIndexConstruct {
                        volume_uuid: observed.volume_uuid,
                        generation: observed.generation,
                        location: observed.location,
                        sha256: observed.sha256,
                        incremental: observed.incremental,
                    })
                    .as_str(),
                );
        if current != observed
            && !current.incremental
            && volume.recovery().dp.tail == TailKind::Complete
            && !expected_empty_close
            && catalog
                .may_defer_unobserved_media(serial, owner_epoch, observed, current)
                .await
                .map_err(|error| catalog_error("核对待导入介质占用", error))?
        {
            return Err(TapeError::MediaImportRequired {
                volume: current.volume_uuid,
                observed_generation: observed.generation,
                media_generation: current.generation,
            });
        }
        let status = catalog
            .active_batch_status(serial, current.volume_uuid, current.generation)
            .await
            .map_err(|error| catalog_error("接任核对物理批次", error))?;
        if current == observed {
            if let Some(batch) = status {
                if batch.completed {
                    return recover_tail_phase(catalog, volume, serial, owner_epoch).await;
                }
                if batch.phase == ActiveBatchPhase::Sealed {
                    if volume.recovery().dp.tail != TailKind::Complete {
                        return Err(TapeError::Catalog("已观察批次的介质尾部不完整".into()));
                    }
                    return resume_observed_active_media_batch(
                        catalog,
                        volume,
                        serial,
                        owner_epoch,
                    )
                    .await;
                }
                return Err(TapeError::Catalog("已观察代数存在未封存批次".into()));
            }
            return recover_tail_phase(catalog, volume, serial, owner_epoch).await;
        }
        if observed.generation.checked_add(1) != Some(current.generation) {
            return Err(TapeError::Catalog("接任介质代数与 FDB 观察不连续".into()));
        }
        if let Some(batch) = status
            && batch.phase == ActiveBatchPhase::Sealed
        {
            if volume.recovery().dp.tail != TailKind::Complete {
                return Err(TapeError::Catalog("未观察封存批次的介质尾部不完整".into()));
            }
            return recover_sealed_phase(catalog, volume, serial, owner_epoch).await;
        }
        recover_tail_phase(catalog, volume, serial, owner_epoch).await
    })
}

/// Enter FDB's Active authority only after the Raft execution permit and the
/// same mounted drive's PR holder have both been verified. A failed recovery
/// leaves the advanced epoch as a fence; the same round may safely retry.
/// Node attempts resume before generic file recovery. `node_budget` bounds
/// loading their original request/plan and reconstructing canonical inputs.
pub fn establish_active_media_owner<'a: 'b, 'b>(
    catalog: &'b ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    serial: &'b str,
    key: ReservationKey,
    permission: &'b Permission,
    node_budget: usize,
) -> std::pin::Pin<Box<impl std::future::Future<Output = Result<ActiveMediaRecovered<'a>>> + 'b>> {
    Box::pin(async move {
        let round = key.round();
        if !key.is_ours()
            || round == 0
            || !(permission.allows(round, Phase::Execution)
                || permission.allows(round, Phase::Serving))
        {
            return Err(TapeError::NotReady(
                "FDB 接任缺少当前轮次的多数派执行许可".into(),
            ));
        }
        if volume.guarded_execution() != Some((round, permission as *const Permission as usize)) {
            return Err(TapeError::NotReady(
                "FDB 接任卷未使用当前轮次的多数派许可设备守护".into(),
            ));
        }
        volume.set_reservation_guard(Some(key));
        volume.verified_recovery_index_construct()?;
        match catalog
            .claim_active_owner_epoch(serial, round)
            .await
            .map_err(|error| catalog_error("接任推进 FDB owner", error))?
        {
            ActiveOwnerOutcome::Advanced | ActiveOwnerOutcome::AlreadyCurrent => {}
            ActiveOwnerOutcome::Stale => {
                return Err(TapeError::Catalog("FDB owner 已由更新轮次持有".into()));
            }
        }
        if !(permission.allows(round, Phase::Execution) || permission.allows(round, Phase::Serving))
        {
            return Err(TapeError::NotReady(
                "FDB 接任期间多数派执行许可已失效".into(),
            ));
        }
        let source = volume.verified_recovery_index_construct()?;
        let (route, current_owner) = catalog
            .active_library_owner(serial)
            .await
            .map_err(|error| catalog_error("接任核对当前路由", error))?
            .ok_or_else(|| TapeError::Catalog("接任带库活动路由缺失".into()))?;
        if current_owner != round {
            return Err(TapeError::OwnershipLost {
                device: serial.into(),
                detail: "节点恢复前 FDB owner 已改变".into(),
            });
        }
        if let Some(attempt) = catalog
            .pending_node_mutation_attempt(serial, route, round, source.volume_uuid)
            .await
            .map_err(|error| catalog_error("接任发现原节点尝试", error))?
        {
            let (epoch, operation) = attempt.request_identity();
            let task = catalog
                .node_mutation_task(serial, route, epoch, operation)
                .await
                .map_err(|error| catalog_error("接任加载原节点任务", error))?
                .ok_or_else(|| TapeError::Catalog("待恢复节点尝试缺少原任务".into()))?;
            volume = Box::pin(super::node_media::execute_node_mutation(
                catalog,
                volume,
                route,
                key,
                &task,
                node_budget,
            ))
            .await?
            .into_volume();
        }
        if !(permission.allows(round, Phase::Execution) || permission.allows(round, Phase::Serving))
        {
            return Err(TapeError::NotReady(
                "FDB 节点恢复期间多数派执行许可已失效".into(),
            ));
        }
        volume.verified_recovery_index_construct()?;
        reconcile_active_media_on_takeover(catalog, volume, serial, round).await
    })
}

/// Rebuild a sealed but unobserved S4 batch from the mounted committed index.
/// Every manifest receipt is checked against its physical LTFS file before
/// the index CAS; a crash after that CAS is safe to retry with the next owner.
pub async fn recover_sealed_active_media_batch<'a>(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    serial: &str,
    owner_epoch: u64,
) -> Result<ActiveMediaCommit<'a>> {
    let current = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
    let observed = catalog
        .observed_active_volume_index(serial, current.volume_uuid)
        .await
        .map_err(|error| catalog_error("封存恢复核对索引", error))?;
    let previous = if observed == current {
        catalog
            .observed_active_volume_generation(
                serial,
                current.volume_uuid,
                current
                    .generation
                    .checked_sub(1)
                    .ok_or_else(|| TapeError::Catalog("封存恢复代数无效".into()))?,
            )
            .await
            .map_err(|error| catalog_error("封存恢复查前代索引", error))?
            .ok_or_else(|| TapeError::Catalog("封存恢复前代索引缺失".into()))?
    } else if observed.generation.checked_add(1) == Some(current.generation) {
        observed
    } else {
        return Err(TapeError::Catalog(
            "封存恢复介质与 FDB 索引代数不连续".into(),
        ));
    };
    let batch = catalog
        .active_batch_status(serial, current.volume_uuid, current.generation)
        .await
        .map_err(|error| catalog_error("封存恢复读取批次", error))?
        .ok_or_else(|| TapeError::Catalog("介质新代数没有封存批次".into()))?;
    if batch.completed || batch.phase != ActiveBatchPhase::Sealed {
        return Err(TapeError::Catalog("介质新代数批次尚未封存".into()));
    }
    let mut physical_paths = HashMap::new();
    let mut files = Vec::with_capacity(batch.items as usize);
    let mut expected_delta = Vec::with_capacity(batch.items as usize);
    for page in 0..batch.pages {
        let sealed = catalog
            .sealed_active_batch_page(
                serial,
                owner_epoch,
                current.volume_uuid,
                current.generation,
                batch.batch_id,
                page,
            )
            .await
            .map_err(|error| catalog_error("读取封存批次页", error))?;
        if sealed.next_page != (page + 1 < batch.pages).then_some(page + 1) {
            return Err(TapeError::Catalog("封存批次页游标不一致".into()));
        }
        for (mut receipt, mut intent) in sealed.files {
            intent.owner_epoch = owner_epoch;
            let path = intent
                .ltfs_path()
                .map_err(|error| catalog_error("封存恢复物理路径", error))?;
            let prepared = prepare_committed_active_file(&volume, &path, &intent)
                .map_err(|error| catalog_error("核对已提交文件", error))?;
            receipt.owner_epoch = owner_epoch;
            if receipt != prepared.receipt {
                return Err(TapeError::Catalog(
                    "封存批次收据与已提交介质文件不一致".into(),
                ));
            }
            catalog
                .verify_s3_parent_evidence(&receipt, batch.batch_id, volume.index())
                .await
                .map_err(|error| catalog_error("恢复原 S3 隐含目录的提交证明", error))?;
            physical_paths.insert(prepared.receipt.file_id, path.clone());
            expected_delta.push((path, prepared.receipt.ltfs_file_uid));
            files.push(prepared);
        }
    }
    if files.len() != batch.items as usize
        || ActiveIndexIdentity::from(volume.verified_committed_index_construct()?) != current
    {
        return Err(TapeError::Catalog("封存批次数量或介质索引已改变".into()));
    }
    if current.incremental {
        let raw_index = volume.verified_committed_raw_dp_index()?;
        audit_sealed_incremental_delta(&raw_index, current, &expected_delta)?;
    } else if !previous.incremental {
        let mut audit = SealedFullAudit::new(&expected_delta)?;
        let prior = volume.scan_verified_full_dp_index(committed_construct(previous), |entry| {
            audit.record_previous(entry)
        })?;
        let latest = volume.scan_verified_full_dp_index(committed_construct(current), |entry| {
            audit.check_current(entry)
        })?;
        if prior.generation.checked_add(1) != Some(latest.generation)
            || latest.previous_location != Some(prior.self_location)
        {
            return Err(TapeError::Catalog("封存 Full 索引与前代回指不一致".into()));
        }
        audit.finish()?;
    } else {
        let (prior, predecessors) =
            volume.verified_materialized_dp_index(committed_construct(previous))?;
        let mut next_generation = previous.generation;
        for predecessor in predecessors {
            if predecessor.generation.checked_add(1) != Some(next_generation) {
                return Err(TapeError::Catalog("前代增量链跳过了中间代数".into()));
            }
            next_generation = predecessor.generation;
            if catalog
                .observed_active_volume_generation(
                    serial,
                    predecessor.volume_uuid,
                    predecessor.generation,
                )
                .await
                .map_err(|error| catalog_error("核对前代增量链", error))?
                != Some(ActiveIndexIdentity::from(predecessor))
            {
                return Err(TapeError::Catalog("前代增量链缺少 FDB 逐代摘要证明".into()));
            }
        }
        let raw_index = volume.verified_committed_raw_dp_index()?;
        audit_sealed_full_difference(&prior, &raw_index, current, &expected_delta)?;
    }
    if ActiveIndexIdentity::from(volume.verified_committed_index_construct()?) != current {
        return Err(TapeError::Catalog("登记前介质索引或设备预留已改变".into()));
    }
    #[cfg(feature = "fdb")]
    let shared = catalog
        .recover_shared_s4_observation(
            &mut volume,
            serial,
            owner_epoch,
            batch.batch_id,
            previous,
            current,
        )
        .await?;
    #[cfg(not(feature = "fdb"))]
    let shared = None;
    let outcome = if let Some(outcome) = shared {
        outcome
    } else {
        catalog
            .record_active_volume_index(
                serial,
                owner_epoch,
                current.volume_uuid,
                batch.batch_id,
                previous,
                current,
                index_file_count(volume.index()),
            )
            .await
            .map_err(|error| catalog_error("接任登记已提交索引", error))?
    };
    expect_outcome(
        "接任登记已提交索引",
        outcome,
        &[
            ActiveIndexOutcome::Recorded,
            ActiveIndexOutcome::AlreadyRecorded,
        ],
    )?;
    Ok(ActiveMediaCommit {
        volume,
        batch_id: batch.batch_id,
        previous,
        current,
        files,
        physical_paths,
    })
}

/// Resume an index already observed in FDB after a crash during preparation,
/// publication, request finalization or compaction. The volume is consumed so
/// no caller can accidentally checkpoint an unverified generation on error.
pub async fn resume_observed_active_media_batch<'a>(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    serial: &str,
    owner_epoch: u64,
) -> Result<ActiveMediaRecovered<'a>> {
    let current = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
    let observed = catalog
        .observed_active_volume_index(serial, current.volume_uuid)
        .await
        .map_err(|error| catalog_error("恢复发布核对索引", error))?;
    if observed != current {
        return Err(TapeError::Catalog("恢复发布时介质与 FDB 索引不一致".into()));
    }
    let status = catalog
        .active_batch_status(serial, current.volume_uuid, current.generation)
        .await
        .map_err(|error| catalog_error("恢复发布读取批次", error))?
        .ok_or_else(|| TapeError::Catalog("恢复发布缺少批次".into()))?;
    if status.phase != ActiveBatchPhase::Sealed {
        return Err(TapeError::Catalog("恢复发布批次未封存".into()));
    }
    let mut physical_paths = HashMap::new();
    let mut pages = Vec::with_capacity(usize::from(status.pages));
    for page in 0..status.pages {
        let recovered = catalog
            .recover_observed_active_batch_page(
                serial,
                owner_epoch,
                current.volume_uuid,
                current.generation,
                status.batch_id,
                page,
            )
            .await
            .map_err(|error| catalog_error("恢复发布读取页", error))?
            .ok_or_else(|| TapeError::Catalog("恢复发布索引观察缺失".into()))?;
        if recovered.index != current
            || recovered.next_page != (page + 1 < status.pages).then_some(page + 1)
        {
            return Err(TapeError::Catalog("恢复发布页索引或游标不一致".into()));
        }
        let mut files = Vec::with_capacity(recovered.receipts.len());
        for mut receipt in recovered.receipts {
            let mut intent = catalog
                .recover_upgraded_active_file_intent(&receipt, owner_epoch)
                .await
                .map_err(|error| catalog_error("恢复发布读取路径意图", error))?;
            intent.owner_epoch = owner_epoch;
            receipt.owner_epoch = owner_epoch;
            let path = intent
                .ltfs_path()
                .map_err(|error| catalog_error("恢复发布物理路径", error))?;
            let prepared = prepare_committed_active_file(&volume, &path, &intent)
                .map_err(|error| catalog_error("恢复发布核对介质文件", error))?;
            if prepared.receipt != receipt {
                return Err(TapeError::Catalog("恢复发布文件与介质收据不一致".into()));
            }
            catalog
                .verify_s3_parent_evidence(&receipt, status.batch_id, volume.index())
                .await
                .map_err(|error| catalog_error("恢复已观察 S3 隐含目录证明", error))?;
            physical_paths.insert(prepared.receipt.file_id, path);
            files.push(prepared);
        }
        pages.push(files);
    }
    if ActiveIndexIdentity::from(volume.verified_committed_index_construct()?) != current {
        return Err(TapeError::Catalog("恢复发布前介质索引或预留已改变".into()));
    }
    if !status.completed {
        if !status.published {
            stage_required_read_layouts(
                catalog,
                &mut volume,
                status.batch_id,
                pages.iter().flatten(),
                &physical_paths,
            )
            .await?;
            for (page, files) in pages.iter().enumerate() {
                for file in files {
                    expect_outcome(
                        "恢复准备文件",
                        catalog
                            .prepare_observed_active_file(
                                serial,
                                owner_epoch,
                                status.batch_id,
                                &file.receipt,
                                &file.attributes,
                            )
                            .await
                            .map_err(|error| catalog_error("恢复准备文件", error))?,
                        &[
                            ActivePreparationOutcome::Prepared,
                            ActivePreparationOutcome::AlreadyPrepared,
                        ],
                    )?;
                }
                expect_outcome(
                    "恢复准备页",
                    catalog
                        .mark_observed_active_batch_page_prepared(
                            serial,
                            owner_epoch,
                            current.volume_uuid,
                            current.generation,
                            status.batch_id,
                            page as u16,
                        )
                        .await
                        .map_err(|error| catalog_error("恢复准备页", error))?,
                    &[
                        ActivePreparationOutcome::Prepared,
                        ActivePreparationOutcome::AlreadyPrepared,
                    ],
                )?;
            }
            expect_outcome(
                "恢复封存准备",
                catalog
                    .seal_observed_active_preparation(
                        serial,
                        owner_epoch,
                        current.volume_uuid,
                        current.generation,
                        status.batch_id,
                    )
                    .await
                    .map_err(|error| catalog_error("恢复封存准备", error))?,
                &[
                    ActivePreparationOutcome::Prepared,
                    ActivePreparationOutcome::AlreadyPrepared,
                ],
            )?;
            if ActiveIndexIdentity::from(volume.verified_committed_index_construct()?) != current {
                return Err(TapeError::Catalog("恢复发布前介质索引已改变".into()));
            }
            expect_outcome(
                "恢复发布批次",
                catalog
                    .publish_observed_active_batch(
                        serial,
                        owner_epoch,
                        current.volume_uuid,
                        current.generation,
                        status.batch_id,
                    )
                    .await
                    .map_err(|error| catalog_error("恢复发布批次", error))?,
                &[
                    ActivePublicationOutcome::Published,
                    ActivePublicationOutcome::AlreadyPublished,
                ],
            )?;
        }
        for (page, files) in pages.iter().enumerate() {
            let page = page as u16;
            expect_outcome(
                "恢复终结页",
                catalog
                    .finalize_published_active_batch_page(
                        serial,
                        owner_epoch,
                        current.volume_uuid,
                        current.generation,
                        status.batch_id,
                        page,
                    )
                    .await
                    .map_err(|error| catalog_error("恢复终结页", error))?,
                &[
                    ActiveFinalizationOutcome::Finalized,
                    ActiveFinalizationOutcome::AlreadyFinalized,
                ],
            )?;
            for file in files {
                expect_outcome(
                    "恢复归并文件",
                    catalog
                        .materialize_published_active_file(
                            serial,
                            owner_epoch,
                            status.batch_id,
                            page,
                            &file.receipt,
                        )
                        .await
                        .map_err(|error| catalog_error("恢复归并文件", error))?,
                    &[
                        ActiveMaterializationOutcome::Materialized,
                        ActiveMaterializationOutcome::AlreadyMaterialized,
                    ],
                )?;
            }
            expect_outcome(
                "恢复完成归并页",
                catalog
                    .finish_materialized_active_batch_page(
                        serial,
                        owner_epoch,
                        current.volume_uuid,
                        current.generation,
                        status.batch_id,
                        page,
                    )
                    .await
                    .map_err(|error| catalog_error("恢复完成归并页", error))?,
                &[
                    ActiveCompactionOutcome::Completed,
                    ActiveCompactionOutcome::AlreadyCompleted,
                ],
            )?;
        }
        expect_outcome(
            "恢复封存归并批次",
            catalog
                .seal_materialized_active_batch(
                    serial,
                    owner_epoch,
                    current.volume_uuid,
                    current.generation,
                    status.batch_id,
                )
                .await
                .map_err(|error| catalog_error("恢复封存归并批次", error))?,
            &[
                ActiveCompactionOutcome::Completed,
                ActiveCompactionOutcome::AlreadyCompleted,
            ],
        )?;
    }
    for page in 0..status.pages {
        expect_outcome(
            "恢复清理归并页",
            catalog
                .cleanup_materialized_active_batch_page(
                    serial,
                    owner_epoch,
                    current.volume_uuid,
                    current.generation,
                    status.batch_id,
                    page,
                )
                .await
                .map_err(|error| catalog_error("恢复清理归并页", error))?,
            &[
                ActiveCompactionOutcome::Completed,
                ActiveCompactionOutcome::AlreadyCompleted,
            ],
        )?;
    }
    Ok(ActiveMediaRecovered {
        volume,
        index: current,
    })
}

fn audit_sealed_incremental_delta(
    delta: &LtfsIndex,
    current: ActiveIndexIdentity,
    files: &[(String, u64)],
) -> Result<()> {
    if !current.incremental
        || !delta.incremental
        || delta.generation != current.generation
        || delta.self_location != current.location
    {
        return Err(TapeError::Catalog("封存增量索引身份不一致".into()));
    }
    audit_sealed_delta(delta, files)
}

fn committed_construct(index: ActiveIndexIdentity) -> CommittedIndexConstruct {
    CommittedIndexConstruct {
        volume_uuid: index.volume_uuid,
        generation: index.generation,
        location: index.location,
        sha256: index.sha256,
        incremental: index.incremental,
    }
}

/// A disposable on-disk view for comparing two verified Full constructs. The
/// largest in-memory object is one streamed LTFS node, plus the sealed batch.
struct SealedFullAudit {
    path: PathBuf,
    db: Connection,
    expected: HashMap<String, u64>,
    ancestors: HashSet<String>,
    previous_count: u64,
    current_count: u64,
}

impl SealedFullAudit {
    fn new(files: &[(String, u64)]) -> Result<Self> {
        let path =
            std::env::temp_dir().join(format!("tape-rs-sealed-full-{}.sqlite", Uuid::new_v4()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let db = match Connection::open(&path) {
            Ok(db) => db,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(error.into());
            }
        };
        let mut audit = Self {
            path,
            db,
            expected: HashMap::with_capacity(files.len()),
            ancestors: HashSet::new(),
            previous_count: 0,
            current_count: 0,
        };
        for (path, uid) in files {
            let relative = path.trim_start_matches('/');
            if audit.expected.insert(relative.to_owned(), *uid).is_some() {
                return Err(TapeError::Catalog("封存批次物理路径重复".into()));
            }
            let mut parent = String::new();
            for component in relative.split('/').take(relative.matches('/').count()) {
                if !parent.is_empty() {
                    parent.push('/');
                }
                parent.push_str(component);
                audit.ancestors.insert(parent.clone());
            }
        }
        audit.db.execute_batch(
            "PRAGMA journal_mode=OFF;
             PRAGMA synchronous=OFF;
             PRAGMA temp_store=FILE;
             PRAGMA cache_size=-8192;
             CREATE TABLE previous(path TEXT PRIMARY KEY, kind INTEGER NOT NULL,
                                   uid TEXT NOT NULL, digest BLOB NOT NULL, seen INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE current(path TEXT PRIMARY KEY);
             BEGIN IMMEDIATE;",
        )?;
        Ok(audit)
    }

    fn record_previous(&mut self, entry: IndexEntry) -> Result<()> {
        let (path, kind, uid, digest) = node_identity(entry);
        self.db.execute(
            "INSERT INTO previous(path,kind,uid,digest) VALUES (?1,?2,?3,?4)",
            params![path, kind, uid.to_string(), &digest[..]],
        )?;
        self.previous_count += 1;
        if self.previous_count.is_multiple_of(1000) {
            self.db.execute_batch("COMMIT; BEGIN IMMEDIATE;")?;
        }
        Ok(())
    }

    fn check_current(&mut self, entry: IndexEntry) -> Result<()> {
        let (path, kind, uid, digest) = node_identity(entry);
        self.db
            .execute("INSERT INTO current(path) VALUES (?1)", [&path])?;
        let previous: Option<(i64, String, Vec<u8>, i64)> = self
            .db
            .query_row(
                "SELECT kind,uid,digest,seen FROM previous WHERE path=?1",
                [&path],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let changed = if let Some((old_kind, old_uid, old_digest, seen)) = previous {
            if seen != 0 || old_kind != kind || (kind == 0 && old_uid != uid.to_string()) {
                return Err(TapeError::Catalog("封存批次与介质文件差异不一致".into()));
            }
            self.db
                .execute("UPDATE previous SET seen=1 WHERE path=?1", [&path])?;
            old_digest != digest
        } else {
            true
        };
        if changed
            && (if kind == 1 {
                self.expected.remove(&path) != Some(uid)
            } else {
                !path.is_empty() && !self.ancestors.contains(&path)
            })
        {
            return Err(TapeError::Catalog("封存批次与介质文件差异不一致".into()));
        }
        self.current_count += 1;
        if self.current_count.is_multiple_of(1000) {
            self.db.execute_batch("COMMIT; BEGIN IMMEDIATE;")?;
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        let missing: i64 = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM previous WHERE seen=0)",
            [],
            |row| row.get(0),
        )?;
        if missing != 0 || !self.expected.is_empty() {
            return Err(TapeError::Catalog("封存批次与介质文件差异不一致".into()));
        }
        self.db.execute_batch("COMMIT;")?;
        Ok(())
    }
}

impl Drop for SealedFullAudit {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

// Debug includes every field used by FileNode/DirectoryNode equality and is
// only compared within this process. SHA-256 keeps the temporary DB compact.
fn node_identity(entry: IndexEntry) -> (String, i64, u64, [u8; 32]) {
    match entry {
        IndexEntry::File { path, node } => {
            let digest = Sha256::digest(format!("{node:?}").as_bytes()).into();
            (path, 1, node.meta.file_uid, digest)
        }
        IndexEntry::Directory { path, node } => {
            let digest = Sha256::digest(format!("{node:?}").as_bytes()).into();
            (path, 0, node.meta.file_uid, digest)
        }
    }
}

fn audit_sealed_full_difference(
    previous: &LtfsIndex,
    current_index: &LtfsIndex,
    current: ActiveIndexIdentity,
    files: &[(String, u64)],
) -> Result<()> {
    if current.incremental
        || current_index.incremental
        || current_index.generation != current.generation
        || current_index.self_location != current.location
    {
        return Err(TapeError::Catalog("封存 Full 索引身份不一致".into()));
    }
    let delta = current_index.incremental_since(previous)?;
    audit_sealed_delta(&delta, files)
}

fn audit_sealed_delta(delta: &LtfsIndex, files: &[(String, u64)]) -> Result<()> {
    let mut expected = HashMap::with_capacity(files.len());
    let mut directories = HashSet::new();
    for (path, uid) in files {
        let relative = path.trim_start_matches('/');
        if expected.insert(relative.to_owned(), *uid).is_some() {
            return Err(TapeError::Catalog("封存批次物理路径重复".into()));
        }
        let mut parent = String::new();
        for component in relative.split('/').take(relative.matches('/').count()) {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(component);
            directories.insert(parent.clone());
        }
    }
    let mut extra = false;
    delta.walk_files(|path, node| {
        if expected.remove(path) != Some(node.meta.file_uid) {
            extra = true;
        }
    });
    if extra || !expected.is_empty() || !delta_dirs_match(&delta.root, "", &directories) {
        return Err(TapeError::Catalog("封存批次与介质文件差异不一致".into()));
    }
    Ok(())
}

fn delta_dirs_match(dir: &DirectoryNode, parent: &str, expected: &HashSet<String>) -> bool {
    dir.subdirs.iter().all(|child| {
        let path = if parent.is_empty() {
            child.name.clone()
        } else {
            format!("{parent}/{}", child.name)
        };
        expected.contains(&path)
            && !child
                .delta_fields
                .as_ref()
                .is_some_and(|fields| fields.contains("deleted"))
            && delta_dirs_match(child, &path, expected)
    })
}

pub struct ActiveMediaCommit<'a> {
    volume: LtfsVolume<'a>,
    batch_id: Uuid,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    files: Vec<PreparedActiveFile>,
    physical_paths: HashMap<Uuid, String>,
}

impl<'a> ActiveMediaCommit<'a> {
    pub fn into_volume(self) -> LtfsVolume<'a> {
        self.volume
    }
    /// Read-only access for the current owner. Dropping the result leaves the
    /// committed DP index intact; callers cannot trigger an unrecorded IP
    /// checkpoint through `LtfsVolume::unmount`.
    pub fn volume(&self) -> &LtfsVolume<'a> {
        &self.volume
    }

    pub fn previous_index(&self) -> ActiveIndexIdentity {
        self.previous
    }

    pub fn current_index(&self) -> ActiveIndexIdentity {
        self.current
    }

    pub fn files(&self) -> &[PreparedActiveFile] {
        &self.files
    }
}

fn layout_path<'a>(paths: &'a HashMap<Uuid, String>, file: &PreparedActiveFile) -> Result<&'a str> {
    paths
        .get(&file.receipt.file_id)
        .map(String::as_str)
        .ok_or_else(|| TapeError::Catalog("已提交批次缺少原物理路径".into()))
}

fn index_file_count(index: &LtfsIndex) -> u64 {
    fn count(dir: &crate::ltfs::index::DirectoryNode) -> u64 {
        dir.files.len() as u64 + dir.subdirs.iter().map(count).sum::<u64>()
    }
    count(&index.root)
}

fn catalog_error(stage: &str, error: impl std::fmt::Display) -> TapeError {
    TapeError::Catalog(format!("FDB 活动写入 {stage} 失败：{error}"))
}

fn pool_gate_error(
    stage: &str,
    pool: Uuid,
    error: crate::managed_catalog::CatalogError,
) -> TapeError {
    match error {
        crate::managed_catalog::CatalogError::PoolImporting
        | crate::managed_catalog::CatalogError::PoolBusy => TapeError::PoolBusy {
            pool: pool.to_string(),
        },
        error => catalog_error(stage, error),
    }
}

async fn require_media_io(
    catalog: &ManagedCatalog,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: u64,
    volume: Uuid,
) -> Result<()> {
    let placement = catalog
        .volume_placement(volume)
        .await
        .map_err(|error| catalog_error("查询介质归属", error))?
        .filter(|placement| {
            placement.library_serial == serial && placement.namespace == route.route.namespace
        })
        .ok_or_else(|| TapeError::Catalog("介质不属于当前活动带库".into()))?;
    let head = catalog
        .active_loaded_volume_head(serial, &placement.barcode, route, owner)
        .await
        .map_err(|error| catalog_error("查询介质策略", error))?
        .filter(|head| head.volume_id == volume && head.pool_id == placement.pool_id)
        .ok_or_else(|| TapeError::Catalog("介质归属或卷身份已改变".into()))?;
    if !head.online || head.blacklisted {
        return Err(TapeError::MediaUnavailable {
            barcode: placement.barcode,
        });
    }
    Ok(())
}

fn expect_outcome<T: std::fmt::Debug + PartialEq>(
    stage: &str,
    actual: T,
    expected: &[T],
) -> Result<()> {
    if expected.contains(&actual) {
        Ok(())
    } else {
        Err(TapeError::Catalog(format!(
            "FDB 活动写入 {stage} 返回拒绝结果：{actual:?}"
        )))
    }
}

/// Preflight the entire media batch before creating even one FDB reservation.
/// This rejects invalid/duplicate targets while the volume is still clean.
fn paths_for_batch(
    volume: Uuid,
    previous_generation: u64,
    batch_id: Uuid,
    uploads: &[ActiveMediaUpload],
) -> Result<Vec<String>> {
    if batch_id.is_nil() || uploads.is_empty() || uploads.len() > 65_536 {
        return Err(TapeError::Catalog("FDB 活动批次 ID 或文件数量无效".into()));
    }
    let first = &uploads[0].intent;
    let mut operations = HashSet::with_capacity(uploads.len());
    let mut paths = HashSet::with_capacity(uploads.len());
    let mut file_ids = HashSet::with_capacity(uploads.len());
    let mut physical = Vec::with_capacity(uploads.len());
    for upload in uploads {
        let intent = &upload.intent;
        let path = intent
            .ltfs_path()
            .map_err(|error| catalog_error("批次路径预检", error))?;
        if intent.namespace != first.namespace
            || intent.library_serial != first.library_serial
            || intent.pool_id != first.pool_id
            || intent.owner_epoch != first.owner_epoch
            || intent.volume_id != volume
            || Some(intent.volume_generation) != previous_generation.checked_add(1)
            || intent.volume_scan_id != first.volume_scan_id
            || !operations.insert((intent.request_epoch, intent.operation_id))
            || !paths.insert((intent.parent, intent.name.clone()))
            || !file_ids.insert(intent.file_id)
        {
            return Err(TapeError::Catalog(
                "FDB 活动批次存在跨卷、跨池、跨 owner 或重复文件身份".into(),
            ));
        }
        physical.push(path);
    }
    Ok(physical)
}

async fn capture_replacement_metadata(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    uploads: &[ActiveMediaUpload],
    max_bytes: usize,
) -> Result<Vec<Option<FileMetadata>>> {
    let mut remaining = max_bytes;
    let mut replacements = Vec::with_capacity(uploads.len());
    for upload in uploads {
        let intent = &upload.intent;
        if let Some(metadata) = catalog
            .s3_upload_metadata(route, &intent.request())
            .await
            .map_err(|error| catalog_error("读取原 S3 上传属性", error))?
        {
            let bytes = serde_json::to_vec(&(&metadata.meta, &metadata.xattrs))
                .map_err(|error| catalog_error("核对 S3 属性预算", error))?
                .len();
            remaining = remaining
                .checked_sub(bytes)
                .ok_or_else(|| TapeError::Catalog("S3 属性超过批次字节预算".into()))?;
            replacements.push(Some(metadata));
            continue;
        }
        let Some(expected) = intent.expected_version else {
            replacements.push(None);
            continue;
        };
        if intent.namespace != route.route.namespace {
            return Err(TapeError::Catalog("覆盖请求与活动命名空间不符".into()));
        }
        let pool = intent
            .pool_id
            .ok_or_else(|| TapeError::Catalog("覆盖请求缺少池身份".into()))?;
        let path = intent
            .ltfs_path()
            .and_then(|path| pool_catalog_path(pool, path.as_bytes()))
            .map_err(|error| catalog_error("覆盖属性路径", error))?;
        let resolved = catalog
            .resolve_active_attributes_for_route(&intent.library_serial, &path, route, remaining)
            .await
            .map_err(|error| catalog_error("读取原版本覆盖属性", error))?;
        let Some(ResolvedPath::File {
            id,
            head,
            attributes: Some(attributes),
            ..
        }) = resolved
        else {
            return Err(TapeError::Catalog("原文件或属性缺失，拒绝有损覆盖".into()));
        };
        if id != intent.file_id || head.version != expected {
            return Err(TapeError::Catalog("覆盖属性与原文件身份或版本不符".into()));
        }
        let relocation = catalog
            .reclaim_upload_read_source(route, intent)
            .await
            .map_err(|error| catalog_error("核对回收属性用途", error))?;
        let (mut metadata, mut bytes) = if relocation.is_some() {
            attributes.data_relocation()
        } else {
            attributes.content_replacement()
        }
        .map_err(|error| catalog_error("构建覆盖或迁移属性", error))?;
        if let Some(md5) = relocation.as_ref().and_then(|s| s.byte_proof().md5()) {
            let attr = crate::ltfs::index::Xattr {
                key: crate::ltfs::index::XATTR_MD5.into(),
                value: md5.iter().map(|byte| format!("{byte:02x}")).collect(),
                base64: false,
            };
            if let Some(old) = metadata.xattrs.iter().find(|a| a.key == attr.key) {
                let expected = crate::managed_catalog::ContentDigest::from_ltfs_xattrs(
                    std::slice::from_ref(old),
                )
                .map_err(|e| catalog_error("核对原回收 MD5 属性", e))?;
                if expected != crate::managed_catalog::ContentDigest::Md5(md5) {
                    return Err(TapeError::Catalog("原别名 MD5 与实读正文不同".into()));
                }
            } else {
                bytes = bytes
                    .checked_add(
                        serde_json::to_vec(&attr)
                            .map_err(|e| catalog_error("核对回收 MD5 预算", e))?
                            .len(),
                    )
                    .ok_or_else(|| TapeError::Catalog("回收 MD5 属性预算溢出".into()))?;
                metadata.xattrs.push(attr);
            }
        }
        remaining = remaining
            .checked_sub(bytes)
            .ok_or_else(|| TapeError::Catalog("覆盖属性超过批次字节预算".into()))?;
        replacements.push(Some(metadata));
    }
    Ok(replacements)
}

/// Append an already spooled batch and record the exact committed index in FDB.
/// The caller must hold the drive PR and set the volume reservation guard.
/// This method intentionally stops at index observation: visibility, request
/// finalization, and compaction are resumed from the durable sealed batch.
/// Replacement attributes share one encoded-byte budget and are captured
/// before appending; each reservation rechecks the original inode/version.
pub async fn commit_active_media_batch<'a>(
    catalog: &ManagedCatalog,
    volume: LtfsVolume<'a>,
    batch_id: Uuid,
    uploads: &[ActiveMediaUpload],
    max_attributes_bytes: usize,
) -> Result<ActiveMediaCommit<'a>> {
    commit_active_media_batch_in(
        catalog,
        volume,
        batch_id,
        uploads,
        max_attributes_bytes,
        false,
    )
    .await
}

/// Explicit field experiments may select a volume and object prefix. Normal
/// builds admit the proven aligned singleton protocol independently of them.
pub(in crate::daemon) fn deferred_experiment_enabled(volume: Uuid) -> bool {
    cfg!(feature = "hardware-fault-tests")
        && std::env::var("TAPE_RS_DEFERRED_PUT_VOLUME")
            .ok()
            .is_some_and(|value| {
                value
                    .split(',')
                    .any(|id| Uuid::parse_str(id).ok() == Some(volume))
            })
}

/// Ordinary builds use the singleton path on every eligible volume. The
/// explicitly selected field comparison remains available in fault builds.
pub(in crate::daemon) fn deferred_put_enabled(volume: Uuid) -> bool {
    !cfg!(feature = "hardware-fault-tests") || deferred_experiment_enabled(volume)
}

/// Normal idle checkpoints preserve IP until a required release. Fault builds
/// retain the explicitly selected comparison policy.
pub(in crate::daemon) fn deferred_dp_only_full_enabled(volume: Uuid) -> bool {
    !cfg!(feature = "hardware-fault-tests")
        || deferred_experiment_enabled(volume)
            && std::env::var("TAPE_RS_DEFERRED_DP_ONLY_VOLUME")
                .ok()
                .is_some_and(|value| {
                    value
                        .split(',')
                        .any(|id| Uuid::parse_str(id).ok() == Some(volume))
                })
}

/// The two-original-group experiment requires explicit volume selection in
/// addition to the deferred PUT and live frontier experiments.
pub(in crate::daemon) fn deferred_two_group_enabled(volume: Uuid) -> bool {
    deferred_manifest_format(volume) == crate::managed_catalog::DeferredManifestFormat::Frontier
        && (!cfg!(feature = "hardware-fault-tests")
            || std::env::var("TAPE_RS_DEFERRED_TWO_GROUP_VOLUME")
                .ok()
                .is_some_and(|value| {
                    value
                        .split(',')
                        .any(|id| Uuid::parse_str(id).ok() == Some(volume))
                }))
}

fn deferred_manifest_format(volume: Uuid) -> crate::managed_catalog::DeferredManifestFormat {
    use crate::managed_catalog::DeferredManifestFormat;
    let selected = |name| {
        std::env::var(name).ok().is_some_and(|value| {
            value
                .split(',')
                .any(|id| Uuid::parse_str(id).ok() == Some(volume))
        })
    };
    if !deferred_experiment_enabled(volume) {
        if cfg!(feature = "hardware-fault-tests") {
            DeferredManifestFormat::Legacy
        } else {
            DeferredManifestFormat::Frontier
        }
    } else if selected("TAPE_RS_DEFERRED_FRONTIER_VOLUME") {
        DeferredManifestFormat::Frontier
    } else if selected("TAPE_RS_DEFERRED_PAGED_V4_VOLUME") {
        DeferredManifestFormat::AuthoritativePages
    } else if selected("TAPE_RS_DEFERRED_REQUIRED_PAGES_V2_VOLUME") {
        DeferredManifestFormat::RequiredPages
    } else if selected("TAPE_RS_DEFERRED_PAGED_MANIFEST_VOLUME") {
        DeferredManifestFormat::Companion
    } else {
        DeferredManifestFormat::Legacy
    }
}

pub(in crate::daemon) fn deferred_group_file_limit(volume: Uuid) -> usize {
    if cfg!(feature = "hardware-fault-tests") && !deferred_experiment_enabled(volume) {
        1
    } else {
        deferred_manifest_format(volume).group_file_limit()
    }
}

pub(in crate::daemon) fn deferred_put_selected(intent: &ActiveFileIntent) -> bool {
    deferred_put_name_selected(intent.volume_id, &intent.name)
}

pub(in crate::daemon) fn deferred_put_name_selected(volume: Uuid, name: &[u8]) -> bool {
    deferred_put_enabled(volume)
        && (!deferred_experiment_enabled(volume)
            || std::env::var("TAPE_RS_DEFERRED_PUT_PREFIX")
                .ok()
                .is_none_or(|prefix| !prefix.is_empty() && name.starts_with(prefix.as_bytes())))
}

/// Single aligned new-file path. The returned identity is the unchanged
/// physical base; the logical success has already been confirmed in FDB.
#[cfg(feature = "fdb")]
pub(in crate::daemon) struct PreparedRollingUpload {
    pub admission: BodyAppendAdmission,
    intent: ActiveFileIntent,
    source: UploadSource,
    path: String,
    metadata: Option<crate::ltfs::volume::FileMetadata>,
    metadata_bytes: usize,
    reader: crate::managed_catalog::DeferredUploadDigests<Box<dyn std::io::Read + Send>>,
}

#[cfg(feature = "fdb")]
impl PreparedRollingUpload {
    fn new(
        upload: &ActiveMediaUpload,
        admission: BodyAppendAdmission,
        path: String,
        metadata: Option<crate::ltfs::volume::FileMetadata>,
    ) -> Result<Self> {
        let reader = crate::managed_catalog::DeferredUploadDigests::new(
            upload.source.open_body()?,
            upload.intent.expected_size,
            upload.intent.expected_digest,
        )
        .map_err(|e| catalog_error("延迟正文摘要", e))?;
        upload.source.require_live()?;
        let metadata_bytes = metadata
            .as_ref()
            .map(|attributes| {
                serde_json::to_vec(&(&attributes.meta, &attributes.xattrs))
                    .map(|encoded| encoded.len())
                    .map_err(|error| catalog_error("滚动正文属性预算", error))
            })
            .transpose()?
            .unwrap_or(0);
        Ok(Self {
            admission,
            intent: upload.intent.clone(),
            source: upload.source.clone(),
            path,
            metadata,
            metadata_bytes,
            reader,
        })
    }

    fn append(
        mut self,
        volume: &mut LtfsVolume<'_>,
        previous_view: &crate::ltfs::index::LtfsIndex,
        cap: usize,
        catalog: &ManagedCatalog,
        group: &[BodyAppendAdmission],
    ) -> Result<crate::managed_catalog::PreparedDeferredMember> {
        if self.source.is_direct() {
            volume.set_hash_policy(crate::ltfs::volume::HashPolicy {
                md5: true,
                sha256: true,
            });
        }
        self.source.require_live()?;
        let fixed = crate::ltfs::volume::managed_write_batch_bytes(
            volume.block_size(),
            self.intent.expected_size,
            cap,
        );
        if let (Some(direct), Some(batch)) = (self.source.direct(), fixed) {
            catalog.append_group_member_with(
                volume,
                group,
                &mut self.reader,
                self.metadata.as_ref(),
                cap,
                |volume, path, source, metadata, size, cap, reservation| {
                    let record = volume.block_size() as usize;
                    upload_prefetch::append_deferred(
                        source,
                        size,
                        direct,
                        record,
                        batch,
                        |reader| {
                            volume.append_deferred_managed_blocks(
                                path,
                                reader,
                                metadata,
                                size,
                                cap,
                                reservation,
                            )
                        },
                    )?;
                    Ok(size)
                },
            )?;
        } else {
            catalog.append_group_member(
                volume,
                group,
                &mut self.reader,
                self.metadata.as_ref(),
                cap,
            )?;
        }
        let member_finish = std::time::Instant::now();
        let captured = (|| {
            let digests = self
                .reader
                .finish()
                .map_err(|e| catalog_error("延迟正文摘要确认", e))?;
            let prepared = prepare_active_file(volume, &self.path, &self.intent)
                .map_err(|e| catalog_error("延迟正文物理收据", e))?;
            let written = self
                .admission
                .require_written(volume, &self.path, &prepared.receipt)?;
            crate::managed_catalog::PreparedDeferredMember::capture(
                written,
                volume,
                previous_view,
                digests,
            )
        })();
        log::debug!(
            "延迟正文成员收据计时 bytes={} finish_us={} ok={}",
            self.intent.expected_size,
            member_finish.elapsed().as_micros(),
            captured.is_ok(),
        );
        captured
    }
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) async fn prepare_rolling_upload(
    catalog: &ManagedCatalog,
    volume: &LtfsVolume<'_>,
    route: ActiveLibraryRoute,
    batch: Uuid,
    start: &crate::ltfs::volume::BodyBatchStart,
    previous: &[BodyAppendAdmission],
    upload: &ActiveMediaUpload,
    max_attributes_bytes: usize,
) -> Result<PreparedRollingUpload> {
    let intent = &upload.intent;
    let path = intent
        .ltfs_path()
        .map_err(|e| catalog_error("滚动正文路径", e))?;
    if !deferred_put_selected(intent) || volume.staged_index().find_file(&path).is_some() {
        return Err(TapeError::Refused {
            reason: "滚动正文必须是已就绪的新文件".into(),
        });
    }
    // All three operations are read-only. The subsequent original
    // reservation transaction still validates the complete admission.
    let (gate, parents, metadata) = tokio::join!(
        catalog.check_active_upload_intent_gate(route, intent),
        catalog.check_s3_volume_parents(intent, volume.staged_index()),
        capture_replacement_metadata(
            catalog,
            route,
            std::slice::from_ref(upload),
            max_attributes_bytes,
        ),
    );
    gate.map_err(|e| catalog_error("滚动正文池准入", e))?;
    parents.map_err(|e| catalog_error("滚动正文父目录", e))?;
    let metadata = metadata?.pop().expect("one metadata row");
    crate::managed_catalog::PreparedDeferredMember::require_budget(
        volume,
        &path,
        metadata.as_ref(),
        intent.expected_size,
    )?;
    let leader = previous
        .first()
        .ok_or_else(|| TapeError::Catalog("滚动正文组为空".into()))?;
    let admission = if let Some(sequence) = leader.sequence() {
        BodyAppendAdmission::new_ordered_deferred_group(
            route,
            batch,
            start,
            intent,
            sequence + previous.len(),
            deferred_two_group_enabled(intent.volume_id),
        )
    } else if leader.is_paged_group() {
        BodyAppendAdmission::new_deferred_paged_group(route, batch, start, intent)
    } else if deferred_two_group_enabled(intent.volume_id) {
        BodyAppendAdmission::new_deferred_frontier_group(route, batch, start, intent)
    } else {
        BodyAppendAdmission::new_deferred_group(route, batch, start, intent)
    }
    .map_err(|e| catalog_error("滚动正文原范围", e))?;
    PreparedRollingUpload::new(upload, admission, path, metadata)
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) type RollingDeferredInput<'a> = dyn FnMut(
        &LtfsVolume<'_>,
        Uuid,
        &crate::ltfs::volume::BodyBatchStart,
        &[BodyAppendAdmission],
        usize,
    ) -> Result<Option<PreparedRollingUpload>>
    + 'a;

#[cfg(feature = "fdb")]
pub(in crate::daemon) async fn append_deferred_active_group(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'_>,
    route: ActiveLibraryRoute,
    uploads: &[ActiveMediaUpload],
    max_attributes_bytes: usize,
    mut rolling: Option<&mut RollingDeferredInput<'_>>,
    prior: Option<&crate::managed_catalog::PublishedDeferredGroup>,
    armed: impl FnOnce(),
) -> Result<(
    ActiveIndexIdentity,
    Option<Box<crate::ltfs::volume::DeferredVolumeSession>>,
    Vec<u64>,
)> {
    let intent = &uploads
        .first()
        .ok_or_else(|| TapeError::Catalog("延迟正文组为空".into()))?
        .intent;
    if uploads.len() > deferred_group_file_limit(intent.volume_id)
        || uploads
            .iter()
            .any(|upload| !deferred_put_selected(&upload.intent))
        || !volume.supports_deferred_execution()
    {
        return Err(TapeError::Refused {
            reason: "延迟正文不满足原成员范围及当前执行许可".into(),
        });
    }
    let format = deferred_manifest_format(intent.volume_id);
    let previous = ActiveIndexIdentity::from(if let Some(prior) = prior {
        volume.next_deferred_body_start(prior)?.index
    } else {
        volume.verified_committed_index_construct()?
    });
    let batch = Uuid::new_v4();
    let paths = paths_for_batch(intent.volume_id, previous.generation, batch, uploads)?;
    if catalog
        .observed_active_volume_index(&intent.library_serial, intent.volume_id)
        .await
        .map_err(|e| catalog_error("延迟正文原索引", e))?
        != previous
    {
        return Err(TapeError::Catalog("延迟正文原卷物理索引不同".into()));
    }
    for upload in uploads {
        catalog
            .check_active_upload_intent_gate(route, &upload.intent)
            .await
            .map_err(|e| catalog_error("延迟正文池准入", e))?;
    }
    require_media_io(
        catalog,
        &intent.library_serial,
        route,
        intent.owner_epoch,
        intent.volume_id,
    )
    .await?;
    let pool = intent
        .pool_id
        .ok_or_else(|| TapeError::Catalog("延迟正文缺少目标池".into()))?;
    let policy = catalog
        .active_pool_for_route(&intent.library_serial, route, pool)
        .await
        .map_err(|e| catalog_error("延迟正文池策略", e))?
        .ok_or_else(|| TapeError::Catalog("延迟正文池不存在".into()))?;
    let count = catalog
        .active_volume_file_count(
            &intent.library_serial,
            route,
            intent.owner_epoch,
            intent.volume_id,
        )
        .await
        .map_err(|e| catalog_error("延迟正文文件数", e))?;
    if count != index_file_count(volume.index())
        || index_file_count(volume.staged_index())
            .checked_add(
                paths
                    .iter()
                    .filter(|path| volume.staged_index().find_file(path).is_none())
                    .count() as u64,
            )
            .is_none_or(|total| total > policy.file_limit)
    {
        return Err(TapeError::Refused {
            reason: "延迟正文现有目录或文件数不满足准入".into(),
        });
    }
    for upload in uploads {
        catalog
            .check_s3_volume_parents(&upload.intent, volume.staged_index())
            .await
            .map_err(|e| catalog_error("延迟正文父目录", e))?;
    }
    let metadata =
        capture_replacement_metadata(catalog, route, uploads, max_attributes_bytes).await?;
    for ((upload, path), attributes) in uploads.iter().zip(&paths).zip(&metadata) {
        crate::managed_catalog::PreparedDeferredMember::require_budget(
            &volume,
            path,
            attributes.as_ref(),
            upload.intent.expected_size,
        )?;
    }
    let (mut start, _first_group_lane) = if let Some(prior) = prior {
        (volume.next_deferred_body_start(prior)?, None)
    } else {
        volume.first_deferred_body_start()?
    };
    let reservation = start.reservation;
    let mut admissions = Vec::with_capacity(uploads.len());
    let mut inputs = Vec::with_capacity(uploads.len());
    for ((upload, path), attributes) in uploads.iter().zip(paths).zip(metadata) {
        let admission = if !cfg!(feature = "hardware-fault-tests") {
            BodyAppendAdmission::new_ordered_deferred_group(
                route,
                batch,
                &start,
                &upload.intent,
                prior.map_or(0, |proof| proof.files()) + admissions.len(),
                true,
            )
        } else if format == crate::managed_catalog::DeferredManifestFormat::AuthoritativePages {
            BodyAppendAdmission::new_deferred_paged_group(route, batch, &start, &upload.intent)
        } else if deferred_two_group_enabled(intent.volume_id) {
            BodyAppendAdmission::new_deferred_frontier_group(route, batch, &start, &upload.intent)
        } else {
            BodyAppendAdmission::new_deferred_group(route, batch, &start, &upload.intent)
        }
        .map_err(|e| catalog_error("延迟正文原范围", e))?;
        start.block = admission.end_block();
        admissions.push(admission.clone());
        inputs.push(PreparedRollingUpload::new(
            upload, admission, path, attributes,
        )?);
    }
    let used_attributes = inputs
        .iter()
        .try_fold(0usize, |sum, input| sum.checked_add(input.metadata_bytes))
        .ok_or_else(|| TapeError::Catalog("滚动正文组属性预算溢出".into()))?;
    let mut remaining_attributes = max_attributes_bytes
        .checked_sub(used_attributes)
        .ok_or_else(|| TapeError::Catalog("滚动正文组属性预算不足".into()))?;
    for upload in uploads {
        upload.source.require_live()?;
    }
    catalog
        .reserve_active_deferred_group(&admissions)
        .await
        .map_err(|e| pool_gate_error("延迟正文组原预约", pool, e))?;
    armed();
    let cap = write_batch_cap_mib();
    let result = async {
        if let Some(prior) = prior {
            volume.begin_next_deferred_group(prior)?;
        } else if (inputs.len() > 1 || rolling.is_some())
            && inputs.iter().all(|member| {
                member
                    .intent
                    .expected_size
                    .is_multiple_of(u64::from(volume.block_size()))
                    && crate::ltfs::volume::managed_write_batch_bytes(
                        volume.block_size(),
                        member.intent.expected_size,
                        cap,
                    )
                    .is_some()
            })
        {
            volume.begin_deferred_fixed_group()?;
        }
        let mut previous_view = volume.staged_index().clone();
        let mut members = Vec::with_capacity(uploads.len());
        for prepared in inputs {
            members.push(prepared.append(
                &mut volume,
                &previous_view,
                cap,
                catalog,
                &admissions[..=members.len()],
            )?);
            previous_view = volume.staged_index().clone();
        }
        while admissions.len() < format.group_file_limit()
            && let Some(next) = rolling.as_deref_mut()
        {
            let admission_started = std::time::Instant::now();
            let prepared = next(&volume, batch, &start, &admissions, remaining_attributes);
            log::debug!(
                "滚动正文成员准入计时 member={} admission_us={} accepted={} ok={}",
                admissions.len() + 1,
                admission_started.elapsed().as_micros(),
                prepared.as_ref().is_ok_and(|member| member.is_some()),
                prepared.is_ok(),
            );
            let Some(prepared) = prepared? else {
                break;
            };
            remaining_attributes = remaining_attributes
                .checked_sub(prepared.metadata_bytes)
                .ok_or_else(|| TapeError::Catalog("滚动正文组属性预算不足".into()))?;
            start.block = prepared.admission.end_block();
            admissions.push(prepared.admission.clone());
            members.push(prepared.append(
                &mut volume,
                &previous_view,
                cap,
                catalog,
                &admissions[..=members.len()],
            )?);
            previous_view = volume.staged_index().clone();
        }
        volume.finish_deferred_fixed_group()?;
        catalog
            .register_deferred_group_with_manifest(&mut volume, &members, format)
            .await?;
        let outcomes = catalog
            .publish_deferred_group(intent)
            .await
            .map_err(|e| catalog_error("延迟正文组 FDB 发布", e))?;
        if outcomes.len() != admissions.len() {
            return Err(TapeError::Catalog("延迟正文组发布成员数不同".into()));
        }
        outcomes
            .into_iter()
            .zip(&admissions)
            .map(|(outcome, admission)| match outcome {
                PublishOutcome::Applied(version) | PublishOutcome::AlreadyApplied(version)
                    if Some(version)
                        == admission
                            .original()
                            .expected_version
                            .unwrap_or(0)
                            .checked_add(1) =>
                {
                    Ok(version)
                }
                _ => Err(TapeError::Catalog(format!(
                    "延迟正文 FDB 发布结果异常：{outcome:?}"
                ))),
            })
            .collect::<Result<Vec<_>>>()
    }
    .await;
    let versions = result.inspect_err(|_| volume.retain_deferred_body_attempt(reservation))?;
    let total_bytes = admissions
        .iter()
        .try_fold(
            prior.map_or(0, |proof| proof.bytes()),
            |total, admission| total.checked_add(admission.original().expected_size),
        )
        .ok_or_else(|| TapeError::Catalog("延迟正文组字节数溢出".into()))?;
    let total_files = prior.map_or(0, |proof| proof.files()) + admissions.len();
    let session = volume.into_deferred_session().map(|mut session| {
        session.record_first_group_usage(total_files, total_bytes);
        Box::new(session)
    });
    Ok((previous, session, versions))
}

/// Shared-record S4 execution for a budgeted in-memory group. The caller has
/// exclusive device authority and must obtain a bounded final-buffer grant
/// before packing. The experimental selector remains disabled pending
/// takeover and independent LTFS compatibility acceptance.
#[cfg(any(test, feature = "hardware-fault-tests"))]
#[allow(dead_code)]
pub(crate) async fn commit_shared_media_group<'a>(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    packed: &crate::managed_catalog::shared_records::PackedSharedRecords,
) -> Result<ActiveMediaCommit<'a>> {
    let plan = packed.plan();
    let first = plan
        .members()
        .first()
        .ok_or(TapeError::ReadIntegrity("共享记录组为空"))?
        .intent();
    let serial = &first.library_serial;
    let previous = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
    let route = catalog
        .active_library_route(serial)
        .await
        .map_err(|e| catalog_error("共享记录路由", e))?
        .ok_or_else(|| TapeError::NotReady("共享记录带库不存在".into()))?;
    require_media_io(catalog, serial, route, first.owner_epoch, first.volume_id).await?;
    let pool = catalog
        .active_pool_for_route(
            serial,
            route,
            first
                .pool_id
                .ok_or(TapeError::ReadIntegrity("共享记录缺少池"))?,
        )
        .await
        .map_err(|e| catalog_error("共享记录池", e))?
        .ok_or_else(|| TapeError::NotReady("共享记录池不存在".into()))?;
    let count = catalog
        .active_volume_file_count(serial, route, first.owner_epoch, first.volume_id)
        .await
        .map_err(|e| catalog_error("共享记录卷文件数", e))?;
    if count != index_file_count(volume.index())
        || count
            .checked_add(plan.members().len() as u64)
            .is_none_or(|count| count > pool.file_limit)
    {
        return Err(TapeError::NotReady("共享组超出原卷文件数限制".into()));
    }
    let mut physical_paths = HashMap::new();
    for member in plan.members() {
        let intent = member.intent();
        catalog
            .check_active_upload_intent_gate(route, intent)
            .await
            .map_err(|e| catalog_error("共享成员准入", e))?;
        let path = intent
            .ltfs_path()
            .map_err(|e| catalog_error("共享成员原路径", e))?;
        physical_paths.insert(intent.file_id, path);
    }
    let files = catalog.append_shared_group(&mut volume, packed).await?;
    let current = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
    Ok(ActiveMediaCommit {
        volume,
        batch_id: plan.group(),
        previous,
        current,
        files,
        physical_paths,
    })
}

/// Ordinary drive owners use the durable body range for eligible single-file
/// appends. Reclaim destinations retain their distinct admission protocol.
pub(in crate::daemon) async fn commit_active_drive_media_batch<'a>(
    catalog: &ManagedCatalog,
    volume: LtfsVolume<'a>,
    batch_id: Uuid,
    uploads: &[ActiveMediaUpload],
    max_attributes_bytes: usize,
) -> Result<ActiveMediaCommit<'a>> {
    commit_active_media_batch_in(
        catalog,
        volume,
        batch_id,
        uploads,
        max_attributes_bytes,
        true,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn fixture_rolling_direct(
    catalog: &ManagedCatalog,
    volume: LtfsVolume<'_>,
    route: ActiveLibraryRoute,
    first: ActiveFileIntent,
    second: ActiveFileIntent,
    root: &std::path::Path,
) {
    use crate::daemon::executor::{
        ExecRequest,
        write_queue::{AdaptiveQueue, QueuedWrite, RollingWriteQueue, WriteArrival, WriteBody},
    };
    use crate::managed_catalog::ActiveUploadProgress;
    use std::sync::mpsc::channel;
    use std::time::Instant;
    let path = root.join("rolling-first");
    std::fs::write(&path, vec![0x11; first.expected_size as usize]).unwrap();
    let (body, sender) = WriteBody::stream();
    let (ready, received) = channel();
    let producer = std::thread::spawn(move || {
        futures_executor::block_on(async {
            for index in 0..4 {
                sender
                    .send_record(vec![0x22; crate::tape::commands::BATCH_RECORD_BYTES])
                    .await
                    .unwrap();
                if index == 1 {
                    ready.send(()).unwrap();
                }
            }
            sender.finish().await.unwrap();
        });
    });
    received
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    let drive = (101, first.owner_epoch);
    let first_source = File::open(path).unwrap().into();
    let mut group = vec![QueuedWrite {
        request: first.request(),
        queue: WriteArrival {
            independent: true,
            parent_plan_free: false,
            at: Instant::now(),
        },
        body: first_source,
        reply: channel().0,
    }];
    let uploads = [ActiveMediaUpload {
        intent: first.clone(),
        source: group[0].body.media_source(),
    }];
    let (tx, rx) = channel();
    tx.send(ExecRequest::WriteLoadedDrive {
        round: drive.0,
        epoch: drive.1,
        intent: Box::new(second.request()),
        body,
        queue: WriteArrival {
            independent: true,
            parent_plan_free: false,
            at: Instant::now(),
        },
        reply: channel().0,
    })
    .unwrap();
    let mut state = AdaptiveQueue::default();
    let mut queue = RollingWriteQueue::new(
        &rx,
        &mut state,
        crate::daemon::file_service::BatchPolicy::default(),
        drive,
    );
    let mut next = |volume: &LtfsVolume<'_>,
                    batch,
                    start: &crate::ltfs::volume::BodyBatchStart,
                    admissions: &[BodyAppendAdmission],
                    attributes| {
        let Some(write) =
            queue.take_ready_with_member_limit(&group, admissions[0].group_file_limit(), |_| true)
        else {
            return Ok(None);
        };
        assert_eq!(write.request, second.request());
        assert_eq!(admissions.len(), 1);
        assert_eq!(volume.append_position(), admissions[0].end_block());
        write.body.prime_direct().unwrap();
        futures_executor::block_on(async {
            assert_eq!(
                catalog
                    .active_upload_progress(&first.request(), route)
                    .await
                    .unwrap(),
                ActiveUploadProgress::Pending
            );
            assert_eq!(
                catalog
                    .active_upload_progress(&second.request(), route)
                    .await
                    .unwrap(),
                ActiveUploadProgress::Ready
            );
            let upload = ActiveMediaUpload {
                intent: second.clone(),
                source: write.body.media_source(),
            };
            let prepared = prepare_rolling_upload(
                catalog, volume, route, batch, start, admissions, &upload, attributes,
            )
            .await?;
            assert_eq!(
                catalog
                    .extend_active_deferred_group(admissions, &prepared.admission)
                    .await
                    .unwrap(),
                PublishOutcome::Registered
            );
            assert_eq!(
                catalog
                    .active_upload_progress(&second.request(), route)
                    .await
                    .unwrap(),
                ActiveUploadProgress::Pending
            );
            group.push(write);
            Ok(Some(prepared))
        })
    };
    let (_, _, published) = Box::pin(append_deferred_active_group(
        catalog,
        volume,
        route,
        &uploads,
        8 << 20,
        Some(&mut next),
        None,
        || {
            futures_executor::block_on(async {
                assert_eq!(
                    catalog
                        .active_upload_progress(&first.request(), route)
                        .await
                        .unwrap(),
                    ActiveUploadProgress::Pending
                );
                assert_eq!(
                    catalog
                        .active_upload_progress(&second.request(), route)
                        .await
                        .unwrap(),
                    ActiveUploadProgress::Ready
                );
            });
        },
    ))
    .await
    .unwrap();
    assert_eq!(published, vec![1, 1]);
    producer.join().unwrap();
    assert_eq!(
        catalog
            .active_upload_result(&first.request(), route)
            .await
            .unwrap(),
        Some(PublishOutcome::AlreadyApplied(1))
    );
    assert_eq!(
        catalog
            .active_upload_result(&second.request(), route)
            .await
            .unwrap(),
        Some(PublishOutcome::AlreadyApplied(1))
    );
}

#[cfg(test)]
pub(crate) async fn fixture_mixed_range_group(
    catalog: &ManagedCatalog,
    volume: LtfsVolume<'_>,
    route: ActiveLibraryRoute,
    inputs: &[(ActiveFileIntent, bytes::Bytes, usize)],
) {
    use crate::daemon::executor::{
        ExecRequest,
        write_queue::{
            AdaptiveQueue, QueuedWrite, RollingWriteQueue, UploadWindow, WriteArrival, WriteBody,
        },
    };
    use crate::managed_catalog::ActiveUploadProgress;
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};
    let drive = (101, inputs[0].0.owner_epoch);
    let (tx, rx) = channel();
    let mut producers = Vec::new();
    let mut first = None;
    for (index, (intent, data, ranged)) in inputs.iter().enumerate() {
        let window = UploadWindow::acquire(*ranged).unwrap();
        let (body, sender) = WriteBody::stream_with_window(window.clone());
        let data = data.clone();
        let ranged = *ranged;
        let ContentDigest::Sha256(digest) = intent.expected_digest else {
            unreachable!()
        };
        producers.push(std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(async move {
                    let size = data.len() as u64;
                    let body = if ranged != 0 {
                        crate::daemon::http::catalog::fixture_range_body_with_window(
                            data, window, ranged,
                        )
                    } else {
                        let mut data = data;
                        let frames = std::iter::from_fn(move || {
                            (!data.is_empty()).then(|| {
                                Ok::<_, std::io::Error>(data.split_to(65539.min(data.len())))
                            })
                        });
                        axum::body::Body::from_stream(futures_util::stream::iter(frames))
                    };
                    crate::daemon::http::receive_stream(
                        body,
                        sender,
                        size,
                        digest,
                        Duration::from_secs(30),
                    )
                    .await
                    .unwrap();
                });
        }));
        body.prime_direct().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !body.ready_for(intent.expected_size) {
            assert!(Instant::now() < deadline, "contiguous prefix missing");
            std::thread::sleep(Duration::from_millis(1));
        }
        let queue = WriteArrival {
            independent: true,
            parent_plan_free: false,
            at: Instant::now(),
        };
        if index == 0 {
            first = Some(QueuedWrite {
                request: intent.request(),
                queue,
                body,
                reply: channel().0,
            });
        } else {
            tx.send(ExecRequest::WriteLoadedDrive {
                round: drive.0,
                epoch: drive.1,
                intent: Box::new(intent.request()),
                queue,
                body,
                reply: channel().0,
            })
            .unwrap();
        }
    }
    let mut group = vec![first.unwrap()];
    let uploads = [ActiveMediaUpload {
        intent: inputs[0].0.clone(),
        source: group[0].body.media_source(),
    }];
    let mut state = AdaptiveQueue::default();
    let mut queue = RollingWriteQueue::new(
        &rx,
        &mut state,
        crate::daemon::file_service::BatchPolicy::default(),
        drive,
    );
    let mut next = |volume: &LtfsVolume<'_>,
                    batch,
                    start: &crate::ltfs::volume::BodyBatchStart,
                    admissions: &[BodyAppendAdmission],
                    attributes| {
        let Some(write) =
            queue.take_ready_with_member_limit(&group, admissions[0].group_file_limit(), |_| true)
        else {
            return Ok(None);
        };
        let intent = &inputs[admissions.len()].0;
        assert_eq!(write.request, intent.request());
        assert_eq!(
            volume.append_position(),
            admissions.last().unwrap().end_block()
        );
        write.body.prime_direct().unwrap();
        futures_executor::block_on(async {
            assert_eq!(
                catalog
                    .active_upload_progress(&intent.request(), route)
                    .await
                    .unwrap(),
                ActiveUploadProgress::Ready
            );
            for prior in &inputs[..admissions.len()] {
                assert_eq!(
                    catalog
                        .active_upload_progress(&prior.0.request(), route)
                        .await
                        .unwrap(),
                    ActiveUploadProgress::Pending
                );
            }
            let upload = ActiveMediaUpload {
                intent: intent.clone(),
                source: write.body.media_source(),
            };
            let prepared = prepare_rolling_upload(
                catalog, volume, route, batch, start, admissions, &upload, attributes,
            )
            .await?;
            assert_eq!(
                catalog
                    .extend_active_deferred_group(admissions, &prepared.admission)
                    .await
                    .unwrap(),
                PublishOutcome::Registered
            );
            assert_eq!(
                catalog
                    .active_upload_progress(&intent.request(), route)
                    .await
                    .unwrap(),
                ActiveUploadProgress::Pending
            );
            group.push(write);
            Ok(Some(prepared))
        })
    };
    let (_, _, versions) = Box::pin(append_deferred_active_group(
        catalog,
        volume,
        route,
        &uploads,
        8 << 20,
        Some(&mut next),
        None,
        || {},
    ))
    .await
    .unwrap();
    assert_eq!(versions, vec![1; inputs.len()]);
    for producer in producers {
        producer.join().unwrap();
    }
    for (intent, _, _) in inputs {
        assert_eq!(
            catalog
                .active_upload_result(&intent.request(), route)
                .await
                .unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    }
}

#[cfg(test)]
pub(crate) async fn fixture_stream_commit(
    catalog: &ManagedCatalog,
    volume: LtfsVolume<'_>,
    intent: ActiveFileIntent,
    data: bytes::Bytes,
    route: crate::managed_catalog::ActiveLibraryRoute,
    range_mode: bool,
) {
    use crate::daemon::executor::write_queue::WriteBody;
    let (body, sender) = WriteBody::stream();
    let ContentDigest::Sha256(expected) = intent.expected_digest else {
        unreachable!()
    };
    let producer = std::thread::spawn(move || {
        // Exercise overflow on the first records and typical frame sizes
        // afterwards. Both sizes cross physical and digest boundaries.
        let size = data.len() as u64;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async move {
                let body = if range_mode {
                    crate::daemon::http::catalog::fixture_range_body(data)
                } else {
                    let mut data = data;
                    let frames = std::iter::from_fn(move || {
                        let len = if size - (data.len() as u64) < 2 << 20 {
                            2039
                        } else {
                            65539
                        };
                        (!data.is_empty())
                            .then(|| Ok::<_, std::io::Error>(data.split_to(len.min(data.len()))))
                    });
                    axum::body::Body::from_stream(futures_util::stream::iter(frames))
                };
                crate::daemon::http::receive_stream(
                    body,
                    sender,
                    size,
                    expected,
                    std::time::Duration::from_secs(30),
                )
                .await
                .unwrap();
            });
    });
    body.prime_direct().unwrap();
    let file_id = intent.file_id;
    let uploads = [ActiveMediaUpload {
        intent,
        source: body.media_source(),
    }];
    let commit = Box::pin(commit_active_drive_media_batch(
        catalog,
        volume,
        Uuid::new_v4(),
        &uploads,
        8 << 20,
    ))
    .await
    .unwrap();
    producer.join().unwrap();
    assert_eq!(
        catalog
            .active_upload_progress(&uploads[0].intent.request(), route)
            .await
            .unwrap(),
        crate::managed_catalog::ActiveUploadProgress::Pending
    );
    let node = commit
        .volume
        .index()
        .find_file(&commit.physical_paths[&file_id])
        .unwrap();
    assert_eq!(node.length, uploads[0].intent.expected_size);
    for key in [
        crate::ltfs::index::XATTR_MD5,
        crate::ltfs::index::XATTR_SHA256,
    ] {
        assert!(node.xattrs.iter().any(|attr| attr.key == key));
    }
    Box::pin(publish_active_drive_media_batch(catalog, commit))
        .await
        .unwrap();
}

async fn commit_active_media_batch_in<'a>(
    catalog: &ManagedCatalog,
    mut volume: LtfsVolume<'a>,
    batch_id: Uuid,
    uploads: &[ActiveMediaUpload],
    max_attributes_bytes: usize,
    allow_body_admission: bool,
) -> Result<ActiveMediaCommit<'a>> {
    if max_attributes_bytes == 0 {
        return Err(TapeError::Catalog("覆盖属性字节预算必须大于零".into()));
    }
    let previous = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
    let volume_id = previous.volume_uuid;
    let physical_paths = paths_for_batch(volume_id, previous.generation, batch_id, uploads)?;
    #[cfg(feature = "hardware-fault-tests")]
    let test_gate = s4_gate::arm_from_environment(previous, batch_id, uploads)?;
    let serial = &uploads[0].intent.library_serial;
    let observed = catalog
        .observed_active_volume_index(serial, volume_id)
        .await
        .map_err(|error| catalog_error("核对已观察索引", error))?;
    if observed != previous {
        return Err(TapeError::Catalog(
            "FDB 已观察索引与当前受 PR 保护的介质不一致".into(),
        ));
    }

    // The actor executes policy tasks between complete media requests. Check
    // the same authoritative pool before reserving or appending any bytes.
    let route = catalog
        .active_library_route(serial)
        .await
        .map_err(|error| catalog_error("写前查询活动路由", error))?
        .ok_or_else(|| TapeError::NotReady("活动带库不存在".into()))?;
    let pool_id = uploads[0]
        .intent
        .pool_id
        .ok_or_else(|| TapeError::Catalog("写入缺少池身份".into()))?;
    for upload in uploads {
        catalog
            .check_active_upload_intent_gate(route, &upload.intent)
            .await
            .map_err(|error| pool_gate_error("写前池屏障", pool_id, error))?;
    }
    require_media_io(
        catalog,
        serial,
        route,
        uploads[0].intent.owner_epoch,
        volume_id,
    )
    .await?;
    let pool = catalog
        .active_pool_for_route(serial, route, pool_id)
        .await
        .map_err(|error| catalog_error("写前查询池策略", error))?
        .ok_or_else(|| TapeError::Catalog("写入池不存在".into()))?;
    let count = catalog
        .active_volume_file_count(serial, route, uploads[0].intent.owner_epoch, volume_id)
        .await
        .map_err(|error| catalog_error("写前核对卷文件数", error))?;
    if count != index_file_count(volume.index()) {
        return Err(TapeError::Catalog("卷文件数与核验后的介质索引不符".into()));
    }
    let added = physical_paths
        .iter()
        .filter(|path| volume.index().find_file(path).is_none())
        .count() as u64;
    if count >= pool.file_limit || count.checked_add(added).is_none_or(|n| n > pool.file_limit) {
        return Err(TapeError::NotReady("目标卷已达到池文件数上限".into()));
    }

    for upload in uploads {
        if catalog
            .has_s3_upload_parents(&upload.intent.request())
            .await
            .map_err(|error| catalog_error("查询 S3 隐含目录计划", error))?
            && uploads.len() != 1
        {
            return Err(TapeError::Catalog("S3 隐含目录批次必须绑定一个对象".into()));
        }
        catalog
            .check_s3_volume_parents(&upload.intent, volume.index())
            .await
            .map_err(|error| catalog_error("核对 S3 隐含目录的卷基线", error))?;
    }
    let replacements =
        capture_replacement_metadata(catalog, route, uploads, max_attributes_bytes).await?;
    let mut files = Vec::with_capacity(uploads.len());
    for ((upload, path), metadata) in uploads.iter().zip(&physical_paths).zip(replacements) {
        let body = if allow_body_admission
            && uploads.len() == 1
            && volume.block_size() as usize == crate::tape::commands::BATCH_RECORD_BYTES
            && BodyAppendAdmission::eligible(&upload.intent)
        {
            Some(
                BodyAppendAdmission::new(
                    route,
                    batch_id,
                    &volume.body_append_start()?,
                    &upload.intent,
                )
                .map_err(|error| catalog_error("正文原范围准入", error))?,
            )
        } else {
            None
        };
        if upload.source.is_direct() && body.is_none() {
            return Err(TapeError::Catalog("流式 PUT 缺少精确正文范围准入".into()));
        }
        upload.source.require_live()?;
        let reserved = match &body {
            Some(body) => catalog.reserve_active_body_file(&upload.intent, body).await,
            None => catalog.reserve_active_file(&upload.intent).await,
        };
        expect_outcome(
            "写前预约",
            reserved.map_err(|error| pool_gate_error("写前预约", pool_id, error))?,
            &[PublishOutcome::Registered],
        )?;
        let (reader, first) = match upload.source.direct() {
            Some(body) => body.open_transfer()?,
            None => (upload.source.open_body()?, None),
        };
        let mut spool = UploadChunkDigests::new(
            reader,
            upload.intent.expected_size,
            upload.intent.expected_digest,
        );
        let batch_cap_mib = write_batch_cap_mib();
        // S3 streams do not know MD5 until EOF. Compute it on the exact
        // written bytes even when no Content-MD5 header was supplied.
        let original_hashes = volume.hash_policy();
        if upload.source.is_direct() {
            volume.set_hash_policy(crate::ltfs::volume::HashPolicy {
                md5: true,
                sha256: true,
            });
        }
        let digests = if (first.is_some()
            || upload.intent.expected_size >= upload_prefetch::PREFETCH_MIN_BYTES)
            && (volume.block_size() as usize) <= 8 << 20
        {
            let record = volume.block_size();
            let fixed = crate::ltfs::volume::managed_write_batch_bytes(
                record,
                upload.intent.expected_size,
                batch_cap_mib,
            );
            upload_prefetch::append(
                spool,
                upload.source.direct(),
                record as usize,
                fixed,
                first,
                |reader| {
                    volume.append_managed_blocks(
                        path,
                        reader,
                        metadata.as_ref(),
                        upload.intent.expected_size,
                        batch_cap_mib,
                    )
                },
            )?
        } else {
            volume.append_managed_file(
                path,
                &mut spool,
                metadata.as_ref(),
                upload.intent.expected_size,
                batch_cap_mib,
            )?;
            spool
                .finish()
                .map_err(|error| catalog_error("确认上传分块摘要", error))?
        };
        volume.set_hash_policy(original_hashes);
        upload.source.require_live()?;
        let prepared = prepare_active_file(&volume, path, &upload.intent)
            .map_err(|error| catalog_error("核对物理收据", error))?;
        let completed = match &body {
            Some(body) => {
                let proof = body.require_written(&volume, path, &prepared.receipt)?;
                catalog.complete_active_body_file(proof, &digests).await
            }
            None => {
                catalog
                    .complete_active_file_with_digests(&prepared.receipt, &digests)
                    .await
            }
        };
        expect_outcome(
            "升级物理收据",
            completed.map_err(|error| catalog_error("升级物理收据", error))?,
            &[PublishOutcome::Registered],
        )?;
        files.push(prepared);
    }

    let receipts: Vec<CommitReceipt> = files.iter().map(|file| file.receipt.clone()).collect();
    let parent_evidence = if let [receipt] = receipts.as_slice() {
        catalog
            .capture_s3_parent_evidence(receipt, batch_id, volume.staged_index())
            .await
            .map_err(|error| catalog_error("捕获 S3 隐含目录的索引证明", error))?
    } else {
        None
    };
    let staged = if let Some(evidence) = &parent_evidence {
        catalog
            .stage_active_batch_with_s3_parents(batch_id, &receipts[0], evidence)
            .await
    } else {
        catalog.stage_active_batch(batch_id, &receipts).await
    };
    expect_outcome(
        "封存写入批次",
        staged.map_err(|error| catalog_error("封存写入批次", error))?,
        &[
            ActiveBatchOutcome::Staged,
            ActiveBatchOutcome::AlreadyStaged,
        ],
    )?;
    volume.sync_batch()?;
    let actual_eod = if allow_body_admission {
        Some(volume.confirm_drive_tail()?)
    } else {
        None
    };
    let current = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
    if let [receipt] = receipts.as_slice() {
        catalog
            .verify_s3_parent_evidence(receipt, batch_id, volume.index())
            .await
            .map_err(|error| catalog_error("核对 S3 隐含目录实际提交", error))?;
    }
    #[cfg(feature = "hardware-fault-tests")]
    if let Some(gate) = test_gate {
        gate.after_s4(current)?;
    }
    expect_outcome(
        "登记已提交索引",
        catalog
            .record_active_volume_index_with_tail(
                serial,
                uploads[0].intent.owner_epoch,
                volume_id,
                batch_id,
                previous,
                current,
                index_file_count(volume.index()),
                actual_eod,
            )
            .await
            .map_err(|error| catalog_error("登记已提交索引", error))?,
        &[
            ActiveIndexOutcome::Recorded,
            ActiveIndexOutcome::AlreadyRecorded,
        ],
    )?;
    Ok(ActiveMediaCommit {
        volume,
        batch_id,
        previous,
        current,
        files,
        physical_paths: uploads
            .iter()
            .zip(physical_paths)
            .map(|(upload, path)| (upload.intent.file_id, path))
            .collect(),
    })
}

async fn stage_required_read_layouts<'a>(
    catalog: &ManagedCatalog,
    volume: &mut LtfsVolume<'_>,
    batch: Uuid,
    mut files: impl Iterator<Item = &'a PreparedActiveFile>,
    paths: &HashMap<Uuid, String>,
) -> Result<()> {
    let first = files
        .next()
        .ok_or_else(|| TapeError::Catalog("正文布局发布批次为空".into()))?;
    let receipt = &first.receipt;
    let serial = &receipt.library_serial;
    let owner = receipt.owner_epoch;
    let source = CommittedLayoutSource::new(volume)
        .map_err(|error| catalog_error("核对已提交正文布局", error))?;
    expect_outcome(
        "声明正文布局要求",
        catalog
            .require_observed_active_body_layouts(
                serial,
                owner,
                receipt.volume_id,
                receipt.volume_generation,
                batch,
            )
            .await
            .map_err(|error| catalog_error("声明正文布局要求", error))?,
        &[
            ActivePreparationOutcome::Prepared,
            ActivePreparationOutcome::AlreadyPrepared,
        ],
    )?;
    for file in std::iter::once(first).chain(files) {
        if file.receipt.content_digest == ContentDigest::Unknown {
            return Err(TapeError::ReadIntegrity("已提交对象缺少正文摘要"));
        }
        let layout = source
            .prepared(layout_path(paths, file)?, file)
            .map_err(|error| catalog_error("提取已提交正文布局", error))?
            .ok_or(TapeError::ReadIntegrity("已提交对象缺少可发布的正文布局"))?;
        catalog
            .stage_observed_body_layout(serial, owner, batch, &layout)
            .await
            .map_err(|error| catalog_error("持久化已提交正文布局", error))?;
    }
    Ok(())
}

/// Finish the observed S4 batch while the same owner still holds the PR. Each
/// FDB step is idempotent; after a failure the next fenced owner resumes from
/// durable batch, index and page records rather than appending again.
pub async fn publish_active_media_batch<'a>(
    catalog: &ManagedCatalog,
    committed: ActiveMediaCommit<'a>,
) -> Result<ActiveMediaCommit<'a>> {
    publish_active_media_batch_in(catalog, committed, 1).await
}

pub(in crate::daemon) async fn publish_active_drive_media_batch<'a>(
    catalog: &ManagedCatalog,
    committed: ActiveMediaCommit<'a>,
) -> Result<ActiveMediaCommit<'a>> {
    publish_active_media_batch_in(catalog, committed, 4).await
}

async fn publish_active_media_batch_in<'a>(
    catalog: &ManagedCatalog,
    mut committed: ActiveMediaCommit<'a>,
    materialization_width: usize,
) -> Result<ActiveMediaCommit<'a>> {
    let current = ActiveIndexIdentity::from(committed.volume.verified_committed_index_construct()?);
    if current != committed.current {
        return Err(TapeError::Catalog(
            "FDB 活动发布时介质索引身份已经改变".into(),
        ));
    }
    let first = committed
        .files
        .first()
        .ok_or_else(|| TapeError::Catalog("FDB 活动发布批次为空".into()))?;
    let receipt = first.receipt.clone();
    let serial = receipt.library_serial.as_str();
    let volume = receipt.volume_id;
    let generation = receipt.volume_generation;
    let owner_epoch = receipt.owner_epoch;
    let observed = catalog
        .observed_active_volume_index(serial, volume)
        .await
        .map_err(|error| catalog_error("发布前核对索引", error))?;
    if observed != current {
        return Err(TapeError::Catalog(
            "FDB 活动发布时已观察索引与介质不一致".into(),
        ));
    }

    stage_required_read_layouts(
        catalog,
        &mut committed.volume,
        committed.batch_id,
        committed.files.iter(),
        &committed.physical_paths,
    )
    .await?;

    committed
        .files
        .sort_by_key(|file| (file.receipt.request_epoch, file.receipt.operation_id));
    for file in &committed.files {
        expect_outcome(
            "准备已观察文件",
            catalog
                .prepare_observed_active_file(
                    serial,
                    owner_epoch,
                    committed.batch_id,
                    &file.receipt,
                    &file.attributes,
                )
                .await
                .map_err(|error| catalog_error("准备已观察文件", error))?,
            &[
                ActivePreparationOutcome::Prepared,
                ActivePreparationOutcome::AlreadyPrepared,
            ],
        )?;
    }
    let pages = committed.files.chunks(128).count();
    for page in 0..pages {
        expect_outcome(
            "准备批次页",
            catalog
                .mark_observed_active_batch_page_prepared(
                    serial,
                    owner_epoch,
                    volume,
                    generation,
                    committed.batch_id,
                    page as u16,
                )
                .await
                .map_err(|error| catalog_error("准备批次页", error))?,
            &[
                ActivePreparationOutcome::Prepared,
                ActivePreparationOutcome::AlreadyPrepared,
            ],
        )?;
    }
    expect_outcome(
        "封存准备批次",
        catalog
            .seal_observed_active_preparation(
                serial,
                owner_epoch,
                volume,
                generation,
                committed.batch_id,
            )
            .await
            .map_err(|error| catalog_error("封存准备批次", error))?,
        &[
            ActivePreparationOutcome::Prepared,
            ActivePreparationOutcome::AlreadyPrepared,
        ],
    )?;
    if ActiveIndexIdentity::from(committed.volume.verified_committed_index_construct()?)
        != committed.current
    {
        return Err(TapeError::Catalog("FDB 活动发布前介质索引已改变".into()));
    }
    expect_outcome(
        "发布已观察批次",
        catalog
            .publish_observed_active_batch(
                serial,
                owner_epoch,
                volume,
                generation,
                committed.batch_id,
            )
            .await
            .map_err(|error| catalog_error("发布已观察批次", error))?,
        &[
            ActivePublicationOutcome::Published,
            ActivePublicationOutcome::AlreadyPublished,
        ],
    )?;
    for (page, files) in committed.files.chunks(128).enumerate() {
        let page = page as u16;
        expect_outcome(
            "终结发布页",
            catalog
                .finalize_published_active_batch_page(
                    serial,
                    owner_epoch,
                    volume,
                    generation,
                    committed.batch_id,
                    page,
                )
                .await
                .map_err(|error| catalog_error("终结发布页", error))?,
            &[
                ActiveFinalizationOutcome::Finalized,
                ActiveFinalizationOutcome::AlreadyFinalized,
            ],
        )?;
        materialize_published_page(files, materialization_width, |file| {
            catalog.materialize_published_active_file(
                serial,
                owner_epoch,
                committed.batch_id,
                page,
                &file.receipt,
            )
        })
        .await?;
        expect_outcome(
            "完成归并页",
            catalog
                .finish_materialized_active_batch_page(
                    serial,
                    owner_epoch,
                    volume,
                    generation,
                    committed.batch_id,
                    page,
                )
                .await
                .map_err(|error| catalog_error("完成归并页", error))?,
            &[
                ActiveCompactionOutcome::Completed,
                ActiveCompactionOutcome::AlreadyCompleted,
            ],
        )?;
    }
    expect_outcome(
        "封存归并批次",
        catalog
            .seal_materialized_active_batch(
                serial,
                owner_epoch,
                volume,
                generation,
                committed.batch_id,
            )
            .await
            .map_err(|error| catalog_error("封存归并批次", error))?,
        &[
            ActiveCompactionOutcome::Completed,
            ActiveCompactionOutcome::AlreadyCompleted,
        ],
    )?;
    for page in 0..pages {
        expect_outcome(
            "清理归并页",
            catalog
                .cleanup_materialized_active_batch_page(
                    serial,
                    owner_epoch,
                    volume,
                    generation,
                    committed.batch_id,
                    page as u16,
                )
                .await
                .map_err(|error| catalog_error("清理归并页", error))?,
            &[
                ActiveCompactionOutcome::Completed,
                ActiveCompactionOutcome::AlreadyCompleted,
            ],
        )?;
    }
    Ok(committed)
}

async fn materialize_published_page<'a, T: 'a, F>(
    files: &'a [T],
    width: usize,
    materialize: impl Fn(&'a T) -> F,
) -> Result<()>
where
    F: std::future::Future<Output = crate::managed_catalog::Result<ActiveMaterializationOutcome>>,
{
    let require_materialized = |result: crate::managed_catalog::Result<_>| {
        expect_outcome(
            "归并已发布文件",
            result.map_err(|error| catalog_error("归并已发布文件", error))?,
            &[
                ActiveMaterializationOutcome::Materialized,
                ActiveMaterializationOutcome::AlreadyMaterialized,
            ],
        )
    };
    for group in files.chunks(width) {
        let mut requests = group.iter().map(&materialize);
        if group.len() == 1 {
            require_materialized(requests.next().expect("singleton group").await)?;
        } else {
            // Drain every started transaction before returning an error.
            for result in futures_util::future::join_all(requests).await {
                require_materialized(result)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod sealed_full_audit_tests {
    use super::*;
    use crate::ltfs::index::{DirectoryNode, FileNode};

    #[tokio::test]
    async fn materialization_error_drains_the_started_group_without_starting_the_next() {
        for catalog_failure in [false, true] {
            let issued = std::cell::Cell::new(0_u16);
            let completed = std::cell::Cell::new(0_u16);
            let in_flight = std::cell::Cell::new(0);
            let peak = std::cell::Cell::new(0);
            let result = materialize_published_page(&[0, 1, 2, 3, 4, 5, 6, 7], 4, |&item| {
                let (issued, completed, in_flight, peak) = (&issued, &completed, &in_flight, &peak);
                async move {
                    let bit = 1 << item;
                    issued.set(issued.get() | bit);
                    in_flight.set(in_flight.get() + 1);
                    peak.set(peak.get().max(in_flight.get()));
                    tokio::task::yield_now().await;
                    completed.set(completed.get() | bit);
                    in_flight.set(in_flight.get() - 1);
                    if item != 0 {
                        Ok(ActiveMaterializationOutcome::Materialized)
                    } else if catalog_failure {
                        Err(crate::managed_catalog::CatalogError::Incomplete)
                    } else {
                        Ok(ActiveMaterializationOutcome::StaleOwner)
                    }
                }
            })
            .await;
            assert!(result.is_err());
            assert_eq!(issued.get(), 0b1111);
            assert_eq!(completed.get(), 0b1111);
            assert_eq!(peak.get(), 4);
            assert_eq!(in_flight.get(), 0);
        }
    }

    #[test]
    fn batch_preflight_rejects_cross_pool_before_any_reservation() {
        let intent = ActiveFileIntent {
            barcode_constraint: None,
            namespace: Uuid::new_v4(),
            parent: Uuid::new_v4(),
            parent_path: b"/".to_vec(),
            name: b"a".to_vec(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            library_serial: "SIM".into(),
            pool_id: Some(Uuid::new_v4()),
            owner_epoch: 100,
            volume_id: Uuid::new_v4(),
            volume_generation: 2,
            volume_scan_id: Uuid::new_v4(),
            expected_size: 3,
            expected_digest: crate::managed_catalog::ContentDigest::Sha256(
                Sha256::digest(b"one").into(),
            ),
        };
        let mut other = intent.clone();
        other.pool_id = Some(Uuid::new_v4());
        other.name = b"b".to_vec();
        other.file_id = Uuid::new_v4();
        other.operation_id = Uuid::new_v4();
        let mut uploads = [
            ActiveMediaUpload {
                intent: intent.clone(),
                source: PathBuf::new().into(),
            },
            ActiveMediaUpload {
                intent: other,
                source: PathBuf::new().into(),
            },
        ];
        let batch = Uuid::new_v4();
        assert!(paths_for_batch(intent.volume_id, 1, batch, &uploads).is_err());
        uploads[1].intent.pool_id = intent.pool_id;
        assert_eq!(
            paths_for_batch(intent.volume_id, 1, batch, &uploads).unwrap(),
            ["/a", "/b"]
        );
    }

    fn file(path: &str, uid: u64, length: u64) -> IndexEntry {
        IndexEntry::File {
            path: path.into(),
            node: FileNode {
                name: path.rsplit('/').next().unwrap().into(),
                length,
                meta: crate::ltfs::index::NodeMeta {
                    file_uid: uid,
                    ..Default::default()
                },
                ..Default::default()
            },
        }
    }

    fn root() -> IndexEntry {
        IndexEntry::Directory {
            path: String::new(),
            node: DirectoryNode::default(),
        }
    }

    #[test]
    fn disk_comparison_accepts_one_sealed_change_among_many_files() {
        let mut audit = SealedFullAudit::new(&[("/dir/f4999".into(), 5000)]).unwrap();
        audit.record_previous(root()).unwrap();
        for n in 0..5000 {
            audit
                .record_previous(file(&format!("dir/f{n}"), n + 1, 1))
                .unwrap();
        }
        audit.check_current(root()).unwrap();
        for n in 0..5000 {
            audit
                .check_current(file(
                    &format!("dir/f{n}"),
                    n + 1,
                    if n == 4999 { 2 } else { 1 },
                ))
                .unwrap();
        }
        let path = audit.path.clone();
        audit.finish().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn disk_comparison_rejects_unsealed_metadata_change_and_missing_file() {
        let mut audit = SealedFullAudit::new(&[("/dir/f1".into(), 2)]).unwrap();
        audit.record_previous(root()).unwrap();
        audit.record_previous(file("dir/f0", 1, 1)).unwrap();
        audit.record_previous(file("dir/f1", 2, 1)).unwrap();
        audit.check_current(root()).unwrap();
        assert!(audit.check_current(file("dir/f0", 1, 2)).is_err());

        let mut audit = SealedFullAudit::new(&[]).unwrap();
        audit.record_previous(root()).unwrap();
        audit.record_previous(file("dir/f0", 1, 1)).unwrap();
        audit.check_current(root()).unwrap();
        assert!(audit.finish().is_err());
    }

    #[test]
    fn disk_comparison_accepts_replacement_with_new_file_uid() {
        let mut audit = SealedFullAudit::new(&[("/replaced".into(), 8)]).unwrap();
        audit.record_previous(root()).unwrap();
        audit.record_previous(file("replaced", 7, 1)).unwrap();
        audit.check_current(root()).unwrap();
        audit.check_current(file("replaced", 8, 2)).unwrap();
        audit.finish().unwrap();
    }
}

#[cfg(test)]
pub(crate) async fn fixture_segments(
    c: &ManagedCatalog,
    volume: LtfsVolume<'_>,
    device: &dyn crate::scsi::transport::ScsiTransport,
    intent: ActiveFileIntent,
    data: Vec<u8>,
    route: crate::managed_catalog::ActiveLibraryRoute,
    reset: impl Fn(),
) {
    use crate::managed_catalog::{Segment, SegmentedUpload};
    use sha2::{Digest, Sha256};
    let step = 4 << 20;
    let batch = Uuid::new_v4();
    let previous = ActiveIndexIdentity::from(volume.committed_index_construct());
    let start = volume.append_position();
    let path = intent.ltfs_path().unwrap();
    let mut upload = SegmentedUpload::begin(c, volume, route, batch, &intent, step)
        .await
        .unwrap();
    for (i, bytes) in data.chunks(step as usize).enumerate() {
        let offset = i as u64 * step;
        let range = format!(
            "bytes {}-{}/{}",
            offset,
            offset + bytes.len() as u64 - 1,
            data.len()
        );
        let part = Segment::parse(
            &range,
            bytes.len() as u64,
            intent.expected_size,
            i as u64 + 1,
            Sha256::digest(bytes).into(),
        )
        .unwrap();
        if i == 1 {
            assert!(
                upload
                    .interrupt_after_barrier(c, part, bytes)
                    .await
                    .is_err()
            );
            assert_eq!(
                SegmentedUpload::progress(c, &intent).await.unwrap(),
                (step, true)
            );
            upload = SegmentedUpload::resume(c, device, &intent).await.unwrap();
        } else {
            upload = upload.append(c, part, bytes).await.unwrap();
        }
        let confirmed = offset + bytes.len() as u64;
        assert_eq!(
            SegmentedUpload::progress(c, &intent).await.unwrap(),
            (confirmed, false)
        );
        assert_eq!(
            c.active_upload_result(&intent.request(), route)
                .await
                .unwrap(),
            None
        );
        if i == 0 {
            drop(upload);
            reset();
            assert!(c.cancel_active_file_reservation(&intent).await.is_err());
            upload = SegmentedUpload::resume(c, device, &intent).await.unwrap();
            // A lost segment receipt can be replayed with no input or WRITE.
            upload = upload.append(c, part, std::io::empty()).await.unwrap();
        }
    }
    drop(upload);
    let upload = SegmentedUpload::resume(c, device, &intent).await.unwrap();
    let (mut volume, admission, chunks) = upload.finish(c).await.unwrap();
    assert_eq!(
        volume.append_position(),
        start + intent.expected_size.div_ceil(512 << 10)
    );
    let expected: Vec<[u8; 32]> = data
        .chunks(2 << 20)
        .map(|d| Sha256::digest(d).into())
        .collect();
    assert_eq!(chunks, expected);
    let prepared = prepare_active_file(&volume, &path, &intent).unwrap();
    let proof = admission
        .require_written(&volume, &path, &prepared.receipt)
        .unwrap();
    assert_eq!(
        c.complete_active_body_file(proof, &chunks).await.unwrap(),
        PublishOutcome::Registered
    );
    assert_eq!(
        c.stage_active_batch(batch, std::slice::from_ref(&prepared.receipt))
            .await
            .unwrap(),
        ActiveBatchOutcome::Staged
    );
    volume.sync_batch().unwrap();
    let eod = volume.confirm_drive_tail().unwrap();
    let current = ActiveIndexIdentity::from(volume.verified_committed_index_construct().unwrap());
    c.record_active_volume_index_with_tail(
        &intent.library_serial,
        intent.owner_epoch,
        intent.volume_id,
        batch,
        previous,
        current,
        index_file_count(volume.index()),
        Some(eod),
    )
    .await
    .unwrap();
    let final_path = path.clone();
    let commit = ActiveMediaCommit {
        volume,
        batch_id: batch,
        previous,
        current,
        files: vec![prepared],
        physical_paths: HashMap::from([(intent.file_id, path)]),
    };
    Box::pin(publish_active_drive_media_batch(c, commit))
        .await
        .unwrap();
    let mounted = LtfsVolume::mount(device).unwrap();
    let mut readback = Vec::new();
    mounted
        .read_file_to_writer(&final_path, &mut readback)
        .unwrap();
    assert_eq!(readback.len(), data.len());
    assert!(readback == data, "跨段读回内容不一致");
}
