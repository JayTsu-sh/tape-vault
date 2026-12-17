//! 跨节点只读候选物理带库发现 API 与聚合逻辑。
//!
//! - 节点内部只读发现接口：`GET /internal/discovery/local`
//! - 集群聚合发现接口：`GET /admin/libraries/discover`

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, extract::State, response::Response, routing::get};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Semaphore;

use crate::daemon::discovery::{
    DiscoveredChanger, DiscoveredDrive, DiscoveryFilter, NodeDeviceDiscovery, NodeDiscoveryReport,
    PrObservation,
};

use super::plain_json;

/// 集群聚合发现默认单节点超时（秒）。
pub const DEFAULT_NODE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PEER_DISCOVERY_BODY_BYTES: usize = 4 * 1024 * 1024;
const LOCAL_DISCOVERY_CONCURRENCY: usize = 8;

/// 单个节点在候选物理带库中的可见性矩阵条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateNodeVisibility {
    pub node_id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub changer_visible: bool,
    pub changer_paths: Vec<String>,
    pub changer_target_ports: Vec<String>,
    pub multipath_ambiguous: bool,
    pub visible_drives: Vec<String>,
    pub missing_drives: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dvcid_error: Option<String>,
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
    pub node_errors: Vec<NodeDiscoveryError>,
    pub scanned_nodes: Vec<u64>,
    pub warnings: Vec<String>,
}

/// `GET /internal/discovery/local` 响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDiscoveryResponse {
    pub node_id: u64,
    pub report: NodeDiscoveryReport,
}

/// 节点内部只读发现路径。
pub const LOCAL_DISCOVERY_PATH: &str = "/internal/discovery/local";
/// 集群聚合发现路径。
pub const CLUSTER_DISCOVERY_PATH: &str = "/admin/libraries/discover";

/// 发现路由配置：本节点身份、集群节点 HTTP 地址、本机发现器与已纳管序列号来源。
#[derive(Clone)]
pub struct DiscoverConfig {
    pub local_node_id: u64,
    pub peers: HashMap<u64, String>,
    pub discovery: Arc<dyn NodeDeviceDiscovery>,
    pub managed_serials: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync>,
    pub node_timeout: Duration,
    pub local_scans: Arc<Semaphore>,
}

impl DiscoverConfig {
    pub fn new(
        local_node_id: u64,
        peers: HashMap<u64, String>,
        discovery: Arc<dyn NodeDeviceDiscovery>,
        managed_serials: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync>,
    ) -> Self {
        Self {
            local_node_id,
            peers,
            discovery,
            managed_serials,
            node_timeout: DEFAULT_NODE_DISCOVERY_TIMEOUT,
            local_scans: Arc::new(Semaphore::new(LOCAL_DISCOVERY_CONCURRENCY)),
        }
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
        .route(CLUSTER_DISCOVERY_PATH, get(handle_cluster_discover))
        .with_state(state)
}

async fn run_local_discovery(
    discovery: Arc<dyn NodeDeviceDiscovery>,
    filter: DiscoveryFilter,
    timeout: Duration,
) -> std::result::Result<NodeDiscoveryReport, (&'static str, String)> {
    let handle = tokio::task::spawn_blocking(move || discovery.discover(&filter));
    match tokio::time::timeout(timeout, handle).await {
        Ok(Ok(Ok(report))) => Ok(report),
        Ok(Ok(Err(err))) => Err(("scan_failed", err.to_string())),
        Ok(Err(join_err)) => Err(("scan_failed", format!("本机发现任务异常中断：{join_err}"))),
        Err(_) => Err((
            "timeout",
            format!("本机设备扫描超过 {}ms 未完成", timeout.as_millis()),
        )),
    }
}

async fn handle_local_discover(State(state): State<Arc<DiscoverState>>) -> Response {
    let Ok(_permit) = state.config.local_scans.clone().try_acquire_owned() else {
        return plain_json(
            503,
            json!({
                "error": "discovery_busy",
                "detail": "本节点设备发现并发已满，请稍后重试"
            }),
        );
    };
    let filter = DiscoveryFilter {
        managed_serials: (state.config.managed_serials)(),
    };
    match run_local_discovery(
        Arc::clone(&state.config.discovery),
        filter,
        state.config.node_timeout,
    )
    .await
    {
        Ok(report) => plain_json(
            200,
            serde_json::to_value(LocalDiscoveryResponse {
                node_id: state.config.local_node_id,
                report,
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

async fn fetch_peer_discovery(
    node_id: u64,
    endpoint: String,
    timeout: Duration,
) -> std::result::Result<NodeDiscoveryReport, NodeDiscoveryError> {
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

        let req = axum::http::Request::builder()
            .method("GET")
            .uri(LOCAL_DISCOVERY_PATH)
            .header(axum::http::header::HOST, &endpoint)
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
        let parsed: LocalDiscoveryResponse = serde_json::from_slice(&bytes).map_err(|e| {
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
        Ok(parsed.report)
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
    let managed = (config.managed_serials)();
    let mut targets: BTreeMap<u64, Option<String>> = config
        .peers
        .iter()
        .map(|(&id, addr)| (id, Some(addr.clone())))
        .collect();
    targets.entry(config.local_node_id).or_insert(None);

    let mut handles = Vec::with_capacity(targets.len());
    for (node_id, endpoint) in targets {
        let local_node_id = config.local_node_id;
        let discovery = Arc::clone(&config.discovery);
        let node_timeout = config.node_timeout;
        let local_scans = Arc::clone(local_scans);
        let managed = managed.clone();
        handles.push(tokio::spawn(async move {
            if node_id == local_node_id {
                let Ok(_permit) = local_scans.try_acquire_owned() else {
                    return (
                        node_id,
                        endpoint.clone(),
                        Err(NodeDiscoveryError {
                            node_id,
                            endpoint,
                            code: "busy".to_owned(),
                            message: "本节点设备发现并发已满".to_owned(),
                        }),
                    );
                };
                let filter = DiscoveryFilter {
                    managed_serials: managed,
                };
                let res = run_local_discovery(discovery, filter, node_timeout)
                    .await
                    .map_err(|(code, message)| NodeDiscoveryError {
                        node_id,
                        endpoint: endpoint.clone(),
                        code: code.to_owned(),
                        message,
                    });
                (node_id, endpoint, res)
            } else {
                let addr = endpoint.clone().unwrap_or_default();
                let res = fetch_peer_discovery(node_id, addr, node_timeout).await;
                (node_id, endpoint, res)
            }
        }));
    }

    let mut reports = Vec::new();
    let mut errors = Vec::new();
    for handle in handles {
        match handle.await {
            Ok((node_id, endpoint, Ok(report))) => reports.push((node_id, endpoint, report)),
            Ok((_, _, Err(err))) => errors.push(err),
            Err(join_err) => errors.push(NodeDiscoveryError {
                node_id: 0,
                endpoint: None,
                code: "internal_error".to_owned(),
                message: format!("并发汇总任务异常：{join_err}"),
            }),
        }
    }

    aggregate_cluster_discovery(reports, errors, &managed)
}

async fn handle_cluster_discover(State(state): State<Arc<DiscoverState>>) -> Response {
    let response = collect_cluster_discovery(&state.config, &state.config.local_scans).await;
    plain_json(
        200,
        serde_json::to_value(response).expect("ClusterDiscoveryResponse serializes"),
    )
}

/// 独立启动发现 HTTP 服务（常用于模拟多节点测试或独立只读发现入口）。
pub fn serve_discover(listen: &str, config: DiscoverConfig) -> std::io::Result<()> {
    super::serve_router(listen, discover_router(config))
}

fn merge_device_pr(serial: &str, kind: &str, observations: &[&PrObservation]) -> CandidateDevicePr {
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
    let mut error = None;
    let mut pr_occupied = false;
    let mut all_unsupported = true;

    for obs in observations {
        if obs.pr_occupied {
            pr_occupied = true;
        }
        if !obs.pr_unsupported {
            all_unsupported = false;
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
        if error.is_none() && obs.error.is_some() {
            error = obs.error.clone();
        }
    }

    CandidateDevicePr {
        serial: serial.to_owned(),
        kind: kind.to_owned(),
        visible: true,
        pr_occupied,
        pr_unsupported: all_unsupported && error.is_none(),
        generation,
        keys: keys.into_iter().collect(),
        holder_key,
        holder_type,
        error,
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
        let mut first_dvcid_error: Option<String> = None;
        let mut changer_by_node: BTreeMap<u64, &DiscoveredChanger> = BTreeMap::new();

        for (node_id, ch) in &observations {
            if vendor.is_empty() && !ch.vendor.is_empty() {
                vendor = ch.vendor.clone();
            }
            if product.is_empty() && !ch.product.is_empty() {
                product = ch.product.clone();
            }
            if revision.is_empty() && !ch.revision.is_empty() {
                revision = ch.revision.clone();
            }
            for d in &ch.dvcid_drive_serials {
                drive_set.insert(d.clone());
            }
            for port in &ch.fc_target_ports {
                fc_ports.insert(port.clone());
            }
            if ch.multipath_ambiguous {
                any_multipath_ambiguous = true;
            }
            if first_dvcid_error.is_none() && ch.dvcid_error.is_some() {
                first_dvcid_error = ch.dvcid_error.clone();
            }
            changer_by_node.insert(*node_id, *ch);
        }

        let drive_serials: Vec<String> = drive_set.into_iter().collect();
        let changer_target_ports: Vec<String> = fc_ports.into_iter().collect();

        let mut nodes = Vec::new();
        for (node_id, endpoint, _) in &node_reports {
            let ch_opt = changer_by_node.get(node_id).copied();
            let mut visible_drives = Vec::new();
            let mut missing_drives = Vec::new();
            for ds in &drive_serials {
                if drives_by_serial
                    .get(ds)
                    .is_some_and(|m| m.contains_key(node_id))
                {
                    visible_drives.push(ds.clone());
                } else {
                    missing_drives.push(ds.clone());
                }
            }
            let (changer_paths, node_fc_ports, multipath_ambiguous, dvcid_error) = match ch_opt {
                Some(ch) => (
                    ch.paths.iter().map(|p| p.device_path.clone()).collect(),
                    ch.fc_target_ports.clone(),
                    ch.multipath_ambiguous,
                    ch.dvcid_error.clone(),
                ),
                None => (Vec::new(), Vec::new(), false, None),
            };
            nodes.push(CandidateNodeVisibility {
                node_id: *node_id,
                endpoint: endpoint.clone(),
                changer_visible: ch_opt.is_some(),
                changer_paths,
                changer_target_ports: node_fc_ports,
                multipath_ambiguous,
                visible_drives,
                missing_drives,
                dvcid_error,
            });
        }

        let mut pr_status = Vec::new();
        let changer_pr_obs: Vec<&PrObservation> =
            observations.iter().map(|(_, ch)| &ch.pr).collect();
        pr_status.push(merge_device_pr(&changer_serial, "changer", &changer_pr_obs));

        for ds in &drive_serials {
            let obs: Vec<&PrObservation> = drives_by_serial
                .get(ds)
                .map(|m| m.values().map(|d| &d.pr).collect())
                .unwrap_or_default();
            pr_status.push(merge_device_pr(ds, "drive", &obs));
        }

        let mut blocking_reasons = Vec::new();
        if drive_serials.is_empty() {
            if let Some(err) = first_dvcid_error {
                blocking_reasons.push(BlockingReason {
                    code: "dvcid_failed".into(),
                    message: format!("机械手 {changer_serial} 读取 DVCID 驱动器列表失败：{err}"),
                    device_serial: Some(changer_serial.clone()),
                });
            } else {
                blocking_reasons.push(BlockingReason {
                    code: "no_drives_found".into(),
                    message: format!("机械手 {changer_serial} 未通过 DVCID 报告任何关联驱动器"),
                    device_serial: Some(changer_serial.clone()),
                });
            }
        }

        if changer_target_ports.len() > 1 || any_multipath_ambiguous {
            blocking_reasons.push(BlockingReason {
                code: "changer_multipath_ambiguous".into(),
                message: format!(
                    "机械手 {changer_serial} 存在多条控制路径，纳管时须通过 --changer-target-port 指定唯一 FC 目标端口"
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
            }
        }

        for pr in &pr_status {
            if pr.pr_occupied {
                blocking_reasons.push(BlockingReason {
                    code: "pr_occupied".into(),
                    message: format!("设备 {} 存在外部持久预留（PR）占用", pr.serial),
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

        let eligible = blocking_reasons.is_empty();
        candidates.push(CandidateLibrary {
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

    ClusterDiscoveryResponse {
        candidates,
        node_errors,
        scanned_nodes,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::discovery::DiscoveredDevicePath;

    fn clear_pr() -> PrObservation {
        PrObservation {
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
        let dev_paths: Vec<DiscoveredDevicePath> = paths
            .iter()
            .map(|(p, port)| DiscoveredDevicePath {
                device_path: (*p).to_owned(),
                fc_target_port: port.map(str::to_owned),
                pr: Some(pr.clone()),
            })
            .collect();
        let fc_ports: Vec<String> = paths
            .iter()
            .filter_map(|(_, port)| port.map(str::to_owned))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let multipath_ambiguous = fc_ports.len() > 1
            || (dev_paths.len() > 1 && fc_ports.is_empty())
            || (dev_paths.len() > 1 && dev_paths.iter().any(|p| p.fc_target_port.is_none()));
        DiscoveredChanger {
            serial: serial.to_owned(),
            vendor: "IBM".to_owned(),
            product: "03592E08".to_owned(),
            revision: "1.0".to_owned(),
            paths: dev_paths,
            fc_target_ports: fc_ports,
            multipath_ambiguous,
            dvcid_drive_serials: drives.into_iter().map(str::to_owned).collect(),
            dvcid_error: None,
            pr,
        }
    }

    fn drive(serial: &str, path: &str, pr: PrObservation) -> DiscoveredDrive {
        DiscoveredDrive {
            serial: serial.to_owned(),
            vendor: "IBM".to_owned(),
            product: "ULTRIUM-HH8".to_owned(),
            revision: "N9M0".to_owned(),
            paths: vec![DiscoveredDevicePath {
                device_path: path.to_owned(),
                fc_target_port: None,
                pr: Some(pr.clone()),
            }],
            fc_target_ports: Vec::new(),
            pr,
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
            warnings: Vec::new(),
        };
        let n2 = NodeDiscoveryReport {
            changers: Vec::new(),
            drives: vec![drive("DR-B", "/dev/sg5", clear_pr())],
            skipped_managed_serials: Vec::new(),
            warnings: Vec::new(),
        };

        let n3 = NodeDiscoveryReport {
            changers: Vec::new(),
            drives: Vec::new(),
            skipped_managed_serials: Vec::new(),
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
    fn marks_ineligible_with_structured_blocking_reasons_for_missing_drive_pr_and_multipath() {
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
            codes.contains(&("changer_multipath_ambiguous", Some("CH-BLOCKED"))),
            "codes: {codes:?}"
        );
    }
}
