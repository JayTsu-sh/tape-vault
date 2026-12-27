//! 跨节点只读候选物理带库发现 API 与聚合逻辑。
//!
//! - 节点内部只读发现接口：`GET /internal/discovery/local`
//! - 集群聚合发现接口：`GET /admin/libraries/discover`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{Router, extract::State, http::HeaderMap, response::Response, routing::get};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::daemon::discovery::{
    ChangerPathBinding, ChangerSerialHints, DiscoveredChanger, DiscoveredDrive, DiscoveryFilter,
    DrivePathBinding, DynamicDeviceSpec, NodeDeviceDiscovery, NodeDiscoveryReport, PrObservation,
    UnresolvedDevicePath, VisibleChangerPath, evaluate_changer_port_counts_with_errors,
    evaluate_drive_path_binding,
};

use super::plain_json;

/// 集群聚合发现默认单节点超时（秒）。
pub const DEFAULT_NODE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
// 节点的本地处理期限不含连接和响应传输。
const ACTIVE_PEER_TRANSPORT_GRACE: Duration = Duration::from_millis(250);
pub(super) const MAX_PEER_DISCOVERY_BODY_BYTES: usize = 4 * 1024 * 1024;
const LOCAL_DISCOVERY_CONCURRENCY: usize = 8;
const CLUSTER_DISCOVERY_CONCURRENCY: usize = 8;
static CLUSTER_DISCOVERY_SCANS: Semaphore = Semaphore::const_new(CLUSTER_DISCOVERY_CONCURRENCY);
static LOCAL_VISIBILITY_SCANS: Semaphore = Semaphore::const_new(LOCAL_DISCOVERY_CONCURRENCY);

fn is_zero(n: &usize) -> bool {
    *n == 0
}

pub(super) fn path_transport_ready(path: &crate::daemon::discovery::DiscoveredDevicePath) -> bool {
    path.fc_target_port_error.is_none()
        && (path.fc_target_port.is_none() || path.fc_nexus.is_some_and(|(i, r)| i != 0 && r != 0))
}

pub(super) fn conflicting_rtpi<'a>(
    paths: impl Iterator<Item = &'a crate::daemon::discovery::DiscoveredDevicePath>,
) -> bool {
    let mut ports = BTreeMap::new();
    let mut reverse = BTreeMap::new();
    for path in paths {
        if let (Some(port), Some((_, rtpi))) = (&path.fc_target_port, path.fc_nexus)
            && rtpi != 0
            && (ports.insert(port, rtpi).is_some_and(|old| old != rtpi)
                || reverse.insert(rtpi, port).is_some_and(|old| old != port))
        {
            return true;
        }
    }
    false
}

pub(super) fn conflicting_drive_identity<'a>(
    copies: impl Iterator<Item = &'a DiscoveredDrive>,
    models: impl Iterator<Item = &'a (String, String)>,
) -> bool {
    let mut vendor = None;
    let mut product = None;
    for (v, p) in models {
        if *vendor.get_or_insert(v.trim()) != v.trim()
            || *product.get_or_insert(p.trim()) != p.trim()
        {
            return true;
        }
    }
    for drive in copies {
        if drive.identity_conflict {
            return true;
        }
        for (saved, value) in [
            (&mut vendor, drive.vendor.trim()),
            (&mut product, drive.product.trim()),
        ] {
            if !value.is_empty() && *saved.get_or_insert(value) != value {
                return true;
            }
        }
    }
    false
}

/// 单节点单条换带器路径的详细观测（含 FC 目标端口、端口读取错误及逐路径 DVCID 结果）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateChangerPath {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_nexus: Option<(u64, u16)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_drive_count: Option<u16>,
    #[serde(default)]
    pub dvcid_unavailable: bool,
    #[serde(default)]
    pub pr_unavailable: bool,
    pub device_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_target_port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fc_target_port_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dvcid_drive_serials: Option<Vec<String>>,
    /// 库存不完整时已确认关联的驱动器，可用于识别外部占用。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub observed_dvcid: BTreeSet<String>,
    // Internal evidence for FC control-path recovery.
    #[serde(default, skip_serializing)]
    pub loaded_drive_serials: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dvcid_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrObservation>,
}

/// 单个节点在候选物理带库中的可见性矩阵条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateNodeVisibility {
    pub node_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub changer_visible: bool,
    pub changer_paths: Vec<String>,
    pub changer_target_ports: Vec<String>,
    /// 本节点每个规范化 FC Target Port WWPN 对应的换带器路径数量。
    #[serde(default)]
    pub fc_port_path_counts: BTreeMap<String, usize>,
    /// 本节点读取或规范化 FC Target Port 失败的换带器路径数量。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fc_port_error_paths: usize,
    /// 本节点各换带器路径的逐路径观测明细（含逐路径/逐 WWPN DVCID 与端口错误）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changer_path_details: Vec<CandidateChangerPath>,
    pub multipath_ambiguous: bool,
    pub visible_drives: Vec<String>,
    pub missing_drives: Vec<String>,
    /// 本节点可唯一绑定的驱动器序列号（路径数严格为 1）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindable_drives: Vec<String>,
    /// 本节点存在多路径歧义、无法唯一绑定的驱动器序列号及路径数量。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ambiguous_drives: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dvcid_error: Option<String>,
}

impl CandidateNodeVisibility {
    pub(super) fn has_nexus(&self, port: &str) -> bool {
        self.changer_path_details.iter().any(|p| {
            p.fc_target_port.as_deref() == Some(port)
                && p.fc_nexus.is_some_and(|(i, r)| i != 0 && r != 0)
        })
    }
    pub(super) fn binds_changer(&self, port: Option<&str>) -> bool {
        self.changer_visible
            && port.is_none_or(|p| self.has_nexus(p))
            && matches!(
                evaluate_changer_port_counts_with_errors(
                    self.changer_paths.len(),
                    &self.fc_port_path_counts,
                    self.fc_port_error_paths,
                    port
                ),
                ChangerPathBinding::Unique(_)
            )
    }
    pub(super) fn unresolved_path<'a>(
        &self,
        unresolved_devices: &'a BTreeMap<u64, Vec<UnresolvedDevicePath>>,
        spec: &DynamicDeviceSpec,
    ) -> Option<&'a str> {
        unresolved_devices
            .get(&self.node_id)?
            .iter()
            .find(|path| path.may_match(spec))
            .map(|path| path.device_path.as_str())
    }
}

/// 候选物理带库中单台设备（机械手或驱动器）的跨节点汇总 PR 占用状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateDevicePr {
    pub serial: String,
    pub kind: String,
    pub visible: bool,
    pub pr_occupied: bool,
    pub pr_unsupported: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u32>,
    pub keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder_type: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 阻止候选物理带库自动通过纳管前置检查的结构化原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockingReason {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_serial: Option<String>,
}

/// 按 `changer_serial` 聚合后的候选物理带库视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateLibrary {
    #[serde(skip)]
    pub(super) device_models: BTreeMap<String, (String, String)>,
    pub changer_serial: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    pub drive_serials: Vec<String>,
    pub changer_target_ports: Vec<String>,
    pub nodes: Vec<CandidateNodeVisibility>,
    pub pr_status: Vec<CandidateDevicePr>,
    pub eligible: bool,
    pub blocking_reasons: Vec<BlockingReason>,
}

/// 已核实同一机械手、完整 DVCID 和 PR 的节点，按 FC 端口归组。
pub(super) struct ChangerFcEvidence<'a> {
    nodes_by_port: BTreeMap<&'a str, BTreeSet<u64>>,
    drive_count: usize,
}

impl<'a> ChangerFcEvidence<'a> {
    pub(super) fn collect(
        changer_serial: &str,
        drive_serials: &[String],
        ports: &'a [String],
        nodes: &[CandidateNodeVisibility],
        unresolved_devices: &BTreeMap<u64, Vec<UnresolvedDevicePath>>,
        frozen: bool,
        requires_empty: bool,
    ) -> Self {
        let expected: BTreeSet<_> = drive_serials.iter().collect();
        let mut nodes_by_port = BTreeMap::new();
        if !expected.is_empty() {
            for port in ports {
                let scope = DynamicDeviceSpec::changer(changer_serial, Some(port.clone()));
                let verified: BTreeSet<_> = nodes
                    .iter()
                    .filter(|node| {
                        node.changer_visible
                            && node.unresolved_path(unresolved_devices, &scope).is_none()
                            && node.binds_changer(Some(port))
                            && node.changer_path_details.iter().any(|path| {
                                path.fc_target_port.as_deref() == Some(port)
                                    && path.fc_nexus.is_some_and(|(i, r)| i != 0 && r != 0)
                                    && path.fc_target_port_error.is_none()
                                    && path.dvcid_error.is_none()
                                    && path.dvcid_drive_serials.as_ref().is_some_and(|serials| {
                                        serials.len() == expected.len()
                                            && serials.iter().collect::<BTreeSet<_>>() == expected
                                    })
                                    && (!frozen
                                        || path.loaded_drive_serials.as_ref().is_some_and(
                                            |loaded| !requires_empty || loaded.is_empty(),
                                        ))
                                    && path.pr.as_ref().is_some_and(|pr| {
                                        // Frozen switches verify the full registration
                                        // and FDB receipt before committing a binding.
                                        pr.generation.is_some()
                                            && pr.error.is_none()
                                            && !pr.pr_unsupported
                                            && (frozen
                                                || (pr.is_clear()
                                                    && pr.keys.is_empty()
                                                    && pr.holder_key.is_none()
                                                    && pr.holder_type.is_none()))
                                    })
                            })
                    })
                    .map(|node| node.node_id)
                    .collect();
                if !verified.is_empty() {
                    nodes_by_port.insert(port.as_str(), verified);
                }
            }
        }
        Self {
            nodes_by_port,
            drive_count: expected.len(),
        }
    }

    fn has_other_node(&self, node: u64, path: &CandidateChangerPath) -> bool {
        path.fc_target_port_error.is_none()
            && path
                .fc_target_port
                .as_deref()
                .and_then(|port| self.nodes_by_port.get(port))
                .is_some_and(|nodes| nodes.iter().any(|&verified| verified != node))
    }

    pub(super) fn verifies_port(&self, port: &str) -> bool {
        self.nodes_by_port.contains_key(port)
    }

    pub(super) fn covers_dvcid_error(&self, node: u64, path: &CandidateChangerPath) -> bool {
        path.dvcid_unavailable
            && path.dvcid_error.is_some()
            && path.dvcid_drive_serials.is_none()
            && path.loaded_drive_serials.is_none()
            && path
                .observed_drive_count
                .is_none_or(|count| usize::from(count) == self.drive_count)
            && self.has_other_node(node, path)
    }

    pub(super) fn covers_pr_error(&self, node: u64, path: &CandidateChangerPath) -> bool {
        path.pr_unavailable
            && path.pr.as_ref().is_some_and(|pr| {
                pr.error.is_some()
                    && !pr.pr_unsupported
                    && !pr.pr_occupied
                    && pr.generation.is_none()
                    && pr.keys.is_empty()
                    && pr.holder_key.is_none()
                    && pr.holder_type.is_none()
            })
            && self.has_other_node(node, path)
    }

    pub(super) fn automatic_port(
        &self,
        drive_serials: &[String],
        nodes: &[CandidateNodeVisibility],
    ) -> Option<&'a str> {
        let expected: BTreeSet<_> = drive_serials.iter().collect();
        for node in nodes.iter().filter(|node| node.changer_visible) {
            for path in &node.changer_path_details {
                if !self.covers_dvcid_error(node.node_id, path)
                    && (path.dvcid_error.is_some()
                        || path.dvcid_drive_serials.as_ref().is_none_or(|serials| {
                            serials.len() != expected.len()
                                || serials.iter().collect::<BTreeSet<_>>() != expected
                        }))
                {
                    return None;
                }
            }
        }
        self.nodes_by_port.keys().next().copied()
    }
}

/// 集群聚合发现时的单节点失败或超时明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDiscoveryError {
    pub node_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub code: String,
    pub message: String,
}

/// `GET /admin/libraries/discover` 顶层响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterDiscoveryResponse {
    pub candidates: Vec<CandidateLibrary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_changers: Vec<VisibleChanger>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub onboard_targets: Vec<OnboardTarget>,
    pub node_errors: Vec<NodeDiscoveryError>,
    pub scanned_nodes: Vec<u64>,
    /// 身份未确认的路径按节点记录，候选库通过 node_id 引用。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unresolved_devices: BTreeMap<u64, Vec<UnresolvedDevicePath>>,
    pub warnings: Vec<String>,
}

/// 可直接提交给 library onboard 的本轮预检参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardTarget {
    pub changer_serial: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changer_target_port: Option<String>,
}

/// 集群对可见机械手的观测，序列号来自 sysfs 缓存或同一 FC 路径的主动探测。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleChanger {
    pub changer_serial: Option<String>,
    pub serial_conflict: bool,
    pub vendor: String,
    pub product: String,
    pub managed: Option<bool>,
    pub paths: BTreeMap<u64, Vec<VisibleChangerLocation>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleChangerLocation {
    pub device_path: String,
    pub fc_target_port: Option<String>,
    pub lun: Option<u64>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum VisibleChangerKey<'a> {
    Serial(&'a str),
    FcLun(&'a str, u64),
    NodePath(u64, &'a str),
}

impl<'a> VisibleChangerKey<'a> {
    fn for_path(node_id: u64, path: &'a VisibleChangerPath, serial: Option<&'a str>) -> Self {
        if path.serial_conflict {
            return Self::NodePath(node_id, &path.device_path);
        }
        match (serial, path.fc_target_port.as_deref(), path.lun) {
            (Some(serial), _, _) => Self::Serial(serial),
            (None, Some(wwpn), Some(lun)) => Self::FcLun(wwpn, lun),
            (None, _, _) => Self::NodePath(node_id, &path.device_path),
        }
    }
}

fn aggregate_visible_changers<'a>(
    reports: impl Iterator<Item = (u64, &'a [VisibleChangerPath])> + Clone,
    managed_changers: Option<&BTreeSet<String>>,
) -> Vec<VisibleChanger> {
    let mut fc_serials = BTreeMap::<_, BTreeSet<_>>::new();
    for (_, paths) in reports.clone() {
        for path in paths {
            if path.serial_conflict {
                continue;
            }
            let (Some(port), Some(lun)) = (path.fc_target_port.as_deref(), path.lun) else {
                continue;
            };
            let serials = fc_serials.entry((port, lun)).or_default();
            serials.extend(path.serial.as_deref());
        }
    }

    let mut changers = BTreeMap::new();
    for (node_id, paths) in reports {
        for path in paths {
            let serial = if path.serial_conflict {
                None
            } else {
                path.serial.as_deref().or_else(|| {
                    let serials = fc_serials.get(&(path.fc_target_port.as_deref()?, path.lun?))?;
                    if serials.len() == 1 {
                        serials.first().copied()
                    } else {
                        None
                    }
                })
            };
            let changer = changers
                .entry(VisibleChangerKey::for_path(node_id, path, serial))
                .or_insert_with(|| VisibleChanger {
                    changer_serial: serial.map(str::to_owned),
                    serial_conflict: path.serial_conflict,
                    vendor: path.vendor.clone(),
                    product: path.product.clone(),
                    managed: serial
                        .zip(managed_changers)
                        .map(|(serial, changers)| changers.contains(serial)),
                    paths: BTreeMap::new(),
                });
            changer
                .paths
                .entry(node_id)
                .or_default()
                .push(VisibleChangerLocation {
                    device_path: path.device_path.clone(),
                    fc_target_port: path.fc_target_port.clone(),
                    lun: path.lun,
                });
        }
    }
    changers.into_values().collect()
}

/// `GET /internal/discovery/local` 响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDiscoveryResponse<T = NodeDiscoveryReport> {
    pub node_id: u64,
    pub report: T,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub serial_hints: ChangerSerialHints,
}

/// 节点内部只读发现路径。
pub const LOCAL_DISCOVERY_PATH: &str = "/internal/discovery/local";
const LOCAL_VISIBILITY_PATH: &str = "/internal/discovery/visibility";
const INCLUDE_SERIAL_HINTS_HEADER: &str = "x-tape-discovery-serial-hints";
/// 集群聚合发现路径。
pub const CLUSTER_DISCOVERY_PATH: &str = "/admin/libraries/discover";

/// 权威已纳管设备序列号异步查询回调（如从 FDB `ManagedCatalog::list_managed_libraries` 读取）。
pub type AuthoritativeManagedSerialsFn = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = std::result::Result<BTreeSet<String>, String>> + Send>>
        + Send
        + Sync,
>;

struct ManagedDiscoveryInventory {
    devices: BTreeSet<String>,
    changers: BTreeSet<String>,
}

type ManagedDiscoveryInventoryFn = Arc<
    dyn Fn() -> Pin<
            Box<dyn Future<Output = std::result::Result<ManagedDiscoveryInventory, String>> + Send>,
        > + Send
        + Sync,
>;

/// 发现路由配置：本节点身份、集群节点 HTTP 地址、本机发现器与已纳管序列号来源。
#[derive(Clone)]
pub struct DiscoverConfig {
    pub local_node_id: u64,
    pub shared_ie: bool,
    pub peers: HashMap<u64, String>,
    pub discovery: Arc<dyn NodeDeviceDiscovery>,
    pub managed_serials: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync>,
    /// 可选的权威已纳管设备序列号查询器。设置后，任何节点打开 `/dev/sg*` 之前必须先成功读取
    /// 并与本地已纳管序列号合并；若查询失败（如 FDB 不可达），则立即返回错误且禁止盲目探测设备。
    authoritative_managed_inventory: Option<ManagedDiscoveryInventoryFn>,
    pub node_timeout: Duration,
    pub local_scans: Arc<Semaphore>,
}

impl DiscoverConfig {
    pub fn with_shared_ie(mut self, enabled: bool) -> Self {
        self.shared_ie = enabled;
        self
    }

    pub fn new(
        local_node_id: u64,
        peers: HashMap<u64, String>,
        discovery: Arc<dyn NodeDeviceDiscovery>,
        managed_serials: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync>,
    ) -> Self {
        Self {
            local_node_id,
            shared_ie: false,
            peers,
            discovery,
            managed_serials,
            authoritative_managed_inventory: None,
            node_timeout: DEFAULT_NODE_DISCOVERY_TIMEOUT,
            local_scans: Arc::new(Semaphore::new(LOCAL_DISCOVERY_CONCURRENCY)),
        }
    }

    #[cfg(feature = "fdb")]
    pub(super) fn has_authoritative_managed_inventory(&self) -> bool {
        self.authoritative_managed_inventory.is_some()
    }

    /// 注入自定义权威已纳管设备序列号异步查询器（供生产 FDB 或故障注入测试使用）。
    pub fn with_authoritative_managed_serials(
        mut self,
        loader: AuthoritativeManagedSerialsFn,
    ) -> Self {
        self.authoritative_managed_inventory = Some(Arc::new(move || {
            let loaded = loader();
            Box::pin(async move {
                let devices = loaded.await?;
                Ok(ManagedDiscoveryInventory {
                    changers: devices.clone(),
                    devices,
                })
            })
        }));
        self
    }

    /// 绑定 FDB `ManagedCatalog`：每次本机扫描前先读取 `list_managed_libraries` 并与本地列表合并。
    #[cfg(feature = "fdb")]
    pub fn with_catalog(mut self, catalog: Arc<crate::managed_catalog::ManagedCatalog>) -> Self {
        self.authoritative_managed_inventory = Some(Arc::new(move || {
            let catalog = Arc::clone(&catalog);
            Box::pin(async move {
                let libs = catalog
                    .list_managed_libraries()
                    .await
                    .map_err(|e| format!("读取 FDB 受管带库清单失败：{e}"))?;
                let changers: BTreeSet<_> =
                    libs.iter().map(|lib| lib.changer_serial.clone()).collect();
                let mut devices = changers.clone();
                devices.extend(libs.into_iter().flat_map(|lib| lib.drive_serials));
                Ok(ManagedDiscoveryInventory { devices, changers })
            })
        }));
        self
    }

    /// 合并本地已纳管序列号与权威（FDB）已纳管序列号；权威查询失败时拒绝盲目探测。
    pub async fn resolve_managed_serials(&self) -> std::result::Result<BTreeSet<String>, String> {
        Ok(self
            .resolve_managed_inventory(Instant::now() + self.node_timeout)
            .await?
            .devices)
    }

    async fn resolve_managed_inventory(
        &self,
        deadline: Instant,
    ) -> std::result::Result<ManagedDiscoveryInventory, String> {
        let local = (self.managed_serials)();
        let Some(loader) = &self.authoritative_managed_inventory else {
            return Ok(ManagedDiscoveryInventory {
                changers: local.clone(),
                devices: local,
            });
        };
        let mut inventory = tokio::time::timeout_at(deadline.into(), (loader)())
            .await
            .map_err(|_| {
                format!(
                    "读取权威受管设备清单超过 {}ms",
                    self.node_timeout.as_millis()
                )
            })??;
        inventory.devices.extend(local);
        Ok(inventory)
    }
}

#[derive(Clone)]
struct DiscoverState {
    config: DiscoverConfig,
}

/// 挂载节点内部只读发现与集群聚合发现路由。
pub fn discover_router(config: DiscoverConfig) -> Router {
    let state = Arc::new(DiscoverState { config });
    Router::new()
        .route(LOCAL_DISCOVERY_PATH, get(handle_local_discover))
        .route(LOCAL_VISIBILITY_PATH, get(handle_local_visibility))
        .route(CLUSTER_DISCOVERY_PATH, get(handle_cluster_discover))
        .with_state(state)
}

async fn run_local_discovery(
    discovery: Arc<dyn NodeDeviceDiscovery>,
    filter: DiscoveryFilter,
    deadline: Instant,
    permit: OwnedSemaphorePermit,
    include_serial_hints: bool,
) -> std::result::Result<(NodeDiscoveryReport, ChangerSerialHints), (&'static str, String)> {
    // 将 permit 移入阻塞扫描闭包，确保即使外层 timeout 提前返回，
    // 许可也保持占用直到阻塞扫描真正退出，防止慢扫描无限堆积。
    let handle = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        if Instant::now() >= deadline {
            return None;
        }
        let result = discovery.discover_until(&filter, deadline).map(|report| {
            let hints = if include_serial_hints {
                discovery.changer_serial_hints()
            } else {
                BTreeMap::new()
            };
            (report, hints)
        });
        (Instant::now() < deadline).then_some(result)
    });
    match tokio::time::timeout_at(deadline.into(), handle).await {
        Ok(Ok(Some(Ok(report)))) => Ok(report),
        Ok(Ok(Some(Err(err)))) => Err(("scan_failed", err.to_string())),
        Ok(Err(join_err)) => Err(("scan_failed", format!("本机发现任务异常中断：{join_err}"))),
        Ok(Ok(None)) | Err(_) => Err(("timeout", "本机设备扫描在截止时间前未完成".into())),
    }
}

async fn handle_local_discover(
    State(state): State<Arc<DiscoverState>>,
    headers: HeaderMap,
) -> Response {
    let Ok(permit) = state.config.local_scans.clone().try_acquire_owned() else {
        return plain_json(
            503,
            json!({
                "error": "discovery_busy",
                "detail": "本节点设备发现并发已满，请稍后重试"
            }),
        );
    };
    let deadline = Instant::now() + state.config.node_timeout;
    let managed_serials = match state.config.resolve_managed_inventory(deadline).await {
        Ok(inventory) => inventory.devices,
        Err(detail) => {
            return plain_json(
                503,
                json!({
                    "error": "catalog_unavailable",
                    "detail": detail
                }),
            );
        }
    };
    let filter = DiscoveryFilter { managed_serials };
    match run_local_discovery(
        Arc::clone(&state.config.discovery),
        filter,
        deadline,
        permit,
        headers.contains_key(INCLUDE_SERIAL_HINTS_HEADER),
    )
    .await
    {
        Ok((report, serial_hints)) => plain_json(
            200,
            serde_json::to_value(LocalDiscoveryResponse {
                node_id: state.config.local_node_id,
                report,
                serial_hints,
            })
            .expect("LocalDiscoveryResponse serializes"),
        ),
        Err(("timeout", message)) => plain_json(
            504,
            json!({
                "error": "discovery_timeout",
                "detail": message
            }),
        ),
        Err((_, message)) => plain_json(
            500,
            json!({
                "error": "discovery_failed",
                "detail": message
            }),
        ),
    }
}

async fn local_visibility(config: &DiscoverConfig) -> Option<Vec<VisibleChangerPath>> {
    let permit = LOCAL_VISIBILITY_SCANS.try_acquire().ok()?;
    let discovery = Arc::clone(&config.discovery);
    let deadline = std::time::Instant::now() + config.node_timeout;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        discovery.visible_changers(deadline)
    });
    tokio::time::timeout_at(deadline.into(), task)
        .await
        .ok()?
        .ok()?
        .ok()
}

async fn handle_local_visibility(State(state): State<Arc<DiscoverState>>) -> Response {
    match local_visibility(&state.config).await {
        Some(visible_changers) => plain_json(
            200,
            json!(LocalDiscoveryResponse {
                node_id: state.config.local_node_id,
                report: visible_changers,
                serial_hints: BTreeMap::new(),
            }),
        ),
        None => plain_json(503, json!({"error": "visibility_unavailable"})),
    }
}

async fn fetch_peer_discovery<T: DeserializeOwned>(
    node_id: u64,
    endpoint: String,
    timeout: Duration,
    path: &'static str,
    include_serial_hints: bool,
) -> std::result::Result<LocalDiscoveryResponse<T>, NodeDiscoveryError> {
    let err = |code: &str, message: String| NodeDiscoveryError {
        node_id,
        endpoint: Some(endpoint.clone()),
        code: code.to_owned(),
        message,
    };

    let fut = async {
        let stream = tokio::net::TcpStream::connect(&endpoint)
            .await
            .map_err(|e| err("connect_failed", format!("连接节点 {endpoint} 失败：{e}")))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                err(
                    "connect_failed",
                    format!("与节点 {endpoint} HTTP 握手失败：{e}"),
                )
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let mut req = axum::http::Request::builder()
            .method("GET")
            .uri(path)
            .header(axum::http::header::HOST, &endpoint);
        if include_serial_hints {
            req = req.header(INCLUDE_SERIAL_HINTS_HEADER, "1");
        }
        let req = req
            .body(axum::body::Body::empty())
            .map_err(|e| err("http_error", format!("构造请求失败：{e}")))?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| err("http_error", format!("请求节点 {endpoint} 失败：{e}")))?;
        let status = resp.status();
        let collected = Limited::new(resp.into_body(), MAX_PEER_DISCOVERY_BODY_BYTES)
            .collect()
            .await
            .map_err(|e| {
                if e.downcast_ref::<LengthLimitError>().is_some() {
                    err(
                        "invalid_response",
                        format!("节点 {endpoint} 发现响应体积超过上限"),
                    )
                } else {
                    err("http_error", format!("读取节点 {endpoint} 响应失败：{e}"))
                }
            })?;
        let bytes = collected.to_bytes();
        if status.as_u16() == 504 {
            return Err(err(
                "timeout",
                format!(
                    "节点 {endpoint} 本机扫描超时：{}",
                    String::from_utf8_lossy(&bytes)
                ),
            ));
        }
        if status == axum::http::StatusCode::SERVICE_UNAVAILABLE
            && let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes)
        {
            let failure = match body.get("error").and_then(serde_json::Value::as_str) {
                Some("catalog_unavailable") => {
                    Some(("catalog_unavailable", "无法确认权威受管设备清单"))
                }
                Some("discovery_busy") => Some(("busy", "设备发现并发已满")),
                _ => None,
            };
            if let Some((code, reason)) = failure {
                return Err(err(
                    code,
                    format!(
                        "节点 {endpoint} {reason}：{}",
                        String::from_utf8_lossy(&bytes)
                    ),
                ));
            }
        }
        if !status.is_success() {
            return Err(err(
                "http_error",
                format!(
                    "节点 {endpoint} 返回状态码 {}：{}",
                    status.as_u16(),
                    String::from_utf8_lossy(&bytes)
                ),
            ));
        }
        let parsed: LocalDiscoveryResponse<T> = serde_json::from_slice(&bytes).map_err(|e| {
            err(
                "invalid_response",
                format!("解析节点 {endpoint} 响应失败：{e}"),
            )
        })?;
        if parsed.node_id != node_id {
            return Err(err(
                "invalid_response",
                format!(
                    "节点 {endpoint} 返回的 node_id={} 与预期 {node_id} 不符",
                    parsed.node_id
                ),
            ));
        }
        Ok(parsed)
    };

    match tokio::time::timeout(timeout, fut).await {
        Ok(result) => result,
        Err(_) => Err(NodeDiscoveryError {
            node_id,
            endpoint: Some(endpoint),
            code: "timeout".to_owned(),
            message: format!("节点 {node_id} 发现请求超过 {}ms 超时", timeout.as_millis()),
        }),
    }
}

/// 执行一次跨节点只读设备发现并聚合候选物理带库视图。
pub async fn collect_cluster_discovery(
    config: &DiscoverConfig,
    local_scans: &Arc<Semaphore>,
) -> ClusterDiscoveryResponse {
    match collect_bounded(config, local_scans, &CLUSTER_DISCOVERY_SCANS, true).await {
        Ok(response) => response,
        Err(message) => ClusterDiscoveryResponse {
            candidates: Vec::new(),
            visible_changers: Vec::new(),
            onboard_targets: Vec::new(),
            node_errors: vec![NodeDiscoveryError {
                node_id: config.local_node_id,
                endpoint: config.peers.get(&config.local_node_id).cloned(),
                code: "busy".into(),
                message: message.into(),
            }],
            scanned_nodes: Vec::new(),
            unresolved_devices: BTreeMap::new(),
            warnings: Vec::new(),
        },
    }
}

#[cfg(feature = "fdb")]
pub(super) async fn try_collect_cluster_discovery(
    config: &DiscoverConfig,
) -> std::result::Result<ClusterDiscoveryResponse, &'static str> {
    collect_bounded(config, &config.local_scans, &CLUSTER_DISCOVERY_SCANS, false).await
}

#[cfg(feature = "fdb")]
pub(super) async fn collect_local_onboard_scope(
    config: &DiscoverConfig,
    scope: &[String],
) -> std::result::Result<(NodeDiscoveryReport, tokio::sync::OwnedSemaphorePermit), String> {
    let permit = config
        .local_scans
        .clone()
        .try_acquire_owned()
        .map_err(|_| "本节点设备发现并发已满".to_owned())?;
    let mut managed_serials = config.resolve_managed_serials().await?;
    for device in scope {
        managed_serials.remove(device);
    }
    let discovery = Arc::clone(&config.discovery);
    let filter = DiscoveryFilter {
        managed_serials: managed_serials.clone(),
    };
    let scope = scope.to_owned();
    let deadline = std::time::Instant::now() + config.node_timeout;
    let report = tokio::time::timeout_at(
        deadline.into(),
        tokio::task::spawn_blocking(move || {
            // Keep the slot across token validation and the subsequent full PR read.
            // A timed-out blocking worker still owns it until the device call exits.
            let report = discovery.discover_attached_scope(&filter, &scope, deadline)?;
            Ok::<_, crate::error::TapeError>((report, permit))
        }),
    )
    .await
    .map_err(|_| "复核原带库范围超时".to_owned())?
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())?;
    Ok(report)
}

async fn collect_bounded(
    config: &DiscoverConfig,
    local_scans: &Arc<Semaphore>,
    cluster_scans: &Semaphore,
    include_visibility: bool,
) -> std::result::Result<ClusterDiscoveryResponse, &'static str> {
    // 集群许可覆盖主动发现、sysfs 枚举及两者的汇总。
    let _cluster_permit = cluster_scans
        .try_acquire()
        .map_err(|_| "集群设备发现并发已满，请稍后重试")?;
    let active = collect_active_discovery(config, local_scans, include_visibility);
    if !include_visibility {
        return Ok(active.await.0);
    }
    let ((mut result, managed_changers, serial_hints), (mut visibility, warnings)) =
        tokio::join!(active, collect_visibility(config));
    result.warnings.extend(warnings);
    for (node, paths) in &mut visibility {
        if let Some(hints) = serial_hints.get(node) {
            for path in paths {
                path.reconcile_serial(hints);
            }
        }
    }
    result.visible_changers = aggregate_visible_changers(
        visibility.iter().map(|(id, paths)| (*id, paths.as_slice())),
        managed_changers.as_ref(),
    );
    set_onboard_targets(&mut result, managed_changers.is_some());
    Ok(result)
}

fn set_onboard_targets(_discovery: &mut ClusterDiscoveryResponse, _managed_known: bool) {
    #[cfg(feature = "fdb")]
    if _managed_known {
        use super::onboard::validate_candidate_preflight;

        let preflights: Vec<_> = _discovery
            .candidates
            .iter()
            .map(|candidate| validate_candidate_preflight(_discovery, candidate, None))
            .collect();
        for (candidate, preflight) in _discovery.candidates.iter_mut().zip(preflights) {
            candidate.eligible = preflight.is_ok();
            match preflight {
                Ok(verified) => {
                    candidate.blocking_reasons.clear();
                    _discovery.onboard_targets.push(OnboardTarget {
                        changer_serial: verified.changer_serial,
                        changer_target_port: verified.changer_target_port,
                    });
                }
                Err(failure) => {
                    for reason in failure.blocking_reasons {
                        if !candidate.blocking_reasons.iter().any(|existing| {
                            existing.code == reason.code
                                && existing.device_serial == reason.device_serial
                        }) {
                            candidate.blocking_reasons.push(reason);
                        }
                    }
                }
            }
        }
    }
}

async fn collect_active_discovery(
    config: &DiscoverConfig,
    local_scans: &Arc<Semaphore>,
    include_visibility: bool,
) -> (
    ClusterDiscoveryResponse,
    Option<BTreeSet<String>>,
    BTreeMap<u64, ChangerSerialHints>,
) {
    let mut reports = Vec::new();
    let mut errors = Vec::new();
    let node_id = config.local_node_id;
    let endpoint = config.peers.get(&node_id).cloned();
    let peer_timeout = config.node_timeout + ACTIVE_PEER_TRANSPORT_GRACE;
    let local_deadline = Instant::now() + config.node_timeout;
    let mut scans = tokio::task::JoinSet::new();
    for (&peer, address) in &config.peers {
        if peer != node_id {
            let address = address.clone();
            scans.spawn(async move {
                let report = fetch_peer_discovery(
                    peer,
                    address.clone(),
                    peer_timeout,
                    LOCAL_DISCOVERY_PATH,
                    include_visibility,
                )
                .await?;
                Ok((peer, Some(address), report.report, report.serial_hints))
            });
        }
    }
    let local_permit = local_scans.clone().try_acquire_owned();
    let catalog_skipped = local_permit.is_err() && config.authoritative_managed_inventory.is_some();
    let (managed, managed_changers) = match local_permit {
        Ok(permit) => match config.resolve_managed_inventory(local_deadline).await {
            Ok(managed) => {
                let discovery = Arc::clone(&config.discovery);
                let filter = DiscoveryFilter {
                    managed_serials: managed.devices.clone(),
                };
                scans.spawn(async move {
                    let (report, hints) = run_local_discovery(
                        discovery,
                        filter,
                        local_deadline,
                        permit,
                        include_visibility,
                    )
                    .await
                    .map_err(|(code, message)| NodeDiscoveryError {
                        node_id,
                        endpoint: endpoint.clone(),
                        code: code.to_owned(),
                        message,
                    })?;
                    Ok((node_id, endpoint, report, hints))
                });
                (managed.devices, Some(managed.changers))
            }
            Err(message) => {
                errors.push(NodeDiscoveryError {
                    node_id,
                    endpoint,
                    code: "catalog_unavailable".into(),
                    message,
                });
                ((config.managed_serials)(), None)
            }
        },
        Err(_) => {
            errors.push(NodeDiscoveryError {
                node_id,
                endpoint,
                code: "busy".into(),
                message: "本节点设备发现并发已满".into(),
            });
            let managed = (config.managed_serials)();
            let managed_changers = (!catalog_skipped).then(|| managed.clone());
            (managed, managed_changers)
        }
    };
    let mut serial_hints = BTreeMap::new();
    while let Some(result) = scans.join_next().await {
        match result {
            Ok(Ok((node, endpoint, report, hints))) => {
                reports.push((node, endpoint, report));
                if include_visibility && !hints.is_empty() {
                    serial_hints.insert(node, hints);
                }
            }
            Ok(Err(error)) => errors.push(error),
            Err(join_err) => errors.push(NodeDiscoveryError {
                node_id: 0,
                endpoint: None,
                code: "internal_error".into(),
                message: format!("并发汇总任务异常：{join_err}"),
            }),
        }
    }
    // Completion order is independent of the stable per-node presentation order.
    reports.sort_by_key(|(node, _, _)| *node);
    errors.sort_by_key(|error| error.node_id);
    let invalid_ie: BTreeSet<_> = reports
        .iter()
        .flat_map(|(_, _, report)| &report.changers)
        .filter(|ch| config.shared_ie && ch.paths.iter().any(|path| path.shared_ie_out_of_range))
        .map(|ch| ch.serial.clone())
        .collect();
    let mut result = aggregate_cluster_discovery(reports, errors, &managed);
    for candidate in &mut result.candidates {
        if managed_changers.is_none() {
            candidate.eligible = false;
            candidate.blocking_reasons.push(BlockingReason {
                code: "catalog_unavailable".into(),
                message: "未能核验权威受管清单，无法确认纳管资格".into(),
                device_serial: Some(candidate.changer_serial.clone()),
            });
        }
        if invalid_ie.contains(&candidate.changer_serial) {
            candidate.eligible = false;
            candidate.blocking_reasons.push(BlockingReason {
                code: "shared_ie_range_invalid".into(),
                message: "共享 I/E 地址范围无效，最多支持 256 个槽位".into(),
                device_serial: Some(candidate.changer_serial.clone()),
            });
        }
    }
    (result, managed_changers, serial_hints)
}

async fn collect_visibility(
    config: &DiscoverConfig,
) -> (BTreeMap<u64, Vec<VisibleChangerPath>>, Vec<String>) {
    let mut requests = tokio::task::JoinSet::new();
    for (&node, address) in &config.peers {
        if node == config.local_node_id {
            continue;
        }
        let address = address.clone();
        let timeout = config.node_timeout;
        requests.spawn(async move {
            fetch_peer_discovery(node, address, timeout, LOCAL_VISIBILITY_PATH, false)
                .await
                .map(|response| (node, response.report))
        });
    }
    let mut visibility = BTreeMap::new();
    let mut warnings = BTreeMap::new();
    match local_visibility(config).await {
        Some(paths) => {
            visibility.insert(config.local_node_id, paths);
        }
        None => {
            warnings.insert(config.local_node_id, "本机 sysfs 机械手枚举未完成".into());
        }
    }
    while let Some(result) = requests.join_next().await {
        match result {
            Ok(Ok((node, paths))) => {
                visibility.insert(node, paths);
            }
            Ok(Err(error)) => {
                warnings.insert(
                    error.node_id,
                    format!(
                        "节点 {} sysfs 机械手枚举未完成 [{}]",
                        error.node_id, error.code
                    ),
                );
            }
            Err(error) => {
                warnings.insert(0, format!("sysfs 机械手枚举任务异常中断：{error}"));
            }
        }
    }
    (visibility, warnings.into_values().collect())
}

async fn handle_cluster_discover(State(state): State<Arc<DiscoverState>>) -> Response {
    match collect_bounded(
        &state.config,
        &state.config.local_scans,
        &CLUSTER_DISCOVERY_SCANS,
        true,
    )
    .await
    {
        Ok(response) => plain_json(
            200,
            serde_json::to_value(response).expect("ClusterDiscoveryResponse serializes"),
        ),
        Err(detail) => plain_json(503, json!({"error": "discovery_busy", "detail": detail})),
    }
}

/// 独立启动发现 HTTP 服务（常用于模拟多节点测试或独立只读发现入口）。
pub fn serve_discover(listen: &str, config: DiscoverConfig) -> std::io::Result<()> {
    super::serve_router(listen, discover_router(config))
}

pub(super) fn merge_device_pr(
    serial: &str,
    kind: &str,
    observations: &[&PrObservation],
) -> CandidateDevicePr {
    if observations.is_empty() {
        return CandidateDevicePr {
            serial: serial.to_owned(),
            kind: kind.to_owned(),
            visible: false,
            pr_occupied: false,
            pr_unsupported: false,
            generation: None,
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: None,
        };
    }

    let mut keys = BTreeSet::new();
    let mut holder_key = None;
    let mut holder_type = None;
    let mut generation = None;
    let mut errors = BTreeSet::new();
    let mut pr_occupied = false;
    let mut any_unsupported = false;

    for obs in observations {
        if obs.pr_occupied {
            pr_occupied = true;
        }
        if obs.pr_unsupported {
            any_unsupported = true;
        }
        if generation.is_none() {
            generation = obs.generation;
        }
        for key in &obs.keys {
            keys.insert(key.clone());
        }
        if holder_key.is_none() && obs.holder_key.is_some() {
            holder_key = obs.holder_key.clone();
            holder_type = obs.holder_type;
        }
        if let Some(error) = &obs.error {
            errors.insert(error.as_str());
        }
    }

    CandidateDevicePr {
        serial: serial.to_owned(),
        kind: kind.to_owned(),
        visible: true,
        pr_occupied,
        pr_unsupported: any_unsupported && !pr_occupied,
        generation,
        keys: keys.into_iter().collect(),
        holder_key,
        holder_type,
        error: (!errors.is_empty()).then(|| errors.into_iter().collect::<Vec<_>>().join("；")),
    }
}

/// 跨节点只读发现聚合函数（纯逻辑，无 I/O）。
pub fn aggregate_cluster_discovery(
    mut node_reports: Vec<(u64, Option<String>, NodeDiscoveryReport)>,
    mut node_errors: Vec<NodeDiscoveryError>,
    managed_serials: &BTreeSet<String>,
) -> ClusterDiscoveryResponse {
    node_reports.sort_by_key(|(node_id, _, _)| *node_id);
    node_errors.sort_by_key(|e| e.node_id);

    let scanned_nodes: Vec<u64> = node_reports.iter().map(|(id, _, _)| *id).collect();
    let unresolved_devices: BTreeMap<_, _> = node_reports
        .iter()
        .filter(|(_, _, report)| !report.unresolved_devices.is_empty())
        .map(|(node, _, report)| (*node, report.unresolved_devices.clone()))
        .collect();
    let mut warnings = Vec::new();
    for (node_id, _, report) in &node_reports {
        for w in &report.warnings {
            warnings.push(format!("node {node_id}: {w}"));
        }
    }

    let mut changers_by_serial: BTreeMap<String, Vec<(u64, &DiscoveredChanger)>> = BTreeMap::new();
    let mut drives_by_serial: BTreeMap<String, BTreeMap<u64, &DiscoveredDrive>> = BTreeMap::new();

    for (node_id, _, report) in &node_reports {
        for ch in &report.changers {
            if managed_serials.contains(&ch.serial) {
                continue;
            }
            changers_by_serial
                .entry(ch.serial.clone())
                .or_default()
                .push((*node_id, ch));
        }
        for dr in &report.drives {
            if managed_serials.contains(&dr.serial) {
                continue;
            }
            drives_by_serial
                .entry(dr.serial.clone())
                .or_default()
                .insert(*node_id, dr);
        }
    }

    let mut candidates = Vec::new();
    for (changer_serial, observations) in changers_by_serial {
        let mut vendor = String::new();
        let mut product = String::new();
        let mut revision = String::new();
        let mut drive_set = BTreeSet::new();
        let mut fc_ports = BTreeSet::new();
        let mut any_multipath_ambiguous = false;
        let mut identity_conflict = false;
        let mut dvcid_sets_by_obs: Vec<(u64, BTreeSet<String>)> = Vec::new();
        let mut single_node_dvcid_duplicates: Vec<(u64, Vec<String>)> = Vec::new();
        let mut changer_by_node: BTreeMap<u64, &DiscoveredChanger> = BTreeMap::new();

        for (node_id, ch) in &observations {
            identity_conflict |= ch.identity_conflict
                || (!vendor.is_empty() && !ch.vendor.is_empty() && vendor != ch.vendor)
                || (!product.is_empty() && !ch.product.is_empty() && product != ch.product);
            if vendor.is_empty() && !ch.vendor.is_empty() {
                vendor = ch.vendor.clone();
            }
            if product.is_empty() && !ch.product.is_empty() {
                product = ch.product.clone();
            }
            if revision.is_empty() && !ch.revision.is_empty() {
                revision = ch.revision.clone();
            }
            let has_per_path_dvcid = ch
                .paths
                .iter()
                .any(|p| p.dvcid_drive_serials.is_some() || p.dvcid_error.is_some());
            if has_per_path_dvcid {
                for p in &ch.paths {
                    drive_set.extend(p.observed_dvcid.iter().cloned());
                    if !p.duplicate_dvcid.is_empty() {
                        single_node_dvcid_duplicates
                            .push((*node_id, p.duplicate_dvcid.iter().cloned().collect()));
                    }
                    if let Some(serials) = &p.dvcid_drive_serials {
                        let mut seen = BTreeSet::new();
                        let mut dups = BTreeSet::new();
                        for d in serials {
                            if !seen.insert(d.clone()) {
                                dups.insert(d.clone());
                            }
                            drive_set.insert(d.clone());
                        }
                        if !dups.is_empty() {
                            single_node_dvcid_duplicates
                                .push((*node_id, dups.into_iter().collect()));
                        }
                        dvcid_sets_by_obs.push((*node_id, seen));
                    }
                }
            } else if ch.dvcid_error.is_none() {
                let mut seen = BTreeSet::new();
                let mut dups = BTreeSet::new();
                for d in &ch.dvcid_drive_serials {
                    if !seen.insert(d.clone()) {
                        dups.insert(d.clone());
                    }
                    drive_set.insert(d.clone());
                }
                if !dups.is_empty() {
                    single_node_dvcid_duplicates.push((*node_id, dups.into_iter().collect()));
                }
                dvcid_sets_by_obs.push((*node_id, seen));
            }
            for port in &ch.fc_target_ports {
                fc_ports.insert(port.clone());
            }
            if ch.multipath_ambiguous {
                any_multipath_ambiguous = true;
            }
            changer_by_node.insert(*node_id, *ch);
        }

        let drive_serials: Vec<String> = drive_set.into_iter().collect();
        let changer_target_ports: Vec<String> = fc_ports.into_iter().collect();

        let mut nodes = Vec::new();
        for (node_id, endpoint, report) in &node_reports {
            let ch_opt = changer_by_node.get(node_id).copied();
            let mut visible_drives = Vec::new();
            let mut missing_drives = Vec::new();
            let mut bindable_drives = Vec::new();
            let mut ambiguous_drives = BTreeMap::new();
            for ds in &drive_serials {
                if let Some(dr) = drives_by_serial.get(ds).and_then(|m| m.get(node_id)) {
                    visible_drives.push(ds.clone());
                    match evaluate_drive_path_binding(dr.paths.len()) {
                        DrivePathBinding::Unique(_)
                            if !dr.vendor.trim().is_empty()
                                && !dr.product.trim().is_empty()
                                && path_transport_ready(&dr.paths[0])
                                && !report.unresolved_devices.iter().any(|path| {
                                    path.may_match(&DynamicDeviceSpec::drive(ds.clone()))
                                }) =>
                        {
                            bindable_drives.push(ds.clone())
                        }
                        DrivePathBinding::Unique(_) => {}
                        DrivePathBinding::Ambiguous { path_count } => {
                            ambiguous_drives.insert(ds.clone(), path_count);
                        }
                        DrivePathBinding::NotFound => {}
                    }
                } else {
                    missing_drives.push(ds.clone());
                }
            }
            let (
                changer_paths,
                node_fc_ports,
                fc_port_path_counts,
                fc_port_error_paths,
                changer_path_details,
                multipath_ambiguous,
                dvcid_error,
            ) = match ch_opt {
                Some(ch) => {
                    let counts = if !ch.fc_port_path_counts.is_empty() {
                        ch.fc_port_path_counts.clone()
                    } else {
                        let mut derived = BTreeMap::new();
                        for p in &ch.paths {
                            if let Some(port) = &p.fc_target_port {
                                *derived.entry(port.clone()).or_insert(0) += 1;
                            }
                        }
                        derived
                    };
                    let port_errors = ch
                        .paths
                        .iter()
                        .filter(|p| p.fc_target_port_error.is_some())
                        .count();
                    let details = ch
                        .paths
                        .iter()
                        .map(|p| CandidateChangerPath {
                            fc_nexus: p.fc_nexus,
                            observed_drive_count: p.observed_drive_count,
                            dvcid_unavailable: p.dvcid_unavailable,
                            pr_unavailable: p.pr_unavailable,
                            device_path: p.device_path.clone(),
                            fc_target_port: p.fc_target_port.clone(),
                            fc_target_port_error: p.fc_target_port_error.clone(),
                            dvcid_drive_serials: p.dvcid_drive_serials.clone(),
                            observed_dvcid: if p.dvcid_error.is_some() {
                                p.observed_dvcid.clone()
                            } else {
                                BTreeSet::new()
                            },
                            loaded_drive_serials: p.loaded_drive_serials.clone(),
                            dvcid_error: p.dvcid_error.clone(),
                            pr: p.pr.clone(),
                        })
                        .collect();
                    (
                        ch.paths.iter().map(|p| p.device_path.clone()).collect(),
                        ch.fc_target_ports.clone(),
                        counts,
                        port_errors,
                        details,
                        ch.multipath_ambiguous,
                        ch.dvcid_error.clone(),
                    )
                }
                None => (
                    Vec::new(),
                    Vec::new(),
                    BTreeMap::new(),
                    0,
                    Vec::new(),
                    false,
                    None,
                ),
            };
            nodes.push(CandidateNodeVisibility {
                node_id: *node_id,
                endpoint: endpoint.clone(),
                changer_visible: ch_opt.is_some(),
                changer_paths,
                changer_target_ports: node_fc_ports,
                fc_port_path_counts,
                fc_port_error_paths,
                changer_path_details,
                multipath_ambiguous,
                visible_drives,
                missing_drives,
                bindable_drives,
                ambiguous_drives,
                dvcid_error,
            });
        }

        let fc_evidence = ChangerFcEvidence::collect(
            &changer_serial,
            &drive_serials,
            &changer_target_ports,
            &nodes,
            &unresolved_devices,
            false,
            false,
        );
        let first_dvcid_error = nodes.iter().find_map(|node| {
            let faults: Vec<_> = node
                .changer_path_details
                .iter()
                .filter(|path| path.dvcid_error.is_some())
                .collect();
            if faults.is_empty() {
                node.dvcid_error.as_ref()
            } else {
                faults
                    .into_iter()
                    .find(|path| !fc_evidence.covers_dvcid_error(node.node_id, path))
                    .and_then(|path| path.dvcid_error.as_ref())
            }
        });

        let mut pr_status = Vec::new();
        let changer_pr_obs: Vec<&PrObservation> =
            observations.iter().map(|(_, ch)| &ch.pr).collect();
        let mut changer_pr = merge_device_pr(&changer_serial, "changer", &changer_pr_obs);
        if changer_pr.error.is_some()
            && observations.iter().all(|(id, changer)| {
                changer.pr.error.is_none()
                    || nodes
                        .iter()
                        .find(|node| node.node_id == *id)
                        .is_some_and(|node| {
                            node.changer_path_details
                                .iter()
                                .any(|path| fc_evidence.covers_pr_error(*id, path))
                                && node.changer_path_details.iter().all(|path| {
                                    path.pr.as_ref().is_some_and(|pr| pr.error.is_none())
                                        || fc_evidence.covers_pr_error(*id, path)
                                })
                        })
            })
        {
            changer_pr.error = None;
            changer_pr.pr_unsupported |= !changer_pr.pr_occupied
                && nodes
                    .iter()
                    .flat_map(|node| &node.changer_path_details)
                    .any(|path| path.pr.as_ref().is_some_and(|pr| pr.pr_unsupported));
        }
        pr_status.push(changer_pr);

        for ds in &drive_serials {
            let obs: Vec<&PrObservation> = drives_by_serial
                .get(ds)
                .map(|m| m.values().map(|d| &d.pr).collect())
                .unwrap_or_default();
            pr_status.push(merge_device_pr(ds, "drive", &obs));
        }

        let mut blocking_reasons = Vec::new();
        if conflicting_rtpi(observations.iter().flat_map(|(_, ch)| &ch.paths)) {
            blocking_reasons.push(BlockingReason {
                code: "changer_rtpi_conflict".into(),
                message: format!("机械手 {changer_serial} 的 WWPN 与 RTPI 映射冲突"),
                device_serial: Some(changer_serial.clone()),
            });
        }
        for serial in &drive_serials {
            let Some(copies) = drives_by_serial.get(serial) else {
                continue;
            };
            // FC rebinding needs attribution for every already registered drive.
            // A non-FC path cannot provide that proof via FCP TransportID.
            if !changer_target_ports.is_empty() && copies.values().any(|drive|
                matches!(drive.paths.as_slice(),[path] if path.fc_target_port.is_none()
                    && path.fc_target_port_error.is_none() && path.fc_nexus.is_none() && !path.pr_unavailable)) {
                blocking_reasons.push(BlockingReason{
                    code:"drive_fc_nexus_missing".into(),
                    message:format!("FC 机械手换绑需要驱动器 {serial} 的 FC 注册归属证据，不支持混合传输"),
                    device_serial:Some(serial.clone()),
                });
            }
            if conflicting_rtpi(copies.values().flat_map(|drive| &drive.paths)) {
                blocking_reasons.push(BlockingReason {
                    code: "drive_rtpi_conflict".into(),
                    message: format!("驱动器 {serial} 的 WWPN 与 RTPI 映射冲突"),
                    device_serial: Some(serial.clone()),
                });
            }
            if conflicting_drive_identity(
                copies.values().copied(),
                observations
                    .iter()
                    .flat_map(|(_, ch)| &ch.paths)
                    .filter_map(|p| p.dvcid_models.get(serial)),
            ) {
                blocking_reasons.push(BlockingReason {
                    code: "drive_identity_conflict".into(),
                    message: format!("序列号 {serial} 的驱动器路径报告了不同的厂商或型号"),
                    device_serial: Some(serial.clone()),
                });
            }
        }
        if identity_conflict {
            blocking_reasons.push(BlockingReason {
                code: "changer_identity_conflict".into(),
                message: format!("序列号 {changer_serial} 的机械手路径报告了不同的厂商或型号"),
                device_serial: Some(changer_serial.clone()),
            });
        }
        if observations
            .iter()
            .flat_map(|(_, c)| &c.paths)
            .any(|p| p.unconfirmed_dte)
        {
            blocking_reasons.push(BlockingReason {
                code: "drive_occupancy_unknown".into(),
                message: format!(
                    "机械手 {changer_serial} 的驱动器元素异常、已禁用或状态不明，无法确认完整库存"
                ),
                device_serial: Some(changer_serial.clone()),
            });
        }
        let mut has_dvcid_blocker = false;
        if let Some(err) = first_dvcid_error {
            has_dvcid_blocker = true;
            blocking_reasons.push(BlockingReason {
                code: "dvcid_failed".into(),
                message: format!("机械手 {changer_serial} 读取 DVCID 驱动器列表失败：{err}"),
                device_serial: Some(changer_serial.clone()),
            });
        }
        for (node_id, dups) in single_node_dvcid_duplicates {
            has_dvcid_blocker = true;
            blocking_reasons.push(BlockingReason {
                code: "dvcid_duplicate_serial".into(),
                message: format!(
                    "机械手 {changer_serial} 在节点 {node_id} 报告了重复的 DVCID 驱动器序列号：{dups:?}"
                ),
                device_serial: Some(changer_serial.clone()),
            });
        }
        if let Some((first_node, first_set)) = dvcid_sets_by_obs.first() {
            let mut conflict_nodes = BTreeSet::new();
            let mut diff_serials = BTreeSet::new();
            for (other_node, other_set) in dvcid_sets_by_obs.iter().skip(1) {
                if other_set != first_set {
                    conflict_nodes.insert(*first_node);
                    conflict_nodes.insert(*other_node);
                    for s in first_set.symmetric_difference(other_set) {
                        diff_serials.insert(s.clone());
                    }
                }
            }
            // A failed slot/barcode check cannot erase a positive DTE
            // identification. Incomplete paths may omit drives but cannot
            // introduce devices outside a complete control path's scope.
            for (node, changer) in &observations {
                for path in &changer.paths {
                    for serial in path.observed_dvcid.difference(first_set) {
                        conflict_nodes.extend([*first_node, *node]);
                        diff_serials.insert(serial.clone());
                    }
                }
            }
            let conflicting_counts: Vec<_> = nodes
                .iter()
                .flat_map(|node| {
                    node.changer_path_details.iter().filter_map(|path| {
                        path.observed_drive_count
                            .filter(|&count| usize::from(count) != first_set.len())
                            .map(|count| format!("{} {}={count}", node.node_id, path.device_path))
                    })
                })
                .collect();
            if !conflicting_counts.is_empty() {
                has_dvcid_blocker = true;
                blocking_reasons.push(BlockingReason {
                    code: "dvcid_mismatch".into(),
                    message: format!(
                        "机械手 {changer_serial} 的路径报告驱动器数量与已核验的 {} 台不符（{}）",
                        first_set.len(),
                        conflicting_counts.join(", ")
                    ),
                    device_serial: Some(changer_serial.clone()),
                });
            }
            if !conflict_nodes.is_empty() {
                has_dvcid_blocker = true;
                let node_list: Vec<String> =
                    conflict_nodes.into_iter().map(|n| n.to_string()).collect();
                let diff_list: Vec<String> = diff_serials.into_iter().collect();
                blocking_reasons.push(BlockingReason {
                    code: "dvcid_mismatch".into(),
                    message: format!(
                        "机械手 {changer_serial} 在不同节点或路径读取的 DVCID 驱动器集合不一致（冲突节点：[{}]，差异驱动器：[{}]）",
                        node_list.join(", "),
                        diff_list.join(", ")
                    ),
                    device_serial: Some(changer_serial.clone()),
                });
            }
        }
        if drive_serials.is_empty() && !has_dvcid_blocker {
            blocking_reasons.push(BlockingReason {
                code: "no_drives_found".into(),
                message: format!("机械手 {changer_serial} 未通过 DVCID 报告任何关联驱动器"),
                device_serial: Some(changer_serial.clone()),
            });
        }

        let has_multipath = changer_target_ports.len() > 1 || any_multipath_ambiguous;
        let selected_port = if has_multipath {
            fc_evidence.automatic_port(&drive_serials, &nodes)
        } else {
            changer_target_ports.first().map(String::as_str)
        };
        if !changer_target_ports.is_empty()
            && !changer_target_ports
                .iter()
                .any(|port| nodes.iter().any(|n| n.has_nexus(port)))
        {
            blocking_reasons.push(BlockingReason {
                code: "changer_fc_nexus_missing".into(),
                message: format!("机械手 {changer_serial} 缺少可核验的 FC initiator、WWPN 或 RTPI"),
                device_serial: Some(changer_serial.clone()),
            });
        }
        if has_multipath && selected_port.is_none() {
            blocking_reasons.push(BlockingReason {
                code: "changer_multipath_ambiguous".into(),
                message: format!(
                    "机械手 {changer_serial} 存在多条控制路径，无法以现有证据自动选定 FC 目标端口"
                ),
                device_serial: Some(changer_serial.clone()),
            });
        }

        let scope =
            DynamicDeviceSpec::changer(changer_serial.clone(), selected_port.map(str::to_owned));
        let changer_has_unresolved_path = nodes
            .iter()
            .any(|n| n.changer_visible && n.unresolved_path(&unresolved_devices, &scope).is_some());
        let any_node_port_error = nodes
            .iter()
            .any(|n| n.changer_visible && n.fc_port_error_paths > 0);
        let any_node_uniquely_binds_changer = nodes.iter().filter(|n| n.changer_visible).any(|n| {
            n.unresolved_path(&unresolved_devices, &scope).is_none()
                && n.binds_changer(selected_port)
        });
        if changer_has_unresolved_path && !any_node_uniquely_binds_changer {
            blocking_reasons.push(BlockingReason {
                code: "changer_identity_unresolved".into(),
                message: format!(
                    "机械手 {changer_serial} 存在身份未确认的可能路径，且无在线节点可唯一绑定"
                ),
                device_serial: Some(changer_serial.clone()),
            });
        }
        if any_node_port_error && !any_node_uniquely_binds_changer {
            blocking_reasons.push(BlockingReason {
                code: "changer_fc_port_error".into(),
                message: format!(
                    "机械手 {changer_serial} 存在 FC 目标端口读取失败的路径，且无任何在线节点可唯一绑定控制路径"
                ),
                device_serial: Some(changer_serial.clone()),
            });
        }

        for ds in &drive_serials {
            if managed_serials.contains(ds) {
                blocking_reasons.push(BlockingReason {
                    code: "drive_already_managed".into(),
                    message: format!("驱动器 {ds} 已被本集群其他带库纳管"),
                    device_serial: Some(ds.clone()),
                });
            } else if !drives_by_serial.get(ds).is_some_and(|m| !m.is_empty()) {
                blocking_reasons.push(BlockingReason {
                    code: "drive_not_visible".into(),
                    message: format!("驱动器 {ds} 在全集群在线节点均不可见"),
                    device_serial: Some(ds.clone()),
                });
            } else if !nodes.iter().any(|n| n.bindable_drives.contains(ds)) {
                if drives_by_serial[ds].values().any(|drive| {
                    drive.paths.len() == 1
                        && (drive.vendor.trim().is_empty() || drive.product.trim().is_empty())
                }) {
                    blocking_reasons.push(BlockingReason {
                        code: "device_model_incomplete".into(),
                        message: format!("驱动器 {ds} 缺少可直接核验的厂商或型号"),
                        device_serial: Some(ds.clone()),
                    });
                    continue;
                }
                if drives_by_serial[ds]
                    .values()
                    .any(|drive| drive.paths.len() == 1 && !path_transport_ready(&drive.paths[0]))
                {
                    blocking_reasons.push(BlockingReason {
                        code: "drive_fc_nexus_missing".into(),
                        message: format!("驱动器 {ds} 缺少可唯一绑定的完整 FC 发令路径"),
                        device_serial: Some(ds.clone()),
                    });
                    continue;
                }
                let scope = DynamicDeviceSpec::drive(ds.clone());
                if let Some(path) = nodes
                    .iter()
                    .filter(|n| n.visible_drives.contains(ds))
                    .find_map(|n| n.unresolved_path(&unresolved_devices, &scope))
                {
                    blocking_reasons.push(BlockingReason {
                        code: "drive_identity_unresolved".into(),
                        message: format!(
                            "驱动器 {ds} 存在身份未确认的可能路径 {path}，且无在线节点可唯一绑定"
                        ),
                        device_serial: Some(ds.clone()),
                    });
                    continue;
                }
                blocking_reasons.push(BlockingReason {
                    code: "drive_path_ambiguous".into(),
                    message: format!(
                        "驱动器 {ds} 在所有可见节点均存在多条重复路径歧义，无法唯一绑定"
                    ),
                    device_serial: Some(ds.clone()),
                });
            }
        }

        for pr in &pr_status {
            if pr.pr_occupied {
                blocking_reasons.push(BlockingReason {
                    code: "pr_occupied".into(),
                    message: format!("设备 {} 存在外部持久预留（PR）占用", pr.serial),
                    device_serial: Some(pr.serial.clone()),
                });
            } else if pr.pr_unsupported {
                blocking_reasons.push(BlockingReason {
                    code: "pr_unsupported".into(),
                    message: format!(
                        "设备 {} 不支持 PERSISTENT RESERVE IN，无法确认其 PR 状态{}",
                        pr.serial,
                        pr.error
                            .as_ref()
                            .map(|e| format!("（{e}）"))
                            .unwrap_or_default()
                    ),
                    device_serial: Some(pr.serial.clone()),
                });
            } else if let Some(err) = &pr.error {
                blocking_reasons.push(BlockingReason {
                    code: "pr_probe_error".into(),
                    message: format!("设备 {} PR 状态探测失败：{err}", pr.serial),
                    device_serial: Some(pr.serial.clone()),
                });
            }
        }

        if !drive_serials.is_empty()
            && let Err(error) =
                crate::library::validate_onboard_scope(&changer_serial, &drive_serials)
        {
            blocking_reasons.push(BlockingReason {
                code: "invalid_device_scope".into(),
                message: error.to_string(),
                device_serial: Some(changer_serial.clone()),
            });
        }
        let mut device_models =
            BTreeMap::from([(changer_serial.clone(), (vendor.clone(), product.clone()))]);
        for ds in &drive_serials {
            if let Some(model) = observations
                .iter()
                .flat_map(|(_, ch)| &ch.paths)
                .find_map(|p| p.dvcid_models.get(ds))
                .cloned()
                .or_else(|| {
                    drives_by_serial
                        .get(ds)?
                        .values()
                        .find(|d| !d.vendor.is_empty() && !d.product.is_empty())
                        .map(|d| (d.vendor.clone(), d.product.clone()))
                })
            {
                device_models.insert(ds.clone(), model);
            }
        }
        for id in std::iter::once(&changer_serial).chain(&drive_serials) {
            if device_models
                .get(id)
                .is_some_and(|(v, p)| v.trim().is_empty() || p.trim().is_empty())
                || (!device_models.contains_key(id) && drives_by_serial.contains_key(id))
            {
                blocking_reasons.push(BlockingReason {
                    code: "device_model_incomplete".into(),
                    message: format!("设备 {id} 缺少完整厂商或型号"),
                    device_serial: Some(id.clone()),
                });
            }
        }
        let eligible = blocking_reasons.is_empty();
        candidates.push(CandidateLibrary {
            device_models,
            changer_serial,
            vendor,
            product,
            revision,
            drive_serials,
            changer_target_ports,
            nodes,
            pr_status,
            eligible,
            blocking_reasons,
        });
    }

    // Each candidate already contains the union of its positive DVCID
    // observations, deduplicated across paths and nodes of the same robot.
    // A robot claiming its own serial is invalid_device_scope, not a second library.
    let mut claims = BTreeMap::new();
    for candidate in &candidates {
        for drive in std::iter::once(&candidate.changer_serial).chain(
            candidate
                .drive_serials
                .iter()
                .filter(|s| *s != &candidate.changer_serial),
        ) {
            *claims.entry(drive.clone()).or_insert(0usize) += 1;
        }
    }
    for candidate in &mut candidates {
        for drive in std::iter::once(&candidate.changer_serial).chain(
            candidate
                .drive_serials
                .iter()
                .filter(|s| *s != &candidate.changer_serial),
        ) {
            if claims[drive] > 1 {
                candidate.eligible = false;
                candidate.blocking_reasons.push(BlockingReason {
                    code: "drive_claimed_by_multiple_changers".into(),
                    message: format!("多个机械手或驱动器同时声明设备序列号 {drive}"),
                    device_serial: Some(drive.clone()),
                });
            }
        }
    }

    ClusterDiscoveryResponse {
        candidates,
        visible_changers: Vec::new(),
        onboard_targets: Vec::new(),
        node_errors,
        scanned_nodes,
        unresolved_devices,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::discovery::DiscoveredDevicePath;

    fn clear_pr() -> PrObservation {
        PrObservation {
            probe_skipped: false,
            pr_occupied: false,
            pr_unsupported: false,
            generation: Some(1),
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: None,
        }
    }

    fn occupied_pr(key: &str) -> PrObservation {
        PrObservation {
            probe_skipped: false,
            pr_occupied: true,
            pr_unsupported: false,
            generation: Some(7),
            keys: vec![key.to_owned()],
            holder_key: Some(key.to_owned()),
            holder_type: Some(0x03),
            error: None,
        }
    }

    fn changer(
        serial: &str,
        paths: Vec<(&str, Option<&str>)>,
        drives: Vec<&str>,
        pr: PrObservation,
    ) -> DiscoveredChanger {
        let drive_vec: Vec<String> = drives.into_iter().map(str::to_owned).collect();
        let dev_paths: Vec<DiscoveredDevicePath> = paths
            .iter()
            .map(|(p, port)| DiscoveredDevicePath {
                fc_nexus: Some((1, 1)),
                unconfirmed_dte: false,
                dvcid_models: Default::default(),
                observed_dvcid: Default::default(),
                duplicate_dvcid: Default::default(),
                observed_drive_count: None,
                shared_ie_out_of_range: false,
                dvcid_unavailable: false,
                pr_unavailable: false,
                device_path: (*p).to_owned(),
                fc_target_port: port.map(str::to_owned),
                fc_target_port_error: None,
                pr: Some(pr.clone()),
                dvcid_drive_serials: Some(drive_vec.clone()),
                loaded_drive_serials: Some(Vec::new()),
                dvcid_error: None,
            })
            .collect();
        let fc_ports: Vec<String> = paths
            .iter()
            .filter_map(|(_, port)| port.map(str::to_owned))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut fc_port_path_counts = BTreeMap::new();
        for p in &dev_paths {
            if let Some(port) = &p.fc_target_port {
                *fc_port_path_counts.entry(port.clone()).or_insert(0) += 1;
            }
        }
        let multipath_ambiguous = fc_ports.len() > 1 || dev_paths.len() > 1;
        DiscoveredChanger {
            serial: serial.to_owned(),
            vendor: "IBM".to_owned(),
            product: "03592E08".to_owned(),
            revision: "1.0".to_owned(),
            identity_conflict: false,
            paths: dev_paths,
            fc_target_ports: fc_ports,
            fc_port_path_counts,
            multipath_ambiguous,
            dvcid_drive_serials: drive_vec,
            dvcid_error: None,
            pr,
        }
    }

    fn drive(serial: &str, path: &str, pr: PrObservation) -> DiscoveredDrive {
        DiscoveredDrive {
            identity_conflict: false,
            serial: serial.to_owned(),
            vendor: "IBM".to_owned(),
            product: "ULTRIUM-HH8".to_owned(),
            revision: "N9M0".to_owned(),
            paths: vec![DiscoveredDevicePath {
                fc_nexus: Some((1, 1)),
                unconfirmed_dte: false,
                dvcid_models: Default::default(),
                observed_dvcid: Default::default(),
                duplicate_dvcid: Default::default(),
                observed_drive_count: None,
                shared_ie_out_of_range: false,
                dvcid_unavailable: false,
                pr_unavailable: false,
                device_path: path.to_owned(),
                fc_target_port: None,
                fc_target_port_error: None,
                pr: Some(pr.clone()),
                dvcid_drive_serials: None,
                loaded_drive_serials: Some(Vec::new()),
                dvcid_error: None,
            }],
            fc_target_ports: Vec::new(),
            multipath_ambiguous: false,
            pr,
        }
    }

    #[test]
    fn verified_fc_identity_links_a_serialless_visible_changer_to_its_candidate() {
        let port = "0x500308c4431f5001";
        let visible = |dev: &str, lun| VisibleChangerPath {
            device_path: dev.into(),
            serial: None,
            serial_conflict: false,
            serial_invalidated: false,
            identity: None,
            vendor: "QUANTUM".into(),
            product: "Scalar i3-i6".into(),
            fc_target_port: Some(port.into()),
            lun: Some(lun),
        };
        let node1 = [VisibleChangerPath {
            serial: Some("QTM-LIB-123".into()),
            ..visible("/dev/sg7", 1)
        }];
        let node2 = [
            visible("/dev/sg3", 1),
            visible("/dev/sg9", 2),
            VisibleChangerPath {
                serial_conflict: true,
                ..visible("/dev/sg11", 1)
            },
        ];
        let changers = aggregate_visible_changers(
            [(1, node1.as_slice()), (2, node2.as_slice())].into_iter(),
            Some(&BTreeSet::new()),
        );
        assert_eq!(changers.len(), 3);
        assert_eq!(changers[0].changer_serial.as_deref(), Some("QTM-LIB-123"));
        assert_eq!(changers[0].paths[&2][0].device_path, "/dev/sg3");
        assert_eq!(changers[1].changer_serial, None);
        assert_eq!(changers[1].paths[&2][0].device_path, "/dev/sg9");
        assert_eq!(changers[2].changer_serial, None);
        assert!(changers[2].serial_conflict);
    }

    #[test]
    fn managed_status_uses_the_authoritative_changer_serials() {
        let paths = [VisibleChangerPath {
            device_path: "/dev/sg7".into(),
            serial: Some("SERIAL".into()),
            serial_conflict: false,
            serial_invalidated: false,
            identity: None,
            vendor: "QUANTUM".into(),
            product: "Scalar i3-i6".into(),
            fc_target_port: None,
            lun: Some(1),
        }];
        let managed_changers = BTreeSet::from(["SERIAL".into()]);
        for (registered_changers, expected) in [
            (Some(&managed_changers), Some(true)),
            (Some(&BTreeSet::new()), Some(false)),
            (None, None),
        ] {
            let changers = aggregate_visible_changers(
                [(1, paths.as_slice())].into_iter(),
                registered_changers,
            );
            assert_eq!(changers[0].managed, expected);
        }
    }

    #[test]
    fn incomplete_drive_model_cannot_drop_known_vendor() {
        let mut d = drive("D", "/dev/sg2", clear_pr());
        d.product.clear();
        let report = NodeDiscoveryReport {
            changers: vec![changer(
                "C",
                vec![("/dev/sg1", None)],
                vec!["D"],
                clear_pr(),
            )],
            drives: vec![d],
            ..Default::default()
        };
        let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
        assert!(!result.candidates[0].eligible);
    }

    #[test]
    fn reject_cross_role_claims() {
        let report = NodeDiscoveryReport {
            changers: vec![
                changer("MAIN", vec![("a", None)], vec!["D1"], clear_pr()),
                changer("D1", vec![("b", None)], vec!["D2"], clear_pr()),
            ],
            drives: vec![drive("D1", "d1", clear_pr()), drive("D2", "d2", clear_pr())],
            ..Default::default()
        };
        let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
        assert_eq!(result.candidates.len(), 2);
        for c in result.candidates {
            assert!(
                c.blocking_reasons
                    .iter()
                    .any(|r| r.code == "drive_claimed_by_multiple_changers"),
                "{c:?}"
            );
        }
    }

    #[test]
    fn reject_split_changer_qualification() {
        let port = "0x500507630f001111";
        let mut report = NodeDiscoveryReport {
            changers: vec![changer(
                "MAIN",
                vec![("a", Some(port))],
                vec!["D1"],
                clear_pr(),
            )],
            drives: vec![drive("D1", "d1", clear_pr())],
            ..Default::default()
        };
        let mut invalid = report.clone();
        invalid.changers[0].paths[0].fc_nexus = None;
        report.unresolved_devices.push(UnresolvedDevicePath {
            device_path: "alias".into(),
            peripheral_type: Some(8),
            fc_target_port: Ok(Some(port.into())),
        });
        let r = aggregate_cluster_discovery(
            vec![(1, None, report), (2, None, invalid)],
            vec![],
            &BTreeSet::new(),
        );
        assert!(
            r.candidates[0]
                .blocking_reasons
                .iter()
                .any(|r| r.code == "changer_identity_unresolved"),
            "{r:?}"
        );
    }

    #[test]
    #[cfg(feature = "fdb")]
    fn explicit_port_rejects_duplicate_elsewhere() {
        let port = "0x500507630f001111";
        let mut c = changer(
            "MAIN",
            vec![("a", Some(port)), ("b", Some("0x500507630f002222"))],
            vec!["D1", "D2"],
            clear_pr(),
        );
        c.paths[1].fc_nexus = Some((1, 2));
        c.paths[1].dvcid_drive_serials = None;
        c.paths[1].duplicate_dvcid.insert("D1".into());
        c.paths[1].dvcid_error = Some("duplicate".into());
        c.paths[1].observed_drive_count = Some(2);
        c.paths[1].observed_dvcid.insert("D1".into());
        let report = NodeDiscoveryReport {
            changers: vec![c],
            drives: vec![drive("D1", "d1", clear_pr()), drive("D2", "d2", clear_pr())],
            ..Default::default()
        };
        let r = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
        let error =
            crate::daemon::http::onboard::validate_preflight(&r, "MAIN", Some(port)).unwrap_err();
        assert!(
            error
                .blocking_reasons
                .iter()
                .any(|r| r.code == "dvcid_duplicate_serial"),
            "{:?}",
            error.blocking_reasons
        );
    }

    #[test]
    fn discovery_and_onboard_reject_invalid_device_scopes() {
        let many: Vec<_> = (0..65).map(|i| format!("DRIVE-{i}")).collect();
        for (serial, drives) in [
            ("LIB.01", vec!["DRV-1"]),
            ("LIB-01", vec!["LIB-01"]),
            ("LIB-02", many.iter().map(String::as_str).collect()),
        ] {
            let port = "0x500507630f001111";
            let report = NodeDiscoveryReport {
                changers: vec![changer(
                    serial,
                    vec![("/dev/sg1", Some(port))],
                    drives.clone(),
                    clear_pr(),
                )],
                drives: drives
                    .iter()
                    .enumerate()
                    .map(|(i, serial)| drive(serial, &format!("/dev/sg{}", i + 2), clear_pr()))
                    .collect(),
                ..Default::default()
            };
            let result =
                aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
            let candidate = &result.candidates[0];
            assert!(!candidate.eligible, "{candidate:?}");
            assert!(
                candidate
                    .blocking_reasons
                    .iter()
                    .any(|reason| reason.code == "invalid_device_scope")
            );
            #[cfg(feature = "fdb")]
            {
                let error =
                    crate::daemon::http::onboard::validate_preflight(&result, serial, Some(port))
                        .unwrap_err();
                assert!(
                    error
                        .blocking_reasons
                        .iter()
                        .any(|reason| reason.code == "invalid_device_scope")
                );
            }
        }
    }

    #[test]
    fn unresolved_path_evidence_is_shared_across_candidates() {
        let mut report = NodeDiscoveryReport {
            changers: Vec::new(),
            drives: Vec::new(),
            skipped_managed_serials: Vec::new(),
            unresolved_devices: (0..256)
                .map(|n| UnresolvedDevicePath {
                    device_path: format!("/dev/sg{n}"),
                    peripheral_type: Some(1),
                    fc_target_port: Ok(None),
                })
                .collect(),
            warnings: Vec::new(),
        };
        for n in 0..128 {
            let changer_id = format!("CH-{n:03}");
            let drive_id = format!("DR-{n:03}");
            report.changers.push(changer(
                &changer_id,
                vec![("/dev/sg256", None)],
                vec![&drive_id],
                clear_pr(),
            ));
            report
                .drives
                .push(drive(&drive_id, "/dev/sg257", clear_pr()));
        }
        let discovery =
            aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
        let wire = serde_json::to_vec(&discovery).unwrap();
        assert!(wire.len() < 2 * 1024 * 1024, "{}", wire.len());
        let round_trip: ClusterDiscoveryResponse = serde_json::from_slice(&wire).unwrap();
        assert_eq!(round_trip.candidates.len(), 128);
        assert_eq!(round_trip.unresolved_devices[&1].len(), 256);
        assert!(
            round_trip
                .candidates
                .iter()
                .all(|candidate| !candidate.eligible)
        );
        #[cfg(feature = "fdb")]
        {
            let failure =
                crate::daemon::http::onboard::validate_preflight(&round_trip, "CH-000", None)
                    .unwrap_err();
            assert!(
                failure
                    .blocking_reasons
                    .iter()
                    .any(|reason| reason.code == "drive_identity_unresolved")
            );
        }
    }

    #[test]
    fn aggregates_multi_node_full_discovery_and_excludes_managed_libraries() {
        let n1 = NodeDiscoveryReport {
            changers: vec![
                changer(
                    "CH-CAND",
                    vec![("/dev/sg1", Some("0x500507630f001111"))],
                    vec!["DR-1", "DR-2"],
                    clear_pr(),
                ),
                changer(
                    "CH-MANAGED",
                    vec![("/dev/sg9", None)],
                    vec!["DR-9"],
                    clear_pr(),
                ),
            ],
            drives: vec![
                drive("DR-1", "/dev/sg2", clear_pr()),
                drive("DR-2", "/dev/sg3", clear_pr()),
                drive("DR-9", "/dev/sg10", clear_pr()),
            ],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let n2 = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-CAND",
                vec![("/dev/sg4", Some("0x500507630f001111"))],
                vec!["DR-1", "DR-2"],
                clear_pr(),
            )],
            drives: vec![
                drive("DR-1", "/dev/sg5", clear_pr()),
                drive("DR-2", "/dev/sg6", clear_pr()),
            ],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };

        let managed: BTreeSet<String> = ["CH-MANAGED".to_owned()].into_iter().collect();
        let res = aggregate_cluster_discovery(
            vec![
                (1, Some("127.0.0.1:7401".into()), n1),
                (2, Some("127.0.0.1:7402".into()), n2),
            ],
            Vec::new(),
            &managed,
        );

        assert_eq!(res.scanned_nodes, vec![1, 2]);
        assert!(res.node_errors.is_empty());
        assert_eq!(res.candidates.len(), 1);
        let cand = &res.candidates[0];
        assert_eq!(cand.changer_serial, "CH-CAND");
        assert_eq!(cand.vendor, "IBM");
        assert_eq!(cand.product, "03592E08");
        assert_eq!(cand.drive_serials, vec!["DR-1", "DR-2"]);
        assert_eq!(cand.changer_target_ports, vec!["0x500507630f001111"]);
        assert_eq!(cand.nodes.len(), 2);
        assert!(cand.nodes[0].changer_visible);
        assert_eq!(cand.nodes[0].visible_drives, vec!["DR-1", "DR-2"]);
        assert!(cand.nodes[0].missing_drives.is_empty());
        assert!(cand.eligible);
        assert!(cand.blocking_reasons.is_empty());
        assert_eq!(cand.pr_status.len(), 3);
        assert!(cand.pr_status.iter().all(|p| p.visible && !p.pr_occupied));
    }

    #[test]
    fn partial_visibility_is_eligible_when_every_device_seen_by_at_least_one_node() {
        let n1 = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-PARTIAL",
                vec![("/dev/sg1", Some("0x500507630f002222"))],
                vec!["DR-A", "DR-B"],
                clear_pr(),
            )],
            drives: vec![drive("DR-A", "/dev/sg2", clear_pr())],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let n2 = NodeDiscoveryReport {
            changers: Vec::new(),
            drives: vec![drive("DR-B", "/dev/sg5", clear_pr())],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };

        let n3 = NodeDiscoveryReport {
            changers: Vec::new(),
            drives: Vec::new(),
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };

        let res = aggregate_cluster_discovery(
            vec![(1, None, n1), (2, None, n2), (3, None, n3)],
            Vec::new(),
            &BTreeSet::new(),
        );
        assert_eq!(res.candidates.len(), 1);
        let cand = &res.candidates[0];
        assert!(cand.eligible, "blocking: {:?}", cand.blocking_reasons);
        assert_eq!(cand.nodes.len(), 3);
        assert!(cand.nodes[0].changer_visible);
        assert_eq!(cand.nodes[0].visible_drives, vec!["DR-A"]);
        assert_eq!(cand.nodes[0].missing_drives, vec!["DR-B"]);
        assert!(!cand.nodes[1].changer_visible);
        assert_eq!(cand.nodes[1].visible_drives, vec!["DR-B"]);
        assert_eq!(cand.nodes[1].missing_drives, vec!["DR-A"]);
        assert_eq!(cand.nodes[2].node_id, 3);
        assert!(!cand.nodes[2].changer_visible);
        assert!(cand.nodes[2].visible_drives.is_empty());
        assert_eq!(cand.nodes[2].missing_drives, vec!["DR-A", "DR-B"]);
    }

    #[test]
    fn selects_lowest_verified_fc_port_and_rejects_conflicting_drive_ranges() {
        let high_port = "0x500507630f00bbbb";
        let low_port = "0x500507630f00aaaa";
        let mut report = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-FC",
                vec![("/dev/sg1", Some(high_port)), ("/dev/sg2", Some(low_port))],
                vec!["DR-A"],
                clear_pr(),
            )],
            drives: vec![drive("DR-A", "/dev/sg3", clear_pr())],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };

        let discover = |report| {
            aggregate_cluster_discovery(vec![(1, None, report)], Vec::new(), &BTreeSet::new())
        };
        report.changers[0].paths[1].fc_nexus = Some((1, 2));
        let healthy = discover(report.clone());
        let candidate = &healthy.candidates[0];
        assert!(candidate.eligible, "{:?}", candidate.blocking_reasons);
        assert_eq!(candidate.changer_target_ports, [low_port, high_port]);

        let mut other_node = report.clone();
        other_node.changers[0].product = "DIFFERENT".into();
        let conflict = aggregate_cluster_discovery(
            vec![(1, None, report.clone()), (2, None, other_node)],
            Vec::new(),
            &BTreeSet::new(),
        );
        let candidate = &conflict.candidates[0];
        assert!(!candidate.eligible);
        assert!(
            candidate
                .blocking_reasons
                .iter()
                .any(|reason| reason.code == "changer_identity_conflict")
        );

        report.changers[0].paths[1].dvcid_drive_serials = Some(vec!["DR-OTHER".to_owned()]);
        let conflicting = discover(report);
        let candidate = &conflicting.candidates[0];
        assert!(!candidate.eligible);
        assert!(
            candidate
                .blocking_reasons
                .iter()
                .any(|reason| reason.code == "dvcid_mismatch")
        );
    }

    #[test]
    fn marks_ineligible_with_structured_blocking_reasons_for_missing_drive_and_pr() {
        let n1 = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-BLOCKED",
                vec![
                    ("/dev/sg1", Some("0x500507630f00aaaa")),
                    ("/dev/sg2", Some("0x500507630f00bbbb")),
                ],
                vec!["DR-PR", "DR-MISSING"],
                clear_pr(),
            )],
            drives: vec![drive(
                "DR-PR",
                "/dev/sg3",
                occupied_pr("0x0000123456789abc"),
            )],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };

        let res = aggregate_cluster_discovery(
            vec![(1, None, n1)],
            vec![NodeDiscoveryError {
                node_id: 2,
                endpoint: Some("127.0.0.1:7402".into()),
                code: "timeout".into(),
                message: "节点扫描超时".into(),
            }],
            &BTreeSet::new(),
        );

        assert_eq!(res.node_errors.len(), 1);
        assert_eq!(res.node_errors[0].node_id, 2);
        assert_eq!(res.candidates.len(), 1);
        let cand = &res.candidates[0];
        assert!(!cand.eligible);
        let codes: Vec<(&str, Option<&str>)> = cand
            .blocking_reasons
            .iter()
            .map(|r| (r.code.as_str(), r.device_serial.as_deref()))
            .collect();
        assert!(
            codes.contains(&("drive_not_visible", Some("DR-MISSING"))),
            "codes: {codes:?}"
        );
        assert!(
            codes.contains(&("pr_occupied", Some("DR-PR"))),
            "codes: {codes:?}"
        );
        assert!(
            !codes.contains(&("changer_multipath_ambiguous", Some("CH-BLOCKED"))),
            "codes: {codes:?}"
        );
    }

    #[test]
    fn detects_cross_node_dvcid_conflict_and_single_node_duplicate_dvcid() {
        let n1 = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-CONFLICT",
                vec![("/dev/sg1", Some("0x500507630f001111"))],
                vec!["DR-A", "DR-B"],
                clear_pr(),
            )],
            drives: vec![
                drive("DR-A", "/dev/sg2", clear_pr()),
                drive("DR-B", "/dev/sg3", clear_pr()),
            ],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let n2 = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-CONFLICT",
                vec![("/dev/sg4", Some("0x500507630f001111"))],
                vec!["DR-A", "DR-C"],
                clear_pr(),
            )],
            drives: vec![
                drive("DR-A", "/dev/sg5", clear_pr()),
                drive("DR-C", "/dev/sg6", clear_pr()),
            ],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let res = aggregate_cluster_discovery(
            vec![(1, None, n1), (2, None, n2)],
            Vec::new(),
            &BTreeSet::new(),
        );
        let cand = &res.candidates[0];
        assert!(!cand.eligible);
        let mismatch = cand
            .blocking_reasons
            .iter()
            .find(|r| r.code == "dvcid_mismatch")
            .expect("应产生 dvcid_mismatch 阻塞原因");
        assert!(mismatch.message.contains('1') && mismatch.message.contains('2'));
        assert!(mismatch.message.contains("DR-B") && mismatch.message.contains("DR-C"));

        // 单节点重复 DVCID 序列号
        let dup_node = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-DUP",
                vec![("/dev/sg1", None)],
                vec!["DR-DUP", "DR-DUP"],
                clear_pr(),
            )],
            drives: vec![drive("DR-DUP", "/dev/sg2", clear_pr())],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let dup_res =
            aggregate_cluster_discovery(vec![(1, None, dup_node)], Vec::new(), &BTreeSet::new());
        assert!(!dup_res.candidates[0].eligible);
        assert!(
            dup_res.candidates[0]
                .blocking_reasons
                .iter()
                .any(|r| r.code == "dvcid_duplicate_serial")
        );
    }

    #[test]
    fn merge_pr_retains_every_distinct_error() {
        let mut first = clear_pr();
        first.error = Some("host timeout".into());
        let mut second = clear_pr();
        second.error = Some("status=0x02 05/24/00".into());
        second.pr_unsupported = true;
        for obs in [[&first, &second], [&second, &first]] {
            let merged = merge_device_pr("D", "drive", &obs);
            let message = merged.error.unwrap();
            assert!(
                merged.pr_unsupported
                    && message.contains("host timeout")
                    && message.contains("05/24/00"),
                "{message}"
            );
        }
    }
    #[test]
    fn marks_pr_unsupported_as_ineligible_with_structured_reason() {
        let n1 = NodeDiscoveryReport {
            changers: vec![changer(
                "CH-NOPR",
                vec![("/dev/sg1", None)],
                vec!["DR-1"],
                PrObservation::unsupported(),
            )],
            drives: vec![drive("DR-1", "/dev/sg2", clear_pr())],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let res = aggregate_cluster_discovery(vec![(1, None, n1)], Vec::new(), &BTreeSet::new());
        let cand = &res.candidates[0];
        assert!(!cand.eligible);
        assert!(
            cand.blocking_reasons.iter().any(
                |r| r.code == "pr_unsupported" && r.device_serial.as_deref() == Some("CH-NOPR")
            )
        );
    }

    #[tokio::test]
    async fn holds_semaphore_permit_until_timed_out_blocking_scan_finishes() {
        use std::sync::mpsc;

        struct BlockingDiscovery {
            started: mpsc::Sender<()>,
            release: std::sync::Mutex<mpsc::Receiver<()>>,
        }
        impl NodeDeviceDiscovery for BlockingDiscovery {
            fn discover(
                &self,
                _filter: &DiscoveryFilter,
            ) -> crate::error::Result<NodeDiscoveryReport> {
                let _ = self.started.send(());
                let _ = self.release.lock().unwrap().recv();
                Ok(NodeDiscoveryReport::default())
            }
        }

        let (start_tx, start_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let discovery: Arc<dyn NodeDeviceDiscovery> = Arc::new(BlockingDiscovery {
            started: start_tx,
            release: std::sync::Mutex::new(release_rx),
        });
        let sem = Arc::new(Semaphore::new(1));
        let permit = sem.clone().try_acquire_owned().unwrap();

        let err = run_local_discovery(
            discovery,
            DiscoveryFilter::default(),
            Instant::now() + Duration::from_millis(40),
            permit,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, "timeout");
        // 确保阻塞任务已进入执行
        start_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        // 超时返回后，阻塞扫描尚未结束，信号量许可必须仍被占用
        assert_eq!(sem.available_permits(), 0);
        assert!(sem.clone().try_acquire_owned().is_err());

        // 放行阻塞扫描，等待许可释放
        release_tx.send(()).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while sem.available_permits() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "阻塞扫描结束后信号量许可应释放"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sem.available_permits(), 1);
    }

    #[tokio::test]
    async fn cluster_discovery_rejects_overload_until_sysfs_scan_finishes() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{Notify, oneshot};

        struct SlowVisibility {
            started: Arc<Notify>,
            release: Mutex<Option<oneshot::Receiver<()>>>,
        }

        impl NodeDeviceDiscovery for SlowVisibility {
            fn discover(&self, _: &DiscoveryFilter) -> crate::error::Result<NodeDiscoveryReport> {
                panic!("权威清单不可用时不应主动探测")
            }

            fn visible_changers(
                &self,
                _: std::time::Instant,
            ) -> crate::error::Result<Vec<VisibleChangerPath>> {
                let release = self.release.lock().unwrap().take();
                if let Some(release) = release {
                    self.started.notify_one();
                    release.blocking_recv().unwrap();
                }
                Ok(vec![VisibleChangerPath {
                    device_path: "/dev/sg7".into(),
                    serial: Some("CH-SYSFS".into()),
                    serial_conflict: false,
                    serial_invalidated: false,
                    identity: None,
                    vendor: "QUANTUM".into(),
                    product: "Scalar i3-i6".into(),
                    fc_target_port: None,
                    lun: Some(1),
                }])
            }
        }

        let started = Arc::new(Notify::new());
        let (release, wait_for_release) = oneshot::channel();
        let loads = Arc::new(AtomicUsize::new(0));
        let config = DiscoverConfig::new(
            1,
            HashMap::new(),
            Arc::new(SlowVisibility {
                started: Arc::clone(&started),
                release: Mutex::new(Some(wait_for_release)),
            }),
            Arc::new(BTreeSet::new),
        )
        .with_authoritative_managed_serials(Arc::new({
            let loads = Arc::clone(&loads);
            move || {
                loads.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Err("权威清单不可用".into()) })
            }
        }));
        let cluster_scans = Arc::new(Semaphore::new(1));
        let scan = tokio::spawn({
            let config = config.clone();
            let cluster_scans = Arc::clone(&cluster_scans);
            async move { collect_bounded(&config, &config.local_scans, &cluster_scans, true).await }
        });
        // 主动汇总的首轮轮询立即返回权威清单错误，随后启动阻塞的 sysfs 枚举。
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        let overloaded = collect_bounded(&config, &config.local_scans, &cluster_scans, true).await;
        release.send(()).unwrap();
        assert!(overloaded.is_err());
        assert_eq!(loads.load(Ordering::Relaxed), 1);

        let degraded = scan.await.unwrap().unwrap();
        assert!(degraded.scanned_nodes.is_empty());
        assert!(degraded.candidates.is_empty());
        assert_eq!(degraded.node_errors[0].code, "catalog_unavailable");
        assert_eq!(
            degraded.visible_changers[0].changer_serial.as_deref(),
            Some("CH-SYSFS")
        );
        assert_eq!(degraded.visible_changers[0].managed, None);
        assert!(degraded.warnings.is_empty());
        assert!(
            collect_bounded(&config, &config.local_scans, &cluster_scans, true)
                .await
                .is_ok()
        );
    }

    #[test]
    fn conflicted_visible_path_never_inherits_a_peer_serial() {
        let verified = [VisibleChangerPath {
            device_path: "/dev/sg3".into(),
            serial: Some("CH-KNOWN".into()),
            serial_conflict: false,
            serial_invalidated: false,
            identity: None,
            vendor: "IBM".into(),
            product: "3573-TL".into(),
            fc_target_port: Some("0x500507630f001111".into()),
            lun: Some(1),
        }];
        let conflicted = [VisibleChangerPath {
            device_path: "/dev/sg7".into(),
            serial: None,
            serial_conflict: true,
            ..verified[0].clone()
        }];
        let unknown = [VisibleChangerPath {
            serial_conflict: false,
            ..conflicted[0].clone()
        }];
        let changers = aggregate_visible_changers(
            [(1, &verified[..]), (2, &conflicted[..]), (3, &unknown[..])].into_iter(),
            Some(&BTreeSet::from(["CH-KNOWN".into()])),
        );
        assert_eq!(changers.len(), 2);
        let verified = &changers[0];
        assert_eq!(verified.changer_serial.as_deref(), Some("CH-KNOWN"));
        assert_eq!(verified.managed, Some(true));
        assert_eq!(verified.paths.keys().copied().collect::<Vec<_>>(), [1, 3]);
        let conflicted = &changers[1];
        assert!(conflicted.serial_conflict);
        assert_eq!(conflicted.changer_serial, None);
        assert_eq!(conflicted.managed, None);
        assert_eq!(conflicted.paths.keys().copied().collect::<Vec<_>>(), [2]);
    }

    #[tokio::test]
    async fn saturated_discovery_rejects_before_reading_managed_serials() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let config = DiscoverConfig::new(
            1,
            HashMap::new(),
            Arc::new(crate::daemon::discovery::SimTopology::new().discovery_for(1)),
            Arc::new(BTreeSet::new),
        )
        .with_authoritative_managed_serials(Arc::new({
            let calls = Arc::clone(&calls);
            move || {
                calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Ok(BTreeSet::new()) })
            }
        }));
        let local = config
            .local_scans
            .acquire_many(LOCAL_DISCOVERY_CONCURRENCY as u32)
            .await
            .unwrap();
        let cluster_scans = Semaphore::new(1);
        let cluster = cluster_scans.try_acquire().unwrap();
        let state = Arc::new(DiscoverState {
            config: config.clone(),
        });
        assert_eq!(
            handle_local_discover(State(state.clone()), HeaderMap::new())
                .await
                .status(),
            503
        );
        assert!(
            collect_bounded(&config, &config.local_scans, &cluster_scans, true)
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        drop(local);
        drop(cluster);
        assert_eq!(
            handle_local_discover(State(state), HeaderMap::new())
                .await
                .status(),
            200
        );
        assert!(
            collect_bounded(&config, &config.local_scans, &cluster_scans, true)
                .await
                .is_ok()
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn authoritative_managed_serials_failure_aborts_local_probe_without_scsi_commands() {
        use crate::daemon::discovery::SimTopology;
        use crate::scsi::onboarding_test_fixture::SimLibrary;

        let lib = SimLibrary::with_serials("CH-AUTH", vec!["DR-AUTH".into()], 2, 1);
        lib.enable_changer_pr();
        let topo = SimTopology::new();
        topo.attach_changer(1, "/dev/sg1", &lib, 1, None);
        topo.attach_drive(1, "/dev/sg2", &lib, 0, 1, None);

        let cfg = DiscoverConfig::new(
            1,
            HashMap::new(),
            Arc::new(topo.discovery_for(1)),
            Arc::new(BTreeSet::new),
        )
        .with_authoritative_managed_serials(Arc::new(|| {
            Box::pin(async { Err("FDB cluster unreachable".to_owned()) })
        }));

        let resp = collect_cluster_discovery(&cfg, &cfg.local_scans).await;
        assert!(resp.scanned_nodes.is_empty());
        assert!(resp.candidates.is_empty());
        assert_eq!(resp.node_errors.len(), 1);
        assert_eq!(resp.node_errors[0].node_id, 1);
        assert_eq!(resp.node_errors[0].code, "catalog_unavailable");
        assert!(
            topo.command_log().is_empty(),
            "FDB 不可达时禁止盲目探测设备: {:?}",
            topo.command_log()
        );
    }
}
