//! `ScsiTransport`：SCSI 命令传输 seam。
//!
//! 上层（`TapeDrive`、`MediumChanger`、`Mam`、`LtfsVolume`）只依赖这个 trait，
//! 由 [`ScsiDevice`] 通过 `SG_IO` 执行。三个 `execute_*` 的语义与
//! `ScsiDevice` 原有同名方法完全一致：GOOD 返回 `Ok`；CHECK CONDITION 且
//! sense 非 NO SENSE/RECOVERED 返回 `TapeError::ScsiCommand`；其余状态按
//! `ScsiDevice` 的分类返回对应错误。

use log::warn;

use crate::error::{Result, TapeError};
use crate::scsi::device::{ScsiDevice, ScsiResult};

/// Physical evidence to consume atomically with an ordinary pickup permit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IePickupProof {
    pub address: u16,
    pub generation: [u8; 24],
    pub identity: uuid::Uuid,
}

/// State of a station lock identified by its original durable operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IeLockState {
    Unsupported,
    Available,
    Locked([u8; 24]),
    Released([u8; 24]),
    Unavailable,
}

/// One controller lease for an actual, still current record. The controller
/// must atomically reject dispatch on this lane after invalidation. The
/// client's last reference releases the lease, including on cancellation.
#[derive(Debug)]
pub struct RetainedPartitionRecord {
    pub bytes: bytes::Bytes,
    pub(crate) revision: PartitionRevision,
}

/// One same-load observation of both labels and a single-record IP at
/// blocks 4..=6, including its opening/closing marks and physical EOD at 7.
/// The lease covers all three records until the guarded mount ends.
#[cfg(feature = "fdb")]
pub struct RetainedHomeRead {
    pub(crate) dp_label: RetainedPartitionRecord,
    pub(crate) ip_label: bytes::Bytes,
    pub(crate) ip_record: bytes::Bytes,
}

#[derive(Debug)]
pub(crate) struct PartitionRevision(pub(crate) std::sync::Arc<std::sync::atomic::AtomicBool>);

impl PartitionRevision {
    #[cfg(feature = "fdb")]
    pub(crate) fn check(&self) -> Result<()> {
        if self.0.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            Err(TapeError::ReadIntegrity(
                "归槽期间 DP 分区或位置连续性证据已失效",
            ))
        }
    }
}

/// A controller-observed change during one authorized door cycle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IeDoorChange {
    pub address: u16,
    pub barcode: String,
    pub inserted: bool,
    pub media_identity: Option<uuid::Uuid>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IeDoorCycle {
    pub operation: uuid::Uuid,
    pub open: bool,
    pub changes: Vec<IeDoorChange>,
    /// Controller evidence captured at closure, never reconstructed from a later inventory.
    pub empty_generations: std::collections::BTreeMap<u16, [u8; 24]>,
    pub evidence_complete: bool,
}

/// Device attestation of the physical occupant and its current threading
/// generation. The occupancy portion also changes on resets or lost evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct DriveMountGeneration(pub(crate) [u8; 24]);

impl DriveMountGeneration {
    pub(crate) fn after_unload(self, original: Self) -> bool {
        let generation = |token: Self| u32::from_be_bytes(token.0[20..].try_into().unwrap());
        self.0[..20] == original.0[..20]
            && (self == original || generation(original).checked_add(1) == Some(generation(self)))
    }
}

/// A transport may attest that a local guard refused a write before dispatch.
/// Once handed to a transport, an error alone does not prove non-execution.
pub enum ScsiWriteDispatch {
    NotDispatched(TapeError),
    Dispatched(Result<ScsiResult>),
}

impl ScsiWriteDispatch {
    pub(crate) fn into_result(self) -> Result<ScsiResult> {
        match self {
            Self::NotDispatched(error) => Err(error),
            Self::Dispatched(result) => result,
        }
    }
}

#[derive(Clone, Copy)]
pub struct FcTargetPort {
    pub wwpn: u64,
    /// Set when the transport can supply the relative identifier of this path.
    pub relative_id: Option<u16>,
}

// Wrappers must not downgrade a fenced handle to key-only verification.
// Forward identity evidence only, never expose the underlying transport.
#[cfg(feature = "fdb")]
macro_rules! forward_fc_path {
    ($($field:tt)+) => {
        fn check_pr_generation(&self, generation: u32)->$crate::error::Result<()> {self.$($field)+.check_pr_generation(generation)}
        fn fenced_fc_path(&self)->Option<(u64,u64,u16)> {self.$($field)+.fenced_fc_path()}
        fn verified_non_fc(&self)->bool {self.$($field)+.verified_non_fc()}
        fn opened_fc_target(&self)->Option<u64>{self.$($field)+.opened_fc_target()}
        fn pr_initiator_port(&self)->Option<u64>{self.$($field)+.pr_initiator_port()}
        fn pr_target_port(&self)->Option<$crate::scsi::transport::FcTargetPort>{self.$($field)+.pr_target_port()}
        fn prepare_write_buffer(&self, bytes: usize) {self.$($field)+.prepare_write_buffer(bytes)}
        fn guarded_handle_id(&self)->Option<uuid::Uuid>{self.$($field)+.guarded_handle_id()}
        fn retained_partition_record(&self,partition:u8,block:u64)->$crate::error::Result<Option<$crate::scsi::transport::RetainedPartitionRecord>>{self.$($field)+.retained_partition_record(partition,block)}
        fn retained_home_read(&self)->$crate::error::Result<Option<$crate::scsi::transport::RetainedHomeRead>>{self.$($field)+.retained_home_read()}
        fn has_sg_session_epoch(&self)->bool{self.$($field)+.has_sg_session_epoch()}
        fn qualify_guarded_lane(&self)->$crate::error::Result<Option<uuid::Uuid>>{self.$($field)+.qualify_guarded_lane()}
        fn pin_guarded_lane(&self, expected: Option<uuid::Uuid>)->$crate::error::Result<$crate::scsi::transport::GuardedLaneScope<'_>>{self.$($field)+.pin_guarded_lane(expected)}
    };
}
#[cfg(feature = "fdb")]
pub(crate) use forward_fc_path;

/// Scoped local dispatch restriction. Does not attest physical continuity.
pub struct GuardedLaneScope<'a> {
    active: Option<&'a std::sync::atomic::AtomicUsize>,
    release: Option<Box<dyn FnOnce() + Send + Sync + 'a>>,
}
impl<'a> GuardedLaneScope<'a> {
    pub(crate) fn new(active: &'a std::sync::atomic::AtomicUsize) -> Self {
        active.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self {
            active: Some(active),
            release: None,
        }
    }

    pub(crate) fn with_release(
        active: &'a std::sync::atomic::AtomicUsize,
        release: impl FnOnce() + Send + Sync + 'a,
    ) -> Self {
        let mut scope = Self::new(active);
        scope.release = Some(Box::new(release));
        scope
    }
}
impl Drop for GuardedLaneScope<'_> {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
        if let Some(active) = self.active {
            active.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

pub trait ScsiTransport {
    /// Optional host-buffer preparation, before the next guarded CDB.
    #[cfg(feature = "fdb")]
    fn prepare_write_buffer(&self, _bytes: usize) {}

    /// 等待已绑定设备的路径核验。返回 true 时，调用方须重新核验执行许可。
    fn wait_for_device_path(&self, _permit_deadline: std::time::Instant) -> Result<bool> {
        Ok(false)
    }

    /// WWPN verified at open. A later sysfs failure cannot convert this path to non-FC.
    fn opened_fc_target(&self) -> Option<u64> {
        None
    }

    /// Positive evidence from the verified open. Unknown paths fail closed.
    fn verified_non_fc(&self) -> bool {
        false
    }

    fn has_fc_path(&self) -> bool {
        self.opened_fc_target().is_some()
            || self.pr_target_port().is_some()
            || self.pr_initiator_port().is_some()
    }

    /// Initiator WWPN, target WWPN and RTPI pinned by a successful FC fence.
    /// Unfenced probes cannot supply a binding.
    #[cfg(feature = "fdb")]
    fn fenced_fc_path(&self) -> Option<(u64, u64, u16)> {
        None
    }

    /// FC initiator port of this specific device path, if known.
    fn pr_initiator_port(&self) -> Option<u64> {
        None
    }

    /// FC target port of this specific device path, if known.
    fn pr_target_port(&self) -> Option<FcTargetPort> {
        None
    }

    /// A change can invalidate a bracketed observation. Equality alone never
    /// establishes ownership, media identity or physical continuity.
    #[cfg(feature = "fdb")]
    fn check_pr_generation(&self, _generation: u32) -> Result<()> {
        Ok(())
    }

    /// A task guard may execute the whole no-retry holder snapshot itself.
    /// It must use the original PR parser and guard each read, including on
    /// FC paths. None retains the ordinary execute_read path for all probes.
    #[cfg(feature = "fdb")]
    fn guarded_holder_snapshot(
        &self,
        _snapshot: crate::scsi::reservation::HolderSnapshot<'_>,
    ) -> Option<Result<()>> {
        None
    }

    /// 无数据传输的命令。
    fn execute_no_data(&self, cdb: &[u8], timeout_ms: u32) -> Result<ScsiResult>;

    /// 从设备读取到 `buf`；`ScsiResult::transferred` 为实际字节数。
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout_ms: u32) -> Result<ScsiResult>;

    /// 把 `buf` 写入设备。
    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout_ms: u32) -> Result<ScsiResult>;

    fn execute_write_with_dispatch(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout_ms: u32,
    ) -> ScsiWriteDispatch {
        ScsiWriteDispatch::Dispatched(self.execute_write(cdb, buf, timeout_ms))
    }

    /// 本句柄观察到的状态变化代数；未实现的transport不允许复用可写卷会话。
    /// 必须在错误/UA被重试层消费前更新；修改或定位命令也使旧快照失效。
    fn session_epoch(&self) -> Option<u64> {
        None
    }

    /// Available only with independent attestation of every mutation.
    /// The record must be from this load and still true across all handles.
    /// Revoke on any partition change, foreign positioning, reset, reload or
    /// uncertain result, under the same lock as actual dispatch. An invalid
    /// lease must prevent further mutations until it is dropped. SG has no
    /// such facility. Neither MAM nor a handle-local epoch is sufficient.
    fn retained_partition_record(
        &self,
        _partition: u8,
        _block: u64,
    ) -> Result<Option<RetainedPartitionRecord>> {
        Ok(None)
    }

    /// Same revocation and atomic dispatch requirements as
    /// retained_partition_record. Never synthesize this from catalog data,
    /// a VCI, or a successful write. SG has no such controller evidence.
    #[cfg(feature = "fdb")]
    fn retained_home_read(&self) -> Result<Option<RetainedHomeRead>> {
        Ok(None)
    }

    /// Opaque evidence that the loaded medium has not changed through any
    /// handle or initiator. Equal tokens must exclude content/identity changes,
    /// reset, power loss, load/unload and FORMAT, including unknown outcomes.
    /// Pure positioning and reads may preserve the token; handle-local epoch
    /// checks remain independent. Updates must be atomic with the modeled
    /// content/identity change; overflow/lost evidence
    /// returns None. A handle-local epoch or a merely valid VCR is insufficient.
    /// Real SG_IO devices currently provide no such guarantee and keep None.
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        None
    }

    /// Certify the expected transition of one successfully completed, strictly
    /// checked medium-mutating CDB, with no extra mutation or session change.
    /// An implementation must account for the exact command's own mutation;
    /// opaque token arithmetic outside the transport cannot establish this.
    /// Unsupported transports return false, including real SG_IO today.
    fn verify_single_medium_mutation(
        &self,
        _opcode: u8,
        _previous: [u8; 32],
        _previous_session: u64,
        _current: [u8; 32],
        _current_session: u64,
    ) -> bool {
        false
    }

    /// The real SG command path increments its handle-local session epoch
    /// exactly once for a successful session-changing CDB, and on errors.
    /// This is not a global cartridge mutation attestation. Use it only
    /// within the managed, pinned execution lane and strict command checks.
    fn has_sg_session_epoch(&self) -> bool {
        false
    }

    /// Whether the transport provides the global token mutation attestation.
    /// Real SG uses a separate managed fixed-lane command/session contract.
    fn supports_single_medium_mutation(&self) -> bool {
        false
    }

    /// Opaque evidence for the station containing this I/E element. Equal
    /// proofs exclude operator access and interruptions of station observation
    /// between samples, including across initiators. Ordinary robot movement
    /// under the mechanical gate may preserve the proof. A closed-door
    /// snapshot by itself cannot implement this contract.
    fn ie_station_continuity(&self, _address: u16) -> Option<[u8; 24]> {
        None
    }

    /// Inspect the station lock without changing its state. Locked and Released
    /// must attest completion of the named acquisition or release, respectively.
    /// Mere lock position, delayed execution or lost controller history must yield
    /// Unavailable. Available alone never terminates a previously recorded command.
    fn ie_lock_state(&self, _address: u16, _operation: uuid::Uuid) -> Result<IeLockState> {
        Ok(IeLockState::Unsupported)
    }

    /// Submit once without transport retries.
    fn acquire_ie_lock(
        &self,
        _address: u16,
        _operation: uuid::Uuid,
        _holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<[u8; 24]> {
        Err(TapeError::NotReady("设备未验证 I/E 站互锁能力".into()))
    }

    /// Submit once without transport retries.
    fn release_ie_lock(
        &self,
        _address: u16,
        _operation: uuid::Uuid,
        _token: [u8; 24],
        _holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        Err(TapeError::NotReady("设备未验证 I/E 站互锁能力".into()))
    }

    /// Active drive load evidence. The changer and the matching drive may
    /// report the same generation for this absolute drive element address.
    fn drive_mount_generation(&self, _address: u16) -> Option<DriveMountGeneration> {
        None
    }

    /// An immutable cartridge identity independently observed by the controller.
    /// A volume tag or an element-occupancy generation cannot supply this identity.
    fn element_media_identity(&self, _address: u16) -> Option<uuid::Uuid> {
        None
    }

    fn ie_slot_generation(&self, _address: u16) -> Option<[u8; 24]> {
        None
    }

    /// Complete physical elements exposed by the door opened by this operation.
    fn ie_door_scope(&self) -> Option<Vec<u16>> {
        None
    }

    fn ie_door_cycle(&self, _operation: uuid::Uuid) -> Result<Option<IeDoorCycle>> {
        Ok(None)
    }

    /// Stable across ownership transfer, invalidated by any door movement or loss of evidence.
    fn ie_door_revision(&self) -> Option<[u8; 24]> {
        None
    }

    /// Atomically fence late submissions and prove that this door operation
    /// never started. Absence of a cycle alone cannot establish this.
    fn revoke_unused_ie_door(
        &self,
        _operation: uuid::Uuid,
        _revision: [u8; 24],
        _holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<bool> {
        Ok(false)
    }

    /// Check the revision and any pickup proof in the same critical section as opening.
    fn open_ie_door(
        &self,
        _scope: &[u16],
        _pickup: Option<IePickupProof>,
        _operation: uuid::Uuid,
        _revision: [u8; 24],
        _holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        Err(TapeError::NotReady("设备未验证一次性 I/E 开门许可".into()))
    }

    /// Inventory generation that changes on robot movement, operator access,
    /// and loss of observation. Used to validate a complete inventory sample.
    fn changer_inventory_revision(&self) -> Option<[u8; 24]> {
        None
    }

    /// Opaque generation of the current occupancy of a storage element.
    /// Vacant elements and devices without continuous evidence return None.
    /// A departure followed by replacement must invalidate the old generation,
    /// even when the barcode stays the same.
    fn storage_placement(&self, _address: u16) -> Option<[u8; 24]> {
        None
    }

    /// Identity of the live process-local command lane. Different device
    /// opens under the same permission must not share this identity. This
    /// is not an attestation of physical medium or target continuity.
    fn guarded_handle_id(&self) -> Option<uuid::Uuid> {
        None
    }

    /// Establish a new local proof identity before independently checking a
    /// fresh physical baseline. Never use it to renew previously captured
    /// evidence. A genuine transport failure or an active invalid lane must
    /// fail closed; implementations may require a clean new device open.
    fn qualify_guarded_lane(&self) -> Result<Option<uuid::Uuid>> {
        let id = self.guarded_handle_id();
        if self.execution_guard().is_some() && id.is_none() {
            return Err(TapeError::ReadIntegrity("设备传输不能重新核验执行通道"));
        }
        Ok(id)
    }

    fn pin_guarded_lane(&self, expected: Option<uuid::Uuid>) -> Result<GuardedLaneScope<'_>> {
        if expected.is_some() || self.guarded_handle_id().is_some() {
            return Err(TapeError::ReadIntegrity("设备传输不支持固定执行通道"));
        }
        Ok(GuardedLaneScope {
            active: None,
            release: None,
        })
    }

    /// Raft round and opaque permission-object identity checked for every CDB.
    /// The identity is compared only while both borrowed objects are alive.
    fn execution_guard(&self) -> Option<(u64, usize)> {
        None
    }

    /// 设备身份描述，用于日志与错误信息（真实设备为 `/dev/sg*` 路径）。
    fn identity(&self) -> &str;
}

/// Pin the local execution lane before a fresh, independent recovery mount.
/// Only call before collecting original physical evidence. Existing witnesses
/// must continue to compare their captured lane without requalification.
#[cfg(feature = "fdb")]
pub(crate) fn pin_recovery_lane(
    device: &dyn ScsiTransport,
) -> Result<(uuid::Uuid, GuardedLaneScope<'_>)> {
    let handle = device
        .qualify_guarded_lane()?
        .ok_or(TapeError::ReadIntegrity("分页原设备通道缺失"))?;
    let scope = device.pin_guarded_lane(Some(handle))?;
    Ok((handle, scope))
}

/// Select the physical witness supported by this managed command lane.
/// `None` here denotes exact SG command/session evidence, not an attested
/// mutation token. The caller must pin the actual managed execution lane and
/// verify the original PR, strict CDB response and physical boundaries.
pub(crate) fn shared_medium_evidence(device: &dyn ScsiTransport) -> Result<Option<[u8; 32]>> {
    let medium = device.medium_change_token();
    if (medium.is_some() && device.supports_single_medium_mutation())
        || (medium.is_none()
            && !device.supports_single_medium_mutation()
            && device.has_sg_session_epoch())
    {
        Ok(medium)
    } else {
        Err(TapeError::ReadIntegrity("共享记录缺少可验证设备执行证据"))
    }
}

/// Verify one strictly successful shared mutation using its original kind
/// of evidence. For SG the epoch is local to the pinned command dispatcher;
/// the ordinary guarded command/PR/EOD contract supplies physical isolation.
pub(crate) fn shared_medium_transition(
    device: &dyn ScsiTransport,
    opcode: u8,
    previous: Option<[u8; 32]>,
    previous_session: u64,
    current_session: u64,
) -> Result<Option<[u8; 32]>> {
    let current = shared_medium_evidence(device)?;
    let verified = match (previous, current) {
        (Some(before), Some(after)) => device.verify_single_medium_mutation(
            opcode,
            before,
            previous_session,
            after,
            current_session,
        ),
        (None, None) => previous_session.checked_add(1) == Some(current_session),
        _ => false,
    };
    if !verified {
        return Err(TapeError::ReadIntegrity(
            "共享记录物理命令介质状态变化无法证明",
        ));
    }
    Ok(current)
}

pub(crate) fn changes_session(cdb: &[u8]) -> bool {
    // SSC REPORT DENSITY SUPPORT (44h) reports format capabilities without
    // positioning or changing the medium. Errors/UA still advance the epoch.
    !matches!(
        cdb.first(),
        Some(0x00 | 0x05 | 0x08 | 0x12 | 0x1a | 0x34 | 0x44 | 0x4d | 0x5a | 0x5e | 0x8c)
    )
}

impl ScsiTransport for ScsiDevice {
    fn has_sg_session_epoch(&self) -> bool {
        true
    }

    #[cfg(feature = "fdb")]
    fn prepare_write_buffer(&self, bytes: usize) {
        ScsiDevice::prepare_write_buffer(self, bytes)
    }

    fn verified_non_fc(&self) -> bool {
        self.opened_non_fc
    }
    fn opened_fc_target(&self) -> Option<u64> {
        self.opened_fc_target
    }
    fn pr_initiator_port(&self) -> Option<u64> {
        // Read the SCSI host from the open fd, rather than trusting an sg number.
        let address = self.scsi_address().ok()?;
        let (host, _) = address.split_once(':')?;
        let host: u32 = host.parse().ok()?;
        let port =
            std::fs::read_to_string(format!("/sys/class/fc_host/host{host}/port_name")).ok()?;
        let port = super::inquiry::normalize_fc_target_port(port.trim()).ok()?;
        u64::from_str_radix(port.strip_prefix("0x")?, 16)
            .ok()
            .filter(|port| *port != 0)
    }

    fn pr_target_port(&self) -> Option<FcTargetPort> {
        let address = self.scsi_address().ok()?;
        let root = std::path::Path::new("/sys");
        let device =
            std::fs::canonicalize(root.join("class/scsi_device").join(address).join("device"))
                .ok()?;
        let port = super::inquiry::fc_target_port_for_device(root, &device).ok()??;
        let wwpn = u64::from_str_radix(port.strip_prefix("0x")?, 16).ok()?;
        Some(FcTargetPort {
            wwpn,
            relative_id: None,
        })
    }

    fn session_epoch(&self) -> Option<u64> {
        Some(self.session_epoch_value())
    }

    fn execute_no_data(&self, cdb: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        ScsiDevice::execute_no_data(self, cdb, timeout_ms)
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        ScsiDevice::execute_read(self, cdb, buf, timeout_ms)
    }

    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        ScsiDevice::execute_write(self, cdb, buf, timeout_ms)
    }

    fn identity(&self) -> &str {
        self.path()
    }
}

/// UNIT ATTENTION 的有界重试。
///
/// UA（sense key 0x06）是设备"代替执行"上报的：命令本身没有执行，所以对**位置无关**的
/// 命令（TUR、REWIND、LOCATE、READ POSITION、LOAD/UNLOAD、MODE SELECT/SENSE、MAM、
/// 换带器命令）重发是安全的。依赖当前位置的命令（READ/WRITE/WRITE FILEMARKS/SPACE/
/// ERASE）**不得**使用本函数：UA 0x29（复位）意味着位置可能已丢失，盲目重试会写到
/// 错误位置；这些命令应把 UA 原样上抛，由提交冻结与恢复协议处理。
///
/// 实测依据：Holo-VTL 在 FORMAT MEDIUM 后对下一条命令返回 0x06/2A/01，在介质装入后
/// 连续返回多个 0x06/28/00。
pub fn retry_unit_attention<T>(what: &str, f: impl FnMut() -> Result<T>) -> Result<T> {
    retry_unit_attention_if(what, |_| true, f)
}

pub(crate) fn retry_unit_attention_if<T>(
    what: &str,
    allowed: impl Fn(&TapeError) -> bool,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    const MAX_UNIT_ATTENTIONS: usize = 5;
    let mut seen = 0;
    loop {
        match f() {
            Err(
                ref error @ TapeError::ScsiCommand {
                    sense_key: 0x06,
                    asc,
                    ascq,
                    ..
                },
            ) if seen < MAX_UNIT_ATTENTIONS
                && !(asc == 0x2A && matches!(ascq, 0x03..=0x05))
                && allowed(error) =>
            {
                // 2A/03..05（注册被抢占、预留被释放/抢占）是失去执行资格的信号，
                // 不能当普通 UNIT ATTENTION 吞掉，原样上报。
                seen += 1;
                warn!(
                    "{}: UNIT ATTENTION asc={:#04x} ascq={:#04x}，重发（第 {} 次）",
                    what, asc, ascq, seen
                );
            }
            other => return other,
        }
    }
}
