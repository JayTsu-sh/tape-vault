//! LTFS Volume：mount / list / read / append / commit 的高层封装。
//!
//! 约束：
//! - 必须先 `mkltfs::mkltfs(&device)` 初始化介质（或对方工具已初始化过）。
//! - `LtfsVolume::mount` 读 P0 的 label + index，把整棵目录树加载到内存。
//! - `append_file` 把 reader 的数据流追加到 P1 EOD，在内存 index 里记录 extent。
//!   数据尚未承诺持久化；`sync()` 写 DP 索引并更新 VCI，`commit()` 还补齐 IP。
//! - 提交失败后冻结卷；重新挂载依据介质判断结果，不能假定失败就回到旧 generation。
//!
//! **磁带布局**（LTO，两 partition 模式）
//! ```text
//! P0 (index)    : [VOL1][FM][Label][FM][FM][Index][FM][EOD]
//! P1 (data)     : [VOL1][FM][Label][FM][data....][FM][Index_gen_k][FM]
//!                                                [data....][FM][Index_gen_k+1][FM]
//!                                                ... EOD
//! ```

use std::io::{Read, Write};

use bytes::{Bytes, BytesMut};
use log::{debug, info, warn};
use md5::{Digest, Md5};
use sha2::Sha256;

use crate::error::{Result, TapeError};
use crate::tape::commands::TapeDrive;

use super::index::{
    DirectoryNode, Extent, FileNode, IndexLocation, LtfsIndex, NodeMeta, XATTR_MD5, XATTR_SHA256,
    Xattr,
};
use super::label::LtfsLabel;
use super::mam::{Mam, VolumeCoherencyInfo};
use super::recovery::{self, RecoveryBudget, RecoveryReport};

/// 回收或覆盖携带的逻辑文件属性；源卷 UID 不复用，不携带 extent 或旧副本的位置。
#[derive(Debug, Clone)]
pub(crate) struct FileMetadata {
    pub meta: NodeMeta,
    pub xattrs: Vec<Xattr>,
}

impl FileMetadata {
    /// 内容覆盖保留扩展属性，时间与普通新写入一致；UID 和摘要在落带时重建。
    pub(crate) fn replacement(xattrs: Vec<Xattr>) -> Self {
        let now = crate::ltfs::label::ltfs_time_now();
        Self {
            meta: NodeMeta {
                creation_time: now.clone(),
                change_time: now.clone(),
                modify_time: now.clone(),
                access_time: now.clone(),
                backup_time: now,
                ..Default::default()
            },
            xattrs,
        }
    }
}

impl From<&DirectoryNode> for FileMetadata {
    fn from(node: &DirectoryNode) -> Self {
        Self {
            meta: node.meta.clone(),
            xattrs: node.xattrs.clone(),
        }
    }
}

impl From<&FileNode> for FileMetadata {
    fn from(node: &FileNode) -> Self {
        Self {
            meta: node.meta.clone(),
            xattrs: node.xattrs.clone(),
        }
    }
}

/// P0 / P1 起始块布局常量（与 `mkltfs` 生成的结构一一对应）。
pub const VOL1_BLOCK: u64 = 0;
pub const LABEL_BLOCK: u64 = 2;
/// 内容区首块：紧跟标签构造（VOL1, FM, 卷标, FM）。
pub const P1_DATA_START: u64 = 4;
/// 新分区上第一个索引记录的块号。Index Construct 是"文件标记 + 索引 + 文件标记"
/// （LTFS 2.5.1 §5.2.3），所以块 4 是开头文件标记，索引从块 5 起。
/// IBM LTFS 按这个结构反向找索引，少了开头文件标记它就读不到。
pub const FIRST_INDEX_BLOCK: u64 = 5;
/// IP 上索引的固定位置：每次提交从内容区首块重写整个 Index Construct。
pub const P0_INDEX_BLOCK: u64 = FIRST_INDEX_BLOCK;

/// 默认块大小（字节）。LTFS 常用 512 KiB，可被 mkltfs 覆写。
pub const DEFAULT_BLOCK_SIZE: u32 = 512 * 1024;

/// Exact physical index construct that backs the published LTFS view. For an
/// incremental commit this digest belongs to the delta XML, not a full index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommittedIndexConstruct {
    pub volume_uuid: uuid::Uuid,
    pub generation: u64,
    pub location: IndexLocation,
    pub sha256: [u8; 32],
    pub incremental: bool,
}

impl CommittedIndexConstruct {
    #[cfg(feature = "fdb")]
    fn matches_vci(&self, vci: &VolumeCoherencyInfo) -> bool {
        self.volume_uuid == vci.volume_uuid
            && self.generation == vci.generation
            && self.location.start_block == vci.block
    }

    fn recovered(candidate: &recovery::IndexCandidate) -> Self {
        Self {
            volume_uuid: candidate.index.volume_uuid,
            generation: candidate.index.generation,
            location: candidate.index.self_location,
            sha256: candidate.construct_sha256,
            incremental: candidate.index.incremental,
        }
    }
}

/// Exact immutable description of the planned Full constructs. Reconstructed
/// FDB bytes are a description, not a locally verified preparation token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeferredCheckpointDescription {
    pub base: CommittedIndexConstruct,
    pub dp: CommittedIndexConstruct,
    pub ip_sha256: [u8; 32],
    pub incremental_proof: Option<DeferredIncrementalProof>,
    pub body_end: u64,
    pub update_time: String,
    pub source_proof: [u8; 32],
    pub after_view: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeferredIncrementalProof {
    pub retained_ip: CommittedIndexConstruct,
    pub ip_update_time: String,
    pub materialized_sha256: [u8; 32],
}

impl DeferredCheckpointDescription {
    #[cfg(feature = "fdb")]
    pub(crate) fn target_ip(&self) -> CommittedIndexConstruct {
        CommittedIndexConstruct {
            location: IndexLocation {
                partition: super::label::PART_INDEX,
                start_block: P0_INDEX_BLOCK,
            },
            sha256: self.ip_sha256,
            ..self.dp
        }
    }

    pub(crate) fn updates_ip(&self) -> bool {
        self.ip_sha256 != [0; 32]
    }
}

/// A fresh catch-up borrows the exact mounted volume across the FDB seal.
/// A recorded plan alone can never confer this readback proof.
#[cfg(feature = "fdb")]
pub(crate) struct PreparedIpCatchup<'mount, 'device> {
    volume: &'mount mut LtfsVolume<'device>,
    original: &'mount DeferredIncrementalProof,
    description: DeferredCheckpointDescription,
    transport:
        Option<&'mount crate::managed_catalog::shared_records::SharedCheckpointTransport<'mount>>,
}

#[cfg(feature = "fdb")]
impl PreparedIpCatchup<'_, '_> {
    pub(crate) fn description(&self) -> &DeferredCheckpointDescription {
        &self.description
    }

    pub(crate) fn commit(
        self,
        recorded: &crate::managed_catalog::RecordedDeferredCheckpoint,
    ) -> Result<VerifiedDeferredCheckpoint> {
        if recorded.description() != &self.description {
            return Err(TapeError::ReadIntegrity("IP 追平封存计划与原 DP 核验不同"));
        }
        if let Some(transport) = self.transport {
            transport.require_unmodified_mount(self.volume.device)?;
            self.volume.verified_deferred_recovery_index_construct()?;
        }
        self.volume.recover_completed_deferred_checkpoint_inner(
            recorded,
            Some(self.original),
            None,
            self.transport,
            FullReadback::Standard,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedDeferredCheckpoint {
    #[cfg(feature = "fdb")]
    before_overwrite: Option<dp_first::PendingHomeIp>,
    description: DeferredCheckpointDescription,
    reservation: crate::scsi::reservation::ReservationKey,
}

impl std::ops::Deref for PreparedDeferredCheckpoint {
    type Target = DeferredCheckpointDescription;
    fn deref(&self) -> &Self::Target {
        &self.description
    }
}

impl PreparedDeferredCheckpoint {
    #[cfg(feature = "fdb")]
    pub(crate) fn checks_ip_before_overwrite(&self) -> bool {
        self.before_overwrite.is_some()
    }
    pub(crate) fn description(&self) -> &DeferredCheckpointDescription {
        &self.description
    }
    pub(crate) fn reservation(&self) -> crate::scsi::reservation::ReservationKey {
        self.reservation
    }
    #[cfg(test)]
    pub(crate) fn fixture_from_description(
        description: DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Self {
        Self {
            #[cfg(feature = "fdb")]
            before_overwrite: None,
            description,
            reservation,
        }
    }
    #[cfg(test)]
    pub(crate) fn fixture_corrupt_dp(&mut self) {
        self.description.dp.sha256[0] ^= 1;
    }
}

/// Local, non-persistent handoff. Yield may return the original paged
/// session. A completed periodic checkpoint can attest a read label.
/// The home proof is usable only with the same successful FDB settlement.
#[cfg(feature = "fdb")]
#[derive(Default)]
pub(crate) struct PagedCheckpointSession {
    pub(crate) original_home_writer: bool,
    pub(crate) pending: Option<Box<DeferredVolumeSession>>,
    pub(crate) read_label: Option<Box<CheckpointReadLabel>>,
    pub(crate) unload_end: Option<VerifiedUnloadEnd>,
}

#[cfg(feature = "fdb")]
enum FullReadback {
    Standard,
    IncrementalHome,
    // The exact old IP VCI may still be present after writing the target
    // even if the device has not changed its VCR.
    OrdinaryHome(CommittedIndexConstruct),
    Attested(crate::scsi::transport::PartitionRevision),
}

#[cfg(feature = "fdb")]
enum PairVerification {
    Indexes,
    LabelsAndIndexes,
    OriginalWriter,
}

#[cfg(feature = "fdb")]
enum ContinuousReadback<'a> {
    End,
    Pair,
    IncrementalHome {
        newly_sealed: bool,
        old_ip: Option<&'a CommittedIndexConstruct>,
    },
    PagedHome(&'a mut PagedCheckpointSession),
}

#[cfg(feature = "fdb")]
pub(crate) struct CheckpointReadLabel {
    label: LtfsLabel,
    device: String,
    index: CommittedIndexConstruct,
    vcr: Bytes,
    witness: SharedBodyEnd,
}

/// The lane stays pinned across the GET. Its original epoch is valid only
/// until the read itself starts positioning or changing block mode.
#[cfg(feature = "fdb")]
pub(crate) struct CheckpointReadLane<'a> {
    _pin: crate::scsi::transport::GuardedLaneScope<'a>,
    witness: SharedBodyEnd,
}

#[cfg(feature = "fdb")]
impl CheckpointReadLane<'_> {
    pub(crate) fn require_current(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> Result<()> {
        self.witness
            .check(device)
            .map_err(|_| TapeError::NotReady("顺序读准入期间检查点卷标见证失效".into()))
    }
}

#[cfg(feature = "fdb")]
impl CheckpointReadLabel {
    /// Consume only after the ordinary GET's current PR, FDB head and VCR
    /// checks. Keep sibling dispatch excluded until this read finishes.
    pub(crate) fn into_read<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
        head: crate::managed_catalog::ActiveLoadedVolumeHead,
        vcr: &[u8],
    ) -> Option<(LtfsLabel, CheckpointReadLane<'a>)> {
        if self.device != device.identity()
            || self.witness.reservation != key
            || self.label.volume_uuid != head.volume_id
            || head.index != self.index.into()
            || !super::mam::vcr_matches(&self.vcr, vcr)
        {
            return None;
        }
        let lane = device.pin_guarded_lane(self.witness.guarded_handle).ok()?;
        self.witness.check(device).ok()?;
        Some((
            self.label,
            CheckpointReadLane {
                _pin: lane,
                witness: self.witness,
            },
        ))
    }
}

/// Actual read-back confirmation after the complete original DP/IP checkpoint.
#[cfg(feature = "fdb")]
pub(crate) struct VerifiedDeferredCheckpoint {
    // Actual final position, separate from the verified DP append frontier.
    unload_position: Option<UnloadPosition>,
    description: DeferredCheckpointDescription,
    reservation: crate::scsi::reservation::ReservationKey,
    file_count: u64,
    dp_eod: u64,
}

#[cfg(feature = "fdb")]
impl VerifiedDeferredCheckpoint {
    pub(crate) fn check_partition_proof(&self) -> Result<()> {
        if let Some(UnloadPosition::Attested { dp_revision, .. }) = &self.unload_position {
            dp_revision.check()?;
        }
        Ok(())
    }

    pub(crate) fn into_unload_end(self, end: SharedBodyEnd) -> Option<VerifiedUnloadEnd> {
        Some(VerifiedUnloadEnd {
            end,
            position: self.unload_position?,
        })
    }

    pub(crate) fn description(&self) -> &DeferredCheckpointDescription {
        &self.description
    }
    pub(crate) fn reservation(&self) -> crate::scsi::reservation::ReservationKey {
        self.reservation
    }
    pub(crate) fn file_count(&self) -> u64 {
        self.file_count
    }
    pub(crate) fn dp_eod(&self) -> u64 {
        self.dp_eod
    }
    #[cfg(test)]
    pub(crate) fn fixture(
        description: DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        file_count: u64,
    ) -> Self {
        Self {
            unload_position: None,
            dp_eod: description.dp.location.start_block + 2,
            description,
            reservation,
            file_count,
        }
    }
}

#[cfg(feature = "fdb")]
struct DeferredRecoveryState {
    source_proof: [u8; 32],
    after_view: [u8; 32],
    reservation: crate::scsi::reservation::ReservationKey,
    device_epoch: Option<u64>,
    medium_token: Option<[u8; 32]>,
    physical_done: bool,
    /// Only a verified continuous DP incremental can lend its direct
    /// post-barrier sample to a later return on this very session.
    periodic_vcr: Option<[u8; 4]>,
    continuous: bool,
    group_count: u64,
    next_group: Option<u64>,
    execution_guard: Option<(u64, usize)>,
    guarded_handle: Option<uuid::Uuid>,
}

#[cfg(feature = "fdb")]
impl DeferredRecoveryState {
    fn checkpoint_end(&self, end_block: u64) -> SharedBodyEnd {
        SharedBodyEnd {
            reservation: self.reservation,
            end_block,
            session: self.device_epoch,
            medium: self.medium_token,
            execution: self.execution_guard,
            guarded_handle: self.guarded_handle,
        }
    }
}

/// Original position and current hardware reservation for a clean append.
#[cfg(feature = "fdb")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BodyBatchStart {
    pub index: CommittedIndexConstruct,
    pub partition: char,
    pub block_size: u32,
    pub block: u64,
    pub reservation: crate::scsi::reservation::ReservationKey,
}

/// Pinned original execution identity and exact read-side session transitions
/// for the isolated deferred shared producer. A new witness may never be
/// synthesized from a changed handle after the durable issue transaction.
#[cfg(feature = "fdb")]
pub(crate) struct DeferredSharedIssueGuard<'a> {
    device: &'a dyn crate::scsi::transport::ScsiTransport,
    _lane: crate::scsi::transport::GuardedLaneScope<'a>,
    handle: uuid::Uuid,
    execution: (u64, usize),
    medium: Option<[u8; 32]>,
    session: std::cell::Cell<u64>,
    original_session: u64,
}

#[cfg(feature = "fdb")]
impl DeferredSharedIssueGuard<'_> {
    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        let domain = if self.medium.is_some() {
            b"tape-rs/deferred-shared-issue-guard/1".as_slice()
        } else {
            b"tape-rs/deferred-shared-issue-guard-sg/1".as_slice()
        };
        Sha256::new()
            .chain_update(domain)
            .chain_update(self.execution.0.to_be_bytes())
            .chain_update((self.execution.1 as u64).to_be_bytes())
            .chain_update(self.handle.as_bytes())
            .chain_update(self.original_session.to_be_bytes())
            .chain_update(self.medium.as_ref().map_or(&[][..], |m| m.as_slice()))
            .finalize()
            .into()
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.device.execution_guard() != Some(self.execution)
            || self.device.guarded_handle_id() != Some(self.handle)
            || crate::scsi::transport::shared_medium_evidence(self.device)? != self.medium
            || self.device.session_epoch() != Some(self.session.get())
        {
            return Err(TapeError::ReadIntegrity("延迟共享原发令执行通道或代次改变"));
        }
        Ok(())
    }

    fn invoke_read(
        &self,
        cdb: &[u8],
        run: impl FnOnce() -> Result<crate::scsi::device::ScsiResult>,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.check()?;
        if !matches!(
            cdb.first(),
            Some(0x08 | 0x12 | 0x2b | 0x34 | 0x5e | 0x8c | 0x92)
        ) {
            return Err(TapeError::ReadIntegrity("延迟共享索引预核验命令不允许"));
        }
        let result = run()?;
        if result.status == 0 {
            crate::tape::commands::require_strict_deferred_response(&result, result.transferred)?;
        } else if !result.valid_transfer_count() {
            return Err(TapeError::ReadIntegrity("延迟共享预核验传输残差无效"));
        }
        // READ's expected FILEMARK/ILI completion may advance the session.
        // Every other non-GOOD result fails closed and cannot be retried.
        if result.status != 0
            && !(cdb[0] == 0x08
                && result.status == 2
                && result.sense.is_ok()
                && (result.sense.filemark || result.sense.ili))
        {
            return Err(TapeError::ReadIntegrity("延迟共享预核验命令响应不明"));
        }
        if crate::scsi::transport::changes_session(cdb) || result.status != 0 {
            self.session.set(
                self.session
                    .get()
                    .checked_add(1)
                    .ok_or(TapeError::ReadIntegrity("延迟共享执行代次溢出"))?,
            );
        }
        self.check()?;
        Ok(result)
    }
}

#[cfg(feature = "fdb")]
impl crate::scsi::transport::ScsiTransport for DeferredSharedIssueGuard<'_> {
    crate::scsi::transport::forward_fc_path!(device);
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<crate::scsi::device::ScsiResult> {
        self.invoke_read(cdb, || self.device.execute_no_data(cdb, timeout))
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        bytes: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.invoke_read(cdb, || self.device.execute_read(cdb, bytes, timeout))
    }
    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
        Err(TapeError::ReadIntegrity("延迟共享预核验禁止写入"))
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.device.execution_guard()
    }
    fn session_epoch(&self) -> Option<u64> {
        self.device.session_epoch()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.device.medium_change_token()
    }
}

/// The shared barrier's inner PR/position reads may not absorb a new
/// device epoch or medium token. Each individual CDB preserves the witness.
#[cfg(feature = "fdb")]
struct SharedBarrierReadGuard<'a> {
    device: &'a dyn crate::scsi::transport::ScsiTransport,
    witness: &'a SharedBodyEnd,
}

#[cfg(feature = "fdb")]
impl crate::scsi::transport::ScsiTransport for SharedBarrierReadGuard<'_> {
    crate::scsi::transport::forward_fc_path!(device);
    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
        Err(TapeError::ReadIntegrity("共享屏障预核验只允许读取"))
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        bytes: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.witness.check(self.device)?;
        if !matches!(cdb.first(), Some(0x34 | 0x5e)) {
            return Err(TapeError::ReadIntegrity("共享屏障只允许原预留和带位查询"));
        }
        let result = self.device.execute_read(cdb, bytes, timeout)?;
        crate::tape::commands::require_strict_deferred_response(&result, result.transferred)?;
        self.witness.check(self.device)?;
        Ok(result)
    }
    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<crate::scsi::device::ScsiResult> {
        Err(TapeError::ReadIntegrity("共享屏障预核验禁止写入"))
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
}

#[cfg(feature = "fdb")]
enum DeferredRestoreBarrier {
    Reestablish,
    PagedUnobserved,
    PagedObserved,
}

pub(crate) struct SharedBodyEnd {
    reservation: crate::scsi::reservation::ReservationKey,
    end_block: u64,
    session: Option<u64>,
    medium: Option<[u8; 32]>,
    execution: Option<(u64, usize)>,
    guarded_handle: Option<uuid::Uuid>,
}

#[cfg(feature = "fdb")]
enum AttestedEnd {
    Data,
    Index(u64),
}

#[cfg(feature = "fdb")]
enum UnloadPosition {
    // An SG handle binds a session, never the medium across handles. Always
    // rediscover EOD on this partition after FDB, even at the expected block.
    RecheckData,
    Data {
        vcr: Bytes,
    },
    Attested {
        at: AttestedEnd,
        dp_revision: crate::scsi::transport::PartitionRevision,
    },
}

#[cfg(feature = "fdb")]
fn require_dp_revision(
    device: &dyn crate::scsi::transport::ScsiTransport,
    expected: &crate::scsi::transport::PartitionRevision,
) -> Result<()> {
    if device.medium_change_token().is_none() {
        return Err(TapeError::ReadIntegrity("归槽期间 DP 分区连续性证据已失效"));
    }
    expected.check()
}

#[cfg(feature = "fdb")]
pub(crate) struct VerifiedUnloadEnd {
    end: SharedBodyEnd,
    position: UnloadPosition,
}

#[cfg(feature = "fdb")]
pub(crate) struct UnloadDispatchProof {
    guarded_handle: Option<uuid::Uuid>,
    execution: Option<(u64, usize)>,
    session: Option<u64>,
    medium: Option<[u8; 32]>,
    reservation: crate::scsi::reservation::ReservationKey,
    revision: crate::scsi::transport::PartitionRevision,
}

#[cfg(feature = "fdb")]
impl UnloadDispatchProof {
    fn from_end(end: SharedBodyEnd, revision: crate::scsi::transport::PartitionRevision) -> Self {
        Self {
            guarded_handle: end.guarded_handle,
            execution: end.execution,
            session: end.session,
            medium: end.medium,
            reservation: end.reservation,
            revision,
        }
    }

    pub(crate) fn from_retained_label(
        device: &dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
        label: &LtfsLabel,
        medium: [u8; 32],
    ) -> Result<Option<Self>> {
        let guarded_handle = device.guarded_handle_id();
        let execution = device.execution_guard();
        let session = device.session_epoch();
        let _lane = device.pin_guarded_lane(guarded_handle)?;
        let Some(record) = device.retained_partition_record(0, LABEL_BLOCK)? else {
            return Ok(None);
        };
        let actual = LtfsLabel::parse(&record.bytes)?;
        if actual.location != crate::ltfs::label::PART_INDEX
            || actual.to_xml()? != label.to_xml()?
        {
            return Err(TapeError::ReadIntegrity("原读取会话与实际 IP 卷标不符"));
        }
        let proof = Self {
            guarded_handle,
            execution,
            session,
            medium: Some(medium),
            reservation,
            revision: record.revision,
        };
        proof.check_lane(device)?;
        Ok(Some(proof))
    }

    fn check_lane(&self, device: &dyn crate::scsi::transport::ScsiTransport) -> Result<()> {
        require_dp_revision(device, &self.revision)?;
        if self.guarded_handle.is_none()
            || self.session.is_none()
            || self.execution.is_none()
            || self.guarded_handle != device.guarded_handle_id()
            || self.session != device.session_epoch()
            || self.execution != device.execution_guard()
            || self.medium.is_none()
            || self.medium != crate::scsi::transport::shared_medium_evidence(device)?
        {
            return Err(TapeError::ReadIntegrity("退带前原设备或介质连续性已改变"));
        }
        Ok(())
    }

    /// Protect the actual index reads as well as the final dispatch. Any
    /// intervening change since the label reads, including missing evidence,
    /// must abort this attempt, never downgrade it to an unguarded unload.
    pub(crate) fn verify_dual_read(
        device: &dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
        read_indexes: impl FnOnce(&LtfsLabel) -> Result<u64>,
    ) -> Result<(Self, u64)> {
        let medium = device
            .medium_change_token()
            .ok_or(TapeError::ReadIntegrity("归槽重验前缺少介质证明"))?;
        let label = read_label_pair(device)?;
        let revision = device
            .retained_partition_record(1, LABEL_BLOCK)?
            .ok_or(TapeError::ReadIntegrity(
                "归槽重验缺少本次实读的 DP 卷标证明",
            ))?
            .revision;
        if device.medium_change_token() != Some(medium) {
            return Err(TapeError::ReadIntegrity("重验双卷标时介质发生变化"));
        }
        revision.check()?;
        let guarded_handle = device.guarded_handle_id();
        let execution = device.execution_guard();
        let end_block = read_indexes(&label)?;
        let end = SharedBodyEnd {
            guarded_handle,
            execution,
            session: device.session_epoch(),
            medium: Some(medium),
            reservation,
            end_block,
        };
        end.check(device)?;
        revision.check()?;
        Ok((Self::from_end(end, revision), end_block))
    }

    /// Close the FDB admission gap without issuing another tape command.
    /// The physical PR and inventory have just been independently checked.
    pub(crate) fn check_dispatch<'a>(
        &self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Result<crate::scsi::transport::GuardedLaneScope<'a>> {
        if self.reservation != key {
            return Err(TapeError::ReadIntegrity("退带前预留不同"));
        }
        let pin = device.pin_guarded_lane(self.guarded_handle)?;
        self.check_lane(device)?;
        Ok(pin)
    }
}

#[cfg(feature = "fdb")]
impl VerifiedUnloadEnd {
    pub(crate) fn into_dispatch(self) -> Option<UnloadDispatchProof> {
        let UnloadPosition::Attested { dp_revision, .. } = self.position else {
            return None;
        };
        Some(UnloadDispatchProof::from_end(self.end, dp_revision))
    }

    pub(crate) fn confirm_unload_position(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<(u64, u64)> {
        self.end.check(device)?;
        let mut session = self
            .end
            .session
            .ok_or(TapeError::ReadIntegrity("归槽设备会话缺失"))?;
        if self.end.reservation != reservation {
            return Err(TapeError::ReadIntegrity("归槽前 DP 卷尾预留不同"));
        }
        match &self.position {
            UnloadPosition::RecheckData => {
                session = self.end.recheck_sg_end(device)?;
            }
            UnloadPosition::Data { vcr } => {
                // Reject unexpected motion before SPACE can hide it. An SG
                // head can still be at the old block after a hidden append.
                TapeDrive::new(device).deferred_position(1, self.end.end_block)?;
                if self.end.medium.is_none() {
                    session = self.end.recheck_sg_end(device)?;
                    if Mam::new(device).read_vcr_deferred()?.as_ref() != Some(vcr) {
                        return Err(TapeError::ReadIntegrity("归槽前 DP 卷尾 VCR 改变"));
                    }
                }
            }
            UnloadPosition::Attested { at, dp_revision } => {
                require_dp_revision(device, dp_revision)?;
                let (partition, block) = match at {
                    AttestedEnd::Data => (1, self.end.end_block),
                    AttestedEnd::Index(eod) => (0, *eod),
                };
                TapeDrive::new(device).deferred_position(partition, block)?;
                require_dp_revision(device, dp_revision)?;
            }
        }
        self.end.check_at_session(device, Some(session))?;
        Ok((session, self.end.end_block))
    }
}

impl SharedBodyEnd {
    pub(crate) fn check(&self, device: &dyn crate::scsi::transport::ScsiTransport) -> Result<()> {
        self.check_at_session(device, self.session)
    }

    // Require the one positioning command we issued, not a newly sampled
    // epoch that could include unrelated motion during the search.
    #[cfg(feature = "fdb")]
    fn recheck_sg_end(&self, device: &dyn crate::scsi::transport::ScsiTransport) -> Result<u64> {
        self.check(device)?;
        if self.medium.is_some() || !device.has_sg_session_epoch() {
            return Err(TapeError::ReadIntegrity("归槽复核需要原 SG 发令通道"));
        }
        let next = self
            .session
            .and_then(|s| s.checked_add(1))
            .ok_or(TapeError::ReadIntegrity("归槽前设备会话代次溢出"))?;
        TapeDrive::new(device).recheck_data_eod(self.end_block)?;
        self.check_at_session(device, Some(next))?;
        Ok(next)
    }

    fn check_at_session(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        session: Option<u64>,
    ) -> Result<()> {
        if self.execution.is_none()
            || self.guarded_handle.is_none()
            || session.is_none()
            || device.execution_guard() != self.execution
            || device.guarded_handle_id() != self.guarded_handle
            || crate::scsi::transport::shared_medium_evidence(device)? != self.medium
            || device.session_epoch() != session
        {
            return Err(TapeError::ReadIntegrity("共享记录 S4 连续性证据改变"));
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn after_non_medium_command(
        &mut self,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> Result<()> {
        self.session = device.session_epoch();
        self.check_original(device)
    }

    // Ordinary records have independent strict byte-count/position proof.
    // A guarded SG handle supplies a session epoch but no cartridge mutation
    // token. Preserve that exact handle/permission and check its epoch after
    // every successful mutating CDB. Shared records additionally require an
    // explicitly qualified SG-epoch or attested-token execution contract.
    #[cfg(feature = "fdb")]
    fn check_original(&self, device: &dyn crate::scsi::transport::ScsiTransport) -> Result<()> {
        // Preserve ordinary evidence independent of the new shared capability.
        if (self.medium.is_none() && device.supports_single_medium_mutation())
            || self.execution.is_none()
            || self.guarded_handle.is_none()
            || self.session.is_none()
            || device.execution_guard() != self.execution
            || device.guarded_handle_id() != self.guarded_handle
            || device.medium_change_token() != self.medium
            || device.session_epoch() != self.session
        {
            return Err(TapeError::ReadIntegrity(if self.medium.is_some() {
                "共享记录 S4 连续性证据改变"
            } else {
                "连续原正文设备证据改变"
            }));
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn advance_original(
        &mut self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        opcode: u8,
    ) -> Result<()> {
        if self.medium.is_some() {
            let medium = device.medium_change_token();
            let session = device.session_epoch();
            if !matches!((self.medium, self.session, medium, session),
                (Some(before), Some(before_session), Some(after), Some(after_session))
                    if device.verify_single_medium_mutation(opcode, before, before_session, after, after_session))
            {
                return Err(TapeError::ReadIntegrity(
                    "共享记录物理命令介质状态变化无法证明",
                ));
            }
            self.medium = medium;
            self.session = session;
            return self.check_original(device);
        }
        self.session = Some(
            self.session
                .and_then(|epoch| epoch.checked_add(1))
                .ok_or(TapeError::ReadIntegrity("原正文设备代次溢出"))?,
        );
        self.check_original(device)
    }

    #[cfg(feature = "fdb")]
    fn after_original_non_medium_command(
        &mut self,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> Result<()> {
        if self.medium.is_some() {
            return self.after_non_medium_command(device);
        }
        // The known mode transition either performs one MODE SELECT or
        // returns without changing the mode. Do not absorb other epochs.
        let previous = self
            .session
            .ok_or(TapeError::ReadIntegrity("缺少原正文设备代次"))?;
        let current = device
            .session_epoch()
            .ok_or(TapeError::ReadIntegrity("缺少当前正文设备代次"))?;
        if current != previous && Some(current) != previous.checked_add(1) {
            return Err(TapeError::ReadIntegrity("原正文模式切换期间设备代次改变"));
        }
        self.session = Some(current);
        self.check_original(device)
    }

    // A successful strictly checked mutation advances the opaque medium and
    // session evidence; retain execution authority and bracket subsequent I/O.
    fn advance(
        &mut self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        opcode: u8,
    ) -> Result<()> {
        let session = device
            .session_epoch()
            .ok_or(TapeError::ReadIntegrity("缺少共享原命令代次"))?;
        let before = self
            .session
            .ok_or(TapeError::ReadIntegrity("缺少共享原命令代次"))?;
        self.medium = crate::scsi::transport::shared_medium_transition(
            device,
            opcode,
            self.medium,
            before,
            session,
        )?;
        self.session = Some(session);
        self.check(device)
    }
}

/// One fixed-mode run inside an already admitted and pinned original group.
/// This is local command evidence, not a physical durability proof.
#[cfg(feature = "fdb")]
struct DeferredFixedGroup {
    header: u8,
    end: u64,
    epoch: u64,
    medium: Option<[u8; 32]>,
    execution: (u64, usize),
    handle: uuid::Uuid,
    reservation: crate::scsi::reservation::ReservationKey,
}

#[cfg(feature = "fdb")]
impl DeferredFixedGroup {
    fn check(&self, device: &dyn crate::scsi::transport::ScsiTransport) -> Result<()> {
        if device.guarded_handle_id() != Some(self.handle)
            || device.execution_guard() != Some(self.execution)
            || device.session_epoch() != Some(self.epoch)
            || device.medium_change_token() != self.medium
        {
            return Err(TapeError::ReadIntegrity("连续正文组原设备证据改变"));
        }
        Ok(())
    }

    fn advance(
        &mut self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        blocks: u64,
    ) -> Result<()> {
        let epoch = self
            .epoch
            .checked_add(1)
            .ok_or(TapeError::ReadIntegrity("正文设备代次溢出"))?;
        let medium = device.medium_change_token();
        if device.session_epoch() != Some(epoch)
            || match (self.medium, medium) {
                (None, None) => false,
                (Some(before), Some(after)) => !device.verify_single_medium_mutation(
                    crate::scsi::cdb::opcode::WRITE_6,
                    before,
                    self.epoch,
                    after,
                    epoch,
                ),
                _ => true,
            }
        {
            return Err(TapeError::ReadIntegrity("连续正文组命令结果变化无法证明"));
        }
        self.end = self
            .end
            .checked_add(blocks)
            .ok_or(TapeError::ReadIntegrity("正文块范围溢出"))?;
        self.epoch = epoch;
        self.medium = medium;
        self.check(device)
    }
}

#[cfg(feature = "fdb")]
mod recovered_append;
#[cfg(feature = "fdb")]
pub(crate) use recovered_append::Takeover;

pub struct LtfsVolume<'a> {
    device: &'a dyn crate::scsi::transport::ScsiTransport,
    drive: TapeDrive<'a>,
    mam: Mam<'a>,
    label: LtfsLabel,
    /// 工作索引：包含尚未提交的追加。
    working: LtfsIndex,
    /// 已发布的已提交视图（S5）：list/read/index() 只服务它。
    index: LtfsIndex,
    committed_construct: CommittedIndexConstruct,
    mount_chain: Vec<recovery::IndexEvidence>,
    #[cfg(feature = "fdb")]
    commit_vcr: Option<Bytes>,
    #[cfg(feature = "fdb")]
    append_witness: Option<recovered_append::Witness>,
    // Only valid during this fresh, retained DP checkpoint. Yielding to a
    // foreground request drops it along with the mounted volume.
    #[cfg(feature = "fdb")]
    paged_checkpoint_eod: Option<SharedBodyEnd>,
    block_size: u32,
    /// 顺序文件流复用对齐缓冲；借用切片写入不分配它。
    write_buffer: Option<crate::scsi::buffer::TransferBuffer>,
    read_buffer: std::cell::RefCell<Option<crate::scsi::buffer::TransferBuffer>>,
    /// P1 当前可写入位置。commit 后更新。
    p1_write_head: u64,
    dirty: bool,
    /// DP 上最新一份索引的位置：commit 时作为 `previousgenerationlocation`。
    last_dp_index: Option<IndexLocation>,
    last_dp_incremental: Option<IndexLocation>,
    last_ip: Option<(u64, u64)>,
    incremental_depth: u32,
    incremental_limit: u32,
    /// 挂载时的恢复报告；`writable == recovery.append_ok`。
    recovery: RecoveryReport,
    writable: bool,
    /// 只读原因：恢复受限或提交失败后的"结果未定"。
    restricted_reason: Option<String>,
    hash_policy: HashPolicy,
    /// 设了之后，每次提交在屏障前核对预留持有者是不是这个键。
    reservation_guard: Option<crate::scsi::reservation::ReservationKey>,
    #[cfg(feature = "fdb")]
    deferred_recovery: Option<DeferredRecoveryState>,
    #[cfg(feature = "fdb")]
    deferred_mount: Option<(
        crate::scsi::reservation::ReservationKey,
        Option<u64>,
        Option<[u8; 32]>,
        Option<uuid::Uuid>,
    )>,
    #[cfg(feature = "fdb")]
    guarded_baseline: Option<uuid::Uuid>,
    #[cfg(feature = "fdb")]
    deferred_fixed_group: Option<DeferredFixedGroup>,
}

/// Original device evidence retained only after confirmed FDB settlement.
#[cfg(feature = "fdb")]
#[derive(Clone, Copy)]
pub(crate) struct CleanDeferredWitness {
    periodic_vcr: Option<[u8; 4]>,
    epoch: u64,
    medium_token: Option<[u8; 32]>,
    execution_guard: (u64, usize),
    guarded_handle: uuid::Uuid,
}

#[cfg(feature = "fdb")]
impl CleanDeferredWitness {
    fn matches(&self, device: &dyn crate::scsi::transport::ScsiTransport) -> bool {
        device.session_epoch() == Some(self.epoch)
            && device.medium_change_token() == self.medium_token
            && device.execution_guard() == Some(self.execution_guard)
            && device.guarded_handle_id() == Some(self.guarded_handle)
    }
}

/// 执行线程保留的已提交卷状态，不持有设备借用。仅能在原设备/预留轮次复用。
/// 机械操作、外部修改或任何不确定错误后，调用方必须丢弃它。
pub(crate) struct VolumeSession {
    identity: String,
    epoch: u64,
    guarded_handle: Option<uuid::Uuid>,
    #[cfg(feature = "fdb")]
    recovered_append: Option<recovered_append::Witness>,
    #[cfg(feature = "fdb")]
    deferred_witness: Option<CleanDeferredWitness>,
    label: LtfsLabel,
    /// 工作索引：包含尚未提交的追加。
    working: LtfsIndex,
    /// 已发布的已提交视图（S5）：list/read/index() 只服务它。
    index: LtfsIndex,
    committed_construct: CommittedIndexConstruct,
    mount_chain: Vec<recovery::IndexEvidence>,
    block_size: u32,
    /// 顺序文件流复用对齐缓冲；借用切片写入不分配它。
    write_buffer: Option<crate::scsi::buffer::TransferBuffer>,
    read_buffer: std::cell::RefCell<Option<crate::scsi::buffer::TransferBuffer>>,
    /// P1 当前可写入位置。commit 后更新。
    p1_write_head: u64,
    dirty: bool,
    /// DP 上最新一份索引的位置：commit 时作为 `previousgenerationlocation`。
    last_dp_index: Option<IndexLocation>,
    last_dp_incremental: Option<IndexLocation>,
    last_ip: Option<(u64, u64)>,
    incremental_depth: u32,
    incremental_limit: u32,
    /// 挂载时的恢复报告；`writable == recovery.append_ok`。
    recovery: RecoveryReport,
    writable: bool,
    /// 只读原因：恢复受限或提交失败后的"结果未定"。
    restricted_reason: Option<String>,
    hash_policy: HashPolicy,
    /// 设了之后，每次提交在屏障前核对预留持有者是不是这个键。
    reservation_guard: Option<crate::scsi::reservation::ReservationKey>,
}

/// An original body that has been physically confirmed and recorded in FDB.
/// Only a continuous local device session can avoid the recovery scan.
#[cfg(feature = "fdb")]
pub(crate) struct DeferredVolumeSession {
    session: VolumeSession,
    state: DeferredRecoveryState,
    first_group_usage: Option<(usize, u64)>,
    paged: bool,
    read_eod: Option<SharedBodyEnd>,
}

#[cfg(feature = "fdb")]
pub(crate) struct PagedRouteWitness {
    pub base: crate::managed_catalog::ActiveIndexIdentity,
    pub source: [u8; 32],
    pub after: [u8; 32],
    pub end: u64,
    pub groups: u64,
}

#[cfg(feature = "fdb")]
impl DeferredVolumeSession {
    pub(crate) fn mark_paged(&mut self) {
        self.paged = true;
    }
    pub(crate) fn is_paged(&self) -> bool {
        self.paged
    }
    pub(crate) fn paged_next_ready(&self) -> bool {
        self.paged && self.state.group_count > 0
    }
    pub(crate) fn paged_route_witness(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Option<PagedRouteWitness> {
        (self.paged_next_ready() && self.first_group_pending() && self.matches_device(device, key))
            .then(|| PagedRouteWitness {
                base: self.session.committed_construct.into(),
                source: self.state.source_proof,
                after: self.state.after_view,
                end: self.session.p1_write_head,
                groups: self.state.group_count,
            })
    }

    pub(crate) fn checkpoint_read_base(&self) -> crate::managed_catalog::ActiveIndexIdentity {
        self.session.committed_construct.into()
    }

    pub(crate) fn checkpoint_read_label(&self) -> &LtfsLabel {
        &self.session.label
    }

    /// Only the checkpoint-only read receipt can renew this original pending
    /// state after known reads. Verify the actual current end before allowing
    /// the existing exact-prefix checkpoint to consume the session.
    pub(crate) fn checkpoint_read_reanchor(
        &mut self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
        read_epoch: u64,
        vcr: &[u8],
    ) -> Result<bool> {
        let same_lane = || {
            self.state.reservation == key
                && self.session.identity == device.identity()
                && self.state.execution_guard == device.execution_guard()
                && self.state.guarded_handle == device.guarded_handle_id()
                && self.state.guarded_handle.is_some()
                && self.state.medium_token == device.medium_change_token()
        };
        if !self.paged
            || !self.first_group_pending()
            || !same_lane()
            || device.session_epoch() != Some(read_epoch)
        {
            return Ok(false);
        }
        let _lane = device.pin_guarded_lane(self.state.guarded_handle)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(device, key)?;
        if !Mam::with_partition(device, 0)
            .read_vcr_deferred()?
            .as_ref()
            .is_some_and(|current| {
                super::mam::vcr_is_valid(current) && super::mam::vcr_matches(vcr, current)
            })
            || !same_lane()
            || device.session_epoch() != Some(read_epoch)
        {
            return Ok(false);
        }
        let drive = TapeDrive::new(device);
        drive.deferred_locate(1, None)?;
        drive.deferred_position(1, self.session.p1_write_head)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(device, key)?;
        let next = read_epoch.checked_add(1);
        if next.is_none() || device.session_epoch() != next || !same_lane() {
            return Err(TapeError::ReadIntegrity("读后延迟索引原设备通道已改变"));
        }
        self.session.epoch = next.expect("checked epoch");
        self.state.device_epoch = next;
        self.read_eod = Some(self.state.checkpoint_end(self.session.p1_write_head));
        Ok(true)
    }

    pub(crate) fn mixed_tail_ready(&self) -> bool {
        !self.paged && self.state.group_count == 1 && self.first_group_pending()
    }
    pub(crate) fn staged_file_count(&self) -> u64 {
        let mut count = 0;
        self.session.working.walk_files(|_, _| count += 1);
        count
    }

    pub(crate) fn record_first_group_usage(&mut self, files: usize, bytes: u64) {
        if self.first_group_pending() {
            self.first_group_usage = Some((files, bytes));
        }
    }

    pub(crate) fn first_group_usage(&self) -> Option<(usize, u64)> {
        self.first_group_usage
    }

    pub(crate) fn first_group_pending(&self) -> bool {
        self.state.group_count > 0
            && self.state.next_group.is_none()
            && self.state.continuous
            && self.state.device_epoch.is_some()
            && self.state.execution_guard.is_some()
            && self.state.guarded_handle.is_some()
    }
    pub(crate) fn matches_device(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> bool {
        self.session.matches_device(device, key)
            && self.state.medium_token == device.medium_change_token()
            && self.state.execution_guard == device.execution_guard()
            && self.state.guarded_handle == device.guarded_handle_id()
    }
    pub(crate) fn resume<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Result<LtfsVolume<'a>> {
        self.resume_inner(device, key, false)
    }

    pub(crate) fn resume_paged_checkpoint<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Result<LtfsVolume<'a>> {
        if !self.paged || !self.first_group_pending() {
            return Err(TapeError::ReadIntegrity("分页检查点原会话不可用"));
        }
        self.resume_inner(device, key, true)
    }

    fn resume_inner<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
        paged_checkpoint: bool,
    ) -> Result<LtfsVolume<'a>> {
        if !self.matches_device(device, key) {
            return Err(TapeError::Refused {
                reason: "延迟正文连续设备状态已改变".into(),
            });
        }
        let _lane = self
            .state
            .guarded_handle
            .map(|id| device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let mut volume = self.session.resume_with_guard(device, key, true)?;
        volume.deferred_recovery = Some(self.state);
        volume.require_deferred_pending()?;
        let state = volume.deferred_recovery.as_mut().expect("checked pending");
        if paged_checkpoint {
            // A verified GET was already reanchored under the original guard.
            // Otherwise locate the actual EOD once on the strict, pinned lane.
            let eod = if let Some(eod) = self.read_eod {
                eod
            } else {
                let next = state
                    .device_epoch
                    .and_then(|epoch| epoch.checked_add(1))
                    .ok_or(TapeError::ReadIntegrity("分页检查点设备代次无效"))?;
                volume.drive.deferred_locate(1, None)?;
                volume.drive.deferred_position(1, volume.p1_write_head)?;
                state.device_epoch = Some(next);
                state.checkpoint_end(volume.p1_write_head)
            };
            eod.check(device)?;
            volume.paged_checkpoint_eod = Some(eod);
        } else {
            volume.drive.deferred_position(1, volume.p1_write_head)?;
        }
        volume.deferred_mount = Some((
            key,
            state.device_epoch,
            state.medium_token,
            state.guarded_handle,
        ));
        crate::scsi::reservation::verify_holder_without_ua_retry(device, key)?;
        volume.require_deferred_pending()?;
        Ok(volume)
    }
}

impl VolumeSession {
    #[cfg(feature = "fdb")]
    pub(crate) fn witnessed_label(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Option<&LtfsLabel> {
        self.matches_device(device, key).then_some(&self.label)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn matches_device(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> bool {
        self.identity == device.identity()
            && self.reservation_guard == Some(key)
            && device.session_epoch() == Some(self.epoch)
            && device.guarded_handle_id() == self.guarded_handle
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn is_clean_deferred(&self) -> bool {
        self.deferred_witness.is_some()
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn matches_deferred_device(
        &self,
        device: &dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> bool {
        self.matches_device(device, key)
            && self
                .deferred_witness
                .is_some_and(|witness| witness.matches(device))
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn resume_deferred<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Result<LtfsVolume<'a>> {
        if !self.matches_deferred_device(device, key) {
            return Err(TapeError::ReadIntegrity("连续延迟索引会话资格已改变"));
        }
        let witness = self.deferred_witness.expect("checked original witness");
        let volume = self.resume_with_guard(device, key, true)?;
        volume.drive.deferred_position(1, volume.p1_write_head)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(device, key)?;
        if !witness.matches(device) {
            return Err(TapeError::ReadIntegrity("连续延迟索引会话核验期间资格改变"));
        }
        Ok(volume)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn committed_index_construct(&self) -> CommittedIndexConstruct {
        self.committed_construct
    }

    pub(crate) fn resume<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
    ) -> Result<LtfsVolume<'a>> {
        #[cfg(feature = "fdb")]
        if self.recovered_append.is_some() {
            return Err(TapeError::ReadIntegrity(
                "追加会话必须先核对 FDB 与实际卷尾",
            ));
        }
        self.resume_with_guard(device, key, false)
    }

    fn resume_with_guard<'a>(
        self,
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        key: crate::scsi::reservation::ReservationKey,
        strict: bool,
    ) -> Result<LtfsVolume<'a>> {
        if self.identity != device.identity()
            || self.reservation_guard != Some(key)
            || device.guarded_handle_id() != self.guarded_handle
        {
            return Err(TapeError::NotReady("卷会话的设备或执行轮次已改变".into()));
        }
        if device.session_epoch() != Some(self.epoch) {
            return Err(TapeError::NotReady(
                "设备状态已改变，卷会话必须重新恢复".into(),
            ));
        }
        // 不重试 UA：介质变化/复位必须使会话失效，不能吞掉后沿用旧目录。
        let ready = device.execute_no_data(&crate::scsi::cdb::test_unit_ready(), 10_000)?;
        if strict {
            crate::tape::commands::strict_deferred_transfer(ready, 0)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(device, key)?;
        } else {
            crate::scsi::reservation::verify_holder(device, key)?;
        }
        if device.session_epoch() != Some(self.epoch)
            || device.guarded_handle_id() != self.guarded_handle
        {
            return Err(TapeError::NotReady(
                "资格检查期间设备状态改变，卷会话已失效".into(),
            ));
        }
        Ok(LtfsVolume {
            device,
            drive: TapeDrive::new(device),
            mam: Mam::new(device),
            label: self.label,
            working: self.working,
            index: self.index,
            committed_construct: self.committed_construct,
            mount_chain: self.mount_chain,
            #[cfg(feature = "fdb")]
            commit_vcr: None,
            #[cfg(feature = "fdb")]
            append_witness: None,
            #[cfg(feature = "fdb")]
            paged_checkpoint_eod: None,
            block_size: self.block_size,
            write_buffer: self.write_buffer,
            read_buffer: self.read_buffer,
            p1_write_head: self.p1_write_head,
            dirty: self.dirty,
            last_dp_index: self.last_dp_index,
            last_dp_incremental: self.last_dp_incremental,
            last_ip: self.last_ip,
            incremental_depth: self.incremental_depth,
            incremental_limit: self.incremental_limit,
            recovery: self.recovery,
            writable: self.writable,
            restricted_reason: self.restricted_reason,
            hash_policy: self.hash_policy,
            reservation_guard: self.reservation_guard,
            #[cfg(feature = "fdb")]
            deferred_recovery: None,
            #[cfg(feature = "fdb")]
            deferred_mount: None,
            #[cfg(feature = "fdb")]
            guarded_baseline: self.guarded_handle,
            #[cfg(feature = "fdb")]
            deferred_fixed_group: None,
        })
    }
}

/// A recovery mount must not combine results from before and after a UA.
/// The existing ordinary recovery scanner may retry UA internally, but this
/// observer latches the original UA before any retry can reach the device.
#[cfg(feature = "fdb")]
struct DeferredMountProbe<'a> {
    inner: &'a dyn crate::scsi::transport::ScsiTransport,
    expected_handle: Option<uuid::Uuid>,
    failure: std::cell::RefCell<Option<String>>,
}

#[cfg(feature = "fdb")]
impl DeferredMountProbe<'_> {
    fn issue(
        &self,
        call: impl FnOnce() -> Result<crate::scsi::device::ScsiResult>,
    ) -> Result<crate::scsi::device::ScsiResult> {
        if let Some(detail) = self.failure.borrow().as_ref() {
            return Err(TapeError::NotReady(detail.clone()));
        }
        let handle_changed = || {
            self.expected_handle
                .is_some_and(|expected| self.inner.guarded_handle_id() != Some(expected))
        };
        if handle_changed() {
            return Err(self.latch("原设备执行通道已改变".into()));
        }
        let result = call();
        let lost = match &result {
            Ok(result) if result.sense.sense_key == 6 || result.status == 0x18 => Some(format!(
                "SCSI status=0x{:02x}, sense=0x{:02x}, ASC/ASCQ=0x{:02x}/0x{:02x}",
                result.status, result.sense.sense_key, result.sense.asc, result.sense.ascq,
            )),
            Err(error @ TapeError::ScsiCommand { sense_key: 6, .. }) => Some(error.to_string()),
            Err(error) if crate::scsi::reservation::ownership_lost(error) || handle_changed() => {
                Some(error.to_string())
            }
            Ok(_) if handle_changed() => Some("原设备执行通道已改变".into()),
            _ => None,
        };
        if let Some(detail) = lost {
            return Err(self.latch(detail));
        }
        result
    }

    fn latch(&self, detail: String) -> TapeError {
        let message = format!("延迟正文恢复挂载失去设备资格：{detail}");
        *self.failure.borrow_mut() = Some(message.clone());
        TapeError::NotReady(message)
    }
}

#[cfg(feature = "fdb")]
impl crate::scsi::transport::ScsiTransport for DeferredMountProbe<'_> {
    crate::scsi::transport::forward_fc_path!(inner);
    fn guarded_holder_snapshot(
        &self,
        request: crate::scsi::reservation::HolderSnapshot<'_>,
    ) -> Option<Result<()>> {
        request.through(self.inner, &|_, _, read| self.issue(read))
    }

    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<crate::scsi::device::ScsiResult> {
        self.issue(|| self.inner.execute_no_data(cdb, timeout))
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        buf: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.issue(|| self.inner.execute_read(cdb, buf, timeout))
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.issue(|| self.inner.execute_write(cdb, buf, timeout))
    }
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.inner.medium_change_token()
    }

    fn supports_single_medium_mutation(&self) -> bool {
        self.inner.supports_single_medium_mutation()
    }

    fn verify_single_medium_mutation(
        &self,
        opcode: u8,
        previous: [u8; 32],
        previous_session: u64,
        current: [u8; 32],
        current_session: u64,
    ) -> bool {
        self.inner.verify_single_medium_mutation(
            opcode,
            previous,
            previous_session,
            current,
            current_session,
        )
    }

    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.inner.execution_guard()
    }
}

fn read_index_file<W: Write>(
    device: &dyn crate::scsi::transport::ScsiTransport,
    index: &LtfsIndex,
    block_size: u32,
    partitions: [char; 2],
    path: &str,
    w: &mut W,
    read_buffer: &std::cell::RefCell<Option<crate::scsi::buffer::TransferBuffer>>,
) -> Result<u64> {
    let drive = TapeDrive::new(device);
    let file = index
        .find_file(path)
        .ok_or_else(|| TapeError::Ltfs(format!("文件不存在: {}", path)))?;
    if let Some(target) = &file.symlink {
        // IBM EE 的布局：用户路径是符号链接，数据在 .LTFSEE_DATA/<id>。
        let resolved = resolve_symlink(path, target)
            .ok_or_else(|| TapeError::Ltfs(format!("符号链接越出卷根: {} -> {}", path, target)))?;
        let hit = index.find_file(&resolved);
        return match hit {
            Some(f) if f.symlink.is_none() => read_index_file(
                device,
                index,
                block_size,
                partitions,
                &resolved,
                w,
                read_buffer,
            ),
            _ => Err(TapeError::Ltfs(format!(
                "符号链接目标不可读: {} -> {}",
                path, target
            ))),
        };
    }
    read_extents_to_writer(
        &drive,
        block_size,
        partitions,
        (path, file.length, &file.extents),
        w,
        read_buffer,
    )
}

#[cfg(feature = "fdb")]
pub(crate) fn read_cached_file_to_writer<W: Write>(
    device: &dyn crate::scsi::transport::ScsiTransport,
    label: &LtfsLabel,
    file: &crate::catalog::volume_extents::CachedFile,
    w: &mut W,
) -> Result<u64> {
    if file.symlink.is_some() {
        return Err(TapeError::Ltfs("读取计划仍包含未解析符号链接".into()));
    }
    read_extents_to_writer(
        &TapeDrive::new(device),
        label.blocksize,
        [label.index_partition, label.data_partition],
        (&file.path, file.length, &file.extents),
        w,
        &std::cell::RefCell::new(None),
    )
}

/// Read a sealed, repeatable extent stream without collecting its records.
/// The first pass validates the full shape before any tape command is issued.
#[cfg(feature = "fdb")]
pub(crate) fn read_extent_plan_to_writer<W, I>(
    device: &dyn crate::scsi::transport::ScsiTransport,
    label: &LtfsLabel,
    path: &str,
    length: u64,
    extents: I,
    w: &mut W,
) -> Result<u64>
where
    W: Write,
    I: Iterator<Item = Result<Extent>> + Clone,
{
    read_extent_stream_positioned(
        &TapeDrive::new(device),
        label.blocksize,
        [label.index_partition, label.data_partition],
        (path, length, extents),
        w,
        &std::cell::RefCell::new(None),
        ReadPositioning::Locate,
    )
}

#[cfg(feature = "fdb")]
pub(crate) fn read_extent_plan_sequential_to_writer<W, I>(
    device: &dyn crate::scsi::transport::ScsiTransport,
    label: &LtfsLabel,
    path: &str,
    length: u64,
    extents: I,
    w: &mut W,
) -> Result<u64>
where
    W: Write,
    I: Iterator<Item = Result<Extent>> + Clone,
{
    read_extent_stream_positioned(
        &TapeDrive::new(device),
        label.blocksize,
        [label.index_partition, label.data_partition],
        (path, length, extents),
        w,
        &std::cell::RefCell::new(None),
        ReadPositioning::Forward,
    )
}

#[derive(Clone, Copy)]
enum ReadPositioning {
    Locate,
    #[cfg(feature = "fdb")]
    Forward,
}

fn read_extents_to_writer<W: Write>(
    drive: &TapeDrive<'_>,
    block_size: u32,
    partitions: [char; 2],
    file: (&str, u64, &[Extent]),
    w: &mut W,
    read_buffer: &std::cell::RefCell<Option<crate::scsi::buffer::TransferBuffer>>,
) -> Result<u64> {
    read_extents_positioned(
        drive,
        block_size,
        partitions,
        file,
        w,
        read_buffer,
        ReadPositioning::Locate,
    )
}

fn read_extents_positioned<W: Write>(
    drive: &TapeDrive<'_>,
    block_size: u32,
    partitions: [char; 2],
    file: (&str, u64, &[Extent]),
    w: &mut W,
    read_buffer: &std::cell::RefCell<Option<crate::scsi::buffer::TransferBuffer>>,
    positioning: ReadPositioning,
) -> Result<u64> {
    let (path, length, extents) = file;
    read_extent_stream_positioned(
        drive,
        block_size,
        partitions,
        (path, length, extents.iter().cloned().map(Ok)),
        w,
        read_buffer,
        positioning,
    )
}

fn read_extent_stream_positioned<W, I>(
    drive: &TapeDrive<'_>,
    block_size: u32,
    partitions: [char; 2],
    file: (&str, u64, I),
    w: &mut W,
    read_buffer: &std::cell::RefCell<Option<crate::scsi::buffer::TransferBuffer>>,
    positioning: ReadPositioning,
) -> Result<u64>
where
    W: Write,
    I: Iterator<Item = Result<Extent>> + Clone,
{
    let (path, length, extents) = file;

    // 只支持从 0 开始、按索引顺序连续的布局；先核验全部 extent，避免输出错误前缀。
    let mut expected_offset = 0u64;
    let mut any = false;
    for ext in extents.clone() {
        let ext = ext?;
        any = true;
        partition_char_to_num(ext.partition, partitions)?;
        if ext.file_offset != expected_offset {
            return Err(TapeError::Ltfs(format!(
                "文件 {} 的 extent 不连续或错序: fileoffset {}，预期 {}",
                path, ext.file_offset, expected_offset
            )));
        }
        expected_offset = expected_offset
            .checked_add(ext.byte_count)
            .ok_or_else(|| TapeError::Ltfs(format!("文件 {} 的 extent 文件范围溢出", path)))?;
        ext.byte_offset
            .checked_add(ext.byte_count)
            .ok_or_else(|| TapeError::Ltfs(format!("文件 {} 的 extent 字节范围溢出", path)))?;
        if ext.byte_count > 0 && ext.byte_offset >= u64::from(block_size) {
            return Err(TapeError::Ltfs(format!(
                "文件 {} 的 extent byteoffset {} 超出块大小 {}",
                path, ext.byte_offset, block_size
            )));
        }
    }
    if !any {
        if length != 0 {
            return Err(TapeError::Ltfs(format!("文件 {} 缺少数据 extent", path)));
        }
        return Ok(0);
    }
    if expected_offset != length {
        return Err(TapeError::Ltfs(format!(
            "文件 {} 的 extent 长度不符: 索引 {}，extent {}",
            path, length, expected_offset
        )));
    }

    let mut total: u64 = 0;
    let mut buffer = read_buffer
        .try_borrow_mut()
        .map_err(|_| TapeError::NotReady("同一卷的读取尚未完成".into()))?;
    let buf = buffer
        .get_or_insert_with(|| crate::scsi::buffer::TransferBuffer::new(block_size as usize))
        .as_mut_slice();

    for ext in extents {
        let ext = ext?;
        let partition = partition_char_to_num(ext.partition, partitions)?;
        match positioning {
            ReadPositioning::Locate => drive.locate_if_needed(partition, ext.start_block)?,
            #[cfg(feature = "fdb")]
            ReadPositioning::Forward => drive.read_forward_to(partition, ext.start_block, buf)?,
        }

        // 从 extent 起始块读起，按 byte_offset / byte_count 精确裁剪。
        let mut remaining = ext.byte_count;
        let mut first_block = true;
        while remaining > 0 {
            let n = drive.read_block(buf)?;
            if n == 0 {
                return Err(TapeError::Ltfs(format!(
                    "文件 {} 的 extent 提前结束，缺少 {} 字节",
                    path, remaining
                )));
            }
            let slice_start = if first_block {
                ext.byte_offset as usize
            } else {
                0
            };
            if slice_start >= n {
                return Err(TapeError::Ltfs(format!(
                    "文件 {} 的 extent byteoffset {} 超出首记录长度 {}",
                    path, ext.byte_offset, n
                )));
            }
            let available = n - slice_start;
            let take = remaining.min(available as u64) as usize;
            if take > 0 {
                w.write_all(&buf[slice_start..slice_start + take])?;
                total += take as u64;
                remaining -= take as u64;
            }
            first_block = false;
        }
    }
    if total != length {
        return Err(TapeError::Ltfs(format!(
            "文件 {} 长度不符: 索引 {}，读取 {}",
            path, length, total
        )));
    }
    w.flush()?;
    info!("读取 {}: {} 字节", path, total);
    Ok(total)
}

#[cfg(feature = "fdb")]
mod dp_first;
#[cfg(feature = "fdb")]
pub(crate) use dp_first::FullHeadRead;

/// Determines when this attempt must read the original IP. Reopening
/// the sealed plan never transfers a live writer's permission.
#[cfg(feature = "fdb")]
enum HomeIpOrder {
    BeforeDp([u8; 32]),
    BeforeOverwrite(dp_first::PendingHomeIp),
    AfterDp,
}

#[cfg(feature = "fdb")]
pub(crate) struct HomeIpRead {
    index: CommittedIndexConstruct,
    vcr: Bytes,
    order: HomeIpOrder,
    session: u64,
    handle: Option<uuid::Uuid>,
    execution: Option<(u64, usize)>,
}

enum MountEvidence {
    Fresh,
    #[cfg(feature = "fdb")]
    ReadLabel(LtfsLabel, Option<recovery::MountPreflight>),
}

impl<'a> LtfsVolume<'a> {
    /// 只保留已提交且受预留保护的卷；移动索引和缓冲，不复制目录树。
    pub(crate) fn into_session(self) -> Option<VolumeSession> {
        if self.dirty || !self.writable() || self.reservation_guard.is_none() {
            return None;
        }
        self.into_session_state()
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn into_clean_deferred_session(
        self,
        witness: CleanDeferredWitness,
    ) -> Option<VolumeSession> {
        if !witness.matches(self.device) {
            return None;
        }
        let device = self.device;
        let mut session = self.into_session()?;
        if session.epoch != witness.epoch || !witness.matches(device) {
            return None;
        }
        session.deferred_witness = Some(witness);
        Some(session)
    }

    fn into_session_state(self) -> Option<VolumeSession> {
        let guarded_handle = self.device.guarded_handle_id();
        if self.device.execution_guard().is_some() && guarded_handle.is_none() {
            return None;
        }
        #[cfg(feature = "fdb")]
        if guarded_handle != self.guarded_baseline {
            return None;
        }
        Some(VolumeSession {
            identity: self.device.identity().to_owned(),
            epoch: self.device.session_epoch()?,
            guarded_handle,
            #[cfg(feature = "fdb")]
            recovered_append: self.append_witness,
            #[cfg(feature = "fdb")]
            deferred_witness: None,
            label: self.label,
            working: self.working,
            index: self.index,
            committed_construct: self.committed_construct,
            mount_chain: self.mount_chain,
            block_size: self.block_size,
            write_buffer: self.write_buffer,
            read_buffer: self.read_buffer,
            p1_write_head: self.p1_write_head,
            dirty: self.dirty,
            last_dp_index: self.last_dp_index,
            last_dp_incremental: self.last_dp_incremental,
            last_ip: self.last_ip,
            incremental_depth: self.incremental_depth,
            incremental_limit: self.incremental_limit,
            recovery: self.recovery,
            writable: self.writable,
            restricted_reason: self.restricted_reason,
            hash_policy: self.hash_policy,
            reservation_guard: self.reservation_guard,
        })
    }

    /// The preceding original group must still be durably published. The
    /// permit comes from the catalog's exact live-frontier transaction.
    #[cfg(feature = "fdb")]
    pub(crate) fn next_deferred_body_start(
        &self,
        prior: &crate::managed_catalog::PublishedDeferredGroup,
    ) -> Result<BodyBatchStart> {
        self.require_deferred_pending()?;
        let state = self
            .deferred_recovery
            .as_ref()
            .expect("checked pending state");
        if state.group_count == 0
            || !state.continuous
            || state.device_epoch.is_none()
            || state.execution_guard.is_none()
            || state.guarded_handle.is_none()
            || (state.medium_token.is_some() != self.device.supports_single_medium_mutation())
            || state.source_proof != prior.source_proof()
            || state.after_view != prior.after_view()
            || state.reservation != prior.reservation()
            || self.p1_write_head != prior.body_end()
            || self.committed_construct != prior.base()
        {
            return Err(TapeError::ReadIntegrity("原已发布正文组与连续会话不同"));
        }
        let reservation = state.reservation;
        Ok(BodyBatchStart {
            index: self.committed_construct,
            partition: self.label.data_partition,
            block_size: self.block_size,
            block: self.p1_write_head,
            reservation,
        })
    }

    /// Open only the specialized deferred append path once the next original
    /// group reservation has committed. Ordinary LTFS operations remain gated.
    #[cfg(feature = "fdb")]
    pub(crate) fn begin_next_deferred_group(
        &mut self,
        prior: &crate::managed_catalog::PublishedDeferredGroup,
    ) -> Result<()> {
        let start = self.next_deferred_body_start(prior)?;
        let state = self
            .deferred_recovery
            .as_ref()
            .expect("checked pending state");
        let _lane = state
            .guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, start.reservation)?;
        self.drive.deferred_locate(1, None)?;
        let epoch = self.device.session_epoch();
        self.drive.deferred_position(1, start.block)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, start.reservation)?;
        if state.medium_token != self.device.medium_change_token()
            || state.execution_guard != self.device.execution_guard()
            || state.guarded_handle != self.device.guarded_handle_id()
            || state.device_epoch.and_then(|epoch| epoch.checked_add(1)) != epoch
            || epoch != self.device.session_epoch()
        {
            return Err(TapeError::ReadIntegrity(
                "下一延迟正文组核验期间设备资格改变",
            ));
        }
        self.deferred_recovery
            .as_mut()
            .expect("checked pending state")
            .device_epoch = epoch;
        self.require_deferred_pending()?;
        self.deferred_recovery
            .as_mut()
            .expect("checked pending state")
            .next_group = Some(self.p1_write_head);
        Ok(())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn deferred_group_base_view(&self) -> Result<[u8; 32]> {
        if let Some(state) = self.deferred_recovery.as_ref() {
            if state.next_group.is_some() && state.group_count > 0 {
                return Ok(state.after_view);
            }
            return Err(TapeError::ReadIntegrity("原延迟正文组尚未准入下一组"));
        }
        crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.index)
    }

    #[cfg(feature = "fdb")]
    fn require_deferred_append_writable(
        &self,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        if let Some(state) = self.deferred_recovery.as_ref() {
            if !self.writable
                || state.next_group.is_none()
                || state.group_count == 0
                || state.reservation != reservation
                || self.reservation_guard != Some(reservation)
                || state.execution_guard != self.device.execution_guard()
                || state.guarded_handle != self.device.guarded_handle_id()
                || state.device_epoch != self.device.session_epoch()
                || state.medium_token != self.device.medium_change_token()
            {
                return Err(TapeError::ReadIntegrity("下一延迟正文组设备资格已改变"));
            }
            return Ok(());
        }
        self.ensure_writable()
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn into_deferred_session(mut self) -> Option<DeferredVolumeSession> {
        self.require_deferred_pending().ok()?;
        if !self.deferred_recovery.as_ref()?.continuous {
            return None;
        }
        let state = self.deferred_recovery.take()?;
        Some(DeferredVolumeSession {
            session: self.into_session_state()?,
            state,
            first_group_usage: None,
            paged: false,
            read_eod: None,
        })
    }

    /// 挂载卷：读取双分区末索引并核验尾部及追加位置；一致 Full 使用正常挂载快速路径，
    /// 其他状态执行历史链核验。需要完整历史审计时用 `mount_with_budget`。
    /// 视图取 DP 末索引（可能比 IP 新）。尾部非完整时以只读挂载，不自动修复。
    pub fn mount(device: &'a dyn crate::scsi::transport::ScsiTransport) -> Result<Self> {
        Self::mount_inner(
            device,
            MountEvidence::Fresh,
            &RecoveryBudget::default(),
            false,
            false,
        )
    }

    /// Reuse only the preceding read's label. Mount still reads both
    /// partition tails and verifies the actual append position.
    #[cfg(feature = "fdb")]
    pub(crate) fn mount_after_verified_read(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        label: LtfsLabel,
    ) -> Result<Self> {
        Self::mount_inner(
            device,
            MountEvidence::ReadLabel(label, None),
            &RecoveryBudget::default(),
            false,
            false,
        )
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn mount_for_deferred_recovery(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Self> {
        Self::mount_recovery_labels(device, reservation, false)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn mount_recovery_labels(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
        require_pair: bool,
    ) -> Result<Self> {
        Self::guarded_recovery_mount(device, reservation, |probe| {
            let evidence = if require_pair {
                // Read DP first so the subsequent IP scan does not require
                // an extra IP → DP → IP round trip.
                let dp = read_data_label(probe)?;
                MountEvidence::ReadLabel(verify_label_pair(read_index_label(probe)?, dp)?, None)
            } else {
                MountEvidence::Fresh
            };
            Self::mount_checking_ip(device, probe, evidence, |_, _, _| Ok(()))
        })
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn mount_incremental_maintenance(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
        expected: CommittedIndexConstruct,
        head: CommittedIndexConstruct,
        dp_first_eod: Option<u64>,
        writer: Option<Box<VolumeSession>>,
    ) -> Result<(Self, Option<HomeIpRead>)> {
        let mut data_revision = None;
        let mut baseline = None;
        let execution = device.execution_guard();
        let volume = Self::guarded_recovery_mount(device, reservation, |probe| {
            if let Some(mount) = Self::mount_incremental_dp_first(
                device,
                probe,
                reservation,
                head,
                dp_first_eod,
                expected,
                writer,
            )? {
                baseline = Some((mount.order, mount.vcr));
                data_revision = mount.revision;
                return Ok(mount.volume);
            }
            // VCR may become readable after the IP label. A fresh VCI
            // conflict must never degrade to a generic scan hint, on any path.
            let label = read_label_only(probe)?;
            let (_, hints) = dp_first::checked_hints(probe, expected, head, None, None)?;
            let evidence = MountEvidence::ReadLabel(
                label,
                Some(recovery::MountPreflight::CheckedHints(hints)),
            );
            Self::mount_checking_ip(device, probe, evidence, |probe, label, ip| {
                verify_index_label_mapping(label)?;
                // A handle-local SG epoch and even two matching VCR reads cannot
                // exclude an overwrite via another handle. Keep the late IP read
                // unless every medium change is independently observable.
                if let Some(medium) = probe.medium_change_token()
                    && let Some(vcr) = Mam::new(probe)
                        .read_vcr_deferred()?
                        .filter(|v| super::mam::vcr_is_valid(v))
                {
                    let candidate = ip
                        .last_index
                        .as_ref()
                        .filter(|index| {
                            ip.tail == recovery::TailKind::Complete
                                && index.start_block == P0_INDEX_BLOCK
                                && index.end_block.checked_add(1) == Some(ip.eod)
                                && CommittedIndexConstruct::recovered(index) == expected
                        })
                        .ok_or(TapeError::ReadIntegrity("归槽原 IP 与 FDB 保留索引不同"))?;
                    Self::verify_index_on_device(
                        probe,
                        label.blocksize,
                        0,
                        candidate,
                        reservation,
                        None,
                    )?;
                    baseline = Some((HomeIpOrder::BeforeDp(medium), vcr));
                }
                // Only a live controller record from this load can stand in
                // for the DP label. SG still reads both labels on this mount.
                let data = if baseline.is_some()
                    && !probe.has_sg_session_epoch()
                    && let Some(record) = probe.retained_partition_record(1, LABEL_BLOCK)?
                {
                    require_dp_revision(probe, &record.revision)?;
                    data_revision = Some(record.revision);
                    LtfsLabel::parse(&record.bytes)?
                } else {
                    read_data_label(probe)?
                };
                verify_label_pair(label.clone(), data)?;
                Ok(())
            })
        })?;
        if let Some(revision) = data_revision {
            require_dp_revision(device, &revision)?;
        }
        let session = device
            .session_epoch()
            .ok_or(TapeError::ReadIntegrity("归槽原 IP 挂载会话丢失"))?;
        Ok((
            volume,
            baseline.map(|(order, vcr)| HomeIpRead {
                order,
                index: expected,
                vcr,
                session,
                handle: device.guarded_handle_id(),
                execution,
            }),
        ))
    }

    #[cfg(feature = "fdb")]
    fn mount_checking_ip(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        probe: &dyn crate::scsi::transport::ScsiTransport,
        evidence: MountEvidence,
        check_ip: impl FnOnce(
            &dyn crate::scsi::transport::ScsiTransport,
            &LtfsLabel,
            &recovery::PartitionScan,
        ) -> Result<()>,
    ) -> Result<Self> {
        Self::mount_inner_observed(
            device,
            probe,
            None,
            evidence,
            &RecoveryBudget::default(),
            false,
            false,
            |label, ip| check_ip(probe, label, ip),
        )
    }

    #[cfg(feature = "fdb")]
    fn guarded_recovery_mount(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        reservation: crate::scsi::reservation::ReservationKey,
        mount: impl FnOnce(&dyn crate::scsi::transport::ScsiTransport) -> Result<Self>,
    ) -> Result<Self> {
        let guarded_handle = device.qualify_guarded_lane()?;
        let _lane = guarded_handle
            .map(|id| device.pin_guarded_lane(Some(id)))
            .transpose()?;
        if device.session_epoch().is_none() {
            return Err(TapeError::Refused {
                reason: "延迟正文恢复需要设备状态代次".into(),
            });
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
        let medium_before = device.medium_change_token();
        let probe = DeferredMountProbe {
            inner: device,
            expected_handle: guarded_handle,
            failure: std::cell::RefCell::new(None),
        };
        let mounted = mount(&probe);
        if let Some(detail) = probe.failure.borrow().as_ref() {
            return Err(TapeError::Refused {
                reason: detail.clone(),
            });
        }
        let mut volume = mounted?;
        let mounted_epoch = device.session_epoch();
        let mounted_medium = device.medium_change_token();
        if medium_before != mounted_medium || mounted_epoch.is_none() {
            return Err(TapeError::Refused {
                reason: "延迟正文恢复挂载期间介质或执行资格改变".into(),
            });
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
        if mounted_epoch.is_none()
            || mounted_epoch != device.session_epoch()
            || mounted_medium != device.medium_change_token()
            || guarded_handle != device.guarded_handle_id()
        {
            return Err(TapeError::Refused {
                reason: "延迟正文恢复挂载-预留核验期间设备状态改变".into(),
            });
        }
        volume.set_reservation_guard(Some(reservation));
        volume.deferred_mount = Some((reservation, mounted_epoch, mounted_medium, guarded_handle));
        Ok(volume)
    }

    /// Same append-safety checks as mount, with a smaller per-construct cap
    /// while the other reclaim drive is using its share of the index budget.
    #[cfg(feature = "fdb")]
    pub(crate) fn mount_for_reclaim_preflight(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        label: LtfsLabel,
        head: CommittedIndexConstruct,
        dp_eod: u64,
        max_index_bytes: usize,
    ) -> Result<Self> {
        let budget = RecoveryBudget {
            max_index_bytes,
            ..RecoveryBudget::default()
        };
        Self::mount_inner(
            device,
            MountEvidence::ReadLabel(label, Some(recovery::MountPreflight::Reclaim(head, dp_eod))),
            &budget,
            false,
            true,
        )
    }

    /// 使用指定搜索预算执行完整历史链核验（不走正常挂载的 Full 快速路径）。
    pub fn mount_with_budget(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        budget: &RecoveryBudget,
    ) -> Result<Self> {
        Self::mount_inner(device, MountEvidence::Fresh, budget, true, false)
    }

    fn mount_inner(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        evidence: MountEvidence,
        budget: &RecoveryBudget,
        verify_history: bool,
        preserve_capacity_error: bool,
    ) -> Result<Self> {
        Self::mount_inner_observed(
            device,
            device,
            None,
            evidence,
            budget,
            verify_history,
            preserve_capacity_error,
            |_, _| Ok(()),
        )
    }

    fn mount_inner_observed(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        observer: &dyn crate::scsi::transport::ScsiTransport,
        capture: Option<&mut recovery::TakeoverRecords>,
        evidence: MountEvidence,
        budget: &RecoveryBudget,
        verify_history: bool,
        preserve_capacity_error: bool,
        check_ip: impl FnOnce(&LtfsLabel, &recovery::PartitionScan) -> Result<()>,
    ) -> Result<Self> {
        // 1. 读 P0 label
        let (label, preflight) = match evidence {
            MountEvidence::Fresh => (read_label_only(observer)?, None),
            #[cfg(feature = "fdb")]
            MountEvidence::ReadLabel(label, preflight) => (label, preflight),
        };
        let block_size = label.blocksize;
        info!(
            "LTFS label: version={} uuid={} blocksize={} compression={}",
            label.version, label.volume_uuid, block_size, label.compression
        );

        // 2. D02 恢复协议：末索引、尾部、链、追加位置
        let mut mount_chain = Vec::new();
        let report = if verify_history {
            recovery::recover(observer, &label, budget)?
        } else {
            recovery::recover_for_mount(
                observer,
                &label,
                budget,
                preserve_capacity_error,
                preflight,
                capture,
                |ip| check_ip(&label, ip),
                |entry| mount_chain.push(entry),
            )?
        };
        Self::from_recovery_report(device, label, report, mount_chain, budget)
    }

    fn from_recovery_report(
        device: &'a dyn crate::scsi::transport::ScsiTransport,
        label: LtfsLabel,
        report: RecoveryReport,
        mount_chain: Vec<recovery::IndexEvidence>,
        budget: &RecoveryBudget,
    ) -> Result<Self> {
        let block_size = label.blocksize;
        if let Some(reason) = report.restricted_reason() {
            return Err(TapeError::RecoveryRestricted { reason });
        }
        let view = report
            .view()
            .expect("restricted_reason() checked view presence");
        let index = view.index.clone();
        let committed_construct = CommittedIndexConstruct::recovered(view);
        info!(
            "index gen={} highest_uid={} (dp_tail={:?}, ip_tail={:?}, writable={})",
            index.generation,
            index.highest_file_uid,
            report.dp.tail,
            report.ip.tail,
            report.append_ok
        );

        // 3. P1 append point = 恢复报告中的 EOD。
        let p1_write_head = report.dp.eod.max(P1_DATA_START);
        let dp = report.dp.last_index.as_ref();
        let last_dp_index = dp.and_then(|c| {
            if c.index.incremental {
                c.index.previous_location
            } else {
                Some(c.index.self_location)
            }
        });
        let last_dp_incremental = dp
            .filter(|c| c.index.incremental)
            .map(|c| c.index.self_location);
        let last_ip = report
            .ip
            .last_index
            .as_ref()
            .map(|c| (c.index.generation, c.start_block));
        for note in report
            .notes
            .iter()
            .chain(&report.dp.notes)
            .chain(&report.ip.notes)
        {
            debug!("恢复备注: {}", note);
        }
        let lossy = !index.unknown_elements.is_empty();
        // <volumelockstate>：unlocked / locked / permlocked（IBM LTFS 的取值）。
        // 除 unlocked 外一律不写；不认识的取值也按锁定处理。
        let locked = index
            .volume_lock_state
            .as_deref()
            .is_some_and(|v| v != "unlocked");
        let writable = report.append_ok && !lossy && !locked;
        let restricted_reason = if writable {
            None
        } else if locked {
            Some(format!(
                "卷已锁定 (volumelockstate={})，只读挂载",
                index.volume_lock_state.as_deref().unwrap_or("")
            ))
        } else if lossy {
            // 重写索引会丢掉这些元素，所以不允许写入。
            Some(format!(
                "索引含本实现不会回写的元素，只读挂载: {}",
                index.unknown_elements.join(", ")
            ))
        } else {
            Some(format!(
                "恢复只读: dp_tail={:?} ip_tail={:?}",
                report.dp.tail, report.ip.tail
            ))
        };
        debug!("P1 write head (EOD) = {}", p1_write_head);

        Ok(Self {
            device,
            drive: TapeDrive::new(device),
            mam: Mam::new(device),
            label,
            working: index.clone(),
            index,
            committed_construct,
            mount_chain,
            #[cfg(feature = "fdb")]
            commit_vcr: None,
            #[cfg(feature = "fdb")]
            append_witness: None,
            #[cfg(feature = "fdb")]
            paged_checkpoint_eod: None,
            block_size,
            write_buffer: None,
            read_buffer: std::cell::RefCell::new(None),
            p1_write_head,
            dirty: false,
            last_dp_index,
            last_dp_incremental,
            last_ip,
            incremental_depth: report.incremental_depth,
            incremental_limit: 5.min(budget.max_chain_len),
            recovery: report,
            writable,
            restricted_reason,
            hash_policy: HashPolicy::default(),
            reservation_guard: None,
            #[cfg(feature = "fdb")]
            deferred_recovery: None,
            #[cfg(feature = "fdb")]
            deferred_mount: None,
            #[cfg(feature = "fdb")]
            guarded_baseline: device.guarded_handle_id(),
            #[cfg(feature = "fdb")]
            deferred_fixed_group: None,
        })
    }

    /// 挂载时的恢复报告。
    pub fn recovery(&self) -> &RecoveryReport {
        &self.recovery
    }

    /// 是否允许追加写入（D02 放行检查通过且此后没有失败的提交）。
    pub fn writable(&self) -> bool {
        self.writable && self.reject_deferred_ordinary().is_ok()
    }

    /// 不可写时的原因。
    pub fn restricted_reason(&self) -> Option<&str> {
        self.restricted_reason.as_deref()
    }

    /// 尚未被成功提交覆盖的追加文件路径（工作索引中有、已发布视图中没有或长度不同）。
    pub fn pending_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.working
            .walk_files(|p, f| match self.index.find_file(p) {
                Some(pf) if pf.length == f.length && pf.meta.file_uid == f.meta.file_uid => {}
                _ => out.push(p.to_string()),
            });
        out
    }

    /// One newly appended file before the index commit. This is only a
    /// physical receipt candidate; readers must keep using `index()` until S4.
    #[cfg(feature = "fdb")]
    pub(crate) fn pending_file_node(&self, path: &str) -> Option<&super::index::FileNode> {
        if !self.writable || !self.dirty {
            return None;
        }
        let pending = self.working.find_file(path)?;
        if self.reject_deferred_ordinary().is_err() {
            #[cfg(feature = "fdb")]
            {
                let start = self.deferred_recovery.as_ref()?.next_group?;
                if (pending.length != 0 && pending.extents.is_empty())
                    || pending.extents.iter().any(|extent| {
                        extent.partition != self.label.data_partition || extent.start_block < start
                    })
                {
                    return None;
                }
            }
            #[cfg(not(feature = "fdb"))]
            return None;
        }
        if self
            .index
            .find_file(path)
            .is_some_and(|committed| committed.meta.file_uid == pending.meta.file_uid)
        {
            return None;
        }
        Some(pending)
    }

    /// Read-only input to the persisted reclaim augmentation planner. The
    /// working tree and append boundary are provisional until the original S4.
    #[cfg(feature = "fdb")]
    pub(crate) fn reclaim_pending_index(&self) -> Result<(&LtfsIndex, u64)> {
        self.ensure_writable()?;
        if !self.dirty {
            return Err(TapeError::Ltfs("回收批次尚无待提交正文".into()));
        }
        let index_start = self
            .p1_write_head
            .checked_add(1)
            .ok_or_else(|| TapeError::Ltfs("回收批次索引位置溢出".into()))?;
        Ok((&self.working, index_start))
    }

    /// 为 P0 与 P1 写入 VCI（各自的最新索引位置）。驱动器不提供 VCR 时跳过并记录。
    fn write_vci_all(&self, p1_index_block: u64, checkpoint: bool) -> Result<()> {
        self.write_vci_all_mode(p1_index_block, checkpoint, false, None)
            .map(|_| ())
    }

    fn check_deferred_handle(&self) -> Result<()> {
        #[cfg(feature = "fdb")]
        if self
            .deferred_recovery
            .as_ref()
            .is_some_and(|state| state.guarded_handle != self.device.guarded_handle_id())
        {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
        }
        Ok(())
    }

    fn write_vci_all_mode(
        &self,
        p1_index_block: u64,
        checkpoint: bool,
        strict: bool,
        mut shared: Option<&mut SharedBodyEnd>,
    ) -> Result<Option<Bytes>> {
        if strict {
            self.check_deferred_handle()?;
        }
        if let Some(witness) = shared.as_ref() {
            witness.check(self.device)?;
        }
        let Some(vcr) = (if strict {
            self.mam.read_vcr_deferred()
        } else {
            self.mam.read_vcr()
        })?
        else {
            debug!("驱动器未提供 VCR，跳过 VCI 更新");
            return Ok(None);
        };
        if strict {
            self.check_deferred_handle()?;
        }
        if let Some(witness) = shared.as_ref() {
            witness.check(self.device)?;
        }
        if !super::mam::vcr_is_valid(&vcr) {
            debug!("VCR 无效（全 0/全 1），跳过 VCI 更新");
            return Ok(None);
        }
        let ip = if checkpoint {
            Some((self.working.generation, P0_INDEX_BLOCK))
        } else {
            self.last_ip
        };
        for (partition, entry) in [
            (0u8, ip),
            (1u8, Some((self.working.generation, p1_index_block))),
        ] {
            let Some((generation, block)) = entry else {
                continue;
            };
            let vci = VolumeCoherencyInfo {
                vcr: vcr.to_vec(),
                generation,
                block,
                volume_uuid: self.label.volume_uuid,
            };
            let mam = Mam::with_partition(self.device, partition);
            if strict {
                self.check_deferred_handle()?;
            }
            if let Some(witness) = shared.as_ref() {
                witness.check(self.device)?;
            }
            if strict {
                mam.write_vci_deferred(&vci)?;
            } else {
                mam.write_vci(&vci)?;
            }
            if let Some(witness) = shared.as_mut() {
                witness.advance(self.device, crate::scsi::cdb::opcode::WRITE_ATTRIBUTE)?;
            }
        }
        if strict {
            self.check_deferred_handle()?;
        }
        Ok(Some(vcr))
    }

    fn reject_deferred_ordinary(&self) -> Result<()> {
        #[cfg(feature = "fdb")]
        if self.deferred_recovery.is_some() || self.deferred_mount.is_some() {
            return Err(TapeError::Refused {
                reason: "延迟正文原检查点尚未结清".into(),
            });
        }
        Ok(())
    }

    fn ensure_writable(&self) -> Result<()> {
        self.reject_deferred_ordinary()?;
        if self.writable {
            Ok(())
        } else {
            Err(TapeError::RecoveryRestricted {
                reason: self
                    .restricted_reason
                    .clone()
                    .unwrap_or_else(|| "卷为只读".to_string()),
            })
        }
    }

    /// 提交失败：冻结本卷追加（结果未定，须重新挂载经恢复协议核实）。已发布视图不变。
    fn freeze_after_commit_failure(&mut self, stage: &str, err: &TapeError) {
        self.writable = false;
        self.restricted_reason = Some(format!("提交在 {} 阶段失败，结果未定: {}", stage, err));
        warn!(
            "commit 失败于 {}: {}；卷转为只读，重新挂载后按恢复协议核实",
            stage, err
        );
    }

    pub fn label(&self) -> &LtfsLabel {
        &self.label
    }

    /// 已发布的已提交视图。
    pub fn index(&self) -> &LtfsIndex {
        &self.index
    }

    /// Index staged by the current fenced write before the commit barrier.
    #[cfg(feature = "fdb")]
    pub(crate) fn staged_index(&self) -> &LtfsIndex {
        &self.working
    }

    /// Original clean append position under the current PR.
    #[cfg(feature = "fdb")]
    pub(crate) fn body_append_start(&mut self) -> Result<BodyBatchStart> {
        let index = self.verified_committed_index_construct()?;
        let reservation = self.reservation_guard.expect("verified guarded volume");
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        Ok(BodyBatchStart {
            index,
            partition: self.label.data_partition,
            block_size: self.block_size,
            block: self.p1_write_head,
            reservation,
        })
    }

    /// Before an original group's admission, fix its execution lane. If the
    /// path was rechecked since the clean baseline, verify the actual volume
    /// again under the new lane. Never renew an unresolved deferred attempt.
    #[cfg(feature = "fdb")]
    pub(crate) fn first_deferred_body_start(
        &mut self,
    ) -> Result<(
        BodyBatchStart,
        Option<crate::scsi::transport::GuardedLaneScope<'a>>,
    )> {
        self.ensure_writable()?;
        if self.dirty {
            return Err(TapeError::Refused {
                reason: "卷仍有未提交的文件，不能重新核验延迟正文通道".into(),
            });
        }
        let device = self.device;
        let fresh = device.qualify_guarded_lane()?;
        let lane = fresh
            .map(|id| device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let expected = self.body_append_start()?;
        if fresh != self.guarded_baseline {
            let mut observed = Self::mount_for_deferred_recovery(device, expected.reservation)?;
            let actual = observed.verified_deferred_recovery_index_construct()?;
            if actual != expected.index
                || observed.p1_write_head != expected.block
                || observed.label.data_partition != expected.partition
                || observed.block_size != expected.block_size
                || !observed.writable
            {
                return Err(TapeError::ReadIntegrity("重新核验的延迟正文物理基线不同"));
            }
            // This is a clean independently verified baseline, not recovery
            // of an existing body. No earlier append/session proof survives.
            observed.deferred_mount = None;
            observed.hash_policy = self.hash_policy;
            *self = observed;
        }
        Ok((expected, lane))
    }

    /// The caller has reserved the entire initial member sequence and holds
    /// the first-group lane. Do not enable this scope for a second group.
    #[cfg(feature = "fdb")]
    pub(crate) fn begin_deferred_fixed_group(&mut self) -> Result<()> {
        self.begin_deferred_fixed_group_inner(false)
    }

    #[cfg(feature = "fdb")]
    fn begin_deferred_fixed_group_inner(&mut self, continuing: bool) -> Result<()> {
        if self.deferred_fixed_group.is_some()
            || (!continuing && (self.deferred_recovery.is_some() || self.dirty))
            || (continuing
                && !self
                    .deferred_recovery
                    .as_ref()
                    .is_some_and(|state| state.next_group == Some(self.p1_write_head)))
        {
            return Err(TapeError::ReadIntegrity("固定正文组原基线不同"));
        }
        let (Some(handle), Some(execution), Some(reservation)) = (
            self.device.guarded_handle_id(),
            self.device.execution_guard(),
            self.reservation_guard,
        ) else {
            return Ok(());
        };
        if self.device.session_epoch().is_none()
            || (self.device.medium_change_token().is_some()
                && !self.device.supports_single_medium_mutation())
        {
            return Ok(());
        }
        if self.guarded_baseline != Some(handle) {
            return Err(TapeError::ReadIntegrity("固定正文组原执行通道不同"));
        }
        self.require_deferred_append_writable(reservation)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if !continuing {
            self.drive.locate_if_needed(1, self.p1_write_head)?;
        }
        self.drive.deferred_position(1, self.p1_write_head)?;
        let before = self.device.session_epoch();
        let medium = self.device.medium_change_token();
        let Some(header) = self.drive.begin_deferred_fixed_group()? else {
            return Ok(());
        };
        let epoch = self
            .device
            .session_epoch()
            .ok_or(TapeError::ReadIntegrity("固定正文组缺少设备代次"))?;
        if continuing
            && (before.and_then(|epoch| epoch.checked_add(1)) != Some(epoch)
                || medium != self.device.medium_change_token())
        {
            return Err(TapeError::ReadIntegrity("分页连续固定通道模式切换证据不同"));
        }
        let group = DeferredFixedGroup {
            header,
            end: self.p1_write_head,
            epoch,
            medium: self.device.medium_change_token(),
            execution,
            handle,
            reservation,
        };
        group.check(self.device)?;
        if continuing {
            let state = self
                .deferred_recovery
                .as_mut()
                .expect("verified continuation");
            state.device_epoch = Some(group.epoch);
            state.medium_token = group.medium;
        }
        self.deferred_fixed_group = Some(group);
        Ok(())
    }

    /// A paged cohort needs the exact fixed group and original lane before
    /// any constituent body can be issued.
    #[cfg(feature = "fdb")]
    pub(crate) fn begin_paged_fixed_group(&mut self) -> Result<()> {
        self.begin_deferred_fixed_group_inner(self.deferred_recovery.is_some())?;
        if self.deferred_fixed_group.is_none() {
            return Err(TapeError::ReadIntegrity("分页正文组不能建立固定写入通道"));
        }
        Ok(())
    }

    /// Recheck the actual device once at the group boundary before returning
    /// to variable mode; the original WFM0 protocol still independently
    /// checks the physical end and holder before publishing any member.
    #[cfg(feature = "fdb")]
    pub(crate) fn finish_deferred_fixed_group(&mut self) -> Result<()> {
        self.finish_deferred_fixed_group_inner().map(|_| ())
    }

    /// Preserve the final exact fixed-group execution witness for a paged
    /// original. Its multi-transaction staging must not rebase the channel.
    #[cfg(feature = "fdb")]
    pub(crate) fn finish_paged_fixed_group(&mut self) -> Result<SharedBodyEnd> {
        self.finish_deferred_fixed_group_inner()?
            .ok_or(TapeError::ReadIntegrity("分页正文组缺少原固定写入证明"))
    }

    #[cfg(feature = "fdb")]
    fn finish_deferred_fixed_group_inner(&mut self) -> Result<Option<SharedBodyEnd>> {
        if let Some(mut group) = self.deferred_fixed_group.take() {
            group.check(self.device)?;
            if group.end != self.p1_write_head || self.reservation_guard != Some(group.reservation)
            {
                return Err(TapeError::ReadIntegrity("固定正文组实际末块或预留不同"));
            }
            self.require_body_append_end(group.reservation, group.end)?;
            group.check(self.device)?;
            self.drive.finish_deferred_fixed_group(group.header)?;
            group.epoch = group
                .epoch
                .checked_add(1)
                .ok_or(TapeError::ReadIntegrity("正文设备代次溢出"))?;
            group.check(self.device)?;
            self.drive.deferred_position(1, group.end)?;
            group.check(self.device)?;
            if let Some(state) = self
                .deferred_recovery
                .as_mut()
                .filter(|state| state.next_group.is_some())
            {
                state.device_epoch = Some(group.epoch);
                state.medium_token = group.medium;
            }
            return Ok(Some(SharedBodyEnd {
                reservation: group.reservation,
                end_block: group.end,
                session: Some(group.epoch),
                medium: group.medium,
                execution: Some(group.execution),
                guarded_handle: Some(group.handle),
            }));
        }
        Ok(None)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_group_member_append_end(
        &self,
        reservation: crate::scsi::reservation::ReservationKey,
        end_block: u64,
    ) -> Result<()> {
        #[cfg(feature = "fdb")]
        if let Some(group) = &self.deferred_fixed_group {
            group.check(self.device)?;
            if group.reservation != reservation
                || self.reservation_guard != Some(reservation)
                || group.end != end_block
                || self.p1_write_head != end_block
            {
                return Err(TapeError::ReadIntegrity("固定正文组成员末块或预留不同"));
            }
            return Ok(());
        }
        self.require_body_append_end(reservation, end_block)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn append_position(&self) -> u64 {
        self.p1_write_head
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_body_append_end(
        &self,
        reservation: crate::scsi::reservation::ReservationKey,
        end_block: u64,
    ) -> Result<()> {
        if self.reservation_guard != Some(reservation) || self.p1_write_head != end_block {
            return Err(TapeError::NotReady("正文实际末块或预留身份不符".into()));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        self.drive.require_exact_position(1, end_block)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn freeze_original_body_confirmation(&mut self, error: &TapeError) {
        self.freeze_after_commit_failure("body_confirmation", error);
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn supports_deferred_execution(&self) -> bool {
        self.device.execution_guard().is_some()
    }

    /// Retain the deferred attempt locally until a specialized remount can
    /// recover its original body or checkpoint, including on an unknown reply.
    #[cfg(feature = "fdb")]
    pub(crate) fn retain_deferred_body_attempt(
        &mut self,
        reservation: crate::scsi::reservation::ReservationKey,
    ) {
        self.writable = false;
        #[cfg(feature = "fdb")]
        {
            self.deferred_fixed_group = None;
        }
        let guarded_handle = self
            .deferred_recovery
            .as_ref()
            .map_or(self.guarded_baseline, |state| state.guarded_handle);
        self.deferred_mount = Some((
            reservation,
            self.device.session_epoch(),
            self.device.medium_change_token(),
            guarded_handle,
        ));
    }

    /// Keep the exact completed v9 body channel through page staging and the
    /// original persistence barrier.
    #[cfg(feature = "fdb")]
    pub(crate) fn paged_body_end_witness(
        &self,
        reservation: crate::scsi::reservation::ReservationKey,
        end_block: u64,
    ) -> Result<SharedBodyEnd> {
        self.require_deferred_append_writable(reservation)?;
        if !self.dirty
            || self.deferred_recovery.is_some()
            || self
                .device
                .execution_guard()
                .is_none_or(|guard| guard.0 != reservation.round())
        {
            return Err(TapeError::ReadIntegrity("分页正文暂存前原执行证据不同"));
        }
        let witness = SharedBodyEnd {
            reservation,
            end_block,
            session: self.device.session_epoch(),
            medium: self.device.medium_change_token(),
            execution: self.device.execution_guard(),
            guarded_handle: self.guarded_baseline,
        };
        self.require_paged_registration_witness(&witness)?;
        Ok(witness)
    }

    /// Pin the original physical persistence observation while its paged
    /// metadata registration runs across multiple FDB transactions.
    #[cfg(feature = "fdb")]
    pub(crate) fn paged_registration_witness(
        &self,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<SharedBodyEnd> {
        let (key, session, medium, guarded_handle, execution) =
            if let Some(state) = &self.deferred_recovery {
                (
                    state.reservation,
                    state.device_epoch,
                    state.medium_token,
                    state.guarded_handle,
                    state.execution_guard,
                )
            } else {
                let (key, session, medium, handle) = self
                    .deferred_mount
                    .ok_or(TapeError::ReadIntegrity("分页正文缺少原屏障设备证明"))?;
                (key, session, medium, handle, self.device.execution_guard())
            };
        if key != reservation || execution.is_none_or(|guard| guard.0 != key.round()) {
            return Err(TapeError::ReadIntegrity("分页正文原屏障预留不同"));
        }
        let witness = SharedBodyEnd {
            reservation,
            end_block: self.p1_write_head,
            session,
            medium,
            execution,
            guarded_handle,
        };
        self.require_paged_registration_witness(&witness)?;
        Ok(witness)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_paged_registration_witness(&self, witness: &SharedBodyEnd) -> Result<()> {
        if self.reservation_guard != Some(witness.reservation)
            || self.p1_write_head != witness.end_block
        {
            return Err(TapeError::ReadIntegrity("分页正文原屏障实际末块改变"));
        }
        witness.check_original(self.device)
    }

    /// Expose the exact registered original's transport only while the same
    /// physical group and working view remain continuously authenticated.
    #[cfg(feature = "fdb")]
    pub(crate) fn registered_paged_publication_device(
        &self,
        source: [u8; 32],
        groups: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<(&'a dyn crate::scsi::transport::ScsiTransport, SharedBodyEnd)> {
        self.require_deferred_pending()?;
        let state = self
            .deferred_recovery
            .as_ref()
            .expect("verified pending state");
        if state.group_count != groups || !state.continuous || state.source_proof != source {
            return Err(TapeError::ReadIntegrity("分页发布原正文组证明不同"));
        }
        Ok((self.device, self.paged_registration_witness(reservation)?))
    }

    /// Keep the proven original tail in its continuous device session after
    /// the immutable FDB registration. Do not reconstruct it from a stale index.
    #[cfg(feature = "fdb")]
    pub(crate) fn activate_registered_deferred_body(
        &mut self,
        reservation: crate::scsi::reservation::ReservationKey,
        base: CommittedIndexConstruct,
        end: u64,
        source_proof: [u8; 32],
        after_view: [u8; 32],
    ) -> Result<()> {
        let prior = self.deferred_recovery.as_ref();
        let guarded_handle = prior.map_or_else(
            || self.deferred_mount.and_then(|(_, _, _, id)| id),
            |state| state.guarded_handle,
        );
        if self.device.execution_guard().is_some() && guarded_handle.is_none() {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
        }
        let _lane = guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let continuing =
            prior.is_some_and(|state| state.next_group.is_some() && state.group_count > 0);
        if self.deferred_mount
            != Some((
                reservation,
                self.device.session_epoch(),
                self.device.medium_change_token(),
                self.device.guarded_handle_id(),
            ))
            || self.reservation_guard != Some(reservation)
            || self.committed_construct != base
            || self.p1_write_head != end
            || !self.dirty
            || (prior.is_some() && !continuing)
            || (continuing
                && prior.is_some_and(|state| {
                    state.medium_token != self.device.medium_change_token()
                        || state.device_epoch != self.device.session_epoch()
                        || state.execution_guard != self.device.execution_guard()
                        || state.guarded_handle != self.device.guarded_handle_id()
                }))
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.working)?
                != after_view
        {
            return Err(TapeError::ReadIntegrity(
                "原延迟正文连续状态与已登记证明不同",
            ));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        self.drive.deferred_position(1, end)?;
        if self.deferred_mount
            != Some((
                reservation,
                self.device.session_epoch(),
                self.device.medium_change_token(),
                self.device.guarded_handle_id(),
            ))
            || self.device.guarded_handle_id() != guarded_handle
        {
            return Err(TapeError::ReadIntegrity("原延迟正文连续状态在核验期间改变"));
        }
        let source_proof = if continuing {
            let mut hash = Sha256::new();
            hash.update(b"tape-rs/deferred-common-checkpoint/1");
            hash.update(prior.expect("checked original group").source_proof);
            hash.update(source_proof);
            hash.finalize().into()
        } else {
            source_proof
        };
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof,
            after_view,
            reservation,
            device_epoch: self.device.session_epoch(),
            medium_token: self.device.medium_change_token(),
            physical_done: false,
            periodic_vcr: None,
            continuous: true,
            group_count: if continuing {
                prior
                    .unwrap()
                    .group_count
                    .checked_add(1)
                    .ok_or(TapeError::ReadIntegrity("原正文组计数溢出"))?
            } else {
                1
            },
            next_group: None,
            execution_guard: self.device.execution_guard(),
            guarded_handle,
        });
        self.writable = true;
        Ok(())
    }

    /// Metadata-only groups have no new body to flush. Recheck the original
    /// writable session, holder and exact stationary position.
    #[cfg(feature = "fdb")]
    pub(crate) fn require_empty_deferred_body(
        &self,
        reservation: crate::scsi::reservation::ReservationKey,
        end: u64,
    ) -> Result<()> {
        self.require_deferred_append_writable(reservation)?;
        if !self.dirty {
            return Err(TapeError::ReadIntegrity("空正文缺少待提交目录"));
        }
        if self.reservation_guard != Some(reservation) || self.p1_write_head != end {
            return Err(TapeError::ReadIntegrity("空正文原末块或预留不同"));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        self.drive.deferred_position(1, end)?;
        self.require_deferred_append_writable(reservation)
    }

    /// A non-immediate zero-count FILEMARKS barrier for the exact original
    /// body range. This experimental proof does not publish or change the
    /// committed index identity. The caller must retain the original intent.
    #[cfg(feature = "fdb")]
    pub(crate) fn persist_original_body_append(
        &mut self,
        reservation: crate::scsi::reservation::ReservationKey,
        end_block: u64,
    ) -> Result<()> {
        self.persist_original_body_append_inner(reservation, end_block, None)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn persist_paged_body_append(&mut self, witness: &mut SharedBodyEnd) -> Result<()> {
        self.require_paged_registration_witness(witness)?;
        self.persist_original_body_append_inner(
            witness.reservation,
            witness.end_block,
            Some(witness),
        )
    }

    #[cfg(feature = "fdb")]
    fn persist_original_body_append_inner(
        &mut self,
        reservation: crate::scsi::reservation::ReservationKey,
        end_block: u64,
        paged: Option<&mut SharedBodyEnd>,
    ) -> Result<()> {
        self.require_deferred_append_writable(reservation)?;
        if !self.dirty {
            return Err(TapeError::Refused {
                reason: "正文屏障必须覆盖当前待提交正文".into(),
            });
        }
        let mut continuation = self
            .deferred_recovery
            .as_ref()
            .filter(|state| state.next_group.is_some())
            .map(|state| SharedBodyEnd {
                reservation,
                end_block,
                session: state.device_epoch,
                medium: state.medium_token,
                execution: state.execution_guard,
                guarded_handle: state.guarded_handle,
            });
        let mut witness = paged.or(continuation.as_mut());
        let _lane = witness
            .as_ref()
            .and_then(|w| w.guarded_handle)
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let exact_position = || {
            if self.reservation_guard != Some(reservation) || self.p1_write_head != end_block {
                return Err(TapeError::ReadIntegrity("原延迟正文实际末块或预留不同"));
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
            self.drive.deferred_position(1, end_block)
        };
        let result = (|| {
            exact_position().map_err(|error| ("body_position", error))?;
            if let Some(witness) = witness.as_ref() {
                witness
                    .check_original(self.device)
                    .map_err(|error| ("body_position", error))?;
            }
            self.issue_original_body_barrier()
                .map_err(|error| ("body_barrier", error))?;
            if let Some(witness) = witness.as_mut() {
                witness
                    .advance_original(self.device, crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    .map_err(|error| ("body_barrier", error))?;
            }
            exact_position().map_err(|error| ("body_position_after", error))?;
            if let Some(witness) = witness.as_ref() {
                witness
                    .check_original(self.device)
                    .map_err(|error| ("body_position_after", error))?;
            }
            Ok(())
        })();
        self.finish_commit(result)?;
        if let Some(witness) = witness {
            witness.check_original(self.device)?;
            if let Some(state) = self
                .deferred_recovery
                .as_mut()
                .filter(|state| state.next_group.is_some())
            {
                state.medium_token = witness.medium;
                state.device_epoch = witness.session;
            }
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn issue_original_body_barrier(&self) -> Result<()> {
        let response = self
            .device
            .execute_no_data(&crate::scsi::cdb::write_filemarks(0), 60_000)?;
        let clean_sense = response.sense.received_len() == 0
            || response.sense.current_condition() == Some((0, 0, 0));
        if !clean_sense
            || response.sense.ili
            || response.sense.eom
            || response.sense.filemark
            || response.transferred != 0
        {
            return Err(TapeError::ScsiCommand {
                status: response.status,
                sense_key: response.sense.sense_key,
                asc: response.sense.asc,
                ascq: response.sense.ascq,
                sense: Some(Box::new(response.sense)),
            });
        }
        response.require_good()
    }

    #[cfg(feature = "fdb")]
    fn persist_shared_body_append(&mut self, witness: &mut SharedBodyEnd) -> Result<()> {
        self.require_deferred_append_writable(witness.reservation)?;
        self.persist_verified_shared_body(witness)
    }

    #[cfg(feature = "fdb")]
    fn persist_verified_shared_body(&mut self, witness: &mut SharedBodyEnd) -> Result<()> {
        if !self.dirty
            || self.reservation_guard != Some(witness.reservation)
            || self.p1_write_head != witness.end_block
        {
            return Err(TapeError::ReadIntegrity("共享正文屏障原预留或实际末块不同"));
        }
        let device = self.device;
        let _lane = device.pin_guarded_lane(witness.guarded_handle)?;
        let exact_position = |witness: &SharedBodyEnd| -> Result<()> {
            let guarded = SharedBarrierReadGuard { device, witness };
            crate::scsi::reservation::verify_holder_without_ua_retry(
                &guarded,
                witness.reservation,
            )?;
            TapeDrive::new(&guarded).deferred_position(1, witness.end_block)?;
            witness.check(device)
        };
        exact_position(witness)?;
        // The shared proof accepts only a strict SG result, including the raw
        // residual. Keep the ordinary body barrier implementation unchanged.
        self.drive.deferred_body_barrier()?;
        witness.advance(device, crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)?;
        exact_position(witness)
    }

    /// S4 index identity from the last successful sync or a verified mount.
    /// A failed/indeterminate commit never advances this published identity.
    pub fn committed_index_construct(&self) -> CommittedIndexConstruct {
        self.committed_construct
    }

    /// Raft round and permission identity enforced on every device command.
    pub fn guarded_execution(&self) -> Option<(u64, usize)> {
        self.device.execution_guard()
    }

    /// Return an index identity suitable for an owner-fenced catalog update.
    /// A caller must still check its own control-plane owner epoch before
    /// publishing anything. This check proves only the current device holder
    /// and the last successful, clean LTFS view.
    pub fn verified_committed_index_construct(&mut self) -> Result<CommittedIndexConstruct> {
        self.ensure_writable()?;
        if self.dirty {
            return Err(TapeError::Refused {
                reason: "卷仍有未提交的文件，不能记录活动索引".into(),
            });
        }
        self.verified_recovery_index_construct()
    }

    /// Stage one deterministic node change after the caller has durably admitted
    /// its intent. This only changes working state; it neither commits nor
    /// publishes an FDB inode. The surrounding device actor must check policy.
    #[cfg(feature = "fdb")]
    pub fn stage_node_mutation(
        &mut self,
        plan: &crate::managed_catalog::NodeMutationPlan,
    ) -> Result<()> {
        let previous = self.verified_committed_index_construct()?;
        if crate::managed_catalog::ActiveIndexIdentity::from(previous) != plan.context().previous {
            return Err(TapeError::Catalog("节点变更来源与已提交构造不符".into()));
        }
        plan.stage(&mut self.working)
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        self.dirty = true;
        Ok(())
    }

    /// Stage a retained rename projection after durable admission by the
    /// device actor. No media write or logical namespace publication occurs.
    #[cfg(feature = "fdb")]
    pub fn stage_node_rename(
        &mut self,
        plan: &crate::managed_catalog::NodeRenameMediaPlan,
        view: &crate::managed_catalog::NodeRenameVolumeProjection,
        max_database_bytes: u64,
    ) -> Result<()> {
        let current = self.verified_committed_index_construct()?;
        if crate::managed_catalog::ActiveIndexIdentity::from(current)
            != plan.recipe().source_index()
        {
            return Err(TapeError::Catalog("rename 来源与已提交构造不符".into()));
        }
        plan.require_projection(view)
            .and_then(|()| plan.require_source(&self.index, max_database_bytes))
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        let name = std::mem::take(&mut self.working.root.name);
        self.working.root = crate::ltfs::index::DirectoryNode {
            name,
            ..Default::default()
        };
        // The old working tree has been dropped; do not retain a third tree.
        if let Err(error) = plan.stage_tree(&mut self.working, view) {
            self.writable = false;
            self.restricted_reason = Some(format!("rename 工作索引重建失败: {error}"));
            return Err(TapeError::Catalog(error.to_string()));
        }
        self.incremental_depth = self.incremental_limit;
        self.dirty = true;
        Ok(())
    }

    /// Only a clean, owner-fenced, confirmed media construct can produce S4.
    /// The global original participant ledger must separately accept it.
    #[cfg(feature = "fdb")]
    pub fn node_rename_evidence(
        &mut self,
        plan: &crate::managed_catalog::NodeRenameMediaPlan,
        max_database_bytes: u64,
    ) -> Result<crate::managed_catalog::NodeRenameS4Evidence> {
        let current = self.verified_committed_index_construct()?;
        plan.evidence(&self.index, current.into(), max_database_bytes)
            .map_err(|error| TapeError::Catalog(error.to_string()))
    }

    /// A media proof only: the request's durable FDB ledger must still compare
    /// owner, route and intent before atomically publishing the logical change.
    #[cfg(feature = "fdb")]
    pub fn node_mutation_evidence(
        &mut self,
        plan: &crate::managed_catalog::NodeMutationPlan,
    ) -> Result<crate::managed_catalog::NodeMutationEvidence> {
        let current = self.verified_committed_index_construct()?;
        plan.evidence(&self.index, current.into())
            .map_err(|error| TapeError::Catalog(error.to_string()))
    }

    /// Prove the original rename was not committed; no replay or FDB closure.
    #[cfg(feature = "fdb")]
    pub fn node_rename_absence_evidence(
        &mut self,
        plan: &crate::managed_catalog::NodeRenameMediaPlan,
        budget: u64,
    ) -> Result<crate::managed_catalog::NodeRenameAbsenceEvidence> {
        let current = self.verified_committed_index_construct()?;
        plan.absence_evidence(&self.index, current.into(), budget)
            .map_err(|error| TapeError::Catalog(error.to_string()))
    }
    /// Explicit original-rename T1/T2 Discard; current FDB authority is separate.
    #[cfg(feature = "fdb")]
    pub fn discard_node_rename_tail(
        &mut self,
        plan: &crate::managed_catalog::NodeRenameMediaPlan,
        budget: u64,
    ) -> Result<crate::managed_catalog::NodeRenameAbsenceEvidence> {
        if self.dirty {
            return Err(TapeError::Catalog(
                "rename 修尾要求重新挂载的确定恢复视图".into(),
            ));
        }
        let current = self.verified_recovery_index_construct()?;
        plan.require_discard_source(&self.index, current.into(), budget)
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        self.close_tail(TailPolicy::Discard)?;
        self.node_rename_absence_evidence(plan, budget)
    }

    /// Prove an unchanged source or an already completed Discard under PR.
    /// No writes, persistent attempt closure, or automatic replay occur here.
    #[cfg(feature = "fdb")]
    pub fn node_mutation_absence_evidence(
        &mut self,
        plan: &crate::managed_catalog::NodeMutationPlan,
    ) -> Result<crate::managed_catalog::NodeMutationAbsenceEvidence> {
        let current = self.verified_committed_index_construct()?;
        plan.absence_evidence(&self.index, current.into())
            .map_err(|error| TapeError::Catalog(error.to_string()))
    }

    /// Prove the exact latest closed DP and a known incomplete IP without
    /// changing either partition. Only the dedicated recovery goal may repair it.
    #[cfg(feature = "fdb")]
    pub fn reclaim_metadata_checkpoint_evidence(
        &mut self,
        task: &crate::managed_catalog::ReclaimMetadataWrite,
        original: &crate::ltfs::recovery::CapturedIndexSource,
        budget: &RecoveryBudget,
    ) -> Result<crate::managed_catalog::ReclaimMetadataCheckpointEvidence> {
        if self.dirty {
            return Err(TapeError::Catalog("IP 恢复前提不能使用未提交工作树".into()));
        }
        let current = self.verified_recovery_index_construct()?;
        let target = recovery::capture_dp_checkpoint_source(&self.drive, &self.label, budget)?;
        if target.construct() != current {
            return Err(TapeError::Catalog(
                "IP 恢复 DP 实读与刚挂载的构造不同".into(),
            ));
        }
        let opening_only = if self.recovery.ip.tail == recovery::TailKind::UnindexedData
            && self.recovery.ip.last_index.is_none()
            && self.recovery.ip.eod == P1_DATA_START + 1
        {
            self.drive.locate(0, P1_DATA_START, true)?;
            let mut record = vec![0u8; self.block_size as usize];
            let n = self.drive.read_block(&mut record)?;
            let position = self.drive.read_position()?;
            n == 0 && position.partition == 0 && position.block_number == P1_DATA_START + 1
        } else {
            false
        };
        let round = self.reservation_guard.expect("verified guard").round();
        crate::managed_catalog::ReclaimMetadataCheckpointEvidence::from_report(
            task,
            round,
            &target,
            original,
            &self.recovery,
            opening_only,
        )
        .map_err(|error| TapeError::Catalog(error.to_string()))
    }

    /// Execute only the original goal's verified checkpoint. Full DP needs only
    /// IP; an Incremental DP requires a new Full checkpoint on both partitions
    /// (SNIA LTFS 2.5.1 §§5.4.3,H.1). No file or directory is added.
    #[cfg(feature = "fdb")]
    pub fn checkpoint_reclaim_metadata(
        &mut self,
        task: &crate::managed_catalog::ReclaimMetadataWrite,
        original: &crate::ltfs::recovery::CapturedIndexSource,
        budget: &RecoveryBudget,
    ) -> Result<()> {
        if !task.recovering() {
            return Err(TapeError::Catalog("检查点写入要求原持久恢复阶段".into()));
        }
        let evidence = self.reclaim_metadata_checkpoint_evidence(task, original, budget)?;
        let round = self.reservation_guard.expect("verified guard").round();
        evidence
            .require(task, round)
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        if self.recovery.dp.eod != evidence.dp_eod()
            || self.verified_recovery_index_construct()? != evidence.current()
        {
            return Err(TapeError::Catalog("检查点执行改变刚核实的 DP".into()));
        }
        self.ensure_writable()?;
        if evidence.current().incremental {
            if !task.checkpointing()
                || evidence.current()
                    != task
                        .plan()
                        .previous_source()
                        .map_err(|error| TapeError::Catalog(error.to_string()))?
                        .head()
            {
                return Err(TapeError::RecoveryRestricted {
                    reason: "原增量 DP 需要显式 Checkpointing 阶段，不能仅重写 IP".into(),
                });
            }
            self.dirty = true;
            self.commit_mode(false, true)
        } else {
            let result = self.checkpoint_existing();
            self.finish_commit(result)
        }
    }

    /// Read-only precondition for journaling this exact metadata attempt's tail
    /// Discard. The serialized caller checks the original task, Permission and PR
    /// on every command. Positioning may settle already buffered writes.
    #[cfg(feature = "fdb")]
    pub fn reclaim_metadata_tail_evidence(
        &mut self,
        task: &crate::managed_catalog::ReclaimMetadataWrite,
        original: &crate::ltfs::recovery::CapturedIndexSource,
    ) -> Result<crate::managed_catalog::ReclaimMetadataTailEvidence> {
        if self.dirty {
            return Err(TapeError::Catalog(
                "元数据修尾前提要求重新挂载，不能使用工作树".into(),
            ));
        }
        let current = self.verified_recovery_index_construct()?;
        let round = self.reservation_guard.expect("verified guard").round();
        crate::managed_catalog::ReclaimMetadataTailEvidence::from_report(
            task,
            round,
            original,
            &self.recovery,
            current,
        )
        .map_err(|error| TapeError::Catalog(error.to_string()))
    }

    /// Explicitly append a Discard index for this original node attempt's T1/T2
    /// tail. The original committed source is checked before any tail write.
    /// The caller still enforces current FDB ownership, policy and execution.
    #[cfg(feature = "fdb")]
    pub fn discard_node_mutation_tail(
        &mut self,
        plan: &crate::managed_catalog::NodeMutationPlan,
    ) -> Result<crate::managed_catalog::NodeMutationAbsenceEvidence> {
        if self.dirty {
            return Err(TapeError::Catalog(
                "节点修尾要求重新挂载的确定恢复视图".into(),
            ));
        }
        let current = self.verified_recovery_index_construct()?;
        plan.require_absence_source(&self.index, current.into())
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        self.close_tail(TailPolicy::Discard)?;
        self.node_mutation_absence_evidence(plan)
    }

    /// Verify the PR and committed view even when T1/T2 makes the volume
    /// read-only. A recovery caller must separately classify that tail.
    pub fn verified_recovery_index_construct(&mut self) -> Result<CommittedIndexConstruct> {
        if self.reservation_guard.is_none() {
            return Err(TapeError::Refused {
                reason: "卷没有设备预留守护，不能记录活动索引".into(),
            });
        }
        self.check_reservation_guard()?;
        if self.committed_construct.volume_uuid != self.label.volume_uuid
            || self.committed_construct.generation != self.index.generation
            || self.committed_construct.location != self.index.self_location
        {
            return Err(TapeError::Catalog("已提交索引与卷视图不一致".into()));
        }
        Ok(self.committed_construct)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn verified_deferred_recovery_index_construct(
        &self,
    ) -> Result<CommittedIndexConstruct> {
        let key = self.reservation_guard.ok_or_else(|| TapeError::Refused {
            reason: "延迟正文恢复缺少当前设备预留".into(),
        })?;
        if (self.device.execution_guard().is_some() && self.device.guarded_handle_id().is_none())
            || self.deferred_mount
                != Some((
                    key,
                    self.device.session_epoch(),
                    self.device.medium_change_token(),
                    self.device.guarded_handle_id(),
                ))
        {
            return Err(TapeError::Refused {
                reason: "延迟正文要求当前预留下新挂载的原物理基线".into(),
            });
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)?;
        if (self.device.execution_guard().is_some() && self.device.guarded_handle_id().is_none())
            || self.deferred_mount
                != Some((
                    key,
                    self.device.session_epoch(),
                    self.device.medium_change_token(),
                    self.device.guarded_handle_id(),
                ))
        {
            return Err(TapeError::Refused {
                reason: "延迟正文原挂载资格在核验期间改变".into(),
            });
        }
        if self.committed_construct.volume_uuid != self.label.volume_uuid
            || self.committed_construct.generation != self.index.generation
            || self.committed_construct.location != self.index.self_location
        {
            return Err(TapeError::ReadIntegrity("延迟正文恢复索引与实际卷视图不同"));
        }
        Ok(self.committed_construct)
    }

    /// Preserve the original cold mount after strict, read-only original-body
    /// verification on the same pinned command lane.  The transport rejects
    /// untracked epoch changes, mutations, UA and guard changes during reads.
    #[cfg(feature = "fdb")]
    pub(crate) fn retain_deferred_mount_after_shared_reads(
        &mut self,
        transport: &crate::managed_catalog::shared_records::SharedCheckpointTransport<'_>,
    ) -> Result<()> {
        transport.require_unmodified_mount(self.device)?;
        let (reservation, _, medium, handle) = self
            .deferred_mount
            .ok_or(TapeError::ReadIntegrity("缺少共享 IP 追平原物理挂载"))?;
        if self.reservation_guard != Some(reservation)
            || self.deferred_recovery.is_some()
            || self.dirty
            || self.device.medium_change_token() != medium
            || handle.is_none()
            || self.device.guarded_handle_id() != handle
        {
            return Err(TapeError::ReadIntegrity("共享 IP 追平原挂载通道改变"));
        }
        self.deferred_mount = Some((reservation, self.device.session_epoch(), medium, handle));
        self.verified_deferred_recovery_index_construct()?;
        transport.require_unmodified_mount(self.device)
    }

    /// Re-read the exact latest DP construct under the device PR. Mount may
    /// materialize an incremental chain, so `recovery().view().index` is not
    /// necessarily the raw S4 delta needed to audit a sealed FDB batch.
    pub fn verified_committed_raw_dp_index(&mut self) -> Result<LtfsIndex> {
        let current = self.verified_committed_index_construct()?;
        let candidate = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or_else(|| TapeError::Ltfs("数据分区没有已提交索引".into()))?;
        if candidate.index.generation != current.generation
            || candidate.index.self_location != current.location
            || candidate.construct_sha256 != current.sha256
        {
            return Err(TapeError::Ltfs("数据分区索引与已提交身份不一致".into()));
        }
        recovery::verified_raw_dp_index(
            &self.drive,
            &self.label,
            candidate,
            &RecoveryBudget::default(),
        )
    }

    /// Re-read the FDB-observed predecessor under the same drive PR, then
    /// materialize any incremental chain for a Full S4 difference audit.
    #[cfg(feature = "fdb")]
    pub(crate) fn verified_materialized_dp_index(
        &mut self,
        expected: CommittedIndexConstruct,
    ) -> Result<(LtfsIndex, Vec<CommittedIndexConstruct>)> {
        let current = self.verified_committed_index_construct()?;
        if expected.volume_uuid != current.volume_uuid
            || expected.generation.checked_add(1) != Some(current.generation)
        {
            return Err(TapeError::Catalog("前代索引与当前卷代数不连续".into()));
        }
        let (prior, predecessors) = recovery::verified_materialized_dp_index(
            &self.drive,
            &self.label,
            expected.location,
            expected.generation,
            expected.sha256,
            expected.incremental,
            &RecoveryBudget::default(),
        )?;
        if self.verified_committed_index_construct()? != current {
            return Err(TapeError::Catalog("核对前代期间当前介质索引已改变".into()));
        }
        Ok((
            prior,
            predecessors
                .into_iter()
                .map(|index| CommittedIndexConstruct {
                    volume_uuid: expected.volume_uuid,
                    generation: index.generation,
                    location: index.location,
                    sha256: index.sha256,
                    incremental: index.incremental,
                })
                .collect(),
        ))
    }

    /// Stream a Full DP construct under this volume's PR. Entries remain
    /// provisional until the whole construct and the mounted head are checked.
    #[cfg(feature = "fdb")]
    pub(crate) fn scan_verified_full_dp_index<F>(
        &mut self,
        expected: CommittedIndexConstruct,
        emit: F,
    ) -> Result<LtfsIndex>
    where
        F: FnMut(crate::ltfs::index::IndexEntry) -> Result<()>,
    {
        let current = self.verified_committed_index_construct()?;
        if expected.volume_uuid != current.volume_uuid || expected.incremental {
            return Err(TapeError::Catalog("Full 索引与当前卷身份不一致".into()));
        }
        let index = recovery::scan_verified_full_dp_index(
            &self.drive,
            &self.label,
            expected.location,
            expected.generation,
            expected.sha256,
            &RecoveryBudget::default(),
            emit,
        )?;
        if self.verified_committed_index_construct()? != current {
            return Err(TapeError::Catalog("扫描期间当前介质索引已改变".into()));
        }
        Ok(index)
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    /// 文件列表 (path, size)。
    pub fn list(&self) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        self.index
            .walk_files(|p, f| out.push((p.to_string(), f.length)));
        out
    }

    /// 读取指定路径的文件内容到 writer，返回写出字节数。
    pub fn read_file_to_writer<W: Write>(&self, path: &str, w: &mut W) -> Result<u64> {
        read_index_file(
            self.device,
            &self.index,
            self.block_size,
            [self.label.index_partition, self.label.data_partition],
            path,
            w,
            &self.read_buffer,
        )
    }

    /// 追加文件：从 reader 流式写入 P1 EOD，记录 extent 到内存 index。
    /// 数据尚未持久化，需 `commit()`。
    pub fn append_file<R: Read>(&mut self, path: &str, r: &mut R) -> Result<u64> {
        self.append_file_with_xattrs(path, r, &[])
    }

    fn check_reservation_guard(&mut self) -> Result<()> {
        let Some(key) = self.reservation_guard else {
            return Ok(());
        };
        if let Err(e) = crate::scsi::reservation::verify_holder(self.device, key) {
            // 失去资格后不再允许任何写入，包括 unmount 时的自动提交
            self.writable = false;
            self.restricted_reason = Some(format!("执行资格已失去: {}", e));
            return Err(e);
        }
        Ok(())
    }

    /// Match a freshly authenticated FDB prefix to the retained original
    /// successful body session and its physically verified DP end.
    #[cfg(feature = "fdb")]
    pub(crate) fn verify_retained_paged_checkpoint(
        &self,
        plan: crate::managed_catalog::DeferredBodyRecovery,
    ) -> Result<()> {
        self.require_deferred_pending()?;
        let (base, working, bodies, end, source, after) = plan.into_parts();
        let state = self.deferred_recovery.as_ref().expect("checked pending");
        let mismatch = || TapeError::ReadIntegrity("分页连续正文与 FDB 原前缀不同");
        if !state.continuous
            || base != self.committed_construct.into()
            || source != state.source_proof
            || after != state.after_view
            || end != self.p1_write_head
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&working)? != after
        {
            return Err(mismatch());
        }
        let last = self.recovery.dp.last_index.as_ref().ok_or_else(mismatch)?;
        let mut next = last.end_block.checked_add(1).ok_or_else(mismatch)?;
        for (extent, _) in bodies {
            if extent.partition != self.label.data_partition
                || extent.byte_offset != 0
                || extent.file_offset != 0
                || extent.byte_count == 0
                || extent.start_block != next
            {
                return Err(mismatch());
            }
            next = next
                .checked_add(extent.byte_count.div_ceil(u64::from(self.block_size)))
                .ok_or_else(mismatch)?;
        }
        if next != end {
            return Err(mismatch());
        }
        Ok(())
    }

    /// Recover the exact known unindexed range under the current PR. The
    /// prior durable proof supplies the original start/end, content SHA and
    /// replayed directory. No new body WRITE is issued. The caller still
    /// needs the FDB checkpoint plan and permission before committing indexes.
    #[cfg(all(feature = "fdb", test))]
    pub(crate) fn restore_deferred_body(
        &mut self,
        plan: crate::managed_catalog::DeferredBodyRecovery,
    ) -> Result<()> {
        if !self.restore_deferred_body_with_admission(plan, || true)? {
            return Err(TapeError::ReadIntegrity("原延迟正文恢复未准入"));
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn restore_deferred_body_with_admission(
        &mut self,
        plan: crate::managed_catalog::DeferredBodyRecovery,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool> {
        self.restore_deferred_body_inner(plan, admit, DeferredRestoreBarrier::Reestablish)
    }

    /// The immutable paged registration already contains the original
    /// successful physical barrier. Cold publication still re-verifies the
    /// complete original bytes and exact current lane.
    #[cfg(feature = "fdb")]
    pub(crate) fn restore_previously_persisted_deferred_body_with_admission(
        &mut self,
        plan: crate::managed_catalog::DeferredBodyRecovery,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool> {
        self.restore_deferred_body_inner(plan, admit, DeferredRestoreBarrier::PagedObserved)
    }

    /// An immutable, completely staged paged original can re-establish its
    /// missing barrier only after exact original byte and lane verification.
    #[cfg(feature = "fdb")]
    pub(crate) fn restore_unobserved_paged_body_with_admission(
        &mut self,
        plan: crate::managed_catalog::DeferredBodyRecovery,
        admit: impl FnOnce() -> bool,
    ) -> Result<bool> {
        self.restore_deferred_body_inner(plan, admit, DeferredRestoreBarrier::PagedUnobserved)
    }

    #[cfg(feature = "fdb")]
    fn restore_deferred_body_inner(
        &mut self,
        plan: crate::managed_catalog::DeferredBodyRecovery,
        admit: impl FnOnce() -> bool,
        persistence: DeferredRestoreBarrier,
    ) -> Result<bool> {
        let (baseline, working, bodies, end, source_proof, after_view) = plan.into_parts();
        let refuse = || TapeError::RecoveryRestricted {
            reason: "延迟正文恢复的原物理基线或卷尾不同".into(),
        };
        let (_, _, medium_before, guarded_handle) = self.deferred_mount.ok_or_else(refuse)?;
        let execution_guard = self.device.execution_guard();
        if guarded_handle != self.device.guarded_handle_id() {
            return Err(refuse());
        }
        if execution_guard.is_some() && guarded_handle.is_none() {
            return Err(refuse());
        }
        let _lane = guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let current = crate::managed_catalog::ActiveIndexIdentity::from(
            self.verified_deferred_recovery_index_construct()?,
        );
        if self.device.medium_change_token() != medium_before
            || self.device.execution_guard() != execution_guard
            || self.device.guarded_handle_id() != guarded_handle
        {
            return Err(refuse());
        }
        let key = self.reservation_guard.ok_or_else(refuse)?;
        let last = self.recovery.dp.last_index.as_ref().ok_or_else(refuse)?;
        if self.deferred_recovery.is_some()
            || self.dirty
            || current != baseline
            || if bodies.is_empty() {
                self.recovery.dp.tail != recovery::TailKind::Complete
                    || self.recovery.ip.tail != recovery::TailKind::Complete
                    || !self.recovery.append_ok
            } else {
                self.recovery.dp.tail != recovery::TailKind::UnindexedData
            }
            || self.recovery.restricted_reason().is_some()
            || !self.recovery.chain_ok
            || self.recovery.ip_ahead()
            || !self.index.unknown_elements.is_empty()
            || self
                .index
                .volume_lock_state
                .as_deref()
                .is_some_and(|value| value != "unlocked")
            || self.recovery.dp.eod != end
            || self.p1_write_head != end
            || working.volume_uuid != self.index.volume_uuid
            || working.generation != self.index.generation
            || working.self_location != self.index.self_location
        {
            return Err(refuse());
        }
        // The recovered members must exactly cover the entire original
        // unindexed tail in physical append order. Check all geometry before
        // issuing a positioning or data operation.
        let start = last.end_block.checked_add(1).ok_or_else(refuse)?;
        let mut next = start;
        for (extent, _) in &bodies {
            if extent.partition != self.label.data_partition
                || extent.byte_offset != 0
                || extent.file_offset != 0
                || extent.byte_count == 0
                || extent.start_block != next
            {
                return Err(refuse());
            }
            next = next
                .checked_add(extent.byte_count.div_ceil(u64::from(self.block_size)))
                .ok_or_else(refuse)?;
        }
        if next != end {
            return Err(refuse());
        }
        let mut ip_data = false;
        working.walk_files(|_, file| {
            ip_data |= file
                .extents
                .iter()
                .any(|extent| extent.partition == self.label.index_partition)
        });
        if ip_data {
            return Err(refuse());
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)?;
        self.drive.deferred_locate(1, None)?;
        self.drive.deferred_position(1, end)?;
        if !bodies.is_empty() {
            self.drive.deferred_locate(1, Some(start))?;
            self.drive.deferred_position(1, start)?;
        }
        let has_body = !bodies.is_empty();
        let mut buffer = crate::scsi::buffer::TransferBuffer::new(self.block_size as usize);
        for (extent, digest) in bodies {
            let mut hash = Sha256::new();
            let member_end =
                extent.start_block + extent.byte_count.div_ceil(u64::from(self.block_size));
            let mut remaining = extent.byte_count;
            for block in extent.start_block..member_end {
                let used = remaining.min(u64::from(self.block_size)) as usize;
                self.drive
                    .deferred_read_record(&mut buffer.as_mut_slice()[..used])?;
                self.drive.deferred_position(1, block + 1)?;
                hash.update(&buffer.as_slice()[..used]);
                remaining -= used as u64;
            }
            if <[u8; 32]>::from(hash.finalize()) != digest {
                return Err(TapeError::ReadIntegrity(
                    "延迟正文恢复读回与原 SHA-256 不符",
                ));
            }
        }
        self.drive.deferred_locate(1, None)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)?;
        self.drive.deferred_position(1, end)?;
        if self.device.medium_change_token() != medium_before
            || self.device.execution_guard() != execution_guard
            || self.device.guarded_handle_id() != guarded_handle
        {
            return Err(TapeError::ReadIntegrity(
                "延迟正文恢复读取期间介质或许可改变",
            ));
        }
        let verified_epoch = self.device.session_epoch();
        let mut paged =
            (!matches!(persistence, DeferredRestoreBarrier::Reestablish)).then(|| SharedBodyEnd {
                reservation: key,
                end_block: end,
                session: verified_epoch,
                medium: medium_before,
                execution: execution_guard,
                guarded_handle,
            });
        if let Some(witness) = &paged {
            witness.check_original(self.device)?;
        }
        if !admit() {
            return Ok(false);
        }
        if self.device.session_epoch() != verified_epoch
            || self.device.medium_change_token() != medium_before
            || self.device.execution_guard() != execution_guard
            || self.device.guarded_handle_id() != guarded_handle
        {
            return Err(TapeError::ReadIntegrity("延迟正文原读回后设备证据改变"));
        }
        if has_body && !matches!(persistence, DeferredRestoreBarrier::PagedObserved) {
            self.drive.deferred_body_barrier()?;
            if let Some(witness) = &mut paged {
                witness
                    .advance_original(self.device, crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)?;
            }
        }
        if let Some(witness) = &paged {
            witness.check_original(self.device)?;
        }
        // The known successful WFM0 may advance the device evidence.
        // A paged original has an exact mutation witness. Keep its held
        // state across the final position check rather than recapturing it.
        let (medium_token, device_epoch) = paged.as_ref().map_or_else(
            || {
                (
                    self.device.medium_change_token(),
                    self.device.session_epoch(),
                )
            },
            |witness| (witness.medium, witness.session),
        );
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)?;
        self.drive.deferred_position(1, end)?;
        if self.device.medium_change_token() != medium_token
            || self.device.session_epoch() != device_epoch
            || self.device.execution_guard() != execution_guard
            || self.device.guarded_handle_id() != guarded_handle
        {
            return Err(TapeError::ReadIntegrity("延迟正文恢复屏障后介质或许可改变"));
        }
        if let Some(witness) = &paged {
            witness.check_original(self.device)?;
        }
        self.working = working;
        self.writable = true;
        self.restricted_reason = None;
        self.dirty = true;
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof,
            after_view,
            reservation: key,
            device_epoch,
            medium_token,
            physical_done: false,
            periodic_vcr: None,
            continuous: false,
            group_count: 1,
            next_group: None,
            execution_guard,
            guarded_handle,
        });
        Ok(true)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_deferred_ip_maintenance(
        &mut self,
        base: CommittedIndexConstruct,
        original: &DeferredIncrementalProof,
        source_proof: [u8; 32],
        update_time: String,
        checkpoint_ip: bool,
        home_ip: Option<HomeIpRead>,
    ) -> Result<PreparedDeferredCheckpoint> {
        let current = self.verified_deferred_recovery_index_construct()?;
        if current != base
            || self.dirty
            || !self.writable
            || !self.recovery.append_ok
            || self.recovery.dp.tail != recovery::TailKind::Complete
            || self.recovery.dp.eod != self.p1_write_head
            || self.retained_deferred_ip() != Some(original.retained_ip)
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.index)?
                != original.materialized_sha256
            || self.deferred_recovery.is_some()
        {
            return Err(TapeError::ReadIntegrity(
                "周期 Full 检查点原 DP/IP 或完整目录不同",
            ));
        }
        let reservation = self
            .reservation_guard
            .ok_or(TapeError::ReadIntegrity("周期 Full 检查点缺少 PR"))?;
        let medium_token = self.device.medium_change_token();
        let dp = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("周期 Full 检查点缺少原 DP"))?;
        let ip = self
            .recovery
            .ip
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("周期 Full 检查点缺少原 IP"))?;
        let (device_epoch, execution_guard, guarded_handle) = if let Some(read) = &home_ip {
            // DP-only maintenance has no subsequent IP overwrite. It must
            // already have read the actual IP after the DP and both labels.
            if !base.incremental
                || (!checkpoint_ip && !matches!(read.order, HomeIpOrder::AfterDp))
                || read.index != original.retained_ip
                || match read.order {
                    HomeIpOrder::BeforeDp(token) => Some(token) != medium_token,
                    HomeIpOrder::AfterDp | HomeIpOrder::BeforeOverwrite(_) => {
                        medium_token.is_some() || !self.device.has_sg_session_epoch()
                    }
                }
                || dp.end_block.checked_add(1) != Some(self.p1_write_head)
                || self.device.session_epoch() != Some(read.session)
                || self.device.guarded_handle_id() != read.handle
                || self.device.execution_guard() != read.execution
            {
                return Err(TapeError::ReadIntegrity("归槽原 IP 复核范围已改变"));
            }
            // This read checks the closing mark, actual EOD and final position.
            self.verify_deferred_index_records(1, dp, reservation)?;
            // The DP read itself advanced the session. VCR must not do so.
            // Bind the preparation to the original execution and this exact
            // post-read epoch, never to a fresh observation after the query.
            let at_end = self.device.session_epoch();
            if at_end.is_none()
                || self.device.guarded_handle_id() != read.handle
                || self.device.execution_guard() != read.execution
            {
                return Err(TapeError::ReadIntegrity("归槽严格读取 DP 后执行通道改变"));
            }
            if matches!(read.order, HomeIpOrder::BeforeOverwrite(_)) {
                self.mam.recheck_home_vcr(&read.vcr)?;
            } else {
                self.require_checkpoint_vcr(&read.vcr)?;
            }
            if self.device.session_epoch() != at_end
                || self.device.guarded_handle_id() != read.handle
                || self.device.execution_guard() != read.execution
            {
                return Err(TapeError::ReadIntegrity("归槽复核 VCR 期间设备会话改变"));
            }
            (at_end, read.execution, read.handle)
        } else {
            self.verify_deferred_index_records(1, dp, reservation)?;
            self.verify_deferred_index_records(0, ip, reservation)?;
            self.drive.deferred_locate(1, None)?;
            self.drive.deferred_position(1, self.p1_write_head)?;
            (
                self.device.session_epoch(),
                self.device.execution_guard(),
                self.device.guarded_handle_id(),
            )
        };
        if medium_token != self.device.medium_change_token() {
            return Err(TapeError::ReadIntegrity("周期 Full 检查点原介质改变"));
        }
        self.dirty = true;
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof,
            after_view: original.materialized_sha256,
            reservation,
            device_epoch,
            medium_token,
            physical_done: false,
            periodic_vcr: None,
            continuous: true,
            group_count: 1,
            next_group: None,
            execution_guard,
            guarded_handle,
        });
        self.prepare_checkpoint_with_order(
            update_time,
            false,
            checkpoint_ip,
            home_ip.map(|read| read.order),
        )
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_deferred_full_checkpoint(
        &mut self,
        update_time: String,
    ) -> Result<PreparedDeferredCheckpoint> {
        self.prepare_deferred_checkpoint(update_time, false, true)
    }

    #[cfg(feature = "fdb")]
    fn retained_deferred_ip(&self) -> Option<CommittedIndexConstruct> {
        let ip = self.recovery.ip.last_index.as_ref()?;
        if self.recovery.ip.tail != recovery::TailKind::Complete
            || ip.index.incremental
            || ip.index.volume_uuid != self.label.volume_uuid
            || ip.index.generation > self.committed_construct.generation
            || ip.index.self_location.partition != self.label.index_partition
            || ip.start_block != P0_INDEX_BLOCK
            || ip.end_block.checked_add(1) != Some(self.recovery.ip.eod)
            || self.last_ip != Some((ip.index.generation, ip.start_block))
        {
            return None;
        }
        Some(CommittedIndexConstruct::recovered(ip))
    }

    /// On a continuous writable volume, keep the IP Full copy until its
    /// periodic checkpoint or the bounded incremental chain requires a Full.
    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_periodic_deferred_checkpoint(
        &mut self,
        update_time: String,
        dp_only: bool,
    ) -> Result<PreparedDeferredCheckpoint> {
        const FULL_INTERVAL_SECONDS: i64 = 300;
        let now = chrono::DateTime::parse_from_rfc3339(&update_time)
            .map_err(|_| TapeError::Ltfs("延迟检查点时间无效".into()))?;
        let base_time = if dp_only {
            self.recovery.last_dp_full_time.as_deref()
        } else {
            self.recovery
                .ip
                .last_index
                .as_ref()
                .map(|ip| ip.index.update_time.as_str())
        };
        let full_is_recent = base_time
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .is_some_and(|time| {
                let age = now.signed_duration_since(time).num_seconds();
                (0..FULL_INTERVAL_SECONDS).contains(&age)
            });
        let retain_ip = self.retained_deferred_ip().is_some() && self.last_dp_index.is_some();
        let incremental =
            full_is_recent && retain_ip && self.incremental_depth < self.incremental_limit;
        self.prepare_deferred_checkpoint(
            update_time,
            incremental,
            !incremental && !(dp_only && retain_ip),
        )
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_deferred_checkpoint(
        &mut self,
        update_time: String,
        incremental: bool,
        checkpoint_ip: bool,
    ) -> Result<PreparedDeferredCheckpoint> {
        self.prepare_checkpoint_with_order(update_time, incremental, checkpoint_ip, None)
    }

    #[cfg(feature = "fdb")]
    fn prepare_checkpoint_with_order(
        &mut self,
        update_time: String,
        incremental: bool,
        checkpoint_ip: bool,
        order: Option<HomeIpOrder>,
    ) -> Result<PreparedDeferredCheckpoint> {
        let result =
            self.prepare_deferred_checkpoint_inner(update_time, incremental, checkpoint_ip, order);
        if let Err(error) = &result {
            if self.deferred_recovery.is_some() {
                self.freeze_after_commit_failure("deferred_plan", error);
            }
        }
        result
    }

    #[cfg(feature = "fdb")]
    fn prepare_deferred_checkpoint_inner(
        &mut self,
        update_time: String,
        incremental: bool,
        checkpoint_ip: bool,
        order: Option<HomeIpOrder>,
    ) -> Result<PreparedDeferredCheckpoint> {
        if (incremental && checkpoint_ip)
            || (!checkpoint_ip
                && (self.retained_deferred_ip().is_none() || self.last_dp_index.is_none()))
            || (incremental && self.incremental_depth >= self.incremental_limit)
        {
            return Err(TapeError::Refused {
                reason: "延迟增量索引超出原链边界".into(),
            });
        }
        super::index::MetadataChange {
            modify_time: Some(update_time.clone()),
            ..Default::default()
        }
        .validate()?;
        self.require_deferred_pending()?;
        if !self.dirty || self.reservation_guard.is_none() {
            return Err(TapeError::Refused {
                reason: "延迟索引检查点要求已恢复的正文和当前预留".into(),
            });
        }
        let state = self
            .deferred_recovery
            .as_ref()
            .expect("checked pending state");
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, state.reservation)?;
        let rechecked = if matches!(
            order,
            Some(HomeIpOrder::AfterDp | HomeIpOrder::BeforeOverwrite(_))
        ) {
            // The SG read ended on DP. Recheck the actual tail after VCR;
            // the sealed write keeps its independent, explicit DP LOCATE.
            let end = state.checkpoint_end(self.p1_write_head);
            Some(end.recheck_sg_end(self.device)?)
        } else {
            self.verify_checkpoint_eod()?;
            None
        };
        if state.medium_token != self.device.medium_change_token() {
            return Err(TapeError::ReadIntegrity("延迟正文检查点介质身份改变"));
        }
        let mut target = self.working.clone();
        let location = IndexLocation {
            partition: self.label.data_partition,
            start_block: self
                .p1_write_head
                .checked_add(1)
                .ok_or_else(|| TapeError::Ltfs("索引位置溢出".into()))?,
        };
        initialize_index_construct(
            &mut target,
            self.last_dp_index,
            self.last_dp_incremental,
            location,
            update_time.clone(),
            incremental,
        )?;
        let xml = if incremental {
            target.incremental_since(&self.index)?.to_xml()?
        } else {
            target.to_xml()?
        };
        let ip_sha256 = if checkpoint_ip {
            Sha256::digest(full_ip_xml(
                &target,
                self.label.index_partition,
                self.label.data_partition,
                location.start_block,
            )?)
            .into()
        } else {
            [0; 32]
        };
        let incremental_proof = if !checkpoint_ip {
            target.materialized = incremental;
            Some(DeferredIncrementalProof {
                retained_ip: self
                    .retained_deferred_ip()
                    .ok_or(TapeError::ReadIntegrity("延迟增量索引缺少原 IP Full"))?,
                ip_update_time: self
                    .recovery
                    .ip
                    .last_index
                    .as_ref()
                    .expect("retained IP verified")
                    .index
                    .update_time
                    .clone(),
                materialized_sha256:
                    crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&target)?,
            })
        } else {
            None
        };
        let state = self
            .deferred_recovery
            .as_mut()
            .expect("checked pending state");
        if let Some(session) = rechecked {
            state
                .checkpoint_end(self.p1_write_head)
                .check_at_session(self.device, Some(session))?;
            state.device_epoch = Some(session);
        } else {
            state.device_epoch = self.device.session_epoch();
        }
        Ok(PreparedDeferredCheckpoint {
            before_overwrite: match order {
                Some(HomeIpOrder::BeforeOverwrite(pending)) => Some(pending),
                _ => None,
            },
            description: DeferredCheckpointDescription {
                base: self.committed_construct,
                dp: CommittedIndexConstruct {
                    volume_uuid: target.volume_uuid,
                    generation: target.generation,
                    location,
                    sha256: Sha256::digest(&xml).into(),
                    incremental,
                },
                ip_sha256,
                incremental_proof,
                body_end: self.p1_write_head,
                update_time,
                source_proof: state.source_proof,
                after_view: state.after_view,
            },
            reservation: state.reservation,
        })
    }

    // Only a fresh retained paged checkpoint carries this exact local EOD
    // across the FDB seal. Cold and recorded plans still locate independently.
    fn verify_checkpoint_eod(&self) -> Result<()> {
        #[cfg(feature = "fdb")]
        if let Some(eod) = &self.paged_checkpoint_eod {
            if eod.end_block != self.p1_write_head
                || Some(eod.reservation) != self.reservation_guard
            {
                return Err(TapeError::ReadIntegrity("分页检查点原卷尾或预留不同"));
            }
            return eod.check(self.device);
        }
        self.drive.deferred_locate(1, None)?;
        self.drive.deferred_position(1, self.p1_write_head)
    }

    #[cfg(feature = "fdb")]
    fn require_deferred_pending(&self) -> Result<()> {
        let state = self
            .deferred_recovery
            .as_ref()
            .ok_or_else(|| TapeError::Refused {
                reason: "缺少原延迟正文恢复状态".into(),
            })?;
        if !self.writable
            || !self.dirty
            || state.physical_done
            || state.next_group.is_some()
            || (state.execution_guard.is_some() && state.guarded_handle.is_none())
            || self.reservation_guard != Some(state.reservation)
            || self.device.session_epoch() != state.device_epoch
            || self.device.execution_guard() != state.execution_guard
            || self.device.guarded_handle_id() != state.guarded_handle
            || self.device.medium_change_token() != state.medium_token
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.working)?
                != state.after_view
        {
            return Err(TapeError::Refused {
                reason: "原延迟正文恢复工作视图或执行轮次已改变".into(),
            });
        }
        Ok(())
    }

    /// The caller must have durably sealed this exact plan before invoking it.
    /// Recompute and compare both constructs before writing any filemark.
    #[cfg(feature = "fdb")]
    fn commit_prepared_deferred_checkpoint(
        &mut self,
        plan: &PreparedDeferredCheckpoint,
    ) -> Result<Option<Bytes>> {
        let checked = (|| {
            self.require_deferred_pending()?;
            let state = self
                .deferred_recovery
                .as_ref()
                .expect("checked pending state");
            if state.reservation != plan.reservation
                || state.source_proof != plan.source_proof
                || state.after_view != plan.after_view
            {
                return Err(TapeError::Refused {
                    reason: "原延迟索引检查点恢复来源不同".into(),
                });
            }
            super::index::MetadataChange {
                modify_time: Some(plan.update_time.clone()),
                ..Default::default()
            }
            .validate()?;
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, plan.reservation)
        })();
        if let Err(error) = checked {
            self.freeze_after_commit_failure("deferred_plan", &error);
            return Err(error);
        }
        let result = self.commit_inner_expected(
            plan.dp.incremental,
            plan.updates_ip(),
            false,
            Some(plan),
            None,
        );
        let post_barrier_vcr = self.finish_commit(result)?;
        self.deferred_recovery
            .as_mut()
            .expect("checked pending state")
            .physical_done = true;
        self.writable = false; // physical result still awaits FDB settlement
        Ok(post_barrier_vcr)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn commit_sealed_deferred_checkpoint(
        &mut self,
        sealed: &crate::managed_catalog::SealedDeferredCheckpoint,
    ) -> Result<VerifiedDeferredCheckpoint> {
        let baseline = self.commit_prepared_deferred_checkpoint(sealed.prepared())?;
        self.verify_full_with_barrier_vcr(
            sealed.prepared().description(),
            sealed.prepared().reservation(),
            baseline,
            FullReadback::Standard,
        )
    }

    /// The fresh DP Full was sealed after the original DP/IP mount and
    /// complete body verification under one strict checkpoint transport.
    /// Keep the retained IP observation in that lane; independently read the
    /// new DP construct at its exact physical location and EOD. A failed or
    /// unknown command still leaves the sealed plan for ordinary recovery.
    #[cfg(feature = "fdb")]
    pub(crate) fn commit_fresh_dp_checkpoint(
        &mut self,
        sealed: &crate::managed_catalog::SealedDeferredCheckpoint,
        read_label: &mut Option<Box<CheckpointReadLabel>>,
        check_original: impl Fn() -> Result<()>,
    ) -> Result<VerifiedDeferredCheckpoint> {
        let prepared = sealed.prepared();
        let description = prepared.description();
        let reservation = prepared.reservation();
        let proof = description
            .incremental_proof
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("延迟 DP 检查点缺少原 IP 证明"))?;
        self.require_deferred_pending()?;
        let state = self.deferred_recovery.as_ref().expect("checked pending");
        let guarded_handle = state.guarded_handle;
        let execution = state.execution_guard;
        let witness = SharedBodyEnd {
            reservation,
            end_block: description.body_end,
            session: state.device_epoch,
            medium: state.medium_token,
            execution,
            guarded_handle,
        };
        let _lane = self.device.pin_guarded_lane(guarded_handle)?;
        witness.check(self.device)?;
        check_original()?;
        if description.updates_ip()
            || description.dp.incremental
            || self.committed_construct != description.base
            || self.retained_deferred_ip() != Some(proof.retained_ip)
            || self
                .recovery
                .ip
                .last_index
                .as_ref()
                .map(|ip| &ip.index.update_time)
                != Some(&proof.ip_update_time)
            || !self.recovery.chain_ok
            || self.recovery.ip_ahead()
        {
            return Err(TapeError::ReadIntegrity("延迟 DP 新检查点原物理证明不同"));
        }
        let post_barrier_vcr = self.commit_prepared_deferred_checkpoint(prepared)?;
        check_original()?;
        if self.dirty
            || self.committed_construct != description.dp
            || self.retained_deferred_ip() != Some(proof.retained_ip)
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.index)?
                != proof.materialized_sha256
        {
            return Err(TapeError::ReadIntegrity("延迟 DP 新检查点实际目录不同"));
        }
        // Use the actual VCR read after WFM0 for these exact VCI writes.
        // Without it, retain independent on-media recovery.
        let Some(vcr) = post_barrier_vcr else {
            check_original()?;
            return self.verify_deferred_dp_checkpoint_on_media(description, reservation, None);
        };
        self.repair_deferred_checkpoint_vci(description, reservation, Some(vcr.clone()))?;
        check_original()?;
        let dp = recovery::IndexCandidate {
            start_block: description.dp.location.start_block,
            end_block: self
                .p1_write_head
                .checked_sub(1)
                .ok_or(TapeError::ReadIntegrity("延迟 DP 新检查点末块无效"))?,
            construct_sha256: description.dp.sha256,
            index: self.index.clone(),
        };
        // The original checkpoint located and verified the actual old EOD,
        // strictly appended every record/filemark,
        // verified the closing position and completed WFM0. Check the actual
        // new end again after that barrier and VCI readback, before moving
        // backward to read the index. On this same strict transport there
        // has been no subsequent data modification; the independent read
        // through the closing filemark must return to that exact end.
        self.drive.deferred_position(1, self.p1_write_head)?;
        check_original()?;
        let append_end = SharedBodyEnd {
            reservation,
            end_block: self.p1_write_head,
            session: self.device.session_epoch(),
            medium: self.device.medium_change_token(),
            execution,
            guarded_handle,
        };
        self.verify_deferred_index_records_with_append_end(1, &dp, reservation, Some(&append_end))?;
        let epoch = self.device.session_epoch();
        let medium = self.device.medium_change_token();
        check_original()?;
        let witness = SharedBodyEnd {
            reservation,
            end_block: self.p1_write_head,
            session: epoch,
            medium,
            execution,
            guarded_handle,
        };
        witness.check(self.device)?;
        self.recovery.dp.eod = self.p1_write_head;
        self.recovery.dp.last_index = Some(dp);
        self.recovery.dp.tail = recovery::TailKind::Complete;
        self.recovery.dp.hint_used = false;
        self.recovery.dp.back_steps = 0;
        self.recovery.dp.budget_exhausted = false;
        self.recovery.dp.notes.clear();
        self.recovery.history_checked = false;
        self.recovery.chain_depth = 0;
        self.recovery.incremental_depth = 0;
        self.recovery.chain_truncated_by_budget = false;
        self.recovery.ip_debt = true;
        self.recovery.append_ok = true;
        self.recovery.append_position = Some(self.p1_write_head);
        self.recovery.notes.clear();
        let mut file_count = 0;
        self.index.walk_files(|_, _| file_count += 1);
        let state = self
            .deferred_recovery
            .as_mut()
            .expect("committed pending state");
        state.device_epoch = epoch;
        state.medium_token = medium;
        self.deferred_mount = Some((reservation, epoch, medium, guarded_handle));
        *read_label = Some(Box::new(CheckpointReadLabel {
            label: self.label.clone(),
            device: self.device.identity().to_owned(),
            index: description.dp,
            vcr,
            witness,
        }));
        Ok(VerifiedDeferredCheckpoint {
            unload_position: None,
            description: description.clone(),
            reservation,
            file_count,
            dp_eod: self.recovery.dp.eod,
        })
    }

    /// The exact original plan has just been written under one continuous
    /// protected device session. Each index write, closing mark and final
    /// barrier completed with strict status and positions. Unknown responses
    /// always use the independent full media recovery path instead.
    #[cfg(feature = "fdb")]
    pub(crate) fn commit_continuous_deferred_checkpoint(
        &mut self,
        sealed: &crate::managed_catalog::SealedDeferredCheckpoint,
        verify_new_pair: bool,
    ) -> Result<VerifiedDeferredCheckpoint> {
        self.commit_continuous_inner(
            sealed,
            if verify_new_pair {
                ContinuousReadback::Pair
            } else {
                ContinuousReadback::End
            },
        )
    }

    /// Only a newly sealed, continuous SG home turn can hand its actual
    /// post-MAM dual readback to the original unload. Never export a remount.
    #[cfg(feature = "fdb")]
    pub(crate) fn commit_paged_home_pair(
        &mut self,
        sealed: &crate::managed_catalog::SealedDeferredCheckpoint,
        retained: &mut PagedCheckpointSession,
    ) -> Result<VerifiedDeferredCheckpoint> {
        if !retained.original_home_writer
            || !sealed.prepared().description().updates_ip()
            || !self.device.has_sg_session_epoch()
            || crate::scsi::transport::shared_medium_evidence(self.device)?.is_some()
        {
            return Err(TapeError::ReadIntegrity(
                "分页联合归槽缺少原 SG 设备或双区计划",
            ));
        }
        self.commit_continuous_inner(sealed, ContinuousReadback::PagedHome(retained))
    }

    /// Check both physical labels no later than the original IP overwrite.
    /// Only a fresh plan may combine its IP EOD proof with the readback.
    /// A replay verifies EOD independently and retains both label checks.
    #[cfg(feature = "fdb")]
    pub(crate) fn commit_incremental_home_pair(
        &mut self,
        sealed: &crate::managed_catalog::SealedDeferredCheckpoint,
        newly_sealed: bool,
        old_ip: Option<&CommittedIndexConstruct>,
    ) -> Result<VerifiedDeferredCheckpoint> {
        let description = sealed.prepared().description();
        if !description.base.incremental || !description.updates_ip() {
            return Err(TapeError::ReadIntegrity("归槽缺少原增量及双区完整索引计划"));
        }
        self.commit_continuous_inner(
            sealed,
            ContinuousReadback::IncrementalHome {
                newly_sealed,
                old_ip,
            },
        )
    }

    #[cfg(feature = "fdb")]
    fn commit_continuous_inner(
        &mut self,
        sealed: &crate::managed_catalog::SealedDeferredCheckpoint,
        readback: ContinuousReadback<'_>,
    ) -> Result<VerifiedDeferredCheckpoint> {
        if !self
            .deferred_recovery
            .as_ref()
            .is_some_and(|state| state.continuous)
        {
            return Err(TapeError::Refused {
                reason: "缺少连续原正文设备会话".into(),
            });
        }
        let guarded_handle = self
            .deferred_recovery
            .as_ref()
            .and_then(|state| state.guarded_handle);
        let _lane = guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let prepared = sealed.prepared();
        let description = prepared.description();
        let reservation = prepared.reservation();
        let baseline = self.commit_prepared_deferred_checkpoint(prepared)?;
        let post_write_medium = self.device.medium_change_token();
        let post_write_session = self.device.session_epoch();
        let fresh_incremental_home = matches!(
            readback,
            ContinuousReadback::IncrementalHome {
                newly_sealed: true,
                ..
            }
        ) && baseline.is_some();
        let paged_home = matches!(readback, ContinuousReadback::PagedHome(_));
        let combine_ip_eod = fresh_incremental_home || paged_home;
        // Take the lease after both index and MAM writes but before either
        // readback. Only an all-handle lease excludes foreign motion after
        // the last physical EOD read. SG must still seek again after FDB.
        let dp_lease = if fresh_incremental_home
            && post_write_medium.is_some()
            && self.device.supports_single_medium_mutation()
        {
            self.device
                .retained_partition_record(1, LABEL_BLOCK)?
                .map(|record| record.revision)
        } else {
            None
        };
        if self.dirty || self.committed_construct != description.dp {
            return Err(TapeError::ReadIntegrity("延迟索引连续提交物理身份不同"));
        }
        if description.updates_ip() {
            if self.last_ip != Some((description.dp.generation, P0_INDEX_BLOCK)) {
                return Err(TapeError::ReadIntegrity("延迟索引连续提交 IP 代次不同"));
            }
            let ip_xml = full_ip_xml(
                &self.index,
                self.label.index_partition,
                self.label.data_partition,
                description.dp.location.start_block,
            )?;
            if <[u8; 32]>::from(Sha256::digest(&ip_xml)) != description.ip_sha256 {
                return Err(TapeError::ReadIntegrity("延迟索引连续提交 IP 构造不同"));
            }
            let ip_end =
                P0_INDEX_BLOCK + ip_xml.len().div_ceil(self.block_size as usize) as u64 + 1;
            self.drive.deferred_position(0, ip_end)?;
            // A fresh home pair verifies the actual IP EOD with its
            // mandatory record readback before leaving IP.
            if !combine_ip_eod {
                self.drive.deferred_locate(0, None)?;
                self.drive.deferred_position(0, ip_end)?;
            }
            if post_write_medium != self.device.medium_change_token() {
                return Err(TapeError::ReadIntegrity(
                    "延迟索引连续提交 IP 末块核验期间介质状态改变",
                ));
            }
        } else {
            let proof = description
                .incremental_proof
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("延迟增量索引缺少原证明"))?;
            if self.retained_deferred_ip() != Some(proof.retained_ip)
                || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.index)?
                    != proof.materialized_sha256
            {
                return Err(TapeError::ReadIntegrity(
                    "延迟增量索引连续物化视图或 IP 不同",
                ));
            }
            self.drive.deferred_position(1, self.p1_write_head)?;
        }
        // Without a valid post-barrier VCR neither a DP-only checkpoint
        // nor a pair can rely on the retained in-memory constructs.
        let Some(vcr) = baseline else {
            return self.verify_full_with_barrier_vcr(
                description,
                reservation,
                None,
                match readback {
                    ContinuousReadback::IncrementalHome { old_ip, .. } => old_ip
                        .copied()
                        .map_or(FullReadback::IncrementalHome, FullReadback::OrdinaryHome),
                    _ => FullReadback::Standard,
                },
            );
        };
        let incremental_pair = matches!(readback, ContinuousReadback::IncrementalHome { .. });
        let expected_medium = if incremental_pair || paged_home {
            // Replaying a sealed plan still requires the independent IP
            // EOD seek above. Pin its resulting session for VCI readback.
            let readback_session = if combine_ip_eod {
                post_write_session
            } else {
                self.device.session_epoch()
            };
            if incremental_pair {
                crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
                self.check_deferred_handle()?;
            }
            // Both attributes just returned success. A mismatch is an
            // interrupted original, not permission to write another pair.
            for (partition, block) in [
                (0, P0_INDEX_BLOCK),
                (1, description.dp.location.start_block),
            ] {
                let actual = Mam::with_partition(self.device, partition).read_vci_deferred()?;
                if !actual.is_some_and(|vci| {
                    super::mam::vcr_matches(&vci.vcr, &vcr)
                        && vci.volume_uuid == description.dp.volume_uuid
                        && vci.generation == description.dp.generation
                        && vci.block == block
                }) {
                    return Err(TapeError::ReadIntegrity("归槽新写入的 VCI 回读不同"));
                }
            }
            if incremental_pair {
                self.require_checkpoint_vcr(&vcr)?;
                crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
                self.check_deferred_handle()?;
            }
            if post_write_medium != self.device.medium_change_token()
                || self.device.session_epoch() != readback_session
            {
                return Err(TapeError::ReadIntegrity(
                    "归槽新索引属性回读期间设备或介质改变",
                ));
            }
            post_write_medium
        } else {
            self.repair_deferred_checkpoint_vci(description, reservation, Some(vcr.clone()))?;
            self.device.medium_change_token()
        };
        let dp = recovery::IndexCandidate {
            start_block: description.dp.location.start_block,
            end_block: self.p1_write_head - 1,
            construct_sha256: description.dp.sha256,
            index: self.index.clone(),
        };
        let ip = if description.updates_ip() {
            let mut ip = self.index.clone();
            ip.self_location = IndexLocation {
                partition: self.label.index_partition,
                start_block: P0_INDEX_BLOCK,
            };
            ip.previous_incremental_location = None;
            ip.previous_location = Some(description.dp.location);
            let bytes = ip.to_xml()?;
            let end = P0_INDEX_BLOCK + bytes.len().div_ceil(self.block_size as usize) as u64;
            Some(recovery::IndexCandidate {
                start_block: P0_INDEX_BLOCK,
                end_block: end,
                construct_sha256: description.ip_sha256,
                index: ip,
            })
        } else {
            None
        };
        // Both forced promotion and a newly sealed combined return must
        // verify both actual constructs before recording the physical pair.
        if !matches!(readback, ContinuousReadback::End)
            && let Some(ip) = &ip
        {
            self.verify_full_ip_then_dp(
                ip,
                &dp,
                reservation,
                Some(&vcr),
                if fresh_incremental_home && prepared.checks_ip_before_overwrite() {
                    PairVerification::OriginalWriter
                } else if paged_home {
                    PairVerification::LabelsAndIndexes
                } else {
                    PairVerification::Indexes
                },
            )?;
        } else {
            self.drive.deferred_locate(1, None)?;
            self.drive.deferred_position(1, self.p1_write_head)?;
        }
        let epoch = self.device.session_epoch();
        let medium = self.device.medium_change_token();
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if expected_medium != medium
            || self.device.guarded_handle_id() != guarded_handle
            || epoch.is_none()
            || self.device.session_epoch() != epoch
            || self.device.medium_change_token() != medium
        {
            return Err(TapeError::ReadIntegrity("延迟索引连续提交执行状态改变"));
        }
        // The final DP position and exact constructs have been proven under
        // the same execution guard. Preserve the current evidence for the
        // next append instead of retaining the stale mount report.
        self.recovery.dp.eod = self.p1_write_head;
        self.recovery.dp.last_index = Some(dp);
        self.recovery.dp.tail = recovery::TailKind::Complete;
        self.recovery.dp.hint_used = false;
        self.recovery.dp.back_steps = 0;
        self.recovery.dp.budget_exhausted = false;
        self.recovery.dp.notes.clear();
        if let Some(ip) = ip {
            self.recovery.ip.eod = ip.end_block + 1;
            self.recovery.ip.last_index = Some(ip);
            self.recovery.ip.tail = recovery::TailKind::Complete;
            self.recovery.ip.hint_used = false;
            self.recovery.ip.back_steps = 0;
            self.recovery.ip.budget_exhausted = false;
            self.recovery.ip.notes.clear();
        }
        self.recovery.history_checked = false;
        self.recovery.chain_depth = self.incremental_depth;
        self.recovery.incremental_depth = self.incremental_depth;
        self.recovery.chain_truncated_by_budget = false;
        self.recovery.ip_debt = !description.updates_ip();
        self.recovery.append_position = Some(self.p1_write_head);
        self.recovery.notes.clear();
        let mut file_count = 0;
        self.index.walk_files(|_, _| file_count += 1);
        let state = self
            .deferred_recovery
            .as_mut()
            .ok_or(TapeError::ReadIntegrity("延迟索引连续提交状态缺失"))?;
        state.device_epoch = epoch;
        state.medium_token = medium;
        // The only expected motion after the attribute writes is the
        // final DP EOD locate. A repair or another command breaks that link.
        state.periodic_vcr = if description.dp.incremental
            && !description.updates_ip()
            && medium.is_none()
            && self.device.has_sg_session_epoch()
            && post_write_session.and_then(|start| start.checked_add(1)) == epoch
        {
            vcr.as_ref().try_into().ok()
        } else {
            None
        };
        if let ContinuousReadback::PagedHome(output) = readback {
            let end = state.checkpoint_end(self.recovery.dp.eod);
            end.check(self.device)?;
            output.unload_end = Some(VerifiedUnloadEnd {
                end,
                position: UnloadPosition::Data { vcr },
            });
        }
        let unload_position = if let Some(dp_revision) = dp_lease {
            require_dp_revision(self.device, &dp_revision)?;
            state
                .checkpoint_end(self.recovery.dp.eod)
                .check(self.device)?;
            Some(UnloadPosition::Attested {
                at: AttestedEnd::Data,
                dp_revision,
            })
        } else if fresh_incremental_home && medium.is_none() && self.device.has_sg_session_epoch() {
            state
                .checkpoint_end(self.recovery.dp.eod)
                .check(self.device)?;
            Some(UnloadPosition::RecheckData)
        } else {
            None
        };
        self.deferred_mount = Some((reservation, epoch, medium, guarded_handle));
        Ok(VerifiedDeferredCheckpoint {
            unload_position,
            description: description.clone(),
            reservation,
            file_count,
            dp_eod: self.recovery.dp.eod,
        })
    }

    /// Release only the strict mount restriction after confirming a clean,
    /// already committed DP Full and its exact retained IP. The caller still
    /// verifies the FDB debt and the independent loaded-drive append proof.
    #[cfg(feature = "fdb")]
    pub(crate) fn verify_clean_deferred_dp_full(
        &mut self,
        base: CommittedIndexConstruct,
        original: &DeferredIncrementalProof,
        source_proof: [u8; 32],
    ) -> Result<()> {
        self.describe_deferred_ip_catchup(base, original, source_proof)?;
        if !self.writable
            || self.dirty
            || self.deferred_recovery.is_some()
            || self.p1_write_head != self.recovery.dp.eod
        {
            return Err(TapeError::ReadIntegrity("DP Full 恢复缺少干净可追加卷尾"));
        }
        self.deferred_mount = None;
        Ok(())
    }

    /// Construct the IP copy from the already verified DP Full. The original
    /// physical DP identity is the target as well as the source.
    #[cfg(feature = "fdb")]
    fn describe_deferred_ip_catchup(
        &self,
        base: CommittedIndexConstruct,
        original: &DeferredIncrementalProof,
        source_proof: [u8; 32],
    ) -> Result<DeferredCheckpointDescription> {
        if base.incremental
            || self.retained_deferred_ip() != Some(original.retained_ip)
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.index)?
                != original.materialized_sha256
        {
            return Err(TapeError::ReadIntegrity("IP 追平原 DP/IP 或目录不同"));
        }
        let description = Self::ip_copy_description(&self.index, base, original, source_proof)?;
        self.require_exact_deferred_dp(&description)?;
        Ok(description)
    }

    #[cfg(feature = "fdb")]
    fn ip_copy_description(
        index: &LtfsIndex,
        base: CommittedIndexConstruct,
        original: &DeferredIncrementalProof,
        source_proof: [u8; 32],
    ) -> Result<DeferredCheckpointDescription> {
        Ok(DeferredCheckpointDescription {
            base,
            dp: base,
            ip_sha256: Sha256::digest(full_ip_xml(
                index,
                original.retained_ip.location.partition,
                base.location.partition,
                base.location.start_block,
            )?)
            .into(),
            incremental_proof: None,
            body_end: base
                .location
                .start_block
                .checked_sub(1)
                .ok_or(TapeError::ReadIntegrity("IP 追平原 DP 位置无效"))?,
            update_time: index.update_time.clone(),
            source_proof,
            after_view: original.materialized_sha256,
        })
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_deferred_ip_catchup<'mount>(
        &'mount mut self,
        base: CommittedIndexConstruct,
        original: &'mount DeferredIncrementalProof,
        source_proof: [u8; 32],
        transport: Option<
            &'mount crate::managed_catalog::shared_records::SharedCheckpointTransport<'mount>,
        >,
    ) -> Result<PreparedIpCatchup<'mount, 'a>> {
        let description = self.describe_deferred_ip_catchup(base, original, source_proof)?;
        if let Some(transport) = transport {
            // The exact DP read ended at physical EOD on this strict lane.
            self.retain_deferred_mount_after_shared_reads(transport)?;
        }
        Ok(PreparedIpCatchup {
            volume: self,
            original,
            description,
            transport,
        })
    }

    #[cfg(feature = "fdb")]
    fn require_same_catchup_label(&self, current: &Self) -> Result<()> {
        if current.label.to_xml()? != self.label.to_xml()? {
            return Err(TapeError::ReadIntegrity("IP 追平恢复期间实际卷标改变"));
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn recover_deferred_ip_catchup(
        &mut self,
        recorded: &crate::managed_catalog::RecordedDeferredCheckpoint,
        original: &DeferredIncrementalProof,
        require_final_label_pair: bool,
    ) -> Result<VerifiedDeferredCheckpoint> {
        self.recover_completed_deferred_checkpoint_inner(
            recorded,
            Some(original),
            None,
            None,
            if require_final_label_pair {
                FullReadback::OrdinaryHome(original.retained_ip)
            } else {
                FullReadback::Standard
            },
        )
    }

    /// Lost physical-checkpoint response: verify the recorded original Full
    /// pair at its exact media positions. Never issue a second DP append.
    #[cfg(feature = "fdb")]
    pub(crate) fn recover_completed_deferred_checkpoint(
        &mut self,
        recorded: &crate::managed_catalog::RecordedDeferredCheckpoint,
    ) -> Result<VerifiedDeferredCheckpoint> {
        self.recover_completed_deferred_checkpoint_inner(
            recorded,
            None,
            None,
            None,
            FullReadback::Standard,
        )
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn recover_incremental_home_pair(
        &mut self,
        recorded: &crate::managed_catalog::RecordedDeferredCheckpoint,
        original: &DeferredIncrementalProof,
        sealed_writer: bool,
    ) -> Result<VerifiedDeferredCheckpoint> {
        let plan = recorded.description();
        if !plan.base.incremental
            || !plan.updates_ip()
            || plan.dp.incremental
            || plan.after_view != original.materialized_sha256
        {
            return Err(TapeError::ReadIntegrity("归槽恢复缺少原增量和双区计划"));
        }
        self.recover_completed_deferred_checkpoint_inner(
            recorded,
            None,
            Some(original.retained_ip),
            None,
            if sealed_writer {
                FullReadback::OrdinaryHome(original.retained_ip)
            } else {
                FullReadback::IncrementalHome
            },
        )
    }

    #[cfg(feature = "fdb")]
    fn recover_completed_deferred_checkpoint_inner(
        &mut self,
        recorded: &crate::managed_catalog::RecordedDeferredCheckpoint,
        catchup: Option<&DeferredIncrementalProof>,
        home_ip: Option<CommittedIndexConstruct>,
        retained_transport: Option<
            &crate::managed_catalog::shared_records::SharedCheckpointTransport<'_>,
        >,
        readback: FullReadback,
    ) -> Result<VerifiedDeferredCheckpoint> {
        let description = recorded.description();
        let reservation = recorded.reservation();
        if self.reservation_guard != Some(reservation)
            || (self.deferred_mount.is_none() && self.deferred_recovery.is_none())
        {
            return Err(TapeError::Refused {
                reason: "原延迟索引检查点恢复预留不同".into(),
            });
        }
        let guarded_handle = self.deferred_recovery.as_ref().map_or_else(
            || self.deferred_mount.and_then(|(_, _, _, id)| id),
            |state| state.guarded_handle,
        );
        let execution_guard = self.device.execution_guard();
        if execution_guard.is_some() && guarded_handle.is_none() {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
        }
        let _lane = guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let device = self.device;
        let check_lane = || {
            if device.guarded_handle_id() != guarded_handle
                || device.execution_guard() != execution_guard
            {
                return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
            }
            Ok(())
        };
        if !description.updates_ip() {
            let result =
                self.verify_deferred_dp_checkpoint_on_media(description, reservation, None)?;
            check_lane()?;
            return Ok(result);
        }
        // A1 has already mounted both labels and both constructs under the
        // current guard. Check that exact observation, never a replacement.
        let mut remounted = if retained_transport.is_some() || home_ip.is_some() {
            None
        } else if let Some(original) =
            catchup.filter(|_| matches!(readback, FullReadback::OrdinaryHome(_)))
        {
            // The first mount resolved old vs completed IP. A second mount
            // cannot substitute the other construct before the first barrier.
            let actual = self
                .retained_deferred_ip()
                .ok_or(TapeError::ReadIntegrity("普通 IP 追平缺少原挂载证明"))?;
            let current = Self::mount_ordinary_maintenance(
                device,
                reservation,
                original.retained_ip,
                description.base,
                Some(description),
            )?;
            if current.retained_deferred_ip() != Some(actual) {
                return Err(TapeError::ReadIntegrity("普通 IP 追平复挂载期间实物改变"));
            }
            Some(current)
        } else {
            Some(Self::mount_recovery_labels(
                device,
                reservation,
                catchup.is_some(),
            )?)
        };
        // Cold IP catch-up validates the original layout on entry. Do not
        // let a second mount silently replace it before the first mutation.
        if catchup.is_some()
            && let Some(current) = remounted.as_ref()
        {
            self.require_same_catchup_label(current)?;
        }
        let observed = remounted.as_mut().unwrap_or(self);
        let expected_medium = observed.device.medium_change_token();
        // Only PreparedIpCatchup retains the pre-seal DP readback. A cold
        // mount, including every previously sealed plan, needs its own.
        if retained_transport.is_none() {
            observed.require_exact_deferred_dp(description)?;
        }
        let ip = observed
            .recovery
            .ip
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("原延迟索引检查点 IP 状态未知"))?;
        if !observed.recovery.append_ok
            || ip.start_block != P0_INDEX_BLOCK
            || ip.index.self_location.partition != observed.label.index_partition
            || observed.recovery.ip.tail != recovery::TailKind::Complete
            || ip.index.volume_uuid != description.dp.volume_uuid
            || ip.index.incremental
            || ip.index.generation > description.dp.generation
        {
            return Err(TapeError::ReadIntegrity(
                "原延迟索引检查点 IP 构造状态不可靠",
            ));
        }
        if ip.end_block.checked_add(1) != Some(observed.recovery.ip.eod) {
            return Err(TapeError::ReadIntegrity("原延迟索引恢复 IP 尾部不同"));
        }
        if let Some(transport) =
            retained_transport.filter(|_| ip.index.generation < description.dp.generation)
        {
            // The fresh plan was sealed using this strict, independently
            // mounted old IP. Only verified reads intervened. Stay on DP for
            // its barrier; the complete physical old IP and EOD are still
            // read below under the post-barrier token before any overwrite.
            transport.require_unmodified_mount(device)?;
        } else {
            observed.verify_deferred_index_records(0, ip, reservation)?;
        }
        if let Some(original) = catchup {
            if description.dp != description.base
                || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&observed.index)?
                    != original.materialized_sha256
                || (ip.index.generation < description.dp.generation
                    && observed.retained_deferred_ip() != Some(original.retained_ip))
            {
                return Err(TapeError::ReadIntegrity("IP 追平原封存目录或旧 IP 不同"));
            }
        }
        if ip.index.generation < description.dp.generation {
            // A complete older IP can still be foreign. Bind the last cold
            // observation to the exact IP retained by the original FDB debt.
            if home_ip.is_some() && observed.retained_deferred_ip() != home_ip {
                return Err(TapeError::ReadIntegrity("归槽恢复旧 IP 与 FDB 原记录不同"));
            }
            // Original DP Full already exists. A verified older clean IP is
            // an outstanding copy of the same sealed plan, not a new DP write.
            let xml = full_ip_xml(
                &observed.index,
                observed.label.index_partition,
                observed.label.data_partition,
                description.dp.location.start_block,
            )?;
            if <[u8; 32]>::from(Sha256::digest(&xml)) != description.ip_sha256 {
                return Err(TapeError::ReadIntegrity(
                    "延迟索引恢复 IP Full 构造与原计划不同",
                ));
            }
            if retained_transport.is_none() {
                observed.drive.deferred_locate(1, None)?;
            }
            // Retained fresh maintenance is still at the exact DP EOD
            // verified by require_exact_deferred_dp. The position check
            // below remains mandatory before the original DP barrier.
            observed
                .drive
                .deferred_position(1, observed.recovery.dp.eod)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
            if expected_medium != observed.device.medium_change_token() {
                return Err(TapeError::ReadIntegrity(
                    "延迟索引 IP 恢复屏障前介质状态改变",
                ));
            }
            check_lane()?;
            observed.drive.deferred_body_barrier()?;
            check_lane()?;
            let expected_medium = observed.device.medium_change_token();
            observed
                .drive
                .deferred_position(1, observed.recovery.dp.eod)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
            let dp = observed
                .recovery
                .dp
                .last_index
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("延迟索引恢复缺少 DP Full"))?;
            observed.verify_deferred_index_records(1, dp, reservation)?;
            observed.verify_deferred_index_records(0, ip, reservation)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
            if expected_medium != observed.device.medium_change_token() {
                return Err(TapeError::ReadIntegrity(
                    "延迟索引 IP 恢复写入前介质状态改变",
                ));
            }
            check_lane()?;
            if let Some(verified) = observed.write_and_verify_ip_copy(
                description,
                reservation,
                &xml,
                retained_transport,
                FullReadback::Standard,
                check_lane,
            )? {
                return Ok(verified);
            }
        } else if ip.construct_sha256 != description.ip_sha256 {
            return Err(TapeError::ReadIntegrity(
                "同代 IP Full 与原延迟索引检查点不同",
            ));
        }
        check_lane()?;
        if let Some(observed) = remounted {
            *self = observed;
        }
        // Recovered ordinary home plans may have sealed before reading
        // either label. Check both again on the independent final mount.
        let verified =
            self.verify_full_with_barrier_vcr(description, reservation, None, readback)?;
        check_lane()?;
        Ok(verified)
    }

    #[cfg(feature = "fdb")]
    fn write_and_verify_ip_copy(
        &mut self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        xml: &[u8],
        retained_transport: Option<
            &crate::managed_catalog::shared_records::SharedCheckpointTransport<'_>,
        >,
        readback: FullReadback,
        check_lane: impl Fn() -> Result<()>,
    ) -> Result<Option<VerifiedDeferredCheckpoint>> {
        check_lane()?;
        if let Err((stage, error)) = self.write_ip_xml(xml, true) {
            self.freeze_after_commit_failure(stage, &error);
            return Err(TapeError::CommitFailed {
                stage: stage.into(),
                source: Box::new(error),
            });
        }
        check_lane()?;
        self.drive.deferred_body_barrier()?;
        check_lane()?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if let Some(transport) = retained_transport {
            // Both barriers and the new IP construct succeeded on the
            // independently verified original lane. Read the exact IP/DP
            // records and EODs rather than re-auditing the DP history.
            let verified = self.verify_fresh_deferred_ip_catchup(
                description,
                reservation,
                xml,
                transport,
                readback,
            )?;
            check_lane()?;
            return Ok(Some(verified));
        }
        Ok(None)
    }

    /// Finalize a newly written IP Full with positive physical readback. The
    /// unchanged DP and its history were independently verified before this
    /// operation; both original DP and fresh IP barriers have succeeded.
    #[cfg(feature = "fdb")]
    fn verify_fresh_deferred_ip_catchup(
        &mut self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        xml: &[u8],
        transport: &crate::managed_catalog::shared_records::SharedCheckpointTransport<'_>,
        readback: FullReadback,
    ) -> Result<VerifiedDeferredCheckpoint> {
        transport.check_retained_mount_lane(self.device)?;
        let dp = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("共享 IP 追平缺少原 DP Full"))?;
        let dp_eod = self.recovery.dp.eod;
        let guarded_handle = self.device.guarded_handle_id();
        let execution = self.device.execution_guard();
        let expected_ip = LtfsIndex::parse(xml)?;
        let ip_end = P0_INDEX_BLOCK + xml.len().div_ceil(self.block_size as usize) as u64;
        let ip_eod = ip_end + 1;
        let ip = recovery::IndexCandidate {
            start_block: P0_INDEX_BLOCK,
            end_block: ip_end,
            construct_sha256: description.ip_sha256,
            index: expected_ip,
        };
        if self.dirty
            || self.reservation_guard != Some(reservation)
            || self.committed_construct != description.dp
            || description.dp != description.base
            || description.dp.incremental
            || CommittedIndexConstruct::recovered(dp) != description.dp
            || dp.end_block.checked_add(1) != Some(dp_eod)
            || self.recovery.dp.tail != recovery::TailKind::Complete
            || !self.recovery.chain_ok
            || !self.recovery.append_ok
            || self.recovery.ip_ahead()
            || !self.recovery.ip_debt
            || self
                .last_ip
                .is_none_or(|(generation, _)| generation >= description.dp.generation)
            || ip.index.incremental
            || ip.index.generation != description.dp.generation
            || ip.index.volume_uuid != description.dp.volume_uuid
            || ip.index.self_location.partition != self.label.index_partition
            || ip.index.self_location.start_block != P0_INDEX_BLOCK
            || ip.index.previous_location != Some(description.dp.location)
            || <[u8; 32]>::from(Sha256::digest(xml)) != description.ip_sha256
        {
            return Err(TapeError::ReadIntegrity("共享 IP 新检查点与原 DP 证明不同"));
        }
        // The candidate is the expected construct, not a receipt. Verify the
        // actual opening and closing marks, full XML and exclusive EOD.
        self.drive.deferred_position(0, ip_eod)?;
        self.verify_deferred_index_records(0, &ip, reservation)?;
        transport.check_retained_mount_lane(self.device)?;
        let Some(vcr) = self
            .mam
            .read_vcr_deferred()?
            .filter(|vcr| super::mam::vcr_is_valid(vcr))
        else {
            transport.check_retained_mount_lane(self.device)?;
            if matches!(readback, FullReadback::OrdinaryHome(_)) {
                // A DP-first read carries no independent mount. Keep v7
                // pending for cold recovery with both physical labels.
                return Err(TapeError::ReadIntegrity("普通 IP 追平写后缺少有效 VCR"));
            }
            return self.verify_deferred_full_checkpoint_on_media(description, reservation);
        };
        self.last_ip = Some((description.dp.generation, P0_INDEX_BLOCK));
        if let FullReadback::Attested(revision) = &readback {
            require_dp_revision(self.device, revision)?;
        }
        let readback_baseline_vcr = self.repair_full_vci_before_readback(
            description,
            reservation,
            Some(vcr.clone()),
            &readback,
        )?;
        transport.check_retained_mount_lane(self.device)?;
        // IP and MAM mutations legitimately change the global token. Only
        // a separately attested DP can retain its pre-overwrite readback.
        let medium = self.device.medium_change_token();
        let position = if let FullReadback::Attested(dp_revision) = readback {
            self.verify_deferred_index_records(0, &ip, reservation)?;
            self.require_checkpoint_vcr(&vcr)?;
            require_dp_revision(self.device, &dp_revision)?;
            UnloadPosition::Attested {
                at: AttestedEnd::Index(ip_eod),
                dp_revision,
            }
        } else {
            self.verify_full_ip_then_dp(
                &ip,
                dp,
                reservation,
                readback_baseline_vcr.as_deref(),
                PairVerification::Indexes,
            )?;
            UnloadPosition::Data { vcr }
        };
        let epoch = self.device.session_epoch();
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        transport.check_retained_mount_lane(self.device)?;
        if self.device.medium_change_token() != medium
            || self.device.session_epoch() != epoch
            || epoch.is_none()
            || self.device.guarded_handle_id() != guarded_handle
            || self.device.execution_guard() != execution
        {
            return Err(TapeError::ReadIntegrity("共享 IP 新检查点执行状态改变"));
        }
        self.recovery.ip.eod = ip_eod;
        self.recovery.ip.last_index = Some(ip);
        self.recovery.ip.tail = recovery::TailKind::Complete;
        self.recovery.ip.hint_used = false;
        self.recovery.ip.back_steps = 0;
        self.recovery.ip.budget_exhausted = false;
        self.recovery.ip.notes.clear();
        self.recovery.ip_debt = false;
        self.recovery.notes.clear();
        let mut file_count = 0;
        self.index.walk_files(|_, _| file_count += 1);
        self.deferred_mount = Some((reservation, epoch, medium, guarded_handle));
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof: description.source_proof,
            after_view: description.after_view,
            reservation,
            device_epoch: epoch,
            medium_token: medium,
            physical_done: true,
            periodic_vcr: None,
            continuous: false,
            group_count: 1,
            next_group: None,
            execution_guard: execution,
            guarded_handle,
        });
        self.writable = false;
        Ok(VerifiedDeferredCheckpoint {
            unload_position: Some(position),
            description: description.clone(),
            reservation,
            file_count,
            dp_eod,
        })
    }

    #[cfg(feature = "fdb")]
    fn require_exact_deferred_dp(&self, description: &DeferredCheckpointDescription) -> Result<()> {
        let current = self.verified_deferred_recovery_index_construct()?;
        let dp = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("原延迟索引检查点缺少 DP"))?;
        if current != description.dp
            || (current.incremental && description.updates_ip())
            || self.recovery.dp.tail != recovery::TailKind::Complete
            || self.recovery.ip_ahead()
            || !self.recovery.chain_ok
            || dp.end_block.checked_add(1) != Some(self.recovery.dp.eod)
        {
            return Err(TapeError::ReadIntegrity(
                "原延迟索引检查点 DP 构造不同或卷尾未知",
            ));
        }
        let reservation = self
            .reservation_guard
            .ok_or(TapeError::ReadIntegrity("延迟索引缺少预留"))?;
        self.verify_deferred_index_records(1, dp, reservation)?;
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn verify_deferred_index_records(
        &self,
        partition: u8,
        candidate: &recovery::IndexCandidate,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        self.verify_deferred_index_records_with_append_end(partition, candidate, reservation, None)
    }

    /// An independently recovered index always verifies EOD using LOCATE.
    /// Only a freshly completed DP append may supply the original successful
    /// append/barrier end on the same strict command lane, before index
    /// readback. All physical index records and positions are still checked.
    #[cfg(feature = "fdb")]
    fn verify_deferred_index_records_with_append_end(
        &self,
        partition: u8,
        candidate: &recovery::IndexCandidate,
        reservation: crate::scsi::reservation::ReservationKey,
        append_end: Option<&SharedBodyEnd>,
    ) -> Result<()> {
        Self::verify_index_on_device(
            self.device,
            self.block_size,
            partition,
            candidate,
            reservation,
            append_end,
        )
    }

    #[cfg(feature = "fdb")]
    fn verify_index_on_device(
        device: &dyn crate::scsi::transport::ScsiTransport,
        block_size: u32,
        partition: u8,
        candidate: &recovery::IndexCandidate,
        reservation: crate::scsi::reservation::ReservationKey,
        append_end: Option<&SharedBodyEnd>,
    ) -> Result<()> {
        let drive = TapeDrive::new(device);
        let start = candidate
            .start_block
            .checked_sub(1)
            .ok_or(TapeError::ReadIntegrity("延迟索引起始文件标记无效"))?;
        if let Some(witness) = append_end {
            witness.check(device)?;
            if partition != 1
                || witness.reservation != reservation
                || candidate.end_block.checked_add(1) != Some(witness.end_block)
            {
                return Err(TapeError::ReadIntegrity("延迟 DP 新检查点原追加末块不同"));
            }
        }
        let medium = device.medium_change_token();
        crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
        drive.deferred_locate(partition, Some(start))?;
        drive.deferred_position(partition, start)?;
        let mut buffer = vec![0u8; block_size as usize];
        if drive.deferred_read_index_record(&mut buffer)? != 0 {
            return Err(TapeError::ReadIntegrity("延迟索引起始文件标记不同"));
        }
        let mut sha = Sha256::new();
        let mut total = 0usize;
        for block in candidate.start_block..candidate.end_block {
            drive.deferred_position(partition, block)?;
            let n = drive.deferred_read_index_record(&mut buffer)?;
            if n == 0 || (block + 1 != candidate.end_block && n != buffer.len()) {
                return Err(TapeError::ReadIntegrity("延迟索引记录边界不同"));
            }
            total = total
                .checked_add(n)
                .ok_or(TapeError::ReadIntegrity("延迟索引长度溢出"))?;
            if total > RecoveryBudget::default().max_index_bytes {
                return Err(TapeError::ReadIntegrity("延迟索引长度超限"));
            }
            sha.update(&buffer[..n]);
        }
        drive.deferred_position(partition, candidate.end_block)?;
        if total == 0
            || drive.deferred_read_index_record(&mut buffer)? != 0
            || <[u8; 32]>::from(sha.finalize()) != candidate.construct_sha256
        {
            return Err(TapeError::ReadIntegrity("延迟索引实际构造不同"));
        }
        let end = candidate
            .end_block
            .checked_add(1)
            .ok_or(TapeError::ReadIntegrity("延迟索引尾部溢出"))?;
        drive.deferred_position(partition, end)?;
        if append_end.is_none() {
            drive.deferred_locate(partition, None)?;
            drive.deferred_position(partition, end)?;
        }
        let epoch = device.session_epoch();
        crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
        if epoch.is_none()
            || device.session_epoch() != epoch
            || device.medium_change_token() != medium
        {
            return Err(TapeError::ReadIntegrity("延迟索引核验期间设备状态改变"));
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn verify_deferred_full_checkpoint_on_media(
        &mut self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<VerifiedDeferredCheckpoint> {
        self.verify_full_with_barrier_vcr(description, reservation, None, FullReadback::Standard)
    }

    #[cfg(feature = "fdb")]
    fn verify_full_with_barrier_vcr(
        &mut self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        baseline: Option<Bytes>,
        readback: FullReadback,
    ) -> Result<VerifiedDeferredCheckpoint> {
        if !description.updates_ip() {
            return self.verify_deferred_dp_checkpoint_on_media(description, reservation, baseline);
        }
        if self.reservation_guard != Some(reservation) {
            return Err(TapeError::Refused {
                reason: "原延迟索引检查点当前预留不同".into(),
            });
        }
        let guarded_handle = self.deferred_recovery.as_ref().map_or_else(
            || self.deferred_mount.and_then(|(_, _, _, id)| id),
            |state| state.guarded_handle,
        );
        if self.device.execution_guard().is_some() && guarded_handle.is_none() {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
        }
        let _lane = guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        // Both physical constructs are independently recovered under the
        // current guard, not inferred from a successful WRITE or memory view.
        let require_home_labels = matches!(
            readback,
            FullReadback::IncrementalHome | FullReadback::OrdinaryHome(_)
        );
        let mut observed = if let FullReadback::OrdinaryHome(old_ip) = readback {
            Self::mount_ordinary_maintenance(
                self.device,
                reservation,
                old_ip,
                description.base,
                Some(description),
            )?
        } else {
            Self::mount_recovery_labels(self.device, reservation, require_home_labels)?
        };
        if require_home_labels || description.base == description.dp {
            self.require_same_catchup_label(&observed)?;
        }
        let actual = observed.verified_deferred_recovery_index_construct()?;
        let dp = observed
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("延迟索引检查点缺少 DP Full"))?;
        let ip = observed
            .recovery
            .ip
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("延迟索引检查点缺少 IP Full"))?;
        if actual != description.dp
            || actual.incremental
            || observed.recovery.dp.tail != recovery::TailKind::Complete
            || observed.recovery.ip.tail != recovery::TailKind::Complete
            || observed.recovery.ip_ahead()
            || !observed.recovery.append_ok
            || dp.end_block.checked_add(1) != Some(observed.recovery.dp.eod)
            || ip.end_block.checked_add(1) != Some(observed.recovery.ip.eod)
            || ip.index.volume_uuid != actual.volume_uuid
            || ip.index.generation != actual.generation
            || ip.index.incremental
            || ip.index.self_location.partition != observed.label.index_partition
            || ip.start_block != P0_INDEX_BLOCK
            || ip.construct_sha256 != description.ip_sha256
        {
            return Err(TapeError::ReadIntegrity(
                "原延迟索引检查点 DP/IP Full 实际构造不同",
            ));
        }
        let mut expected_medium = observed.device.medium_change_token();
        observed.verify_deferred_index_records(1, dp, reservation)?;
        observed.verify_deferred_index_records(0, ip, reservation)?;
        // Re-establish durability even when the original barrier reply was lost.
        for (partition, end) in [(1, observed.recovery.dp.eod), (0, observed.recovery.ip.eod)] {
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
            observed.drive.deferred_locate(partition, None)?;
            observed.drive.deferred_position(partition, end)?;
            if expected_medium != observed.device.medium_change_token() {
                return Err(TapeError::ReadIntegrity("延迟索引屏障前介质状态改变"));
            }
            observed.drive.deferred_body_barrier()?;
            expected_medium = observed.device.medium_change_token();
            observed.drive.deferred_position(partition, end)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
            if expected_medium != observed.device.medium_change_token() {
                return Err(TapeError::ReadIntegrity("延迟索引屏障后介质状态改变"));
            }
        }
        // Do not re-anchor a fresh write to a later VCR. An interrupted
        // original has no in-memory sample and takes a recovery baseline.
        if let Some(vcr) = baseline.as_deref() {
            observed.require_checkpoint_vcr(vcr)?;
        }
        let readback_baseline_vcr = observed.repair_full_vci_before_readback(
            description,
            reservation,
            baseline.clone(),
            &readback,
        )?;
        let expected_medium = observed.device.medium_change_token();
        if let Some(vcr) = readback_baseline_vcr.as_deref() {
            observed.verify_full_ip_then_dp(
                ip,
                dp,
                reservation,
                Some(vcr),
                PairVerification::Indexes,
            )?;
        } else {
            // No SG baseline spanning readback. Keep the original ordering
            // and the independent return to the physical DP end.
            observed.verify_deferred_index_records(1, dp, reservation)?;
            observed.verify_deferred_index_records(0, ip, reservation)?;
            observed.drive.deferred_locate(1, None)?;
        }
        observed
            .drive
            .deferred_position(1, observed.recovery.dp.eod)?;
        if readback_baseline_vcr.is_none()
            && let Some(vcr) = baseline.as_deref()
        {
            observed.require_checkpoint_vcr(vcr)?;
        }
        let epoch = self.device.session_epoch();
        let medium = self.device.medium_change_token();
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if expected_medium != medium
            || self.device.guarded_handle_id() != guarded_handle
            || epoch.is_none()
            || epoch != self.device.session_epoch()
            || medium != self.device.medium_change_token()
        {
            return Err(TapeError::ReadIntegrity(
                "延迟索引物理结清核验期间设备状态改变",
            ));
        }
        let mut file_count = 0;
        observed.index.walk_files(|_, _| file_count += 1);
        observed.deferred_mount = Some((reservation, epoch, medium, guarded_handle));
        observed.deferred_recovery = Some(DeferredRecoveryState {
            source_proof: description.source_proof,
            after_view: description.after_view,
            reservation,
            device_epoch: epoch,
            medium_token: medium,
            physical_done: true,
            periodic_vcr: None,
            continuous: false,
            group_count: 1,
            next_group: None,
            execution_guard: self.device.execution_guard(),
            guarded_handle,
        });
        observed.writable = false;
        *self = observed;
        Ok(VerifiedDeferredCheckpoint {
            unload_position: None,
            description: description.clone(),
            reservation,
            file_count,
            dp_eod: self.recovery.dp.eod,
        })
    }

    /// A DP-only checkpoint deliberately retains the older valid IP Full. The
    /// actual DP construct is read back under current PR, and its persistence
    /// re-established without moving the IP data head or rewriting its index.
    #[cfg(feature = "fdb")]
    fn verify_deferred_dp_checkpoint_on_media(
        &mut self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        baseline: Option<Bytes>,
    ) -> Result<VerifiedDeferredCheckpoint> {
        if description.updates_ip() || self.reservation_guard != Some(reservation) {
            return Err(TapeError::ReadIntegrity("延迟 DP 检查点原计划或预留不同"));
        }
        let guarded_handle = self.deferred_recovery.as_ref().map_or_else(
            || self.deferred_mount.and_then(|(_, _, _, id)| id),
            |state| state.guarded_handle,
        );
        if self.device.execution_guard().is_some() && guarded_handle.is_none() {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
        }
        let _lane = guarded_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        let mut observed = Self::mount_for_deferred_recovery(self.device, reservation)?;
        let medium = observed.device.medium_change_token();
        observed.require_exact_deferred_dp(description)?;
        let dp = observed
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("延迟 DP 检查点缺少实际构造"))?;
        let ip = observed
            .recovery
            .ip
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("延迟 DP 检查点缺少原 IP Full"))?;
        let proof = description
            .incremental_proof
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("延迟增量索引缺少原证明"))?;
        if observed.retained_deferred_ip() != Some(proof.retained_ip)
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&observed.index)?
                != proof.materialized_sha256
            || !observed.recovery.append_ok
            || observed.recovery.ip.tail != recovery::TailKind::Complete
            || ip.index.incremental
            || ip.index.volume_uuid != description.dp.volume_uuid
            || ip.index.generation >= description.dp.generation
            || ip.index.self_location.partition != observed.label.index_partition
            || ip.start_block != P0_INDEX_BLOCK
            || ip.end_block.checked_add(1) != Some(observed.recovery.ip.eod)
        {
            return Err(TapeError::ReadIntegrity(
                "延迟 DP 检查点原 IP 或追加状态不同",
            ));
        }
        observed.verify_deferred_index_records(0, ip, reservation)?;
        recovery::capture_recorded_construct_source(
            &observed.drive,
            &observed.label,
            description.base,
            &RecoveryBudget::default(),
        )?;
        observed.drive.deferred_locate(1, None)?;
        observed
            .drive
            .deferred_position(1, observed.recovery.dp.eod)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if medium != self.device.medium_change_token() {
            return Err(TapeError::ReadIntegrity("延迟 DP 屏障前介质状态改变"));
        }
        observed.drive.deferred_body_barrier()?;
        let medium = self.device.medium_change_token();
        observed
            .drive
            .deferred_position(1, observed.recovery.dp.eod)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if medium != self.device.medium_change_token() {
            return Err(TapeError::ReadIntegrity("延迟 DP 屏障后介质状态改变"));
        }
        if let Some(vcr) = baseline.as_deref() {
            observed.require_checkpoint_vcr(vcr)?;
        }
        observed.repair_deferred_checkpoint_vci(description, reservation, baseline)?;
        let medium = self.device.medium_change_token();
        observed.verify_deferred_index_records(0, ip, reservation)?;
        observed.verify_deferred_index_records(1, dp, reservation)?;
        let epoch = self.device.session_epoch();
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        if epoch.is_none()
            || self.device.guarded_handle_id() != guarded_handle
            || self.device.session_epoch() != epoch
            || self.device.medium_change_token() != medium
        {
            return Err(TapeError::ReadIntegrity("延迟 DP 物理结清执行状态改变"));
        }
        let mut file_count = 0;
        observed.index.walk_files(|_, _| file_count += 1);
        observed.deferred_mount = Some((reservation, epoch, medium, guarded_handle));
        observed.deferred_recovery = Some(DeferredRecoveryState {
            source_proof: description.source_proof,
            after_view: description.after_view,
            reservation,
            device_epoch: epoch,
            medium_token: medium,
            physical_done: true,
            periodic_vcr: None,
            continuous: false,
            group_count: 1,
            next_group: None,
            execution_guard: self.device.execution_guard(),
            guarded_handle,
        });
        observed.writable = false;
        *self = observed;
        Ok(VerifiedDeferredCheckpoint {
            unload_position: None,
            description: description.clone(),
            reservation,
            file_count,
            dp_eod: self.recovery.dp.eod,
        })
    }

    /// Every call checks both XML records, opening/closing marks and both
    /// actual EODs. The last DP verification already locates the physical
    /// end. No further motion is needed to obtain a DP position.
    #[cfg(feature = "fdb")]
    fn verify_full_ip_then_dp(
        &self,
        ip: &recovery::IndexCandidate,
        dp: &recovery::IndexCandidate,
        reservation: crate::scsi::reservation::ReservationKey,
        readback_baseline_vcr: Option<&[u8]>,
        verification: PairVerification,
    ) -> Result<()> {
        // A fresh home commit may have mounted with the IP label alone.
        // Check each physical label on the way to that partition's index.
        let first = if matches!(verification, PairVerification::LabelsAndIndexes) {
            let label = read_index_label(self.device)?;
            if label.to_xml()? != self.label.to_xml()? {
                return Err(TapeError::ReadIntegrity("归槽卷标与原写入会话不一致"));
            }
            Some(label)
        } else {
            None
        };
        self.verify_deferred_index_records(0, ip, reservation)?;
        if let Some(first) = first {
            verify_label_pair(first, read_data_label(self.device)?)?;
        }
        self.verify_deferred_index_records(1, dp, reservation)?;
        if let Some(vcr) = readback_baseline_vcr {
            let at_end = self.device.session_epoch();
            if matches!(verification, PairVerification::OriginalWriter) {
                self.mam.recheck_home_vcr(vcr)?;
            } else {
                self.require_checkpoint_vcr(vcr)?;
            }
            if at_end.is_none() || self.device.session_epoch() != at_end {
                return Err(TapeError::ReadIntegrity(
                    "新 DP 末端核验 VCR 期间设备会话改变",
                ));
            }
        }
        Ok(())
    }

    /// Only SG needs the second direct VCR read deferred until after both
    /// index readbacks. A remount must acquire its own post-barrier baseline.
    #[cfg(feature = "fdb")]
    fn repair_full_vci_before_readback(
        &self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        post_barrier_vcr: Option<Bytes>,
        readback: &FullReadback,
    ) -> Result<Option<Bytes>> {
        let immediate = !matches!(readback, FullReadback::Attested(_))
            && (!self.device.has_sg_session_epoch() || self.device.medium_change_token().is_some());
        let baseline = self.repair_checkpoint_vci_pair(
            description,
            reservation,
            post_barrier_vcr,
            match readback {
                FullReadback::OrdinaryHome(old_ip) => Some(*old_ip),
                _ => None,
            },
        )?;
        if let Some(vcr) = &baseline {
            if immediate {
                self.require_checkpoint_vcr(vcr)?;
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
            self.check_deferred_handle()?;
        }
        Ok(baseline.filter(|_| !immediate))
    }

    /// The DP and IP Full constructs were already independently verified.
    /// A lost VCI response can be repaired without appending another index.
    #[cfg(feature = "fdb")]
    fn repair_deferred_checkpoint_vci(
        &self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        post_barrier_vcr: Option<Bytes>,
    ) -> Result<()> {
        if let Some(vcr) =
            self.repair_checkpoint_vci_pair(description, reservation, post_barrier_vcr, None)?
        {
            self.require_checkpoint_vcr(&vcr)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
            self.check_deferred_handle()?;
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn repair_checkpoint_vci_pair(
        &self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
        post_barrier_vcr: Option<Bytes>,
        ordinary_old_ip: Option<CommittedIndexConstruct>,
    ) -> Result<Option<Bytes>> {
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        self.check_deferred_handle()?;
        // Only the fresh strict paths can carry the original VCR across
        // these commands. Recovery acquires its own independent baseline.
        let vcr = match post_barrier_vcr {
            Some(vcr) => vcr,
            None => {
                let Some(vcr) = self
                    .mam
                    .read_vcr_deferred()?
                    .filter(|v| super::mam::vcr_is_valid(v))
                else {
                    return Ok(None);
                };
                vcr
            }
        };
        let (ip_generation, ip_block) = self
            .last_ip
            .ok_or(TapeError::ReadIntegrity("延迟索引原 IP VCI 缺少实际索引"))?;
        if description.updates_ip()
            && (ip_generation, ip_block) != (description.dp.generation, P0_INDEX_BLOCK)
        {
            return Err(TapeError::ReadIntegrity("延迟索引新 IP VCI 代次不同"));
        }
        for (partition, generation, block) in [
            (0u8, ip_generation, ip_block),
            (
                1u8,
                description.dp.generation,
                description.dp.location.start_block,
            ),
        ] {
            let expected = VolumeCoherencyInfo {
                vcr: vcr.to_vec(),
                generation,
                block,
                volume_uuid: description.dp.volume_uuid,
            };
            let mam = Mam::with_partition(self.device, partition);
            let fresh =
                |actual: &VolumeCoherencyInfo| super::mam::vcr_matches(&actual.vcr, &expected.vcr);
            let same = |actual: &VolumeCoherencyInfo| {
                fresh(actual)
                    && actual.generation == expected.generation
                    && actual.block == expected.block
                    && actual.volume_uuid == expected.volume_uuid
            };
            let actual = mam.read_vci_deferred()?;
            if !actual.as_ref().is_some_and(same) {
                let previous =
                    ordinary_old_ip.map(|ip| if partition == 0 { ip } else { description.base });
                if let Some(previous) = previous
                    && let Some(current) = actual.as_ref().filter(|vci| fresh(vci))
                    && !previous.matches_vci(current)
                {
                    return Err(TapeError::ReadIntegrity(
                        "普通 IP 追平新鲜 VCI 与已核验索引冲突",
                    ));
                }
                crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
                self.check_deferred_handle()?;
                mam.write_vci_deferred(&expected)?;
                self.check_deferred_handle()?;
                if !mam.read_vci_deferred()?.as_ref().is_some_and(same) {
                    return Err(TapeError::ReadIntegrity("原延迟索引 VCI 回读不同"));
                }
            }
        }
        Ok(Some(vcr))
    }

    #[cfg(feature = "fdb")]
    fn require_checkpoint_vcr(&self, vcr: &[u8]) -> Result<()> {
        let current = self
            .mam
            .read_vcr_deferred()?
            .ok_or(TapeError::ReadIntegrity("延迟索引 VCR 丢失"))?;
        if !super::mam::vcr_is_valid(&current) || !super::mam::vcr_matches(&current, vcr) {
            return Err(TapeError::ReadIntegrity(
                "延迟索引 VCR 在检查点核验期间改变",
            ));
        }
        Ok(())
    }

    #[cfg(all(feature = "fdb", test))]
    pub(crate) fn fixture_verify_deferred_full_checkpoint(
        &mut self,
        description: &DeferredCheckpointDescription,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<VerifiedDeferredCheckpoint> {
        self.verify_deferred_full_checkpoint_on_media(description, reservation)
    }

    /// Only an atomically confirmed FDB settlement can release the restored
    /// local volume state for later ordinary device actions.
    #[cfg(feature = "fdb")]
    pub(crate) fn finish_deferred_checkpoint(
        &mut self,
        settled: &crate::managed_catalog::SettledDeferredCheckpoint,
    ) -> Result<Option<CleanDeferredWitness>> {
        let state = self
            .deferred_recovery
            .as_ref()
            .ok_or_else(|| TapeError::Refused {
                reason: "缺少原延迟索引物理结清状态".into(),
            })?;
        if !state.physical_done
            || state.source_proof != settled.description().source_proof
            || state.after_view != settled.description().after_view
            || state.reservation != settled.reservation()
            || self.reservation_guard != Some(state.reservation)
            || self.device.session_epoch() != state.device_epoch
            || self.device.medium_change_token() != state.medium_token
            || self.device.execution_guard() != state.execution_guard
            || self.device.guarded_handle_id() != state.guarded_handle
            || self.committed_construct != settled.description().dp
            || (settled.description().updates_ip() && self.needs_checkpoint())
            || !self.recovery.append_ok
            || !self.index.unknown_elements.is_empty()
            || self
                .index
                .volume_lock_state
                .as_deref()
                .is_some_and(|value| value != "unlocked")
        {
            return Err(TapeError::Refused {
                reason: "原延迟索引结清与当前介质或执行轮次不同".into(),
            });
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, state.reservation)?;
        if state.device_epoch != self.device.session_epoch()
            || state.medium_token != self.device.medium_change_token()
            || state.execution_guard != self.device.execution_guard()
            || state.guarded_handle != self.device.guarded_handle_id()
        {
            return Err(TapeError::ReadIntegrity("延迟索引结清核验期间设备状态改变"));
        }
        let witness = if state.continuous {
            state
                .device_epoch
                .zip(state.execution_guard)
                .zip(state.guarded_handle)
                .map(
                    |((epoch, execution_guard), guarded_handle)| CleanDeferredWitness {
                        periodic_vcr: state.periodic_vcr,
                        epoch,
                        medium_token: state.medium_token,
                        execution_guard,
                        guarded_handle,
                    },
                )
        } else {
            None
        };
        self.deferred_recovery = None;
        self.deferred_mount = None;
        self.writable = true;
        self.restricted_reason = None;
        Ok(witness)
    }

    #[cfg(all(feature = "fdb", test))]
    pub(crate) fn fixture_commit_prepared_deferred_checkpoint(
        &mut self,
        plan: &PreparedDeferredCheckpoint,
    ) -> Result<()> {
        self.commit_prepared_deferred_checkpoint(plan).map(|_| ())
    }

    #[cfg(all(feature = "fdb", test))]
    pub(crate) fn fixture_corrupt_deferred_working_view(&mut self) {
        self.working.root.meta.readonly = !self.working.root.meta.readonly;
    }

    /// 接管后的收尾：卷因尾部不完整（T1 未索引数据、T2 索引写了一半）而只读时，
    /// 在 EOD 追加一份新索引使卷重新一致、可写。不覆盖任何已有块。
    ///
    /// 只有在能证明独占时才允许：必须已设置预留自检键，且设备回读确认持有者是该键。
    /// 其他只读原因（回指链断、两分区冲突、索引含未知元素、卷已锁、视图含 IP 数据、
    /// T3 假索引、T4 未知尾部）一律拒绝，仍由人工处理。
    pub fn close_tail(&mut self, policy: TailPolicy) -> Result<CloseTailReport> {
        self.reject_deferred_ordinary()?;
        let key = self
            .reservation_guard
            .ok_or_else(|| TapeError::RecoveryRestricted {
                reason: "收尾要求先完成设备层隔离并设置预留自检键".to_string(),
            })?;
        crate::scsi::reservation::verify_holder(self.device, key)?;

        let refuse = |why: String| {
            Err(TapeError::RecoveryRestricted {
                reason: format!("不能自动收尾: {}", why),
            })
        };
        let tail = self.recovery.dp.tail;
        if !matches!(
            tail,
            recovery::TailKind::UnindexedData | recovery::TailKind::TruncatedIndex
        ) {
            return refuse(format!("DP 尾部为 {:?}", tail));
        }
        if let Some(r) = self.recovery.restricted_reason() {
            return refuse(r);
        }
        if !self.recovery.chain_ok {
            return refuse("DP 回指链未通过".to_string());
        }
        let Some(last) = self.recovery.dp.last_index.as_ref() else {
            return refuse("DP 上没有有效索引".to_string());
        };
        if self.recovery.ip_ahead() {
            return refuse("视图来自 IP，DP 尾部另有内容".to_string());
        }
        if !self.index.unknown_elements.is_empty() {
            return refuse("索引含不会回写的元素".to_string());
        }
        if self
            .index
            .volume_lock_state
            .as_deref()
            .is_some_and(|v| v != "unlocked")
        {
            return refuse("卷已锁定".to_string());
        }
        let ip_char = self.label.index_partition;
        let mut ip_data = false;
        self.index
            .walk_files(|_, f| ip_data |= f.extents.iter().any(|e| e.partition == ip_char));
        if ip_data {
            return refuse("视图含位于 IP 的文件数据".to_string());
        }

        let first = last.end_block + 1;
        let eod = self.recovery.dp.eod;
        // 追加位置复核：LOCATE 到 EOD 后 READ POSITION 必须一致
        self.drive.locate(1, eod, true)?;
        let pos = self.drive.read_position()?;
        if pos.partition != 1 || pos.block_number != eod {
            return refuse(format!(
                "LOCATE {} 后位置为 {}@{}",
                eod, pos.partition, pos.block_number
            ));
        }

        let mut report = CloseTailReport {
            tail,
            abandoned_first_block: first,
            abandoned_end_block: eod,
            salvaged: None,
            generation: 0,
        };
        if policy == TailPolicy::Salvage {
            report.salvaged = self.salvage_tail(first, eod)?;
        }
        // 被放弃的块范围记在卷根，事后可查
        let range = format!(
            "{}:{}-{}",
            self.label.data_partition,
            first,
            eod.saturating_sub(1)
        );
        let prev = self
            .working
            .root
            .xattrs
            .iter()
            .find(|x| x.key == XATTR_ABANDONED)
            .map(|x| format!("{};", x.value))
            .unwrap_or_default();
        self.working
            .root
            .xattrs
            .retain(|x| x.key != XATTR_ABANDONED);
        self.working.root.xattrs.push(super::index::Xattr {
            key: XATTR_ABANDONED.to_string(),
            value: format!("{prev}{range}"),
            base64: false,
        });
        if policy == TailPolicy::Discard {
            self.working
                .root
                .xattrs
                .retain(|x| x.key != XATTR_EMPTY_RECOVERY);
            self.working.root.xattrs.push(super::index::Xattr {
                key: XATTR_EMPTY_RECOVERY.to_string(),
                value: empty_recovery_marker(self.committed_construct),
                base64: false,
            });
        }

        info!(
            "收尾: DP 尾部 {:?}，放弃块 {}..{}，在 EOD {} 追加索引",
            tail, first, eod, eod
        );
        self.p1_write_head = eod;
        self.writable = true;
        self.restricted_reason = None;
        self.dirty = true;
        self.commit()?;
        self.recovery.dp.tail = recovery::TailKind::Complete;
        self.recovery.append_ok = true;
        report.generation = self.index.generation;
        Ok(report)
    }

    /// 把 `[first, eod)` 里文件标记之前的数据块登记为 `_ltfs_lostandfound/` 下的一个文件。
    fn salvage_tail(&mut self, first: u64, eod: u64) -> Result<Option<(String, u64)>> {
        let bs = self.block_size as u64;
        let mut buf = vec![0u8; self.block_size as usize];
        self.drive.locate(1, first, true)?;
        let mut extents: Vec<Extent> = Vec::new();
        let mut total = 0u64;
        let mut open: Option<Extent> = None;
        for blk in first..eod {
            let n = match self.drive.read_block(&mut buf) {
                Ok(0) => break, // 文件标记：后面是写了一半的索引
                Ok(n) => n as u64,
                Err(TapeError::ScsiCommand {
                    sense_key: 0x08, ..
                }) => break,
                Err(e) => return Err(e),
            };
            match open.as_mut() {
                Some(e) => e.byte_count += n,
                None => {
                    open = Some(Extent {
                        partition: self.label.data_partition,
                        start_block: blk,
                        byte_offset: 0,
                        byte_count: n,
                        file_offset: total,
                    })
                }
            }
            total += n;
            // extent 内只有最后一块可以不满；遇到短块就结束当前 extent
            if n < bs {
                extents.extend(open.take());
            }
        }
        extents.extend(open.take());
        if total == 0 {
            return Ok(None);
        }
        let name = format!("tail-gen{}-block{}", self.index.generation, first);
        let path = format!("{}/{}", LOST_AND_FOUND, name);
        let now = crate::ltfs::label::ltfs_time_now();
        self.working.highest_file_uid += 1;
        let uid = self.working.highest_file_uid;
        let dir = ensure_dir(
            &mut self.working.root,
            &mut self.working.highest_file_uid,
            &[LOST_AND_FOUND],
        );
        dir.files.retain(|f| f.name != name);
        dir.files.push(FileNode {
            name,
            length: total,
            meta: NodeMeta {
                readonly: true,
                creation_time: now.clone(),
                change_time: now.clone(),
                modify_time: now.clone(),
                access_time: now.clone(),
                backup_time: now,
                file_uid: uid,
            },
            extents,
            ..Default::default()
        });
        Ok(Some((path, total)))
    }

    /// 卷根目录上的扩展属性（已提交视图）。
    pub fn root_xattr(&self, key: &str) -> Option<&str> {
        self.index
            .root
            .xattrs
            .iter()
            .find(|x| x.key == key)
            .map(|x| x.value.as_str())
    }

    /// 设置卷根目录的文本型扩展属性。下次提交时写入索引。
    pub fn set_root_xattr(&mut self, key: &str, value: &str) -> Result<()> {
        self.ensure_writable()?;
        self.working.root.xattrs.retain(|x| x.key != key);
        self.working.root.xattrs.push(super::index::Xattr {
            key: key.to_string(),
            value: value.to_string(),
            base64: false,
        });
        self.dirty = true;
        Ok(())
    }

    /// 启用提交前的预留持有者自检（设备层隔离协议）。`None` 关闭。
    pub fn set_reservation_guard(&mut self, key: Option<crate::scsi::reservation::ReservationKey>) {
        self.reservation_guard = key;
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn hash_policy(&self) -> HashPolicy {
        self.hash_policy
    }

    pub fn set_hash_policy(&mut self, policy: HashPolicy) {
        self.hash_policy = policy;
    }

    /// 在工作索引里登记一个符号链接（§9.2.9）。不写任何数据块，commit 后生效。
    /// IBM EE 用它把用户路径指向 `.LTFSEE_DATA/<id>`。
    pub fn add_symlink(&mut self, path: &str, target: &str) -> Result<()> {
        self.add_symlink_with_metadata(path, target, None)
    }

    /// 回收链接只复制节点，不读取目标、不携带源卷 extent 或 UID。
    pub(crate) fn add_symlink_with_metadata(
        &mut self,
        path: &str,
        target: &str,
        preserved: Option<&FileMetadata>,
    ) -> Result<()> {
        self.ensure_writable()?;
        if target.is_empty() {
            return Err(TapeError::Ltfs(format!("符号链接目标为空: {}", path)));
        }
        self.working.highest_file_uid += 1;
        let now = crate::ltfs::label::ltfs_time_now();
        let mut meta = NodeMeta {
            readonly: false,
            creation_time: now.clone(),
            change_time: now.clone(),
            modify_time: now.clone(),
            access_time: now.clone(),
            backup_time: now,
            file_uid: self.working.highest_file_uid,
        };
        if let Some(metadata) = preserved {
            meta = metadata.meta.clone();
            meta.file_uid = self.working.highest_file_uid;
        }
        let (dir_parts, file_name) = split_path(path)?;
        let dir = ensure_dir(
            &mut self.working.root,
            &mut self.working.highest_file_uid,
            &dir_parts,
        );
        dir.files.retain(|f| f.name != file_name);
        dir.files.push(FileNode {
            name: file_name.to_string(),
            meta,
            symlink: Some(target.to_string()),
            xattrs: preserved.map(|m| m.xattrs.clone()).unwrap_or_default(),
            ..Default::default()
        });
        self.dirty = true;
        Ok(())
    }

    /// 从工作索引里去掉一个文件（LTFS 的 unlink）。数据块留在带上，不再被引用；
    /// 下次提交写出的索引里没有它。返回是否真的有这个文件。空目录保留。
    pub fn remove_file(&mut self, path: &str) -> Result<bool> {
        self.ensure_writable()?;
        let (dir_parts, file_name) = split_path(path)?;
        let mut dir = &mut self.working.root;
        for part in dir_parts {
            match dir.subdirs.iter().position(|d| d.name == part) {
                Some(i) => dir = &mut dir.subdirs[i],
                None => return Ok(false),
            }
        }
        let before = dir.files.len();
        dir.files.retain(|f| f.name != file_name);
        if dir.files.len() == before {
            return Ok(false);
        }
        self.dirty = true;
        info!("删除 {}（数据块保留在带上，待回收）", path);
        Ok(true)
    }

    /// 修改只进入工作索引；commit_incremental 将其持久化为标准 DP 增量。
    pub fn create_directory(&mut self, path: &str) -> Result<()> {
        self.ensure_writable()?;
        self.working.create_directory(path)?;
        self.dirty = true;
        Ok(())
    }

    pub fn remove_directory(&mut self, path: &str) -> Result<()> {
        self.ensure_writable()?;
        self.working.remove_directory(path)?;
        self.dirty = true;
        Ok(())
    }

    pub fn rename_path(&mut self, from: &str, to: &str) -> Result<()> {
        self.ensure_writable()?;
        self.working.rename_path(from, to)?;
        self.dirty = true;
        Ok(())
    }

    pub fn set_node_xattr(
        &mut self,
        path: &str,
        attr: Xattr,
        create_only: bool,
        replace_only: bool,
    ) -> Result<()> {
        self.ensure_writable()?;
        self.working
            .set_node_xattr(path, attr, create_only, replace_only)?;
        self.dirty = true;
        Ok(())
    }

    pub fn remove_node_xattr(&mut self, path: &str, key: &str) -> Result<()> {
        self.ensure_writable()?;
        self.working.remove_node_xattr(path, key)?;
        self.dirty = true;
        Ok(())
    }

    pub fn change_node_metadata(
        &mut self,
        path: &str,
        change: &super::index::MetadataChange,
    ) -> Result<()> {
        self.ensure_writable()?;
        self.working.change_node_metadata(path, change)?;
        self.dirty |= !change.is_empty();
        Ok(())
    }

    /// Stage exact attributes of an already created reclaim directory/link.
    /// The managed actor must persist its intent and serialize this volume
    /// before calling. No node is created, no content is copied, and nothing
    /// is published or written until the ordinary guarded commit succeeds.
    /// This is not destination readback or permission to erase the source.
    pub fn preserve_reclaimed_metadata(
        &mut self,
        path: &str,
        source: &super::index::IndexEntry,
    ) -> Result<()> {
        self.ensure_writable()?;
        self.working.preserve_reclaimed_metadata(path, source)?;
        self.dirty = true;
        Ok(())
    }

    /// 为原始 EE 数据节点保留独立属性，正文复用本卷已提交的文件 extent。
    /// 调用方须先持久化原回收计划并实读核验正文；本方法不授予 FDB 覆盖或擦除权限。
    #[cfg(feature = "fdb")]
    pub fn reference_reclaimed_body(
        &mut self,
        path: &str,
        uid: u64,
        body_path: &str,
        body_uid: u64,
        source: &super::index::IndexEntry,
    ) -> Result<()> {
        self.ensure_writable()?;
        let body = self
            .index
            .find_file(body_path)
            .filter(|node| node.meta.file_uid == body_uid)
            .ok_or_else(|| TapeError::Ltfs("回收引用的已提交正文身份不符".into()))?;
        if self.working.find_file(body_path) != Some(body) {
            return Err(TapeError::Ltfs("回收引用的正文有未提交修改".into()));
        }
        self.working
            .reference_reclaimed_body(path, uid, body, source)?;
        self.dirty = true;
        Ok(())
    }

    /// Stage archive references to this original batch's pending donors. The
    /// typed recipe carries no CDB authority; the caller must persist it before
    /// entry and independently prove the complete final index before publish.
    #[cfg(feature = "fdb")]
    pub(crate) fn stage_reclaim_pending_references(
        &mut self,
        plan: &crate::managed_catalog::ReclaimIndexAugmentation,
    ) -> Result<()> {
        self.ensure_writable()?;
        let previous = plan
            .previous()
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        let first_uid = plan
            .first_archive_uid()
            .map_err(|e| TapeError::Catalog(e.to_string()))?;
        if crate::managed_catalog::ActiveIndexIdentity::from(self.committed_construct) != previous
            || self.p1_write_head.checked_add(1) != Some(plan.index_start())
            || self.working.highest_file_uid.checked_add(1) != Some(first_uid)
        {
            return Err(TapeError::Ltfs(
                "回收待提交引用改变原卷头、追加边界或UID".into(),
            ));
        }
        // Check all donors before mutating the working namespace. The old
        // committed-donor interface retains its original stricter semantics.
        for reference in plan.references() {
            if self.pending_file_node(reference.donor_path) != Some(reference.donor)
                || self.working.find_file(reference.archive).is_some()
            {
                return Err(TapeError::Ltfs(
                    "回收待提交引用的原正文或归档位置改变".into(),
                ));
            }
        }
        if let Some((path, uid, source)) = plan
            .archive_root()
            .map_err(|e| TapeError::Catalog(e.to_string()))?
        {
            self.working.reference_reclaimed_node(&path, uid, &source)?;
        }
        for reference in plan.references() {
            self.working.reference_reclaimed_body(
                reference.archive,
                reference.archive_uid,
                reference.donor,
                reference.source,
            )?;
        }
        self.dirty = true;
        Ok(())
    }

    /// Append one already planned raw body. The caller must persist Writing
    /// before entry and independently read the destination after committing.
    #[cfg(feature = "fdb")]
    pub(crate) fn append_reclaimed_body<R: Read>(
        &mut self,
        path: &str,
        expected: &FileNode,
        reader: &mut R,
    ) -> Result<()> {
        self.ensure_writable()?;
        let parent = path
            .trim_start_matches('/')
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        let name = path.rsplit('/').next().unwrap_or("");
        let source = super::index::IndexEntry::File {
            path: path.trim_start_matches('/').into(),
            node: expected.clone(),
        };
        // This validates attributes/closure/hash syntax without copying any
        // source address into the working tree or touching the device.
        FileNode::reclaimed_reference(path, expected.meta.file_uid, expected, &source)?;
        if !matches!(
            crate::managed_catalog::ContentDigest::from_ltfs_xattrs(&expected.xattrs)
                .map_err(|error| TapeError::Catalog(error.to_string()))?,
            crate::managed_catalog::ContentDigest::Sha256(_)
        ) || path.contains("//")
        {
            return Err(TapeError::Ltfs(
                "原始正文追加须固定 SHA-256 和规范路径".into(),
            ));
        }
        let planned = if expected.length == 0 {
            Vec::new()
        } else {
            vec![Extent {
                partition: self.label.data_partition,
                start_block: self.p1_write_head,
                byte_offset: 0,
                byte_count: expected.length,
                file_offset: 0,
            }]
        };
        if self.dirty
            || expected.meta.file_uid
                != self
                    .working
                    .highest_file_uid
                    .checked_add(1)
                    .ok_or_else(|| TapeError::Ltfs("UID 空间耗尽".into()))?
            || expected.name != name
            || expected.extents != planned
            || self.working.find_directory(parent).is_none()
            || self.working.find_file(path).is_some()
            || self.working.find_directory(path).is_some()
        {
            return Err(TapeError::Ltfs(
                "原始正文追加缺少精确空闲卷、父目录、UID 或位置".into(),
            ));
        }
        let limit = expected
            .length
            .checked_add(1)
            .ok_or_else(|| TapeError::Ltfs("原始正文长度超出有界验证范围".into()))?;
        let metadata = FileMetadata {
            meta: expected.meta.clone(),
            xattrs: expected.xattrs.clone(),
        };
        let mut input = reader.take(limit);
        self.append_file_inner(path, &mut input, &[], Some(&metadata), None)?;
        if let Err(error) = self.working.finish_reclaimed_body(path, expected) {
            self.freeze_after_commit_failure("reclaim_data_verification", &error);
            return Err(error);
        }
        Ok(())
    }

    /// Stage one fixed raw directory or link without changing existing nodes.
    /// The managed actor must first persist its intent; publication requires
    /// the ordinary guarded commit and independent destination readback.
    pub fn reference_reclaimed_node(
        &mut self,
        path: &str,
        uid: u64,
        source: &super::index::IndexEntry,
    ) -> Result<()> {
        self.ensure_writable()?;
        self.working.reference_reclaimed_node(path, uid, source)?;
        self.dirty = true;
        Ok(())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn displace_reclaimed_file(
        &mut self,
        path: &str,
        uid: u64,
        archive: &str,
    ) -> Result<()> {
        self.ensure_writable()?;
        let original = self
            .index
            .find_file(path)
            .filter(|n| n.meta.file_uid == uid)
            .ok_or_else(|| TapeError::Ltfs("同名节点的已提交原文件缺失".into()))?;
        if self.working.find_file(path) != Some(original) {
            return Err(TapeError::Ltfs("同名节点存在未提交改动".into()));
        }
        self.working.displace_reclaimed_file(path, uid, archive)?;
        self.dirty = true;
        Ok(())
    }

    pub fn set_node_readonly(&mut self, path: &str, readonly: bool) -> Result<()> {
        self.ensure_writable()?;
        self.working.set_node_readonly(path, readonly)?;
        self.dirty = true;
        Ok(())
    }

    /// 读出文件并与索引里的哈希比对。优先 sha256sum，其次 md5sum。
    /// 别名自身无哈希时，使用卷内单层符号链接目标的哈希。
    pub fn verify_file(&self, path: &str) -> Result<HashVerdict> {
        let file = self
            .index
            .find_file(path)
            .ok_or_else(|| TapeError::Ltfs(format!("文件不存在: {}", path)))?;
        if file.xattr(XATTR_SHA256).is_none()
            && file.xattr(XATTR_MD5).is_none()
            && let Some(target) = &file.symlink
        {
            let resolved = resolve_symlink(path, target).ok_or_else(|| {
                TapeError::Ltfs(format!("符号链接越出卷根: {} -> {}", path, target))
            })?;
            return match self.index.find_file(&resolved) {
                Some(target) if target.symlink.is_none() => self.verify_file(&resolved),
                _ => Err(TapeError::Ltfs(format!(
                    "符号链接目标不可读: {} -> {}",
                    path, target
                ))),
            };
        }
        let (algo, expected) = match (file.xattr(XATTR_SHA256), file.xattr(XATTR_MD5)) {
            (Some(v), _) => ("sha256sum", v.to_ascii_lowercase()),
            (None, Some(v)) => ("md5sum", v.to_ascii_lowercase()),
            (None, None) => return Ok(HashVerdict::NoHash),
        };
        let mut sink = HashSink {
            md5: Md5::new(),
            sha256: Sha256::new(),
        };
        self.read_file_to_writer(path, &mut sink)?;
        let actual = if algo == "sha256sum" {
            hex(&sink.sha256.finalize())
        } else {
            hex(&sink.md5.finalize())
        };
        Ok(if actual == expected {
            HashVerdict::Match { algo }
        } else {
            HashVerdict::Mismatch {
                algo,
                expected,
                actual,
            }
        })
    }

    /// 同 `append_file`，并附带调用方给的文本型扩展属性。
    /// 内容哈希由本函数依照 HashPolicy 按实际写入内容计算。
    pub fn append_file_with_xattrs<R: Read>(
        &mut self,
        path: &str,
        r: &mut R,
        xattrs: &[(&str, &str)],
    ) -> Result<u64> {
        self.append_file_inner(path, r, xattrs, None, None)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn append_replacement_file<R: Read>(
        &mut self,
        path: &str,
        r: &mut R,
        metadata: &FileMetadata,
    ) -> Result<u64> {
        self.append_file_inner(path, r, &[], Some(metadata), None)
    }

    /// An admitted managed upload has a known length. Batch only entire
    /// 512 KiB records; restore variable mode before any trailing record.
    #[cfg(feature = "fdb")]
    pub(crate) fn append_managed_blocks(
        &mut self,
        path: &str,
        source: &mut impl BlockSource,
        metadata: Option<&FileMetadata>,
        size: u64,
        batch_cap_mib: usize,
    ) -> Result<u64> {
        let fixed = managed_write_batch_bytes(self.block_size, size, batch_cap_mib)
            .map(|bytes| (size, bytes));
        self.append_blocks(path, source, &[], metadata, fixed)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn append_managed_file<R: Read>(
        &mut self,
        path: &str,
        reader: &mut R,
        metadata: Option<&FileMetadata>,
        size: u64,
        batch_cap_mib: usize,
    ) -> Result<u64> {
        let fixed = managed_write_batch_bytes(self.block_size, size, batch_cap_mib)
            .map(|bytes| (size, bytes));
        self.append_file_inner(path, reader, &[], metadata, fixed)
    }

    /// Once the original deferred reservation exists, a failed source or
    /// WRITE must also retain the local specialized state. Ordinary sync and
    /// unload must not interpret an uncommitted partial attempt as clean.
    #[cfg(feature = "fdb")]
    pub(crate) fn append_deferred_managed_file<R: Read>(
        &mut self,
        path: &str,
        reader: &mut R,
        metadata: Option<&FileMetadata>,
        size: u64,
        batch_cap_mib: usize,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<u64> {
        if self.reservation_guard != Some(reservation) {
            return Err(TapeError::Refused {
                reason: "延迟正文原设备预留不同".into(),
            });
        }
        self.require_deferred_append_writable(reservation)?;
        let fixed = managed_write_batch_bytes(self.block_size, size, batch_cap_mib)
            .map(|bytes| (size, bytes));
        let result = self.append_file_inner_admitted(path, reader, &[], metadata, fixed, true);
        if result.is_err() {
            self.retain_deferred_body_attempt(reservation);
        }
        result
    }

    /// The producer supplies a page-aligned batch by unique ownership.
    #[cfg(feature = "fdb")]
    pub(crate) fn append_deferred_managed_blocks(
        &mut self,
        path: &str,
        source: &mut impl BlockSource,
        metadata: Option<&FileMetadata>,
        size: u64,
        batch_cap_mib: usize,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<u64> {
        if self.reservation_guard != Some(reservation) {
            return Err(TapeError::Refused {
                reason: "延迟正文原设备预留不同".into(),
            });
        }
        self.require_deferred_append_writable(reservation)?;
        let fixed = managed_write_batch_bytes(self.block_size, size, batch_cap_mib)
            .map(|bytes| (size, bytes));
        let result = self.append_blocks_admitted(path, source, &[], metadata, fixed, true);
        if result.is_err() {
            self.retain_deferred_body_attempt(reservation);
        }
        result
    }

    fn append_file_inner<R: Read>(
        &mut self,
        path: &str,
        r: &mut R,
        xattrs: &[(&str, &str)],
        preserved: Option<&FileMetadata>,
        fixed: Option<(u64, usize)>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        self.append_file_inner_admitted(path, r, xattrs, preserved, fixed, false)
    }

    fn append_file_inner_admitted<R: Read>(
        &mut self,
        path: &str,
        r: &mut R,
        xattrs: &[(&str, &str)],
        preserved: Option<&FileMetadata>,
        fixed: Option<(u64, usize)>,
        deferred: bool,
    ) -> Result<u64> {
        let mut source = StreamBlocks {
            reader: r,
            buffer: self.write_buffer.take().unwrap_or_else(|| {
                crate::scsi::buffer::TransferBuffer::new(self.block_size as usize)
            }),
        };
        let result =
            self.append_blocks_admitted(path, &mut source, xattrs, preserved, fixed, deferred);
        self.write_buffer = Some(source.buffer);
        result
    }

    /// 已在内存中的内容直接按记录借用给 SG_IO，不复制到中间流缓冲区。
    /// 内核是否直接映射用户页由 ScsiDevice::direct_io_stats() 的实际返回计数判断。
    pub fn append_bytes(&mut self, path: &str, data: &[u8]) -> Result<u64> {
        let mut source = SliceBlocks(data.chunks(self.block_size as usize));
        self.append_blocks(path, &mut source, &[], None, None)
    }

    fn append_blocks(
        &mut self,
        path: &str,
        source: &mut impl BlockSource,
        xattrs: &[(&str, &str)],
        preserved: Option<&FileMetadata>,
        fixed: Option<(u64, usize)>,
    ) -> Result<u64> {
        self.ensure_writable()?;
        self.append_blocks_admitted(path, source, xattrs, preserved, fixed, false)
    }

    fn append_blocks_admitted(
        &mut self,
        path: &str,
        source: &mut impl BlockSource,
        xattrs: &[(&str, &str)],
        preserved: Option<&FileMetadata>,
        fixed: Option<(u64, usize)>,
        deferred: bool,
    ) -> Result<u64> {
        if path.is_empty() || path.ends_with('/') {
            return Err(TapeError::Ltfs(format!("非法文件路径: {}", path)));
        }
        #[cfg(feature = "fdb")]
        if let Some((_, batch_bytes)) = fixed {
            self.drive.prepare_write_buffer(batch_bytes);
        }
        #[cfg(feature = "fdb")]
        let _lane = self
            .deferred_recovery
            .as_ref()
            .filter(|state| state.next_group.is_some())
            .and_then(|state| state.guarded_handle)
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()?;
        #[cfg(feature = "fdb")]
        if self.deferred_fixed_group.is_some()
            && fixed.is_none_or(|(size, _)| !size.is_multiple_of(u64::from(self.block_size)))
        {
            self.finish_deferred_fixed_group()?;
        }
        #[cfg(feature = "fdb")]
        let grouped_fixed = self.deferred_fixed_group.is_some();
        #[cfg(not(feature = "fdb"))]
        let grouped_fixed = false;
        #[cfg(feature = "fdb")]
        if let Some(group) = &self.deferred_fixed_group {
            group.check(self.device)?;
            if group.end != self.p1_write_head || Some(group.reservation) != self.reservation_guard
            {
                return Err(TapeError::ReadIntegrity("固定正文组成员起点不同"));
            }
        }
        // The pinned group has already checked its holder and exact start.
        // Ordinary or incompatible members keep the existing checks.
        if !grouped_fixed {
            self.check_reservation_guard()?;
        }

        #[cfg(feature = "fdb")]
        let mut continuation = self
            .deferred_recovery
            .as_ref()
            .filter(|state| state.next_group.is_some() && !grouped_fixed)
            .map(|state| SharedBodyEnd {
                reservation: state.reservation,
                end_block: self.p1_write_head,
                session: state.device_epoch,
                medium: state.medium_token,
                execution: state.execution_guard,
                guarded_handle: state.guarded_handle,
            });
        // 1. 实时核验 P1 write head，仅在位置不同或不精确时定位。
        #[cfg(feature = "fdb")]
        let locating = fixed.map(|_| std::time::Instant::now());
        #[cfg(feature = "fdb")]
        let is_continuation = continuation.is_some();
        #[cfg(not(feature = "fdb"))]
        let is_continuation = false;
        if !grouped_fixed {
            if is_continuation {
                self.drive.deferred_position(1, self.p1_write_head)?;
            } else {
                self.drive.locate_if_needed(1, self.p1_write_head)?;
            }
        }
        #[cfg(feature = "fdb")]
        let located = std::time::Instant::now();
        #[cfg(feature = "fdb")]
        let mut input_time = std::time::Duration::ZERO;
        #[cfg(feature = "fdb")]
        let mut write_time = std::time::Duration::ZERO;
        #[cfg(feature = "fdb")]
        let mut recycle_time = std::time::Duration::ZERO;
        #[cfg(feature = "fdb")]
        let mut buffer_peak = 0usize;
        #[cfg(feature = "fdb")]
        let mut writes = 0u64;
        #[cfg(feature = "fdb")]
        let mut first_write_time = std::time::Duration::ZERO;
        #[cfg(feature = "fdb")]
        let mut last_write = located;
        #[cfg(feature = "fdb")]
        let mut batches = FixedWriteTiming::default();

        // 2. 源提供完整记录；内存切片无需额外复制。
        let start_block = self.p1_write_head;
        let mut byte_count: u64 = 0;
        let mut cur_block = start_block;
        // 搬迁时也重算源文件已有的哈希，不复制可能过期的摘要值。
        let had_hash = |key: &str| preserved.is_some_and(|m| m.xattrs.iter().any(|x| x.key == key));
        let mut md5 = (self.hash_policy.md5 || had_hash(XATTR_MD5)).then(Md5::new);
        let mut sha256 = (self.hash_policy.sha256 || had_hash(XATTR_SHA256)).then(Sha256::new);

        #[cfg(not(feature = "fdb"))]
        let _ = fixed;
        #[cfg(feature = "fdb")]
        if let Some((size, batch_bytes)) = fixed {
            let record_bytes = self.block_size as usize;
            let mut complete_bytes = size / record_bytes as u64 * record_bytes as u64;
            let mut transfer = || {
                use crate::scsi::buffer::TransferBuffer;
                use std::sync::mpsc::sync_channel;

                let limit = if md5.is_some() && sha256.is_some() && size / batch_bytes as u64 >= 16
                {
                    4
                } else {
                    2
                };
                let mut pool = fixed_digest::RecyclePool::new(limit);

                let allocate = || {
                    TransferBuffer::try_new(batch_bytes)
                        .map_err(|_| TapeError::NotReady("无法分配批量写带缓冲区".into()))
                };
                let mut buffer = allocate()?;
                let mut standby = Some(allocate()?);
                let digest_failure = fixed_digest::DigestFailure::default();
                std::thread::scope(|scope| {
                    let (written, completed) = sync_channel::<(TransferBuffer, usize)>(limit - 1);
                    let (recycle, available) = sync_channel(limit);
                    let worker = fixed_digest::spawn(
                        scope,
                        &digest_failure,
                        completed,
                        recycle,
                        md5.as_mut()
                            .map(|hash| move |data: &[u8]| hash.update(data)),
                        sha256
                            .as_mut()
                            .map(|hash| move |data: &[u8]| hash.update(data)),
                    )?;
                    let stopped = || TapeError::Io(std::io::Error::other("写带摘要线程异常退出"));
                    let transfer = (|| {
                        while complete_bytes != 0 {
                            let used = complete_bytes.min(batch_bytes as u64) as usize;
                            let reading = std::time::Instant::now();
                            source.fill_fixed_batch(&mut buffer, used, record_bytes)?;
                            let writing = std::time::Instant::now();
                            input_time += writing - reading;
                            #[cfg(feature = "fdb")]
                            if let Some(witness) = continuation.as_mut() {
                                if writes == 0 {
                                    witness.after_original_non_medium_command(self.device)?;
                                } else {
                                    witness.check_original(self.device)?;
                                }
                            }
                            #[cfg(feature = "fdb")]
                            if let Some(group) = self.deferred_fixed_group.as_ref() {
                                group.check(self.device)?;
                            }
                            digest_failure.check()?;
                            if let Err(error) =
                                self.drive.write_fixed_batch(&buffer.as_slice()[..used])
                            {
                                log::warn!(
                                    "正文固定批次未确认 volume={} batch={} preceding_bytes={} block={} bytes={} guarded_us={} error={}",
                                    self.label.volume_uuid,
                                    writes + 1,
                                    byte_count,
                                    cur_block,
                                    used,
                                    writing.elapsed().as_micros(),
                                    error,
                                );
                                return Err(error);
                            }
                            #[cfg(feature = "fdb")]
                            if let Some(witness) = continuation.as_mut() {
                                witness.advance_original(
                                    self.device,
                                    crate::scsi::cdb::opcode::WRITE_6,
                                )?;
                            }
                            #[cfg(feature = "fdb")]
                            if let Some(group) = self.deferred_fixed_group.as_mut() {
                                group.advance(self.device, (used / record_bytes) as u64)?;
                            }
                            last_write = std::time::Instant::now();
                            if writes == 0 {
                                first_write_time = last_write - writing;
                            }
                            if writes != 0 && used == batch_bytes {
                                batches.record(writes + 1, last_write - writing);
                            }
                            write_time += last_write - writing;
                            writes += 1;
                            written.send((buffer, used)).map_err(|_| stopped())?;
                            complete_bytes -= used as u64;
                            byte_count += used as u64;
                            cur_block += (used / record_bytes) as u64;
                            if complete_bytes == 0 {
                                // Retain the final recycle wait in timing but
                                // never grow a pool after its last WRITE.
                                if let Some(spare) = standby.take() {
                                    drop(spare);
                                } else {
                                    drop(available.recv().map_err(|_| stopped())?);
                                }
                                recycle_time += last_write.elapsed();
                                break;
                            }
                            digest_failure.check()?;
                            buffer = match standby.take() {
                                Some(buffer) => buffer,
                                None => pool.next(&available, &digest_failure, || {
                                    TransferBuffer::try_new(batch_bytes).ok()
                                })?,
                            };
                            recycle_time += last_write.elapsed();
                        }
                        Ok(())
                    })();
                    // Recycle slots cover the entire bounded pool, allowing
                    // joining to drain successful WRITEs even on error.
                    buffer_peak = pool.allocated();
                    drop(written);
                    let hashed = worker
                        .join()
                        .map_err(|_| stopped())
                        .and_then(|result| result);
                    transfer.and(hashed)
                })
            };
            let result = if grouped_fixed {
                transfer().map(Some)
            } else {
                self.drive.with_fixed_batches(|| Ok(()), transfer)
            };
            // Mode rejection is a fallback only before any data was consumed.
            // Verify the physical write head before switching back to ordinary
            // records. A mismatch is an unknown tail, never a seek-and-retry.
            let result = result.and_then(|written| {
                #[cfg(feature = "fdb")]
                if let Some(witness) = continuation.as_mut() {
                    witness.after_original_non_medium_command(self.device)?;
                }
                if written.is_some() && !grouped_fixed {
                    self.drive.require_exact_position(1, cur_block)?;
                }
                Ok(())
            });
            if let Err(error) = result {
                self.freeze_after_commit_failure("data_records", &error);
                return Err(error);
            }
        }

        loop {
            #[cfg(feature = "fdb")]
            let reading = locating.map(|_| std::time::Instant::now());
            let block = match source.next_block() {
                Ok(Some(block)) => block,
                Ok(None) => break,
                Err(e) => {
                    self.freeze_after_commit_failure("data_source", &e);
                    return Err(e);
                }
            };
            if grouped_fixed {
                let error = TapeError::ReadIntegrity("固定正文组成员超出原长度");
                self.freeze_after_commit_failure("data_source", &error);
                return Err(error);
            }
            #[cfg(feature = "fdb")]
            let writing = reading.map(|reading| {
                let now = std::time::Instant::now();
                input_time += now - reading;
                now
            });
            #[cfg(feature = "fdb")]
            let transfer = if let Some(witness) = continuation.as_mut() {
                witness.check_original(self.device)?;
                self.drive.deferred_write_record(block)?;
                witness.advance_original(self.device, crate::scsi::cdb::opcode::WRITE_6)?;
                Ok(block.len())
            } else if deferred {
                self.drive
                    .deferred_write_record(block)
                    .map(|()| block.len())
            } else {
                self.drive.write_block(block)
            };
            #[cfg(not(feature = "fdb"))]
            let transfer = {
                let _ = deferred;
                self.drive.write_block(block)
            };
            let written = match transfer {
                Ok(n) => n,
                Err(e) => {
                    self.freeze_after_commit_failure("data_records", &e);
                    return Err(e);
                }
            };
            #[cfg(feature = "fdb")]
            if let Some(writing) = writing {
                last_write = std::time::Instant::now();
                if writes == 0 {
                    first_write_time = last_write - writing;
                }
                write_time += last_write - writing;
                writes += 1;
            }
            if written != block.len() {
                let err = TapeError::InvalidResponse {
                    expected: block.len(),
                    actual: written,
                };
                self.freeze_after_commit_failure("data_records", &err);
                return Err(err);
            }
            if let Some(h) = md5.as_mut() {
                h.update(block);
            }
            if let Some(h) = sha256.as_mut() {
                h.update(block);
            }
            byte_count += block.len() as u64;
            cur_block += 1;
        }

        #[cfg(feature = "fdb")]
        if let Some(locating) = locating {
            log::info!(
                "正文写入计时 volume={} bytes={} writes={} locate_us={} body_us={} input_us={} guarded_write_us={} recycle_us={} buffer_peak={} first_write_us={} following_full_batches={} following_full_us={} slow_90ms={} max_batch={} max_batch_us={}",
                self.label.volume_uuid,
                byte_count,
                writes,
                (located - locating).as_micros(),
                (last_write - located).as_micros(),
                input_time.as_micros(),
                write_time.as_micros(),
                recycle_time.as_micros(),
                buffer_peak,
                first_write_time.as_micros(),
                batches.count,
                batches.elapsed.as_micros(),
                batches.slow,
                batches.longest_index,
                batches.longest.as_micros(),
            );
        }

        if byte_count == 0 {
            // 空文件：不写任何 block，但在 index 里仍要登记 name + 0 length
            debug!("append 空文件: {}", path);
        }

        #[cfg(feature = "fdb")]
        if let Some(witness) = continuation.as_ref() {
            self.drive.deferred_position(1, cur_block)?;
            witness.check_original(self.device)?;
        }

        // 3. 更新 p1_write_head（尚未写 FM；FM 只在 commit 时写一次）
        self.p1_write_head = cur_block;

        let result = self.register_appended_file(
            path,
            start_block,
            byte_count,
            xattrs,
            preserved,
            md5,
            sha256,
        )?;
        #[cfg(feature = "fdb")]
        if let Some(witness) = continuation {
            witness.check_original(self.device)?;
            let state = self
                .deferred_recovery
                .as_mut()
                .expect("checked continuation");
            state.medium_token = witness.medium;
            state.device_epoch = witness.session;
        }
        #[cfg(feature = "fdb")]
        if let Some(group) = self.deferred_fixed_group.as_ref() {
            if let Some(state) = self
                .deferred_recovery
                .as_mut()
                .filter(|state| state.next_group.is_some())
            {
                group.check(self.device)?;
                state.device_epoch = Some(group.epoch);
                state.medium_token = group.medium;
            }
        }
        Ok(result)
    }

    /// Check the experimental transport capability before spending the FDB
    /// reservation or consuming its one-shot physical issue claim.
    #[cfg(all(feature = "fdb", any(test, feature = "hardware-fault-tests")))]
    pub(crate) fn require_shared_execution_capability(&self) -> Result<()> {
        if self.device.execution_guard().is_none()
            || self.device.guarded_handle_id().is_none()
            || !self.device.supports_single_medium_mutation()
            || self.device.medium_change_token().is_none()
            || self.device.session_epoch().is_none()
        {
            return Err(TapeError::ReadIntegrity("共享记录缺少可验证设备执行能力"));
        }
        Ok(())
    }

    /// Write only the final shared physical records. The catalog must already
    /// have consumed the group's one-shot execution claim. No file can be
    /// published from this method alone.
    #[cfg(all(feature = "fdb", any(test, feature = "hardware-fault-tests")))]
    pub(crate) fn append_shared_records(
        &mut self,
        issued: crate::managed_catalog::shared_records::IssuedSharedRecords<'_>,
    ) -> Result<SharedBodyEnd> {
        let packed = issued.packed();
        let plan = packed.plan();
        let result = (|| {
            self.ensure_writable()?;
            self.require_shared_execution_capability()?;
            if self.dirty
                || self.reservation_guard != Some(plan.reservation())
                || crate::managed_catalog::ActiveIndexIdentity::from(self.committed_construct)
                    != plan.index()
                || self.p1_write_head != plan.start_block()
                || self.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
            {
                return Err(TapeError::ReadIntegrity("共享记录原执行权、索引或卷尾不同"));
            }
            let execution = self.device.execution_guard();
            let guarded_handle = self.device.guarded_handle_id();
            let _lane = self.device.pin_guarded_lane(guarded_handle)?;
            let medium_before = self
                .device
                .medium_change_token()
                .ok_or(TapeError::ReadIntegrity("共享记录需要可验证介质连续性"))?;
            // Re-read the actual committed construct and label before any
            // irreversible data command, under the same exclusive PR.
            let label = read_label_only(self.device)?;
            if label.volume_uuid != self.label.volume_uuid
                || label.blocksize != self.label.blocksize
                || label.data_partition != self.label.data_partition
            {
                return Err(TapeError::ReadIntegrity("共享记录实际介质标签不同"));
            }
            let base = self.committed_construct;
            if base.incremental {
                recovery::verified_materialized_dp_index(
                    &self.drive,
                    &self.label,
                    base.location,
                    base.generation,
                    base.sha256,
                    true,
                    &RecoveryBudget::default(),
                )?;
            } else {
                self.scan_verified_full_dp_index(base, |_| Ok(()))?;
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(
                self.device,
                plan.reservation(),
            )?;
            self.drive.deferred_locate(1, None)?;
            let initial_medium = self.device.medium_change_token();
            let initial_session = self.device.session_epoch();
            self.drive.deferred_position(1, plan.start_block())?;
            if initial_medium != Some(medium_before)
                || initial_medium != self.device.medium_change_token()
                || initial_session != self.device.session_epoch()
                || execution != self.device.execution_guard()
                || guarded_handle != self.device.guarded_handle_id()
            {
                return Err(TapeError::ReadIntegrity("共享记录定位核验期间执行状态改变"));
            }
            let witness = SharedBodyEnd {
                reservation: plan.reservation(),
                end_block: plan.end_block(),
                session: initial_session,
                medium: initial_medium,
                execution,
                guarded_handle,
            };
            self.write_verified_shared_body(
                packed,
                witness,
                None,
                &[],
                Self::persist_shared_body_append,
            )
        })();
        if let Err(error) = &result {
            self.freeze_after_commit_failure("shared_records", error);
        }
        result
    }

    #[cfg(feature = "fdb")]
    fn mixed_issue_metadata(time: &str) -> Result<FileMetadata> {
        super::index::MetadataChange {
            modify_time: Some(time.to_owned()),
            ..Default::default()
        }
        .validate()?;
        Ok(FileMetadata {
            meta: NodeMeta {
                creation_time: time.to_owned(),
                change_time: time.to_owned(),
                modify_time: time.to_owned(),
                access_time: time.to_owned(),
                backup_time: time.to_owned(),
                ..Default::default()
            },
            xattrs: Vec::new(),
        })
    }

    #[cfg(feature = "fdb")]
    fn write_verified_shared_body(
        &mut self,
        packed: &crate::managed_catalog::shared_records::PackedSharedRecords,
        mut witness: SharedBodyEnd,
        metadata: Option<&FileMetadata>,
        member_metadata: &[Option<FileMetadata>],
        persist: fn(&mut Self, &mut SharedBodyEnd) -> Result<()>,
    ) -> Result<SharedBodyEnd> {
        let plan = packed.plan();
        if !member_metadata.is_empty() && member_metadata.len() != plan.members().len() {
            return Err(TapeError::ReadIntegrity("共享原成员属性数量不同"));
        }
        for (ordinal, member) in plan.members().iter().enumerate() {
            let path = member
                .intent()
                .ltfs_path()
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            if self.working.find_file(&path).is_some() {
                return Err(TapeError::ReadIntegrity("共享记录只允许创建新文件"));
            }
            let bytes = packed.member_bytes(member);
            #[cfg(all(test, feature = "hardware-fault-tests"))]
            crate::shared_copy_audit::observe(crate::shared_copy_audit::Stage::LtfsDigest, bytes);
            let mut sha = Sha256::new();
            sha.update(bytes);
            let mut md5 = Md5::new();
            md5.update(bytes);
            self.register_appended_extents(
                &path,
                member.extents().to_vec(),
                bytes.len() as u64,
                &[],
                member_metadata
                    .get(ordinal)
                    .and_then(Option::as_ref)
                    .or(metadata),
                Some(md5),
                Some(sha),
            )?;
        }
        for record in packed.records() {
            witness.check(self.device)?;
            self.drive.deferred_write_record(record)?;
            witness.advance(self.device, crate::scsi::cdb::opcode::WRITE_6)?;
        }
        self.p1_write_head = plan.end_block();
        self.drive.deferred_position(1, plan.end_block())?;
        witness.check(self.device)?;
        persist(self, &mut witness)?;
        self.drive.deferred_position(1, plan.end_block())?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, plan.reservation())?;
        witness.check(self.device)?;
        Ok(witness)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_deferred_shared_execution_capability(&self) -> Result<()> {
        if self.device.execution_guard().is_none()
            || self.device.guarded_handle_id().is_none()
            || self.device.session_epoch().is_none()
        {
            return Err(TapeError::ReadIntegrity("共享记录缺少可验证设备执行通道"));
        }
        crate::scsi::transport::shared_medium_evidence(self.device)?;
        Ok(())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn deferred_shared_issue_guard(&self) -> Result<DeferredSharedIssueGuard<'a>> {
        self.require_deferred_shared_execution_capability()?;
        let device = self.device;
        let handle = device
            .guarded_handle_id()
            .ok_or(TapeError::ReadIntegrity("缺少共享发令通道"))?;
        let execution = device
            .execution_guard()
            .ok_or(TapeError::ReadIntegrity("缺少共享发令许可"))?;
        let medium = crate::scsi::transport::shared_medium_evidence(device)?;
        let session = device
            .session_epoch()
            .ok_or(TapeError::ReadIntegrity("缺少共享发令代次"))?;
        let lane = device.pin_guarded_lane(Some(handle))?;
        let guard = DeferredSharedIssueGuard {
            device,
            _lane: lane,
            handle,
            execution,
            medium,
            session: std::cell::Cell::new(session),
            original_session: session,
        };
        guard.check()?;
        Ok(guard)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_shared_clean_baseline(
        &self,
        guard: &DeferredSharedIssueGuard<'_>,
    ) -> Result<()> {
        guard.check()?;
        if !std::ptr::eq(self.device, guard.device)
            || self.guarded_baseline != Some(guard.handle)
            || self.dirty
            || self.deferred_recovery.is_some()
            || self.deferred_fixed_group.is_some()
        {
            return Err(TapeError::ReadIntegrity("共享原健康执行通道不同"));
        }
        self.ensure_writable()
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn append_deferred_shared_records(
        &mut self,
        issued: crate::managed_catalog::shared_records::IssuedSharedRecords<'_>,
        guard: &DeferredSharedIssueGuard<'_>,
        time: &str,
        member_metadata: &[Option<FileMetadata>],
        reuse_clean_baseline: bool,
    ) -> Result<SharedBodyEnd> {
        use crate::managed_catalog::ActiveIndexIdentity;
        let packed = issued.packed();
        let plan = packed.plan();
        let result = (|| {
            guard.check()?;
            self.ensure_writable()?;
            if !std::ptr::eq(self.device, guard.device)
                || self.dirty
                || self.reservation_guard != Some(plan.reservation())
                || ActiveIndexIdentity::from(self.committed_construct) != plan.index()
                || self.p1_write_head != plan.start_block()
                || self.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
            {
                return Err(TapeError::ReadIntegrity("延迟共享原执行权、索引或卷尾不同"));
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(guard, plan.reservation())?;
            let drive = TapeDrive::new(guard);
            if reuse_clean_baseline {
                self.require_shared_clean_baseline(guard)?;
            } else {
                let label = read_label_only(guard)?;
                if label.volume_uuid != self.label.volume_uuid
                    || label.blocksize != self.label.blocksize
                    || label.data_partition != self.label.data_partition
                {
                    return Err(TapeError::ReadIntegrity("延迟共享实际介质标签不同"));
                }
                let base = self.committed_construct;
                if base.incremental {
                    recovery::verified_materialized_dp_index(
                        &drive,
                        &self.label,
                        base.location,
                        base.generation,
                        base.sha256,
                        true,
                        &RecoveryBudget::default(),
                    )?;
                } else {
                    recovery::scan_verified_full_dp_index(
                        &drive,
                        &self.label,
                        base.location,
                        base.generation,
                        base.sha256,
                        &RecoveryBudget::default(),
                        |_| Ok(()),
                    )?;
                }
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(guard, plan.reservation())?;
            drive.deferred_locate(1, None)?;
            drive.deferred_position(1, plan.start_block())?;
            guard.check()?;
            let witness = SharedBodyEnd {
                reservation: plan.reservation(),
                end_block: plan.end_block(),
                session: Some(guard.session.get()),
                medium: guard.medium,
                execution: Some(guard.execution),
                guarded_handle: Some(guard.handle),
            };
            self.write_verified_shared_body(
                packed,
                witness,
                Some(&Self::mixed_issue_metadata(time)?),
                member_metadata,
                Self::persist_shared_body_append,
            )
        })();
        if let Err(error) = &result {
            self.freeze_after_commit_failure("deferred_shared_records", error);
        }
        result
    }

    /// Append only the terminal mixed shared group after the exact ordinary
    /// published frontier and the separate durable mixed issue claim.
    #[cfg(feature = "fdb")]
    pub(crate) fn require_shared_mixed_baseline(
        &self,
        prior: &crate::managed_catalog::PublishedDeferredGroup,
        guard: &DeferredSharedIssueGuard<'_>,
    ) -> Result<()> {
        guard.check()?;
        if !std::ptr::eq(self.device, guard.device) {
            return Err(TapeError::ReadIntegrity("混合共享原连续执行通道不同"));
        }
        self.next_deferred_body_start(prior)?;
        guard.check()
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn append_mixed_shared_records(
        &mut self,
        issued: crate::managed_catalog::shared_records::IssuedMixedSharedRecords<'_>,
        guard: &DeferredSharedIssueGuard<'_>,
    ) -> Result<SharedBodyEnd> {
        let (prior, packed, time, attributes) = issued.parts();
        let plan = packed.plan();
        guard.check()?;
        let start = self.next_deferred_body_start(prior)?;
        if !std::ptr::eq(self.device, guard.device)
            || start.reservation != plan.reservation()
            || crate::managed_catalog::ActiveIndexIdentity::from(start.index) != plan.index()
            || start.partition != plan.partition()
            || start.block != plan.start_block()
            || start.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
        {
            return Err(TapeError::ReadIntegrity("混合共享原连续带位或执行权不同"));
        }
        for member in plan.members() {
            let path = member
                .intent()
                .ltfs_path()
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            let (parent, _) = path
                .rsplit_once('/')
                .ok_or(TapeError::ReadIntegrity("混合共享原父目录缺失"))?;
            if self.index.find_directory(parent).is_none()
                || self.working.find_file(&path).is_some()
            {
                return Err(TapeError::ReadIntegrity("混合共享只允许已有父目录的新文件"));
            }
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(guard, plan.reservation())?;
        let drive = TapeDrive::new(guard);
        drive.deferred_position(1, plan.start_block())?;
        crate::scsi::reservation::verify_holder_without_ua_retry(guard, plan.reservation())?;
        guard.check()?;
        let witness = SharedBodyEnd {
            reservation: plan.reservation(),
            end_block: plan.end_block(),
            session: Some(guard.session.get()),
            medium: guard.medium,
            execution: Some(guard.execution),
            guarded_handle: Some(guard.handle),
        };
        // The earlier ordinary state remains immutable and intentionally
        // becomes stale during these writes. Only this one consumed mixed
        // issue may invoke the strict witness-based shared barrier.
        self.write_verified_shared_body(
            packed,
            witness,
            Some(&Self::mixed_issue_metadata(time)?),
            attributes,
            Self::persist_verified_shared_body,
        )
    }

    /// Retain the first shared group's exact physical and published directory witness.
    #[cfg(feature = "fdb")]
    pub(crate) fn activate_first_paged_shared(
        &mut self,
        end: &SharedBodyEnd,
        source_proof: [u8; 32],
        after_view: [u8; 32],
    ) -> Result<()> {
        self.require_mixed_shared_body_witness(end)?;
        if self.deferred_recovery.is_some()
            || self.p1_write_head != end.end_block
            || !self.dirty
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.working)?
                != after_view
        {
            return Err(TapeError::ReadIntegrity("分页共享首组连续证明不同"));
        }
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof,
            after_view,
            reservation: end.reservation,
            device_epoch: end.session,
            medium_token: end.medium,
            physical_done: false,
            periodic_vcr: None,
            continuous: true,
            group_count: 1,
            next_group: None,
            execution_guard: end.execution,
            guarded_handle: end.guarded_handle,
        });
        self.deferred_mount = Some((end.reservation, end.session, end.medium, end.guarded_handle));
        self.writable = true;
        self.require_deferred_pending()
    }

    /// Advance the retained paged physical witness after the shared publication has committed.
    #[cfg(feature = "fdb")]
    pub(crate) fn activate_paged_shared_tail(
        &mut self,
        prior: &crate::managed_catalog::PublishedDeferredGroup,
        end: &SharedBodyEnd,
        group_source: [u8; 32],
        after: [u8; 32],
    ) -> Result<()> {
        self.require_mixed_shared_body_witness(end)?;
        let state = self
            .deferred_recovery
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("分页共享缺少前序会话"))?;
        if !prior.is_paged()
            || !state.continuous
            || state.next_group.is_some()
            || state.source_proof != prior.source_proof()
            || state.after_view != prior.after_view()
            || state.group_count != prior.group_count()
            || state.reservation != end.reservation
            || state.guarded_handle != end.guarded_handle
            || state.execution_guard != end.execution
            || self.committed_construct != prior.base()
            || self.p1_write_head != end.end_block
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.working)?
                != after
            || !self.dirty
        {
            return Err(TapeError::ReadIntegrity("分页共享后继连续证明不同"));
        }
        let count = state
            .group_count
            .checked_add(1)
            .ok_or(TapeError::ReadIntegrity("分页共享组计数溢出"))?;
        let source = Sha256::new()
            .chain_update(b"tape-rs/deferred-common-checkpoint/1")
            .chain_update(state.source_proof)
            .chain_update(group_source)
            .finalize()
            .into();
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof: source,
            after_view: after,
            reservation: end.reservation,
            device_epoch: end.session,
            medium_token: end.medium,
            physical_done: false,
            periodic_vcr: None,
            continuous: true,
            group_count: count,
            next_group: None,
            execution_guard: end.execution,
            guarded_handle: end.guarded_handle,
        });
        self.deferred_mount = Some((end.reservation, end.session, end.medium, end.guarded_handle));
        self.writable = true;
        self.require_deferred_pending()
    }

    /// Verify every original shared physical record, including padding, once
    /// under a fresh pinned successor. No body command is reissued.
    #[cfg(feature = "fdb")]
    pub(crate) fn verify_shared_checkpoint_body(
        &self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        eod: u64,
    ) -> Result<SharedBodyEnd> {
        self.verify_combined_checkpoint_body(plan, proof, eod, None, None, None)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn verify_mixed_checkpoint_body(
        &self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        eod: u64,
        start: u64,
        ordinary: &[(Extent, [u8; 32])],
    ) -> Result<SharedBodyEnd> {
        self.verify_combined_checkpoint_body(plan, proof, eod, Some((start, ordinary)), None, None)
    }

    #[cfg(feature = "fdb")]
    fn verify_combined_checkpoint_body(
        &self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        eod: u64,
        prefix: Option<(u64, &[(Extent, [u8; 32])])>,
        recovered_hashes: Option<&mut Vec<(Md5, Sha256)>>,
        suffix: Option<&[&[u8]]>,
    ) -> Result<SharedBodyEnd> {
        let reservation = self.shared_recovery_reservation()?;
        let guard = self.deferred_shared_issue_guard()?;
        if self.deferred_mount
            != Some((
                reservation,
                Some(guard.original_session),
                guard.medium,
                Some(guard.handle),
            ))
            || self.label.volume_uuid != plan.index().volume_uuid
            || self.label.data_partition != plan.index().location.partition
            || self.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
            || self.recovery.dp.eod != eod
            || (suffix.is_none() && eod < plan.end_block())
            || (suffix.is_some() && (eod < plan.start_block() || eod >= plan.end_block()))
        {
            return Err(TapeError::ReadIntegrity("共享接管物理卷或卷尾不同"));
        }
        let drive = TapeDrive::new(&guard);
        crate::scsi::reservation::verify_holder_without_ua_retry(&guard, reservation)?;
        drive.deferred_locate(1, None)?;
        drive.deferred_position(1, eod)?;
        let (start, ordinary) = prefix.unwrap_or((plan.start_block(), &[]));
        let mut next = start;
        for (extent, _) in ordinary {
            if extent.partition != self.label.data_partition
                || extent.byte_offset != 0
                || extent.file_offset != 0
                || extent.byte_count == 0
                || extent.start_block != next
            {
                return Err(TapeError::ReadIntegrity("混合原普通正文记录范围不同"));
            }
            next = next
                .checked_add(extent.byte_count.div_ceil(u64::from(self.block_size)))
                .ok_or(TapeError::ReadIntegrity("混合原普通正文范围溢出"))?;
        }
        if next != plan.start_block() {
            return Err(TapeError::ReadIntegrity("混合原正文范围不连续"));
        }
        drive.deferred_locate(1, Some(start))?;
        drive.deferred_position(1, start)?;
        let mut buffer = crate::scsi::buffer::TransferBuffer::new(self.block_size as usize);
        for (extent, digest) in ordinary {
            let mut hash = Sha256::new();
            let mut remaining = extent.byte_count;
            for block in extent.start_block
                ..extent.start_block + extent.byte_count.div_ceil(u64::from(self.block_size))
            {
                let used = remaining.min(u64::from(self.block_size)) as usize;
                drive.deferred_read_record(&mut buffer.as_mut_slice()[..used])?;
                drive.deferred_position(1, block + 1)?;
                hash.update(&buffer.as_slice()[..used]);
                remaining -= used as u64;
            }
            if <[u8; 32]>::from(hash.finalize()) != *digest {
                return Err(TapeError::ReadIntegrity("混合普通原正文 SHA-256 不同"));
            }
        }
        let mut member_hashes = prefix.map(|_| vec![Sha256::new(); plan.members().len()]);
        if recovered_hashes.is_some() && prefix.is_none() {
            return Err(TapeError::ReadIntegrity("混合共享恢复缺少原普通前沿"));
        }
        let mut member_md5 = recovered_hashes
            .as_ref()
            .map(|_| vec![Md5::new(); plan.members().len()]);
        let present = if let Some(suffix) = suffix {
            let present = (eod - plan.start_block()) as usize;
            if proof.records().len().checked_sub(present) != Some(suffix.len()) {
                return Err(TapeError::ReadIntegrity("混合共享恢复缺失记录数量不同"));
            }
            present
        } else {
            proof.records().len()
        };
        for (offset, (size, digest)) in proof.records().iter().enumerate() {
            let bytes = if offset < present {
                let bytes = &mut buffer.as_mut_slice()[..*size];
                drive.deferred_read_record(bytes)?;
                drive.deferred_position(1, plan.start_block() + offset as u64 + 1)?;
                &*bytes
            } else {
                let bytes = suffix.expect("partial suffix")[offset - present];
                if bytes.len() != *size {
                    return Err(TapeError::ReadIntegrity("混合共享恢复缺失记录长度不同"));
                }
                bytes
            };
            if <[u8; 32]>::from(Sha256::digest(&*bytes)) != *digest {
                return Err(TapeError::ReadIntegrity("共享接管原正文记录摘要不同"));
            }
            if let Some(hashes) = member_hashes.as_mut() {
                let block = plan.start_block() + offset as u64;
                let mut end = 0;
                for (ordinal, (member, hash)) in plan.members().iter().zip(hashes).enumerate() {
                    for extent in member
                        .extents()
                        .iter()
                        .filter(|extent| extent.start_block == block)
                    {
                        let start = extent.byte_offset as usize;
                        let finish = start
                            .checked_add(extent.byte_count as usize)
                            .ok_or(TapeError::ReadIntegrity("混合共享原切片范围溢出"))?;
                        if start != end {
                            return Err(TapeError::ReadIntegrity("混合共享原切片不连续"));
                        }
                        let slice = bytes
                            .get(start..finish)
                            .ok_or(TapeError::ReadIntegrity("混合共享原切片超出记录"))?;
                        hash.update(slice);
                        if let Some(md5) = member_md5.as_mut() {
                            md5[ordinal].update(slice);
                        }
                        end = finish;
                    }
                }
                if bytes[end..].iter().any(|&byte| byte != 0) {
                    return Err(TapeError::ReadIntegrity("混合共享原填充不同"));
                }
            }
        }
        if let Some(hashes) = member_hashes {
            for (member, hash) in plan.members().iter().zip(&hashes) {
                if member.intent().expected_digest
                    != crate::managed_catalog::ContentDigest::Sha256(hash.clone().finalize().into())
                {
                    return Err(TapeError::ReadIntegrity("混合共享原成员摘要不同"));
                }
            }
            if let (Some(target), Some(md5)) = (recovered_hashes, member_md5) {
                *target = md5.into_iter().zip(hashes).collect();
            }
        }
        drive.deferred_locate(1, None)?;
        drive.deferred_position(1, eod)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(&guard, reservation)?;
        guard.check()?;
        Ok(SharedBodyEnd {
            reservation,
            end_block: eod,
            session: Some(guard.session.get()),
            medium: guard.medium,
            execution: Some(guard.execution),
            guarded_handle: Some(guard.handle),
        })
    }

    #[cfg(all(feature = "fdb", test))]
    pub(crate) fn verify_partial_mixed_body(
        &self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        prior: &LtfsIndex,
        start: u64,
        ordinary: &[(Extent, [u8; 32])],
        suffix: &[&[u8]],
    ) -> Result<(SharedBodyEnd, u64)> {
        let physical = crate::managed_catalog::ActiveIndexIdentity::from(
            self.verified_deferred_recovery_index_construct()?,
        );
        let last = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("混合恢复缺少原 DP"))?;
        if physical != plan.index()
            || self.dirty
            || self.deferred_recovery.is_some()
            || self.recovery.dp.tail != recovery::TailKind::UnindexedData
            || self.recovery.restricted_reason().is_some()
            || !self.recovery.chain_ok
            || self.recovery.ip_ahead()
            || !self.index.unknown_elements.is_empty()
            || self
                .index
                .volume_lock_state
                .as_deref()
                .is_some_and(|v| v != "unlocked")
            || last.end_block.checked_add(1) != Some(start)
            || prior.volume_uuid != self.index.volume_uuid
            || prior.generation != self.index.generation
            || prior.self_location != self.index.self_location
            || prior
                .highest_file_uid
                .checked_add(plan.members().len() as u64)
                .is_none()
        {
            return Err(TapeError::ReadIntegrity("混合恢复部分正文原索引不同"));
        }
        for member in plan.members() {
            let path = member
                .intent()
                .ltfs_path()
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            let (parent, _) = path
                .rsplit_once('/')
                .ok_or(TapeError::ReadIntegrity("混合共享原父目录缺失"))?;
            if self.index.find_directory(parent).is_none() || prior.find_file(&path).is_some() {
                return Err(TapeError::ReadIntegrity("混合共享原目标不同"));
            }
        }
        let end = self.p1_write_head;
        let witness = self.verify_combined_checkpoint_body(
            plan,
            proof,
            end,
            Some((start, ordinary)),
            None,
            Some(suffix),
        )?;
        Ok((witness, end))
    }

    #[cfg(all(feature = "fdb", test))]
    pub(crate) fn write_recovered_mixed_record(
        &self,
        witness: &mut SharedBodyEnd,
        bytes: &[u8],
    ) -> Result<()> {
        witness.check(self.device)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, witness.reservation)?;
        self.drive.deferred_position(1, witness.end_block)?;
        witness.check(self.device)?;
        self.drive.deferred_write_record(bytes)?;
        witness.advance(self.device, crate::scsi::cdb::opcode::WRITE_6)?;
        witness.end_block = witness
            .end_block
            .checked_add(1)
            .ok_or(TapeError::ReadIntegrity("混合恢复卷尾溢出"))?;
        self.drive.deferred_position(1, witness.end_block)?;
        witness.check(self.device)
    }

    /// Rebuild only the original unregistered working directory from its
    /// sealed issue time and verified physical hashes. The caller must renew
    /// FDB authority before allowing the original WFM0 on its strict transport.
    #[cfg(feature = "fdb")]
    pub(crate) fn restore_unregistered_mixed_body(
        &mut self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        prior: &LtfsIndex,
        time: &str,
        start: u64,
        ordinary: &[(Extent, [u8; 32])],
    ) -> Result<SharedBodyEnd> {
        self.restore_unregistered_shared_body(plan, proof, prior, time, start, ordinary, &[])
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn restore_unregistered_shared_body(
        &mut self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        prior: &LtfsIndex,
        time: &str,
        start: u64,
        ordinary: &[(Extent, [u8; 32])],
        member_metadata: &[Option<FileMetadata>],
    ) -> Result<SharedBodyEnd> {
        if !member_metadata.is_empty() && member_metadata.len() != plan.members().len() {
            return Err(TapeError::ReadIntegrity("共享恢复原属性数量不同"));
        }
        let physical = crate::managed_catalog::ActiveIndexIdentity::from(
            self.verified_deferred_recovery_index_construct()?,
        );
        let last = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("混合恢复缺少原 DP"))?;
        if physical != plan.index()
            || self.dirty
            || self.deferred_recovery.is_some()
            || self.recovery.dp.tail != recovery::TailKind::UnindexedData
            || self.recovery.restricted_reason().is_some()
            || !self.recovery.chain_ok
            || self.recovery.ip_ahead()
            || !self.index.unknown_elements.is_empty()
            || self
                .index
                .volume_lock_state
                .as_deref()
                .is_some_and(|v| v != "unlocked")
            || last.end_block.checked_add(1) != Some(start)
            || self.p1_write_head != plan.end_block()
            || prior.volume_uuid != self.index.volume_uuid
            || prior.generation != self.index.generation
            || prior.self_location != self.index.self_location
            || prior
                .highest_file_uid
                .checked_add(plan.members().len() as u64)
                .is_none()
        {
            return Err(TapeError::ReadIntegrity("混合未登记正文原索引或卷尾不同"));
        }
        let metadata = Self::mixed_issue_metadata(time)?;
        let mut hashes = Vec::new();
        let witness = self.verify_combined_checkpoint_body(
            plan,
            proof,
            plan.end_block(),
            Some((start, ordinary)),
            Some(&mut hashes),
            None,
        )?;
        if hashes.len() != plan.members().len() {
            return Err(TapeError::ReadIntegrity("混合共享恢复原成员摘要缺失"));
        }
        self.working = prior.clone();
        for (ordinal, (member, (md5, sha))) in plan.members().iter().zip(hashes).enumerate() {
            let path = member
                .intent()
                .ltfs_path()
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            let (parent, _) = path
                .rsplit_once('/')
                .ok_or(TapeError::ReadIntegrity("混合共享原父目录缺失"))?;
            if self.index.find_directory(parent).is_none()
                || self.working.find_file(&path).is_some()
            {
                return Err(TapeError::ReadIntegrity("混合共享原目标不同"));
            }
            self.register_appended_extents(
                &path,
                member.extents().to_vec(),
                member.intent().expected_size,
                &[],
                member_metadata
                    .get(ordinal)
                    .and_then(Option::as_ref)
                    .or(Some(&metadata)),
                Some(md5),
                Some(sha),
            )?;
        }
        let mut ip_data = false;
        self.working.walk_files(|_, file| {
            ip_data |= file
                .extents
                .iter()
                .any(|extent| extent.partition == self.label.index_partition);
        });
        if ip_data {
            return Err(TapeError::ReadIntegrity("混合未登记正文目录包含 IP 正文"));
        }
        witness.check(self.device)?;
        Ok(witness)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn persist_unregistered_mixed_body(
        &mut self,
        witness: &mut SharedBodyEnd,
    ) -> Result<[u8; 32]> {
        self.persist_verified_shared_body(witness)?;
        self.verify_mixed_shared_body_end(witness)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn restore_verified_shared_checkpoint(
        &mut self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        working: LtfsIndex,
        source_proof: [u8; 32],
        after_view: [u8; 32],
    ) -> Result<()> {
        self.restore_verified_combined_checkpoint(
            plan,
            proof,
            working,
            source_proof,
            after_view,
            None,
        )
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn restore_verified_mixed_checkpoint(
        &mut self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        working: LtfsIndex,
        source_proof: [u8; 32],
        after_view: [u8; 32],
        start: u64,
        ordinary: &[(Extent, [u8; 32])],
    ) -> Result<()> {
        self.restore_verified_combined_checkpoint(
            plan,
            proof,
            working,
            source_proof,
            after_view,
            Some((start, ordinary)),
        )
    }

    #[cfg(feature = "fdb")]
    fn restore_verified_combined_checkpoint(
        &mut self,
        plan: &crate::managed_catalog::shared_records::SharedRecordPlan,
        proof: &crate::managed_catalog::shared_records::SharedRecordProof,
        working: LtfsIndex,
        source_proof: [u8; 32],
        after_view: [u8; 32],
        prefix: Option<(u64, &[(Extent, [u8; 32])])>,
    ) -> Result<()> {
        let current = crate::managed_catalog::ActiveIndexIdentity::from(
            self.verified_deferred_recovery_index_construct()?,
        );
        let last = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("共享接管缺少原索引"))?;
        if current != plan.index()
            || self.dirty
            || self.deferred_recovery.is_some()
            || self.recovery.dp.tail != recovery::TailKind::UnindexedData
            || self.recovery.restricted_reason().is_some()
            || !self.recovery.chain_ok
            || self.recovery.ip_ahead()
            || !self.index.unknown_elements.is_empty()
            || self
                .index
                .volume_lock_state
                .as_deref()
                .is_some_and(|value| value != "unlocked")
            || last.end_block.checked_add(1)
                != Some(prefix.map_or(plan.start_block(), |(start, _)| start))
            || self.p1_write_head != plan.end_block()
            || working.volume_uuid != self.index.volume_uuid
            || working.generation != self.index.generation
            || working.self_location != self.index.self_location
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&working)?
                != after_view
        {
            return Err(TapeError::ReadIntegrity("共享接管原正文或目录欠账不同"));
        }
        let mut ip_data = false;
        working.walk_files(|_, file| {
            ip_data |= file
                .extents
                .iter()
                .any(|extent| extent.partition == self.label.index_partition);
        });
        if ip_data {
            return Err(TapeError::ReadIntegrity("共享接管目录包含 IP 正文"));
        }
        let witness = self.verify_combined_checkpoint_body(
            plan,
            proof,
            plan.end_block(),
            prefix,
            None,
            None,
        )?;
        witness.check(self.device)?;
        self.working = working;
        self.writable = true;
        self.restricted_reason = None;
        self.dirty = true;
        self.deferred_recovery = Some(DeferredRecoveryState {
            source_proof,
            after_view,
            reservation: witness.reservation,
            device_epoch: witness.session,
            medium_token: witness.medium,
            physical_done: false,
            periodic_vcr: None,
            continuous: false,
            group_count: 1,
            next_group: None,
            execution_guard: witness.execution,
            guarded_handle: witness.guarded_handle,
        });
        Ok(())
    }

    /// Independent ordinary records use the established guarded drive lane,
    /// current PR and verified original extent bytes. The SG transport need
    /// not implement the shared-record opaque medium mutation protocol.
    #[cfg(feature = "fdb")]
    pub(crate) fn original_checkpoint_issue_fingerprint(
        &self,
        prepared: &PreparedDeferredCheckpoint,
        writer_epoch: u64,
    ) -> Result<[u8; 32]> {
        self.require_deferred_pending()?;
        let state = self.deferred_recovery.as_ref().expect("checked pending");
        if state.source_proof != prepared.source_proof
            || state.after_view != prepared.after_view
            || state.reservation != prepared.reservation()
        {
            return Err(TapeError::ReadIntegrity("原检查点发令来源改变"));
        }
        let witness = SharedBodyEnd {
            reservation: state.reservation,
            end_block: prepared.body_end,
            session: state.device_epoch,
            medium: state.medium_token,
            execution: state.execution_guard,
            guarded_handle: state.guarded_handle,
        };
        witness.check_original(self.device)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, state.reservation)?;
        witness.check_original(self.device)?;
        Ok(Sha256::new()
            .chain_update(b"tape-rs/original-checkpoint-issue/1")
            .chain_update(prepared.source_proof)
            .chain_update(prepared.after_view)
            .chain_update(state.reservation.0.to_be_bytes())
            .chain_update(writer_epoch.to_be_bytes())
            .chain_update(
                state
                    .execution_guard
                    .expect("checked execution")
                    .0
                    .to_be_bytes(),
            )
            .chain_update([u8::from(state.medium_token.is_some())])
            .chain_update(state.medium_token.unwrap_or([0; 32]))
            .chain_update(state.device_epoch.expect("checked session").to_be_bytes())
            .chain_update(state.guarded_handle.expect("checked handle").as_bytes())
            .finalize()
            .into())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_original_checkpoint_witness(
        &self,
        verified: &VerifiedDeferredCheckpoint,
    ) -> Result<()> {
        let state = self
            .deferred_recovery
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("原结清缺少物理核验来源"))?;
        if !state.physical_done
            || state.reservation != verified.reservation()
            || state.source_proof != verified.description().source_proof
            || state.after_view != verified.description().after_view
            || self.committed_construct != verified.description().dp
            || self.recovery.dp.eod != verified.dp_eod()
        {
            return Err(TapeError::ReadIntegrity("原结清物理核验来源改变"));
        }
        let witness = SharedBodyEnd {
            reservation: state.reservation,
            end_block: verified.dp_eod(),
            session: state.device_epoch,
            medium: state.medium_token,
            execution: state.execution_guard,
            guarded_handle: state.guarded_handle,
        };
        witness.check_original(self.device)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, state.reservation)?;
        witness.check_original(self.device)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn shared_checkpoint_issue_guard(
        &self,
        prepared: &PreparedDeferredCheckpoint,
    ) -> Result<DeferredSharedIssueGuard<'a>> {
        self.require_deferred_pending()?;
        let guard = self.deferred_shared_issue_guard()?;
        self.require_deferred_pending()?;
        let state = self.deferred_recovery.as_ref().expect("checked pending");
        if state.source_proof != prepared.source_proof
            || state.after_view != prepared.after_view
            || state.reservation != prepared.reservation()
            || state.execution_guard != Some(guard.execution)
            || state.guarded_handle != Some(guard.handle)
            || state.medium_token != guard.medium
            || state.device_epoch != Some(guard.original_session)
        {
            return Err(TapeError::ReadIntegrity("共享检查点发令来源改变"));
        }
        guard.check()?;
        Ok(guard)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn recover_verified_shared_checkpoint(
        &mut self,
        recorded: &crate::managed_catalog::RecordedDeferredCheckpoint,
        witness: &SharedBodyEnd,
    ) -> Result<VerifiedDeferredCheckpoint> {
        let _lane = self.device.pin_guarded_lane(witness.guarded_handle)?;
        witness.check(self.device)?;
        if witness.reservation != recorded.reservation()
            || witness.end_block != self.recovery.dp.eod
        {
            return Err(TapeError::ReadIntegrity("共享检查点恢复来源改变"));
        }
        self.recover_completed_deferred_checkpoint(recorded)
    }

    /// Re-check the original dispatcher (including the serving deadline)
    /// after the FDB reads. No tape command inside the transaction.
    #[cfg(feature = "fdb")]
    pub(crate) fn pin_checkpoint_end(
        &self,
        end: &SharedBodyEnd,
    ) -> Result<crate::scsi::transport::GuardedLaneScope<'_>> {
        let pin = self.device.pin_guarded_lane(end.guarded_handle)?;
        end.check(self.device)?;
        Ok(pin)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn shared_verified_checkpoint_witness(
        &self,
        verified: &VerifiedDeferredCheckpoint,
    ) -> Result<SharedBodyEnd> {
        let state = self
            .deferred_recovery
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("共享结清缺少物理核验来源"))?;
        if !state.physical_done
            || state.reservation != verified.reservation()
            || state.source_proof != verified.description().source_proof
            || state.after_view != verified.description().after_view
            || self.committed_construct != verified.description().dp
            || self.recovery.dp.eod != verified.dp_eod()
        {
            return Err(TapeError::ReadIntegrity("共享结清物理核验来源改变"));
        }
        let witness = SharedBodyEnd {
            reservation: state.reservation,
            end_block: verified.dp_eod(),
            session: state.device_epoch,
            medium: state.medium_token,
            execution: state.execution_guard,
            guarded_handle: state.guarded_handle,
        };
        witness.check(self.device)?;
        Ok(witness)
    }

    /// Shared forced settlement requires positive current VCR and both VCI
    /// values, even on a transport where ordinary maintenance allows absent MAM.
    #[cfg(feature = "fdb")]
    pub(crate) fn verify_shared_checkpoint_vci(
        &self,
        plan: &DeferredCheckpointDescription,
        dp_eod: u64,
        witness: &SharedBodyEnd,
    ) -> Result<()> {
        witness.check(self.device)?;
        let guard = self.deferred_shared_issue_guard()?;
        witness.check(self.device)?;
        let reservation = self.shared_recovery_reservation()?;
        if witness.reservation != reservation
            || witness.end_block != dp_eod
            || witness.execution != Some(guard.execution)
            || witness.guarded_handle != Some(guard.handle)
            || witness.medium != guard.medium
            || witness.session != Some(guard.original_session)
        {
            return Err(TapeError::ReadIntegrity("共享结清原物理核验通道改变"));
        }
        let dp = self
            .recovery
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("共享结清缺少 DP Full"))?;
        let ip = self
            .recovery
            .ip
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("共享结清缺少 IP Full"))?;
        let ip_generation = if plan.updates_ip() {
            if ip.construct_sha256 != plan.ip_sha256 || ip.index.generation != plan.dp.generation {
                return Err(TapeError::ReadIntegrity("共享结清实际 IP Full 不同"));
            }
            plan.dp.generation
        } else {
            let proof = plan
                .incremental_proof
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("共享 DP Full 缺少原保留 IP"))?;
            if self.retained_deferred_ip() != Some(proof.retained_ip)
                || ip.index.update_time != proof.ip_update_time
                || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&self.index)?
                    != proof.materialized_sha256
            {
                return Err(TapeError::ReadIntegrity(
                    "共享 DP Full 原保留 IP 或目录不同",
                ));
            }
            proof.retained_ip.generation
        };
        if self.committed_construct != plan.dp
            || self.recovery.dp.eod != dp_eod
            || dp.end_block.checked_add(1) != Some(dp_eod)
            || ip.end_block.checked_add(1) != Some(self.recovery.ip.eod)
            || ip.index.volume_uuid != plan.dp.volume_uuid
            || ip.start_block != P0_INDEX_BLOCK
            || ip.index.incremental
            || self.recovery.dp.tail != recovery::TailKind::Complete
            || self.recovery.ip.tail != recovery::TailKind::Complete
            || !self.recovery.append_ok
        {
            return Err(TapeError::ReadIntegrity("共享结清实际 DP/IP Full 不同"));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(&guard, reservation)?;
        let mam = Mam::with_partition(&guard, 0);
        let vcr = mam
            .read_vcr_deferred()?
            .filter(|vcr| super::mam::vcr_is_valid(vcr))
            .ok_or(TapeError::ReadIntegrity("共享结清缺少有效 VCR"))?;
        for (partition, generation, block) in [
            (0, ip_generation, P0_INDEX_BLOCK),
            (1, plan.dp.generation, plan.dp.location.start_block),
        ] {
            let vci = Mam::with_partition(&guard, partition)
                .read_vci_deferred()?
                .ok_or(TapeError::ReadIntegrity("共享结清缺少原 VCI"))?;
            if !super::mam::vcr_matches(&vci.vcr, &vcr)
                || vci.volume_uuid != plan.dp.volume_uuid
                || vci.generation != generation
                || vci.block != block
            {
                return Err(TapeError::ReadIntegrity("共享结清 VCI 与原索引不同"));
            }
        }
        if !mam
            .read_vcr_deferred()?
            .is_some_and(|current| super::mam::vcr_matches(&current, &vcr))
        {
            return Err(TapeError::ReadIntegrity("共享结清 VCR 改变"));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(&guard, reservation)?;
        guard.check()
    }

    /// Validate the exact body-only witness immediately before its immutable
    /// FDB registration. No index or mutating command is issued here.
    #[cfg(feature = "fdb")]
    pub(crate) fn verify_deferred_shared_body_end(
        &self,
        end: &mut SharedBodyEnd,
    ) -> Result<[u8; 32]> {
        self.verify_mixed_shared_body_end(end)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_mixed_shared_body_witness(&self, end: &SharedBodyEnd) -> Result<()> {
        // At registration boundaries, recheck the live grant without sending
        // PR or any other CDB. The original lane remains pinned by the caller.
        let _lane = self.device.pin_guarded_lane(end.guarded_handle)?;
        end.check(self.device)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn verify_mixed_shared_body_end(&self, end: &mut SharedBodyEnd) -> Result<[u8; 32]> {
        end.check(self.device)?;
        let _lane = self.device.pin_guarded_lane(end.guarded_handle)?;
        if self.reservation_guard != Some(end.reservation)
            || self.p1_write_head != end.end_block
            || !self.dirty
        {
            return Err(TapeError::ReadIntegrity("延迟共享正文实际末块或预留不同"));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, end.reservation)?;
        end.check(self.device)?;
        self.drive.deferred_locate(1, None)?;
        end.session = end.session.and_then(|epoch| epoch.checked_add(1));
        end.check(self.device)?;
        self.drive.deferred_position(1, end.end_block)?;
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, end.reservation)?;
        end.check(self.device)?;
        let (round, node) = end.execution.expect("checked execution");
        let domain = if end.medium.is_some() {
            b"tape-rs/deferred-shared-body-end/1".as_slice()
        } else {
            b"tape-rs/deferred-shared-body-end-sg/1".as_slice()
        };
        Ok(Sha256::new()
            .chain_update(domain)
            .chain_update(end.reservation.0.to_be_bytes())
            .chain_update(end.end_block.to_be_bytes())
            .chain_update(end.session.expect("checked session").to_be_bytes())
            .chain_update(end.medium.as_ref().map_or(&[][..], |m| m.as_slice()))
            .chain_update(round.to_be_bytes())
            .chain_update((node as u64).to_be_bytes())
            .chain_update(end.guarded_handle.expect("checked handle").as_bytes())
            .finalize()
            .into())
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn shared_recovery_reservation(
        &self,
    ) -> Result<crate::scsi::reservation::ReservationKey> {
        self.reservation_guard
            .ok_or(TapeError::ReadIntegrity("共享记录恢复缺少设备预留"))
    }

    /// Verify the entire original shared body, including its physical padding,
    /// against a previously confirmed S4. No mutating command is permitted.
    #[cfg(feature = "fdb")]
    pub(crate) fn verify_shared_s4_readback(
        &mut self,
        pending: &crate::managed_catalog::shared_records::PendingSharedRecords,
        current: crate::managed_catalog::ActiveIndexIdentity,
        eod: u64,
    ) -> Result<()> {
        let reservation = self.shared_recovery_reservation()?;
        let medium = self.device.medium_change_token();
        let execution = self.device.execution_guard();
        let guarded_handle = self.device.guarded_handle_id();
        if medium.is_none()
            || execution.is_none()
            || guarded_handle.is_none()
            || self.device.session_epoch().is_none()
        {
            return Err(TapeError::ReadIntegrity("共享 S4 恢复缺少介质连续性"));
        }
        let plan = pending.plan();
        if crate::managed_catalog::ActiveIndexIdentity::from(
            self.verified_committed_index_construct()?,
        ) != current
            || current.volume_uuid != plan.index().volume_uuid
            || current.location.start_block != plan.end_block() + 1
            || eod <= current.location.start_block
            || self.p1_write_head != eod
            || self.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
        {
            return Err(TapeError::ReadIntegrity("共享 S4 恢复索引或卷尾不同"));
        }
        let label = read_label_only(self.device)?;
        if label.volume_uuid != self.label.volume_uuid
            || label.blocksize != self.label.blocksize
            || label.data_partition != self.label.data_partition
        {
            return Err(TapeError::ReadIntegrity("共享 S4 恢复实际介质标签不同"));
        }
        self.verified_committed_raw_dp_index()?;
        for member in plan.members() {
            let path = member
                .intent()
                .ltfs_path()
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            if self.index.find_file(&path).map(|f| f.extents.as_slice()) != Some(member.extents()) {
                return Err(TapeError::ReadIntegrity("共享 S4 恢复文件范围不同"));
            }
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        self.drive.deferred_locate(1, None)?;
        let mut witness = SharedBodyEnd {
            reservation,
            end_block: eod,
            session: self.device.session_epoch(),
            medium,
            execution,
            guarded_handle,
        };
        witness.check(self.device)?;
        self.drive.deferred_position(1, eod)?;
        witness.check(self.device)?;
        self.drive.deferred_locate(1, Some(plan.start_block()))?;
        witness.session = self.device.session_epoch();
        self.drive.deferred_position(1, plan.start_block())?;
        witness.check(self.device)?;
        let mut buffer = crate::scsi::buffer::TransferBuffer::new(self.block_size as usize);
        for (offset, (length, digest)) in pending.proof().records().iter().enumerate() {
            let bytes = &mut buffer.as_mut_slice()[..*length];
            self.drive.deferred_read_record(bytes)?;
            self.drive
                .deferred_position(1, plan.start_block() + offset as u64 + 1)?;
            if <[u8; 32]>::from(Sha256::digest(bytes)) != *digest {
                return Err(TapeError::ReadIntegrity("共享 S4 恢复记录摘要不同"));
            }
            witness.check(self.device)?;
        }
        self.drive.deferred_locate(1, None)?;
        witness.session = self.device.session_epoch();
        crate::scsi::reservation::verify_holder_without_ua_retry(self.device, reservation)?;
        self.drive.deferred_position(1, eod)?;
        witness.check(self.device)
    }

    /// Retain the same exclusive physical append session across the FDB
    /// handoff. A reset or media change while sealing the batch freezes it.
    #[cfg(all(feature = "fdb", any(test, feature = "hardware-fault-tests")))]
    pub(crate) fn commit_shared_records(
        &mut self,
        end: SharedBodyEnd,
    ) -> Result<(CommittedIndexConstruct, u64)> {
        let result = (|| {
            self.ensure_writable()?;
            end.check(self.device)?;
            let _lane = self.device.pin_guarded_lane(end.guarded_handle)?;
            if self.reservation_guard != Some(end.reservation)
                || self.p1_write_head != end.end_block
            {
                return Err(TapeError::ReadIntegrity("共享记录原正文屏障会话改变"));
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, end.reservation)?;
            self.drive.deferred_position(1, end.end_block)?;
            end.check(self.device)?;
            // Shared S4 uses the existing strict Full DP construct path.
            let result = self.commit_inner_expected(false, false, false, None, Some(end));
            self.finish_commit(result)?;
            Ok((self.committed_construct, self.p1_write_head))
        })();
        if let Err(error) = &result {
            self.freeze_after_commit_failure("shared_s4", error);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn register_appended_file(
        &mut self,
        path: &str,
        start_block: u64,
        byte_count: u64,
        xattrs: &[(&str, &str)],
        preserved: Option<&FileMetadata>,
        md5: Option<Md5>,
        sha256: Option<Sha256>,
    ) -> Result<u64> {
        let extents = if byte_count > 0 {
            vec![Extent {
                partition: self.label.data_partition,
                start_block,
                byte_offset: 0,
                byte_count,
                file_offset: 0,
            }]
        } else {
            Vec::new()
        };
        self.register_appended_extents(path, extents, byte_count, xattrs, preserved, md5, sha256)
    }

    #[allow(clippy::too_many_arguments)]
    fn register_appended_extents(
        &mut self,
        path: &str,
        extents: Vec<Extent>,
        byte_count: u64,
        xattrs: &[(&str, &str)],
        preserved: Option<&FileMetadata>,
        md5: Option<Md5>,
        sha256: Option<Sha256>,
    ) -> Result<u64> {
        let start_block = extents
            .first()
            .map_or(self.p1_write_head, |extent| extent.start_block);
        self.working.highest_file_uid += 1;
        let uid = self.working.highest_file_uid;
        let now = crate::ltfs::label::ltfs_time_now();
        let meta = preserved.map_or_else(
            || NodeMeta {
                readonly: false,
                creation_time: now.clone(),
                change_time: now.clone(),
                modify_time: now.clone(),
                access_time: now.clone(),
                backup_time: now,
                file_uid: uid,
            },
            |m| NodeMeta {
                file_uid: uid,
                ..m.meta.clone()
            },
        );
        let (dir_parts, file_name) = split_path(path)?;
        let dir = ensure_dir(
            &mut self.working.root,
            &mut self.working.highest_file_uid,
            &dir_parts,
        );
        // 同名文件去重（覆盖）
        dir.files.retain(|f| f.name != file_name);
        let mut node = FileNode {
            name: file_name.to_string(),
            length: byte_count,
            meta,
            extents,
            xattrs: preserved.map(|m| m.xattrs.clone()).unwrap_or_default(),
            ..Default::default()
        };
        for (key, value) in xattrs {
            node.set_xattr(key, value);
        }
        // 内容哈希记在扩展属性里（附录 F.3）。放在调用方属性之后，
        // 保证哈希总是按实际写入内容计算；没算的那种也不接受调用方给的值。
        node.xattrs
            .retain(|x| x.key != XATTR_MD5 && x.key != XATTR_SHA256);
        if let Some(h) = md5 {
            node.set_xattr(XATTR_MD5, &hex(&h.finalize()));
        }
        if let Some(h) = sha256 {
            node.set_xattr(XATTR_SHA256, &hex(&h.finalize()));
        }
        dir.files.push(node);

        self.dirty = true;
        info!(
            "追加 {}: {} 字节 @ P1 block {}",
            path, byte_count, start_block
        );
        Ok(byte_count)
    }

    /// LE 普通 sync：将完整索引追加到 DP，保留 IP 检查点到清洁卸载时更新。
    /// 成功后新目录可从 DP 恢复；不意味着 IP 已追平。
    pub fn sync(&mut self) -> Result<()> {
        self.reject_deferred_ordinary()?;
        self.commit_mode(false, false)
    }

    /// IP 尚未包含当前完整视图，清洁卸载前需要检查点。
    pub fn needs_checkpoint(&self) -> bool {
        self.dirty
            || self.index.incremental
            || self
                .last_ip
                .is_none_or(|(generation, _)| generation != self.index.generation)
    }

    /// 显式双分区检查点；保留原 commit API 的归档语义。
    /// 普通 I/O 同步使用 sync()，卸载时才保证 IP 追平。
    pub fn commit(&mut self) -> Result<()> {
        self.reject_deferred_ordinary()?;
        if !self.dirty && !self.index.incremental && self.needs_checkpoint() {
            self.ensure_writable()?;
            let result = self.checkpoint_existing();
            return self.finish_commit(result);
        }
        if self.index.incremental {
            self.dirty = true;
        }
        self.commit_mode(false, true)
    }

    /// LTFS 2.5 提交：通常只追加 DP 增量；连续 5 份（或较小恢复预算）后写 DP Full。
    /// 清洁卸载也会写 Full 检查点，计数跨重新挂载保留。
    pub fn commit_incremental(&mut self) -> Result<()> {
        self.reject_deferred_ordinary()?;
        if !self.dirty {
            return Ok(());
        }
        if self.index.self_location.partition != self.label.data_partition {
            return self.commit();
        }
        if self.incremental_depth >= self.incremental_limit {
            // Full已经截断增量重放链；与普通sync一样留在DP，IP在卸载检查点追平。
            return self.sync();
        }
        self.commit_mode(true, false)
    }

    /// 同卷批次同步：增量至少节省一个索引块时使用增量，否则直接追加 DP Full。
    /// 保留增量链预算、持久化屏障及 VCI；普通批次不切换到 IP。
    pub fn sync_batch(&mut self) -> Result<()> {
        self.reject_deferred_ordinary()?;
        if !self.dirty
            || self.index.self_location.partition != self.label.data_partition
            || self.incremental_depth >= self.incremental_limit
        {
            return self.commit_incremental();
        }
        self.ensure_writable()?;
        let result = self.commit_inner(true, false, true);
        self.finish_commit(result)
    }

    fn commit_mode(&mut self, incremental: bool, checkpoint: bool) -> Result<()> {
        if !self.dirty {
            debug!("commit: nothing to do");
            return Ok(());
        }
        self.ensure_writable()?;
        let result = self.commit_inner(incremental, checkpoint, false);
        self.finish_commit(result)
    }

    fn finish_commit<T>(
        &mut self,
        result: std::result::Result<T, (&'static str, TapeError)>,
    ) -> Result<T> {
        match result {
            Ok(value) => Ok(value),
            Err((stage, err)) => {
                self.freeze_after_commit_failure(stage, &err);
                Err(TapeError::CommitFailed {
                    stage: stage.to_string(),
                    source: Box::new(err),
                })
            }
        }
    }

    /// S1—S6 的设备步骤，返回失败阶段以便分类：
    /// `locate` / `opening_fm`（尚未写索引，数据仍在但本卷冻结）、
    /// `index_records` / `closing_fm`（索引残缺，结果未定）、
    /// `index_partition` / `barrier` / `vci`（DP 索引可能已完整，结果未定）。
    fn commit_inner(
        &mut self,
        incremental: bool,
        checkpoint: bool,
        adaptive: bool,
    ) -> std::result::Result<(), (&'static str, TapeError)> {
        self.commit_inner_expected(incremental, checkpoint, adaptive, None, None)
            .map(|_| ())
    }

    fn commit_inner_expected(
        &mut self,
        mut incremental: bool,
        checkpoint: bool,
        adaptive: bool,
        expected: Option<&PreparedDeferredCheckpoint>,
        mut shared: Option<SharedBodyEnd>,
    ) -> std::result::Result<Option<Bytes>, (&'static str, TapeError)> {
        let strict_shared = shared.is_some();
        let original_handle = shared.as_ref().and_then(|w| w.guarded_handle);
        #[cfg(feature = "fdb")]
        let original_handle = original_handle.or_else(|| {
            expected
                .and(self.deferred_recovery.as_ref())
                .and_then(|state| state.guarded_handle)
        });
        let _lane = original_handle
            .map(|id| self.device.pin_guarded_lane(Some(id)))
            .transpose()
            .map_err(|e| ("guard_pre", e))?;
        let check_lane = |stage| {
            if original_handle.is_some() && self.device.guarded_handle_id() != original_handle {
                return Err((stage, TapeError::ReadIntegrity("原设备执行通道已改变")));
            }
            Ok(())
        };
        let check_shared = |witness: &Option<SharedBodyEnd>, stage| {
            check_lane(stage)?;
            witness
                .as_ref()
                .map_or(Ok(()), |w| w.check(self.device))
                .map_err(|e| (stage, e))
        };
        let advance_shared = |witness: &mut Option<SharedBodyEnd>, stage, opcode| {
            check_lane(stage)?;
            witness
                .as_mut()
                .map_or(Ok(()), |w| w.advance(self.device, opcode))
                .map_err(|e| (stage, e))
        };
        check_shared(&shared, "guard_pre")?;
        // 回指指向 DP 上的前一份 Full（LTFS 2.5.1 §5.4.3）；旧版本曾误指向 IP。
        // 动带之前先自检；失败时介质未被触碰，但为了语义统一仍按提交失败冻结。
        if let Some(key) = self.reservation_guard {
            if expected.is_some() || strict_shared {
                crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
            } else {
                crate::scsi::reservation::verify_holder(self.device, key)
            }
            .map_err(|e| ("guard_pre", e))?;
        }
        if let Some(plan) = expected {
            if incremental != plan.dp.incremental
                || adaptive
                || checkpoint != plan.updates_ip()
                || self.committed_construct != plan.base
                || self.p1_write_head != plan.body_end
            {
                return Err((
                    "plan",
                    TapeError::Refused {
                        reason: "原延迟索引检查点基线或卷尾不同".into(),
                    },
                ));
            }
            self.verify_checkpoint_eod().map_err(|e| ("plan", e))?;
        }
        let p1_index_block = self
            .p1_write_head
            .checked_add(1)
            .ok_or_else(|| ("encode", TapeError::Ltfs("索引位置溢出".into())))?;
        let location = IndexLocation {
            partition: self.label.data_partition,
            start_block: p1_index_block,
        };
        let update_time = expected
            .map(|plan| plan.update_time.clone())
            .unwrap_or_else(crate::ltfs::label::ltfs_time_now);
        initialize_index_construct(
            &mut self.working,
            self.last_dp_index,
            self.last_dp_incremental,
            location,
            update_time,
            incremental,
        )
        .map_err(|e| ("encode", e))?;
        if expected.is_none() && !strict_shared {
            self.begin_dp_index_construct()?;
        }
        let xml = if incremental {
            let delta = self
                .working
                .incremental_since(&self.index)
                .and_then(|index| index.to_xml())
                .map_err(|e| ("encode", e))?;
            if adaptive {
                let block_size = self.block_size as usize;
                let budget = delta.len().div_ceil(block_size).saturating_mul(block_size);
                self.working.incremental = false;
                if self
                    .working
                    .xml_fits_within(budget)
                    .map_err(|e| ("encode", e))?
                {
                    incremental = false;
                    self.working.to_xml().map_err(|e| ("encode", e))?
                } else {
                    self.working.incremental = true;
                    delta
                }
            } else {
                delta
            }
        } else {
            self.working.to_xml().map_err(|e| ("encode", e))?
        };
        let construct_sha256 = Sha256::digest(&xml).into();
        let prepared_ip = if let Some(plan) = expected {
            let candidate = CommittedIndexConstruct {
                volume_uuid: self.working.volume_uuid,
                generation: self.working.generation,
                location: self.working.self_location,
                sha256: construct_sha256,
                incremental,
            };
            let ip = if checkpoint {
                Some(
                    full_ip_xml(
                        &self.working,
                        self.label.index_partition,
                        self.label.data_partition,
                        p1_index_block,
                    )
                    .map_err(|e| ("encode", e))?,
                )
            } else {
                None
            };
            let ip_sha = ip
                .as_ref()
                .map_or([0; 32], |xml| Sha256::digest(xml).into());
            if candidate != plan.dp || ip_sha != plan.ip_sha256 {
                return Err((
                    "plan",
                    TapeError::Refused {
                        reason: "原延迟索引检查点构造指纹不同".into(),
                    },
                ));
            }
            ip
        } else {
            None
        };
        // The deferred path validates the sealed exact constructs before
        // opening the new DP index. The existing path retains its ordering.
        let strict = expected.is_some() || strict_shared;
        if strict {
            self.drive
                .deferred_position(1, self.p1_write_head)
                .map_err(|e| ("locate", e))?;
            #[cfg(feature = "fdb")]
            if self.deferred_recovery.as_ref().is_some_and(|state| {
                state.medium_token != self.device.medium_change_token()
                    || state.execution_guard != self.device.execution_guard()
                    || state.guarded_handle != self.device.guarded_handle_id()
            }) {
                return Err((
                    "opening_fm",
                    TapeError::ReadIntegrity("延迟索引开始写入前原设备状态改变"),
                ));
            }
            #[cfg(feature = "fdb")]
            if let Some(eod) = self.paged_checkpoint_eod.take() {
                eod.check(self.device).map_err(|e| ("opening_fm", e))?;
            }
            check_shared(&shared, "opening_fm")?;
            self.drive
                .deferred_filemark(1, true)
                .map_err(|e| ("opening_fm", e))?;
            advance_shared(
                &mut shared,
                "opening_fm",
                crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
            )?;
        }
        let blocks_written = if strict {
            for chunk in xml.chunks(self.block_size as usize) {
                check_shared(&shared, "index_records")?;
                self.drive
                    .deferred_write_record(chunk)
                    .map_err(|e| ("index_records", e))?;
                advance_shared(
                    &mut shared,
                    "index_records",
                    crate::scsi::cdb::opcode::WRITE_6,
                )?;
            }
            xml.len().div_ceil(self.block_size as usize)
        } else {
            write_bytes_in_blocks(&self.drive, &xml, self.block_size as usize)
                .map_err(|e| ("index_records", e))?
        };
        check_shared(&shared, "closing_fm")?;
        if strict {
            self.drive.deferred_filemark(1, false)
        } else {
            self.drive.write_filemark(1)
        }
        .map_err(|e| ("closing_fm", e))?;
        advance_shared(
            &mut shared,
            "closing_fm",
            crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
        )?;
        self.p1_write_head = p1_index_block + blocks_written as u64 + 1;
        if strict {
            self.drive
                .deferred_position(1, self.p1_write_head)
                .map_err(|e| ("closing_fm", e))?;
        }

        #[cfg(feature = "fdb")]
        // A combined deferred Full must make its DP construct durable
        // before crossing to IP, including after a cold body verification.
        if strict && checkpoint && self.deferred_recovery.is_some() {
            let key = self.reservation_guard.expect("checked deferred plan");
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
                .map_err(|e| ("dp_barrier", e))?;
            check_lane("dp_barrier")?;
            self.drive
                .deferred_body_barrier()
                .map_err(|e| ("dp_barrier", e))?;
            check_lane("dp_barrier")?;
            let expected_medium = self.device.medium_change_token();
            self.drive
                .deferred_position(1, self.p1_write_head)
                .map_err(|e| ("dp_barrier", e))?;
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
                .map_err(|e| ("dp_barrier", e))?;
            if expected_medium != self.device.medium_change_token() {
                return Err((
                    "dp_barrier",
                    TapeError::ReadIntegrity("连续 DP 屏障核验期间介质状态改变"),
                ));
            }
        }
        check_lane("index_partition")?;
        if checkpoint {
            if let Some(ip) = prepared_ip {
                #[cfg(feature = "fdb")]
                if let Some(pending) = expected.and_then(|p| p.before_overwrite.as_ref()) {
                    self.check_home_ip_before_overwrite(pending)
                        .map_err(|e| ("original_ip", e))?;
                    check_lane("original_ip")?;
                }
                self.write_ip_xml(&ip, true)?;
            } else {
                self.write_ip_index(p1_index_block)?;
            }
        }

        // —— 屏障前自检：设备报告的预留持有者必须仍是本轮的键 —— //
        // 预留可能在不知情时丢失（驱动器复位且未启用跨断电保持）；把这个窗口限制在一次提交之内。
        if let Some(key) = self.reservation_guard {
            if strict {
                crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
            } else {
                crate::scsi::reservation::verify_holder(self.device, key)
            }
            .map_err(|e| ("guard", e))?;
        }

        check_shared(&shared, "barrier")?;
        // —— S4：最终屏障（D01 保守候选）；§10.3：读 VCR → 写全部分区 VCI —— //
        if strict {
            self.drive.deferred_body_barrier()
        } else {
            self.drive.write_filemark(0)
        }
        .map_err(|e| ("barrier", e))?;
        advance_shared(
            &mut shared,
            "barrier",
            crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
        )?;
        check_lane("vci")?;
        let vcr = self
            .write_vci_all_mode(p1_index_block, checkpoint, strict, shared.as_mut())
            .map_err(|e| ("vci", e))?;
        let (deferred_vcr, _append_vcr) = if strict { (vcr, None) } else { (None, vcr) };
        #[cfg(feature = "fdb")]
        {
            self.commit_vcr = _append_vcr.filter(|_| !checkpoint);
            self.append_witness = None;
        }
        if strict {
            let key = self.reservation_guard.ok_or_else(|| {
                (
                    "guard_post",
                    TapeError::Refused {
                        reason: "原延迟索引检查点缺少预留".into(),
                    },
                )
            })?;
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
                .map_err(|e| ("guard_post", e))?;
        }

        check_shared(&shared, "guard_post")?;
        if let Some(witness) = shared.as_mut() {
            // LOCATE EOD is an expected session change, never a medium change.
            self.drive
                .deferred_locate(1, None)
                .map_err(|e| ("eod", e))?;
            witness.session = self.device.session_epoch();
            witness.check(self.device).map_err(|e| ("eod", e))?;
            self.drive
                .deferred_position(1, self.p1_write_head)
                .map_err(|e| ("eod", e))?;
            crate::scsi::reservation::verify_holder_without_ua_retry(
                self.device,
                witness.reservation,
            )
            .map_err(|e| ("eod", e))?;
            witness.check(self.device).map_err(|e| ("eod", e))?;
        }

        // —— S5：发布已提交视图 —— //
        self.dirty = false;
        if incremental {
            self.last_dp_incremental = Some(self.working.self_location);
            self.incremental_depth += 1;
        } else {
            self.last_dp_index = Some(self.working.self_location);
            self.last_dp_incremental = None;
            self.incremental_depth = 0;
            self.recovery.last_dp_full_time = Some(self.working.update_time.clone());
        }
        if checkpoint {
            self.last_ip = Some((self.working.generation, P0_INDEX_BLOCK));
        }
        self.working.materialized = incremental;
        self.index = self.working.clone();
        self.committed_construct = CommittedIndexConstruct {
            volume_uuid: self.index.volume_uuid,
            generation: self.index.generation,
            location: self.index.self_location,
            sha256: construct_sha256,
            incremental,
        };
        info!(
            "commit: gen {} @ DP {}, incremental={}, index_bytes={}, IP checkpoint={}",
            self.working.generation,
            p1_index_block,
            incremental,
            xml.len(),
            checkpoint
        );
        Ok(deferred_vcr)
    }

    fn begin_dp_index_construct(&self) -> std::result::Result<(), (&'static str, TapeError)> {
        self.drive
            .locate_if_needed(1, self.p1_write_head)
            .map_err(|e| ("locate", e))?;
        self.drive
            .write_filemark_immediate(1)
            .map_err(|e| ("opening_fm", e))?;
        Ok(())
    }

    fn write_ip_index(
        &self,
        p1_index_block: u64,
    ) -> std::result::Result<(), (&'static str, TapeError)> {
        let xml = full_ip_xml(
            &self.working,
            self.label.index_partition,
            self.label.data_partition,
            p1_index_block,
        )
        .map_err(|e| ("encode", e))?;
        self.write_ip_xml(&xml, false)
    }

    fn write_ip_xml(
        &self,
        xml: &[u8],
        strict: bool,
    ) -> std::result::Result<(), (&'static str, TapeError)> {
        if strict {
            let key = self.reservation_guard.ok_or_else(|| {
                (
                    "index_partition",
                    TapeError::Refused {
                        reason: "原延迟索引检查点缺少预留".into(),
                    },
                )
            })?;
            crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
                .map_err(|e| ("index_partition", e))?;
            self.drive.deferred_locate(0, Some(P1_DATA_START))
        } else {
            self.drive.locate(0, P1_DATA_START, true)
        }
        .map_err(|e| ("index_partition", e))?;
        // 保留 append-only 保护，仅授权已核验 IP 起点的这一次覆盖。
        // 不重放失败的 WRITE/FM，不授权 FORMAT，也不更改设备 write mode。
        if (if strict {
            self.drive.deferred_append_only_mode()
        } else {
            self.drive.append_only_mode()
        })
        .map_err(|e| ("index_partition", e))?
        {
            let key = self.reservation_guard.ok_or_else(|| {
                (
                    "index_partition",
                    TapeError::Refused {
                        reason: "append-only设备重写IP需要已核验PR guard".into(),
                    },
                )
            })?;
            if strict {
                crate::scsi::reservation::verify_holder_without_ua_retry(self.device, key)
            } else {
                crate::scsi::reservation::verify_holder(self.device, key)
            }
            .map_err(|e| ("index_partition", e))?;
            if strict {
                self.check_deferred_handle()
                    .map_err(|e| ("index_partition", e))?;
                self.drive
                    .deferred_allow_overwrite_current(0, P1_DATA_START)
            } else {
                self.drive.allow_overwrite_current(0, P1_DATA_START)
            }
            .map_err(|e| ("index_partition", e))?;
        }
        if strict {
            self.drive
                .deferred_position(0, P1_DATA_START)
                .map_err(|e| ("index_partition", e))?;
            self.check_deferred_handle()
                .map_err(|e| ("index_partition", e))?;
            self.drive
                .deferred_filemark(1, true)
                .map_err(|e| ("index_partition", e))?;
            for chunk in xml.chunks(self.block_size as usize) {
                self.check_deferred_handle()
                    .map_err(|e| ("index_partition", e))?;
                self.drive
                    .deferred_write_record(chunk)
                    .map_err(|e| ("index_partition", e))?;
            }
            self.check_deferred_handle()
                .map_err(|e| ("index_partition", e))?;
            self.drive
                .deferred_filemark(1, false)
                .map_err(|e| ("index_partition", e))?;
            self.drive
                .deferred_position(
                    0,
                    P0_INDEX_BLOCK + xml.len().div_ceil(self.block_size as usize) as u64 + 1,
                )
                .map_err(|e| ("index_partition", e))?;
            self.check_deferred_handle()
                .map_err(|e| ("index_partition", e))?;
        } else {
            self.drive
                .write_filemark_immediate(1)
                .map_err(|e| ("index_partition", e))?;
            write_bytes_in_blocks(&self.drive, xml, self.block_size as usize)
                .map_err(|e| ("index_partition", e))?;
            self.drive
                .write_filemark(1)
                .map_err(|e| ("index_partition", e))?;
        }
        Ok(())
    }

    /// DP Full 已持久化时，只复制同代索引到 IP，不制造新 DP generation。
    fn checkpoint_existing(&mut self) -> std::result::Result<(), (&'static str, TapeError)> {
        if let Some(key) = self.reservation_guard {
            crate::scsi::reservation::verify_holder(self.device, key)
                .map_err(|e| ("guard_pre", e))?;
        }
        let block = self.index.self_location.start_block;
        self.write_ip_index(block)?;
        if let Some(key) = self.reservation_guard {
            crate::scsi::reservation::verify_holder(self.device, key).map_err(|e| ("guard", e))?;
        }
        self.drive.write_filemark(0).map_err(|e| ("barrier", e))?;
        self.write_vci_all(block, true).map_err(|e| ("vci", e))?;
        self.last_ip = Some((self.index.generation, P0_INDEX_BLOCK));
        Ok(())
    }

    /// 卸载：保证写回并倒带。调用后 Volume 被消费。
    pub fn unmount(mut self) -> Result<()> {
        self.reject_deferred_ordinary()?;
        if self.needs_checkpoint() && self.writable {
            self.commit()?;
        }
        self.drive.rewind()?;
        Ok(())
    }
}

/// Guarded latency of full fixed batches after startup. Excludes partial
/// records, mode changes and the short tail. Never used as recovery proof.
#[cfg(feature = "fdb")]
#[derive(Default)]
struct FixedWriteTiming {
    count: u64,
    elapsed: std::time::Duration,
    slow: u64,
    longest_index: u64,
    longest: std::time::Duration,
}

#[cfg(feature = "fdb")]
impl FixedWriteTiming {
    fn record(&mut self, index: u64, elapsed: std::time::Duration) {
        self.count += 1;
        self.elapsed += elapsed;
        self.slow += u64::from(elapsed >= std::time::Duration::from_millis(90));
        if self.count == 1 || elapsed > self.longest {
            self.longest = elapsed;
            self.longest_index = index;
        }
    }
}

/// Use a fixed transfer only when there are at least four complete batches
/// to amortize block-mode setup and restoration. The override sets a cap.
#[cfg(feature = "fdb")]
pub(crate) fn managed_write_batch_bytes(
    record_bytes: u32,
    length: u64,
    batch_cap_mib: usize,
) -> Option<usize> {
    use crate::tape::commands::BATCH_RECORD_BYTES;
    if record_bytes as usize != BATCH_RECORD_BYTES {
        return None;
    }
    [8, 4, 2]
        .into_iter()
        .filter(|mib| *mib <= batch_cap_mib)
        .map(|mib| mib << 20)
        .find(|bytes| length >= (4 * bytes) as u64)
}

pub(crate) trait BlockSource {
    fn next_block(&mut self) -> Result<Option<&[u8]>>;

    #[cfg(feature = "fdb")]
    fn fill_fixed_batch(
        &mut self,
        buffer: &mut crate::scsi::buffer::TransferBuffer,
        used: usize,
        record_bytes: usize,
    ) -> Result<()> {
        for record in buffer.as_mut_slice()[..used].chunks_exact_mut(record_bytes) {
            let block = self
                .next_block()?
                .ok_or_else(|| TapeError::Ltfs("上传正文在固定块批次中提前结束".into()))?;
            if block.len() != record.len() {
                return Err(TapeError::InvalidResponse {
                    expected: record.len(),
                    actual: block.len(),
                });
            }
            record.copy_from_slice(block);
        }
        Ok(())
    }
}

struct SliceBlocks<'a>(std::slice::Chunks<'a, u8>);

impl BlockSource for SliceBlocks<'_> {
    fn next_block(&mut self) -> Result<Option<&[u8]>> {
        Ok(self.0.next())
    }
}

struct StreamBlocks<'a, R> {
    reader: &'a mut R,
    buffer: crate::scsi::buffer::TransferBuffer,
}

impl<R: Read> BlockSource for StreamBlocks<'_, R> {
    fn next_block(&mut self) -> Result<Option<&[u8]>> {
        let buf = self.buffer.as_mut_slice();
        let mut filled = 0;
        while filled < buf.len() {
            match self.reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok((filled != 0).then_some(&buf[..filled]))
    }

    #[cfg(feature = "fdb")]
    fn fill_fixed_batch(
        &mut self,
        buffer: &mut crate::scsi::buffer::TransferBuffer,
        used: usize,
        _record_bytes: usize,
    ) -> Result<()> {
        // An admitted fixed batch consists entirely of full records. Read
        // directly into the aligned device buffer, with no intermediate record copy.
        self.reader.read_exact(&mut buffer.as_mut_slice()[..used])?;
        Ok(())
    }
}

// ---------- 辅助函数 ----------

pub(crate) fn partition_char_to_num(c: char, partitions: [char; 2]) -> Result<u8> {
    if partitions[0] == partitions[1] {
        return Err(TapeError::Ltfs("卷标 partition 映射重复".into()));
    }
    partitions
        .iter()
        .position(|&partition| partition == c)
        .map(|position| position as u8)
        .ok_or_else(|| {
            TapeError::Ltfs(format!(
                "extent partition {c:?} 不在卷标映射 {partitions:?} 中"
            ))
        })
}

fn split_path(path: &str) -> Result<(Vec<&str>, &str)> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Err(TapeError::Ltfs("文件路径为空".into()));
    }
    let file = *parts.last().unwrap();
    let dirs = parts[..parts.len() - 1].to_vec();
    Ok((dirs, file))
}

/// 写入时计算哪些内容哈希。默认只算 sha256sum：有 SHA 指令的 CPU 上它比 md5 快约 3 倍，
/// 而两个同时算的单线程吞吐会低于 LTO-8 的原生速率。md5sum 只在要给 IBM LTFS 校验时打开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HashPolicy {
    pub md5: bool,
    pub sha256: bool,
}

impl Default for HashPolicy {
    fn default() -> Self {
        Self {
            md5: false,
            sha256: true,
        }
    }
}

/// 磁带上现在是什么。用来决定能不能自动格式化：只有空白带可以，别的数据绝不自动覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatProbe {
    /// 第一块是带 LTFS 标识的 VOL1 卷标
    Ltfs,
    /// 从带首就读到空白（从未写过，或已被整盘擦除）
    Blank,
    /// 有数据但不是 LTFS。附带看到了什么
    Foreign(String),
}

/// 只读探测：定位到带首读一块。不写任何东西。
pub fn probe_format(device: &dyn crate::scsi::transport::ScsiTransport) -> Result<FormatProbe> {
    let drive = TapeDrive::new(device);
    drive.locate(0, VOL1_BLOCK, true)?;
    let mut buf = vec![0u8; DEFAULT_BLOCK_SIZE as usize];
    match drive.read_block(&mut buf) {
        Err(TapeError::ScsiCommand {
            sense_key: 0x08, ..
        }) => Ok(FormatProbe::Blank),
        Err(e) => Err(e),
        Ok(0) => Ok(FormatProbe::Foreign("带首是文件标记".to_string())),
        Ok(n) if n >= 28 && &buf[0..4] == b"VOL1" && &buf[24..28] == b"LTFS" => {
            Ok(FormatProbe::Ltfs)
        }
        Ok(n) => Ok(FormatProbe::Foreign(format!(
            "带首 {} 字节，开头 {:02x?}",
            n,
            &buf[..n.min(8)]
        ))),
    }
}

/// 池成员标记的键（LTFS 2.5.1 F.4）。写在卷根目录的扩展属性里，UUID 是身份，名称只是标签。
pub const XATTR_POOL_UUID: &str = "ltfs.mediaPool.uuid";
pub const XATTR_POOL_NAME: &str = "ltfs.mediaPool.name";

/// 收尾时对未索引数据的处置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TailPolicy {
    /// 放弃：数据块留在带上但不被任何文件引用，块范围记在卷根的扩展属性里。
    #[default]
    Discard,
    /// 打捞：读一遍这段数据，登记为 `_ltfs_lostandfound/` 下的只读文件。耗时与数据量成正比。
    Salvage,
}

/// 卷根扩展属性：历次收尾放弃的块范围，形如 `b:20-37;b:51-60`。
pub const XATTR_ABANDONED: &str = "tapers.abandonedBlocks";
/// Durable proof that this generation was created by Discard from the exact
/// previous committed index; used when the owner dies after writing S4.
pub const XATTR_EMPTY_RECOVERY: &str = "tapers.emptyRecovery";

fn initialize_index_construct(
    index: &mut LtfsIndex,
    previous: Option<IndexLocation>,
    previous_incremental: Option<IndexLocation>,
    location: IndexLocation,
    update_time: String,
    incremental: bool,
) -> Result<()> {
    index.generation = index
        .generation
        .checked_add(1)
        .ok_or_else(|| TapeError::Ltfs("索引代次溢出".into()))?;
    index.update_time = update_time;
    index.previous_location = previous;
    index.previous_incremental_location = previous_incremental;
    index.incremental = incremental;
    index.self_location = location;
    if incremental || previous_incremental.is_some() {
        index.version = "2.5.0".into();
    }
    Ok(())
}

fn full_ip_xml(
    index: &LtfsIndex,
    index_partition: char,
    data_partition: char,
    dp_block: u64,
) -> Result<Bytes> {
    let mut ip = index.clone();
    ip.self_location = IndexLocation {
        partition: index_partition,
        start_block: P0_INDEX_BLOCK,
    };
    ip.previous_incremental_location = None;
    ip.previous_location = Some(IndexLocation {
        partition: data_partition,
        start_block: dp_block,
    });
    ip.to_xml()
}

pub fn empty_recovery_marker(previous: CommittedIndexConstruct) -> String {
    use std::fmt::Write;
    let mut out = format!(
        "{}:{}:{}:{}:",
        previous.generation,
        previous.location.partition,
        previous.location.start_block,
        u8::from(previous.incremental)
    );
    for byte in previous.sha256 {
        write!(&mut out, "{byte:02x}").expect("writing to String");
    }
    out
}
/// 文件扩展属性：这一份内容的版本，形如 `轮次.序号`。
///
/// 同一路径可以同时存在于多盘带上（重写、回收搬迁），目录必须能判断哪一份是当前版本。
/// 轮次是 `Takeover` 条目的日志索引（全局单调），一轮之内只有一个执行者在串行写入，
/// 所以 (轮次, 序号) 是整个集群范围内的全序。没有这个属性的文件（EE 写的、打捞出来的）
/// 记为 (0, 0)。
pub const XATTR_VERSION: &str = "tapers.version";
/// 墓碑文件的扩展属性：被删除的路径。
pub const XATTR_DELETED_PATH: &str = "tapers.deletedPath";
/// 墓碑所在的目录。删除一个路径时，在当前写入带上登记一个零长度文件
/// `/.tapers/deleted/<sha256(路径)>`，带 `tapers.deletedPath` 与 `tapers.version`。
///
/// 被删文件的旧副本可能留在任何一盘别的带上，删除不去装载它们。带是目录的权威，
/// 所以"删过"这件事也必须落在带上，否则装载那盘旧带做一次对账就会把文件找回来，
/// 控制存储整体丢失后从带重建目录也会复活它。墓碑与文件用同一套版本比较。
pub const TOMBSTONE_DIR: &str = ".tapers/deleted";

/// 路径 `path`（以 `/` 开头）的墓碑文件在卷内的路径（不以 `/` 开头）。
/// 用哈希做文件名：被删路径里的目录层次不能在墓碑目录里重建（`/a` 和 `/a/b` 会冲突）。
pub fn tombstone_path(path: &str) -> String {
    let digest = Sha256::digest(path.as_bytes());
    format!("{}/{}", TOMBSTONE_DIR, hex(&digest))
}

/// 卷内路径（不以 `/` 开头）是不是墓碑目录下的文件。
pub fn is_tombstone_path(path: &str) -> bool {
    path.trim_start_matches('/')
        .strip_prefix(TOMBSTONE_DIR)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// 与 IBM LTFS 的 lost+found 目录同名。
pub const LOST_AND_FOUND: &str = "_ltfs_lostandfound";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseTailReport {
    pub tail: recovery::TailKind,
    /// 被放弃（或打捞）的块范围 `[first, end)`
    pub abandoned_first_block: u64,
    pub abandoned_end_block: u64,
    /// 打捞出的文件路径与字节数
    pub salvaged: Option<(String, u64)>,
    /// 收尾后的索引代数
    pub generation: u64,
}

/// `verify_file` 的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashVerdict {
    Match {
        algo: &'static str,
    },
    Mismatch {
        algo: &'static str,
        expected: String,
        actual: String,
    },
    /// 索引里没有哈希属性（例如符号链接，或不写哈希的实现写的文件）。
    NoHash,
}

struct HashSink {
    md5: Md5,
    sha256: Sha256,
}

impl Write for HashSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.md5.update(buf);
        self.sha256.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// 把符号链接目标解析成卷内路径。只跟随一层；绝对路径和越出卷根的返回 None。
pub(crate) fn resolve_symlink(link_path: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = link_path.split('/').filter(|s| !s.is_empty()).collect();
    parts.pop();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// 逐级找到或新建目录。新目录从 `highest_uid` 取号：fileuid 0 是保留值，
/// IBM LTFS 遇到会拒读整份索引（LTFS17106E）。
fn ensure_dir<'d>(
    root: &'d mut DirectoryNode,
    highest_uid: &mut u64,
    parts: &[&str],
) -> &'d mut DirectoryNode {
    let mut cur = root;
    for part in parts {
        let pos = cur.subdirs.iter().position(|d| d.name == *part);
        let idx = match pos {
            Some(i) => i,
            None => {
                let now = crate::ltfs::label::ltfs_time_now();
                *highest_uid += 1;
                cur.subdirs.push(DirectoryNode {
                    name: (*part).to_string(),
                    meta: NodeMeta {
                        creation_time: now.clone(),
                        change_time: now.clone(),
                        modify_time: now.clone(),
                        access_time: now.clone(),
                        backup_time: now,
                        file_uid: *highest_uid,
                        ..Default::default()
                    },
                    ..Default::default()
                });
                cur.subdirs.len() - 1
            }
        };
        cur = &mut cur.subdirs[idx];
    }
    cur
}

/// Read only the P0 LTFS label without parsing an index or materializing a
/// directory tree. The caller must hold the drive's execution authority.
pub fn read_label_only(device: &dyn crate::scsi::transport::ScsiTransport) -> Result<LtfsLabel> {
    let drive = TapeDrive::new(device);
    let label_bytes = read_single_block(&drive, 0, LABEL_BLOCK, /*max=*/ 64 * 1024)?;
    LtfsLabel::parse(&label_bytes)
}

/// Read both actual labels and compare their common fields (LTFS2.5.1
/// §8.1.2). This grants neither repair nor write permission.
#[cfg(feature = "fdb")]
pub(crate) fn read_label_pair(
    device: &dyn crate::scsi::transport::ScsiTransport,
) -> Result<LtfsLabel> {
    verify_label_pair(read_index_label(device)?, read_data_label(device)?)
}

#[cfg(feature = "fdb")]
fn read_data_label(device: &dyn crate::scsi::transport::ScsiTransport) -> Result<LtfsLabel> {
    LtfsLabel::parse(&read_single_block(
        &TapeDrive::new(device),
        1,
        LABEL_BLOCK,
        64 << 10,
    )?)
}

#[cfg(feature = "fdb")]
fn read_index_label(device: &dyn crate::scsi::transport::ScsiTransport) -> Result<LtfsLabel> {
    let first = read_label_only(device)?;
    verify_index_label_mapping(&first)?;
    Ok(first)
}

#[cfg(feature = "fdb")]
fn verify_index_label_mapping(first: &LtfsLabel) -> Result<()> {
    if first.location != crate::ltfs::label::PART_INDEX
        || first.index_partition != crate::ltfs::label::PART_INDEX
        || first.data_partition != crate::ltfs::label::PART_DATA
    {
        return Err(TapeError::Ltfs("原卷标签分区映射不是 LTFS a/b 布局".into()));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
fn verify_label_pair(first: LtfsLabel, mut second: LtfsLabel) -> Result<LtfsLabel> {
    if second.location != crate::ltfs::label::PART_DATA {
        return Err(TapeError::Ltfs("原数据分区标签 location 无效".into()));
    }
    second.location = first.location;
    if second.to_xml()? != first.to_xml()? {
        return Err(TapeError::Ltfs("两分区标签公共字段不一致".into()));
    }
    Ok(first)
}

/// 读 P0 label 那类"已知单块、较小"的数据。先 LOCATE，然后 read_block 一次。
fn read_single_block(
    drive: &TapeDrive<'_>,
    partition: u8,
    block: u64,
    cap: usize,
) -> Result<Bytes> {
    drive.locate(partition, block, true)?;
    let mut buf = BytesMut::zeroed(cap);
    let n = drive.read_block(&mut buf)?;
    buf.truncate(n);
    Ok(buf.freeze())
}

/// 当前位置写入 data 的全部字节，按 block_size 分块。返回写入块数。
fn write_bytes_in_blocks(drive: &TapeDrive<'_>, data: &[u8], block_size: usize) -> Result<usize> {
    if data.is_empty() {
        return Ok(0);
    }
    let mut blocks = 0;
    for chunk in data.chunks(block_size) {
        drive.write_block(chunk)?;
        blocks += 1;
    }
    Ok(blocks)
}

#[cfg(feature = "fdb")]
mod fixed_digest;

#[cfg(all(test, feature = "fdb"))]
mod commit_tests;

#[cfg(feature = "fdb")]
mod segment_recovery;
