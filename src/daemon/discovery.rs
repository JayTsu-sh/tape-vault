//! 节点级只读设备发现与动态 `DeviceProvider` 供给器抽象（Seam）。
//!
//! 本模块负责在不修改任何设备状态的前提下扫描本机可见的未纳管机械手（`0x08`）和
//! 磁带驱动器（`0x01`），通过只读 `READ ELEMENT STATUS (DVCID=1)` 关联驱动器归属，
//! 通过只读 `PERSISTENT RESERVE IN` 检测外部系统 PR 占用，并跳过已核验为本集群纳管的设备。
//! 遇到本机其他进程持有设备锁时，仅查询设备身份及 PR。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::changer::commands::MediumChanger;
use crate::changer::element::ElementType;
use crate::daemon::executor::{DeviceKind, DeviceProvider, ManagedDevice};
use crate::error::{Result, TapeError};
use crate::scsi::device::{ScsiDevice, ScsiResult};
use crate::scsi::inquiry::{
    InquiryStandard, enumerate_sg_nodes, fc_target_port_for_device, is_sg_node,
    normalize_fc_target_port, read_unit_serial, read_unit_serial_checked, standard_inquiry,
    sysfs_device_unit_serial,
};
#[cfg(any(test, feature = "onboarding-test-fixtures"))]
use crate::scsi::onboarding_test_fixture::SimLibrary;
use crate::scsi::reservation::{self, PrStatus};
use crate::scsi::transport::ScsiTransport;

const PERIPHERAL_TYPE_TAPE: u8 = 0x01;
const PERIPHERAL_TYPE_CHANGER: u8 = 0x08;
const DEFAULT_LOCK_DIR: &str = "/run/lock/tape-rs";
const SG_IDENTITY_WAIT: Duration = Duration::from_millis(300);
const SG_IDENTITY_WORKERS: usize = 4;
const SG_IDENTITY_QUEUE_LIMIT: usize = 1024;
const ACTIVE_DISCOVERY_WORKERS: usize = 4;
const ACTIVE_DISCOVERY_QUEUE_LIMIT: usize = 1024;
const ACTIVE_DISCOVERY_REPORT_TIME: Duration = Duration::from_millis(250);
static SG_SCOPE_REVISION: AtomicU64 = AtomicU64::new(1);
static SG_SCOPE_DISRUPTION: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "fdb")]
mod td8_probe;
mod uevent;

#[cfg(feature = "fdb")]
pub(super) fn sg_disruption() -> u64 {
    SG_SCOPE_DISRUPTION.load(Ordering::Acquire)
}

// A quiet standby might have no other threads opening devices. Observe
// kernel topology changes without issuing SCSI or holding a schedule lock.
#[cfg(feature = "fdb")]
pub(super) fn sg_probe_epoch() -> Option<u64> {
    let snapshot = sg_serial_hints()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot
        .clone();
    if let Some(last) = snapshot {
        let current = SgTopologyStamp::read()?;
        if last.stamp.as_ref() != Some(&current)
            || last.captured.elapsed() >= Duration::from_secs(1)
        {
            current_sg_snapshot().ok()?;
        }
    }
    Some(sg_disruption())
}

// Unavailable uevent counters disable silence and reduced checks. For a
// full open, the ordinary provider can still refresh every SG identity by
// enumeration. It must not cross a disruption while doing so.
#[cfg(feature = "fdb")]
pub(super) fn full_probe_epoch() -> Option<u64> {
    sg_probe_epoch().or_else(|| {
        current_sg_snapshot().ok()?;
        Some(sg_disruption())
    })
}

// All publishers hold the serial-hints mutex. Publish the cache revision
// first so a concurrent dispatcher must enter the locked snapshot path;
// the disruption value is settled before a refreshed snapshot can return.
fn invalidate_sg_scope() {
    SG_SCOPE_REVISION.fetch_add(1, Ordering::Release);
    SG_SCOPE_DISRUPTION.fetch_add(1, Ordering::Release);
}

fn sg_events() -> &'static Mutex<Option<uevent::KernelEvents>> {
    static EVENTS: OnceLock<Mutex<Option<uevent::KernelEvents>>> = OnceLock::new();
    EVENTS.get_or_init(|| {
        Mutex::new(match uevent::KernelEvents::open() {
            Ok(events) => Some(events),
            Err(error) => {
                log::warn!("无法订阅内核设备事件，保留原路径复核策略：{error}");
                None
            }
        })
    })
}

/// 单个设备的只读持久预留（PR）检测摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrObservation {
    /// 路径在确认身份之前失败，未执行 PR IN。不能据此证明路径空闲。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe_skipped: bool,
    /// 是否存在任意 PR 注册键或预留持有者。
    pub pr_occupied: bool,
    /// 设备不支持 `PERSISTENT RESERVE IN`（`ILLEGAL REQUEST` 05/20 或 05/24）。
    pub pr_unsupported: bool,
    /// PR generation（读取成功时存在）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u32>,
    /// 已注册的 8 字节 PR 键（`0x` + 16 位小写十六进制）。
    pub keys: Vec<String>,
    /// 当前预留持有者键（`0x` + 16 位小写十六进制）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_key: Option<String>,
    /// 当前预留类型（如 `0x03` = Exclusive Access）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_type: Option<u8>,
    /// 读取 PR 失败时的诊断上下文（此时不能视为 PR 空闲）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PrObservation {
    pub fn from_status(status: &PrStatus) -> Self {
        let mut keys: Vec<String> = status.keys.iter().map(|k| format!("0x{k:016x}")).collect();
        keys.sort();
        let (holder_key, holder_type) = match status.holder {
            Some((k, t)) => (Some(format!("0x{k:016x}")), Some(t)),
            None => (None, None),
        };
        let pr_occupied = !keys.is_empty() || holder_key.is_some();
        Self {
            probe_skipped: false,
            pr_occupied,
            pr_unsupported: false,
            generation: Some(status.generation),
            keys,
            holder_key,
            holder_type,
            error: None,
        }
    }

    pub fn unsupported() -> Self {
        Self {
            probe_skipped: false,
            pr_occupied: false,
            pr_unsupported: true,
            generation: None,
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: None,
        }
    }

    pub fn probe_error(err: impl Into<String>) -> Self {
        Self {
            probe_skipped: false,
            pr_occupied: false,
            pr_unsupported: false,
            generation: None,
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: Some(err.into()),
        }
    }

    /// 明确确认支持 PR、无 PR 占用且未发生探测错误。
    pub fn is_clear(&self) -> bool {
        !self.pr_occupied && !self.pr_unsupported && self.error.is_none()
    }
}

/// 单个设备在节点上的可见路径及对应 FC 目标端口、PR 与逐路径 DVCID 观测。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevicePath {
    /// Initiator and RTPI verified against this path's WWPN.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_nexus: Option<(u64, u16)>,
    #[serde(default)]
    pub unconfirmed_dte: bool,
    /// T10 vendor/product asserted by the changer, keyed by drive serial.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dvcid_models: BTreeMap<String, (String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_drive_count: Option<u16>,
    #[serde(default)]
    pub shared_ie_out_of_range: bool,
    /// Positive drive claims survive incomplete DTE and inventory validation.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub observed_dvcid: BTreeSet<String>,
    /// Positive conflicts survive deduplication and failed inventory reads.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub duplicate_dvcid: BTreeSet<String>,
    /// 读取无结果的传输故障或设备忙；无效或矛盾的响应保持为 false。
    #[serde(default)]
    pub dvcid_unavailable: bool,
    #[serde(default)]
    pub pr_unavailable: bool,
    pub device_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc_target_port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_target_port_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dvcid_drive_serials: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_drive_serials: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dvcid_error: Option<String>,
}

/// 节点上发现的未纳管机械手。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredChanger {
    pub serial: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    #[serde(default)]
    pub identity_conflict: bool,
    pub paths: Vec<DiscoveredDevicePath>,
    /// 本节点观察到的去重、规范化 FC Target Port WWPN 列表。
    pub fc_target_ports: Vec<String>,
    /// 本节点每个规范化 FC Target Port WWPN 对应的换带器路径数量。
    #[serde(default)]
    pub fc_port_path_counts: BTreeMap<String, usize>,
    /// 本节点是否观察到多路径歧义（多个不同 FC 端口或多个非 FC 路径）。
    pub multipath_ambiguous: bool,
    /// 通过只读 `READ ELEMENT STATUS (DVCID=1)` 获取的关联驱动器序列号列表（升序去重）。
    pub dvcid_drive_serials: Vec<String>,
    /// 查询 DVCID 失败时的错误明细。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dvcid_error: Option<String>,
    /// 跨本节点各路径汇总的 PR 观测结果。
    pub pr: PrObservation,
}

/// 节点上发现的未纳管磁带驱动器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDrive {
    #[serde(default)]
    pub identity_conflict: bool,
    pub serial: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub paths: Vec<DiscoveredDevicePath>,
    pub fc_target_ports: Vec<String>,
    /// 本节点是否观察到同一驱动器序列号的多条路径歧义（`paths.len() > 1`）。
    #[serde(default)]
    pub multipath_ambiguous: bool,
    pub pr: PrObservation,
}

/// 单节点只读设备发现结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDiscoveryReport {
    pub changers: Vec<DiscoveredChanger>,
    pub drives: Vec<DiscoveredDrive>,
    pub skipped_managed_serials: Vec<String>,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_devices: Vec<UnresolvedDevicePath>,
}

/// 一条从 Linux sysfs 观测到的机械手路径，未发起主动设备探测。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleChangerPath {
    pub device_path: String,
    pub serial: Option<String>,
    #[serde(default)]
    pub serial_conflict: bool,
    // An invalidated hint with no sysfs serial is repairable only by a fresh
    // active probe of this exact local identity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub serial_invalidated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<SgPathIdentity>,
    pub vendor: String,
    pub product: String,
    pub fc_target_port: Option<String>,
    pub lun: Option<u64>,
}

/// 节点内经设备身份核对的实时序列号缓存。空序列号表示身份存在冲突。
pub type ChangerSerialHints = BTreeMap<String, (SgPathIdentity, Option<String>)>;

impl VisibleChangerPath {
    pub(crate) fn reconcile_serial(&mut self, hints: &ChangerSerialHints) {
        if self.serial_conflict && !self.serial_invalidated {
            return;
        }
        let Some((_, verified)) = hints
            .get(&self.device_path)
            .filter(|(saved, _)| self.identity.as_ref() == Some(saved))
        else {
            return;
        };
        self.serial_invalidated = verified.is_none() && self.serial.is_none();
        self.serial_conflict = verified.is_none()
            || self
                .serial
                .as_ref()
                .is_some_and(|serial| Some(serial) != verified.as_ref());
        self.serial = if self.serial_conflict {
            None
        } else {
            verified.clone()
        };
    }
}

/// A visible path whose serial could not be established during discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedDevicePath {
    pub device_path: String,
    pub peripheral_type: Option<u8>,
    pub fc_target_port: std::result::Result<Option<String>, String>,
}

impl UnresolvedDevicePath {
    fn failed_observation(&self, message: &str, offline: bool) -> DiscoveredDevicePath {
        DiscoveredDevicePath {
            fc_nexus: None,
            unconfirmed_dte: false,
            dvcid_models: Default::default(),
            observed_dvcid: Default::default(),
            duplicate_dvcid: Default::default(),
            observed_drive_count: None,
            shared_ie_out_of_range: false,
            dvcid_unavailable: offline,
            pr_unavailable: offline,
            device_path: self.device_path.clone(),
            fc_target_port: self.fc_target_port.as_ref().ok().cloned().flatten(),
            fc_target_port_error: self.fc_target_port.as_ref().err().cloned(),
            pr: Some(PrObservation {
                probe_skipped: true,
                ..PrObservation::probe_error(message)
            }),
            dvcid_drive_serials: None,
            loaded_drive_serials: None,
            dvcid_error: Some(message.into()),
        }
    }

    pub(crate) fn may_match(&self, spec: &DynamicDeviceSpec) -> bool {
        unresolved_path_may_match(
            self.peripheral_type,
            self.fc_target_port.as_ref().ok(),
            spec,
        )
    }
}

fn unresolved_path_may_match(
    peripheral_type: Option<u8>,
    fc_target_port: Option<&Option<String>>,
    spec: &DynamicDeviceSpec,
) -> bool {
    // Drives are scoped by serial. HCTL and WWPN cannot exclude a drive alias.
    let can_be_drive = matches!(peripheral_type, None | Some(PERIPHERAL_TYPE_TAPE));
    if can_be_drive && !spec.drive_serials.is_empty() {
        return true;
    }
    let can_be_changer = matches!(peripheral_type, None | Some(PERIPHERAL_TYPE_CHANGER));
    can_be_changer
        && spec.changer_serial.is_some()
        && match (&spec.changer_target_port, fc_target_port) {
            (Some(expected), Some(actual)) => actual.as_ref() == Some(expected),
            _ => true,
        }
}

/// 节点发现过滤器：排除本集群已纳管的设备序列号。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryFilter {
    pub managed_serials: BTreeSet<String>,
}

impl DiscoveryFilter {
    pub fn with_managed<I, S>(serials: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            managed_serials: serials.into_iter().map(Into::into).collect(),
        }
    }
}

/// 节点级只读设备发现抽象（Seam）。
pub trait NodeDeviceDiscovery: Send + Sync {
    fn discover(&self, filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport>;

    fn visible_changers(&self, _deadline: Instant) -> Result<Vec<VisibleChangerPath>> {
        Ok(Vec::new())
    }

    fn changer_serial_hints(&self) -> ChangerSerialHints {
        BTreeMap::new()
    }

    fn discover_until(
        &self,
        filter: &DiscoveryFilter,
        _deadline: Instant,
    ) -> Result<NodeDiscoveryReport> {
        self.discover(filter)
    }

    #[cfg(feature = "fdb")]
    fn discover_attached_scope(
        &self,
        filter: &DiscoveryFilter,
        serials: &[String],
        deadline: Instant,
    ) -> Result<NodeDiscoveryReport> {
        let _ = serials;
        self.discover_until(filter, deadline)
    }
}

/// 动态构造 `DeviceProvider` 所需的目标设备范围。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicDeviceSpec {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub registered_models: BTreeMap<String, (String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_model: Option<(String, String)>,
    pub changer_serial: Option<String>,
    pub changer_target_port: Option<String>,
    pub drive_serials: Vec<String>,
}

impl DynamicDeviceSpec {
    pub fn library(
        changer_serial: impl Into<String>,
        changer_target_port: Option<String>,
        drive_serials: Vec<String>,
    ) -> Self {
        Self {
            registered_models: Default::default(),
            expected_model: None,
            changer_serial: Some(changer_serial.into()),
            changer_target_port,
            drive_serials,
        }
    }

    pub fn changer(changer_serial: impl Into<String>, changer_target_port: Option<String>) -> Self {
        Self {
            registered_models: Default::default(),
            expected_model: None,
            changer_serial: Some(changer_serial.into()),
            changer_target_port,
            drive_serials: Vec::new(),
        }
    }

    pub fn drive(drive_serial: impl Into<String>) -> Self {
        Self {
            registered_models: Default::default(),
            expected_model: None,
            changer_serial: None,
            changer_target_port: None,
            drive_serials: vec![drive_serial.into()],
        }
    }
}

/// Only the background capability worker may use a reduced check during
/// stable drive activity. It cannot acquire a handle for foreground I/O.
#[cfg(feature = "fdb")]
pub type PeriodicDriveProbe = Box<dyn FnMut(bool) -> Result<DriveProbeKind> + Send>;

// Report the actual check. A provider may fall back to a full open.
#[cfg(feature = "fdb")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveProbeKind {
    Full,
    BoundVpd,
}

/// 动态 `DeviceProvider` 构造抽象（Seam）。
pub trait DeviceProviderFactory: Send + Sync {
    #[cfg(feature = "fdb")]
    fn periodic_drive_probe(
        &self,
        _spec: &DynamicDeviceSpec,
        _requires_fc: bool,
    ) -> Option<PeriodicDriveProbe> {
        None
    }

    fn build_provider(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn DeviceProvider>>;

    fn open_scoped(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn ScsiTransport + Send>> {
        single_scoped_device(self.build_provider(spec)?.open_all()?)
    }

    /// Open a single drive for the runtime actor. Providers that have not
    /// proved the FC nexus during this open must perform the full query.
    #[cfg(feature = "fdb")]
    fn open_actor_drive(
        &self,
        spec: &DynamicDeviceSpec,
        requires_fc: bool,
    ) -> Result<Box<dyn ScsiTransport + Send>> {
        let device = self.open_scoped(spec)?;
        require_drive_nexus(device.as_ref(), requires_fc)?;
        Ok(device)
    }

    #[cfg(feature = "fdb")]
    fn open_scoped_read_until(
        &self,
        spec: &DynamicDeviceSpec,
        deadline: Instant,
    ) -> Result<Box<dyn ScsiTransport + Send>> {
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        let inner = self.open_scoped(spec)?;
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        Ok(Box::new(DiscoveryTransport {
            inner,
            deadline: Some(deadline),
        }))
    }
}

#[cfg(feature = "fdb")]
fn require_drive_nexus(device: &dyn ScsiTransport, requires_fc: bool) -> Result<()> {
    if (requires_fc || device.has_fc_path()) && reservation::FcPrNexus::try_read(device)?.is_none()
    {
        return Err(TapeError::NotReady("驱动器缺少可核验的 FC 注册路径".into()));
    }
    Ok(())
}

fn single_scoped_device(mut devices: Vec<ManagedDevice>) -> Result<Box<dyn ScsiTransport + Send>> {
    if devices.len() != 1 {
        return Err(TapeError::NotReady(format!(
            "单一设备运行时须绑定唯一设备，实际匹配 {} 台",
            devices.len()
        )));
    }
    Ok(devices.pop().expect("已验证唯一设备").dev)
}

/// 生产实现：校验 `changer_target_port` 与 FC 多路径唯一性后动态绑定真实 `/dev/sg*` 设备。
#[derive(Debug, Clone, Default)]
pub struct SgDeviceProviderFactory;

impl SgDeviceProviderFactory {
    pub fn new() -> Self {
        Self
    }
}

struct DynamicSgProvider {
    spec: DynamicDeviceSpec,
}

/// 单条换带器路径的 FC Target Port 解析状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangerPathPort<'a> {
    /// 已确认非 FC 路径（无 `rport-`）。
    NonFc,
    /// 已规范化的 FC Target Port WWPN。
    Fc(&'a str),
    /// 读取或规范化 FC Target Port 失败，禁止降级为非 FC 路径。
    Error,
}

/// 单节点换带器路径绑定结果，用于统一前置校验（`validate_preflight`）与
/// 运行时动态绑定（`DynamicSgProvider::open_all` / `SimDynamicProvider::open_all`）的唯一性判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangerPathBinding {
    /// 本节点未匹配到目标换带器路径。
    NotFound,
    /// 本节点唯一匹配 1 条换带器路径（索引为在输入列表中的位置）。
    Unique(usize),
    /// FC 换带器未指定 `changer_target_port`，禁止按 sg 顺序选择预留域。
    FcPortRequired,
    /// 换带器存在读取或规范化 FC Target Port 失败的路径，无法确认唯一预留域。
    PortReadError,
    /// 在目标端口（或非 FC 模式下）存在多条换带器路径，无法确认唯一预留域。
    Ambiguous {
        port: Option<String>,
        path_count: usize,
    },
}

/// 单节点驱动器路径绑定结果，用于统一前置校验与运行时动态绑定的唯一性判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrivePathBinding {
    /// 本节点未匹配到目标驱动器路径。
    NotFound,
    /// 本节点唯一匹配 1 条驱动器路径（索引为在输入列表中的位置）。
    Unique(usize),
    /// 本节点存在多条匹配同一驱动器序列号的路径，无法唯一绑定。
    Ambiguous { path_count: usize },
}

/// 按单节点驱动器路径数量判定唯一绑定结果。
pub fn evaluate_drive_path_binding(path_count: usize) -> DrivePathBinding {
    match path_count {
        0 => DrivePathBinding::NotFound,
        1 => DrivePathBinding::Unique(0),
        path_count => DrivePathBinding::Ambiguous { path_count },
    }
}

/// 按各路径的 FC Target Port 解析状态（区分非 FC、有效 FC WWPN 与读取错误）判定单节点换带器唯一绑定结果。
pub fn evaluate_changer_path_binding_ports(
    path_ports: &[ChangerPathPort<'_>],
    expected_port: Option<&str>,
) -> ChangerPathBinding {
    if path_ports
        .iter()
        .any(|p| matches!(p, ChangerPathPort::Error))
    {
        return ChangerPathBinding::PortReadError;
    }
    let mut matches = Vec::new();
    for (idx, port) in path_ports.iter().enumerate() {
        match expected_port {
            None => match port {
                ChangerPathPort::Fc(_) => return ChangerPathBinding::FcPortRequired,
                ChangerPathPort::NonFc => matches.push(idx),
                ChangerPathPort::Error => unreachable!(),
            },
            Some(expected) => {
                if matches!(port, ChangerPathPort::Fc(p) if *p == expected) {
                    matches.push(idx);
                }
            }
        }
    }
    match matches.len() {
        0 => ChangerPathBinding::NotFound,
        1 => ChangerPathBinding::Unique(matches[0]),
        path_count => ChangerPathBinding::Ambiguous {
            port: expected_port.map(str::to_owned),
            path_count,
        },
    }
}

/// 按各路径的规范化 FC Target Port 判定单节点换带器唯一绑定结果。
pub fn evaluate_changer_path_binding(
    path_ports: &[Option<&str>],
    expected_port: Option<&str>,
) -> ChangerPathBinding {
    let ports: Vec<ChangerPathPort<'_>> = path_ports
        .iter()
        .map(|p| match p {
            Some(port) => ChangerPathPort::Fc(port),
            None => ChangerPathPort::NonFc,
        })
        .collect();
    evaluate_changer_path_binding_ports(&ports, expected_port)
}

/// 按单节点换带器路径总数与各 FC WWPN 的路径计数判定唯一绑定结果。
/// 与 [`evaluate_changer_path_binding_ports`] 共享同一规则。
pub fn evaluate_changer_port_counts(
    total_paths: usize,
    fc_port_path_counts: &BTreeMap<String, usize>,
    expected_port: Option<&str>,
) -> ChangerPathBinding {
    evaluate_changer_port_counts_with_errors(total_paths, fc_port_path_counts, 0, expected_port)
}

/// 按单节点换带器路径总数、各 FC WWPN 路径计数及端口读取错误路径数判定唯一绑定结果。
pub fn evaluate_changer_port_counts_with_errors(
    total_paths: usize,
    fc_port_path_counts: &BTreeMap<String, usize>,
    fc_port_error_paths: usize,
    expected_port: Option<&str>,
) -> ChangerPathBinding {
    let fc_total: usize = fc_port_path_counts.values().sum();
    let non_fc_count = total_paths.saturating_sub(fc_total.saturating_add(fc_port_error_paths));
    let mut ports: Vec<ChangerPathPort<'_>> = Vec::with_capacity(total_paths);
    for _ in 0..fc_port_error_paths {
        ports.push(ChangerPathPort::Error);
    }
    for (port, &count) in fc_port_path_counts {
        for _ in 0..count {
            ports.push(ChangerPathPort::Fc(port.as_str()));
        }
    }
    for _ in 0..non_fc_count {
        ports.push(ChangerPathPort::NonFc);
    }
    evaluate_changer_path_binding_ports(&ports, expected_port)
}

#[cfg(test)]
fn open_targets(
    targets: Vec<ProbeTarget>,
    spec: &DynamicDeviceSpec,
    node_label: Option<u64>,
) -> Result<Vec<ManagedDevice>> {
    open_targets_with_explicit_paths(
        targets,
        spec,
        node_label,
        &BTreeSet::new(),
        &BTreeSet::new(),
        None,
    )
}

fn open_targets_with_explicit_paths(
    targets: Vec<ProbeTarget>,
    spec: &DynamicDeviceSpec,
    node_label: Option<u64>,
    explicit: &BTreeSet<&Path>,
    exclusions: &BTreeSet<&Path>,
    deadline: Option<Instant>,
) -> Result<Vec<ManagedDevice>> {
    if spec.changer_serial.is_none() && spec.drive_serials.is_empty() {
        return Ok(Vec::new());
    }
    let expected_port = spec
        .changer_target_port
        .as_deref()
        .map(normalize_fc_target_port)
        .transpose()?;

    let scoped_changer_read = deadline.is_some()
        && explicit.is_empty()
        && exclusions.is_empty()
        && spec.drive_serials.is_empty()
        && expected_port.is_some()
        && matches!(targets.as_slice(), [target]
            if target.serial_confirmed
                && target.cached_serial.as_ref() == spec.changer_serial.as_ref()
                && target.cached_serial.is_some()
                && target.fc_target_port.as_ref().is_ok_and(|port| *port == expected_port));

    let mut changer_candidates: Vec<(
        String,
        String,
        Result<Option<String>>,
        Box<dyn ScsiTransport + Send>,
    )> = Vec::new();
    let mut drive_candidates: BTreeMap<String, Vec<(String, Box<dyn ScsiTransport + Send>)>> =
        BTreeMap::new();

    for target in targets {
        let path = Path::new(&target.device_path);
        let excluded = exclusions.contains(path);
        let requested = explicit.contains(path) || excluded;
        if !requested
            && let Some(cached) = target.cached_serial.as_deref()
            && spec.changer_serial.as_deref() != Some(cached)
            && !spec.drive_serials.iter().any(|d| d == cached)
        {
            continue;
        }
        remaining_discovery_timeout(deadline, u32::MAX)?;
        let open = match deadline {
            Some(deadline) => Box::new(move || {
                remaining_discovery_timeout(Some(deadline), u32::MAX)?;
                Ok(Box::new(DiscoveryTransport {
                    inner: (target.open)()?,
                    deadline: Some(deadline),
                }) as Box<dyn ScsiTransport + Send>)
            }),
            None => target.open,
        };
        let (dev, inq, serial) = match probe_target_identity(
            &target.device_path,
            open,
            target.cached_serial.as_deref(),
            target.sg_identity.as_ref(),
            scoped_changer_read,
            || {},
            |_, _| {},
        ) {
            Ok(Some(probed)) => probed,
            Ok(None) if !requested => continue,
            Ok(None) => {
                return Err(TapeError::NotReady(format!(
                    "离线候选路径 {} 不是磁带设备",
                    target.device_path
                )));
            }
            Err(error)
                if requested || target.cached_serial.is_some() || target.sg_identity.is_some() =>
            {
                return Err(error);
            }
            Err(error) => {
                if unresolved_path_may_match(None, target.fc_target_port.as_ref().ok(), spec) {
                    return Err(error);
                }
                continue;
            }
        };
        let kind = match inq.peripheral_type {
            PERIPHERAL_TYPE_CHANGER => DeviceKind::Changer,
            PERIPHERAL_TYPE_TAPE => DeviceKind::Drive,
            _ => continue,
        };
        if excluded {
            if spec.changer_serial.as_deref() == Some(serial.as_str())
                || spec.drive_serials.contains(&serial)
            {
                return Err(TapeError::NotReady(format!(
                    "离线排除路径 {} 实际属于原设备范围（{serial}）",
                    target.device_path
                )));
            }
            continue;
        }
        if (spec.changer_serial.as_ref() == Some(&serial) || spec.drive_serials.contains(&serial))
            && (spec
                .expected_model
                .as_ref()
                .is_some_and(|(v, p)| v != &inq.vendor || p != &inq.product)
                || (!spec.registered_models.is_empty()
                    && !spec
                        .registered_models
                        .get(&serial)
                        .is_some_and(|(v, p)| v == &inq.vendor && p == &inq.product)))
        {
            return Err(TapeError::NotReady(format!(
                "设备 {serial} 与纳管时确认的厂商或型号不一致"
            )));
        }
        match kind {
            DeviceKind::Changer if spec.changer_serial.as_deref() == Some(serial.as_str()) => {
                if requested
                    && target
                        .fc_target_port
                        .as_ref()
                        .map_err(|error| TapeError::NotReady(error.to_string()))?
                        != &expected_port
                {
                    return Err(TapeError::NotReady(format!(
                        "离线候选路径 {} 不匹配机械手 FC 目标端口",
                        target.device_path
                    )));
                }
                if expected_port.is_none()
                    || target
                        .fc_target_port
                        .as_ref()
                        .is_ok_and(|port| *port == expected_port)
                {
                    inq.require_changer_inventory()?;
                }
                changer_candidates.push((target.device_path, serial, target.fc_target_port, dev));
            }
            DeviceKind::Drive if spec.drive_serials.iter().any(|d| d == &serial) => {
                #[cfg(feature = "fdb")]
                if let Some(port) = target
                    .fc_target_port
                    .as_ref()
                    .map_err(|e| TapeError::NotReady(e.to_string()))?
                    && !reservation::FcPrNexus::try_read_after_inquiry(dev.as_ref(), Some(&inq))?
                        .is_some_and(|n| *port == format!("0x{:016x}", n.target))
                {
                    return Err(TapeError::NotReady(format!(
                        "驱动器 {serial} 缺少匹配的 FC 发令路径"
                    )));
                }
                drive_candidates
                    .entry(serial)
                    .or_default()
                    .push((target.device_path, dev));
            }
            _ if requested => {
                return Err(TapeError::NotReady(format!(
                    "离线候选路径 {} 的设备 {serial} 不属于原设备范围",
                    target.device_path
                )));
            }
            _ => {}
        }
    }

    let mut found = Vec::new();
    let node_prefix = node_label
        .map(|id| format!("节点 {id} "))
        .unwrap_or_default();

    if let Some(expected_changer) = &spec.changer_serial {
        let mut first_port_err: Option<String> = None;
        let port_states: Vec<ChangerPathPort<'_>> = changer_candidates
            .iter()
            .map(|(path, _, port_res, _)| match port_res {
                Ok(Some(port)) => ChangerPathPort::Fc(port.as_str()),
                Ok(None) => ChangerPathPort::NonFc,
                Err(err) => {
                    if first_port_err.is_none() {
                        first_port_err = Some(format!("{path}: {err}"));
                    }
                    ChangerPathPort::Error
                }
            })
            .collect();

        match evaluate_changer_path_binding_ports(&port_states, expected_port.as_deref()) {
            ChangerPathBinding::Unique(idx) => {
                let (path, serial, _, dev) = changer_candidates.swap_remove(idx);
                found.push(ManagedDevice {
                    name: format!("{serial} ({path})"),
                    serial,
                    kind: DeviceKind::Changer,
                    dev,
                });
            }
            ChangerPathBinding::NotFound => {
                return Err(TapeError::NotReady(format!(
                    "{node_prefix}找不到序列号为 {expected_changer} 的换带器（须匹配 FC 目标端口 {expected_port:?}）"
                )));
            }
            ChangerPathBinding::FcPortRequired => {
                return Err(TapeError::NotReady(
                    "FC 换带器必须配置 changer_target_port，禁止按 sg 顺序选择预留域".into(),
                ));
            }
            ChangerPathBinding::PortReadError => {
                return Err(TapeError::NotReady(format!(
                    "{node_prefix}换带器 {expected_changer} 存在 FC 目标端口读取失败的路径（{}），无法确认唯一预留域",
                    first_port_err.unwrap_or_else(|| "未知端口错误".into())
                )));
            }
            ChangerPathBinding::Ambiguous { port, path_count } => {
                return Err(TapeError::NotReady(match port {
                    Some(port) => format!(
                        "FC 换带器在目标端口 {port} 下存在 {path_count} 个路径，无法确认唯一预留域"
                    ),
                    None => "非 FC 换带器存在多个路径，无法确认统一预留域".into(),
                }));
            }
        }
    }

    let mut seen_drives = BTreeSet::new();
    for drive_serial in &spec.drive_serials {
        if !seen_drives.insert(drive_serial.as_str()) {
            continue;
        }
        let mut candidates = drive_candidates.remove(drive_serial).unwrap_or_default();
        match evaluate_drive_path_binding(candidates.len()) {
            DrivePathBinding::Unique(idx) => {
                let (path, dev) = candidates.swap_remove(idx);
                found.push(ManagedDevice {
                    name: format!("{drive_serial} ({path})"),
                    serial: drive_serial.clone(),
                    kind: DeviceKind::Drive,
                    dev,
                });
            }
            DrivePathBinding::NotFound => {
                return Err(TapeError::NotReady(format!(
                    "{node_prefix}找不到序列号为 {drive_serial} 的磁带驱动器"
                )));
            }
            DrivePathBinding::Ambiguous { path_count } => {
                let paths: Vec<&str> = candidates.iter().map(|(p, _)| p.as_str()).collect();
                return Err(TapeError::NotReady(format!(
                    "{node_prefix}驱动器 {drive_serial} 存在 {path_count} 条重复路径 [{}]，无法唯一绑定",
                    paths.join(", ")
                )));
            }
        }
    }

    Ok(found)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SgPathIdentity {
    device: PathBuf,
    sysfs_inode: u64,
    wwpn: std::result::Result<Option<String>, String>,
    peripheral_type: Option<u8>,
}

impl SgPathIdentity {
    fn capture(path: &Path) -> Result<Self> {
        Self::capture_in(Path::new("/sys"), path)
    }

    fn capture_in(sysfs: &Path, path: &Path) -> Result<Self> {
        let device = std::fs::canonicalize(
            sysfs
                .join("class/scsi_generic")
                .join(
                    path.file_name()
                        .ok_or_else(|| TapeError::NotReady("sg 路径无效".into()))?,
                )
                .join("device"),
        )?;
        Ok(Self {
            sysfs_inode: std::fs::metadata(&device)?.ino(),
            wwpn: fc_target_port_for_device(sysfs, &device).map_err(|error| error.to_string()),
            peripheral_type: std::fs::read_to_string(device.join("type"))
                .ok()
                .and_then(|value| value.trim().parse().ok()),
            device,
        })
    }

    fn may_match(&self, spec: &DynamicDeviceSpec) -> bool {
        unresolved_path_may_match(self.peripheral_type, self.wwpn.as_ref().ok(), spec)
    }

    fn may_be_tape_device(&self) -> bool {
        matches!(
            self.peripheral_type,
            None | Some(PERIPHERAL_TYPE_TAPE | PERIPHERAL_TYPE_CHANGER)
        )
    }

    fn verify(&self, current: &Self, opened_address: &str) -> Result<()> {
        if self != current
            || self.device.file_name().and_then(|name| name.to_str()) != Some(opened_address)
        {
            return Err(TapeError::NotReady(
                "sg 路径或 FC 目标端口在打开期间变化".into(),
            ));
        }
        Ok(())
    }

    fn open_verified(&self, path: &Path, display: &str) -> Result<ScsiDevice> {
        let mut dev = ScsiDevice::open(display)?;
        self.verify(&Self::capture(path)?, &dev.scsi_address()?)?;
        // A failed WWPN lookup is not evidence of a non-FC transport. The
        // canonical sysfs path, inode and open fd's SCSI address matched above.
        dev.opened_non_fc = matches!(self.wwpn, Ok(None));
        if let Ok(Some(port)) = &self.wwpn {
            dev.opened_fc_target = Some(
                u64::from_str_radix(port.trim_start_matches("0x"), 16)
                    .map_err(|_| TapeError::NotReady("FC WWPN 无效".into()))?,
            );
        }
        Ok(dev)
    }
}

#[derive(Default)]
struct SgSerialHints {
    // A matching path identity with no serial suppresses the stale sysfs hint
    // until a new read-only probe confirms the remapped LUN.
    entries: BTreeMap<PathBuf, (SgPathIdentity, Option<String>)>,
    snapshot: Option<Arc<SgPathSnapshot>>,
    pending_resolution: BTreeMap<PathBuf, (SgPathIdentity, Instant)>,
    in_flight: BTreeMap<PathBuf, (SgPathIdentity, bool)>,
    workers: usize,
    retry_at: BTreeMap<PathBuf, (SgPathIdentity, Instant)>,
}

impl SgSerialHints {
    fn get(&self, path: &Path, identity: &SgPathIdentity) -> Option<Option<String>> {
        self.entries
            .get(path)
            .filter(|(saved, _)| saved == identity)
            .map(|(_, serial)| serial.clone())
    }

    fn remember(&mut self, path: PathBuf, identity: SgPathIdentity, serial: Option<String>) {
        if let Some((_, invalidated)) = self.in_flight.get_mut(&path) {
            *invalidated = true;
        }
        if serial.is_some()
            && self
                .pending_resolution
                .get(&path)
                .is_some_and(|(queued, _)| queued == &identity)
        {
            self.pending_resolution.remove(&path);
        }
        if serial.is_some() {
            self.retry_at.remove(&path);
        }
        if self.get(&path, &identity).as_ref() != Some(&serial) {
            self.entries.insert(path, (identity, serial));
            self.snapshot = None;
        }
    }

    fn schedule_resolution(
        &mut self,
        paths: Vec<(PathBuf, SgPathIdentity)>,
        now: Instant,
    ) -> usize {
        self.retry_at.retain(|_, (_, at)| *at > now);
        for (path, identity) in paths {
            if self.get(&path, &identity).flatten().is_some()
                || self
                    .in_flight
                    .get(&path)
                    .is_some_and(|(active, invalidated)| !invalidated && active == &identity)
                || self
                    .retry_at
                    .get(&path)
                    .is_some_and(|(saved, _)| saved == &identity)
            {
                continue;
            }
            if let Some((queued, _)) = self.pending_resolution.get_mut(&path) {
                *queued = identity;
            } else if self.pending_resolution.len() < SG_IDENTITY_QUEUE_LIMIT {
                self.pending_resolution.insert(path, (identity, now));
            }
        }
        let available = self
            .pending_resolution
            .keys()
            .filter(|path| !self.in_flight.contains_key(*path))
            .count();
        let wanted = (self.in_flight.len() + available).min(SG_IDENTITY_WORKERS);
        let start = wanted.saturating_sub(self.workers);
        self.workers += start;
        start
    }

    fn take_resolution(&mut self) -> Option<(PathBuf, SgPathIdentity)> {
        let next = self
            .pending_resolution
            .iter()
            .filter(|(path, _)| !self.in_flight.contains_key(*path))
            .min_by_key(|(_, (_, queued_at))| *queued_at)
            .map(|(path, _)| path.clone());
        if let Some(path) = next {
            let (identity, _) = self
                .pending_resolution
                .remove(&path)
                .expect("已选中待探测路径");
            self.in_flight
                .insert(path.clone(), (identity.clone(), false));
            Some((path, identity))
        } else {
            self.workers -= 1;
            None
        }
    }

    fn finish_resolution(&mut self, path: PathBuf, identity: SgPathIdentity, now: Instant) {
        let prior = self.in_flight.remove(&path);
        if prior.is_some_and(|(_, invalidated)| !invalidated)
            && self.get(&path, &identity).flatten().is_none()
        {
            self.retry_at
                .insert(path, (identity, now + Duration::from_secs(1)));
        }
    }

    fn scoped_snapshot(
        &mut self,
        topology: impl Fn() -> Option<SgTopologyStamp>,
        enumerate: impl Fn() -> Result<Vec<PathBuf>>,
        capture: impl Fn(&Path) -> Result<SgPathIdentity>,
    ) -> Result<Arc<SgPathSnapshot>> {
        for _ in 0..3 {
            let before = topology();
            if let Some(snapshot) = &self.snapshot
                && before.is_some()
                && snapshot.stamp == before
                && snapshot.captured.elapsed() < Duration::from_secs(1)
            {
                return Ok(snapshot.clone());
            }

            let paths = enumerate()?;
            let mut by_serial = BTreeMap::<_, Vec<_>>::new();
            let mut unresolved = Vec::new();
            for path in &paths {
                let identity = capture(path).map_err(|error| error.to_string());
                if identity.as_ref().is_ok_and(|id| !id.may_be_tape_device()) {
                    continue;
                }
                // sysfs VPD survives a daemon restart and can still identify
                // the previous LUN. A scope may exclude an alias only after a
                // read-only VPD probe in this process has confirmed its identity.
                let serial = identity
                    .as_ref()
                    .ok()
                    .and_then(|id| self.get(path, id).flatten());
                let observation = SgPathObservation {
                    path: path.clone(),
                    identity,
                    node_identity: SgNodeIdentity::capture(path),
                    serial,
                };
                if let Some(serial) = &observation.serial {
                    by_serial
                        .entry(serial.clone())
                        .or_default()
                        .push(observation);
                } else {
                    unresolved.push(observation);
                }
            }
            if topology() != before {
                continue;
            }
            let current: BTreeSet<_> = paths.iter().collect();
            self.entries.retain(|path, _| current.contains(path));
            self.retry_at.retain(|path, _| current.contains(path));
            if !self.pending_resolution.is_empty() {
                let unresolved_identities: BTreeMap<_, _> = unresolved
                    .iter()
                    .filter_map(|entry| Some((&entry.path, entry.identity.as_ref().ok()?)))
                    .collect();
                self.pending_resolution.retain(|path, (identity, _)| {
                    unresolved_identities.get(path).copied() == Some(&*identity)
                });
            }
            let snapshot = Arc::new(SgPathSnapshot {
                stamp: before,
                captured: Instant::now(),
                by_serial,
                unresolved,
            });
            self.snapshot = Some(snapshot.clone());
            return Ok(snapshot);
        }
        Err(sg_topology_changed())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SgTopologyStamp {
    uevent_sequence: u64,
    dev_identity: (u64, u64),
    dev_mtime: (i64, i64),
    dev_ctime: (i64, i64),
}

impl SgTopologyStamp {
    fn read() -> Option<Self> {
        let dev = std::fs::metadata("/dev").ok()?;
        Some(Self {
            // The kernel reports SCSI path changes before udev necessarily updates /dev.
            uevent_sequence: std::fs::read_to_string("/sys/kernel/uevent_seqnum")
                .ok()?
                .trim()
                .parse()
                .ok()?,
            dev_identity: (dev.dev(), dev.ino()),
            dev_mtime: (dev.mtime(), dev.mtime_nsec()),
            dev_ctime: (dev.ctime(), dev.ctime_nsec()),
        })
    }
}

fn sg_topology_changed() -> TapeError {
    TapeError::NotReady("确认设备路径唯一性期间 sg 拓扑发生变化".into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SgNodeIdentity {
    dev: u64,
    inode: u64,
    rdev: u64,
    ctime: (i64, i64),
}

impl SgNodeIdentity {
    fn capture(path: &Path) -> Option<Self> {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_char_device() {
            return None;
        }
        Some(Self {
            dev: metadata.dev(),
            inode: metadata.ino(),
            rdev: metadata.rdev(),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
struct SgPathObservation {
    path: PathBuf,
    identity: std::result::Result<SgPathIdentity, String>,
    node_identity: Option<SgNodeIdentity>,
    serial: Option<String>,
}

impl SgPathObservation {
    fn may_match(&self, spec: &DynamicDeviceSpec) -> bool {
        self.identity
            .as_ref()
            .map_or(true, |identity| identity.may_match(spec))
    }
}

struct SgPathSnapshot {
    stamp: Option<SgTopologyStamp>,
    captured: Instant,
    by_serial: BTreeMap<String, Vec<SgPathObservation>>,
    unresolved: Vec<SgPathObservation>,
}

impl SgPathSnapshot {
    fn known_scope<'a>(
        &'a self,
        spec: &'a DynamicDeviceSpec,
    ) -> impl Iterator<Item = &'a SgPathObservation> {
        let serials: BTreeSet<_> = spec
            .changer_serial
            .iter()
            .chain(&spec.drive_serials)
            .collect();
        serials
            .into_iter()
            .filter_map(|serial| self.by_serial.get(serial))
            .flatten()
            .filter(move |entry| entry.may_match(spec))
    }

    fn unresolved_scope<'a>(
        &'a self,
        spec: &'a DynamicDeviceSpec,
    ) -> impl Iterator<Item = &'a SgPathObservation> {
        self.unresolved.iter().filter(|entry| entry.may_match(spec))
    }

    fn has_same_scope(&self, current: &Self, spec: &DynamicDeviceSpec) -> bool {
        self.known_scope(spec).eq(current.known_scope(spec))
            && self
                .unresolved_scope(spec)
                .eq(current.unresolved_scope(spec))
    }

    fn select_with_resolver(
        &self,
        spec: &DynamicDeviceSpec,
        resolve: impl FnOnce(Vec<(PathBuf, SgPathIdentity)>),
    ) -> Result<Vec<ProbeTarget>> {
        let observations = self
            .known_scope(spec)
            .chain(self.unresolved_scope(spec))
            .map(|entry| {
                (
                    entry.path.clone(),
                    entry.identity.clone().map_err(TapeError::NotReady),
                    entry.serial.clone(),
                    entry.serial.is_some(),
                )
            });
        select_observed_sg_targets(observations, Some(spec), resolve)
    }

    #[cfg(test)]
    fn select(&self, spec: &DynamicDeviceSpec) -> Result<Vec<ProbeTarget>> {
        self.select_with_resolver(spec, |_| {})
    }
}

fn sg_serial_hints() -> &'static Mutex<SgSerialHints> {
    static HINTS: OnceLock<Mutex<SgSerialHints>> = OnceLock::new();
    HINTS.get_or_init(Mutex::default)
}

fn remember_sg_serial(path: PathBuf, identity: SgPathIdentity, serial: Option<String>) {
    if SgPathIdentity::capture(&path).is_ok_and(|current| current == identity) {
        let mut hints = sg_serial_hints().lock().unwrap_or_else(|e| e.into_inner());
        if hints.get(&path, &identity).as_ref() != Some(&serial) {
            invalidate_sg_scope();
        }
        hints.remember(path, identity, serial);
    }
}

fn same_sg_snapshot(next: &Arc<SgPathSnapshot>, old: &Arc<SgPathSnapshot>) -> bool {
    Arc::ptr_eq(next, old)
        || (next.stamp == old.stamp
            && next.by_serial == old.by_serial
            && next.unresolved == old.unresolved)
}
fn irrelevant_nvme_refresh(
    previous: &SgPathSnapshot,
    current: &SgPathSnapshot,
    unrelated_events: impl FnOnce(u64, u64) -> bool,
) -> bool {
    let (Some(previous_stamp), Some(current_stamp)) = (&previous.stamp, &current.stamp) else {
        return false;
    };
    let complete_events = unrelated_events(
        previous_stamp.uevent_sequence,
        current_stamp.uevent_sequence,
    );
    complete_events
        && previous_stamp.dev_identity == current_stamp.dev_identity
        && previous.by_serial == current.by_serial
        && previous.unresolved == current.unresolved
        && current
            .by_serial
            .values()
            .flatten()
            .chain(&current.unresolved)
            .all(|observation| observation.node_identity.is_some() && observation.identity.is_ok())
}

fn current_sg_snapshot() -> Result<(Arc<SgPathSnapshot>, u64)> {
    let mut hints = sg_serial_hints().lock().unwrap_or_else(|e| e.into_inner());
    let mut events = sg_events().lock().unwrap_or_else(|e| e.into_inner());
    let previous = hints.snapshot.clone();
    let changed = std::cell::Cell::new(false);
    let snapshot = hints.scoped_snapshot(
        || {
            let stamp = SgTopologyStamp::read();
            if previous.as_ref().is_none_or(|old| old.stamp != stamp) && !changed.replace(true) {
                SG_SCOPE_REVISION.fetch_add(1, Ordering::Release);
            }
            stamp
        },
        enumerate_sg_nodes,
        SgPathIdentity::capture,
    );
    if changed.get() {
        let irrelevant = matches!((&snapshot, previous.as_ref()), (Ok(next), Some(old))
        if irrelevant_nvme_refresh(old, next, |from, to| {
            events.as_mut().is_some_and(|events| events.unrelated_between(from, to))
        }));
        if irrelevant {
            log::debug!("连续 NVMe block 事件及实际 SG 节点身份核验通过，保留原执行通道");
        } else {
            SG_SCOPE_DISRUPTION.fetch_add(1, Ordering::Release);
        }
    } else if !matches!((&snapshot, previous), (Ok(next), Some(old)) if same_sg_snapshot(next,&old))
    {
        invalidate_sg_scope();
    }
    Ok((snapshot?, SG_SCOPE_REVISION.load(Ordering::Acquire)))
}

fn resolve_uncached_sg_paths(paths: Vec<(PathBuf, SgPathIdentity)>) {
    if paths.is_empty() {
        return;
    }
    let hints = sg_serial_hints();
    let start = hints
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .schedule_resolution(paths, Instant::now());
    for _ in 0..start {
        if let Err(error) = std::thread::Builder::new()
            .name("ltfsd-device-identity".into())
            .spawn(move || {
                run_sg_resolution(hints, |path, identity| {
                    let device = identity.open_verified(path, path.to_str()?).ok()?;
                    read_unit_serial(&device).filter(|_| {
                        SgPathIdentity::capture(path).is_ok_and(|saved| saved == *identity)
                    })
                })
            })
        {
            hints.lock().unwrap_or_else(|e| e.into_inner()).workers -= 1;
            log::warn!("启动 sg 设备识别线程失败：{error}");
        }
    }
}

fn run_sg_resolution(
    hints: &Mutex<SgSerialHints>,
    probe: impl Fn(&Path, &SgPathIdentity) -> Option<String>,
) {
    loop {
        let job = hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_resolution();
        let Some((path, identity)) = job else { return };
        let serial = probe(&path, &identity);
        let mut state = hints.lock().unwrap_or_else(|e| e.into_inner());
        // Drop observations for an identity superseded while the probe was in flight.
        if let Some(serial) = serial
            && state
                .in_flight
                .get(&path)
                .is_some_and(|(_, invalidated)| !invalidated)
            && state
                .pending_resolution
                .get(&path)
                .is_none_or(|(next, _)| *next == identity)
        {
            invalidate_sg_scope();
            state.remember(path.clone(), identity.clone(), Some(serial));
        }
        state.finish_resolution(path, identity, Instant::now());
    }
}

fn sg_probe_targets() -> Result<Vec<ProbeTarget>> {
    let paths = enumerate_sg_nodes()?;
    select_sg_probe_targets(
        paths,
        None,
        |path| {
            let identity = SgPathIdentity::capture(path);
            let live_hint = identity.as_ref().ok().and_then(|expected| {
                sg_serial_hints()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(path, expected)
            });
            let serial_confirmed = live_hint.as_ref().is_some_and(Option::is_some);
            let cached_serial = live_hint.unwrap_or_else(|| {
                identity
                    .as_ref()
                    .ok()
                    .and_then(|id| sysfs_device_unit_serial(&id.device))
            });
            (identity, cached_serial, serial_confirmed)
        },
        resolve_uncached_sg_paths,
    )
}

/// Open only configured identities or explicitly supplied offline candidate paths.
#[cfg(feature = "fdb")]
pub(super) fn open_offline_sg_scope(
    spec: &DynamicDeviceSpec,
    candidates: &[PathBuf],
    exclusions: &[PathBuf],
) -> Result<Vec<ManagedDevice>> {
    open_offline_targets(sg_probe_targets()?, spec, candidates, exclusions)
}

#[cfg(feature = "fdb")]
fn open_offline_targets(
    targets: Vec<ProbeTarget>,
    spec: &DynamicDeviceSpec,
    candidates: &[PathBuf],
    excluded_paths: &[PathBuf],
) -> Result<Vec<ManagedDevice>> {
    let mut explicit = BTreeSet::new();
    let mut exclusions = BTreeSet::new();
    for (path, exclude) in candidates
        .iter()
        .map(|path| (path, false))
        .chain(excluded_paths.iter().map(|path| (path, true)))
    {
        if path.parent() != Some(Path::new("/dev"))
            || !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.strip_prefix("sg")
                        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                })
            || !explicit.insert(path.as_path())
        {
            return Err(TapeError::NotReady(format!(
                "离线核验候选路径无效或重复：{}",
                path.display()
            )));
        }
        if exclude {
            exclusions.insert(path.as_path());
        }
    }
    let expected_port = spec
        .changer_target_port
        .as_deref()
        .map(normalize_fc_target_port)
        .transpose()?;
    if let Some(missing) = explicit.iter().find(|path| {
        !targets
            .iter()
            .any(|target| Path::new(&target.device_path) == **path && target.sg_identity.is_some())
    }) {
        return Err(TapeError::NotReady(format!(
            "无法核验离线候选设备路径 {}",
            missing.display()
        )));
    }
    let mut selected = Vec::new();
    for target in targets {
        let requested = explicit.contains(Path::new(&target.device_path));
        if exclusions.contains(Path::new(&target.device_path)) {
            selected.push(target);
            continue;
        }
        let known_changer = target
            .cached_serial
            .as_ref()
            .is_some_and(|serial| spec.changer_serial.as_ref() == Some(serial));
        let known_drive = target
            .cached_serial
            .as_ref()
            .is_some_and(|serial| spec.drive_serials.contains(serial));
        if !requested
            && !known_changer
            && !known_drive
            && (!target.serial_confirmed || target.cached_serial.is_none())
            && target
                .sg_identity
                .as_ref()
                .is_none_or(|identity| identity.may_match(spec))
        {
            return Err(TapeError::NotReady(format!(
                "路径 {} 的设备身份未确认，请使用 --offline-sg-path 或 --offline-sg-exclude-path 授权实时核验",
                target.device_path
            )));
        }
        let kind = target
            .sg_identity
            .as_ref()
            .and_then(|id| id.peripheral_type);
        let only_changer = kind == Some(PERIPHERAL_TYPE_CHANGER)
            || (kind.is_none() && known_changer && spec.drive_serials.is_empty());
        if only_changer
            && (known_changer || requested)
            && target
                .fc_target_port
                .as_ref()
                .map_err(|error| TapeError::NotReady(error.to_string()))?
                != &expected_port
        {
            if requested {
                return Err(TapeError::NotReady(format!(
                    "离线候选路径 {} 不匹配机械手 FC 目标端口",
                    target.device_path
                )));
            }
            continue;
        }
        if requested || known_changer || known_drive {
            selected.push(target);
        }
    }
    open_targets_with_explicit_paths(selected, spec, None, &explicit, &exclusions, None)
}

fn select_sg_probe_targets(
    paths: Vec<PathBuf>,
    spec: Option<&DynamicDeviceSpec>,
    observe: impl Fn(&Path) -> (Result<SgPathIdentity>, Option<String>, bool),
    resolve: impl FnOnce(Vec<(PathBuf, SgPathIdentity)>),
) -> Result<Vec<ProbeTarget>> {
    let observations = paths.into_iter().map(|path| {
        let (identity, serial, serial_confirmed) = observe(&path);
        (path, identity, serial, serial_confirmed)
    });
    select_observed_sg_targets(observations, spec, resolve)
}

fn select_observed_sg_targets(
    observations: impl Iterator<Item = (PathBuf, Result<SgPathIdentity>, Option<String>, bool)>,
    spec: Option<&DynamicDeviceSpec>,
    resolve: impl FnOnce(Vec<(PathBuf, SgPathIdentity)>),
) -> Result<Vec<ProbeTarget>> {
    let mut unresolved = Vec::new();
    let mut targets = Vec::new();
    let mut pending_path = None;
    for (path, identity, cached_serial, serial_confirmed) in observations {
        let Some(device_path) = path.to_str().map(str::to_owned) else {
            continue;
        };
        if identity.as_ref().is_ok_and(|id| !id.may_be_tape_device()) {
            continue;
        }
        if let Some(spec) = spec
            && (!serial_confirmed || cached_serial.is_none())
        {
            // 尚无排除证据的路径保留在唯一性判定内，实时查询由后台执行。
            if identity.as_ref().map_or(true, |id| id.may_match(spec)) {
                pending_path.get_or_insert(device_path);
                if let Ok(identity) = identity {
                    unresolved.push((path, identity));
                }
            }
            continue;
        }
        targets.push(sg_probe_target(
            path,
            device_path,
            cached_serial,
            serial_confirmed,
            identity,
        ));
    }
    resolve(unresolved);
    if let Some(path) = pending_path {
        return Err(TapeError::NotReady(format!(
            "设备 {path} 的身份未确认，无法确认范围内设备的路径唯一性"
        )));
    }
    Ok(targets)
}

fn sg_probe_target(
    path: PathBuf,
    device_path: String,
    cached_serial: Option<String>,
    serial_confirmed: bool,
    identity: Result<SgPathIdentity>,
) -> ProbeTarget {
    let fc_target_port = identity
        .as_ref()
        .map_err(|error| TapeError::NotReady(error.to_string()))
        .and_then(|id| id.wwpn.clone().map_err(TapeError::NotReady));
    let open_path = device_path.clone();
    ProbeTarget {
        device_path,
        cached_serial,
        serial_confirmed,
        fc_target_port,
        sg_identity: identity.as_ref().ok().cloned(),
        open: Box::new(move || Ok(Box::new(identity?.open_verified(&path, &open_path)?))),
    }
}

impl DeviceProvider for DynamicSgProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        self.open_with_deadline(None)
    }
}

impl DynamicSgProvider {
    fn open_with_deadline(&self, deadline: Option<Instant>) -> Result<Vec<ManagedDevice>> {
        if self.spec.changer_serial.is_none() && self.spec.drive_serials.is_empty() {
            return Ok(Vec::new());
        }
        let (devices, proof) = open_with_scoped_sg_snapshot(
            &self.spec,
            deadline,
            || current_sg_snapshot().map(|(snapshot, _)| snapshot),
            resolve_uncached_sg_paths,
            |snapshot| {
                open_targets_with_explicit_paths(
                    snapshot.select_with_resolver(&self.spec, |_| {})?,
                    &self.spec,
                    None,
                    &BTreeSet::new(),
                    &BTreeSet::new(),
                    deadline,
                )
            },
        )?;
        remaining_discovery_timeout(deadline, u32::MAX)?;
        Ok(devices
            .into_iter()
            .map(|device| ManagedDevice {
                dev: Box::new(ScopedSgTransport {
                    inner: device.dev,
                    spec: self.spec.clone(),
                    proof: proof.clone(),
                    revision: AtomicU64::new(0),
                    disruption: AtomicU64::new(0),
                }),
                ..device
            })
            .collect())
    }
}

fn resolve_scoped_snapshot(
    spec: &DynamicDeviceSpec,
    deadline: &mut Option<Instant>,
    current: impl Fn() -> Result<(Arc<SgPathSnapshot>, u64)>,
    resolve: impl Fn(Vec<(PathBuf, SgPathIdentity)>),
) -> Result<(Arc<SgPathSnapshot>, u64)> {
    let mut pending_path = None;
    loop {
        let (snapshot, revision) = current()?;
        let mut unknown = snapshot.unresolved_scope(spec);
        let first = unknown.next();
        if let Some(first) = first {
            pending_path.get_or_insert_with(|| first.path.clone());
            deadline.get_or_insert_with(|| Instant::now() + SG_IDENTITY_WAIT);
        }
        let remaining = deadline.map(|at| at.saturating_duration_since(Instant::now()));
        if remaining == Some(Duration::ZERO)
            && let Some(path) = pending_path
        {
            return Err(TapeError::NotReady(format!(
                "设备 {} 的身份未确认，无法确认范围内设备的路径唯一性",
                path.display()
            )));
        }
        let Some(first) = first else {
            drop(unknown);
            return Ok((snapshot, revision));
        };
        resolve(
            std::iter::once(first)
                .chain(unknown)
                .filter_map(|entry| {
                    Some((entry.path.clone(), entry.identity.as_ref().ok()?.clone()))
                })
                .collect(),
        );
        std::thread::sleep(remaining.unwrap_or_default().min(Duration::from_millis(10)));
    }
}

fn open_with_scoped_sg_snapshot(
    spec: &DynamicDeviceSpec,
    deadline: Option<Instant>,
    current_snapshot: impl Fn() -> Result<Arc<SgPathSnapshot>>,
    resolve: impl Fn(Vec<(PathBuf, SgPathIdentity)>),
    open: impl Fn(&SgPathSnapshot) -> Result<Vec<ManagedDevice>>,
) -> Result<(Vec<ManagedDevice>, Arc<[SgPathObservation]>)> {
    let mut identity_deadline = None;
    let mut resolved = || {
        if deadline.is_some() {
            remaining_discovery_timeout(deadline, u32::MAX)?;
            let snapshot = current_snapshot()?;
            // This phase uses the identities confirmed by its earlier census.
            // Do not queue an independent inquiry that could outlive the probe.
            if let Some(path) = snapshot.unresolved_scope(spec).next() {
                return Err(TapeError::NotReady(format!(
                    "FC 回读的候选路径 {} 尚未核实",
                    path.path.display()
                )));
            }
            return Ok(snapshot);
        }
        resolve_scoped_snapshot(
            spec,
            &mut identity_deadline,
            || current_snapshot().map(|s| (s, 0)),
            &resolve,
        )
        .map(|(snapshot, _)| snapshot)
    };
    let mut snapshot = resolved()?;
    // 全局拓扑与序列号提示只影响快照新鲜度。已打开的设备可继续使用，条件是刷新后
    // 该范围内的候选、其 SG 身份以及可能匹配的未知路径均未变化。
    for _ in 0..3 {
        let devices = match open(&snapshot) {
            Err(error @ TapeError::ScopedInquiryUnavailable { .. }) => {
                // An inquiry outage can justify trying another WWPN only
                // if it did not overlap a loss of the original path proof.
                let current = resolved()?;
                return if snapshot.has_same_scope(&current, spec) {
                    Err(error)
                } else {
                    Err(sg_topology_changed())
                };
            }
            result => result?,
        };
        let current = resolved()?;
        if Arc::ptr_eq(&snapshot, &current) || snapshot.has_same_scope(&current, spec) {
            return Ok((devices, current.known_scope(spec).cloned().collect()));
        }
        snapshot = current;
    }
    Err(sg_topology_changed())
}

struct ScopedSgTransport {
    inner: Box<dyn ScsiTransport + Send>,
    spec: DynamicDeviceSpec,
    proof: Arc<[SgPathObservation]>,
    revision: AtomicU64,
    disruption: AtomicU64,
}

impl ScopedSgTransport {
    fn wait_for_scoped_path(
        &self,
        permit_deadline: Instant,
        current: impl Fn() -> Result<(Arc<SgPathSnapshot>, u64)>,
        resolve: impl Fn(Vec<(PathBuf, SgPathIdentity)>),
        revisions: impl Fn() -> (u64, u64),
    ) -> Result<bool> {
        if self.revision.load(Ordering::Acquire) == revisions().0 {
            return Ok(false);
        }
        let budget = permit_deadline.min(Instant::now() + SG_IDENTITY_WAIT);
        let mut deadline = Some(budget);
        let lost = |detail| TapeError::OwnershipLost {
            device: self.identity().into(),
            detail,
        };
        loop {
            let (snapshot, observed_revision) =
                resolve_scoped_snapshot(&self.spec, &mut deadline, &current, &resolve)
                    .map_err(|error| lost(error.to_string()))?;
            if !self.proof.iter().eq(snapshot.known_scope(&self.spec)) {
                return Err(lost("当前设备路径或绑定范围已变更".into()));
            }
            if Instant::now() >= budget {
                return Err(lost("设备路径未在有效期内完成核验".into()));
            }
            let (current_revision, disruption) = revisions();
            if observed_revision == current_revision {
                let previous = self.disruption.swap(disruption, Ordering::AcqRel);
                self.revision.store(observed_revision, Ordering::Release);
                // A complete unrelated event interval changed only snapshot
                // freshness. All other revisions retain the original guard.
                return Ok(previous != disruption);
            }
        }
    }
}

impl ScsiTransport for ScopedSgTransport {
    #[cfg(feature = "fdb")]
    fn prepare_write_buffer(&self, bytes: usize) {
        self.inner.prepare_write_buffer(bytes);
    }

    fn verified_non_fc(&self) -> bool {
        self.inner.verified_non_fc()
    }
    fn opened_fc_target(&self) -> Option<u64> {
        self.inner.opened_fc_target()
    }
    fn pr_initiator_port(&self) -> Option<u64> {
        self.inner.pr_initiator_port()
    }

    fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
        self.inner.pr_target_port()
    }

    fn wait_for_device_path(&self, permit_deadline: Instant) -> Result<bool> {
        self.wait_for_scoped_path(
            permit_deadline,
            current_sg_snapshot,
            resolve_uncached_sg_paths,
            || {
                let disruption = SG_SCOPE_DISRUPTION.load(Ordering::Acquire);
                (SG_SCOPE_REVISION.load(Ordering::Acquire), disruption)
            },
        )
    }

    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn has_sg_session_epoch(&self) -> bool {
        self.inner.has_sg_session_epoch()
    }

    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }

    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_no_data(cdb, timeout)
    }

    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_read(cdb, data, timeout)
    }

    fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_write(cdb, data, timeout)
    }
}

impl SgDeviceProviderFactory {
    fn scoped_provider(spec: &DynamicDeviceSpec) -> Result<DynamicSgProvider> {
        let normalized_port = spec
            .changer_target_port
            .as_deref()
            .map(normalize_fc_target_port)
            .transpose()?;
        Ok(DynamicSgProvider {
            spec: DynamicDeviceSpec {
                registered_models: spec.registered_models.clone(),
                expected_model: spec.expected_model.clone(),
                changer_serial: spec.changer_serial.clone(),
                changer_target_port: normalized_port,
                drive_serials: spec.drive_serials.clone(),
            },
        })
    }
}

#[cfg(feature = "fdb")]
fn recheck_drive_ports(device: &dyn ScsiTransport, target: u64) -> Result<()> {
    if target == 0
        || !device.pr_initiator_port().is_some_and(|port| port != 0)
        || !device
            .pr_target_port()
            .is_some_and(|port| port.wwpn == target)
    {
        return Err(TapeError::OwnershipLost {
            device: device.identity().into(),
            detail: "驱动器 FC 路径在打开后变化".into(),
        });
    }
    Ok(())
}

impl DeviceProviderFactory for SgDeviceProviderFactory {
    #[cfg(feature = "fdb")]
    fn periodic_drive_probe(
        &self,
        spec: &DynamicDeviceSpec,
        requires_fc: bool,
    ) -> Option<PeriodicDriveProbe> {
        td8_probe::periodic(spec, requires_fc)
    }

    fn build_provider(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn DeviceProvider>> {
        Ok(Box::new(Self::scoped_provider(spec)?))
    }

    #[cfg(feature = "fdb")]
    fn open_actor_drive(
        &self,
        spec: &DynamicDeviceSpec,
        requires_fc: bool,
    ) -> Result<Box<dyn ScsiTransport + Send>> {
        if spec.changer_serial.is_some() || spec.drive_serials.len() != 1 {
            return Err(TapeError::NotReady("驱动器运行时须指定单台驱动器".into()));
        }
        let device = self.open_scoped(spec)?;
        // Only the SG drive path reaches this point with an opened WWPN.
        // open_targets_with_explicit_paths already verified the initiator,
        // target and RTPI against live VPD on this exact fd. Recheck sysfs
        // after the snapshot check, without issuing INQUIRY and 83h twice.
        // This observation never supplies a PR fence or crosses opens.
        match device.opened_fc_target() {
            Some(target) => recheck_drive_ports(device.as_ref(), target)?,
            None => require_drive_nexus(device.as_ref(), requires_fc)?,
        }
        Ok(device)
    }

    #[cfg(feature = "fdb")]
    fn open_scoped_read_until(
        &self,
        spec: &DynamicDeviceSpec,
        deadline: Instant,
    ) -> Result<Box<dyn ScsiTransport + Send>> {
        single_scoped_device(Self::scoped_provider(spec)?.open_with_deadline(Some(deadline))?)
    }
}

/// 内存模拟多节点拓扑：支持多带库、VTL 非共享 Target、FC 多路径、外部 PR 占用及故障注入。
#[derive(Clone, Default)]
#[cfg(any(test, feature = "onboarding-test-fixtures"))]
pub struct SimTopology {
    state: Arc<Mutex<SimTopologyState>>,
}

#[derive(Default)]
#[cfg(any(test, feature = "onboarding-test-fixtures"))]
struct SimTopologyState {
    nodes: BTreeMap<u64, Vec<SimNodeEndpoint>>,
    commands: Vec<(u64, String, u8)>,
}

#[derive(Clone)]
#[cfg(any(test, feature = "onboarding-test-fixtures"))]
struct SimNodeEndpoint {
    device_path: String,
    cached_serial: Option<String>,
    serial_confirmed: bool,
    fc_target_port: Option<String>,
    opener: Arc<dyn Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync>,
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl SimTopology {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach_changer(
        &self,
        node_id: u64,
        device_path: impl Into<String>,
        library: &SimLibrary,
        initiator: u32,
        fc_target_port: Option<&str>,
    ) {
        let lib = library.clone();
        let serial = library.changer_serial();
        let device_path = device_path.into();
        let fc_target_port = fc_target_port.map(str::to_owned);
        self.state
            .lock()
            .unwrap()
            .nodes
            .entry(node_id)
            .or_default()
            .push(SimNodeEndpoint {
                device_path,
                cached_serial: Some(serial),
                serial_confirmed: true,
                fc_target_port,
                opener: Arc::new(move || Ok(Box::new(lib.changer_as(initiator)))),
            });
    }

    pub fn attach_drive(
        &self,
        node_id: u64,
        device_path: impl Into<String>,
        library: &SimLibrary,
        drive_index: usize,
        initiator: u32,
        fc_target_port: Option<&str>,
    ) {
        let lib = library.clone();
        let serial = library.drive_serials().get(drive_index).cloned();
        let device_path = device_path.into();
        let fc_target_port = fc_target_port.map(str::to_owned);
        self.state
            .lock()
            .unwrap()
            .nodes
            .entry(node_id)
            .or_default()
            .push(SimNodeEndpoint {
                device_path,
                cached_serial: serial,
                serial_confirmed: true,
                fc_target_port,
                opener: Arc::new(move || Ok(Box::new(lib.drive_as(drive_index, initiator)))),
            });
    }

    /// 注入自定义设备传输或打开错误（用于模拟截断响应、SCSI 故障、打开失败等异常路径）。
    pub fn attach_custom<F>(
        &self,
        node_id: u64,
        device_path: impl Into<String>,
        cached_serial: Option<String>,
        fc_target_port: Option<&str>,
        opener: F,
    ) where
        F: Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
    {
        self.attach_identity(
            node_id,
            device_path,
            (cached_serial, true),
            fc_target_port,
            opener,
        );
    }

    /// 模拟进程启动后尚未通过实时 VPD 核验的 sysfs 序列号。
    pub fn attach_custom_with_sysfs_serial<F>(
        &self,
        node_id: u64,
        device_path: impl Into<String>,
        serial_hint: String,
        fc_target_port: Option<&str>,
        opener: F,
    ) where
        F: Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
    {
        self.attach_identity(
            node_id,
            device_path,
            (Some(serial_hint), false),
            fc_target_port,
            opener,
        );
    }

    fn attach_identity<F>(
        &self,
        node_id: u64,
        device_path: impl Into<String>,
        (cached_serial, serial_confirmed): (Option<String>, bool),
        fc_target_port: Option<&str>,
        opener: F,
    ) where
        F: Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
    {
        self.state
            .lock()
            .unwrap()
            .nodes
            .entry(node_id)
            .or_default()
            .push(SimNodeEndpoint {
                device_path: device_path.into(),
                cached_serial,
                serial_confirmed,
                fc_target_port: fc_target_port.map(str::to_owned),
                opener: Arc::new(opener),
            });
    }

    pub fn discovery_for(&self, node_id: u64) -> SimNodeDiscovery {
        SimNodeDiscovery {
            topology: self.clone(),
            node_id,
            lock_dir: None,
        }
    }

    pub fn provider_factory_for(&self, node_id: u64) -> SimDeviceProviderFactory {
        SimDeviceProviderFactory {
            topology: self.clone(),
            node_id,
        }
    }

    pub fn command_log(&self) -> Vec<(u64, String, u8)> {
        self.state.lock().unwrap().commands.clone()
    }
}

/// 测试实现：从 [`SimTopology`] 为指定节点动态构造 `DeviceProvider`。
#[derive(Clone)]
#[cfg(any(test, feature = "onboarding-test-fixtures"))]
pub struct SimDeviceProviderFactory {
    topology: SimTopology,
    node_id: u64,
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
struct SimDynamicProvider {
    topology: SimTopology,
    node_id: u64,
    spec: DynamicDeviceSpec,
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
fn sim_probe_targets(topology: &SimTopology, node_id: u64, scoped: bool) -> Vec<ProbeTarget> {
    let endpoints = topology
        .state
        .lock()
        .unwrap()
        .nodes
        .get(&node_id)
        .cloned()
        .unwrap_or_default();
    endpoints
        .into_iter()
        .map(|ep| {
            let fc_target_port = ep
                .fc_target_port
                .as_deref()
                .map(normalize_fc_target_port)
                .transpose();
            let target_wwpn = fc_target_port
                .as_ref()
                .ok()
                .and_then(Option::as_deref)
                .and_then(|port| port.strip_prefix("0x"))
                .and_then(|port| u64::from_str_radix(port, 16).ok());
            let device_path = ep.device_path.clone();
            let log = Arc::clone(&topology.state);
            let opener = Arc::clone(&ep.opener);
            ProbeTarget {
                device_path: ep.device_path,
                cached_serial: if scoped && !ep.serial_confirmed {
                    None
                } else {
                    ep.cached_serial
                },
                serial_confirmed: ep.serial_confirmed,
                fc_target_port,
                sg_identity: None,
                open: Box::new(move || {
                    let inner = opener()?;
                    Ok(Box::new(RecordingTransport {
                        inner,
                        node_id,
                        device_path,
                        target_wwpn,
                        log,
                    }))
                }),
            }
        })
        .collect()
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl DeviceProvider for SimDynamicProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        self.open_with_deadline(None)
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl SimDynamicProvider {
    fn open_with_deadline(&self, deadline: Option<Instant>) -> Result<Vec<ManagedDevice>> {
        let mut targets = sim_probe_targets(&self.topology, self.node_id, true);
        if self.spec.drive_serials.is_empty() && self.spec.changer_target_port.is_some() {
            // Match the production scoped census. An unreachable path to a
            // known different target port cannot exclude the selected path.
            targets.retain(|target| {
                target
                    .fc_target_port
                    .as_ref()
                    .is_ok_and(|port| *port == self.spec.changer_target_port)
                    || target.fc_target_port.is_err()
            });
        }
        open_targets_with_explicit_paths(
            targets,
            &self.spec,
            Some(self.node_id),
            &BTreeSet::new(),
            &BTreeSet::new(),
            deadline,
        )
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl SimDeviceProviderFactory {
    fn scoped_provider(&self, spec: &DynamicDeviceSpec) -> Result<SimDynamicProvider> {
        let normalized_port = spec
            .changer_target_port
            .as_deref()
            .map(normalize_fc_target_port)
            .transpose()?;
        Ok(SimDynamicProvider {
            topology: self.topology.clone(),
            node_id: self.node_id,
            spec: DynamicDeviceSpec {
                registered_models: spec.registered_models.clone(),
                expected_model: spec.expected_model.clone(),
                changer_serial: spec.changer_serial.clone(),
                changer_target_port: normalized_port,
                drive_serials: spec.drive_serials.clone(),
            },
        })
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl DeviceProviderFactory for SimDeviceProviderFactory {
    fn build_provider(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn DeviceProvider>> {
        Ok(Box::new(self.scoped_provider(spec)?))
    }

    #[cfg(feature = "fdb")]
    fn open_scoped_read_until(
        &self,
        spec: &DynamicDeviceSpec,
        deadline: Instant,
    ) -> Result<Box<dyn ScsiTransport + Send>> {
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        let devices = self
            .scoped_provider(spec)?
            .open_with_deadline(Some(deadline))?;
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        single_scoped_device(devices)
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
pub struct SimNodeDiscovery {
    topology: SimTopology,
    node_id: u64,
    lock_dir: Option<PathBuf>,
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl SimNodeDiscovery {
    /// 指定本机设备锁目录（用于测试跳过已被本机 `ltfsd` 加锁的设备）。
    pub fn with_lock_dir(mut self, lock_dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(lock_dir.into());
        self
    }
}

/// 生产实现：只读扫描本机 `/dev/sg*` 与 sysfs，跳过已确认属于本集群的设备。
pub struct SgNodeDiscovery {
    lock_dir: PathBuf,
}

impl Default for SgNodeDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

impl SgNodeDiscovery {
    pub fn new() -> Self {
        Self {
            lock_dir: PathBuf::from(DEFAULT_LOCK_DIR),
        }
    }

    pub fn with_lock_dir(lock_dir: impl Into<PathBuf>) -> Self {
        Self {
            lock_dir: lock_dir.into(),
        }
    }
}

fn visible_changer_paths(
    sysfs: &Path,
    hints: &Mutex<SgSerialHints>,
    deadline: Option<Instant>,
) -> Result<Vec<VisibleChangerPath>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(sysfs.join("class/scsi_generic"))? {
        remaining_discovery_timeout(deadline, u32::MAX)?;
        let entry = entry?;
        let device_path = Path::new("/dev").join(entry.file_name());
        if !is_sg_node(&device_path) {
            continue;
        }
        let Ok(identity) = SgPathIdentity::capture_in(sysfs, &device_path) else {
            continue;
        };
        if identity.peripheral_type != Some(PERIPHERAL_TYPE_CHANGER) {
            continue;
        }
        let device = &identity.device;
        let attr = |name| {
            std::fs::read_to_string(device.join(name))
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let verified_serial = hints
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&device_path, &identity);
        let cached_serial = sysfs_device_unit_serial(device);
        let serial_invalidated = verified_serial == Some(None) && cached_serial.is_none();
        let serial_conflict = verified_serial.as_ref().is_some_and(|verified| {
            verified.is_none()
                || cached_serial
                    .as_ref()
                    .is_some_and(|cached| verified.as_ref() != Some(cached))
        });
        let serial = if serial_conflict {
            None
        } else {
            verified_serial.flatten().or(cached_serial)
        };
        let lun = device
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|hctl| hctl.rsplit_once(':'))
            .and_then(|(_, lun)| lun.parse().ok());
        let vendor = attr("vendor");
        let product = attr("model");
        if SgPathIdentity::capture_in(sysfs, &device_path).is_ok_and(|now| now == identity) {
            paths.push(VisibleChangerPath {
                device_path: device_path.display().to_string(),
                serial,
                serial_conflict,
                serial_invalidated,
                vendor,
                product,
                fc_target_port: identity.wwpn.clone().ok().flatten(),
                identity: Some(identity),
                lun,
            });
        }
    }
    paths.sort_by(|a, b| a.device_path.cmp(&b.device_path));
    Ok(paths)
}

impl NodeDeviceDiscovery for SgNodeDiscovery {
    fn visible_changers(&self, deadline: Instant) -> Result<Vec<VisibleChangerPath>> {
        visible_changer_paths(Path::new("/sys"), sg_serial_hints(), Some(deadline))
    }

    fn changer_serial_hints(&self) -> ChangerSerialHints {
        let hints = sg_serial_hints()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        hints
            .entries
            .iter()
            .filter_map(|(path, (identity, serial))| {
                (identity.peripheral_type == Some(PERIPHERAL_TYPE_CHANGER)).then(|| {
                    (
                        path.display().to_string(),
                        (identity.clone(), serial.clone()),
                    )
                })
            })
            .collect()
    }

    fn discover(&self, filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
        Ok(discover_with_budget(
            sg_probe_targets()?,
            filter,
            Some(&self.lock_dir),
            None,
        ))
    }

    fn discover_until(
        &self,
        filter: &DiscoveryFilter,
        deadline: Instant,
    ) -> Result<NodeDiscoveryReport> {
        let scan_deadline = active_discovery_deadline(deadline)?;
        let report = discover_with_budget(
            sg_probe_targets()?,
            filter,
            Some(&self.lock_dir),
            Some(scan_deadline),
        );
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        Ok(report)
    }

    #[cfg(feature = "fdb")]
    fn discover_attached_scope(
        &self,
        filter: &DiscoveryFilter,
        serials: &[String],
        deadline: Instant,
    ) -> Result<NodeDiscoveryReport> {
        let report = discover_with_scope(
            sg_probe_targets()?,
            filter,
            Some(&self.lock_dir),
            Some(deadline),
            serials,
        );
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        Ok(report)
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
struct RecordingTransport {
    inner: Box<dyn ScsiTransport + Send>,
    node_id: u64,
    device_path: String,
    target_wwpn: Option<u64>,
    log: Arc<Mutex<SimTopologyState>>,
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) fn fixture_recording_transport(
    inner: Box<dyn ScsiTransport + Send>,
) -> Box<dyn ScsiTransport + Send> {
    Box::new(RecordingTransport {
        node_id: 1,
        device_path: inner.identity().to_owned(),
        inner,
        target_wwpn: None,
        log: Default::default(),
    })
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl ScsiTransport for RecordingTransport {
    #[cfg(feature = "fdb")]
    fn prepare_write_buffer(&self, bytes: usize) {
        self.inner.prepare_write_buffer(bytes);
    }

    fn verified_non_fc(&self) -> bool {
        self.inner.verified_non_fc()
    }
    fn opened_fc_target(&self) -> Option<u64> {
        self.inner.opened_fc_target()
    }
    fn pr_initiator_port(&self) -> Option<u64> {
        self.inner.pr_initiator_port()
    }

    fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
        self.inner.pr_target_port().map(|mut port| {
            if let Some(wwpn) = self.target_wwpn {
                port.wwpn = wwpn;
            }
            port
        })
    }

    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }

    #[cfg(feature = "fdb")]
    fn retained_home_read(&self) -> Result<Option<crate::scsi::transport::RetainedHomeRead>> {
        self.inner.retained_home_read()
    }

    fn retained_partition_record(
        &self,
        partition: u8,
        block: u64,
    ) -> Result<Option<crate::scsi::transport::RetainedPartitionRecord>> {
        self.inner.retained_partition_record(partition, block)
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

    fn execute_no_data(&self, cdb: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        if let Some(&op) = cdb.first() {
            self.log
                .lock()
                .unwrap()
                .commands
                .push((self.node_id, self.device_path.clone(), op));
        }
        self.inner.execute_no_data(cdb, timeout_ms)
    }

    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        if let Some(&op) = cdb.first() {
            self.log
                .lock()
                .unwrap()
                .commands
                .push((self.node_id, self.device_path.clone(), op));
        }
        self.inner.execute_read(cdb, data, timeout_ms)
    }

    fn execute_write(&self, cdb: &[u8], data: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        if let Some(&op) = cdb.first() {
            self.log
                .lock()
                .unwrap()
                .commands
                .push((self.node_id, self.device_path.clone(), op));
        }
        self.inner.execute_write(cdb, data, timeout_ms)
    }
}

struct ProbeTarget {
    device_path: String,
    cached_serial: Option<String>,
    serial_confirmed: bool,
    fc_target_port: Result<Option<String>>,
    sg_identity: Option<SgPathIdentity>,
    open: ProbeOpen,
}

type ProbeOpen = Box<dyn FnOnce() -> Result<Box<dyn ScsiTransport + Send>> + Send>;
type ProbedIdentity = (Box<dyn ScsiTransport + Send>, InquiryStandard, String);

#[derive(Clone, Copy)]
enum IdentityProbeStage {
    Open,
    StandardInquiry,
    UnitSerial(u8),
}

fn probe_target_identity(
    path: &str,
    open: ProbeOpen,
    cached: Option<&str>,
    sg_identity: Option<&SgPathIdentity>,
    scoped_changer_read: bool,
    on_cache_conflict: impl FnOnce(),
    on_probe_failure: impl Fn(IdentityProbeStage, &TapeError),
) -> Result<Option<ProbedIdentity>> {
    let failed_inquiry = |stage, command: &'static str, error: TapeError| {
        on_probe_failure(stage, &error);
        if matches!(
            error,
            TapeError::OwnershipLost { .. } | TapeError::ReservationConflict { .. }
        ) {
            return error;
        }
        if scoped_changer_read && probe_unavailable(&error) {
            TapeError::ScopedInquiryUnavailable {
                device: path.to_owned(),
                command,
                source: Box::new(error),
            }
        } else {
            TapeError::NotReady(format!("设备 {path} {command} 失败：{error}"))
        }
    };
    let dev = open().map_err(|error| {
        if scoped_changer_read && probe_unavailable(&error) {
            return failed_inquiry(IdentityProbeStage::Open, "打开设备", error);
        }
        on_probe_failure(IdentityProbeStage::Open, &error);
        if matches!(
            error,
            TapeError::OwnershipLost { .. } | TapeError::ReservationConflict { .. }
        ) {
            error
        } else {
            TapeError::NotReady(format!("打开设备 {path} 失败：{error}"))
        }
    })?;
    let inquiry = standard_inquiry(dev.as_ref()).map_err(|error| {
        failed_inquiry(IdentityProbeStage::StandardInquiry, "标准 INQUIRY", error)
    })?;
    if sg_identity
        .and_then(|id| id.peripheral_type)
        .is_some_and(|kind| kind != inquiry.peripheral_type)
    {
        return Err(TapeError::NotReady(format!(
            "设备 {path} 的标准 INQUIRY 外设类型与 sysfs 不一致"
        )));
    }
    if !matches!(
        inquiry.peripheral_type,
        PERIPHERAL_TYPE_CHANGER | PERIPHERAL_TYPE_TAPE
    ) {
        return if cached.is_some() {
            Err(TapeError::NotReady(format!(
                "设备 {path} 返回了不匹配的 SCSI 外设类型"
            )))
        } else {
            Ok(None)
        };
    }
    let serial =
        read_unit_serial_checked(dev.as_ref(), inquiry.peripheral_type).map_err(|error| {
            failed_inquiry(
                IdentityProbeStage::UnitSerial(inquiry.peripheral_type),
                "VPD 0x80 INQUIRY",
                error,
            )
        })?;
    if let Some(cached) = cached
        && cached != serial
    {
        on_cache_conflict();
        if let Some(identity) = sg_identity {
            remember_sg_serial(PathBuf::from(path), identity.clone(), None);
        }
        return Err(TapeError::NotReady(format!(
            "设备 {path} 的 VPD 0x80 序列号 {serial} 与缓存 {cached} 不一致"
        )));
    }
    Ok(Some((dev, inquiry, serial)))
}

fn is_pr_unsupported(err: &TapeError) -> bool {
    matches!(
        err,
        TapeError::ScsiCommand {
            sense_key: 0x05,
            asc: 0x20 | 0x24,
            ..
        }
    )
}

fn probe_unavailable(error: &TapeError) -> bool {
    matches!(error, TapeError::Busy { .. } | TapeError::ScsiHost(_))
}

fn probe_pr(
    dev: &dyn ScsiTransport,
    _fc: bool,
    observe_keys: impl FnOnce(&reservation::PrStatus),
) -> (PrObservation, bool) {
    let (status, failed_before_keys, partial) =
        reservation::read_discovery_status(dev, observe_keys);
    if let (Err(error), Some(keys)) = (&status, partial) {
        let mut observation = PrObservation::from_status(&keys);
        observation.error = Some(error.to_string());
        return (observation, false);
    }
    match status {
        #[cfg(feature = "fdb")]
        Ok(status) if _fc && status.keys.is_empty() && status.holder.is_none() => {
            let mut observed = PrObservation::from_status(&status);
            if let Err(error) = reservation::complete_fc_registration_evidence(dev, status) {
                observed.error = Some(format!("无法核验 FC READ FULL STATUS 空表：{error}"));
            }
            (observed, false)
        }
        Ok(status) => (PrObservation::from_status(&status), false),
        Err(ref e) if is_pr_unsupported(e) => {
            let mut obs = PrObservation::unsupported();
            if let TapeError::ScsiCommand {
                status,
                sense_key,
                asc,
                ascq,
                sense,
            } = e
            {
                let raw = sense
                    .as_ref()
                    .map(|s| {
                        s.raw_bytes()
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<String>()
                    })
                    .unwrap_or_else(|| "unavailable".into());
                obs.error = Some(format!(
                    "READ KEYS status=0x{status:02x} {sense_key:02x}/{asc:02x}/{ascq:02x} sense={raw}"
                ));
            }
            (obs, false)
        }
        Err(e) => (
            PrObservation::probe_error(e.to_string()),
            failed_before_keys && probe_unavailable(&e),
        ),
    }
}

pub(super) fn probe_changer_dvcid(
    dev: &dyn ScsiTransport,
    #[cfg(feature = "fdb")] changer_serial: &str,
    #[cfg(feature = "fdb")] descriptor: &InquiryStandard,
    observed_drive_count: &mut Option<u16>,
    shared_ie_out_of_range: &mut bool,
    claims: &mut BTreeSet<String>,
    duplicates: &mut BTreeSet<String>,
    unconfirmed_dte: &mut bool,
    loaded_evidence: &mut Option<Vec<String>>,
    models: &mut BTreeMap<String, (String, String)>,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut changer = MediumChanger::new(dev);
    let map = changer.load_address_map()?.clone();
    *observed_drive_count = Some(map.dt_count);
    *shared_ie_out_of_range = map.shared_ie_addresses().is_err();
    #[cfg(feature = "fdb")]
    super::executor::management::require_inventory_resource_limit(&map)?;
    let mut serial_to_addr: BTreeMap<String, u16> = BTreeMap::new();
    let mut loaded = BTreeSet::new();
    let mut missing_dtes: Vec<String> = Vec::new();
    let mut duplicate_dtes: Vec<String> = Vec::new();
    let elements = changer.read_all_status_observing(|elements| {
    for elem in elements {
        if elem.element_type == ElementType::DataTransfer
            && map.contains(ElementType::DataTransfer, elem.address)
        {
            if elem.exception || elem.disabled {
                *unconfirmed_dte = true;
            }
            match elem.drive_serial() {
                Some(serial) if crate::library::validate_physical_serial(serial).is_ok() => {
                    claims.insert(serial.to_owned());
                    if elem.full {
                        loaded.insert(serial.to_owned());
                    }
                    if let Some((vendor, product)) =
                        elem.drive_identifier.as_ref().and_then(|id| id.t10_model())
                    {
                        models.insert(serial.to_owned(), (vendor.to_owned(), product.to_owned()));
                    }
                    if let Some(&prev_addr) = serial_to_addr.get(serial) {
                        duplicates.insert(serial.to_owned());duplicate_dtes.push(format!(
                            "驱动器序列号 {serial} 在 DTE 元素 {prev_addr:#06x} 与 {:#06x} 重复出现",
                            elem.address
                        ));
                    } else {
                        serial_to_addr.insert(serial.to_owned(), elem.address);
                    }
                }
                _ => {
                    *unconfirmed_dte |= elem.full;
                    missing_dtes.push(format!("{:#06x}", elem.address));
                }
            }
        }
    }
    if !loaded.is_empty() {
        *loaded_evidence = Some(loaded.iter().cloned().collect());
    }
    })?;
    if !missing_dtes.is_empty() {
        return Err(TapeError::NotReady(format!(
            "机械手 {} 的 DTE 元素 [{}] 未返回有效 DVCID 驱动器序列号，拒绝返回不完整的驱动器清单",
            dev.identity(),
            missing_dtes.join(", ")
        )));
    }
    if !duplicate_dtes.is_empty() {
        return Err(TapeError::NotReady(format!(
            "机械手 {} 存在重复的 DTE DVCID 驱动器序列号：{}",
            dev.identity(),
            duplicate_dtes.join("；")
        )));
    }
    #[cfg(feature = "fdb")]
    {
        let claim = crate::managed_catalog::DeviceClaim {
            node: u8::MAX,
            round: crate::managed_catalog::MAX_INVENTORY_OWNER_EPOCH,
        };
        let drives: Vec<_> = serial_to_addr.keys().map(String::as_str).collect();
        let inventory = super::executor::management::managed_changer_inventory(
            changer_serial,
            &drives,
            claim,
            &map,
            &elements,
            descriptor,
        )?;
        crate::managed_catalog::validate_changer_inventory(changer_serial, claim, &inventory)
            .map_err(|error| TapeError::NotReady(format!("机械手库存无法持久化：{error}")))?;
    }
    Ok((
        serial_to_addr.into_keys().collect(),
        loaded.into_iter().collect(),
    ))
}

fn aggregate_pr_observations(paths: &[DiscoveredDevicePath]) -> PrObservation {
    let obs: Vec<&PrObservation> = paths.iter().filter_map(|p| p.pr.as_ref()).collect();
    if obs.is_empty() {
        return PrObservation::probe_error("未采集到任何路径的 PR 状态");
    }
    let mut keys = BTreeSet::new();
    let mut holder_key = None;
    let mut holder_type = None;
    let mut generation = None;
    let mut errors = BTreeSet::new();
    let mut pr_occupied = false;
    let mut any_unsupported = false;

    for item in &obs {
        if item.pr_occupied {
            pr_occupied = true;
        }
        if item.pr_unsupported {
            any_unsupported = true;
        }
        if generation.is_none() {
            generation = item.generation;
        }
        for k in &item.keys {
            keys.insert(k.clone());
        }
        if holder_key.is_none() && item.holder_key.is_some() {
            holder_key = item.holder_key.clone();
            holder_type = item.holder_type;
        }
        if let Some(error) = &item.error {
            errors.insert(error.as_str());
        }
    }

    PrObservation {
        probe_skipped: false,
        pr_occupied,
        pr_unsupported: any_unsupported && !pr_occupied,
        generation,
        keys: keys.into_iter().collect(),
        holder_key,
        holder_type,
        error: (!errors.is_empty()).then(|| errors.into_iter().collect::<Vec<_>>().join("；")),
    }
}

fn collect_fc_ports(paths: &[DiscoveredDevicePath]) -> Vec<String> {
    let ports: BTreeSet<String> = paths
        .iter()
        .filter_map(|p| p.fc_target_port.clone())
        .collect();
    ports.into_iter().collect()
}

fn collect_fc_port_path_counts(paths: &[DiscoveredDevicePath]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for p in paths {
        if let Some(port) = &p.fc_target_port {
            *counts.entry(port.clone()).or_insert(0) += 1;
        }
    }
    counts
}

fn is_changer_multipath_ambiguous(paths: &[DiscoveredDevicePath], fc_ports: &[String]) -> bool {
    fc_ports.len() > 1 || paths.len() > 1
}

/// Discovery and actor attachment must use the same serial-specific flock.
pub fn lock_local_device(
    lock_dir: &Path,
    serial: &str,
    mode: nix::fcntl::FlockArg,
) -> Result<nix::fcntl::Flock<std::fs::File>> {
    std::fs::create_dir_all(lock_dir)?;
    let path = lock_dir.join(format!(
        "ltfsd-{:x}.lock",
        Sha256::digest(serial.as_bytes())
    ));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    nix::fcntl::Flock::lock(file, mode).map_err(|(_, error)| error.into())
}

fn lock_for_discovery(
    lock_dir: Option<&Path>,
    serial: &str,
) -> Result<Option<nix::fcntl::Flock<std::fs::File>>> {
    lock_dir
        .map(|dir| lock_local_device(dir, serial, nix::fcntl::FlockArg::LockSharedNonblock))
        .transpose()
}

fn summarize_changer_dvcid(paths: &[DiscoveredDevicePath]) -> (Vec<String>, Option<String>) {
    let mut all_serials = BTreeSet::new();
    let mut valid_sets: Vec<(&str, BTreeSet<String>)> = Vec::new();
    let mut first_error: Option<String> = None;

    for p in paths {
        if let Some(err) = &p.dvcid_error
            && first_error.is_none()
        {
            first_error = Some(err.clone());
        }
        if let Some(serials) = &p.dvcid_drive_serials {
            let set: BTreeSet<String> = serials.iter().cloned().collect();
            for s in &set {
                all_serials.insert(s.clone());
            }
            valid_sets.push((p.device_path.as_str(), set));
        }
    }

    if first_error.is_none()
        && let Some((first_path, first_set)) = valid_sets.first()
    {
        for (other_path, other_set) in valid_sets.iter().skip(1) {
            if other_set != first_set {
                let diff: Vec<String> =
                    first_set.symmetric_difference(other_set).cloned().collect();
                first_error = Some(format!(
                    "不同控制路径（{first_path} 与 {other_path}）读取的 DVCID 驱动器集合不一致（差异：[{}]）",
                    diff.join(", ")
                ));
                break;
            }
        }
    }

    (all_serials.into_iter().collect(), first_error)
}

fn remaining_discovery_timeout(deadline: Option<Instant>, timeout_ms: u32) -> Result<u32> {
    let Some(deadline) = deadline else {
        return Ok(timeout_ms);
    };
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    if remaining == 0 {
        return Err(TapeError::NotReady("节点设备发现已到截止时间".into()));
    }
    Ok(timeout_ms)
}

struct DiscoveryTransport {
    inner: Box<dyn ScsiTransport + Send>,
    deadline: Option<Instant>,
}

impl ScsiTransport for DiscoveryTransport {
    fn verified_non_fc(&self) -> bool {
        self.inner.verified_non_fc()
    }
    fn opened_fc_target(&self) -> Option<u64> {
        self.inner.opened_fc_target()
    }
    fn pr_initiator_port(&self) -> Option<u64> {
        self.inner.pr_initiator_port()
    }

    fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
        self.inner.pr_target_port()
    }

    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        // The request deadline gates dispatch, never the SG_IO device timeout.
        let timeout = remaining_discovery_timeout(self.deadline, timeout_ms)?;
        let result = self.inner.execute_read(cdb, data, timeout);
        remaining_discovery_timeout(self.deadline, timeout_ms)?;
        result
    }

    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
        Err(TapeError::NotReady("设备发现只允许读取 SCSI 数据".into()))
    }

    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        Err(TapeError::NotReady("设备发现只允许读取 SCSI 数据".into()))
    }
}

#[cfg(test)]
fn discover_targets(
    targets: Vec<ProbeTarget>,
    filter: &DiscoveryFilter,
    lock_dir: Option<&Path>,
) -> NodeDiscoveryReport {
    discover_with_budget(targets, filter, lock_dir, None)
}

struct ActiveDiscoveryScan {
    filter: DiscoveryFilter,
    lock_dir: Option<PathBuf>,
    deadline: Option<Instant>,
}

#[derive(PartialEq, Eq)]
struct DiscoveryLane {
    namespace: Option<(usize, u64)>,
    path: String,
    confirmed_serial: Option<String>,
}

impl DiscoveryLane {
    fn conflicts(&self, other: &Self) -> bool {
        self.namespace == other.namespace
            && (self.path == other.path
                || self.confirmed_serial.is_some()
                    && self.confirmed_serial == other.confirmed_serial)
    }
}

struct DiscoveryWork {
    scan: Arc<ActiveDiscoveryScan>,
    lane: Arc<DiscoveryLane>,
    index: usize,
    target: ProbeTarget,
    results: mpsc::Sender<(usize, DiscoveryPathUpdate)>,
}

enum DiscoveryPathUpdate {
    Identity { serial: String, peripheral_type: u8 },
    Occupied(Box<DiscoveryPathResult>),
    Complete(Box<DiscoveryPathResult>),
}

#[derive(Default)]
struct DiscoveryProbeState {
    pending: VecDeque<DiscoveryWork>,
    active: Vec<Arc<DiscoveryLane>>,
    workers: usize,
}

#[derive(Default)]
struct DiscoveryProbePool {
    state: Mutex<DiscoveryProbeState>,
    ready: Condvar,
}

impl DiscoveryProbePool {
    fn shared() -> &'static Arc<Self> {
        static POOL: OnceLock<Arc<DiscoveryProbePool>> = OnceLock::new();
        POOL.get_or_init(|| {
            let pool = Arc::new(Self::default());
            for index in 0..ACTIVE_DISCOVERY_WORKERS {
                let worker = Arc::clone(&pool);
                if let Err(error) = std::thread::Builder::new()
                    .name(format!("tape-discovery-{index}"))
                    .spawn(move || worker.run())
                {
                    log::error!("启动设备发现线程失败：{error}");
                } else {
                    pool.state.lock().unwrap().workers += 1;
                }
            }
            pool
        })
    }

    fn run(&self) {
        loop {
            let work = {
                let mut state = self.state.lock().unwrap();
                loop {
                    state.pending.retain(|work| {
                        remaining_discovery_timeout(work.scan.deadline, u32::MAX).is_ok()
                    });
                    // A queued alias must not stall paths to any other device.
                    if let Some(index) = state.pending.iter().position(|work| {
                        !state
                            .active
                            .iter()
                            .any(|active| active.conflicts(&work.lane))
                    }) {
                        let work = state.pending.remove(index).expect("已选中探测任务");
                        state.active.push(Arc::clone(&work.lane));
                        break work;
                    }
                    state = self.ready.wait(state).unwrap();
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                probe_discovery_path(
                    work.target,
                    &work.scan.filter,
                    work.scan.lock_dir.as_deref(),
                    work.scan.deadline,
                    None,
                    |update| {
                        if remaining_discovery_timeout(work.scan.deadline, u32::MAX).is_ok() {
                            let _ = work.results.send((work.index, update));
                        }
                    },
                )
            }));
            match result {
                Ok(result) if remaining_discovery_timeout(work.scan.deadline, u32::MAX).is_ok() => {
                    let _ = work
                        .results
                        .send((work.index, DiscoveryPathUpdate::Complete(Box::new(result))));
                }
                Ok(_) => {}
                Err(_) => log::error!("设备 {} 的发现任务异常中断", work.lane.path),
            }
            // Keep the slot and the lane until even an overdue SG_IO has
            // returned. A new scan can continue on other devices meanwhile.
            self.state
                .lock()
                .unwrap()
                .active
                .retain(|active| !Arc::ptr_eq(active, &work.lane));
            self.ready.notify_all();
        }
    }
}

fn discover_active_paths(
    targets: Vec<ProbeTarget>,
    filter: &DiscoveryFilter,
    lock_dir: Option<&Path>,
    deadline: Option<Instant>,
    namespace: Option<(usize, u64)>,
) -> NodeDiscoveryReport {
    if targets.is_empty() {
        return NodeDiscoveryReport::default();
    }
    let scan = Arc::new(ActiveDiscoveryScan {
        filter: filter.clone(),
        lock_dir: lock_dir.map(Path::to_path_buf),
        deadline,
    });
    let pool = DiscoveryProbePool::shared();
    let (results_tx, results_rx) = mpsc::channel();
    let mut paths: Vec<_> = targets
        .iter()
        .map(|target| {
            let path = target.pending_discovery_path();
            let skipped = path
                .confirmed_serial
                .as_ref()
                .filter(|serial| filter.managed_serials.contains(*serial))
                .map(|serial| DiscoveryPathResult {
                    skipped: Some(serial.clone()),
                    ..DiscoveryPathResult::default()
                });
            (path, skipped)
        })
        .collect();
    {
        let mut state = pool.state.lock().unwrap();
        state
            .pending
            .retain(|work| remaining_discovery_timeout(work.scan.deadline, u32::MAX).is_ok());
        let available = if state.workers == 0 {
            0
        } else {
            ACTIVE_DISCOVERY_QUEUE_LIMIT - state.pending.len()
        };
        let work = targets
            .into_iter()
            .enumerate()
            .filter(|(index, _)| paths[*index].1.is_none())
            .take(available);
        for (index, target) in work {
            let lane = Arc::new(DiscoveryLane {
                namespace,
                path: target.device_path.clone(),
                confirmed_serial: paths[index].0.confirmed_serial.clone(),
            });
            state.pending.push_back(DiscoveryWork {
                scan: Arc::clone(&scan),
                lane,
                index,
                target,
                results: results_tx.clone(),
            });
        }
    }
    pool.ready.notify_all();
    drop(results_tx);

    loop {
        let result = match deadline {
            Some(deadline) => results_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok(),
            None => results_rx.recv().ok(),
        };
        let Some((index, result)) = result else { break };
        let (pending, complete) = &mut paths[index];
        match result {
            DiscoveryPathUpdate::Identity {
                serial,
                peripheral_type,
            } => {
                pending.confirmed_serial = Some(serial);
                pending.unresolved.peripheral_type = Some(peripheral_type);
            }
            DiscoveryPathUpdate::Occupied(result) | DiscoveryPathUpdate::Complete(result) => {
                *complete = Some(*result);
            }
        }
    }
    pool.state
        .lock()
        .unwrap()
        .pending
        .retain(|work| !Arc::ptr_eq(&work.scan, &scan));
    summarize_discovery(
        paths
            .into_iter()
            .map(|(path, result)| result.unwrap_or_else(|| DiscoveryPathResult::unfinished(path))),
        false,
    )
}

fn active_discovery_deadline(request_deadline: Instant) -> Result<Instant> {
    remaining_discovery_timeout(Some(request_deadline), u32::MAX)?;
    // Leave time to merge and serialize completed observations before the HTTP deadline.
    let remaining = request_deadline.saturating_duration_since(Instant::now());
    Ok(request_deadline - ACTIVE_DISCOVERY_REPORT_TIME.min(remaining / 10))
}

struct PendingDiscoveryPath {
    unresolved: UnresolvedDevicePath,
    confirmed_serial: Option<String>,
}

impl ProbeTarget {
    fn pending_discovery_path(&self) -> PendingDiscoveryPath {
        PendingDiscoveryPath {
            unresolved: self.unresolved(),
            confirmed_serial: self.cached_serial.clone().filter(|_| self.serial_confirmed),
        }
    }

    fn unresolved(&self) -> UnresolvedDevicePath {
        UnresolvedDevicePath {
            device_path: self.device_path.clone(),
            peripheral_type: self.sg_identity.as_ref().and_then(|id| id.peripheral_type),
            fc_target_port: self
                .fc_target_port
                .as_ref()
                .cloned()
                .map_err(ToString::to_string),
        }
    }
}

#[derive(Default)]
struct DiscoveryPathResult {
    observed: Option<(String, InquiryStandard, DiscoveredDevicePath)>,
    skipped: Option<String>,
    unresolved: Option<UnresolvedDevicePath>,
    failed_path: Option<(String, DiscoveredDevicePath)>,
    known_failed_changer: bool,
    known_failed_drive: bool,
    warnings: Vec<String>,
}

impl DiscoveryPathResult {
    fn unfinished(pending: PendingDiscoveryPath) -> Self {
        let path = pending.unresolved;
        let message = format!("设备 {} 未完成只读发现", path.device_path);
        let known_failed_changer = pending.confirmed_serial.is_some()
            && path.peripheral_type == Some(PERIPHERAL_TYPE_CHANGER);
        let known_failed_drive = pending.confirmed_serial.is_some()
            && path.peripheral_type == Some(PERIPHERAL_TYPE_TAPE);
        // A confirmed alternate FC path needs blocking PR and DVCID evidence
        // even when the selected WWPN can exclude the generic unresolved path.
        Self {
            failed_path: pending
                .confirmed_serial
                .map(|serial| (serial, path.failed_observation(&message, false))),
            known_failed_changer,
            known_failed_drive,
            warnings: vec![message],
            unresolved: Some(path),
            ..Self::default()
        }
    }
}

fn probe_discovery_path(
    target: ProbeTarget,
    filter: &DiscoveryFilter,
    lock_dir: Option<&Path>,
    deadline: Option<Instant>,
    attached: Option<&[String]>,
    report_update: impl Fn(DiscoveryPathUpdate),
) -> DiscoveryPathResult {
    if remaining_discovery_timeout(deadline, u32::MAX).is_err() {
        return DiscoveryPathResult::unfinished(target.pending_discovery_path());
    }
    let mut result = DiscoveryPathResult::default();
    let unresolved_device = target.unresolved();
    let owns_lock =
        |serial: &str| attached.is_some_and(|serials| serials.iter().any(|s| s == serial));
    let lock = |serial: &str| match lock_for_discovery(
        if owns_lock(serial) { None } else { lock_dir },
        serial,
    ) {
        Ok(guard) => Ok((guard, false)),
        Err(TapeError::Nix(nix::errno::Errno::EAGAIN)) if attached.is_none() => Ok((None, true)),
        Err(error) => Err(error),
    };
    let cached_lock = if let Some(serial) = target.cached_serial.as_deref() {
        let managed = filter.managed_serials.contains(serial);
        if target.serial_confirmed && (managed || attached.is_some() && !owns_lock(serial)) {
            result.skipped = Some(serial.to_owned());
            return result;
        }
        if managed && attached.is_some() {
            result.unresolved = Some(unresolved_device);
            result.skipped = Some(serial.to_owned());
            return result;
        }
        // A sysfs-only hint for a managed serial still needs live INQUIRY.
        // Once confirmed, the path never proceeds to PR or inventory polling.
        let lock_result = if managed {
            Ok((None, false))
        } else {
            lock(serial)
        };
        match lock_result {
            Ok(result) => result,
            Err(error) => {
                if !target.serial_confirmed {
                    result.unresolved = Some(unresolved_device);
                }
                result
                    .warnings
                    .push(format!("跳过设备 {serial}，无法取得共享探测锁：{error}"));
                result.skipped = Some(serial.to_owned());
                return result;
            }
        }
    } else {
        (None, false)
    };

    let mut cache_conflict = false;
    let failed_probe = std::cell::Cell::new(None);
    let (dev, inq, serial) = match probe_target_identity(
        &target.device_path,
        Box::new(move || {
            remaining_discovery_timeout(deadline, u32::MAX)?;
            Ok(Box::new(DiscoveryTransport {
                inner: (target.open)()?,
                deadline,
            }))
        }),
        target.cached_serial.as_deref(),
        target.sg_identity.as_ref(),
        false,
        || cache_conflict = true,
        |stage, error| failed_probe.set(Some((stage, probe_unavailable(error)))),
    ) {
        Ok(Some(probed)) => probed,
        Ok(None) => {
            if target
                .sg_identity
                .as_ref()
                .is_some_and(|id| id.peripheral_type.is_none())
            {
                // The scoped census cannot use an unrecorded live type to exclude this path.
                result.unresolved = Some(unresolved_device);
            }
            return result;
        }
        Err(error) => {
            let message = error.to_string();
            if let Some(hint) = &target.cached_serial
                && filter.managed_serials.contains(hint)
            {
                result.skipped = Some(hint.clone());
            }
            if cache_conflict || !target.serial_confirmed || target.cached_serial.is_none() {
                result.unresolved = Some(unresolved_device.clone());
            }
            if let Some(serial) = target.cached_serial {
                let failed_probe = failed_probe.get();
                let known_fc_path = target.serial_confirmed
                    && target.fc_target_port.as_ref().is_ok_and(Option::is_some);
                if attached.is_none()
                    && known_fc_path
                    && matches!(
                        failed_probe,
                        Some((IdentityProbeStage::UnitSerial(PERIPHERAL_TYPE_CHANGER), _))
                    )
                {
                    result.known_failed_changer = true;
                }
                // Initial discovery can omit a previously verified alias only
                // before it receives any live identity and with no lock conflict.
                let offline = known_fc_path
                    && failed_probe.is_some_and(|(_, unavailable)| unavailable)
                    && (owns_lock(&serial)
                        || attached.is_none()
                            && !matches!(
                                failed_probe,
                                Some((IdentityProbeStage::UnitSerial(_), _))
                            )
                            && !cached_lock.1
                            && target.sg_identity.as_ref().is_none_or(|id| {
                                id.peripheral_type == Some(PERIPHERAL_TYPE_CHANGER)
                            }));
                result.failed_path = Some((
                    serial,
                    unresolved_device.failed_observation(&message, offline),
                ));
            }
            result.warnings.push(message);
            return result;
        }
    };
    if let Some(identity) = target.sg_identity {
        remember_sg_serial(
            PathBuf::from(&target.device_path),
            identity,
            Some(serial.clone()),
        );
    }

    if filter.managed_serials.contains(&serial) || attached.is_some() && !owns_lock(&serial) {
        result.skipped = Some(serial);
        return result;
    }
    // Preserve the proven association if a later PR or inventory read
    // outlives the reporting window.
    report_update(DiscoveryPathUpdate::Identity {
        serial: serial.clone(),
        peripheral_type: inq.peripheral_type,
    });
    let (_probe_guard, lock_contended) = if target.cached_serial.as_deref() == Some(&serial) {
        cached_lock
    } else {
        drop(cached_lock);
        match lock(&serial) {
            Ok(result) => result,
            Err(error) => {
                result
                    .warnings
                    .push(format!("跳过设备 {serial}，无法取得共享探测锁：{error}"));
                result.skipped = Some(serial);
                return result;
            }
        }
    };

    let (fc_port, fc_port_error) = match target.fc_target_port {
        Ok(port) => (port, None),
        Err(e) => {
            let err_str = e.to_string();
            result.warnings.push(format!(
                "设备 {} ({}) FC 目标端口无效：{}",
                target.device_path, serial, err_str
            ));
            (None, Some(err_str))
        }
    };

    // A transport may supply FC evidence absent from enumeration. Never
    // use it to replace an explicit error or a conflicting sysfs WWPN.
    let fc_port = if inq.peripheral_type == 1 && fc_port.is_none() && fc_port_error.is_none() {
        dev.pr_target_port()
            .filter(|p| p.wwpn != 0)
            .map(|p| format!("0x{:016x}", p.wwpn))
    } else {
        fc_port
    };
    let fc_port_error = if inq.peripheral_type == 1 && fc_port.is_none() && dev.has_fc_path() {
        fc_port_error.or_else(|| Some("无法确认 FC 驱动器目标 WWPN".into()))
    } else {
        fc_port_error
    };
    let inventory_error = if inq.peripheral_type == PERIPHERAL_TYPE_CHANGER {
        inq.require_changer_inventory()
            .err()
            .map(|error| error.to_string())
    } else {
        None
    };
    let mut path_entry = DiscoveredDevicePath {
        fc_nexus: None,
        unconfirmed_dte: false,
        dvcid_models: Default::default(),
        observed_dvcid: Default::default(),
        duplicate_dvcid: Default::default(),
        observed_drive_count: None,
        shared_ie_out_of_range: false,
        dvcid_unavailable: false,
        pr_unavailable: false,
        device_path: target.device_path,
        fc_target_port: fc_port,
        fc_target_port_error: fc_port_error,
        pr: None,
        dvcid_drive_serials: None,
        loaded_drive_serials: None,
        dvcid_error: inventory_error.clone().or_else(|| {
            (lock_contended && inq.peripheral_type == PERIPHERAL_TYPE_CHANGER)
                .then(|| "本机其他进程持有设备锁，未读取机械手库存".into())
        }),
    };
    // Preserve positive evidence across later reads. A partial observation
    // supplies neither a clear PR table nor successful inventory evidence.
    let report_occupied = |pr: &PrObservation| {
        if !pr.pr_occupied || deadline.is_none() || attached.is_some() {
            return;
        }
        let message = format!("设备 {} 未完成只读发现", path_entry.device_path);
        let mut partial_path = path_entry.clone();
        partial_path.pr = Some(pr.clone());
        if inq.peripheral_type == PERIPHERAL_TYPE_CHANGER && partial_path.dvcid_error.is_none() {
            partial_path.dvcid_error = Some(message.clone());
        }
        report_update(DiscoveryPathUpdate::Occupied(Box::new(
            DiscoveryPathResult {
                observed: Some((serial.clone(), inq.clone(), partial_path)),
                warnings: vec![message],
                ..DiscoveryPathResult::default()
            },
        )));
    };
    let observe_keys = |keys: &reservation::PrStatus| {
        if !keys.keys.is_empty() {
            let mut pr = PrObservation::from_status(keys);
            pr.error = Some("已读取注册键，尚未完成预留持有者查询".into());
            report_occupied(&pr);
        }
    };
    let (pr, pr_unavailable) = if lock_contended {
        // Only INQUIRY and PR IN are allowed while another local owner is active.
        // An empty PR table observed here is not an admission proof.
        let (mut pr, _) = probe_pr(dev.as_ref(), false, observe_keys);
        if pr.is_clear() {
            pr.error = Some("本机其他进程持有设备锁，无法核验纳管就绪".into());
        }
        (pr, false)
    } else {
        inventory_error.as_ref().map_or_else(
            // First admission must establish FULL STATUS support even for an empty
            // table. The attached FC switch scan uses the same snapshot first.
            || {
                probe_pr(
                    dev.as_ref(),
                    attached.is_none()
                        && (path_entry.fc_target_port.is_some()
                            || inq.peripheral_type == 1 && dev.has_fc_path()),
                    observe_keys,
                )
            },
            |error| (PrObservation::probe_error(error.clone()), false),
        )
    };
    report_occupied(&pr);
    path_entry.pr = Some(pr);
    path_entry.pr_unavailable = pr_unavailable;
    #[cfg(feature = "fdb")]
    if !lock_contended {
        path_entry.fc_nexus = reservation::FcPrNexus::read(dev.as_ref())
            .filter(|n| {
                path_entry
                    .fc_target_port
                    .as_ref()
                    .is_none_or(|port| *port == format!("0x{:016x}", n.target))
            })
            .map(|n| (n.initiator, n.relative_target));
    }

    if inq.peripheral_type == PERIPHERAL_TYPE_CHANGER {
        // 逐控制路径（逐 WWPN）独立探测并保留 DVCID 结果，禁止首路径成功后跳过其他路径。
        if path_entry.dvcid_error.is_none() {
            match probe_changer_dvcid(
                dev.as_ref(),
                #[cfg(feature = "fdb")]
                &serial,
                #[cfg(feature = "fdb")]
                &inq,
                &mut path_entry.observed_drive_count,
                &mut path_entry.shared_ie_out_of_range,
                &mut path_entry.observed_dvcid,
                &mut path_entry.duplicate_dvcid,
                &mut path_entry.unconfirmed_dte,
                &mut path_entry.loaded_drive_serials,
                &mut path_entry.dvcid_models,
            ) {
                Ok((drive_serials, loaded)) => {
                    path_entry.dvcid_drive_serials = Some(drive_serials);
                    path_entry.loaded_drive_serials = Some(loaded);
                }
                Err(e) => {
                    path_entry.dvcid_unavailable = probe_unavailable(&e);
                    path_entry.dvcid_error = Some(e.to_string());
                }
            }
        }
    }
    result.observed = Some((serial, inq, path_entry));
    result
}

fn discover_with_budget(
    targets: Vec<ProbeTarget>,
    filter: &DiscoveryFilter,
    lock_dir: Option<&Path>,
    deadline: Option<Instant>,
) -> NodeDiscoveryReport {
    discover_active_paths(targets, filter, lock_dir, deadline, None)
}

#[cfg(feature = "fdb")]
fn discover_with_scope(
    targets: Vec<ProbeTarget>,
    filter: &DiscoveryFilter,
    lock_dir: Option<&Path>,
    deadline: Option<Instant>,
    attached: &[String],
) -> NodeDiscoveryReport {
    // The caller owns the exact attached device locks. Finish these reads
    // before returning control to the caller, including on timeout.
    summarize_discovery(
        targets
            .into_iter()
            .take_while(|_| remaining_discovery_timeout(deadline, u32::MAX).is_ok())
            .map(|target| {
                probe_discovery_path(target, filter, lock_dir, deadline, Some(attached), |_| {})
            }),
        true,
    )
}

fn summarize_discovery(
    paths: impl IntoIterator<Item = DiscoveryPathResult>,
    attached: bool,
) -> NodeDiscoveryReport {
    #[derive(Default)]
    struct ChangerAccum {
        vendor: String,
        product: String,
        revision: String,
        identity_conflict: bool,
        paths: Vec<DiscoveredDevicePath>,
    }
    #[derive(Default)]
    struct DriveAccum {
        identity_conflict: bool,
        vendor: String,
        product: String,
        revision: String,
        paths: Vec<DiscoveredDevicePath>,
    }

    let mut changers: BTreeMap<String, ChangerAccum> = BTreeMap::new();
    let mut drives: BTreeMap<String, DriveAccum> = BTreeMap::new();
    let mut unresolved_paths = BTreeMap::<String, Vec<DiscoveredDevicePath>>::new();
    let mut changers_with_failed_paths = BTreeSet::new();
    let mut drives_with_failed_paths = BTreeSet::new();
    let mut unresolved_devices = Vec::new();
    let mut skipped = BTreeSet::new();
    let mut warnings = Vec::new();

    for path in paths {
        skipped.extend(path.skipped);
        unresolved_devices.extend(path.unresolved);
        warnings.extend(path.warnings);
        if let Some((serial, failed_path)) = path.failed_path {
            if path.known_failed_changer {
                changers_with_failed_paths.insert(serial.clone());
            }
            if path.known_failed_drive {
                drives_with_failed_paths.insert(serial.clone());
            }
            unresolved_paths
                .entry(serial)
                .or_default()
                .push(failed_path);
        }
        let Some((serial, inq, path_entry)) = path.observed else {
            continue;
        };
        if inq.peripheral_type == PERIPHERAL_TYPE_CHANGER {
            let entry = changers.entry(serial).or_insert_with(|| ChangerAccum {
                vendor: inq.vendor.clone(),
                product: inq.product.clone(),
                revision: inq.revision,
                identity_conflict: false,
                paths: Vec::new(),
            });
            entry.identity_conflict |= entry.vendor != inq.vendor || entry.product != inq.product;
            entry.paths.push(path_entry);
        } else {
            let entry = drives.entry(serial).or_insert_with(|| DriveAccum {
                identity_conflict: false,
                vendor: String::new(),
                product: String::new(),
                revision: inq.revision,
                paths: Vec::new(),
            });
            for (saved, next) in [
                (&mut entry.vendor, inq.vendor),
                (&mut entry.product, inq.product),
            ] {
                if saved.is_empty() {
                    *saved = next;
                } else if !next.is_empty() && *saved != next {
                    entry.identity_conflict = true;
                }
            }
            entry.paths.push(path_entry);
        }
    }

    for (serial, mut paths) in unresolved_paths {
        // Publish partial evidence even if the live serial is only visible on
        // another node. Without a live alias, this entry cannot pass preflight.
        if changers_with_failed_paths.contains(&serial) {
            changers.entry(serial).or_default().paths.extend(paths);
            continue;
        }
        if let Some(changer) = changers.get_mut(&serial) {
            changer.paths.extend(paths);
        } else if drives.contains_key(&serial) || drives_with_failed_paths.contains(&serial) {
            // Initial discovery may lack a device type hint. Preserve a failed
            // drive inquiry as a blocking observation once its type is known.
            if !attached {
                for path in &mut paths {
                    path.dvcid_unavailable = false;
                    path.pr_unavailable = false;
                }
            }
            drives.entry(serial).or_default().paths.extend(paths);
        }
    }

    let changers = changers
        .into_iter()
        .map(|(serial, acc)| {
            let fc_target_ports = collect_fc_ports(&acc.paths);
            let fc_port_path_counts = collect_fc_port_path_counts(&acc.paths);
            let multipath_ambiguous = is_changer_multipath_ambiguous(&acc.paths, &fc_target_ports);
            let pr = aggregate_pr_observations(&acc.paths);
            let (dvcid_drive_serials, dvcid_error) = summarize_changer_dvcid(&acc.paths);
            DiscoveredChanger {
                serial,
                vendor: acc.vendor,
                product: acc.product,
                revision: acc.revision,
                identity_conflict: acc.identity_conflict,
                paths: acc.paths,
                fc_target_ports,
                fc_port_path_counts,
                multipath_ambiguous,
                dvcid_drive_serials,
                dvcid_error,
                pr,
            }
        })
        .collect();

    let drives = drives
        .into_iter()
        .map(|(serial, acc)| {
            let fc_target_ports = collect_fc_ports(&acc.paths);
            let multipath_ambiguous = acc.paths.len() > 1;
            let pr = aggregate_pr_observations(&acc.paths);
            DiscoveredDrive {
                identity_conflict: acc.identity_conflict,
                serial,
                vendor: acc.vendor,
                product: acc.product,
                revision: acc.revision,
                paths: acc.paths,
                fc_target_ports,
                multipath_ambiguous,
                pr,
            }
        })
        .collect();

    NodeDiscoveryReport {
        changers,
        drives,
        skipped_managed_serials: skipped.into_iter().collect(),
        warnings,
        unresolved_devices,
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl NodeDeviceDiscovery for SimNodeDiscovery {
    #[cfg(feature = "fdb")]
    fn discover_attached_scope(
        &self,
        filter: &DiscoveryFilter,
        serials: &[String],
        deadline: Instant,
    ) -> Result<NodeDiscoveryReport> {
        let report = discover_with_scope(
            sim_probe_targets(&self.topology, self.node_id, false),
            filter,
            self.lock_dir.as_deref(),
            Some(deadline),
            serials,
        );
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        Ok(report)
    }

    fn discover(&self, filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
        Ok(self.discover_active(filter, None))
    }

    fn discover_until(
        &self,
        filter: &DiscoveryFilter,
        deadline: Instant,
    ) -> Result<NodeDiscoveryReport> {
        let report = self.discover_active(filter, Some(active_discovery_deadline(deadline)?));
        remaining_discovery_timeout(Some(deadline), u32::MAX)?;
        Ok(report)
    }
}

#[cfg(any(test, feature = "onboarding-test-fixtures"))]
impl SimNodeDiscovery {
    fn discover_active(
        &self,
        filter: &DiscoveryFilter,
        deadline: Option<Instant>,
    ) -> NodeDiscoveryReport {
        discover_active_paths(
            sim_probe_targets(&self.topology, self.node_id, false),
            filter,
            self.lock_dir.as_deref(),
            deadline,
            Some((Arc::as_ptr(&self.topology.state) as usize, self.node_id)),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sysfs_lists_opaque_quantum_changer_without_an_sg_device_node() {
        let root = std::env::temp_dir().join(format!("tape-visible-{}", uuid::Uuid::new_v4()));
        let remote = "rport-15:0-10";
        let port = root.join("class/fc_remote_ports").join(remote);
        std::fs::create_dir_all(&port).unwrap();
        std::fs::write(port.join("port_name"), "0x500308c4431f5001\n").unwrap();
        for (sg, lun, device_type) in [("sg7", 1, 8), ("sg6", 0, 1)] {
            let device = root
                .join("devices/host15")
                .join(remote)
                .join(format!("target15:0:1/15:0:1:{lun}"));
            std::fs::create_dir_all(&device).unwrap();
            let entry = root.join("class/scsi_generic").join(sg);
            std::fs::create_dir_all(&entry).unwrap();
            std::os::unix::fs::symlink(&device, entry.join("device")).unwrap();
            std::fs::write(device.join("type"), device_type.to_string()).unwrap();
            std::fs::write(device.join("vendor"), "QUANTUM ").unwrap();
            std::fs::write(device.join("model"), "Scalar i3-i6 ").unwrap();
        }
        let mut hints = Mutex::new(SgSerialHints::default());
        let paths = visible_changer_paths(&root, &hints, None).unwrap();

        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].device_path, "/dev/sg7");
        assert_eq!(paths[0].serial, None);
        assert!(!paths[0].serial_conflict);
        assert_eq!(paths[0].vendor, "QUANTUM");
        assert_eq!(paths[0].product, "Scalar i3-i6");
        assert_eq!(
            paths[0].fc_target_port.as_deref(),
            Some("0x500308c4431f5001")
        );
        assert_eq!(paths[0].lun, Some(1));
        let sg = PathBuf::from("/dev/sg7");
        let identity = SgPathIdentity::capture_in(&root, &sg).unwrap();
        let vpd = identity.device.join("vpd_pg80");
        hints
            .get_mut()
            .unwrap()
            .remember(sg.clone(), identity.clone(), Some("QTM-A".into()));
        let verified = visible_changer_paths(&root, &hints, None).unwrap();
        assert_eq!(verified[0].serial.as_deref(), Some("QTM-A"));

        let mut parallel = paths[0].clone();
        let wrong_identity = SgPathIdentity {
            sysfs_inode: identity.sysfs_inode.wrapping_add(1),
            ..identity.clone()
        };
        parallel.reconcile_serial(&BTreeMap::from([(
            "/dev/sg7".to_owned(),
            (wrong_identity, Some("QTM-WRONG".into())),
        )]));
        assert_eq!(parallel.serial, None);
        parallel.reconcile_serial(&BTreeMap::from([(
            "/dev/sg7".to_owned(),
            (identity.clone(), Some("QTM-A".into())),
        )]));
        assert_eq!(parallel.serial.as_deref(), Some("QTM-A"));
        std::fs::write(&vpd, b"\x08\x80\x00\x05QTM-B").unwrap();
        let conflicted = visible_changer_paths(&root, &hints, None).unwrap();

        std::fs::remove_file(vpd).unwrap();
        hints
            .get_mut()
            .unwrap()
            .remember(sg, identity.clone(), None);
        let invalidated = visible_changer_paths(&root, &hints, None).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(conflicted[0].serial, None);
        assert!(conflicted[0].serial_conflict);
        assert_eq!(invalidated[0].serial, None);
        assert!(invalidated[0].serial_conflict);
        let fresh = BTreeMap::from([("/dev/sg7".into(), (identity, Some("QTM-A".into())))]);
        let mut restored = invalidated[0].clone();
        restored.reconcile_serial(&fresh);
        assert_eq!(restored.serial.as_deref(), Some("QTM-A"));
        assert!(!restored.serial_conflict);
        let mut hard_conflict = conflicted[0].clone();
        hard_conflict.reconcile_serial(&fresh);
        assert!(hard_conflict.serial_conflict);
        assert_eq!(hard_conflict.serial, None);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn sg_drive_probe_checks_live_identity_once_and_rejects_changed_ports() {
        use crate::scsi::{sense::SenseInfo, transport::FcTargetPort};

        const PORT: u64 = 0x5000_e111_7018_605d;
        struct Drive {
            commands: Arc<Mutex<Vec<u8>>>,
            initiator: Option<u64>,
            target: Option<u64>,
        }
        impl ScsiTransport for Drive {
            fn identity(&self) -> &str {
                "probe-test"
            }
            fn opened_fc_target(&self) -> Option<u64> {
                Some(PORT)
            }
            fn pr_initiator_port(&self) -> Option<u64> {
                self.initiator
            }
            fn pr_target_port(&self) -> Option<FcTargetPort> {
                Some(FcTargetPort {
                    wwpn: self.target?,
                    relative_id: None,
                })
            }
            fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
                assert_eq!(cdb[0], 0x12);
                self.commands.lock().unwrap().push(cdb[2]);
                let data = match cdb[2] {
                    0 => {
                        let mut standard = vec![b' '; 36];
                        standard[0] = 1;
                        standard[4] = 31;
                        standard
                    }
                    0x80 => vec![1, 0x80, 0, 2, b'D', b'1'],
                    0x83 => {
                        let mut page = vec![1, 0x83, 0, 20, 1, 0x93, 0, 8];
                        page.extend(PORT.to_be_bytes());
                        page.extend([1, 0x94, 0, 4, 0, 0, 0, 2]);
                        page
                    }
                    _ => unreachable!(),
                };
                buf[..data.len()].copy_from_slice(&data);
                Ok(ScsiResult {
                    status: 0,
                    sense: SenseInfo::from_bytes(&[]),
                    transferred: data.len(),
                    duration_ms: 0,
                })
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }
        let commands = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..2 {
            commands.lock().unwrap().clear();
            let log = Arc::clone(&commands);
            let targets = vec![ProbeTarget {
                device_path: "/dev/sg-test".into(),
                cached_serial: Some("D1".into()),
                serial_confirmed: true,
                fc_target_port: Ok(Some(format!("0x{PORT:016x}"))),
                sg_identity: None,
                open: Box::new(move || {
                    Ok(Box::new(Drive {
                        commands: log,
                        initiator: Some(9),
                        target: Some(PORT),
                    }))
                }),
            }];
            let device = single_scoped_device(
                open_targets(targets, &DynamicDeviceSpec::drive("D1"), None).unwrap(),
            )
            .unwrap();
            recheck_drive_ports(device.as_ref(), device.opened_fc_target().unwrap()).unwrap();
            assert_eq!(*commands.lock().unwrap(), [0, 0x80, 0x83]);
        }
        for (initiator, target) in [
            (None, Some(PORT)),
            (Some(0), Some(PORT)),
            (Some(9), None),
            (Some(9), Some(PORT + 1)),
        ] {
            let drive = Drive {
                commands: commands.clone(),
                initiator,
                target,
            };
            assert!(matches!(
                recheck_drive_ports(&drive, PORT),
                Err(TapeError::OwnershipLost { .. })
            ));
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn implicit_fc_drive_still_probes_full_status() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        let lib = SimLibrary::new(1, 1, 1);
        let topo = SimTopology::new();
        topo.attach_custom(
            1,
            "/dev/sg10",
            Some(lib.drive_serials()[0].clone()),
            None,
            move || {
                let device = lib.drive_as(0, 1);
                device.inject(Fault {
                    opcode: crate::scsi::cdb::opcode::PERSISTENT_RESERVE_IN,
                    action: FaultAction::CheckCondition {
                        sense_key: 5,
                        asc: 0x24,
                        ascq: 0,
                    },
                    after: 2,
                    remaining: 1,
                });
                Ok(Box::new(device))
            },
        );
        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .unwrap();
        let drive = &report.drives[0];
        assert!(
            drive
                .pr
                .error
                .as_deref()
                .is_some_and(|e| e.contains("FULL STATUS"))
                && drive.paths[0].fc_target_port.is_some(),
            "{drive:?}"
        );
    }
    use super::*;
    use crate::scsi::cdb::opcode;
    use crate::scsi::onboarding_test_fixture::SimQuirks;

    #[test]
    fn serial_cache_conflict_blocks_discovery_and_binding_until_reverified() {
        let library = SimLibrary::with_serials("CH-CACHE", vec!["DRV-NEW".into()], 1, 0);
        let topology = SimTopology::new();
        topology.attach_custom(1, "/dev/sg15", Some("DRV-OLD".into()), None, {
            let library = library.clone();
            move || Ok(Box::new(library.drive_as(0, 1)))
        });
        let filter = DiscoveryFilter::default();
        let report = topology.discovery_for(1).discover(&filter).unwrap();
        assert!(report.drives.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("DRV-OLD") && warning.contains("DRV-NEW"))
        );
        let factory = topology.provider_factory_for(1);
        for serial in ["DRV-OLD", "DRV-NEW"] {
            assert!(
                factory
                    .open_scoped(&DynamicDeviceSpec::drive(serial))
                    .is_err()
            );
        }
        assert!(
            topology
                .command_log()
                .iter()
                .all(|(_, _, op)| *op == opcode::INQUIRY)
        );

        let identity = SgPathIdentity {
            device: "/sys/mock/1:0:0:2".into(),
            sysfs_inode: 10,
            peripheral_type: Some(PERIPHERAL_TYPE_TAPE),
            wwpn: Ok(None),
        };
        let path = Path::new("/dev/sg15");
        let mut hints = SgSerialHints::default();
        assert_eq!(hints.get(path, &identity), None);
        hints.entries.insert(path.into(), (identity.clone(), None));
        assert_eq!(hints.get(path, &identity), Some(None));
        hints
            .entries
            .insert(path.into(), (identity.clone(), Some("DRV-NEW".into())));
        let confirmed = hints.get(path, &identity).unwrap();
        let replaced = SgPathIdentity {
            sysfs_inode: 11,
            ..identity
        };
        assert_eq!(hints.get(path, &replaced), None);
        topology.state.lock().unwrap().nodes.get_mut(&1).unwrap()[0].cached_serial = confirmed;
        let report = topology.discovery_for(1).discover(&filter).unwrap();
        assert_eq!(report.drives[0].serial, "DRV-NEW");
        assert!(
            factory
                .open_scoped(&DynamicDeviceSpec::drive("DRV-NEW"))
                .is_ok()
        );
    }

    #[test]
    fn discovers_vtl_non_shared_target_drives_via_dvcid_read_only() {
        let lib_a = SimLibrary::with_serials(
            "VTL-CHGR-A001",
            vec!["VTL-DRV-A01".into(), "VTL-DRV-A02".into()],
            8,
            2,
        );
        lib_a.set_quirks(SimQuirks {
            dvcid_vendor_model: true,
            ..SimQuirks::default()
        });
        lib_a.enable_changer_pr();

        let lib_b = SimLibrary::with_serials("VTL-CHGR-B001", vec!["VTL-DRV-B01".into()], 4, 1);
        lib_b.enable_changer_pr();

        let topo = SimTopology::new();
        // VTL 非共享 SCSI Target：机械手和各驱动器分别位于不同 sg/FC Target Port
        topo.attach_changer(1, "/dev/sg10", &lib_a, 1, Some("0x5000e11170186001"));
        topo.attach_drive(1, "/dev/sg20", &lib_a, 0, 1, Some("0x5000e11170186011"));
        topo.attach_drive(1, "/dev/sg21", &lib_a, 1, 1, Some("0x5000e11170186012"));
        topo.attach_changer(1, "/dev/sg30", &lib_b, 1, None);
        topo.attach_drive(1, "/dev/sg31", &lib_b, 0, 1, None);

        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .expect("discovery should succeed");

        assert_eq!(report.changers.len(), 2);
        assert_eq!(report.drives.len(), 3);

        let chgr_a = report
            .changers
            .iter()
            .find(|c| c.serial == "VTL-CHGR-A001")
            .unwrap();
        assert_eq!(
            chgr_a.dvcid_drive_serials,
            vec!["VTL-DRV-A01".to_string(), "VTL-DRV-A02".to_string()]
        );
        assert!(chgr_a.dvcid_error.is_none());
        assert_eq!(chgr_a.fc_target_ports, vec!["0x5000e11170186001"]);
        assert!(!chgr_a.multipath_ambiguous);

        let chgr_b = report
            .changers
            .iter()
            .find(|c| c.serial == "VTL-CHGR-B001")
            .unwrap();
        assert_eq!(chgr_b.dvcid_drive_serials, vec!["VTL-DRV-B01".to_string()]);
        assert!(chgr_b.fc_target_ports.is_empty());

        // 确认所有发出的 SCSI 命令均为只读操作
        let commands = topo.command_log();
        assert!(!commands.is_empty());
        let allowed = [
            opcode::INQUIRY,
            opcode::MODE_SENSE_10,
            opcode::READ_ELEMENT_STATUS,
            opcode::PERSISTENT_RESERVE_IN,
        ];
        for (node, path, op) in &commands {
            assert!(
                allowed.contains(op),
                "发现阶段禁止发出修改性 SCSI 命令: node={node} path={path} opcode=0x{op:02x}"
            );
        }
    }

    #[test]
    fn normalizes_fc_target_ports_and_identifies_multipath_ambiguity() {
        let lib_single_fc = SimLibrary::with_serials("FC-SINGLE-001", vec!["DRV-S01".into()], 2, 1);
        let lib_multi_fc = SimLibrary::with_serials("FC-MULTI-001", vec!["DRV-M01".into()], 2, 1);
        let lib_multi_sas =
            SimLibrary::with_serials("SAS-MULTI-001", vec!["DRV-SAS01".into()], 2, 1);
        let lib_bad_wwpn =
            SimLibrary::with_serials("FC-BAD-WWPN-01", vec!["DRV-BAD01".into()], 2, 1);
        let lib_dual_hba =
            SimLibrary::with_serials("FC-DUAL-HBA-01", vec!["DRV-HBA01".into()], 2, 1);

        let topo = SimTopology::new();
        // 单路径 FC（大写无 0x 前缀）-> 规范化且无歧义
        topo.attach_changer(1, "/dev/sg1", &lib_single_fc, 1, Some("5000E1117018605D"));
        // 多路径 FC（两个不同 WWPN）-> 规范化并标记 multipath_ambiguous = true
        topo.attach_changer(1, "/dev/sg2", &lib_multi_fc, 1, Some("5000E11170186070"));
        topo.attach_changer(1, "/dev/sg3", &lib_multi_fc, 1, Some("0x5000e1117018605d"));
        // 非 FC 多路径 -> 标记 multipath_ambiguous = true
        topo.attach_changer(1, "/dev/sg4", &lib_multi_sas, 1, None);
        topo.attach_changer(1, "/dev/sg5", &lib_multi_sas, 1, None);
        // 非法 WWPN -> 产出 warning 且不记录无效端口
        topo.attach_changer(1, "/dev/sg6", &lib_bad_wwpn, 1, Some("not-a-wwpn"));
        // 双主机 HBA 路径指向同一 FC 目标端口 -> 同样标记 multipath_ambiguous = true
        topo.attach_changer(1, "/dev/sg7", &lib_dual_hba, 1, Some("5000E11170186099"));
        topo.attach_changer(1, "/dev/sg8", &lib_dual_hba, 1, Some("0x5000e11170186099"));

        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .expect("discovery should succeed");

        let single = report
            .changers
            .iter()
            .find(|c| c.serial == "FC-SINGLE-001")
            .unwrap();
        assert_eq!(single.fc_target_ports, vec!["0x5000e1117018605d"]);
        assert!(!single.multipath_ambiguous);

        let multi_fc = report
            .changers
            .iter()
            .find(|c| c.serial == "FC-MULTI-001")
            .unwrap();
        assert_eq!(
            multi_fc.fc_target_ports,
            vec!["0x5000e1117018605d", "0x5000e11170186070"]
        );
        assert!(multi_fc.multipath_ambiguous);
        assert_eq!(multi_fc.paths.len(), 2);

        let multi_sas = report
            .changers
            .iter()
            .find(|c| c.serial == "SAS-MULTI-001")
            .unwrap();
        assert!(multi_sas.fc_target_ports.is_empty());
        assert!(multi_sas.multipath_ambiguous);

        let bad_wwpn = report
            .changers
            .iter()
            .find(|c| c.serial == "FC-BAD-WWPN-01")
            .unwrap();
        assert!(bad_wwpn.fc_target_ports.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("FC-BAD-WWPN-01") && w.contains("FC 目标端口无效"))
        );

        let dual_hba = report
            .changers
            .iter()
            .find(|c| c.serial == "FC-DUAL-HBA-01")
            .unwrap();
        assert_eq!(dual_hba.fc_target_ports, vec!["0x5000e11170186099"]);
        assert_eq!(
            dual_hba.fc_port_path_counts.get("0x5000e11170186099"),
            Some(&2)
        );
        assert_eq!(dual_hba.paths.len(), 2);
        assert!(dual_hba.multipath_ambiguous);
    }

    #[test]
    fn pr_unsupported_keeps_status_and_sense_in_json() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        for asc in [0x20, 0x24] {
            let lib = SimLibrary::new(1, 1, 1);
            let d = lib.drive_as(0, 1);
            d.inject(Fault {
                opcode: crate::scsi::cdb::opcode::PERSISTENT_RESERVE_IN,
                action: FaultAction::CheckCondition {
                    sense_key: 5,
                    asc,
                    ascq: 0,
                },
                after: 0,
                remaining: 1,
            });
            let (obs, _) = probe_pr(&d, false, |_| {});
            let json = serde_json::to_value(obs).unwrap();
            assert_eq!(json["pr_unsupported"], true);
            let error = json["error"].as_str().expect("missing PR diagnostics");
            assert!(
                error.contains("status=0x02")
                    && error.contains(&format!("05/{asc:02x}/00"))
                    && error.contains("sense=70"),
                "{error}"
            );
        }
    }

    #[test]
    fn detects_pr_occupancy_keys_only_holder_unsupported_and_malformed_responses() {
        use crate::scsi::cdb;
        use crate::scsi::sense::SenseInfo;

        let lib = SimLibrary::with_serials(
            "PR-CHGR-001",
            vec![
                "PR-DRV-CLEAN".into(),
                "PR-DRV-KEYS".into(),
                "PR-DRV-HELD".into(),
            ],
            4,
            1,
        );
        // 机械手默认未启用 PR -> 返回 ILLEGAL REQUEST (05/20) -> pr_unsupported = true
        // 驱动器 1：外部发起方仅注册键（无预留持有者）
        let ext_drv1 = lib.drive_as(1, 99);
        let mut reg_param = [0u8; 24];
        let ext_key1: u64 = 0x1000_0000_0000_0001;
        reg_param[8..16].copy_from_slice(&ext_key1.to_be_bytes());
        ext_drv1
            .execute_write(
                &cdb::persistent_reserve_out(0x06, 0, 24),
                &reg_param,
                30_000,
            )
            .expect("register external key");

        // 驱动器 2：外部发起方持有 Exclusive Access (0x03) 预留
        let ext_drv2 = lib.drive_as(2, 99);
        let ext_key2 = reservation::ReservationKey::new(9, 42);
        reservation::fence(&ext_drv2, ext_key2).expect("external fence");

        // 自定义传输：返回截断的 PR IN 响应 & 返回 SCSI CHECK CONDITION 错误
        struct CustomPrDrive {
            serial: &'static str,
            mode: CustomPrMode,
        }
        enum CustomPrMode {
            TruncatedPr,
            TruncatedReadKeysPayload,
            ScsiError,
        }
        impl ScsiTransport for CustomPrDrive {
            fn identity(&self) -> &str {
                self.serial
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!("discovery must not send no-data commands")
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!("discovery must not send write commands")
            }
            fn execute_read(&self, cdb: &[u8], out: &mut [u8], _: u32) -> Result<ScsiResult> {
                match cdb[0] {
                    opcode::INQUIRY if cdb[1] & 0x01 == 0 => {
                        out.fill(0);
                        out[0] = PERIPHERAL_TYPE_TAPE;
                        out[4] = 91;
                        out[8..16].copy_from_slice(b"IBM     ");
                        out[16..32].copy_from_slice(b"ULT3580-TD8     ");
                        out[32..36].copy_from_slice(b"0001");
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 96,
                            duration_ms: 0,
                        })
                    }
                    opcode::INQUIRY => {
                        out.fill(0);
                        out[0] = PERIPHERAL_TYPE_TAPE;
                        out[1] = 0x80;
                        let s = self.serial.as_bytes();
                        out[2..4].copy_from_slice(&(s.len() as u16).to_be_bytes());
                        out[4..4 + s.len()].copy_from_slice(s);
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 4 + s.len(),
                            duration_ms: 0,
                        })
                    }
                    opcode::PERSISTENT_RESERVE_IN => match self.mode {
                        CustomPrMode::TruncatedPr => Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 4, // 少于 8 字节头，触发 InvalidResponse
                            duration_ms: 0,
                        }),
                        CustomPrMode::TruncatedReadKeysPayload => {
                            // 完整 8 字节 READ KEYS 头声明 additional length = 8，但实际未返回任何 key 字节
                            out.fill(0);
                            out[0..4].copy_from_slice(&1u32.to_be_bytes());
                            out[4..8].copy_from_slice(&8u32.to_be_bytes());
                            Ok(ScsiResult {
                                status: 0,
                                sense: SenseInfo::from_bytes(&[]),
                                transferred: 8,
                                duration_ms: 0,
                            })
                        }
                        CustomPrMode::ScsiError => Err(TapeError::ScsiCommand {
                            status: 0x02,
                            sense_key: 0x02,
                            asc: 0x04,
                            ascq: 0x01,
                            sense: None,
                        }),
                    },
                    other => panic!("unexpected opcode 0x{other:02x}"),
                }
            }
        }

        let topo = SimTopology::new();
        topo.attach_changer(1, "/dev/sg0", &lib, 1, None);
        topo.attach_drive(1, "/dev/sg1", &lib, 0, 1, None);
        topo.attach_drive(1, "/dev/sg2", &lib, 1, 1, None);
        topo.attach_drive(1, "/dev/sg3", &lib, 2, 1, None);
        topo.attach_custom(1, "/dev/sg4", Some("PR-DRV-TRUNC".into()), None, || {
            Ok(Box::new(CustomPrDrive {
                serial: "PR-DRV-TRUNC",
                mode: CustomPrMode::TruncatedPr,
            }))
        });
        topo.attach_custom(
            1,
            "/dev/sg6",
            Some("PR-DRV-TRUNC-KEYS".into()),
            None,
            || {
                Ok(Box::new(CustomPrDrive {
                    serial: "PR-DRV-TRUNC-KEYS",
                    mode: CustomPrMode::TruncatedReadKeysPayload,
                }))
            },
        );
        topo.attach_custom(1, "/dev/sg5", Some("PR-DRV-ERR".into()), None, || {
            Ok(Box::new(CustomPrDrive {
                serial: "PR-DRV-ERR",
                mode: CustomPrMode::ScsiError,
            }))
        });

        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .expect("discovery should succeed");

        let chgr = report
            .changers
            .iter()
            .find(|c| c.serial == "PR-CHGR-001")
            .unwrap();
        assert!(!chgr.pr.pr_occupied);
        assert!(chgr.pr.pr_unsupported);
        assert!(!chgr.pr.is_clear());

        let clean = report
            .drives
            .iter()
            .find(|d| d.serial == "PR-DRV-CLEAN")
            .unwrap();
        assert!(!clean.pr.pr_occupied);
        assert!(!clean.pr.pr_unsupported);
        assert!(clean.pr.keys.is_empty());
        assert!(clean.pr.holder_key.is_none());
        assert!(clean.pr.is_clear());

        let keys_only = report
            .drives
            .iter()
            .find(|d| d.serial == "PR-DRV-KEYS")
            .unwrap();
        assert!(keys_only.pr.pr_occupied);
        assert_eq!(keys_only.pr.keys, vec!["0x1000000000000001"]);
        assert!(keys_only.pr.holder_key.is_none());
        assert!(!keys_only.pr.is_clear());

        let held = report
            .drives
            .iter()
            .find(|d| d.serial == "PR-DRV-HELD")
            .unwrap();
        assert!(held.pr.pr_occupied);
        assert_eq!(
            held.pr.holder_key.as_deref(),
            Some(format!("0x{:016x}", ext_key2.0).as_str())
        );
        assert_eq!(
            held.pr.holder_type,
            Some(reservation::PR_TYPE_EXCLUSIVE_ACCESS)
        );
        assert!(!held.pr.is_clear());

        let trunc = report
            .drives
            .iter()
            .find(|d| d.serial == "PR-DRV-TRUNC")
            .unwrap();
        assert!(trunc.pr.error.is_some());
        assert!(!trunc.pr.is_clear());

        let trunc_keys = report
            .drives
            .iter()
            .find(|d| d.serial == "PR-DRV-TRUNC-KEYS")
            .unwrap();
        assert!(trunc_keys.pr.error.is_some());
        assert!(!trunc_keys.pr.pr_occupied);
        assert!(!trunc_keys.pr.is_clear());

        let scsi_err = report
            .drives
            .iter()
            .find(|d| d.serial == "PR-DRV-ERR")
            .unwrap();
        let err_msg = scsi_err.pr.error.as_deref().unwrap();
        assert!(err_msg.contains("0x02") && err_msg.contains("0x04") && err_msg.contains("0x01"));
        assert!(!scsi_err.pr.is_clear());
    }

    #[test]
    fn opened_sg_path_rejects_reused_number_and_changed_fc_port() {
        let first = SgPathIdentity {
            device: "/sys/devices/rport-1:0-1/target1:0:1/1:0:1:0".into(),
            sysfs_inode: 1,
            wwpn: Ok(Some("0x5005076302330001".into())),
            peripheral_type: Some(PERIPHERAL_TYPE_CHANGER),
        };
        let second = SgPathIdentity {
            device: "/sys/devices/rport-1:0-2/target1:0:2/1:0:2:0".into(),
            sysfs_inode: 2,
            wwpn: Ok(Some("0x5005076302330002".into())),
            peripheral_type: Some(PERIPHERAL_TYPE_CHANGER),
        };
        assert!(first.verify(&first, "1:0:1:0").is_ok());
        assert!(first.verify(&second, "1:0:2:0").is_err());
        assert!(first.verify(&first, "1:0:2:0").is_err());
    }

    #[test]
    fn unresolved_sg_paths_only_block_scopes_they_can_match() {
        let mut path = SgPathIdentity {
            device: "/sys/devices/rport-1:0-1/target1:0:1/1:0:1:0".into(),
            sysfs_inode: 1,
            wwpn: Ok(Some("0x5005076302330001".into())),
            peripheral_type: Some(PERIPHERAL_TYPE_TAPE),
        };
        let drive = DynamicDeviceSpec::drive("DRIVE-01");
        let changer = DynamicDeviceSpec::changer("CHANGER-01", Some("0x5005076302330002".into()));
        assert!(path.may_match(&drive));
        assert!(!path.may_match(&changer));
        path.peripheral_type = Some(PERIPHERAL_TYPE_CHANGER);
        assert!(!path.may_match(&drive));
        assert!(!path.may_match(&changer));
        assert!(path.may_match(&DynamicDeviceSpec::changer("CHANGER-01", None)));
        path.wwpn = Err("WWPN 未知".into());
        assert!(path.may_match(&changer));
        path.peripheral_type = None;
        assert!(path.may_match(&drive));
        path.peripheral_type = Some(0);
        assert!(!path.may_match(&drive));
        assert!(!path.may_match(&changer));
    }

    #[test]
    fn scoped_census_waits_for_possible_duplicates_without_opening_unrelated_paths() {
        let path_a = PathBuf::from("/dev/sg1");
        let path_b = PathBuf::from("/dev/sg2");
        let spec = DynamicDeviceSpec::drive("DR-COLD");
        let lib = SimLibrary::with_serials("CH-COLD", vec!["DR-COLD".into()], 2, 1);
        let scan = |other_type, other_serial: Option<&str>| {
            select_sg_probe_targets(
                vec![path_a.clone(), path_b.clone()],
                Some(&spec),
                |path| {
                    let (peripheral_type, serial) = if path == path_a {
                        (PERIPHERAL_TYPE_TAPE, Some("DR-COLD"))
                    } else {
                        (other_type, other_serial)
                    };
                    (
                        Ok(SgPathIdentity {
                            device: path.to_owned(),
                            sysfs_inode: 1,
                            wwpn: Ok(None),
                            peripheral_type: Some(peripheral_type),
                        }),
                        serial.map(str::to_owned),
                        serial.is_some(),
                    )
                },
                |scheduled| {
                    let paths: Vec<_> = scheduled.iter().map(|(path, _)| path).collect();
                    let expected = if other_serial.is_none() && other_type == PERIPHERAL_TYPE_TAPE {
                        vec![&path_b]
                    } else {
                        vec![]
                    };
                    assert_eq!(paths, expected);
                },
            )
            .and_then(|mut targets| {
                for target in &mut targets {
                    let lib = lib.clone();
                    target.open = Box::new(move || Ok(Box::new(lib.drive_as(0, 1))));
                }
                open_targets(targets, &spec, None)
            })
        };
        assert_eq!(scan(PERIPHERAL_TYPE_CHANGER, None).unwrap().len(), 1);
        let pending = scan(PERIPHERAL_TYPE_TAPE, None).err().unwrap();
        assert!(pending.to_string().contains("/dev/sg2"));
        let duplicate = scan(PERIPHERAL_TYPE_TAPE, Some("DR-COLD")).err().unwrap();
        assert!(duplicate.to_string().contains("2 条重复路径"));
    }

    #[test]
    fn an_inflight_changer_probe_does_not_block_drive_path_revalidation() {
        use std::sync::Barrier;

        for identified in ["DRIVE-B", "DRIVE-A"] {
            let path_a = PathBuf::from("/dev/sg1");
            let path_b = PathBuf::from("/dev/sg2");
            let changer = PathBuf::from("/dev/sg3");
            let changer_identity = SgPathIdentity {
                peripheral_type: Some(PERIPHERAL_TYPE_CHANGER),
                ..test_tape_identity(&changer)
            };
            let hints = Mutex::new(SgSerialHints::default());
            let slow_started = Barrier::new(2);
            let release_changer = Barrier::new(2);
            let spec = DynamicDeviceSpec::drive("DRIVE-A");
            let lib = SimLibrary::with_serials("CHANGER", vec!["DRIVE-A".into()], 1, 1);
            {
                let mut state = hints.lock().unwrap();
                state.remember(
                    path_a.clone(),
                    test_tape_identity(&path_a),
                    Some("DRIVE-A".into()),
                );
                assert_eq!(
                    state.schedule_resolution(
                        vec![(changer.clone(), changer_identity.clone())],
                        Instant::now()
                    ),
                    1
                );
            }
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    run_sg_resolution(&hints, |path, _| {
                        assert_eq!(path, changer);
                        slow_started.wait();
                        release_changer.wait();
                        None
                    })
                });
                slow_started.wait();
                let snapshot = || {
                    hints.lock().unwrap().scoped_snapshot(
                        || None,
                        || Ok(vec![path_a.clone(), path_b.clone(), changer.clone()]),
                        |path| {
                            Ok(if path == changer {
                                changer_identity.clone()
                            } else {
                                test_tape_identity(path)
                            })
                        },
                    )
                };
                let bound = open_with_scoped_sg_snapshot(
                    &spec,
                    None,
                    snapshot,
                    |paths| {
                        let start = hints
                            .lock()
                            .unwrap()
                            .schedule_resolution(paths, Instant::now());
                        for _ in 0..start {
                            scope.spawn(|| {
                                run_sg_resolution(&hints, |path, _| {
                                    assert_eq!(path, path_b);
                                    Some(identified.into())
                                })
                            });
                        }
                    },
                    |snap| {
                        let mut targets = snap.select(&spec)?;
                        for target in &mut targets {
                            let device = lib.drive_as(0, 1);
                            target.open = Box::new(move || Ok(Box::new(device)));
                        }
                        open_targets(targets, &spec, None)
                    },
                );
                let changer_still_inflight = hints.lock().unwrap().in_flight.contains_key(&changer);
                release_changer.wait();
                assert!(changer_still_inflight);
                if identified == "DRIVE-B" {
                    let (devices, proof) = bound.unwrap();
                    assert_eq!(devices.len(), 1);
                    assert_eq!(proof.len(), 1);
                    assert_eq!(proof[0].serial.as_deref(), Some("DRIVE-A"));
                } else {
                    assert!(bound.err().unwrap().to_string().contains("2 条重复路径"));
                }
            });
        }
    }

    #[test]
    fn sg_worker_cannot_overwrite_a_newer_live_identity_observation() {
        let path = PathBuf::from("/dev/sg1");
        let identity = test_tape_identity(&path);
        for newer in [Some("NEW"), None] {
            let hints = Mutex::new(SgSerialHints::default());
            let started = std::sync::Barrier::new(2);
            let finish = std::sync::Barrier::new(2);
            assert_eq!(
                hints
                    .lock()
                    .unwrap()
                    .schedule_resolution(vec![(path.clone(), identity.clone())], Instant::now()),
                1
            );
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    run_sg_resolution(&hints, |_, _| {
                        started.wait();
                        finish.wait();
                        Some("OLD".into())
                    })
                });
                started.wait();
                hints.lock().unwrap().remember(
                    path.clone(),
                    identity.clone(),
                    newer.map(str::to_owned),
                );
                finish.wait();
            });
            assert_eq!(
                hints.lock().unwrap().get(&path, &identity),
                Some(newer.map(str::to_owned))
            );
        }
    }

    #[test]
    fn scoped_changer_never_probes_another_confirmed_target_port() {
        let lib = SimLibrary::with_serials("CH-PORT", vec!["DRIVE-A".into()], 1, 1);
        let selected = "0x5000000000000001";
        let other = "0x5000000000000002";
        let spec = DynamicDeviceSpec::changer("CH-PORT", Some(selected.into()));
        let paths = [PathBuf::from("/dev/sg1"), PathBuf::from("/dev/sg2")];
        let identity = |path: &Path| SgPathIdentity {
            peripheral_type: Some(PERIPHERAL_TYPE_CHANGER),
            wwpn: Ok(Some(if path == paths[0] { selected } else { other }.into())),
            ..test_tape_identity(path)
        };
        let mut hints = SgSerialHints::default();
        for path in &paths {
            hints.remember(path.clone(), identity(path), Some("CH-PORT".into()));
        }
        let snapshot = hints
            .scoped_snapshot(|| None, || Ok(paths.to_vec()), |path| Ok(identity(path)))
            .unwrap();
        let mut targets = snapshot.select(&spec).unwrap();
        for target in &mut targets {
            let changer = lib.changer_as(1);
            target.open = if target.device_path == "/dev/sg1" {
                Box::new(move || Ok(Box::new(changer)))
            } else {
                Box::new(|| Err(TapeError::NotReady("另一 WWPN 的 INQUIRY 失败".into())))
            };
        }
        let devices = open_targets(targets, &spec, None).unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].name.contains("/dev/sg1"));
    }

    fn test_tape_identity(path: &Path) -> SgPathIdentity {
        SgPathIdentity {
            device: path.to_owned(),
            sysfs_inode: 1,
            wwpn: Ok(None),
            peripheral_type: Some(PERIPHERAL_TYPE_TAPE),
        }
    }

    #[test]
    fn nvme_refresh_requires_complete_events_and_unchanged_device_nodes() {
        let path = PathBuf::from("/dev/sg1");
        let original = SgPathObservation {
            path: path.clone(),
            identity: Ok(test_tape_identity(&path)),
            node_identity: Some(SgNodeIdentity {
                dev: 1,
                inode: 2,
                rdev: 3,
                ctime: (4, 5),
            }),
            serial: Some("DRIVE-A".into()),
        };
        let snapshot = |sequence, observation| SgPathSnapshot {
            stamp: Some(SgTopologyStamp {
                uevent_sequence: sequence,
                dev_identity: (1, 1),
                dev_mtime: (sequence as i64, 0),
                dev_ctime: (sequence as i64, 0),
            }),
            captured: Instant::now(),
            by_serial: BTreeMap::from([("DRIVE-A".into(), vec![observation])]),
            unresolved: Vec::new(),
        };
        let old = snapshot(100, original.clone());
        let refreshed = snapshot(101, original.clone());
        assert!(irrelevant_nvme_refresh(&old, &refreshed, |from, to| (
            from, to
        ) == (
            100, 101
        )));
        assert!(!irrelevant_nvme_refresh(&old, &refreshed, |_, _| false));
        let mut replaced = original.clone();
        replaced.node_identity.as_mut().unwrap().inode += 1;
        assert!(!irrelevant_nvme_refresh(
            &old,
            &snapshot(101, replaced),
            |_, _| true
        ));
        let mut missing = original;
        missing.node_identity = None;
        assert!(!irrelevant_nvme_refresh(
            &old,
            &snapshot(101, missing),
            |_, _| true
        ));
    }

    #[test]
    fn unrelated_nvme_event_does_not_require_requalifying_the_same_scope() {
        let lib = SimLibrary::with_serials("CHANGER", vec!["DRIVE-A".into()], 1, 1);
        let spec = DynamicDeviceSpec::drive("DRIVE-A");
        let path = PathBuf::from("/dev/sg1");
        let observation = SgPathObservation {
            path: path.clone(),
            identity: Ok(test_tape_identity(&path)),
            node_identity: None,
            serial: Some("DRIVE-A".into()),
        };
        let snapshot = Arc::new(SgPathSnapshot {
            stamp: None,
            captured: Instant::now(),
            by_serial: BTreeMap::from([("DRIVE-A".into(), vec![observation.clone()])]),
            unresolved: Vec::new(),
        });
        let transport = ScopedSgTransport {
            inner: Box::new(lib.drive(0)),
            spec,
            proof: Arc::from([observation]),
            revision: AtomicU64::new(1),
            disruption: AtomicU64::new(1),
        };
        // The global discovery revision advanced during the LOCATE/WFM, while
        // the drive's exact scope remained valid. A requalification signal
        // makes the GuardedTransport reject the following READ/WRITE.
        let requires_requalification = transport
            .wait_for_scoped_path(
                Instant::now() + Duration::from_secs(1),
                || Ok((snapshot.clone(), 2)),
                |_| panic!("known scope requires no identity probe"),
                || (2, 1),
            )
            .unwrap();
        assert!(!requires_requalification);
        // A gap or a real SG/FC event still invalidates the existing guard,
        // even when the current snapshot happens to look identical.
        assert!(
            transport
                .wait_for_scoped_path(
                    Instant::now() + Duration::from_secs(1),
                    || Ok((snapshot.clone(), 3)),
                    |_| panic!("known scope requires no identity probe"),
                    || (3, 2),
                )
                .unwrap()
        );
    }

    #[test]
    fn unrelated_refresh_preserves_guarded_read_and_checkpoint_dispatch() {
        use crate::daemon::permission::{GuardedTransport, Permission, Phase};
        use crate::scsi::{cdb, onboarding_test_fixture::SimCartridge};

        struct Fixture {
            scope: ScopedSgTransport,
            snapshot: Arc<SgPathSnapshot>,
            revision: Arc<AtomicU64>,
            disruption: Arc<AtomicU64>,
        }
        impl ScsiTransport for Fixture {
            fn identity(&self) -> &str {
                self.scope.identity()
            }
            fn wait_for_device_path(&self, deadline: Instant) -> Result<bool> {
                self.scope.wait_for_scoped_path(
                    deadline,
                    || Ok((self.snapshot.clone(), self.revision.load(Ordering::Acquire))),
                    |_| panic!("known device scope requires no inquiry"),
                    || {
                        (
                            self.revision.load(Ordering::Acquire),
                            self.disruption.load(Ordering::Acquire),
                        )
                    },
                )
            }
            fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.scope.execute_no_data(cdb, timeout)
            }
            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> Result<ScsiResult> {
                self.scope.execute_read(cdb, data, timeout)
            }
            fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.scope.execute_write(cdb, data, timeout)
            }
        }
        let library = SimLibrary::with_serials("CHANGER", vec!["DRIVE-A".into()], 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("L00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("L00001L8", 0).unwrap();
        let device = library.drive(0);
        let data = [0x51; 512];
        device
            .execute_write(&cdb::write_6(false, data.len() as u32), &data, 1000)
            .unwrap()
            .into_good()
            .unwrap();
        let path = PathBuf::from("/dev/sg1");
        let entry = SgPathObservation {
            path: path.clone(),
            identity: Ok(test_tape_identity(&path)),
            node_identity: None,
            serial: Some("DRIVE-A".into()),
        };
        let snapshot = Arc::new(SgPathSnapshot {
            stamp: None,
            captured: Instant::now(),
            by_serial: BTreeMap::from([("DRIVE-A".into(), vec![entry.clone()])]),
            unresolved: Vec::new(),
        });
        let revision = Arc::new(AtomicU64::new(1));
        let disruption = Arc::new(AtomicU64::new(1));
        let permission = Arc::new(Permission::default());
        assert!(permission.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(10)));
        let guard = GuardedTransport::new(
            Box::new(Fixture {
                scope: ScopedSgTransport {
                    inner: Box::new(device),
                    spec: DynamicDeviceSpec::drive("DRIVE-A"),
                    proof: Arc::from([entry]),
                    revision: AtomicU64::new(1),
                    disruption: AtomicU64::new(1),
                },
                snapshot,
                revision: revision.clone(),
                disruption: disruption.clone(),
            }),
            permission,
            1,
        );
        guard
            .execute_no_data(&cdb::locate_16(0, 0, true, false), 1000)
            .unwrap()
            .into_good()
            .unwrap();
        let proof = guard.guarded_handle_id().unwrap();
        revision.store(2, Ordering::Release);
        let mut read = [0u8; 512];
        guard
            .execute_read(&cdb::read_6(false, read.len() as u32), &mut read, 1000)
            .unwrap()
            .into_good()
            .unwrap();
        assert_eq!(read, data);
        assert_eq!(guard.guarded_handle_id(), Some(proof));
        let _pinned = guard.pin_guarded_lane(Some(proof)).unwrap();
        revision.store(3, Ordering::Release);
        guard
            .execute_no_data(&cdb::write_filemarks(0), 1000)
            .unwrap()
            .into_good()
            .unwrap();
        assert_eq!(guard.guarded_handle_id(), Some(proof));
        disruption.store(2, Ordering::Release);
        revision.store(4, Ordering::Release);
        assert!(
            guard
                .execute_no_data(&cdb::write_filemarks(0), 1000)
                .is_err()
        );
        assert!(guard.guarded_handle_id().is_none());
    }

    #[test]
    fn bounded_sg_open_keeps_inquiry_failure_only_if_scope_is_still_unique() {
        let port = "0x5000000000000001";
        let serial = "CH-A";
        let spec = DynamicDeviceSpec::changer(serial, Some(port.to_owned()));
        let snapshot = |count| {
            Arc::new(SgPathSnapshot {
                stamp: None,
                captured: Instant::now(),
                by_serial: BTreeMap::from([(
                    serial.to_owned(),
                    (1..=count)
                        .map(|id| {
                            let path = PathBuf::from(format!("/dev/sg{id}"));
                            let identity = SgPathIdentity {
                                peripheral_type: Some(PERIPHERAL_TYPE_CHANGER),
                                wwpn: Ok(Some(port.to_owned())),
                                ..test_tape_identity(&path)
                            };
                            SgPathObservation {
                                path,
                                identity: Ok(identity),
                                node_identity: None,
                                serial: Some(serial.to_owned()),
                            }
                        })
                        .collect(),
                )]),
                unresolved: Vec::new(),
            })
        };
        for after in [1, 2] {
            let probes = std::cell::Cell::new(0);
            let before = snapshot(1);
            let refreshed = snapshot(after);
            let result = open_with_scoped_sg_snapshot(
                &spec,
                Some(Instant::now() + Duration::from_secs(1)),
                || {
                    probes.set(probes.get() + 1);
                    Ok(if probes.get() == 1 {
                        before.clone()
                    } else {
                        refreshed.clone()
                    })
                },
                |_| panic!("限时取证不得安排后台探测"),
                |_| {
                    Err(TapeError::ScopedInquiryUnavailable {
                        device: "/dev/sg1".into(),
                        command: "标准 INQUIRY",
                        source: Box::new(TapeError::ScsiHost(3)),
                    })
                },
            );
            assert_eq!(probes.get(), 2);
            if after == 1 {
                assert!(matches!(
                    result,
                    Err(TapeError::ScopedInquiryUnavailable { .. })
                ));
            } else {
                assert!(matches!(result, Err(TapeError::NotReady(_))));
            }
        }
    }

    #[test]
    fn bounded_sg_open_does_not_queue_unconfirmed_path_inquiry() {
        let path = PathBuf::from("/dev/sg42");
        let snapshot = Arc::new(SgPathSnapshot {
            stamp: None,
            captured: Instant::now(),
            by_serial: BTreeMap::new(),
            unresolved: vec![SgPathObservation {
                identity: Ok(test_tape_identity(&path)),
                path,
                node_identity: None,
                serial: None,
            }],
        });
        let result = open_with_scoped_sg_snapshot(
            &DynamicDeviceSpec::drive("DRIVE-PENDING"),
            Some(Instant::now() + Duration::from_secs(1)),
            || Ok(snapshot.clone()),
            |_| panic!("限时取证不得把未确认路径加入后台探测"),
            |_| panic!("未确认路径可能匹配驱动器，必须拒绝打开"),
        );
        assert!(matches!(
            result,
            Err(TapeError::NotReady(detail)) if detail.contains("/dev/sg42")
        ));
    }

    #[test]
    fn discovery_preserves_cdb_timeout() {
        assert_eq!(
            remaining_discovery_timeout(Some(Instant::now() + Duration::from_millis(120)), 60000)
                .unwrap(),
            60000
        );
    }
    #[test]
    fn unchanged_sg_refresh_keeps_read_window() {
        let mut hints = SgSerialHints::default();
        let path = PathBuf::from("/dev/sg1");
        hints.remember(path.clone(), test_tape_identity(&path), Some("D".into()));
        let snapshot = |hints: &mut SgSerialHints, count: usize| {
            hints
                .scoped_snapshot(
                    || None,
                    || {
                        Ok((1..=count)
                            .map(|i| PathBuf::from(format!("/dev/sg{i}")))
                            .collect())
                    },
                    |p| Ok(test_tape_identity(p)),
                )
                .unwrap()
        };
        let first = snapshot(&mut hints, 1);
        let refresh = snapshot(&mut hints, 1);
        use crate::daemon::permission::{GuardedTransport, Permission, Phase};
        use crate::scsi::{
            cdb,
            onboarding_test_fixture::{SimCartridge, SimLibrary, SimTransport},
        };
        struct Refreshed(SimTransport, Arc<SgPathSnapshot>, Arc<SgPathSnapshot>);
        impl ScsiTransport for Refreshed {
            fn identity(&self) -> &str {
                self.0.identity()
            }
            fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
                Ok(!same_sg_snapshot(&self.1, &self.2))
            }
            fn execute_read(&self, c: &[u8], data: &mut [u8], t: u32) -> Result<ScsiResult> {
                self.0.execute_read(c, data, t)
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 20), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let drive = library.drive(0);
        drive
            .execute_write(&cdb::write_6(false, 3), b"abc", 0)
            .unwrap();
        drive.execute_no_data(&cdb::rewind(), 0).unwrap();
        let permission = Arc::new(Permission::default());
        assert!(permission.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let read = |next| {
            let guarded = GuardedTransport::new(
                Box::new(Refreshed(library.drive(0), first.clone(), next)),
                permission.clone(),
                1,
            );
            let mut data = [0; 3];
            guarded
                .execute_read(&cdb::read_6(false, 3), &mut data, 1000)
                .map(|_| data)
        };
        assert!(matches!(
            read(snapshot(&mut hints, 2)),
            Err(TapeError::OwnershipLost { .. })
        ));
        assert_eq!(read(refresh.clone()).unwrap(), *b"abc");
        assert!(same_sg_snapshot(&first, &refresh));
        assert!(!same_sg_snapshot(&first, &snapshot(&mut hints, 2)));
    }
    #[test]
    fn expired_discovery_does_not_open_queued_alias_after_the_active_path_returns() {
        let (entered, started) = std::sync::mpsc::channel();
        let (resume, release) = std::sync::mpsc::channel();
        let (alias_entered, alias_started) = std::sync::mpsc::channel();
        let deadline = Instant::now() + Duration::from_secs(1);
        std::thread::scope(|scope| {
            let probe = scope.spawn(move || {
                let targets = vec![
                    ProbeTarget {
                        device_path: "/dev/sg100".into(),
                        cached_serial: Some("SLOW-ALIAS".into()),
                        serial_confirmed: true,
                        fc_target_port: Ok(None),
                        sg_identity: None,
                        open: Box::new(move || {
                            entered.send(()).unwrap();
                            release.recv_timeout(Duration::from_secs(5)).unwrap();
                            Err(TapeError::NotReady("注入慢设备".into()))
                        }),
                    },
                    ProbeTarget {
                        device_path: "/dev/sg101".into(),
                        cached_serial: Some("SLOW-ALIAS".into()),
                        serial_confirmed: true,
                        fc_target_port: Ok(None),
                        sg_identity: None,
                        open: Box::new(move || {
                            alias_entered.send(()).unwrap();
                            Err(TapeError::NotReady("注入别名设备".into()))
                        }),
                    },
                ];
                discover_with_budget(targets, &DiscoveryFilter::default(), None, Some(deadline))
            });
            started.recv_timeout(Duration::from_secs(3)).unwrap();
            let report = probe.join().unwrap();
            resume.send(()).unwrap();
            assert_eq!(report.unresolved_devices.len(), 2);
            assert_eq!(
                alias_started.recv_timeout(Duration::from_secs(2)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            );
        });
    }

    #[test]
    fn failed_probe_keeps_a_sysfs_only_hint_in_the_possible_alias_set() {
        let path = Path::new("/dev/sg42");
        let probe = |serial_confirmed| ProbeTarget {
            device_path: path.display().to_string(),
            cached_serial: Some("OTHER".into()),
            serial_confirmed,
            fc_target_port: Ok(None),
            sg_identity: Some(test_tape_identity(path)),
            open: Box::new(|| Err(TapeError::NotReady("模拟 VPD 探测失败".into()))),
        };
        let report = discover_targets(vec![probe(false)], &DiscoveryFilter::default(), None);
        let alias = &report.unresolved_devices[0];
        assert!(alias.may_match(&DynamicDeviceSpec::drive("TARGET")));
        assert!(!alias.may_match(&DynamicDeviceSpec::changer("CHANGER", None)));
        let report = discover_targets(vec![probe(true)], &DiscoveryFilter::default(), None);
        assert!(report.unresolved_devices.is_empty());
        let protected = DiscoveryFilter {
            managed_serials: BTreeSet::from(["OTHER".into()]),
        };
        let report = discover_targets(vec![probe(false)], &protected, None);
        assert!(report.unresolved_devices[0].may_match(&DynamicDeviceSpec::drive("TARGET")));
        assert_eq!(report.skipped_managed_serials, ["OTHER"]);
    }

    #[test]
    fn scoped_sg_restart_rechecks_stale_sysfs_and_rejects_a_hidden_alias() {
        let library = SimLibrary::with_serials("CH-RESTART", vec!["DRV-NEW".into()], 1, 1);
        let spec = DynamicDeviceSpec::drive("DRV-NEW");
        let stale = PathBuf::from("/dev/sg1");
        let alias = PathBuf::from("/dev/sg2");
        for paths in [vec![stale.clone()], vec![stale.clone(), alias]] {
            // A daemon restart discards its prior live hint; Linux still reports OLD on sg1.
            let mut before_restart = SgSerialHints::default();
            before_restart.remember(
                stale.clone(),
                test_tape_identity(&stale),
                Some("DRV-NEW".into()),
            );
            assert_eq!(
                before_restart.get(&stale, &test_tape_identity(&stale)),
                Some(Some("DRV-NEW".into()))
            );
            let mut hints = SgSerialHints::default();
            let unscoped = select_sg_probe_targets(
                paths.clone(),
                None,
                |path| {
                    let cached = if path == stale { "DRV-OLD" } else { "DRV-NEW" };
                    (Ok(test_tape_identity(path)), Some(cached.into()), false)
                },
                |_| {},
            )
            .unwrap();
            assert_eq!(unscoped[0].cached_serial.as_deref(), Some("DRV-OLD"));

            let snapshot = |hints: &mut SgSerialHints| {
                hints
                    .scoped_snapshot(
                        || None,
                        || Ok(paths.clone()),
                        |path| Ok(test_tape_identity(path)),
                    )
                    .unwrap()
            };
            let current = snapshot(&mut hints);
            let mut pending = Vec::new();
            let blocked = current.select_with_resolver(&spec, |paths| pending = paths);
            assert!(blocked.err().unwrap().to_string().contains("身份未确认"));
            assert_eq!(
                pending.iter().map(|(path, _)| path).collect::<Vec<_>>(),
                paths.iter().collect::<Vec<_>>()
            );
            for (path, identity) in pending {
                let serial = read_unit_serial(&library.drive_as(0, 1));
                hints.remember(path, identity, serial);
            }
            let mut targets = snapshot(&mut hints)
                .select_with_resolver(&spec, |_| {})
                .unwrap();
            for target in &mut targets {
                let drive = library.drive_as(0, 1);
                target.open = Box::new(move || Ok(Box::new(drive)));
            }
            let opened = open_targets(targets, &spec, None);
            if paths.len() == 2 {
                assert!(opened.err().unwrap().to_string().contains("2 条重复路径"));
            } else {
                assert_eq!(opened.unwrap()[0].serial, "DRV-NEW");
            }
        }
    }

    #[test]
    fn scoped_sg_open_withdraws_eligibility_only_when_its_scope_changes() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        for (new_path, initially_known, expected_error) in [
            (None, false, None),
            (Some(Some("DRIVE-B")), true, None),
            (Some(Some("DRIVE-A")), true, Some("2 条重复路径")),
            (Some(Some("DRIVE-B")), false, None),
            (Some(Some("DRIVE-A")), false, Some("2 条重复路径")),
            (Some(None), false, Some("身份未确认")),
        ] {
            let lib = SimLibrary::with_serials("CHANGER", vec!["DRIVE-A".into()], 1, 1);
            let mut hints = SgSerialHints::default();
            let path_a = PathBuf::from("/dev/sg1");
            hints.remember(
                path_a.clone(),
                test_tape_identity(&path_a),
                Some("DRIVE-A".into()),
            );
            let hints = Mutex::new(hints);
            let sequence = AtomicU64::new(1);
            let enter_open = Barrier::new(2);
            let event_handled = Barrier::new(2);
            let open_count = AtomicUsize::new(0);
            let spec = DynamicDeviceSpec::drive("DRIVE-A");
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    enter_open.wait();
                    if initially_known && let Some(Some(serial)) = new_path {
                        let path = PathBuf::from("/dev/sg2");
                        hints.lock().unwrap().remember(
                            path.clone(),
                            test_tape_identity(&path),
                            Some(serial.into()),
                        );
                    }
                    sequence.store(2, Ordering::Release);
                    event_handled.wait();
                });
                let result = open_with_scoped_sg_snapshot(
                    &spec,
                    None,
                    || {
                        hints.lock().unwrap().scoped_snapshot(
                            || {
                                Some(SgTopologyStamp {
                                    uevent_sequence: sequence.load(Ordering::Acquire),
                                    dev_identity: (1, 1),
                                    dev_mtime: (1, 0),
                                    dev_ctime: (1, 0),
                                })
                            },
                            || {
                                let mut paths = vec![PathBuf::from("/dev/sg1")];
                                if sequence.load(Ordering::Acquire) == 2 && new_path.is_some() {
                                    paths.push(PathBuf::from("/dev/sg2"));
                                }
                                Ok(paths)
                            },
                            |path| Ok(test_tape_identity(path)),
                        )
                    },
                    |paths| {
                        if let Some(Some(serial)) = new_path {
                            for (path, identity) in paths {
                                assert_eq!(path, Path::new("/dev/sg2"));
                                hints
                                    .lock()
                                    .unwrap()
                                    .remember(path, identity, Some(serial.into()));
                            }
                        }
                    },
                    |snapshot| {
                        let mut targets = snapshot.select_with_resolver(&spec, |_| {})?;
                        let open_before_event = open_count.fetch_add(1, Ordering::Relaxed) == 0;
                        for target in &mut targets {
                            let io = lib.drive_as(0, 1);
                            if open_before_event {
                                enter_open.wait();
                                event_handled.wait();
                            }
                            target.open = Box::new(move || Ok(Box::new(io)));
                        }
                        open_targets(targets, &spec, None)
                    },
                );
                if let Some(detail) = expected_error {
                    let error = result.err().expect("同范围的新增路径必须重新核验");
                    assert!(error.to_string().contains(detail), "{error}");
                } else {
                    assert_eq!(result.unwrap().0.len(), 1);
                    assert_eq!(open_count.load(Ordering::Relaxed), 1);
                }
            });
        }
    }

    #[test]
    fn sg_identity_result_arriving_after_the_wait_deadline_is_rejected() {
        let path = PathBuf::from("/dev/sg1");
        let hints = Mutex::new(SgSerialHints::default());
        let spec = DynamicDeviceSpec::drive("DRIVE-A");
        let deadline = Instant::now() + Duration::from_millis(25);
        let result = resolve_scoped_snapshot(
            &spec,
            &mut Some(deadline),
            || {
                hints
                    .lock()
                    .unwrap()
                    .scoped_snapshot(
                        || None,
                        || Ok(vec![path.clone()]),
                        |path| Ok(test_tape_identity(path)),
                    )
                    .map(|snapshot| (snapshot, 0))
            },
            |paths| {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                for (path, identity) in paths {
                    hints
                        .lock()
                        .unwrap()
                        .remember(path, identity, Some("DRIVE-B".into()));
                }
            },
        );
        assert!(result.err().unwrap().to_string().contains("身份未确认"));
    }

    #[test]
    fn scoped_sg_snapshot_coalesces_workers_and_refreshes_on_hotplug() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for drives in [1, 16, 64] {
            let mut state = SgSerialHints::default();
            for i in 0..drives {
                let path = PathBuf::from(format!("/dev/sg{i}"));
                state.remember(
                    path.clone(),
                    test_tape_identity(&path),
                    Some(format!("sg{i}")),
                );
            }
            let state = Mutex::new(state);
            let enumerations = AtomicUsize::new(0);
            let captures = AtomicUsize::new(0);
            let snapshot = |sequence, devices| {
                state
                    .lock()
                    .unwrap()
                    .scoped_snapshot(
                        || {
                            Some(SgTopologyStamp {
                                uevent_sequence: sequence,
                                dev_identity: (1, 1),
                                dev_mtime: (devices, 0),
                                dev_ctime: (devices, 0),
                            })
                        },
                        || {
                            enumerations.fetch_add(1, Ordering::Relaxed);
                            Ok((0..devices)
                                .map(|i| PathBuf::from(format!("/dev/sg{i}")))
                                .collect())
                        },
                        |path| {
                            captures.fetch_add(1, Ordering::Relaxed);
                            Ok(test_tape_identity(path))
                        },
                    )
                    .unwrap()
            };
            std::thread::scope(|scope| {
                for i in 0..drives {
                    let snapshot = &snapshot;
                    scope.spawn(move || {
                        let paths = snapshot(5, drives)
                            .select(&DynamicDeviceSpec::drive(format!("sg{i}")))
                            .unwrap();
                        assert_eq!(paths.len(), 1);
                    });
                }
            });
            assert_eq!(enumerations.load(Ordering::Relaxed), 1);
            assert_eq!(captures.load(Ordering::Relaxed), drives as usize);

            let first = DynamicDeviceSpec::drive("sg0");
            // Hot-add a second path to the first drive, not a new drive.
            let alias = PathBuf::from(format!("/dev/sg{drives}"));
            state.lock().unwrap().remember(
                alias.clone(),
                test_tape_identity(&alias),
                Some("sg0".into()),
            );
            // udev can expose the new node after the kernel sequence was observed.
            assert_eq!(snapshot(5, drives + 1).select(&first).unwrap().len(), 2);
            assert_eq!(enumerations.load(Ordering::Relaxed), 2);
            assert_eq!(snapshot(6, drives).select(&first).unwrap().len(), 1);
            assert_eq!(enumerations.load(Ordering::Relaxed), 3);
        }
    }

    #[test]
    fn cached_duplicate_path_survives_standard_and_vpd_inquiry_failures() {
        struct FailingInquiry {
            inner: Box<dyn ScsiTransport + Send>,
            fail_vpd: bool,
        }

        impl ScsiTransport for FailingInquiry {
            fn identity(&self) -> &str {
                self.inner.identity()
            }

            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("身份核验失败的路径不得执行设备操作");
            }

            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("身份核验失败的路径不得执行设备写操作");
            }

            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> Result<ScsiResult> {
                assert_eq!(cdb[0], crate::scsi::cdb::opcode::INQUIRY);
                if self.fail_vpd && cdb[1] & 1 == 0 {
                    return self.inner.execute_read(cdb, data, timeout);
                }
                Err(TapeError::NotReady("注入 INQUIRY 失败".into()))
            }
        }

        for fail_vpd in [false, true] {
            let topo = SimTopology::new();
            let lib = SimLibrary::with_serials("CH-FAIL", vec!["DR-FAIL".into()], 2, 1);
            topo.attach_drive(1, "/dev/sg1", &lib, 0, 1, None);
            topo.attach_custom(1, "/dev/sg2", Some("DR-FAIL".into()), None, move || {
                Ok(Box::new(FailingInquiry {
                    inner: Box::new(lib.drive_as(0, 1)),
                    fail_vpd,
                }))
            });
            let report = topo
                .discovery_for(1)
                .discover(&DiscoveryFilter::default())
                .unwrap();
            assert_eq!(report.drives.len(), 1);
            let drive = &report.drives[0];
            assert_eq!(drive.paths.len(), 2);
            assert!(drive.multipath_ambiguous);
            assert!(
                drive
                    .pr
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("/dev/sg2"))
            );
            let error = topo
                .provider_factory_for(1)
                .open_scoped(&DynamicDeviceSpec::drive("DR-FAIL"));
            assert!(
                error
                    .err()
                    .is_some_and(|error| error.to_string().contains("/dev/sg2"))
            );
        }
    }

    #[test]
    fn discovery_holds_shared_lock_through_pr_and_dvcid() {
        struct LockCheckingTransport {
            inner: Box<dyn ScsiTransport + Send>,
            directory: PathBuf,
        }
        impl ScsiTransport for LockCheckingTransport {
            fn identity(&self) -> &str {
                self.inner.identity()
            }
            fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.inner.execute_no_data(cdb, timeout)
            }
            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> Result<ScsiResult> {
                use crate::scsi::cdb::opcode;
                if matches!(
                    cdb[0],
                    opcode::PERSISTENT_RESERVE_IN | opcode::READ_ELEMENT_STATUS
                ) {
                    assert!(matches!(
                        lock_local_device(
                            &self.directory,
                            "LOCK-CHECK",
                            nix::fcntl::FlockArg::LockExclusiveNonblock
                        ),
                        Err(TapeError::Nix(nix::errno::Errno::EWOULDBLOCK)),
                    ));
                }
                self.inner.execute_read(cdb, data, timeout)
            }
            fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.inner.execute_write(cdb, data, timeout)
            }
        }
        let dir = std::env::temp_dir().join(format!("tape-probe-lock-{}", uuid::Uuid::new_v4()));
        let lib = SimLibrary::with_serials("LOCK-CHECK", vec!["LOCK-DRIVE".into()], 2, 1);
        lib.enable_changer_pr();
        let path = dir.clone();
        let report = discover_targets(
            vec![ProbeTarget {
                device_path: "/dev/sg9".into(),
                cached_serial: None,
                serial_confirmed: true,
                fc_target_port: Ok(None),
                sg_identity: None,
                open: Box::new(move || {
                    Ok(Box::new(LockCheckingTransport {
                        inner: Box::new(lib.changer_as(1)),
                        directory: path,
                    }))
                }),
            }],
            &DiscoveryFilter::default(),
            Some(&dir),
        );
        assert_eq!(report.changers[0].dvcid_drive_serials, ["LOCK-DRIVE"]);
        assert!(
            lock_local_device(
                &dir,
                "LOCK-CHECK",
                nix::fcntl::FlockArg::LockExclusiveNonblock
            )
            .is_ok()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn skips_confirmed_managed_paths_and_limits_probes_on_locked_devices() {
        let managed_lib =
            SimLibrary::with_serials("MGD-CHGR-001", vec!["MGD-DRV-001".into()], 2, 1);
        let locked_lib = SimLibrary::with_serials("LCK-CHGR-001", vec!["LCK-DRV-001".into()], 2, 1);
        let free_lib = SimLibrary::with_serials("FREE-CHGR-001", vec!["FREE-DRV-001".into()], 2, 1);

        let lock_dir =
            std::env::temp_dir().join(format!("discovery-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&lock_dir).unwrap();
        let lock_file_for = |serial: &str| {
            let path = lock_dir.join(format!(
                "ltfsd-{:x}.lock",
                Sha256::digest(serial.as_bytes())
            ));
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap()
        };
        let _lock_chgr = lock_file_for("LCK-CHGR-001");
        let _lock_drv = lock_file_for("LCK-DRV-001");

        let topo = SimTopology::new();
        topo.attach_changer(1, "/dev/sg1", &managed_lib, 1, None);
        topo.attach_custom_with_sysfs_serial(1, "/dev/sg2", "MGD-DRV-001".into(), None, {
            let managed_lib = managed_lib.clone();
            move || Ok(Box::new(managed_lib.drive_as(0, 1)))
        });
        topo.attach_changer(1, "/dev/sg3", &locked_lib, 1, None);
        topo.attach_drive(1, "/dev/sg4", &locked_lib, 0, 1, None);
        topo.attach_changer(1, "/dev/sg5", &free_lib, 1, None);
        topo.attach_drive(1, "/dev/sg6", &free_lib, 0, 1, None);

        let filter = DiscoveryFilter::with_managed(["MGD-CHGR-001", "MGD-DRV-001"]);
        let report = topo
            .discovery_for(1)
            .with_lock_dir(&lock_dir)
            .discover(&filter)
            .expect("discovery should succeed");

        assert_eq!(report.changers.len(), 2);
        let locked = report
            .changers
            .iter()
            .find(|c| c.serial == "LCK-CHGR-001")
            .unwrap();
        assert!(locked.dvcid_drive_serials.is_empty());
        assert!(locked.dvcid_error.is_some());
        assert!(locked.pr.error.is_some());
        assert!(!locked.pr.pr_occupied);

        assert_eq!(report.drives.len(), 2);
        let locked = report
            .drives
            .iter()
            .find(|d| d.serial == "LCK-DRV-001")
            .unwrap();
        assert!(locked.pr.error.is_some());
        assert!(!locked.pr.pr_occupied);
        assert!(report.unresolved_devices.is_empty());
        assert_eq!(
            report.skipped_managed_serials,
            ["MGD-CHGR-001", "MGD-DRV-001"]
        );

        let commands = topo.command_log();
        assert!(commands.iter().any(|(_, path, _)| path == "/dev/sg2"));
        for (_, path, opcode) in commands {
            match path.as_str() {
                "/dev/sg1" => panic!("已核验的本集群受管设备不应被重新探测"),
                "/dev/sg2" => assert_eq!(opcode, opcode::INQUIRY),
                "/dev/sg3" | "/dev/sg4" => {
                    assert!(matches!(
                        opcode,
                        opcode::INQUIRY | opcode::PERSISTENT_RESERVE_IN
                    ));
                }
                _ => {}
            }
        }

        let _ = std::fs::remove_dir_all(&lock_dir);
    }

    #[test]
    fn dynamic_provider_factory_enforces_fc_multipath_uniqueness_and_multinode_visibility() {
        let lib = SimLibrary::with_serials(
            "DYN-CHGR-001",
            vec!["DYN-DRV-001".into(), "DYN-DRV-002".into()],
            4,
            1,
        );
        lib.enable_changer_pr();

        let topo = SimTopology::new();
        // 节点 1 看到双路径 FC 机械手 + 驱动器 0
        topo.attach_changer(1, "/dev/sg1", &lib, 1, Some("5000E1117018605D"));
        topo.attach_changer(1, "/dev/sg2", &lib, 1, Some("0x5000e11170186070"));
        topo.attach_drive(1, "/dev/sg3", &lib, 0, 1, Some("0x5000e11170186099"));
        // 节点 2 只看到驱动器 1（部分节点可见的异构布线）
        topo.attach_drive(2, "/dev/sg4", &lib, 1, 2, None);
        // 节点 3 存在同一 WWPN 下的重复路径（歧义）
        topo.attach_changer(3, "/dev/sg5", &lib, 3, Some("0x5000e1117018605d"));
        topo.attach_changer(3, "/dev/sg6", &lib, 3, Some("0x5000e1117018605d"));

        let f1 = topo.provider_factory_for(1);
        let f2 = topo.provider_factory_for(2);
        let f3 = topo.provider_factory_for(3);

        // FC 换带器缺少 changer_target_port 必须拒绝
        let missing_port = DynamicDeviceSpec::changer("DYN-CHGR-001", None);
        assert!(f1.open_scoped(&missing_port).is_err());

        // 指定错误 FC 目标端口必须拒绝
        let wrong_port =
            DynamicDeviceSpec::changer("DYN-CHGR-001", Some("0xffffffffffffffff".into()));
        assert!(f1.open_scoped(&wrong_port).is_err());

        // 指定合法 FC 目标端口（大小写自动规范化）可准确绑定唯一机械手
        let valid_changer =
            DynamicDeviceSpec::changer("DYN-CHGR-001", Some("5000E1117018605D".into()));
        let chgr_dev = f1
            .open_scoped(&valid_changer)
            .expect("valid FC port should bind changer");
        assert_eq!(
            read_unit_serial(chgr_dev.as_ref()).as_deref(),
            Some("DYN-CHGR-001")
        );

        // 同一 WWPN 出现重复路径时拒绝歧义
        assert!(f3.open_scoped(&valid_changer).is_err());

        // 节点 2 可打开其可见驱动器，但无法打开仅节点 1 可见的驱动器
        let drv1_dev = f2
            .open_scoped(&DynamicDeviceSpec::drive("DYN-DRV-002"))
            .expect("node 2 sees DYN-DRV-002");
        assert_eq!(
            read_unit_serial(drv1_dev.as_ref()).as_deref(),
            Some("DYN-DRV-002")
        );
        assert!(
            f2.open_scoped(&DynamicDeviceSpec::drive("DYN-DRV-001"))
                .is_err()
        );

        // 生产工厂校验非法 WWPN 立即拒绝
        let sg_factory = SgDeviceProviderFactory::new();
        assert!(
            sg_factory
                .build_provider(&DynamicDeviceSpec::changer(
                    "ANY-CHGR",
                    Some("invalid-wwpn".into())
                ))
                .is_err()
        );
    }

    #[test]
    fn preserves_dvcid_and_open_errors_without_aborting_discovery() {
        use crate::scsi::sense::SenseInfo;

        struct TruncatedChanger;
        impl ScsiTransport for TruncatedChanger {
            fn identity(&self) -> &str {
                "trunc-chgr"
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_read(&self, cdb: &[u8], out: &mut [u8], _: u32) -> Result<ScsiResult> {
                match cdb[0] {
                    opcode::INQUIRY if cdb[1] & 0x01 == 0 => {
                        out.fill(0);
                        out[0] = PERIPHERAL_TYPE_CHANGER;
                        out[4] = 91;
                        out[8..16].copy_from_slice(b"IBM     ");
                        out[16..32].copy_from_slice(b"3573-TL         ");
                        out[32..36].copy_from_slice(b"0001");
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 96,
                            duration_ms: 0,
                        })
                    }
                    opcode::INQUIRY => {
                        out.fill(0);
                        out[0] = PERIPHERAL_TYPE_CHANGER;
                        out[1] = 0x80;
                        let s = b"TRUNC-CHGR-01";
                        out[2..4].copy_from_slice(&(s.len() as u16).to_be_bytes());
                        out[4..4 + s.len()].copy_from_slice(s);
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 4 + s.len(),
                            duration_ms: 0,
                        })
                    }
                    opcode::PERSISTENT_RESERVE_IN => Err(TapeError::ScsiCommand {
                        status: 0x02,
                        sense_key: 0x05,
                        asc: 0x20,
                        ascq: 0x00,
                        sense: None,
                    }),
                    opcode::MODE_SENSE_10 => Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 8, // 截断的 mode sense 0x1D 响应
                        duration_ms: 0,
                    }),
                    other => panic!("unexpected opcode 0x{other:02x}"),
                }
            }
        }

        let topo = SimTopology::new();
        topo.attach_custom(1, "/dev/sg0", None, None, || {
            Err(TapeError::NotReady("EBUSY".into()))
        });
        topo.attach_custom(1, "/dev/sg1", Some("TRUNC-CHGR-01".into()), None, || {
            Ok(Box::new(TruncatedChanger))
        });

        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .expect("discovery should degrade gracefully");
        assert!(report.warnings.iter().any(|w| w.contains("/dev/sg0")));
        assert_eq!(report.changers.len(), 1);
        assert_eq!(report.changers[0].serial, "TRUNC-CHGR-01");
        assert!(report.changers[0].dvcid_drive_serials.is_empty());
        assert!(report.changers[0].dvcid_error.is_some());
    }

    #[test]
    fn rejects_incomplete_and_duplicate_dvcid_identities() {
        let incomplete_lib =
            SimLibrary::with_serials("CH-DVCID-INC", vec!["DRV-OK-01".into(), "".into()], 4, 1);
        incomplete_lib.enable_changer_pr();

        let duplicate_lib = SimLibrary::with_serials(
            "CH-DVCID-DUP",
            vec!["DRV-SAME".into(), "DRV-SAME".into()],
            4,
            1,
        );
        duplicate_lib.enable_changer_pr();

        let topo = SimTopology::new();
        topo.attach_changer(1, "/dev/sg1", &incomplete_lib, 1, None);
        topo.attach_changer(1, "/dev/sg2", &duplicate_lib, 1, None);

        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .expect("discovery should succeed");

        let inc = report
            .changers
            .iter()
            .find(|c| c.serial == "CH-DVCID-INC")
            .unwrap();
        assert!(
            inc.dvcid_drive_serials.is_empty(),
            "缺失 DTE DVCID 时不得返回部分驱动器列表"
        );
        let inc_err = inc.dvcid_error.as_deref().expect("应记录 DVCID 不完整错误");
        assert!(inc_err.contains("DTE"), "{inc_err}");

        let dup = report
            .changers
            .iter()
            .find(|c| c.serial == "CH-DVCID-DUP")
            .unwrap();
        assert!(
            dup.dvcid_drive_serials.is_empty(),
            "重复 DTE 序列号时不得静默去重"
        );
        assert!(dup.paths[0].duplicate_dvcid.contains("DRV-SAME"));
        let dup_err = dup.dvcid_error.as_deref().expect("应记录重复 DVCID 错误");
        assert!(dup_err.contains("DRV-SAME"), "{dup_err}");
    }

    #[test]
    fn rejects_duplicate_drive_paths_regardless_of_sg_order_and_enforces_peripheral_type() {
        let lib = SimLibrary::with_serials("SHARED-SER-01", vec!["DRV-DUP-01".into()], 2, 1);
        lib.enable_changer_pr();

        // (a) 同一驱动器序列号在单节点出现两条 /dev/sg* 路径，正序与倒序均必须拒绝绑定
        for paths in [("/dev/sg1", "/dev/sg2"), ("/dev/sg9", "/dev/sg3")] {
            let topo = SimTopology::new();
            topo.attach_drive(1, paths.0, &lib, 0, 1, None);
            topo.attach_drive(1, paths.1, &lib, 0, 1, None);

            let report = topo
                .discovery_for(1)
                .discover(&DiscoveryFilter::default())
                .expect("discovery should succeed");
            assert_eq!(report.drives.len(), 1);
            assert_eq!(report.drives[0].paths.len(), 2);
            assert!(
                report.drives[0].multipath_ambiguous,
                "重复驱动器路径必须标记 multipath_ambiguous"
            );

            let err = topo
                .provider_factory_for(1)
                .open_scoped(&DynamicDeviceSpec::drive("DRV-DUP-01"))
                .err()
                .expect("重复驱动器路径禁止静默选取首个 sg 节点");
            assert!(err.to_string().contains("重复路径"), "{err}");
        }

        // (b) 同一序列号但外设类型不匹配（请求驱动器但 LUN 是换带器 0x08，或反之）必须拒绝
        let topo = SimTopology::new();
        topo.attach_changer(1, "/dev/sg10", &lib, 1, None);
        topo.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);

        let factory = topo.provider_factory_for(1);
        // 换带器序列号 SHARED-SER-01 不能作为驱动器打开
        assert!(
            factory
                .open_scoped(&DynamicDeviceSpec::drive("SHARED-SER-01"))
                .is_err(),
            "peripheral_type=0x08 的换带器不得被当作驱动器绑定"
        );
        // 驱动器序列号 DRV-DUP-01 不能作为换带器打开
        assert!(
            factory
                .open_scoped(&DynamicDeviceSpec::changer("DRV-DUP-01", None))
                .is_err(),
            "peripheral_type=0x01 的驱动器不得被当作换带器绑定"
        );
    }

    #[test]
    fn discovery_and_runtime_reject_truncated_live_serial_matching_expected_prefix() {
        struct TruncatedSerial(Box<dyn ScsiTransport + Send>);
        impl ScsiTransport for TruncatedSerial {
            fn identity(&self) -> &str {
                self.0.identity()
            }

            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("无效 VPD 身份的路径不能执行设备命令");
            }

            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("无效 VPD 身份的路径不能执行写设备命令");
            }

            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> Result<ScsiResult> {
                assert_eq!(cdb[0], crate::scsi::cdb::opcode::INQUIRY);
                let mut result = self.0.execute_read(cdb, data, timeout)?;
                if cdb[1] & 1 != 0 {
                    assert_eq!(cdb[2], 0x80);
                    result.transferred -= 1;
                }
                Ok(result)
            }
        }

        let library = SimLibrary::with_serials("CH-TRUNC", vec!["DRV-ALIAS0".into()], 2, 1);
        let targets = || {
            let library = library.clone();
            vec![ProbeTarget {
                device_path: "/dev/sg9".into(),
                cached_serial: None,
                serial_confirmed: true,
                fc_target_port: Ok(None),
                sg_identity: None,
                open: Box::new(move || {
                    Ok(Box::new(TruncatedSerial(Box::new(library.drive_as(0, 1)))))
                }),
            }]
        };
        assert!(
            discover_targets(targets(), &DiscoveryFilter::default(), None)
                .drives
                .is_empty()
        );
        assert!(open_targets(targets(), &DynamicDeviceSpec::drive("DRV-ALIAS"), None).is_err());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn offline_live_vpd_requires_an_explicit_uncached_path() {
        let library = SimLibrary::with_serials("CH-OFFLINE", vec!["DRV-OFFLINE".into()], 1, 1);
        let targets = || {
            vec![
                ProbeTarget {
                    device_path: "/dev/sg19".into(),
                    cached_serial: None,
                    serial_confirmed: true,
                    fc_target_port: Ok(None),
                    sg_identity: Some(SgPathIdentity {
                        device: "/sys/mock/1:0:0:1".into(),
                        sysfs_inode: 10,
                        peripheral_type: Some(PERIPHERAL_TYPE_TAPE),
                        wwpn: Ok(None),
                    }),
                    open: Box::new({
                        let library = library.clone();
                        move || Ok(Box::new(library.drive_as(0, 1)))
                    }),
                },
                ProbeTarget {
                    device_path: "/dev/sg20".into(),
                    cached_serial: None,
                    serial_confirmed: true,
                    fc_target_port: Ok(None),
                    sg_identity: Some(SgPathIdentity {
                        device: "/sys/mock/1:0:0:2".into(),
                        sysfs_inode: 11,
                        peripheral_type: Some(PERIPHERAL_TYPE_CHANGER),
                        wwpn: Ok(None),
                    }),
                    open: Box::new(|| panic!("无关候选不可探测")),
                },
            ]
        };
        let discovery =
            discover_targets(vec![targets().remove(0)], &DiscoveryFilter::default(), None);
        assert_eq!(discovery.drives[0].serial, "DRV-OFFLINE");
        let spec = DynamicDeviceSpec::drive("DRV-OFFLINE");
        assert!(open_offline_targets(targets(), &spec, &[], &[]).is_err());
        assert_eq!(
            open_offline_targets(targets(), &spec, &["/dev/sg19".into()], &[]).unwrap()[0].serial,
            "DRV-OFFLINE"
        );
        assert!(open_offline_targets(targets(), &spec, &["/dev/sg21".into()], &[]).is_err());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn offline_rejects_substituted_model() {
        for explicit in [false, true] {
            for wrong in [false, true] {
                let lib = SimLibrary::with_serials("CH", vec!["D".into()], 1, 1);
                let path = PathBuf::from("/dev/sg18");
                let changer = lib.clone();
                let target = ProbeTarget {
                    device_path: path.display().to_string(),
                    cached_serial: Some("D".into()),
                    serial_confirmed: true,
                    fc_target_port: Ok(None),
                    sg_identity: Some(test_tape_identity(&path)),
                    open: Box::new(move || Ok(Box::new(lib.drive_as(0, 1)))),
                };
                let registration = crate::managed_catalog::ManagedPhysicalLibrary {
                    device_models: BTreeMap::from([
                        (
                            "D".to_owned(),
                            if wrong {
                                ("IBM".to_owned(), "ULT3580-TD8".to_owned())
                            } else {
                                ("SIM".into(), "TAPE-RS DRIVE".into())
                            },
                        ),
                        ("CH".into(), ("SIM".into(), "TAPE-RS CHANGER".into())),
                    ]),
                    changer_serial: "CH".into(),
                    drive_serials: vec!["D".into()],
                    namespace: uuid::Uuid::new_v4(),
                    name: None,
                    changer_target_port: None,
                    created_at_millis: 1,
                };
                let spec = crate::daemon::executor::OfflineSgProvider::from_registration(
                    &registration,
                    vec![],
                )
                .unwrap()
                .spec;
                let mut identity = test_tape_identity(Path::new("/dev/sg17"));
                identity.peripheral_type = Some(PERIPHERAL_TYPE_CHANGER);
                let robot = ProbeTarget {
                    device_path: "/dev/sg17".into(),
                    cached_serial: Some("CH".into()),
                    serial_confirmed: true,
                    fc_target_port: Ok(None),
                    sg_identity: Some(identity),
                    open: Box::new(move || Ok(Box::new(changer.changer_as(1)))),
                };
                let candidates = if explicit { vec![path] } else { vec![] };
                let result = open_offline_targets(vec![robot, target], &spec, &candidates, &[]);
                assert_eq!(
                    result.is_err(),
                    wrong,
                    "explicit={explicit} {:?}",
                    result.err()
                );
            }
        }
    }

    #[test]
    #[cfg(feature = "fdb")]
    fn offline_requested_path_with_stale_serial_cannot_hide_a_duplicate() {
        let library = SimLibrary::with_serials("CH-OFFLINE", vec!["DRV-OFFLINE".into()], 1, 1);
        let targets = |confirmed| {
            [("/dev/sg18", "DRV-OFFLINE"), ("/dev/sg19", "DRV-OLD")]
                .into_iter()
                .map(|(path, cached)| {
                    let drive = library.drive_as(0, 1);
                    ProbeTarget {
                        device_path: path.into(),
                        cached_serial: Some(cached.into()),
                        serial_confirmed: confirmed,
                        fc_target_port: Ok(None),
                        sg_identity: Some(test_tape_identity(Path::new(path))),
                        open: Box::new(move || Ok(Box::new(drive))),
                    }
                })
                .collect()
        };
        let spec = DynamicDeviceSpec::drive("DRV-OFFLINE");
        assert_eq!(
            open_offline_targets(targets(true), &spec, &[], &[])
                .unwrap()
                .len(),
            1
        );
        let unresolved = open_offline_targets(targets(false), &spec, &[], &[])
            .err()
            .unwrap();
        assert!(unresolved.to_string().contains("/dev/sg19"));
        let error = open_offline_targets(targets(false), &spec, &["/dev/sg19".into()], &[])
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("/dev/sg19") && error.contains("DRV-OLD") && error.contains("不一致"),
            "{error}"
        );
        let mut mixed = targets(false);
        mixed[1].cached_serial = Some("CH-OFFLINE".into());
        let alternate = Some("5000000000000002".to_owned());
        mixed[1].fc_target_port = Ok(alternate.clone());
        mixed[1].sg_identity.as_mut().unwrap().wwpn = Ok(alternate);
        let spec = DynamicDeviceSpec {
            registered_models: Default::default(),
            expected_model: None,
            changer_serial: Some("CH-OFFLINE".into()),
            changer_target_port: Some("5000000000000001".into()),
            drive_serials: vec!["DRV-OFFLINE".into()],
        };
        let error = open_offline_targets(mixed, &spec, &[], &[])
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("/dev/sg19") && error.contains("不一致"),
            "{error}"
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn offline_identity_exclusion_accepts_only_a_proven_foreign_device() {
        let library =
            SimLibrary::with_serials("CH-TEST", vec!["DRIVE-A".into(), "DRIVE-B".into()], 1, 1);
        let spec = DynamicDeviceSpec::drive("DRIVE-A");
        let extra = PathBuf::from("/dev/sg20");
        let targets = |foreign| {
            [
                ("/dev/sg19", Some("DRIVE-A"), 0),
                ("/dev/sg20", None, usize::from(foreign)),
            ]
            .into_iter()
            .map(|(path, serial, index)| {
                let drive = library.drive_as(index, 1);
                ProbeTarget {
                    device_path: path.into(),
                    cached_serial: serial.map(str::to_owned),
                    serial_confirmed: serial.is_some(),
                    fc_target_port: Ok(None),
                    sg_identity: Some(test_tape_identity(Path::new(path))),
                    open: Box::new(move || Ok(Box::new(drive))),
                }
            })
            .collect()
        };
        assert!(open_offline_targets(targets(true), &spec, &[], &[]).is_err());
        assert!(
            open_offline_targets(targets(true), &spec, std::slice::from_ref(&extra), &[]).is_err()
        );
        let found =
            open_offline_targets(targets(true), &spec, &[], std::slice::from_ref(&extra)).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].serial, "DRIVE-A");
        let alias = open_offline_targets(targets(false), &spec, &[], std::slice::from_ref(&extra))
            .err()
            .unwrap();
        assert!(alias.to_string().contains("实际属于原设备范围"));
    }

    #[test]
    fn runtime_falls_back_to_live_vpd_when_sysfs_cache_missing_and_propagates_fc_port_errors() {
        let lib = SimLibrary::with_serials("CH-NOCACHE-01", vec!["DRV-NOCACHE-01".into()], 2, 1);
        lib.enable_changer_pr();

        // 模拟生产路径：sysfs vpd_pg80 缓存缺失（cached_serial = None），但实时 VPD 0x80 INQUIRY 成功
        let lib_ch = lib.clone();
        let lib_dr = lib.clone();
        let discovery_targets = vec![
            ProbeTarget {
                device_path: "/dev/sg1".into(),
                cached_serial: None,
                serial_confirmed: true,
                fc_target_port: Ok(None),
                sg_identity: None,
                open: Box::new(move || Ok(Box::new(lib_ch.changer_as(1)))),
            },
            ProbeTarget {
                device_path: "/dev/sg2".into(),
                cached_serial: None,
                serial_confirmed: true,
                fc_target_port: Ok(None),
                sg_identity: None,
                open: Box::new(move || Ok(Box::new(lib_dr.drive_as(0, 1)))),
            },
        ];
        let report = discover_targets(discovery_targets, &DiscoveryFilter::default(), None);
        assert_eq!(report.changers.len(), 1);
        assert_eq!(report.changers[0].serial, "CH-NOCACHE-01");
        assert_eq!(report.drives.len(), 1);
        assert_eq!(report.drives[0].serial, "DRV-NOCACHE-01");

        let lib_ch = lib.clone();
        let lib_dr = lib.clone();
        let runtime_targets = vec![
            ProbeTarget {
                device_path: "/dev/sg1".into(),
                cached_serial: None,
                serial_confirmed: true,
                fc_target_port: Ok(None),
                sg_identity: None,
                open: Box::new(move || Ok(Box::new(lib_ch.changer_as(1)))),
            },
            ProbeTarget {
                device_path: "/dev/sg2".into(),
                cached_serial: None,
                serial_confirmed: true,
                fc_target_port: Ok(None),
                sg_identity: None,
                open: Box::new(move || Ok(Box::new(lib_dr.drive_as(0, 1)))),
            },
        ];
        let opened = open_targets(
            runtime_targets,
            &DynamicDeviceSpec::library("CH-NOCACHE-01", None, vec!["DRV-NOCACHE-01".into()]),
            None,
        )
        .expect("sysfs vpd_pg80 缺失时运行时须回退到实时 VPD 0x80 并成功绑定");
        assert_eq!(opened.len(), 2);

        // FC 目标端口读取错误在发现与运行时均须区别于非 FC 设备，不得降级为 None
        let lib_err1 = lib.clone();
        let err_discovery = discover_targets(
            vec![ProbeTarget {
                device_path: "/dev/sg3".into(),
                cached_serial: Some("CH-NOCACHE-01".into()),
                serial_confirmed: true,
                fc_target_port: Err(TapeError::NotReady("port_name 读取失败".into())),
                sg_identity: None,
                open: Box::new(move || Ok(Box::new(lib_err1.changer_as(1)))),
            }],
            &DiscoveryFilter::default(),
            None,
        );
        assert_eq!(err_discovery.changers.len(), 1);
        assert!(err_discovery.changers[0].paths[0].fc_target_port.is_none());
        assert!(
            err_discovery.changers[0].paths[0]
                .fc_target_port_error
                .is_some(),
            "发现阶段不得将 FC 端口读取错误静默降级为非 FC 设备"
        );

        let lib_err2 = lib.clone();
        let runtime_err = open_targets(
            vec![ProbeTarget {
                device_path: "/dev/sg3".into(),
                cached_serial: Some("CH-NOCACHE-01".into()),
                serial_confirmed: true,
                fc_target_port: Err(TapeError::NotReady("port_name 读取失败".into())),
                sg_identity: None,
                open: Box::new(move || Ok(Box::new(lib_err2.changer_as(1)))),
            }],
            &DynamicDeviceSpec::changer("CH-NOCACHE-01", None),
            None,
        )
        .err()
        .expect("运行时遇 FC 端口读取错误必须拒绝绑定");
        assert!(
            runtime_err.to_string().contains("FC 目标端口"),
            "{runtime_err}"
        );
    }

    #[test]
    fn probes_and_preserves_per_wwpn_dvcid_without_short_circuiting() {
        use crate::scsi::sense::SenseInfo;

        struct FailingDvcidChanger {
            serial: &'static str,
        }
        impl ScsiTransport for FailingDvcidChanger {
            fn identity(&self) -> &str {
                self.serial
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_read(&self, cdb: &[u8], out: &mut [u8], _: u32) -> Result<ScsiResult> {
                match cdb[0] {
                    opcode::INQUIRY if cdb[1] & 0x01 == 0 => {
                        out.fill(0);
                        out[0] = PERIPHERAL_TYPE_CHANGER;
                        out[4] = 91;
                        out[8..16].copy_from_slice(b"IBM     ");
                        out[16..32].copy_from_slice(b"3573-TL         ");
                        out[32..36].copy_from_slice(b"0001");
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 96,
                            duration_ms: 0,
                        })
                    }
                    opcode::INQUIRY => {
                        out.fill(0);
                        out[0] = PERIPHERAL_TYPE_CHANGER;
                        out[1] = 0x80;
                        let s = self.serial.as_bytes();
                        out[2..4].copy_from_slice(&(s.len() as u16).to_be_bytes());
                        out[4..4 + s.len()].copy_from_slice(s);
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 4 + s.len(),
                            duration_ms: 0,
                        })
                    }
                    opcode::PERSISTENT_RESERVE_IN => {
                        out.fill(0);
                        Ok(ScsiResult {
                            status: 0,
                            sense: SenseInfo::from_bytes(&[]),
                            transferred: 8,
                            duration_ms: 0,
                        })
                    }
                    opcode::MODE_SENSE_10 => Err(TapeError::ScsiCommand {
                        status: 0x02,
                        sense_key: 0x02,
                        asc: 0x04,
                        ascq: 0x01,
                        sense: None,
                    }),
                    other => panic!("unexpected opcode 0x{other:02x}"),
                }
            }
        }

        let lib = SimLibrary::with_serials("CH-DUAL-WWPN", vec!["DRV-WWPN-01".into()], 2, 1);
        lib.enable_changer_pr();

        let topo = SimTopology::new();
        // WWPN A 成功返回 DVCID，WWPN B 读取 DVCID 失败
        topo.attach_changer(1, "/dev/sg1", &lib, 1, Some("0x5000e1117018600a"));
        topo.attach_custom(
            1,
            "/dev/sg2",
            Some("CH-DUAL-WWPN".into()),
            Some("0x5000e1117018600b"),
            || {
                Ok(Box::new(FailingDvcidChanger {
                    serial: "CH-DUAL-WWPN",
                }))
            },
        );

        let report = topo
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .expect("discovery should succeed");
        assert_eq!(report.changers.len(), 1);
        let ch = &report.changers[0];
        assert_eq!(ch.paths.len(), 2);

        let path_a = ch
            .paths
            .iter()
            .find(|p| p.fc_target_port.as_deref() == Some("0x5000e1117018600a"))
            .unwrap();
        assert_eq!(
            path_a.dvcid_drive_serials.as_deref(),
            Some(&["DRV-WWPN-01".to_string()][..])
        );
        assert!(path_a.dvcid_error.is_none());

        let path_b = ch
            .paths
            .iter()
            .find(|p| p.fc_target_port.as_deref() == Some("0x5000e1117018600b"))
            .unwrap();
        assert!(path_b.dvcid_drive_serials.is_none());
        assert!(
            path_b.dvcid_error.is_some(),
            "WWPN B 不得跳过 DVCID 探测或继承 WWPN A 的结果"
        );
    }
}
