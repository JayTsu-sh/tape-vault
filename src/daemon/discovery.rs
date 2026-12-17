//! 节点级只读设备发现与动态 `DeviceProvider` 供给器抽象（Seam）。
//!
//! 本模块负责在不修改任何设备状态的前提下扫描本机可见的未纳管机械手（`0x08`）和
//! 磁带驱动器（`0x01`），通过只读 `READ ELEMENT STATUS (DVCID=1)` 关联驱动器归属，
//! 通过只读 `PERSISTENT RESERVE IN` 检测外部系统 PR 占用，并跳过本集群已纳管或
//! 本机已加锁的设备。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::changer::commands::MediumChanger;
use crate::changer::element::ElementType;
use crate::daemon::executor::{DeviceKind, DeviceProvider, ManagedDevice, SgProvider};
use crate::error::{Result, TapeError};
use crate::scsi::device::{ScsiDevice, ScsiResult};
use crate::scsi::inquiry::{
    enumerate_sg_nodes, fc_target_port, normalize_fc_target_port, read_unit_serial,
    standard_inquiry, sysfs_unit_serial,
};
use crate::scsi::reservation::{self, PrStatus};
use crate::scsi::sim::SimLibrary;
use crate::scsi::transport::ScsiTransport;

const PERIPHERAL_TYPE_TAPE: u8 = 0x01;
const PERIPHERAL_TYPE_CHANGER: u8 = 0x08;
const DEFAULT_LOCK_DIR: &str = "/run/lock/tape-rs";

/// 单个设备的只读持久预留（PR）检测摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrObservation {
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

/// 单个设备在节点上的可见路径及对应 FC 目标端口与 PR 观测。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevicePath {
    pub device_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fc_target_port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrObservation>,
}

/// 节点上发现的未纳管机械手。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredChanger {
    pub serial: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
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
    pub serial: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub paths: Vec<DiscoveredDevicePath>,
    pub fc_target_ports: Vec<String>,
    pub pr: PrObservation,
}

/// 单节点只读设备发现结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDiscoveryReport {
    pub changers: Vec<DiscoveredChanger>,
    pub drives: Vec<DiscoveredDrive>,
    pub skipped_managed_serials: Vec<String>,
    pub warnings: Vec<String>,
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
}

/// 动态构造 `DeviceProvider` 所需的目标设备范围。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicDeviceSpec {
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
            changer_serial: Some(changer_serial.into()),
            changer_target_port,
            drive_serials,
        }
    }

    pub fn changer(changer_serial: impl Into<String>, changer_target_port: Option<String>) -> Self {
        Self {
            changer_serial: Some(changer_serial.into()),
            changer_target_port,
            drive_serials: Vec::new(),
        }
    }

    pub fn drive(drive_serial: impl Into<String>) -> Self {
        Self {
            changer_serial: None,
            changer_target_port: None,
            drive_serials: vec![drive_serial.into()],
        }
    }
}

/// 动态 `DeviceProvider` 构造抽象（Seam）。
pub trait DeviceProviderFactory: Send + Sync {
    fn build_provider(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn DeviceProvider>>;

    fn open_scoped(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn ScsiTransport + Send>> {
        let provider = self.build_provider(spec)?;
        let mut devices = provider.open_all()?;
        if devices.len() != 1 {
            return Err(TapeError::NotReady(format!(
                "单一设备运行时须绑定唯一设备，实际匹配 {} 台",
                devices.len()
            )));
        }
        Ok(devices.pop().expect("已验证唯一设备").dev)
    }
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
    inner: SgProvider,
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
    /// 在目标端口（或非 FC 模式下）存在多条换带器路径，无法确认唯一预留域。
    Ambiguous {
        port: Option<String>,
        path_count: usize,
    },
}

/// 按各路径的规范化 FC Target Port 判定单节点换带器唯一绑定结果。
pub fn evaluate_changer_path_binding(
    path_ports: &[Option<&str>],
    expected_port: Option<&str>,
) -> ChangerPathBinding {
    let mut matches = Vec::new();
    for (idx, port) in path_ports.iter().enumerate() {
        match expected_port {
            None => {
                if port.is_some() {
                    return ChangerPathBinding::FcPortRequired;
                }
                matches.push(idx);
            }
            Some(expected) => {
                if *port == Some(expected) {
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

/// 按单节点换带器路径总数与各 FC WWPN 的路径计数判定唯一绑定结果。
/// 与 [`evaluate_changer_path_binding`] 共享同一规则。
pub fn evaluate_changer_port_counts(
    total_paths: usize,
    fc_port_path_counts: &BTreeMap<String, usize>,
    expected_port: Option<&str>,
) -> ChangerPathBinding {
    let fc_total: usize = fc_port_path_counts.values().sum();
    let non_fc_count = total_paths.saturating_sub(fc_total);
    let mut ports: Vec<Option<&str>> = Vec::with_capacity(total_paths);
    for (port, &count) in fc_port_path_counts {
        for _ in 0..count {
            ports.push(Some(port.as_str()));
        }
    }
    for _ in 0..non_fc_count {
        ports.push(None);
    }
    evaluate_changer_path_binding(&ports, expected_port)
}

impl DeviceProvider for DynamicSgProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        let expected_port = self
            .inner
            .changer_target_port
            .as_deref()
            .map(normalize_fc_target_port)
            .transpose()?;
        let mut changer_candidates: Vec<(PathBuf, Option<String>)> = Vec::new();
        let mut selected = Vec::new();

        for path in enumerate_sg_nodes()? {
            let Some(serial) = sysfs_unit_serial(&path) else {
                continue;
            };
            if self.inner.changer_serial.as_deref() == Some(serial.as_str()) {
                let port = fc_target_port(&path)?;
                changer_candidates.push((path, port));
            } else if self.inner.drive_serials.contains(&serial) {
                selected.push(path);
            }
        }

        let port_refs: Vec<Option<&str>> = changer_candidates
            .iter()
            .map(|(_, port)| port.as_deref())
            .collect();
        match evaluate_changer_path_binding(&port_refs, expected_port.as_deref()) {
            ChangerPathBinding::NotFound => {}
            ChangerPathBinding::Unique(idx) => {
                selected.push(changer_candidates.swap_remove(idx).0);
            }
            ChangerPathBinding::FcPortRequired => {
                return Err(TapeError::NotReady(
                    "FC 换带器必须配置 changer_target_port，禁止按 sg 顺序选择预留域".into(),
                ));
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
        self.inner.open_paths(selected)
    }
}

impl DeviceProviderFactory for SgDeviceProviderFactory {
    fn build_provider(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn DeviceProvider>> {
        let normalized_port = spec
            .changer_target_port
            .as_deref()
            .map(normalize_fc_target_port)
            .transpose()?;
        Ok(Box::new(DynamicSgProvider {
            inner: SgProvider {
                changer_serial: spec.changer_serial.clone(),
                changer_target_port: normalized_port,
                drive_serials: spec.drive_serials.clone(),
            },
        }))
    }
}

/// 内存模拟多节点拓扑：支持多带库、VTL 非共享 Target、FC 多路径、外部 PR 占用及故障注入。
#[derive(Clone, Default)]
pub struct SimTopology {
    state: Arc<Mutex<SimTopologyState>>,
}

#[derive(Default)]
struct SimTopologyState {
    nodes: BTreeMap<u64, Vec<SimNodeEndpoint>>,
    commands: Vec<(u64, String, u8)>,
}

#[derive(Clone)]
struct SimNodeEndpoint {
    device_path: String,
    cached_serial: Option<String>,
    fc_target_port: Option<String>,
    opener: Arc<dyn Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync>,
}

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
        self.state
            .lock()
            .unwrap()
            .nodes
            .entry(node_id)
            .or_default()
            .push(SimNodeEndpoint {
                device_path: device_path.into(),
                cached_serial,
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
pub struct SimDeviceProviderFactory {
    topology: SimTopology,
    node_id: u64,
}

struct SimDynamicProvider {
    topology: SimTopology,
    node_id: u64,
    changer_serial: Option<String>,
    changer_target_port: Option<String>,
    drive_serials: Vec<String>,
}

impl DeviceProvider for SimDynamicProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        let mut wanted: Vec<(String, DeviceKind)> = self
            .drive_serials
            .iter()
            .map(|s| (s.clone(), DeviceKind::Drive))
            .collect();
        if let Some(c) = &self.changer_serial {
            wanted.push((c.clone(), DeviceKind::Changer));
        }
        if wanted.is_empty() {
            return Ok(Vec::new());
        }

        let endpoints = self
            .topology
            .state
            .lock()
            .unwrap()
            .nodes
            .get(&self.node_id)
            .cloned()
            .unwrap_or_default();

        let mut changer_candidates: Vec<(
            String,
            String,
            Option<String>,
            Box<dyn ScsiTransport + Send>,
        )> = Vec::new();
        let mut found = Vec::new();

        for ep in endpoints {
            let port = ep
                .fc_target_port
                .as_deref()
                .map(normalize_fc_target_port)
                .transpose()?;
            if let Some(cached) = ep.cached_serial.as_deref()
                && self.changer_serial.as_deref() != Some(cached)
                && !self.drive_serials.iter().any(|d| d == cached)
            {
                continue;
            }
            let inner = (ep.opener)()?;
            let dev: Box<dyn ScsiTransport + Send> = Box::new(RecordingTransport {
                inner,
                node_id: self.node_id,
                device_path: ep.device_path.clone(),
                log: Arc::clone(&self.topology.state),
            });
            let Some(serial) = read_unit_serial(dev.as_ref()) else {
                continue;
            };

            if self.changer_serial.as_deref() == Some(serial.as_str()) {
                changer_candidates.push((ep.device_path, serial, port, dev));
                continue;
            }

            if let Some(i) = wanted
                .iter()
                .position(|(s, kind)| *kind == DeviceKind::Drive && *s == serial)
            {
                let (s, kind) = wanted.remove(i);
                found.push(ManagedDevice {
                    name: format!("{} ({})", s, ep.device_path),
                    serial: s,
                    kind,
                    dev,
                });
            }
        }

        let port_refs: Vec<Option<&str>> = changer_candidates
            .iter()
            .map(|(_, _, port, _)| port.as_deref())
            .collect();
        match evaluate_changer_path_binding(&port_refs, self.changer_target_port.as_deref()) {
            ChangerPathBinding::NotFound => {}
            ChangerPathBinding::Unique(idx) => {
                let (path, serial, _, dev) = changer_candidates.swap_remove(idx);
                if let Some(i) = wanted
                    .iter()
                    .position(|(s, kind)| *kind == DeviceKind::Changer && *s == serial)
                {
                    wanted.remove(i);
                }
                found.push(ManagedDevice {
                    name: format!("{} ({})", serial, path),
                    serial,
                    kind: DeviceKind::Changer,
                    dev,
                });
            }
            ChangerPathBinding::FcPortRequired => {
                return Err(TapeError::NotReady(
                    "FC 换带器必须配置 changer_target_port，禁止按 sg 顺序选择预留域".into(),
                ));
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

        if let Some((s, _)) = wanted.first() {
            return Err(TapeError::NotReady(format!(
                "节点 {} 找不到序列号为 {} 的设备（换带器须匹配 FC 目标端口 {:?}）",
                self.node_id, s, self.changer_target_port
            )));
        }
        Ok(found)
    }
}

impl DeviceProviderFactory for SimDeviceProviderFactory {
    fn build_provider(&self, spec: &DynamicDeviceSpec) -> Result<Box<dyn DeviceProvider>> {
        let normalized_port = spec
            .changer_target_port
            .as_deref()
            .map(normalize_fc_target_port)
            .transpose()?;
        Ok(Box::new(SimDynamicProvider {
            topology: self.topology.clone(),
            node_id: self.node_id,
            changer_serial: spec.changer_serial.clone(),
            changer_target_port: normalized_port,
            drive_serials: spec.drive_serials.clone(),
        }))
    }
}

pub struct SimNodeDiscovery {
    topology: SimTopology,
    node_id: u64,
    lock_dir: Option<PathBuf>,
}

impl SimNodeDiscovery {
    /// 指定本机设备锁目录（用于测试跳过已被本机 `ltfsd` 加锁的设备）。
    pub fn with_lock_dir(mut self, lock_dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(lock_dir.into());
        self
    }
}

/// 生产实现：只读扫描本机 `/dev/sg*` 与 sysfs，跳过已纳管或本机已加锁设备。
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

impl NodeDeviceDiscovery for SgNodeDiscovery {
    fn discover(&self, filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
        let paths = enumerate_sg_nodes()?;
        let targets = paths
            .into_iter()
            .filter_map(|path| {
                let device_path = path.to_str()?.to_owned();
                let cached_serial = sysfs_unit_serial(&path);
                let fc_port = fc_target_port(&path);
                let open_path = device_path.clone();
                Some(ProbeTarget {
                    device_path,
                    cached_serial,
                    fc_target_port: fc_port,
                    open: Box::new(move || Ok(Box::new(ScsiDevice::open(&open_path)?))),
                })
            })
            .collect();
        Ok(discover_targets(targets, filter, Some(&self.lock_dir)))
    }
}

struct RecordingTransport {
    inner: Box<dyn ScsiTransport + Send>,
    node_id: u64,
    device_path: String,
    log: Arc<Mutex<SimTopologyState>>,
}

impl ScsiTransport for RecordingTransport {
    fn identity(&self) -> &str {
        self.inner.identity()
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
    fc_target_port: Result<Option<String>>,
    open: Box<dyn FnOnce() -> Result<Box<dyn ScsiTransport + Send>>>,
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

fn probe_pr(dev: &dyn ScsiTransport) -> PrObservation {
    match reservation::read_strict_status(dev) {
        Ok(status) => PrObservation::from_status(&status),
        Err(ref e) if is_pr_unsupported(e) => PrObservation::unsupported(),
        Err(e) => PrObservation::probe_error(e.to_string()),
    }
}

fn probe_changer_dvcid(dev: &dyn ScsiTransport) -> Result<Vec<String>> {
    let mut changer = MediumChanger::new(dev);
    changer.load_address_map()?;
    let elements = changer.read_all_status()?;
    let mut serial_to_addr: BTreeMap<String, u16> = BTreeMap::new();
    let mut missing_dtes: Vec<String> = Vec::new();
    let mut duplicate_dtes: Vec<String> = Vec::new();
    for elem in &elements {
        if elem.element_type == ElementType::DataTransfer {
            match elem.drive_serial() {
                Some(serial) if !serial.is_empty() => {
                    if let Some(&prev_addr) = serial_to_addr.get(serial) {
                        duplicate_dtes.push(format!(
                            "驱动器序列号 {serial} 在 DTE 元素 {prev_addr:#06x} 与 {:#06x} 重复出现",
                            elem.address
                        ));
                    } else {
                        serial_to_addr.insert(serial.to_owned(), elem.address);
                    }
                }
                _ => {
                    missing_dtes.push(format!("{:#06x}", elem.address));
                }
            }
        }
    }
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
    Ok(serial_to_addr.into_keys().collect())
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
    let mut error = None;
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
        if error.is_none() && item.error.is_some() {
            error = item.error.clone();
        }
    }

    PrObservation {
        pr_occupied,
        pr_unsupported: any_unsupported && !pr_occupied && error.is_none(),
        generation,
        keys: keys.into_iter().collect(),
        holder_key,
        holder_type,
        error,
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

fn is_device_locked_in(lock_dir: &Path, serial: &str) -> bool {
    let path = lock_dir.join(format!(
        "ltfsd-{:x}.lock",
        Sha256::digest(serial.as_bytes())
    ));
    let Ok(file) = std::fs::OpenOptions::new().read(true).open(&path) else {
        return false;
    };
    match nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockSharedNonblock) {
        Ok(_guard) => false,
        Err((_, err)) => err == nix::errno::Errno::EWOULDBLOCK,
    }
}

fn is_skipped_serial(serial: &str, filter: &DiscoveryFilter, lock_dir: Option<&Path>) -> bool {
    filter.managed_serials.contains(serial)
        || lock_dir.is_some_and(|dir| is_device_locked_in(dir, serial))
}

fn discover_targets(
    targets: Vec<ProbeTarget>,
    filter: &DiscoveryFilter,
    lock_dir: Option<&Path>,
) -> NodeDiscoveryReport {
    struct ChangerAccum {
        vendor: String,
        product: String,
        revision: String,
        paths: Vec<DiscoveredDevicePath>,
        dvcid_drive_serials: Option<Vec<String>>,
        dvcid_error: Option<String>,
    }
    struct DriveAccum {
        vendor: String,
        product: String,
        revision: String,
        paths: Vec<DiscoveredDevicePath>,
    }

    let mut changers: BTreeMap<String, ChangerAccum> = BTreeMap::new();
    let mut drives: BTreeMap<String, DriveAccum> = BTreeMap::new();
    let mut skipped = BTreeSet::new();
    let mut warnings = Vec::new();

    for target in targets {
        if let Some(serial) = target.cached_serial.as_deref()
            && is_skipped_serial(serial, filter, lock_dir)
        {
            skipped.insert(serial.to_owned());
            continue;
        }

        let dev = match (target.open)() {
            Ok(dev) => dev,
            Err(e) => {
                warnings.push(format!("打开设备 {} 失败：{}", target.device_path, e));
                continue;
            }
        };

        let inq = match standard_inquiry(dev.as_ref()) {
            Ok(inq) => inq,
            Err(e) => {
                warnings.push(format!(
                    "设备 {} 标准 INQUIRY 失败：{}",
                    target.device_path, e
                ));
                continue;
            }
        };

        if inq.peripheral_type != PERIPHERAL_TYPE_CHANGER
            && inq.peripheral_type != PERIPHERAL_TYPE_TAPE
        {
            continue;
        }

        let Some(serial) = read_unit_serial(dev.as_ref()) else {
            warnings.push(format!(
                "设备 {} ({} {}) 缺少有效 VPD 0x80 序列号",
                target.device_path, inq.vendor, inq.product
            ));
            continue;
        };

        if is_skipped_serial(&serial, filter, lock_dir) {
            skipped.insert(serial);
            continue;
        }

        let fc_port = match target.fc_target_port {
            Ok(port) => port,
            Err(e) => {
                warnings.push(format!(
                    "设备 {} ({}) FC 目标端口无效：{}",
                    target.device_path, serial, e
                ));
                None
            }
        };

        let pr_obs = probe_pr(dev.as_ref());
        let path_entry = DiscoveredDevicePath {
            device_path: target.device_path,
            fc_target_port: fc_port,
            pr: Some(pr_obs),
        };

        if inq.peripheral_type == PERIPHERAL_TYPE_CHANGER {
            let entry = changers.entry(serial).or_insert_with(|| ChangerAccum {
                vendor: inq.vendor,
                product: inq.product,
                revision: inq.revision,
                paths: Vec::new(),
                dvcid_drive_serials: None,
                dvcid_error: None,
            });
            entry.paths.push(path_entry);
            if entry.dvcid_drive_serials.is_none() {
                match probe_changer_dvcid(dev.as_ref()) {
                    Ok(drive_serials) => {
                        entry.dvcid_drive_serials = Some(drive_serials);
                        entry.dvcid_error = None;
                    }
                    Err(e) => {
                        entry.dvcid_error = Some(e.to_string());
                    }
                }
            }
        } else {
            let entry = drives.entry(serial).or_insert_with(|| DriveAccum {
                vendor: inq.vendor,
                product: inq.product,
                revision: inq.revision,
                paths: Vec::new(),
            });
            entry.paths.push(path_entry);
        }
    }

    let changers = changers
        .into_iter()
        .map(|(serial, acc)| {
            let fc_target_ports = collect_fc_ports(&acc.paths);
            let fc_port_path_counts = collect_fc_port_path_counts(&acc.paths);
            let multipath_ambiguous = is_changer_multipath_ambiguous(&acc.paths, &fc_target_ports);
            let pr = aggregate_pr_observations(&acc.paths);
            DiscoveredChanger {
                serial,
                vendor: acc.vendor,
                product: acc.product,
                revision: acc.revision,
                paths: acc.paths,
                fc_target_ports,
                fc_port_path_counts,
                multipath_ambiguous,
                dvcid_drive_serials: acc.dvcid_drive_serials.unwrap_or_default(),
                dvcid_error: acc.dvcid_error,
                pr,
            }
        })
        .collect();

    let drives = drives
        .into_iter()
        .map(|(serial, acc)| {
            let fc_target_ports = collect_fc_ports(&acc.paths);
            let pr = aggregate_pr_observations(&acc.paths);
            DiscoveredDrive {
                serial,
                vendor: acc.vendor,
                product: acc.product,
                revision: acc.revision,
                paths: acc.paths,
                fc_target_ports,
                pr,
            }
        })
        .collect();

    NodeDiscoveryReport {
        changers,
        drives,
        skipped_managed_serials: skipped.into_iter().collect(),
        warnings,
    }
}

impl NodeDeviceDiscovery for SimNodeDiscovery {
    fn discover(&self, filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
        let endpoints = self
            .topology
            .state
            .lock()
            .unwrap()
            .nodes
            .get(&self.node_id)
            .cloned()
            .unwrap_or_default();
        let targets = endpoints
            .into_iter()
            .map(|ep| {
                let fc_target_port = ep
                    .fc_target_port
                    .as_deref()
                    .map(normalize_fc_target_port)
                    .transpose();
                let node_id = self.node_id;
                let device_path = ep.device_path.clone();
                let log = Arc::clone(&self.topology.state);
                let opener = Arc::clone(&ep.opener);
                ProbeTarget {
                    device_path: ep.device_path,
                    cached_serial: ep.cached_serial,
                    fc_target_port,
                    open: Box::new(move || {
                        let inner = opener()?;
                        Ok(Box::new(RecordingTransport {
                            inner,
                            node_id,
                            device_path,
                            log,
                        }))
                    }),
                }
            })
            .collect();
        Ok(discover_targets(targets, filter, self.lock_dir.as_deref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::cdb::opcode;
    use crate::scsi::sim::SimQuirks;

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
    fn skips_managed_and_locally_locked_devices_without_probing_them() {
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
        topo.attach_drive(1, "/dev/sg2", &managed_lib, 0, 1, None);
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

        assert_eq!(report.changers.len(), 1);
        assert_eq!(report.changers[0].serial, "FREE-CHGR-001");
        assert_eq!(report.drives.len(), 1);
        assert_eq!(report.drives[0].serial, "FREE-DRV-001");
        assert_eq!(
            report.skipped_managed_serials,
            vec!["LCK-CHGR-001", "LCK-DRV-001", "MGD-CHGR-001", "MGD-DRV-001"]
        );

        // 确认已纳管和已加锁设备未收到任何 SCSI 探测命令
        let commands = topo.command_log();
        for (_, path, op) in &commands {
            assert!(
                path == "/dev/sg5" || path == "/dev/sg6",
                "已纳管/已加锁设备 {path} 不得收到任何 SCSI 命令 (opcode=0x{op:02x})"
            );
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
        let dup_err = dup.dvcid_error.as_deref().expect("应记录重复 DVCID 错误");
        assert!(dup_err.contains("DRV-SAME"), "{dup_err}");
    }
}
