//! 物理带库在线纳管 API（`PUT/GET /admin/libraries/{changer_serial}/onboarding`）、
//! 跨节点 Raft 范围复制与动态运行时挂载器。

mod acquisition;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use hyper_util::rt::TokioIo;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::client::fdb::LibraryOnboardOptions;
use crate::daemon::changer;
use crate::daemon::discovery::{
    ChangerPathBinding, DeviceProviderFactory, DynamicDeviceSpec,
    evaluate_changer_port_counts_with_errors,
};
use crate::daemon::drive;
use crate::daemon::executor::{DeviceCatalog, ExecRequest};
use crate::daemon::file_service::{BatchPolicy, FileService};
use crate::daemon::http::discover::{
    self, BlockingReason, CandidateChangerPath, CandidateLibrary, CandidateNodeVisibility,
    ClusterDiscoveryResponse, DiscoverConfig,
};
use crate::daemon::http::{DynamicLibraryRegistry, json_reply as reply};
use crate::daemon::media_read::ReadStorageBudget;
use crate::daemon::multilib::{
    DeviceAbsenceObservation, LibraryConfig, LibraryHookEvent, LibraryRuntime,
    PendingRegistrationsError, ReclaimPlacementReply,
};
use crate::daemon::net::{AdminReply, NodeInput};
use crate::daemon::node::SharedStatus;
use crate::daemon::state::Command;
use crate::error::TapeError;
use crate::managed_catalog::{
    ActiveLibraryRoute, CatalogError, LibraryOnboardInput, LibraryOnboardOutcome,
    LibraryOnboardPhase, LibraryOnboardRecord, ManagedCatalog, ManagedPhysicalLibrary,
};

/// 物理带库在线纳管提交与查询路径。
pub const ONBOARD_PATH: &str = "/admin/libraries/{changer_serial}/onboarding";
/// 节点内部 Raft 范围复制转发路径（仅用于将 `RegisterLibrary` 提案转发至当前 Raft Leader）。
pub const INTERNAL_REPLICATE_PATH: &str = "/internal/libraries/replicate";
const INTERNAL_FC_SWITCH_PATH: &str = "/internal/libraries/onboard-fc-evidence/v1";

const MAX_ONBOARD_BODY_BYTES: usize = 16 * 1024;
const DEFAULT_REPLICATE_TIMEOUT: Duration = Duration::from_secs(10);

/// 内部 Raft 范围复制请求体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplicateLibraryRequest {
    changer_serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changer_target_port: Option<String>,
    drive_serials: Vec<String>,
}

/// 通过只读前置校验后的物理带库范围。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPreflight {
    pub device_models: BTreeMap<String, (String, String)>,
    pub changer_serial: String,
    pub changer_target_port: Option<String>,
    pub drive_serials: Vec<String>,
}

/// 只读前置校验失败明细（保证零 FDB 写入，返回 `4xx`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightFailure {
    pub status: StatusCode,
    pub error: &'static str,
    pub detail: String,
    pub blocking_reasons: Vec<BlockingReason>,
}

/// 在线纳管路由配置。
#[derive(Clone)]
pub struct OnboardConfig {
    pub catalog: Arc<ManagedCatalog>,
    pub discover: DiscoverConfig,
    pub node_tx: Sender<NodeInput>,
    pub replicate_timeout: Duration,
    switch_probe: Option<FcSwitchProbe>,
    acquire_writer: Option<DynamicLibraryRegistry>,
}

impl OnboardConfig {
    pub fn new(
        catalog: Arc<ManagedCatalog>,
        mut discover: DiscoverConfig,
        node_tx: Sender<NodeInput>,
    ) -> Self {
        if !discover.has_authoritative_managed_inventory() {
            discover = discover.with_catalog(Arc::clone(&catalog));
        }
        Self {
            catalog,
            discover,
            node_tx,
            replicate_timeout: DEFAULT_REPLICATE_TIMEOUT,
            switch_probe: None,
            acquire_writer: None,
        }
    }

    pub fn with_acquire_writer(mut self, registry: DynamicLibraryRegistry) -> Self {
        self.acquire_writer = Some(registry);
        self
    }

    pub fn with_fc_switch_probe(
        mut self,
        registry: DynamicLibraryRegistry,
        provider_factory: Arc<dyn DeviceProviderFactory>,
    ) -> Self {
        self.switch_probe = Some(FcSwitchProbe {
            registry,
            provider_factory,
        });
        self
    }
}

#[derive(Clone)]
struct OnboardState {
    config: OnboardConfig,
}

/// 挂载物理带库在线纳管 HTTP 路由（`PUT/GET /admin/libraries/{changer_serial}/onboarding`
/// 与内部 Raft 复制转发端点 `POST /internal/libraries/replicate`）。
pub fn onboard_router(config: OnboardConfig) -> Router {
    let state = Arc::new(OnboardState { config });
    Router::new()
        .route(
            ONBOARD_PATH,
            get(handle_onboard_status).put(handle_onboard_submit),
        )
        .route(
            "/admin/libraries/{serial}/acquisition",
            get(acquisition::prepare).put(acquisition::submit),
        )
        .route(INTERNAL_REPLICATE_PATH, post(handle_internal_replicate))
        .route(INTERNAL_FC_SWITCH_PATH, post(handle_internal_fc_switch))
        .with_state(state)
}

fn drive_inventory_unknown(changer_serial: &str) -> PreflightFailure {
    let message =
        format!("机械手 {changer_serial} 的目标控制路径缺少完整驱动器库存证据，请重新发现");
    PreflightFailure {
        status: StatusCode::PRECONDITION_FAILED,
        error: "preflight_failed",
        detail: message.clone(),
        blocking_reasons: vec![BlockingReason {
            code: "drive_inventory_unknown".into(),
            message,
            device_serial: Some(changer_serial.to_owned()),
        }],
    }
}

fn derive_dvcid_for_paths(
    changer_serial: &str,
    paths: &[(u64, &CandidateChangerPath)],
    require_inventory: bool,
) -> std::result::Result<Vec<String>, PreflightFailure> {
    if paths.is_empty() {
        return Err(PreflightFailure {
            status: StatusCode::PRECONDITION_FAILED,
            error: "preflight_failed",
            detail: format!("机械手 {changer_serial} 在目标控制路径上缺少有效的 DVCID 观测"),
            blocking_reasons: vec![BlockingReason {
                code: "dvcid_failed".into(),
                message: format!("机械手 {changer_serial} 在目标控制路径上缺少有效的 DVCID 观测"),
                device_serial: Some(changer_serial.to_owned()),
            }],
        });
    }

    if require_inventory {
        if paths
            .iter()
            .all(|(_, path)| path.loaded_drive_serials.is_none())
            && paths
                .iter()
                .any(|(_, path)| path.dvcid_drive_serials.is_some())
        {
            return Err(drive_inventory_unknown(changer_serial));
        }
    }
    let mut sets: Vec<(u64, &str, BTreeSet<String>)> = Vec::new();
    for (node_id, path) in paths {
        if let Some(err) = &path.dvcid_error {
            let msg = format!(
                "机械手 {changer_serial} 在节点 {node_id} 路径 {} 读取 DVCID 驱动器列表失败：{err}",
                path.device_path
            );
            return Err(PreflightFailure {
                status: StatusCode::PRECONDITION_FAILED,
                error: "preflight_failed",
                detail: msg.clone(),
                blocking_reasons: vec![BlockingReason {
                    code: "dvcid_failed".into(),
                    message: msg,
                    device_serial: Some(changer_serial.to_owned()),
                }],
            });
        }
        let Some(serials) = &path.dvcid_drive_serials else {
            let msg = format!(
                "机械手 {changer_serial} 在节点 {node_id} 路径 {} 未返回有效的 DVCID 驱动器列表",
                path.device_path
            );
            return Err(PreflightFailure {
                status: StatusCode::PRECONDITION_FAILED,
                error: "preflight_failed",
                detail: msg.clone(),
                blocking_reasons: vec![BlockingReason {
                    code: "dvcid_failed".into(),
                    message: msg,
                    device_serial: Some(changer_serial.to_owned()),
                }],
            });
        };
        let mut seen = BTreeSet::new();
        let mut dups = BTreeSet::new();
        for s in serials {
            if !seen.insert(s.clone()) {
                dups.insert(s.clone());
            }
        }
        if !dups.is_empty() {
            let dup_list: Vec<String> = dups.into_iter().collect();
            let msg = format!(
                "机械手 {changer_serial} 在节点 {node_id} 路径 {} 报告了重复的 DVCID 驱动器序列号：{dup_list:?}",
                path.device_path
            );
            return Err(PreflightFailure {
                status: StatusCode::PRECONDITION_FAILED,
                error: "preflight_failed",
                detail: msg.clone(),
                blocking_reasons: vec![BlockingReason {
                    code: "dvcid_duplicate_serial".into(),
                    message: msg,
                    device_serial: Some(changer_serial.to_owned()),
                }],
            });
        }
        sets.push((*node_id, path.device_path.as_str(), seen));
    }

    let (first_node, first_path, first_set) = &sets[0];
    let mut conflict_nodes = BTreeSet::new();
    let mut diff_serials = BTreeSet::new();
    for (other_node, _other_path, other_set) in sets.iter().skip(1) {
        if other_set != first_set {
            conflict_nodes.insert(*first_node);
            conflict_nodes.insert(*other_node);
            for s in first_set.symmetric_difference(other_set) {
                diff_serials.insert(s.clone());
            }
        }
    }
    if !conflict_nodes.is_empty() {
        let node_list: Vec<String> = conflict_nodes.into_iter().map(|n| n.to_string()).collect();
        let diff_list: Vec<String> = diff_serials.into_iter().collect();
        let msg = format!(
            "机械手 {changer_serial} 在目标控制路径（参考节点 {first_node} {first_path}）读取的 DVCID 驱动器集合不一致（冲突节点：[{}]，差异驱动器：[{}]）",
            node_list.join(", "),
            diff_list.join(", ")
        );
        return Err(PreflightFailure {
            status: StatusCode::PRECONDITION_FAILED,
            error: "preflight_failed",
            detail: msg.clone(),
            blocking_reasons: vec![BlockingReason {
                code: "dvcid_mismatch".into(),
                message: msg,
                device_serial: Some(changer_serial.to_owned()),
            }],
        });
    }

    Ok(first_set.iter().cloned().collect())
}

fn node_uniquely_binds_drive(
    discovery: &ClusterDiscoveryResponse,
    node: &CandidateNodeVisibility,
    drive_serial: &str,
) -> bool {
    if node
        .unresolved_path(
            &discovery.unresolved_devices,
            &DynamicDeviceSpec::drive(drive_serial),
        )
        .is_some()
    {
        return false;
    }
    if !node.bindable_drives.is_empty() || !node.ambiguous_drives.is_empty() {
        node.bindable_drives.iter().any(|d| d == drive_serial)
    } else {
        node.visible_drives.iter().any(|d| d == drive_serial)
    }
}

fn changer_identity_unresolved(serial: &str, path: &str) -> PreflightFailure {
    let detail = format!("机械手 {serial} 存在身份未确认的可能路径 {path}，且无在线节点可唯一绑定");
    PreflightFailure {
        status: StatusCode::PRECONDITION_FAILED,
        error: "preflight_failed",
        blocking_reasons: vec![BlockingReason {
            code: "changer_identity_unresolved".into(),
            message: detail.clone(),
            device_serial: Some(serial.to_owned()),
        }],
        detail,
    }
}

/// 对跨节点只读发现结果执行严格的前置纳管校验（纯逻辑，无 I/O、无 FDB 写入）。
pub fn validate_preflight(
    discovery: &ClusterDiscoveryResponse,
    changer_serial: &str,
    requested_port: Option<&str>,
) -> std::result::Result<ValidatedPreflight, PreflightFailure> {
    validate_preflight_scope(
        discovery,
        changer_serial,
        requested_port,
        FcPreflight::Admit,
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FcPreflight {
    Admit,
    Restore,
    Rebind,
}

fn validate_preflight_scope(
    discovery: &ClusterDiscoveryResponse,
    changer_serial: &str,
    requested_port: Option<&str>,
    mode: FcPreflight,
) -> std::result::Result<ValidatedPreflight, PreflightFailure> {
    let Some(candidate) = discovery
        .candidates
        .iter()
        .find(|c| c.changer_serial == changer_serial)
    else {
        return Err(PreflightFailure {
            status: StatusCode::PRECONDITION_FAILED,
            error: "preflight_failed",
            detail: format!("未在任何在线节点发现待纳管物理带库 {changer_serial}"),
            blocking_reasons: vec![BlockingReason {
                code: "changer_not_found".into(),
                message: format!("机械手 {changer_serial} 在集群在线节点均不可见或已受管"),
                device_serial: Some(changer_serial.to_owned()),
            }],
        });
    };

    if mode == FcPreflight::Admit {
        return validate_candidate_preflight(discovery, candidate, requested_port);
    }
    validate_candidate_scope(discovery, candidate, requested_port, mode)
}

pub(super) fn validate_candidate_preflight(
    discovery: &ClusterDiscoveryResponse,
    candidate: &CandidateLibrary,
    requested_port: Option<&str>,
) -> std::result::Result<ValidatedPreflight, PreflightFailure> {
    if let Some(failure) = confirmed_external_pr(candidate) {
        return Err(failure);
    }
    if requested_port.is_some() || candidate.changer_target_ports.is_empty() {
        return validate_candidate_scope(discovery, candidate, requested_port, FcPreflight::Admit);
    }

    let mut failure = None;
    for port in candidate
        .changer_target_ports
        .iter()
        .collect::<BTreeSet<_>>()
    {
        let result = validate_candidate_scope(discovery, candidate, Some(port), FcPreflight::Admit)
            .and_then(|verified| {
                verify_automatic_fc_scope(discovery, candidate, port, &verified.drive_serials)?;
                Ok(verified)
            });
        match result {
            Ok(verified) => return Ok(verified),
            Err(error) if error.status == StatusCode::CONFLICT => return Err(error),
            Err(error) => failure = Some(error),
        }
    }
    Err(failure.unwrap_or_else(|| drive_inventory_unknown(&candidate.changer_serial)))
}

fn confirmed_external_pr(candidate: &CandidateLibrary) -> Option<PreflightFailure> {
    let changer = &candidate.changer_serial;
    let paths = || {
        candidate
            .nodes
            .iter()
            .flat_map(|node| &node.changer_path_details)
    };
    let drives: BTreeSet<_> = paths()
        .filter(|path| path.dvcid_error.is_none())
        .filter_map(|path| path.dvcid_drive_serials.as_ref())
        .flatten()
        .chain(paths().flat_map(|path| &path.observed_dvcid))
        .collect();
    let mut occupied: BTreeSet<_> = candidate
        .pr_status
        .iter()
        .filter(|pr| pr.pr_occupied && (&pr.serial == changer || drives.contains(&pr.serial)))
        .map(|pr| &pr.serial)
        .collect();
    if paths().any(|path| path.pr.as_ref().is_some_and(|pr| pr.pr_occupied)) {
        occupied.insert(changer);
    }
    let detail = format!("设备 {} 存在外部持久预留（PR）占用", occupied.first()?);
    Some(PreflightFailure {
        status: StatusCode::CONFLICT,
        error: "pr_occupied",
        detail,
        blocking_reasons: occupied
            .into_iter()
            .map(|serial| BlockingReason {
                code: "pr_occupied".into(),
                message: format!("设备 {serial} 存在外部持久预留（PR）占用"),
                device_serial: Some(serial.clone()),
            })
            .collect(),
    })
}

fn verify_automatic_fc_scope(
    discovery: &ClusterDiscoveryResponse,
    candidate: &CandidateLibrary,
    port: &str,
    drives: &[String],
) -> Result<(), PreflightFailure> {
    let changer = &candidate.changer_serial;
    let evidence = discover::ChangerFcEvidence::collect(
        changer,
        drives,
        &candidate.changer_target_ports,
        &candidate.nodes,
        &discovery.unresolved_devices,
        false,
        false,
    );
    if !evidence.verifies_port(port) {
        return Err(drive_inventory_unknown(changer));
    }
    let mut paths = Vec::new();
    for node in candidate.nodes.iter().filter(|node| node.changer_visible) {
        for path in &node.changer_path_details {
            let other_port = path
                .fc_target_port
                .as_deref()
                .is_some_and(|wwpn| wwpn != port)
                && path.fc_target_port_error.is_none();
            let empty_dvcid_outage = other_port
                && path.dvcid_unavailable
                && path.dvcid_error.is_some()
                && path.dvcid_drive_serials.is_none()
                && path.observed_drive_count.is_none()
                && path.loaded_drive_serials.is_none();
            // A live peer may cover the selected WWPN under its existing rules.
            // An alternate WWPN may be omitted only before any inventory read.
            let selected_peer = path.fc_target_port.as_deref() == Some(port)
                && evidence.covers_dvcid_error(node.node_id, path);
            if !empty_dvcid_outage && !selected_peer {
                paths.push((node.node_id, path));
            }
            if path.fc_target_port.as_deref() != Some(port)
                && (path.fc_target_port_error.is_some()
                    || path.pr.as_ref().is_some_and(|pr| {
                        pr.pr_unsupported
                            || pr.error.is_some()
                                && !(other_port
                                    && path.pr_unavailable
                                    && !pr.pr_occupied
                                    && pr.generation.is_none()
                                    && pr.keys.is_empty()
                                    && pr.holder_key.is_none()
                                    && pr.holder_type.is_none())
                    }))
            {
                let detail = format!(
                    "机械手 {changer} 在节点 {} 路径 {} 的 FC 身份或 PR 未核实",
                    node.node_id, path.device_path
                );
                return Err(PreflightFailure {
                    status: StatusCode::PRECONDITION_FAILED,
                    error: "preflight_failed",
                    blocking_reasons: vec![BlockingReason {
                        code: "pr_probe_error".into(),
                        message: detail.clone(),
                        device_serial: Some(changer.clone()),
                    }],
                    detail,
                });
            }
        }
    }
    let complete_scope = derive_dvcid_for_paths(changer, &paths, false)?;
    if complete_scope != drives {
        return Err(drive_inventory_unknown(changer));
    }
    Ok(())
}

fn validate_candidate_scope(
    discovery: &ClusterDiscoveryResponse,
    candidate: &CandidateLibrary,
    requested_port: Option<&str>,
    mode: FcPreflight,
) -> std::result::Result<ValidatedPreflight, PreflightFailure> {
    let changer_serial = candidate.changer_serial.as_str();
    let frozen = mode != FcPreflight::Admit;
    let requires_empty = mode == FcPreflight::Rebind;
    if requires_empty {
        let loaded: BTreeSet<_> = candidate
            .nodes
            .iter()
            .flat_map(|node| &node.changer_path_details)
            .flat_map(|path| path.loaded_drive_serials.iter().flatten())
            .collect();
        if !loaded.is_empty() {
            return Err(PreflightFailure {
                status: StatusCode::PRECONDITION_FAILED,
                error: "preflight_failed",
                detail: format!("机械手 {changer_serial} 的目标控制路径报告驱动器仍装有磁带"),
                blocking_reasons: loaded
                    .into_iter()
                    .map(|serial| BlockingReason {
                        code: "drive_loaded".into(),
                        message: format!("驱动器 {serial} 已装有磁带，当前无法切换 FC 控制路径"),
                        device_serial: Some(serial.clone()),
                    })
                    .collect(),
            });
        }
    }

    let has_per_path_dvcid = candidate.nodes.iter().any(|n| {
        n.changer_path_details
            .iter()
            .any(|p| p.dvcid_drive_serials.is_some() || p.dvcid_error.is_some())
    });

    let scoped_drives = requested_port.is_some() && has_per_path_dvcid;
    let managed_drive_conflict = |drives: Option<&[String]>| {
        let blocking_reasons: Vec<_> = candidate
            .blocking_reasons
            .iter()
            .filter(|reason| {
                reason.code == "drive_already_managed"
                    && drives.is_none_or(|drives| {
                        reason
                            .device_serial
                            .as_ref()
                            .is_none_or(|serial| drives.contains(serial))
                    })
            })
            .cloned()
            .collect();
        (!blocking_reasons.is_empty()).then(|| PreflightFailure {
            status: StatusCode::CONFLICT,
            error: "drive_already_managed",
            detail: format!("物理带库 {changer_serial} 包含已被本集群其他带库纳管的驱动器"),
            blocking_reasons,
        })
    };
    if !scoped_drives && let Some(failure) = managed_drive_conflict(None) {
        return Err(failure);
    }

    let reevaluated_for_explicit_port = |code: &str| {
        requested_port.is_some()
            && has_per_path_dvcid
            && matches!(
                code,
                "invalid_device_scope"
                    | "dvcid_failed"
                    | "no_drives_found"
                    | "changer_fc_port_error"
                    | "changer_identity_unresolved"
                    | "drive_not_visible"
                    | "drive_path_ambiguous"
                    | "drive_identity_unresolved"
                    | "drive_already_managed"
                    | "pr_occupied"
                    | "pr_unsupported"
                    | "pr_probe_error"
            )
    };

    let non_multipath_blockers: Vec<BlockingReason> = candidate
        .blocking_reasons
        .iter()
        .filter(|r| {
            r.code != "changer_multipath_ambiguous"
                && !(frozen && r.code == "pr_occupied")
                && !reevaluated_for_explicit_port(&r.code)
        })
        .cloned()
        .collect();
    if !non_multipath_blockers.is_empty() {
        let is_pr_conflict = non_multipath_blockers
            .iter()
            .any(|r| r.code == "pr_occupied");
        let (status, error, detail) = if is_pr_conflict {
            let pr_msg = non_multipath_blockers
                .iter()
                .find(|r| r.code == "pr_occupied")
                .map(|r| r.message.clone())
                .unwrap_or_else(|| non_multipath_blockers[0].message.clone());
            (StatusCode::CONFLICT, "pr_occupied", pr_msg)
        } else {
            (
                StatusCode::PRECONDITION_FAILED,
                "preflight_failed",
                non_multipath_blockers[0].message.clone(),
            )
        };
        return Err(PreflightFailure {
            status,
            error,
            detail,
            blocking_reasons: non_multipath_blockers,
        });
    }

    let explicit_evidence = requested_port.and_then(|requested| {
        let port = candidate
            .changer_target_ports
            .iter()
            .find(|port| port.as_str() == requested)?;
        let drives = candidate
            .nodes
            .iter()
            .flat_map(|node| &node.changer_path_details)
            .filter(|path| {
                path.fc_target_port.as_deref() == Some(requested) && path.dvcid_error.is_none()
            })
            .find_map(|path| path.dvcid_drive_serials.as_deref())?;
        Some(discover::ChangerFcEvidence::collect(
            changer_serial,
            drives,
            std::slice::from_ref(port),
            &candidate.nodes,
            &discovery.unresolved_devices,
            frozen,
            requires_empty,
        ))
    });

    let (effective_port, effective_drive_serials) = match requested_port {
        Some(port) => {
            if !candidate.changer_target_ports.iter().any(|p| p == port) {
                return Err(PreflightFailure {
                    status: StatusCode::PRECONDITION_FAILED,
                    error: "preflight_failed",
                    detail: format!(
                        "指定的 changer_target_port={port} 未在机械手 {changer_serial} 的在线 FC 路径中出现"
                    ),
                    blocking_reasons: vec![BlockingReason {
                        code: "changer_target_port_not_found".into(),
                        message: format!(
                            "机械手 {changer_serial} 不存在目标 FC 端口 {port}（可见端口：{:?}）",
                            candidate.changer_target_ports
                        ),
                        device_serial: Some(changer_serial.to_owned()),
                    }],
                });
            }
            let mut any_unique = false;
            let mut max_ambiguous_paths = 0usize;
            let mut any_port_error = false;
            let scope = DynamicDeviceSpec::changer(changer_serial, Some(port.to_owned()));
            let mut unresolved_path = None;
            for n in candidate.nodes.iter().filter(|n| n.changer_visible) {
                if let Some(path) = n.unresolved_path(&discovery.unresolved_devices, &scope) {
                    unresolved_path.get_or_insert(path);
                    continue;
                }
                match evaluate_changer_port_counts_with_errors(
                    n.changer_paths.len(),
                    &n.fc_port_path_counts,
                    n.fc_port_error_paths,
                    Some(port),
                ) {
                    ChangerPathBinding::Unique(_) => {
                        if !n.binds_changer(Some(port)) {
                            continue;
                        }
                        any_unique = true;
                        break;
                    }
                    ChangerPathBinding::Ambiguous { path_count, .. } => {
                        max_ambiguous_paths = max_ambiguous_paths.max(path_count);
                    }
                    ChangerPathBinding::PortReadError => {
                        any_port_error = true;
                    }
                    ChangerPathBinding::NotFound | ChangerPathBinding::FcPortRequired => {}
                }
            }
            if !any_unique {
                if let Some(path) = unresolved_path {
                    return Err(changer_identity_unresolved(changer_serial, path));
                }
                if candidate.nodes.iter().any(|n| {
                    n.changer_path_details
                        .iter()
                        .any(|p| p.fc_target_port.as_deref() == Some(port))
                }) && !candidate.nodes.iter().any(|n| n.has_nexus(port))
                {
                    let detail = format!(
                        "机械手 {changer_serial} 的端口 {port} 缺少可核验的 FC initiator 或 RTPI"
                    );
                    return Err(PreflightFailure {
                        status: StatusCode::PRECONDITION_FAILED,
                        error: "preflight_failed",
                        detail: detail.clone(),
                        blocking_reasons: vec![BlockingReason {
                            code: "changer_fc_nexus_missing".into(),
                            message: detail,
                            device_serial: Some(changer_serial.to_owned()),
                        }],
                    });
                }
                if max_ambiguous_paths > 1 {
                    return Err(PreflightFailure {
                        status: StatusCode::PRECONDITION_FAILED,
                        error: "preflight_failed",
                        detail: format!(
                            "机械手 {changer_serial} 在目标 FC 端口 {port} 下没有任何在线节点可唯一绑定（至少存在 {max_ambiguous_paths} 条重复路径）"
                        ),
                        blocking_reasons: vec![BlockingReason {
                            code: "changer_target_port_ambiguous".into(),
                            message: format!(
                                "机械手 {changer_serial} 在目标 FC 端口 {port} 下存在多条路径（{max_ambiguous_paths} 条），无法确认唯一预留域"
                            ),
                            device_serial: Some(changer_serial.to_owned()),
                        }],
                    });
                }
                if any_port_error {
                    return Err(PreflightFailure {
                        status: StatusCode::PRECONDITION_FAILED,
                        error: "preflight_failed",
                        detail: format!(
                            "机械手 {changer_serial} 存在 FC 目标端口读取失败的路径，无法在端口 {port} 上唯一绑定"
                        ),
                        blocking_reasons: vec![BlockingReason {
                            code: "changer_fc_port_error".into(),
                            message: format!(
                                "机械手 {changer_serial} 存在 FC 目标端口读取失败的路径，无法确认唯一预留域"
                            ),
                            device_serial: Some(changer_serial.to_owned()),
                        }],
                    });
                }
                return Err(PreflightFailure {
                    status: StatusCode::PRECONDITION_FAILED,
                    error: "preflight_failed",
                    detail: format!(
                        "机械手 {changer_serial} 在目标 FC 端口 {port} 上没有任何在线节点可见"
                    ),
                    blocking_reasons: vec![BlockingReason {
                        code: "changer_target_port_not_found".into(),
                        message: format!("机械手 {changer_serial} 在目标 FC 端口 {port} 上不可见"),
                        device_serial: Some(changer_serial.to_owned()),
                    }],
                });
            }

            let drives = if has_per_path_dvcid {
                let selected_paths: Vec<(u64, &CandidateChangerPath)> = candidate
                    .nodes
                    .iter()
                    .filter(|n| n.changer_visible)
                    .flat_map(|n| {
                        n.changer_path_details
                            .iter()
                            .filter(|p| p.fc_target_port.as_deref() == Some(port))
                            .map(move |p| (n.node_id, p))
                    })
                    .filter(|(node, path)| {
                        !explicit_evidence
                            .as_ref()
                            .is_some_and(|evidence| evidence.covers_dvcid_error(*node, path))
                    })
                    .collect();
                derive_dvcid_for_paths(changer_serial, &selected_paths, frozen)?
            } else {
                return Err(drive_inventory_unknown(changer_serial));
            };

            (Some(port.to_owned()), drives)
        }
        None => {
            let mut any_unique = false;
            let mut any_port_error = false;
            let scope = DynamicDeviceSpec::changer(changer_serial, None);
            let mut unresolved_path = None;
            for n in candidate.nodes.iter().filter(|n| n.changer_visible) {
                if let Some(path) = n.unresolved_path(&discovery.unresolved_devices, &scope) {
                    unresolved_path.get_or_insert(path);
                    continue;
                }
                match evaluate_changer_port_counts_with_errors(
                    n.changer_paths.len(),
                    &n.fc_port_path_counts,
                    n.fc_port_error_paths,
                    None,
                ) {
                    ChangerPathBinding::Unique(_) => {
                        if !n.binds_changer(None) {
                            continue;
                        }
                        any_unique = true;
                        break;
                    }
                    ChangerPathBinding::PortReadError => {
                        any_port_error = true;
                    }
                    _ => {}
                }
            }
            if !any_unique {
                if let Some(path) = unresolved_path {
                    return Err(changer_identity_unresolved(changer_serial, path));
                }
                if any_port_error {
                    return Err(PreflightFailure {
                        status: StatusCode::PRECONDITION_FAILED,
                        error: "preflight_failed",
                        detail: format!(
                            "机械手 {changer_serial} 存在 FC 目标端口读取失败的路径，无在线节点可唯一绑定"
                        ),
                        blocking_reasons: vec![BlockingReason {
                            code: "changer_fc_port_error".into(),
                            message: format!(
                                "机械手 {changer_serial} 存在 FC 目标端口读取失败的路径，无法确认唯一预留域"
                            ),
                            device_serial: Some(changer_serial.to_owned()),
                        }],
                    });
                }
                return Err(PreflightFailure {
                    status: StatusCode::PRECONDITION_FAILED,
                    error: "preflight_failed",
                    detail: format!("机械手 {changer_serial} 没有任何在线节点可唯一绑定控制路径"),
                    blocking_reasons: vec![BlockingReason {
                        code: "changer_multipath_ambiguous".into(),
                        message: format!(
                            "机械手 {changer_serial} 没有任何在线节点可唯一绑定控制路径"
                        ),
                        device_serial: Some(changer_serial.to_owned()),
                    }],
                });
            }

            let drives = if has_per_path_dvcid {
                let all_paths: Vec<(u64, &CandidateChangerPath)> = candidate
                    .nodes
                    .iter()
                    .filter(|n| n.changer_visible)
                    .flat_map(|n| n.changer_path_details.iter().map(move |p| (n.node_id, p)))
                    .collect();
                derive_dvcid_for_paths(changer_serial, &all_paths, frozen)?
            } else {
                return Err(drive_inventory_unknown(changer_serial));
            };

            (None, drives)
        }
    };

    if scoped_drives && let Some(failure) = managed_drive_conflict(Some(&effective_drive_serials)) {
        return Err(failure);
    }

    if effective_drive_serials.is_empty() {
        return Err(PreflightFailure {
            status: StatusCode::PRECONDITION_FAILED,
            error: "preflight_failed",
            detail: format!("机械手 {changer_serial} 未通过 DVCID 报告任何关联驱动器"),
            blocking_reasons: vec![BlockingReason {
                code: "no_drives_found".into(),
                message: format!("机械手 {changer_serial} 未通过 DVCID 报告任何关联驱动器"),
                device_serial: Some(changer_serial.to_owned()),
            }],
        });
    }

    // 校验每台驱动器至少有 1 个在线节点满足运行时唯一绑定规则（单节点路径数严格为 1）。
    let mut drive_bind_blockers = Vec::new();
    for ds in &effective_drive_serials {
        let any_bindable = candidate
            .nodes
            .iter()
            .any(|n| node_uniquely_binds_drive(discovery, n, ds));
        if !any_bindable {
            let scope = DynamicDeviceSpec::drive(ds.clone());
            if let Some(path) = candidate
                .nodes
                .iter()
                .filter(|n| n.visible_drives.contains(ds))
                .find_map(|n| n.unresolved_path(&discovery.unresolved_devices, &scope))
            {
                drive_bind_blockers.push(BlockingReason {
                    code: "drive_identity_unresolved".into(),
                    message: format!(
                        "驱动器 {ds} 存在身份未确认的可能路径 {path}，且无在线节点可唯一绑定"
                    ),
                    device_serial: Some(ds.clone()),
                });
                continue;
            }
            let max_ambiguous = candidate
                .nodes
                .iter()
                .filter_map(|n| n.ambiguous_drives.get(ds).copied())
                .max();
            if let Some(path_count) = max_ambiguous {
                drive_bind_blockers.push(BlockingReason {
                    code: "drive_path_ambiguous".into(),
                    message: format!(
                        "驱动器 {ds} 在所有可见节点均存在多条重复路径（最多 {path_count} 条），无法唯一绑定"
                    ),
                    device_serial: Some(ds.clone()),
                });
            } else {
                drive_bind_blockers.push(BlockingReason {
                    code: "drive_not_visible".into(),
                    message: format!("驱动器 {ds} 在全集群在线节点均不可见"),
                    device_serial: Some(ds.clone()),
                });
            }
        }
    }
    if !drive_bind_blockers.is_empty() {
        return Err(PreflightFailure {
            status: StatusCode::PRECONDITION_FAILED,
            error: "preflight_failed",
            detail: drive_bind_blockers[0].message.clone(),
            blocking_reasons: drive_bind_blockers,
        });
    }

    // 纵深防御：核对所有目标设备（机械手 + 全部驱动器）均至少在 1 个在线节点可见且 PR 空闲。
    let effective_drive_set: BTreeSet<&str> =
        effective_drive_serials.iter().map(String::as_str).collect();
    let scoped_changer_pr = requested_port.map(|port| {
        let missing = crate::daemon::discovery::PrObservation::probe_error(format!(
            "机械手 {changer_serial} 目标端口 {port} 存在缺少 PR 观测的路径"
        ));
        let evidence: Vec<_> = candidate
            .nodes
            .iter()
            .flat_map(|node| {
                node.changer_path_details
                    .iter()
                    .map(move |path| (node.node_id, path))
            })
            .filter(|(_, path)| {
                path.fc_target_port.as_deref() == Some(port) || path.fc_target_port_error.is_some()
            })
            .filter(|(node, path)| {
                !explicit_evidence
                    .as_ref()
                    .is_some_and(|evidence| evidence.covers_pr_error(*node, path))
            })
            .map(|(_, path)| {
                if path.fc_target_port_error.is_some() {
                    &missing
                } else {
                    path.pr.as_ref().unwrap_or(&missing)
                }
            })
            .collect();
        discover::merge_device_pr(changer_serial, "changer", &evidence)
    });
    let mut pr_blockers = Vec::new();
    // Selecting an FC path cannot erase a partial PR response on another path.
    if !frozen
        && candidate
            .nodes
            .iter()
            .flat_map(|node| &node.changer_path_details)
            .any(|path| {
                path.pr.as_ref().is_some_and(|pr| {
                    pr.error.is_some()
                        && ((!path.pr_unavailable && !pr.probe_skipped)
                            || pr.generation.is_some()
                            || pr.pr_occupied
                            || !pr.keys.is_empty()
                            || pr.holder_key.is_some()
                            || pr.holder_type.is_some())
                })
            })
    {
        pr_blockers.push(BlockingReason {
            code: "pr_probe_error".into(),
            message: "机械手端口 PR 回读不完整".into(),
            device_serial: Some(changer_serial.to_owned()),
        });
    }
    for aggregate in &candidate.pr_status {
        // Initial admission rejects occupancy on any port. During a frozen
        // switch the chosen port must be readable, and FDB verifies its
        // full registration evidence against the original holder.
        let pr = if aggregate.serial == changer_serial && (frozen || !aggregate.pr_occupied) {
            scoped_changer_pr.as_ref().unwrap_or(aggregate)
        } else {
            aggregate
        };
        let in_scope =
            pr.serial == changer_serial || effective_drive_set.contains(pr.serial.as_str());
        if !in_scope {
            continue;
        }
        if !pr.visible {
            pr_blockers.push(BlockingReason {
                code: "drive_not_visible".into(),
                message: format!("设备 {} 在全集群在线节点均不可见", pr.serial),
                device_serial: Some(pr.serial.clone()),
            });
        } else if pr.pr_occupied && !frozen {
            pr_blockers.push(BlockingReason {
                code: "pr_occupied".into(),
                message: format!("设备 {} 存在外部持久预留（PR）占用", pr.serial),
                device_serial: Some(pr.serial.clone()),
            });
        } else if pr.pr_unsupported {
            pr_blockers.push(BlockingReason {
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
            pr_blockers.push(BlockingReason {
                code: "pr_probe_error".into(),
                message: format!("设备 {} PR 状态探测失败：{err}", pr.serial),
                device_serial: Some(pr.serial.clone()),
            });
        }
    }
    if !pr_blockers.is_empty() {
        let is_pr_conflict = pr_blockers.iter().any(|r| r.code == "pr_occupied");
        let (status, error, detail) = if is_pr_conflict {
            let pr_msg = pr_blockers
                .iter()
                .find(|r| r.code == "pr_occupied")
                .map(|r| r.message.clone())
                .unwrap_or_else(|| pr_blockers[0].message.clone());
            (StatusCode::CONFLICT, "pr_occupied", pr_msg)
        } else {
            (
                StatusCode::PRECONDITION_FAILED,
                "preflight_failed",
                pr_blockers[0].message.clone(),
            )
        };
        return Err(PreflightFailure {
            status,
            error,
            detail,
            blocking_reasons: pr_blockers,
        });
    }

    crate::managed_catalog::validate_onboard_scope(changer_serial, &effective_drive_serials)
        .map_err(|error| PreflightFailure {
            status: StatusCode::PRECONDITION_FAILED,
            error: "invalid_device_scope",
            detail: error.to_string(),
            blocking_reasons: vec![BlockingReason {
                code: "invalid_device_scope".into(),
                message: error.to_string(),
                device_serial: Some(changer_serial.to_owned()),
            }],
        })?;

    Ok(ValidatedPreflight {
        device_models: candidate.device_models.clone(),
        changer_serial: candidate.changer_serial.clone(),
        changer_target_port: effective_port,
        drive_serials: effective_drive_serials,
    })
}

fn validate_basic_request(
    changer_serial: &str,
    req: &LibraryOnboardOptions,
) -> std::result::Result<Option<String>, String> {
    crate::managed_catalog::validate_onboard_serial(changer_serial)
        .map_err(|error| error.to_string())?;
    if let Some(name) = req.name.as_deref() {
        crate::library::validate_onboard_name(name)?;
    }
    let port = req
        .changer_target_port
        .as_deref()
        .map(|p| {
            crate::scsi::inquiry::normalize_fc_target_port(p)
                .map_err(|_| "changer_target_port 必须是有效的 FC WWPN".to_owned())
        })
        .transpose()?;
    Ok(port)
}

fn onboard_receipt(record: &LibraryOnboardRecord) -> Response {
    let status = match record.phase {
        LibraryOnboardPhase::Online => StatusCode::OK,
        LibraryOnboardPhase::Onboarding | LibraryOnboardPhase::Blocked => StatusCode::ACCEPTED,
    };
    reply(status, json!(record))
}

fn catalog_error_response(error: CatalogError) -> Response {
    match error {
        CatalogError::Invalid(detail) => reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_request", "detail": detail}),
        ),
        other => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "catalog_unavailable", "detail": format!("FDB 目录不可用：{other}")}),
        ),
    }
}

async fn handle_onboard_status(
    State(state): State<Arc<OnboardState>>,
    Path(serial): Path<String>,
) -> Response {
    match state
        .config
        .catalog
        .get_library_onboard_by_serial(&serial)
        .await
    {
        Ok(Some(record)) => reply(StatusCode::OK, json!(record)),
        Ok(None) => reply(
            StatusCode::NOT_FOUND,
            json!({"error": "onboard_not_found", "detail": "该机械手序列号的纳管记录不存在"}),
        ),
        Err(err) => catalog_error_response(err),
    }
}

async fn existing_onboard_response(
    config: &OnboardConfig,
    serial: &str,
    options: &LibraryOnboardOptions,
    normalized_port: Option<&str>,
    initial_read: bool,
    expected_namespace: Option<Uuid>,
) -> Option<Response> {
    let (existing, needs_registration) =
        match config.catalog.read_library_onboard_for_put(serial).await {
            Ok(Some(replay)) => replay,
            Ok(None) => return None,
            Err(error) => return Some(catalog_error_response(error)),
        };
    if expected_namespace.is_some_and(|namespace| existing.namespace != namespace) {
        return Some(acquisition::state_changed());
    }
    if !existing.matches_options(
        options.name.as_deref(),
        normalized_port,
        options.auto_resume,
    ) {
        return Some(reply(
            StatusCode::CONFLICT,
            json!({"error": "onboard_conflict", "detail": "该机械手序列号的纳管参数与原请求不一致"}),
        ));
    }
    if !initial_read {
        return Some(onboard_receipt(&existing));
    }
    Some(match existing.phase {
        LibraryOnboardPhase::Online => onboard_receipt(&existing),
        LibraryOnboardPhase::Onboarding => {
            replay_onboarding(config, existing, needs_registration).await
        }
        LibraryOnboardPhase::Blocked => {
            let basis = existing.clone();
            let resumed = config
                .catalog
                .admit_library_onboard_with_binding(
                    LibraryOnboardInput {
                        changer_serial: existing.changer_serial,
                        namespace: existing.namespace,
                        name: options.name.clone(),
                        changer_target_port: existing.changer_target_port,
                        requested_changer_target_port: normalized_port.map(str::to_owned),
                        auto_resume: options.auto_resume,
                        drive_serials: existing.drive_serials,
                    },
                    Some(&basis),
                    Default::default(),
                    expected_namespace.is_some(),
                    None,
                )
                .await;
            finish_admission(config, resumed).await
        }
    })
}

async fn handle_onboard_submit(
    State(state): State<Arc<OnboardState>>,
    Path(serial): Path<String>,
    request: Request,
) -> Response {
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), MAX_ONBOARD_BODY_BYTES).await else {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_request", "detail": "纳管请求体过长或读取失败"}),
        );
    };
    let req: LibraryOnboardOptions = match if bytes.is_empty() {
        Ok(LibraryOnboardOptions::default())
    } else {
        serde_json::from_slice(&bytes)
    } {
        Ok(req) => req,
        Err(err) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_request", "detail": format!("纳管请求 JSON 无效：{err}")}),
            );
        }
    };
    submit_onboard(&state.config, serial, req, None).await
}

#[derive(Clone, Copy)]
struct OnboardBinding {
    namespace: Uuid,
    initial_generation: Option<Option<Uuid>>,
}

async fn submit_onboard(
    config: &OnboardConfig,
    serial: String,
    req: LibraryOnboardOptions,
    binding: Option<OnboardBinding>,
) -> Response {
    let expected_namespace = binding.map(|binding| binding.namespace);
    if let Err(error) = crate::managed_catalog::validate_onboard_serial(&serial) {
        let reason = BlockingReason {
            code: "invalid_device_scope".into(),
            message: error.to_string(),
            device_serial: Some(serial.clone()),
        };
        return reply(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "invalid_device_scope", "detail": reason.message,
                "blocking_reasons": [reason],
            }),
        );
    }
    let normalized_port = match validate_basic_request(&serial, &req) {
        Ok(port) => port,
        Err(detail) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_request", "detail": detail}),
            );
        }
    };

    // Read the current record before initiating any physical discovery.
    if let Some(response) = existing_onboard_response(
        config,
        &serial,
        &req,
        normalized_port.as_deref(),
        true,
        expected_namespace,
    )
    .await
    {
        return response;
    }

    if let Some(binding) = binding {
        let Some(previous) = binding.initial_generation else {
            return acquisition::state_changed();
        };
        match config
            .catalog
            .prepared_library_acquire_target(&serial)
            .await
        {
            Ok(crate::library_acquire::AcquireTarget::Initial { previous: current })
                if current == previous => {}
            Ok(_) => {
                if let Some(response) = existing_onboard_response(
                    config,
                    &serial,
                    &req,
                    normalized_port.as_deref(),
                    false,
                    expected_namespace,
                )
                .await
                {
                    return response;
                }
                return acquisition::state_changed();
            }
            Err(error) => return catalog_error_response(error),
        }
    }

    // 2. 实时跨节点只读发现 + 严格前置校验（任何失败均返回 4xx 且零 FDB 写入）。
    let discovery = match discover::try_collect_cluster_discovery(&config.discover).await {
        Ok(response) => response,
        Err(detail) => {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error": "discovery_busy", "detail": detail}),
            );
        }
    };
    let preflight = match validate_preflight(&discovery, &serial, normalized_port.as_deref()) {
        Ok(valid) => valid,
        Err(failure) => {
            // 发现期间可能有并发操作登记了同一带库。
            if let Some(response) = existing_onboard_response(
                config,
                &serial,
                &req,
                normalized_port.as_deref(),
                false,
                expected_namespace,
            )
            .await
            {
                return response;
            }
            return reply(
                failure.status,
                json!({
                    "error": failure.error,
                    "detail": failure.detail,
                    "blocking_reasons": failure.blocking_reasons,
                    "node_errors": discovery.node_errors,
                }),
            );
        }
    };

    // 3. FDB 原子意图落盘 + 初始化驱动器级 HA 路由与原生逻辑带库支持。
    let outcome = config
        .catalog
        .admit_library_onboard_with_binding(
            LibraryOnboardInput {
                changer_serial: preflight.changer_serial,
                namespace: expected_namespace.unwrap_or_else(Uuid::new_v4),
                name: req.name,
                changer_target_port: preflight.changer_target_port,
                requested_changer_target_port: normalized_port,
                auto_resume: req.auto_resume,
                drive_serials: preflight.drive_serials,
            },
            None,
            preflight.device_models,
            expected_namespace.is_some(),
            binding.and_then(|binding| binding.initial_generation),
        )
        .await;
    finish_admission(config, outcome).await
}

async fn finish_admission(
    config: &OnboardConfig,
    outcome: std::result::Result<LibraryOnboardOutcome, CatalogError>,
) -> Response {
    match outcome {
        Ok(LibraryOnboardOutcome::Conflict(detail)) => reply(
            StatusCode::CONFLICT,
            json!({"error": "onboard_conflict", "detail": detail}),
        ),
        Ok(
            LibraryOnboardOutcome::Admitted {
                library, record, ..
            }
            | LibraryOnboardOutcome::Resumed {
                library, record, ..
            },
        ) if record.phase == LibraryOnboardPhase::Onboarding => {
            replicate_onboard_record(config, &library.to_library_config(), record).await
        }
        Ok(
            LibraryOnboardOutcome::Existing { record, .. }
            | LibraryOnboardOutcome::Admitted { record, .. }
            | LibraryOnboardOutcome::Resumed { record, .. },
        ) => onboard_receipt(&record),
        Err(err) if matches!(err.domain(), CatalogError::Invalid(_)) => catalog_error_response(err),
        Err(err) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "onboard_indeterminate", "detail": format!("无法核实 FDB 纳管登记结果：{err}")}),
        ),
    }
}

async fn replay_onboarding(
    config: &OnboardConfig,
    record: LibraryOnboardRecord,
    needs_registration: bool,
) -> Response {
    if !needs_registration {
        return onboard_receipt(&record);
    }
    let library = LibraryConfig {
        changer_serial: record.changer_serial.clone(),
        changer_target_port: record.changer_target_port.clone(),
        drive_serials: record.drive_serials.clone(),
    };
    replicate_onboard_record(config, &library, record).await
}

async fn replicate_onboard_record(
    config: &OnboardConfig,
    library: &LibraryConfig,
    record: LibraryOnboardRecord,
) -> Response {
    if let Err(reason) = replicate_library_scope(config, library).await {
        let structured = format!("raft_replicate_failed: {reason}");
        warn!(
            "物理带库 {} 纳管 Raft 范围复制失败：{structured}",
            library.changer_serial
        );
        return match config
            .catalog
            .mark_library_onboard_blocked_if_onboarding(&record, &structured)
            .await
        {
            Ok(record) => onboard_receipt(&record),
            Err(err) => {
                warn!("无法更新带库 {} 的纳管回执：{err}", library.changer_serial);
                reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({
                        "error":"onboard_indeterminate",
                        "changer_serial":record.changer_serial,
                        "namespace":record.namespace,
                        "detail":format!("{structured}，无法确认纳管阻塞状态：{err}，请按序列号查询原回执")
                    }),
                )
            }
        };
    }
    onboard_receipt(&record)
}

/// 节点内部 Raft 复制端点：仅在本节点为当前 Raft Leader 时提交 `Command::RegisterLibrary`。
async fn handle_internal_replicate(
    State(state): State<Arc<OnboardState>>,
    request: Request,
) -> Response {
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), MAX_ONBOARD_BODY_BYTES).await else {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_request", "detail": "复制请求体过长"}),
        );
    };
    let req: ReplicateLibraryRequest = match serde_json::from_slice(&bytes) {
        Ok(req) => req,
        Err(err) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_request", "detail": format!("复制请求 JSON 无效：{err}")}),
            );
        }
    };
    let lib = LibraryConfig {
        changer_serial: req.changer_serial,
        changer_target_port: req.changer_target_port,
        drive_serials: req.drive_serials,
    };
    match state
        .config
        .catalog
        .may_advance_library_onboard(&lib.changer_serial)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            return reply(
                StatusCode::CONFLICT,
                json!({"error": "onboard_paused", "detail": "带库正在等待纳管续跑"}),
            );
        }
        Err(error) => return catalog_error_response(error),
    }
    match propose_local_register_library(
        &state.config.node_tx,
        &lib,
        state.config.replicate_timeout,
    )
    .await
    {
        Ok(()) => reply(StatusCode::OK, json!({"status": "replicated"})),
        Err(LocalProposeError::NotLeader(leader)) => reply(
            StatusCode::CONFLICT,
            json!({"error": "not_leader", "leader_id": leader}),
        ),
        Err(LocalProposeError::Failed(detail)) => reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "replicate_failed", "detail": detail}),
        ),
    }
}

enum LocalProposeError {
    NotLeader(u64),
    Failed(String),
}

async fn propose_local_register_library(
    node_tx: &Sender<NodeInput>,
    library: &LibraryConfig,
    timeout: Duration,
) -> std::result::Result<(), LocalProposeError> {
    let (reply_tx, reply_rx) = mpsc::channel();
    let cmd = Command::RegisterLibrary {
        changer_serial: library.changer_serial.clone(),
        changer_target_port: library.changer_target_port.clone(),
        drive_serials: library.drive_serials.clone(),
    };
    node_tx
        .send(NodeInput::Admin {
            cmd,
            reply: reply_tx,
        })
        .map_err(|_| LocalProposeError::Failed("本机 Raft 控制循环已退出".into()))?;
    let wait = tokio::task::spawn_blocking(move || reply_rx.recv_timeout(timeout));
    match wait.await {
        Ok(Ok(AdminReply::Ok(_))) => Ok(()),
        Ok(Ok(AdminReply::NotLeader(leader))) => Err(LocalProposeError::NotLeader(leader)),
        Ok(Ok(AdminReply::Rejected(reason))) => Err(LocalProposeError::Failed(reason)),
        Ok(Err(_)) => Err(LocalProposeError::Failed(
            "等待 Raft 提交新带库配置超时".into(),
        )),
        Err(err) => Err(LocalProposeError::Failed(format!(
            "等待 Raft 提案任务中断：{err}"
        ))),
    }
}

async fn forward_replicate_to_peer(
    endpoint: &str,
    library: &LibraryConfig,
    timeout: Duration,
) -> std::result::Result<(), LocalProposeError> {
    let body = serde_json::to_vec(&ReplicateLibraryRequest {
        changer_serial: library.changer_serial.clone(),
        changer_target_port: library.changer_target_port.clone(),
        drive_serials: library.drive_serials.clone(),
    })
    .expect("ReplicateLibraryRequest encodes");
    forward_internal_onboard(endpoint, INTERNAL_REPLICATE_PATH, body, timeout)
        .await
        .map(|_| ())
}

async fn forward_internal_onboard(
    endpoint: &str,
    path: &'static str,
    body: Vec<u8>,
    timeout: Duration,
) -> std::result::Result<Option<axum::body::Bytes>, LocalProposeError> {
    let endpoint_owned = endpoint.to_owned();
    let mut dispatched = false;
    let fut = async {
        let stream = tokio::net::TcpStream::connect(&endpoint_owned)
            .await
            .map_err(|e| {
                LocalProposeError::Failed(format!("连接 Leader 节点 {endpoint_owned} 失败：{e}"))
            })?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| {
                LocalProposeError::Failed(format!("与 Leader 节点 {endpoint_owned} 握手失败：{e}"))
            })?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header(axum::http::header::HOST, &endpoint_owned)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))
            .map_err(|e| LocalProposeError::Failed(format!("构造转发请求失败：{e}")))?;
        dispatched = true;
        let resp = sender.send_request(req).await.map_err(|e| {
            LocalProposeError::Failed(format!("向 {endpoint_owned} 转发复制请求失败：{e}"))
        })?;
        let status = resp.status();
        let bytes = Limited::new(
            resp.into_body(),
            if path == INTERNAL_FC_SWITCH_PATH {
                discover::MAX_PEER_DISCOVERY_BODY_BYTES
            } else {
                MAX_ONBOARD_BODY_BYTES
            },
        )
        .collect()
        .await
        .map_err(|e| {
            if e.downcast_ref::<LengthLimitError>().is_some() {
                LocalProposeError::Failed(format!("节点 {endpoint_owned} 复制响应体积超过上限"))
            } else {
                LocalProposeError::Failed(format!("读取复制响应失败：{e}"))
            }
        })?
        .to_bytes();
        if status.is_success() {
            return Ok(Some(bytes));
        }
        if path == INTERNAL_FC_SWITCH_PATH
            && status == StatusCode::PRECONDITION_FAILED
            && serde_json::from_slice::<serde_json::Value>(&bytes)
                .is_ok_and(|v| v["error"] == "not_attached")
        {
            return Ok(None);
        }
        if status == StatusCode::CONFLICT
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(leader) = val.get("leader_id").and_then(|v| v.as_u64())
        {
            return Err(LocalProposeError::NotLeader(leader));
        }
        Err(LocalProposeError::Failed(format!(
            "节点 {endpoint_owned} 复制失败（HTTP {}）：{}",
            status.as_u16(),
            String::from_utf8_lossy(&bytes)
        )))
    };

    match tokio::time::timeout(timeout, fut).await {
        // A peer that never received a probe cannot have observed a conflict.
        // Once sent, a lost reply must invalidate this scan.
        _ if path == INTERNAL_FC_SWITCH_PATH && !dispatched => Ok(None),
        Ok(res) => res,
        Err(_) => Err(LocalProposeError::Failed(format!(
            "向节点 {endpoint} 转发带库复制请求超时"
        ))),
    }
}

/// 通过共享 Raft 复制新物理带库设备范围；若本节点非 Leader，自动向当前 Leader 转发。
async fn replicate_library_scope(
    config: &OnboardConfig,
    library: &LibraryConfig,
) -> std::result::Result<(), String> {
    let mut target_leader: Option<u64> = None;
    let mut last_error = String::from("未能找到可用的 Raft Leader 提交新带库配置");
    let deadline = tokio::time::Instant::now() + 2 * config.replicate_timeout;

    loop {
        let timeout = config
            .replicate_timeout
            .min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        if timeout.is_zero() {
            break;
        }
        let res = match target_leader {
            None => propose_local_register_library(&config.node_tx, library, timeout).await,
            Some(id) if id == config.discover.local_node_id => {
                propose_local_register_library(&config.node_tx, library, timeout).await
            }
            Some(id) => {
                if let Some(addr) = config.discover.peers.get(&id) {
                    forward_replicate_to_peer(addr, library, timeout).await
                } else {
                    Err(LocalProposeError::Failed(format!(
                        "未知的 Raft Leader 节点 ID {id}"
                    )))
                }
            }
        };

        let retry_delay = match res {
            Ok(()) => return Ok(()),
            Err(LocalProposeError::NotLeader(0)) => {
                last_error = "集群当前无 Raft Leader，无法复制新带库配置".into();
                target_leader = None;
                Duration::from_millis(200)
            }
            Err(LocalProposeError::NotLeader(leader)) => {
                last_error = format!("重定向至 Raft Leader 节点 {leader}");
                target_leader = Some(leader);
                Duration::from_millis(50)
            }
            Err(LocalProposeError::Failed(msg)) => {
                last_error = msg;
                target_leader = None;
                Duration::from_millis(150)
            }
        };
        tokio::time::sleep_until((tokio::time::Instant::now() + retry_delay).min(deadline)).await;
    }

    Err(last_error)
}

/// 动态物理带库挂载器配置（每节点一份，驱动在线热拉起执行器、设备锁与路由注册）。
pub struct LibraryAttachConfig {
    pub discovery: Option<DiscoverConfig>,
    pub shared_ie: Option<super::shared_ie_gateway::SharedIeGatewayConfig>,
    pub node_id: u8,
    pub data_dir: PathBuf,
    pub policy: BatchPolicy,
    pub writable: bool,
    pub storage: ReadStorageBudget,
    pub catalog: Arc<ManagedCatalog>,
    pub registry: DynamicLibraryRegistry,
    pub node_tx: Sender<NodeInput>,
    pub provider_factory: Arc<dyn DeviceProviderFactory>,
    /// 本机设备锁回调（生产环境持有 `/run/lock/tape-rs/ltfsd-*.lock` flock 守卫，测试可注入空实现或临时目录锁）。
    pub lock_devices:
        Arc<dyn Fn(&LibraryConfig) -> crate::error::Result<Vec<Box<dyn Any + Send>>> + Send + Sync>,
}

const ATTACH_RETRY_BATCH: usize = 4;
const ATTACH_RETRY_BUDGET: Duration = Duration::from_millis(100);
const PENDING_POLL_INTERVAL: Duration = Duration::from_millis(25);
const RETRY_BASE_BACKOFF: Duration = Duration::from_millis(200);
const RETRY_MAX_BACKOFF: Duration = Duration::from_secs(5);
const MAX_RETRY_QUEUE_LEN: usize = 256;

/// 启动阶段按库隔离挂载的返回结果：仅包含成功获得设备锁并拉起执行器的带库，
/// 以及因设备锁冲突等原因暂时跳过、需由后台挂载器持续重试的带库序列号清单。
pub struct StartupAttachments {
    pub attached_configs: Vec<LibraryConfig>,
    pub runtimes: Vec<LibraryRuntime>,
    pub locks: Vec<Box<dyn Any + Send>>,
    pub skipped_libraries: Vec<String>,
}

fn validate_attachment_scope(
    rt: &tokio::runtime::Runtime,
    catalog: &ManagedCatalog,
    managed: &ManagedPhysicalLibrary,
    route: ActiveLibraryRoute,
) -> std::result::Result<(), String> {
    let serial = &managed.changer_serial;
    if route.route.namespace != managed.namespace {
        return Err(format!(
            "catalog_mismatch: 带库 {serial} 的 namespace 与活动路由不符"
        ));
    }
    match rt.block_on(catalog.drive_ha_devices(serial, route)) {
        Ok(Some(devices)) if devices == managed.device_serials() => Ok(()),
        Ok(Some(_)) => Err(format!(
            "catalog_mismatch: 带库 {serial} 的登记设备与逐驱动器 FDB 路由不符"
        )),
        Ok(None) => Err(format!(
            "catalog_mismatch: 带库 {serial} 缺少逐驱动器 FDB 活动路由"
        )),
        Err(err) => Err(format!("catalog_unavailable: {err}")),
    }
}

/// 启动阶段按库隔离挂载所有 FDB 受管带库：
/// 若某台带库（例如处于 `blocked` 状态或已 `online` 但本机设备锁暂被占用）的设备锁或执行器拉起失败，
/// 保留 FDB 权威记录，节点本机故障仅在本机重试，绝不启动无锁执行器
/// 或注册到 `DynamicLibraryRegistry`，同时将其记录在 `skipped_libraries` 交由后台挂载器重试，
/// 让其他健康带库与控制面正常启动服务。
pub fn attach_startup_libraries(
    rt: &tokio::runtime::Runtime,
    config: &LibraryAttachConfig,
    entries: &[(ManagedPhysicalLibrary, ActiveLibraryRoute)],
) -> StartupAttachments {
    let mut attached_configs = Vec::new();
    let mut runtimes = Vec::new();
    let mut locks: Vec<Box<dyn Any + Send>> = Vec::new();
    let mut skipped_libraries = Vec::new();

    for (managed, route) in entries {
        let serial = &managed.changer_serial;
        match rt.block_on(config.catalog.may_attach_library_onboard(serial)) {
            Ok(true) => {}
            Ok(false) => {
                skipped_libraries.push(serial.clone());
                continue;
            }
            Err(error) => {
                warn!("读取带库 {serial} 启动纳管策略失败：{error}");
                skipped_libraries.push(serial.clone());
                continue;
            }
        }
        let lib_cfg = managed.to_library_config();
        if let Err(reason) = validate_attachment_scope(rt, &config.catalog, managed, *route) {
            warn!(
                "节点 {} 启动挂载隔离带库 {serial}：{reason}",
                config.node_id
            );
            if let Err(err) = rt.block_on(
                config
                    .catalog
                    .mark_initial_attachment_blocked(serial, &reason),
            ) {
                warn!("带库 {serial} 写入 blocked 状态失败：{err}");
            }
            skipped_libraries.push(serial.clone());
            continue;
        }

        let lib_locks = match (config.lock_devices)(&lib_cfg) {
            Ok(guards) => Arc::new(std::sync::Mutex::new(guards)),
            Err(err) => {
                let reason = format!("device_lock_failed: {err}");
                warn!(
                    "节点 {} 启动挂载带库 {serial} 设备锁失败，隔离该带库（其他带库与控制面继续启动）：{reason}",
                    config.node_id
                );
                if let Err(fdb_err) = rt.block_on(
                    config
                        .catalog
                        .mark_initial_attachment_blocked(serial, &reason),
                ) {
                    warn!(
                        "节点 {} 启动阶段写入带库 {serial} blocked 状态失败：{fdb_err}",
                        config.node_id
                    );
                }
                skipped_libraries.push(serial.clone());
                continue;
            }
        };

        match spawn_library_actors(config, &lib_cfg, &managed.device_models, *route, &lib_locks) {
            Ok(mut spawned) => {
                if let Some(owner) = spawned.reclaim_owner.take()
                    && let Err(err) = drive::spawn_local_reclaim(
                        owner,
                        config.node_id,
                        spawned.drive_handles.clone(),
                    )
                {
                    let reason = format!("actor_attach_failed: {err}");
                    stop_and_join_actors(&mut spawned.actors);
                    drop(spawned.drive_handles);
                    drop(lib_locks);
                    warn!(
                        "节点 {} 启动挂载带库 {serial} 本地回收线程失败，隔离该带库：{reason}",
                        config.node_id
                    );
                    let _ = rt.block_on(
                        config
                            .catalog
                            .mark_initial_attachment_blocked(serial, &reason),
                    );
                    skipped_libraries.push(serial.clone());
                    continue;
                }
                spawned.actors.clear();
                config.registry.register_library(
                    lib_cfg.clone(),
                    *route,
                    Some(spawned.changer_status),
                    spawned.drive_handles,
                    true,
                );
                config
                    .registry
                    .set_library_name(serial, managed.name.clone());
                attached_configs.push(lib_cfg);
                runtimes.extend(spawned.runtimes);
                locks.push(Box::new(lib_locks));
            }
            Err(reason) => {
                drop(lib_locks);
                warn!(
                    "节点 {} 启动挂载带库 {serial} 执行器失败，隔离该带库（其他带库与控制面继续启动）：{reason}",
                    config.node_id
                );
                let _ = rt.block_on(
                    config
                        .catalog
                        .mark_initial_attachment_blocked(serial, &reason),
                );
                skipped_libraries.push(serial.clone());
            }
        }
    }

    StartupAttachments {
        attached_configs,
        runtimes,
        locks,
        skipped_libraries,
    }
}

/// 启动后台动态物理带库挂载线程：接收来自共享 Raft 的 `LibraryHookEvent` 事件，
/// 从 FDB 核对权威路由后获取设备锁、拉起驱动器与机械手执行器、附加到 Raft 并注册到动态路由表。
pub fn spawn_library_attacher(
    config: LibraryAttachConfig,
) -> std::io::Result<(Sender<LibraryHookEvent>, thread::JoinHandle<()>)> {
    spawn_library_attacher_with_retries(config, Vec::new())
}

/// 同 [`spawn_library_attacher`]，同时将启动阶段跳过的带库序列号装入有界后台重试队列，
/// 以便设备锁释放或临时故障恢复后自动拉起执行器并恢复路由（包含已处于 `online` 的带库）。
pub fn spawn_library_attacher_with_retries(
    config: LibraryAttachConfig,
    initial_retry_serials: Vec<String>,
) -> std::io::Result<(Sender<LibraryHookEvent>, thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel::<LibraryHookEvent>();
    let handle = thread::Builder::new()
        .name(format!("ltfsd-attach-n{}", config.node_id))
        .spawn(move || run_library_attacher(config, rx, initial_retry_serials))?;
    Ok((tx, handle))
}

// Keep the entire library's flock set alive until all its workers and probes exit.
// The mutex makes the Send-only guards shareable. The workers never lock it.
type DeviceLocks = Arc<std::sync::Mutex<Vec<Box<dyn Any + Send>>>>;

struct SpawnedActor {
    exec: Sender<ExecRequest>,
    handle: thread::JoinHandle<()>,
}

fn stop_and_join_actors(actors: &mut Vec<SpawnedActor>) {
    for actor in actors.iter() {
        let _ = actor.exec.send(ExecRequest::Shutdown { done: None });
    }
    for actor in actors.drain(..) {
        let _ = actor.handle.join();
    }
}

struct SpawnedLibraryActors {
    runtimes: Vec<LibraryRuntime>,
    changer_status: SharedStatus,
    drive_handles: Vec<drive::DriveHandle>,
    actors: Vec<SpawnedActor>,
    reclaim_owner: Option<DeviceCatalog>,
}

struct PendingAttachment {
    authoritative: LibraryConfig,
    route: ActiveLibraryRoute,
    name: Option<String>,
    changer_status: SharedStatus,
    drive_handles: Vec<drive::DriveHandle>,
    actors: Vec<SpawnedActor>,
    reclaim_owner: Option<DeviceCatalog>,
    locks: Vec<Box<dyn Any + Send>>,
    reply_rx: Receiver<crate::error::Result<()>>,
}

impl Drop for PendingAttachment {
    fn drop(&mut self) {
        if !self.actors.is_empty() {
            stop_and_join_actors(&mut self.actors);
        }
        self.drive_handles.clear();
        self.locks.clear();
    }
}

struct AppliedLibraryBinding {
    library: Option<LibraryConfig>,
    fc: Option<(u64, Option<u64>)>,
    refresh_pending: bool,
}

struct RetryEntry {
    next_attempt: Instant,
    backoff: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachAttemptOutcome {
    AlreadyPresent,
    Pending,
    Failed,
}

struct DeviceAbsenceNotice {
    serial: String,
    device: String,
    observation: Arc<DeviceAbsenceObservation>,
    minimum_absence: Duration,
    completion: Sender<()>,
}

trait AttachBackend {
    fn node_id(&self) -> u8;
    fn read_reclaim_placement(&self, _serial: &str) -> ReclaimPlacementReply {
        Err("回收布局查询不可用".into())
    }
    fn read_pending_registrations(
        &self,
        _after: Option<&str>,
        _limit: usize,
    ) -> crate::daemon::multilib::PendingRegistrationsReply {
        Ok((None, Vec::new()))
    }
    fn record_raft_registration(
        &self,
        _library: &LibraryConfig,
    ) -> std::result::Result<(), String> {
        Ok(())
    }
    fn inspect_device_absence(&self, _notice: DeviceAbsenceNotice) {}
    fn record_fc_binding(
        &self,
        _library: &LibraryConfig,
        _revision: u64,
        _index: u64,
    ) -> std::result::Result<(), String> {
        Ok(())
    }
    fn refresh_snapshot_binding(
        &self,
        _managed: &ManagedPhysicalLibrary,
        _route: ActiveLibraryRoute,
        _revision: u64,
    ) -> std::result::Result<bool, String> {
        Ok(false)
    }
    fn load_managed(
        &self,
        serial: &str,
    ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>;
    fn list_managed(
        &self,
    ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>;
    fn managed_serials_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> std::result::Result<Vec<String>, String> {
        Ok(self
            .list_managed()?
            .into_iter()
            .map(|(managed, _)| managed.changer_serial)
            .filter(|serial| after.is_none_or(|after| serial.as_str() > after))
            .take(limit)
            .collect())
    }
    fn may_attach(&self, _serial: &str) -> std::result::Result<bool, String> {
        Ok(true)
    }
    fn start_reclaim(
        &self,
        owner: DeviceCatalog,
        drives: Vec<drive::DriveHandle>,
    ) -> crate::error::Result<()> {
        drive::spawn_local_reclaim(owner, self.node_id(), drives)
    }
    fn mark_blocked(&self, serial: &str, reason: &str);
    fn prepare_attachment(
        &self,
        managed: &ManagedPhysicalLibrary,
        route: ActiveLibraryRoute,
    ) -> std::result::Result<PendingAttachment, String>;
}

struct ProductionAttachBackend {
    rt: tokio::runtime::Runtime,
    config: Arc<LibraryAttachConfig>,
    absence_slot: Arc<tokio::sync::Semaphore>,
    switch_slots: Arc<tokio::sync::Semaphore>,
    local_lock_failures: std::sync::Mutex<BTreeSet<String>>,
}

impl ProductionAttachBackend {
    fn new(rt: tokio::runtime::Runtime, config: LibraryAttachConfig) -> Self {
        Self {
            rt,
            config: Arc::new(config),
            local_lock_failures: Default::default(),
            absence_slot: Arc::new(tokio::sync::Semaphore::new(
                crate::daemon::multilib::MAX_ABSENCE_NOTICES,
            )),
            switch_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
}

impl AttachBackend for ProductionAttachBackend {
    fn node_id(&self) -> u8 {
        self.config.node_id
    }

    fn read_reclaim_placement(&self, serial: &str) -> ReclaimPlacementReply {
        self.rt.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(250),
                self.config.catalog.active_reclaim_drive_placement(serial),
            )
            .await
            .map_err(|_| "查询回收布局超时".to_owned())?
            .map_err(|err| err.to_string())
        })
    }

    fn read_pending_registrations(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> crate::daemon::multilib::PendingRegistrationsReply {
        self.rt.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(500),
                self.config
                    .catalog
                    .pending_raft_registrations_page(after, limit),
            )
            .await
            .map_err(|_| PendingRegistrationsError::Timeout)?
            .map_err(|error| PendingRegistrationsError::Read(error.to_string()))
        })
    }

    fn record_raft_registration(&self, library: &LibraryConfig) -> std::result::Result<(), String> {
        self.rt.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(500),
                self.config
                    .catalog
                    .confirm_onboard_raft_registration_at(library, 0, 0),
            )
            .await
            .map_err(|_| "记录 Raft 带库登记回执超时".to_owned())?
            .map_err(|error| error.to_string())
        })
    }

    fn inspect_device_absence(&self, notice: DeviceAbsenceNotice) {
        let switch_slots = self.switch_slots.clone();
        // Hold completion until this bounded task exits, including on failure.
        let Ok(slot) = self.absence_slot.clone().try_acquire_owned() else {
            return;
        };
        let config = self.config.clone();
        let lock_failed = self
            .local_lock_failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&notice.serial);
        self.rt.spawn(async move {
            let DeviceAbsenceNotice {
                serial,
                device,
                observation,
                minimum_absence,
                completion,
            } = notice;
            if let Err(reason) = inspect_device_absence(
                &config,
                &serial,
                &device,
                &observation,
                minimum_absence,
                lock_failed,
                &switch_slots,
            )
            .await
            {
                warn!("复核带库 {serial} 设备 {device} 的探测状态失败：{reason}");
            }
            drop(slot);
            drop(completion);
        });
    }

    fn record_fc_binding(
        &self,
        library: &LibraryConfig,
        revision: u64,
        index: u64,
    ) -> std::result::Result<(), String> {
        self.rt.block_on(async {
            tokio::time::timeout(
                Duration::from_millis(500),
                self.config
                    .catalog
                    .confirm_onboard_raft_registration_at(library, revision, index),
            )
            .await
            .map_err(|_| "记录 Raft FC 切换回执超时".to_owned())?
            .map_err(|error| error.to_string())?;
            if self
                .config
                .registry
                .changer(&library.changer_serial)
                .is_some()
                && let Some((managed, route)) = self
                    .config
                    .catalog
                    .get_active_managed_library(&library.changer_serial)
                    .await
                    .map_err(|error| error.to_string())?
                && managed.to_library_config() == *library
            {
                self.config.registry.upsert_metadata_route(
                    managed.to_library_config(),
                    route,
                    managed.name,
                );
            }
            Ok(())
        })
    }

    fn refresh_snapshot_binding(
        &self,
        managed: &ManagedPhysicalLibrary,
        route: ActiveLibraryRoute,
        revision: u64,
    ) -> std::result::Result<bool, String> {
        let library = managed.to_library_config();
        let current = self
            .rt
            .block_on(self.config.catalog.onboard_attachment_fc_revision(&library))
            .map_err(|error| error.to_string())?;
        if current != revision {
            return Ok(false);
        }
        if self
            .config
            .registry
            .changer(&library.changer_serial)
            .is_some()
        {
            self.config
                .registry
                .upsert_metadata_route(library, route, managed.name.clone());
        }
        Ok(true)
    }

    fn load_managed(
        &self,
        serial: &str,
    ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String> {
        self.rt
            .block_on(self.config.catalog.get_active_managed_library(serial))
            .map_err(|e| format!("catalog_unavailable: {e}"))
    }

    fn list_managed(
        &self,
    ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String> {
        self.rt
            .block_on(self.config.catalog.list_active_managed_libraries())
            .map_err(|e| format!("catalog_unavailable: {e}"))
    }

    fn managed_serials_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> std::result::Result<Vec<String>, String> {
        self.rt
            .block_on(
                self.config
                    .catalog
                    .managed_library_serials_page(after, limit),
            )
            .map_err(|err| err.to_string())
    }

    fn may_attach(&self, serial: &str) -> std::result::Result<bool, String> {
        self.rt
            .block_on(self.config.catalog.may_attach_library_onboard(serial))
            .map_err(|err| err.to_string())
    }

    fn mark_blocked(&self, serial: &str, reason: &str) {
        if let Err(fdb_err) = self.rt.block_on(
            self.config
                .catalog
                .mark_initial_attachment_blocked(serial, reason),
        ) {
            warn!(
                "节点 {} 写入带库 {serial} blocked 状态失败：{fdb_err}",
                self.config.node_id
            );
        }
    }

    fn prepare_attachment(
        &self,
        managed: &ManagedPhysicalLibrary,
        route: ActiveLibraryRoute,
    ) -> std::result::Result<PendingAttachment, String> {
        validate_attachment_scope(&self.rt, &self.config.catalog, managed, route)?;
        let authoritative = managed.to_library_config();
        let fc_revision = self
            .rt
            .block_on(
                self.config
                    .catalog
                    .onboard_attachment_fc_revision(&authoritative),
            )
            .map_err(|error| format!("fc_binding_unavailable: {error}"))?;
        let locks = (self.config.lock_devices)(&authoritative);
        {
            let mut failed = self
                .local_lock_failures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if locks.is_err() {
                failed.insert(authoritative.changer_serial.clone());
            } else {
                failed.remove(&authoritative.changer_serial);
            }
        }
        let locks = locks.map_err(|e| format!("device_lock_failed: {e}"))?;
        let locks = Arc::new(std::sync::Mutex::new(locks));
        let mut spawned = match spawn_library_actors(
            &self.config,
            &authoritative,
            &managed.device_models,
            route,
            &locks,
        ) {
            Ok(spawned) => spawned,
            Err(reason) => {
                drop(locks);
                return Err(reason);
            }
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        // A closed Raft input drops the reply sender. Use the same local
        // cleanup path as a shutdown during an outstanding attachment.
        let _ = self.config.node_tx.send(NodeInput::AttachRuntimes {
            library: authoritative.clone(),
            fc_revision,
            runtimes: spawned.runtimes,
            reply: reply_tx,
        });

        Ok(PendingAttachment {
            authoritative,
            route,
            name: managed.name.clone(),
            changer_status: spawned.changer_status,
            drive_handles: spawned.drive_handles,
            actors: spawned.actors,
            reclaim_owner: spawned.reclaim_owner,
            locks: vec![Box::new(locks)],
            reply_rx,
        })
    }
}

async fn inspect_device_absence(
    config: &LibraryAttachConfig,
    serial: &str,
    device: &str,
    observation: &DeviceAbsenceObservation,
    minimum_absence: Duration,
    lock_failed: bool,
    switch_slots: &tokio::sync::Semaphore,
) -> std::result::Result<(), String> {
    if !observation.active.load(Ordering::Acquire) {
        return Ok(());
    }
    let Some(record) = config
        .catalog
        .get_library_onboard_by_serial(serial)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    if record.phase == LibraryOnboardPhase::Online
        || !observation.confirms(&record, minimum_absence)
    {
        return Ok(());
    }
    let manually_paused = !record.auto_resume && record.phase == LibraryOnboardPhase::Blocked;
    if device == serial
        && !manually_paused
        && record.changer_target_port.is_some()
        && let Some(discover) = &config.discovery
    {
        // Reserve capacity for short absence checks even if FC peers stall.
        let Ok(_scan) = switch_slots.try_acquire() else {
            return Ok(());
        };
        return try_switch_fc_binding(
            &config.catalog,
            discover,
            &FcSwitchProbe {
                registry: config.registry.clone(),
                provider_factory: config.provider_factory.clone(),
            },
            &record,
            &observation.active,
        )
        .await;
    }
    if observation.visible {
        return Ok(());
    }
    let reason = if lock_failed {
        format!("device_lock_failed: 本机锁冲突且集群暂无设备 {device} 的候选节点")
    } else {
        format!("device_not_visible({device}): 暂无可唯一绑定设备的在线执行节点")
    };
    config
        .catalog
        .mark_onboard_device_absent(&record, &observation.active, &reason)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Clone)]
struct FcSwitchProbe {
    registry: DynamicLibraryRegistry,
    provider_factory: Arc<dyn DeviceProviderFactory>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FcSwitchRequest {
    serial: String,
    token: Uuid,
}

async fn handle_internal_fc_switch(
    State(state): State<Arc<OnboardState>>,
    request: Request,
) -> Response {
    let Some(probe) = &state.config.switch_probe else {
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "fc_switch_probe_unavailable"}),
        );
    };
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), MAX_ONBOARD_BODY_BYTES).await else {
        return reply(StatusCode::BAD_REQUEST, json!({"error": "invalid_request"}));
    };
    let Ok(request) = serde_json::from_slice::<FcSwitchRequest>(&bytes) else {
        return reply(StatusCode::BAD_REQUEST, json!({"error": "invalid_request"}));
    };
    if probe.registry.changer(&request.serial).is_none() {
        return reply(
            StatusCode::PRECONDITION_FAILED,
            json!({"error":"not_attached"}),
        );
    }
    let evidence = collect_fc_evidence(
        &state.config.catalog,
        &state.config.discover,
        probe,
        &request,
    )
    .await;
    reply(StatusCode::OK, json!(evidence))
}

#[derive(Serialize, Deserialize)]
struct FcNodeEvidence {
    token: Uuid,
    namespace: Uuid,
    node: u64,
    report: crate::daemon::discovery::NodeDiscoveryReport,
    drives: BTreeMap<String, FcEvidence>,
    changers: BTreeMap<String, FcEvidence>,
    original_pr: Option<FcEvidence>,
}

type FcEvidence = crate::scsi::reservation::PrRegistrationEvidence;

async fn collect_fc_evidence(
    catalog: &ManagedCatalog,
    discover: &DiscoverConfig,
    probe: &FcSwitchProbe,
    request: &FcSwitchRequest,
) -> Result<Option<FcNodeEvidence>, String> {
    let serial = &request.serial;
    if probe.registry.changer(serial).is_none() {
        return Ok(None);
    }
    let record = catalog
        .onboard_fc_switch_record(serial, request.token)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("FC 切换探测令牌已失效")?;
    let scope: Vec<_> = std::iter::once(serial.clone())
        .chain(record.drive_serials.iter().cloned())
        .collect();
    let (report, permit) = discover::collect_local_onboard_scope(discover, &scope).await?;
    if discover.shared_ie
        && report
            .changers
            .iter()
            .filter(|ch| ch.serial == *serial)
            .flat_map(|ch| &ch.paths)
            .any(|p| p.shared_ie_out_of_range)
    {
        return Err("共享 I/E 地址范围无效，最多支持 256 个槽位".into());
    }
    if catalog
        .onboard_fc_switch_record(serial, request.token)
        .await
        .map_err(|e| e.to_string())?
        .as_ref()
        != Some(&record)
    {
        return Err("FC 切换探测令牌或登记范围已变化".into());
    }
    let deadline = Instant::now() + discover.node_timeout;
    let factory = probe.provider_factory.clone();
    let shared_ie = discover.shared_ie;
    let mut evidence = FcNodeEvidence {
        token: request.token,
        namespace: record.namespace,
        node: discover.local_node_id,
        report,
        drives: BTreeMap::new(),
        changers: BTreeMap::new(),
        original_pr: None,
    };
    let result = tokio::time::timeout_at(
        deadline.into(),
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            evidence.read_pr(factory.as_ref(), &record, deadline, shared_ie)?;
            Ok::<_, String>(evidence)
        }),
    )
    .await
    .map_err(|_| "替代端口 PR 回读超时")?
    .map_err(|e| e.to_string())?;
    if Instant::now() >= deadline {
        return Err("替代端口 PR 回读超时".into());
    }
    result.map(Some)
}

fn missing_drive_pr(drive: &crate::daemon::discovery::DiscoveredDrive) -> bool {
    matches!(drive.paths.as_slice(),[path] if path.pr_unavailable && !drive.pr.pr_occupied && drive.pr.keys.is_empty()
    && drive.pr.generation.is_none() && drive.pr.holder_key.is_none() && drive.pr.holder_type.is_none() && drive.pr.error.is_some())
}

impl FcNodeEvidence {
    fn read_pr(
        &mut self,
        factory: &dyn DeviceProviderFactory,
        record: &LibraryOnboardRecord,
        deadline: Instant,
        shared_ie: bool,
    ) -> Result<(), String> {
        let serial = &record.changer_serial;
        let original = record
            .changer_target_port
            .as_deref()
            .ok_or("当前机械手无 FC 控制端口")?;
        let unresolved = |spec: &DynamicDeviceSpec| {
            self.report
                .unresolved_devices
                .iter()
                .any(|p| p.may_match(spec))
        };
        // A node with no changer can still prove a uniquely bound drive.
        for drive in &self.report.drives {
            let spec = DynamicDeviceSpec::drive(&drive.serial);
            if missing_drive_pr(drive)
                || !record.drive_serials.contains(&drive.serial)
                || drive.paths.len() != 1
                || !discover::path_transport_ready(&drive.paths[0])
                || unresolved(&spec)
            {
                continue;
            }
            let proof = match factory
                .open_scoped_read_until(&spec, deadline)
                .and_then(|d| {
                    let identity = crate::scsi::inquiry::standard_inquiry(d.as_ref())?;
                    if identity.peripheral_type != 1
                        || identity.vendor != drive.vendor
                        || identity.product != drive.product
                    {
                        return Err(TapeError::Refused {
                            reason: format!("驱动器 {} 的类型、厂商或型号已变化", drive.serial),
                        });
                    }
                    verify_observed_nexus(d.as_ref(), &drive.paths[0])?;
                    read_switch_pr(d.as_ref(), Some(&drive.pr))
                }) {
                Ok(pr) => pr,
                Err(error) if fc_read_unavailable(&error) => continue,
                Err(error) => return Err(error.to_string()),
            };
            self.drives.insert(drive.serial.clone(), proof);
        }
        let Some(changer) = self.report.changers.iter().find(|c| c.serial == *serial) else {
            return Ok(());
        };
        for port in &changer.fc_target_ports {
            let mut spec = DynamicDeviceSpec::changer(serial, Some(port.clone()));
            spec.expected_model = Some((changer.vendor.clone(), changer.product.clone()));
            let mut paths = changer
                .paths
                .iter()
                .filter(|p| p.fc_target_port.as_ref() == Some(port));
            let Some(path) = paths.next() else { continue };
            // Only reopen a path that was bindable on this node. Keep its
            // original inventory and PR observations in the report so that
            // verify_fc_observations still rejects missing or conflicting proof.
            if paths.next().is_some()
                || !discover::path_transport_ready(path)
                || unresolved(&spec)
                || changer
                    .paths
                    .iter()
                    .any(|p| p.fc_target_port_error.is_some())
            {
                continue;
            }
            if !path.unconfirmed_dte
                && path.dvcid_drive_serials.as_ref() == Some(&record.drive_serials)
                && path.loaded_drive_serials.is_some()
                && path.dvcid_error.is_none()
            {
                match read_fc_changer_proof(
                    factory,
                    &spec,
                    &record.drive_serials,
                    path,
                    deadline,
                    path.pr.as_ref(),
                    shared_ie,
                ) {
                    Ok(pr) => {
                        self.changers.insert(port.clone(), pr);
                        continue;
                    }
                    Err(FcSwitchProofError::Unbindable) => continue,
                    Err(FcSwitchProofError::Path(error)) if fc_read_unavailable(&error) => {
                        continue;
                    }
                    Err(FcSwitchProofError::Path(error)) => return Err(error.to_string()),
                    Err(FcSwitchProofError::Scope(error)) => return Err(error),
                }
            }
            // A failed inventory can still leave the original PR readable.
            if port == original {
                match factory
                    .open_scoped_read_until(&spec, deadline)
                    .and_then(|d| {
                        if path.fc_nexus.is_some() {
                            verify_observed_nexus(d.as_ref(), path)?;
                        }
                        read_switch_pr(d.as_ref(), path.pr.as_ref())
                    }) {
                    Ok(pr) => self.original_pr = Some(pr),
                    Err(e) if fc_read_unavailable(&e) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        Ok(())
    }
}

/// Only the leader's no-candidate notice can initiate a probe. A peer may
/// service the same durable freeze token using its own locally locked devices.
async fn try_switch_fc_binding(
    catalog: &ManagedCatalog,
    discover: &DiscoverConfig,
    probe: &FcSwitchProbe,
    record: &LibraryOnboardRecord,
    observation_active: &AtomicBool,
) -> std::result::Result<(), String> {
    let serial = &record.changer_serial;
    let token = match catalog
        .start_onboard_fc_switch(record, Some(observation_active))
        .await
    {
        Ok(token) => token,
        Err(error) if matches!(error.domain(), CatalogError::OnboardPaused) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let request = FcSwitchRequest {
        serial: serial.clone(),
        token,
    };
    let Err(detail) = scan_fc_switch(catalog, discover, probe, &request).await else {
        return Ok(());
    };
    catalog
        .mark_onboard_fc_probe_failed(
            record,
            token,
            &format!("changer_fc_switch_blocked: {detail}"),
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

// A failed FULL STATUS must not erase a successful discovery read on
// another path. Keep the comparison local to one serial or one WWPN.
fn verify_fc_observations(
    nodes: &[FcNodeEvidence],
    serial: &str,
    original: &str,
) -> Result<(), String> {
    use crate::daemon::discovery::PrObservation;
    let mut drives = BTreeMap::new();
    let mut ports = BTreeMap::new();
    for node in nodes {
        for (drive, proof) in &node.drives {
            drives.insert(drive.as_str(), PrObservation::from_status(&proof.status));
        }
        for (port, proof) in &node.changers {
            ports.insert(port.as_str(), PrObservation::from_status(&proof.status));
        }
        if let Some(proof) = &node.original_pr {
            ports.insert(original, PrObservation::from_status(&proof.status));
        }
    }
    for node in nodes {
        for drive in &node.report.drives {
            if let Some(proof) = drives.get(drive.serial.as_str())
                && drive.pr.error.is_none()
                && !drive.pr.pr_unsupported
                && &drive.pr != proof
            {
                return Err(format!(
                    "驱动器 {} 跨节点 PR 初读与完整证据不一致",
                    drive.serial
                ));
            }
        }
        for changer in node.report.changers.iter().filter(|c| c.serial == serial) {
            for path in &changer.paths {
                let Some(pr) = &path.pr else { continue };
                if pr.error.is_some() || pr.pr_unsupported {
                    if path.pr_unavailable && !pr.pr_occupied {
                        continue;
                    }
                    return Err("机械手 PR 初读不完整".into());
                }
                let Some(port) = &path.fc_target_port else {
                    if pr.pr_occupied {
                        return Err("机械手注册缺少 FC 端口身份".into());
                    }
                    continue;
                };
                match ports.get(port.as_str()) {
                    Some(full) if full != pr => {
                        return Err(format!("机械手端口 {port} 跨节点 PR 初读与完整证据不一致"));
                    }
                    None if pr.pr_occupied => {
                        return Err(format!("机械手端口 {port} 有注册但缺少完整 PR 证据"));
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

async fn scan_fc_switch(
    catalog: &ManagedCatalog,
    discover: &DiscoverConfig,
    probe: &FcSwitchProbe,
    request: &FcSwitchRequest,
) -> std::result::Result<(), String> {
    let serial = &request.serial;
    let record = catalog
        .onboard_fc_switch_record(serial, request.token)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("FC 切换探测令牌已失效")?;
    let original = record
        .changer_target_port
        .as_deref()
        .ok_or("当前机械手无 FC 控制端口")?;
    let mut scans = tokio::task::JoinSet::new();
    for (&node, endpoint) in &discover.peers {
        if node == discover.local_node_id {
            continue;
        }
        let endpoint = endpoint.clone();
        let body = serde_json::to_vec(request).unwrap();
        let timeout = discover.node_timeout * 2 + Duration::from_secs(1);
        scans.spawn(async move {
            let response =
                forward_internal_onboard(&endpoint, INTERNAL_FC_SWITCH_PATH, body, timeout).await;
            (node, response)
        });
    }
    let mut nodes = Vec::new();
    nodes.extend(collect_fc_evidence(catalog, discover, probe, request).await?);
    while let Some(result) = scans.join_next().await {
        let (node, response) = result.map_err(|e| e.to_string())?;
        // An unreachable or unattached peer contributes no evidence. A peer
        // reporting contradictory identity or ownership must stop this round.
        let bytes = match response {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(LocalProposeError::Failed(reason)) => return Err(reason),
            Err(LocalProposeError::NotLeader(_)) => return Err("FC 取证响应异常".into()),
        };
        let Some(evidence) =
            serde_json::from_slice::<Result<Option<FcNodeEvidence>, String>>(&bytes)
                .map_err(|_| "无法解析 FC 取证响应")??
        else {
            continue;
        };
        if evidence.node != node
            || evidence.token != request.token
            || evidence.namespace != record.namespace
        {
            return Err("FC 取证响应与当前节点、冻结令牌或目录不符".into());
        }
        nodes.push(evidence);
    }
    nodes.sort_by_key(|n| n.node);
    let managed = catalog
        .get_managed_library(serial)
        .await
        .map_err(|e| e.to_string())?
        .filter(|l| l.namespace == record.namespace)
        .ok_or("换绑时带库登记已变化")?;
    for node in &nodes {
        for (id, v, p) in node
            .report
            .changers
            .iter()
            .filter(|c| c.serial == *serial)
            .map(|c| (&c.serial, &c.vendor, &c.product))
            .chain(
                node.report
                    .drives
                    .iter()
                    .map(|d| (&d.serial, &d.vendor, &d.product)),
            )
        {
            if managed
                .device_models
                .get(id)
                .is_some_and(|(vendor, product)| vendor != v || product != p)
            {
                return Err(format!("设备 {id} 与纳管时确认的厂商或型号不一致"));
            }
        }
    }
    if discover::conflicting_rtpi(
        nodes
            .iter()
            .flat_map(|n| &n.report.changers)
            .filter(|c| c.serial == *serial)
            .flat_map(|c| &c.paths),
    ) {
        return Err(format!("机械手 {serial} 的 WWPN 与 RTPI 映射冲突"));
    }
    // A failure before READ KEYS still leaves the INQUIRY evidence intact.
    for drive in &record.drive_serials {
        if discover::conflicting_rtpi(
            nodes
                .iter()
                .flat_map(|n| &n.report.drives)
                .filter(|d| d.serial == *drive)
                .flat_map(|d| &d.paths),
        ) {
            return Err(format!("驱动器 {drive} 的 WWPN 与 RTPI 映射冲突"));
        }
        if discover::conflicting_drive_identity(
            nodes
                .iter()
                .flat_map(|n| &n.report.drives)
                .filter(|d| d.serial == *drive),
            nodes
                .iter()
                .flat_map(|n| &n.report.changers)
                .filter(|c| c.serial == *serial)
                .flat_map(|ch| &ch.paths)
                .filter_map(|p| p.dvcid_models.get(drive)),
        ) {
            return Err(format!("驱动器 {drive} 的厂商或型号冲突"));
        }
    }
    for node in &mut nodes {
        node.report.drives.retain(|d| !missing_drive_pr(d));
    }
    verify_fc_observations(&nodes, serial, original)?;
    let reports = nodes
        .iter_mut()
        .map(|n| (n.node, None, std::mem::take(&mut n.report)))
        .collect();
    let scan = discover::aggregate_cluster_discovery(reports, Vec::new(), &BTreeSet::new());
    let candidate = scan
        .candidates
        .iter()
        .find(|c| c.changer_serial == *serial)
        .ok_or("持锁节点均缺少机械手路径")?;
    let mut proof = BTreeMap::new();
    for drive in &record.drive_serials {
        let copies = nodes
            .iter_mut()
            .filter(|n| {
                candidate.nodes.iter().any(|view| {
                    view.node_id == n.node && node_uniquely_binds_drive(&scan, view, drive)
                })
            })
            .filter_map(|n| n.drives.remove(drive));
        let evidence = FcEvidence::combine(copies)
            .map_err(|reason| format!("驱动器 {drive} {reason}"))?
            .ok_or_else(|| format!("驱动器 {drive} 缺少唯一绑定的 PR 证据"))?;
        proof.insert(drive.clone(), evidence);
    }
    let original_pr = consistent_original_pr(&nodes, original)?;
    // All positive domains must agree with each other and with the chosen
    // path. Do not transplant their nexus mappings into the selected proof:
    // FDB must verify that proof against the durable attempts independently.
    let occupied = FcEvidence::combine(
        nodes
            .iter()
            .flat_map(|node| node.changers.values().chain(node.original_pr.iter()))
            .filter(|pr| !pr.status.keys.is_empty() || pr.status.holder.is_some())
            .cloned(),
    )?;
    // Validate complete paths only. Never combine DVCID fragments from
    // different changers, or combine proofs across attempts.
    for port in std::iter::once(original).chain(
        candidate
            .changer_target_ports
            .iter()
            .map(String::as_str)
            .filter(|p| *p != original),
    ) {
        let mode = if port == original {
            FcPreflight::Restore
        } else {
            FcPreflight::Rebind
        };
        if !validate_preflight_scope(&scan, serial, Some(port), mode)
            .is_ok_and(|p| p.drive_serials == record.drive_serials)
        {
            continue;
        }
        let paths = nodes.iter_mut().filter_map(|n| n.changers.remove(port));
        let Some(changer) = FcEvidence::combine(paths)? else {
            continue;
        };
        if let Some(registered) = occupied {
            FcEvidence::combine([registered, changer.clone()].into_iter())?;
        }
        proof.insert(serial.clone(), changer);
        if port == original {
            return catalog
                .cancel_onboard_fc_switch(&record, request.token, &proof, original_pr.as_ref())
                .await
                .map_err(|e| e.to_string());
        }
        // Never try a different port after a transaction rejection or lost reply.
        return catalog
            .commit_onboard_fc_switch(&record, request.token, port, &proof, original_pr.as_ref())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
    }
    Err("替代控制端口缺少完整的身份、DVCID、装载或 PR 证据".into())
}

fn consistent_original_pr(
    nodes: &[FcNodeEvidence],
    original: &str,
) -> Result<Option<FcEvidence>, String> {
    let reads = nodes
        .iter()
        .filter_map(|n| n.original_pr.as_ref().or_else(|| n.changers.get(original)))
        .cloned();
    FcEvidence::combine(reads).map_err(|reason| format!("原机械手端口 {reason}"))
}

enum FcSwitchProofError {
    Unbindable,
    Path(TapeError),
    Scope(String),
}

fn fc_read_unavailable(error: &TapeError) -> bool {
    matches!(
        error,
        TapeError::ScsiHost(_)
            | TapeError::Busy { .. }
            | TapeError::ScopedInquiryUnavailable { .. }
    )
}

// An I/O failure can disqualify a path only before it yields keys or
// after an unchanged, empty status. Never hide a new observation behind
// a later PR IN failure on this path.
fn read_switch_pr(
    device: &dyn crate::scsi::transport::ScsiTransport,
    initial: Option<&crate::daemon::discovery::PrObservation>,
) -> crate::error::Result<FcEvidence> {
    use crate::scsi::reservation;
    let (result, before_keys, _) = reservation::read_discovery_status(device, |_| {});
    let status = result.map_err(|error| {
        if !before_keys && fc_read_unavailable(&error) {
            TapeError::NotReady(format!("已读到 PR 注册表，持有者未核实：{error}"))
        } else {
            error
        }
    })?;
    let observed = crate::daemon::discovery::PrObservation::from_status(&status);
    if initial != Some(&observed) {
        return Err(TapeError::NotReady("FC 切换期间 PR 观测已变化".into()));
    }
    reservation::complete_fc_registration_evidence(device, status).map_err(|error| {
        if observed.pr_occupied && fc_read_unavailable(&error) {
            TapeError::NotReady(format!("已观测到 PR 占用，完整注册未核实：{error}"))
        } else {
            error
        }
    })
}

fn verify_observed_nexus(
    device: &dyn crate::scsi::transport::ScsiTransport,
    path: &crate::daemon::discovery::DiscoveredDevicePath,
) -> crate::error::Result<()> {
    if let Some(port) = &path.fc_target_port {
        if !crate::scsi::reservation::FcPrNexus::try_read(device)?.is_some_and(|n| {
            *port == format!("0x{:016x}", n.target)
                && path.fc_nexus == Some((n.initiator, n.relative_target))
        }) {
            return Err(TapeError::Refused {
                reason: "FC 路径复开时 initiator、WWPN 或 RTPI 无法确认".into(),
            });
        }
    }
    Ok(())
}

fn read_fc_changer_proof(
    factory: &dyn DeviceProviderFactory,
    changer: &DynamicDeviceSpec,
    drives: &[String],
    observed_path: &crate::daemon::discovery::DiscoveredDevicePath,
    deadline: Instant,
    initial: Option<&crate::daemon::discovery::PrObservation>,
    shared_ie: bool,
) -> Result<FcEvidence, FcSwitchProofError> {
    use crate::scsi::inquiry;
    let device =
        factory
            .open_scoped_read_until(changer, deadline)
            .map_err(|error| match error {
                TapeError::ScopedInquiryUnavailable { .. } => FcSwitchProofError::Path(error),
                _ => FcSwitchProofError::Scope(error.to_string()),
            })?;
    let expected_models = &observed_path.dvcid_models;
    let serial = changer
        .changer_serial
        .as_deref()
        .ok_or_else(|| FcSwitchProofError::Scope("替代路径缺少机械手序列号".into()))?;
    let port = changer
        .changer_target_port
        .as_deref()
        .and_then(|port| port.strip_prefix("0x"))
        .and_then(|port| u64::from_str_radix(port, 16).ok());
    if device.pr_target_port().map(|actual| actual.wwpn) != port || port.is_none() {
        return Err(FcSwitchProofError::Scope(
            "替代路径的实际 FC 目标端口已变化".into(),
        ));
    }
    let mut count = None;
    let mut models = BTreeMap::new();
    let descriptor =
        inquiry::standard_inquiry(device.as_ref()).map_err(FcSwitchProofError::Path)?;
    if descriptor.peripheral_type != 8
        || changer
            .expected_model
            .as_ref()
            .is_some_and(|(vendor, product)| {
                vendor != &descriptor.vendor || product != &descriptor.product
            })
    {
        return Err(FcSwitchProofError::Scope("机械手厂商或型号已变化".into()));
    }
    let mut unconfirmed = false;
    let mut invalid_ie = false;
    let mut duplicates = BTreeSet::new();
    let mut claims = BTreeSet::new();
    let inventory = crate::daemon::discovery::probe_changer_dvcid(
        device.as_ref(),
        serial,
        &descriptor,
        &mut count,
        &mut invalid_ie,
        &mut claims,
        &mut duplicates,
        &mut unconfirmed,
        &mut None,
        &mut models,
    );
    if count.is_some_and(|n| usize::from(n) != drives.len()) {
        return Err(FcSwitchProofError::Scope("驱动器数量已变化".into()));
    }
    if unconfirmed
        || claims.iter().any(|s| !drives.contains(s))
        || models
            .iter()
            .any(|(s, m)| expected_models.get(s).is_some_and(|v| v != m))
    {
        return Err(FcSwitchProofError::Scope(
            "驱动器范围、型号或装载状态已变化".into(),
        ));
    }
    if !duplicates.is_empty() {
        return Err(FcSwitchProofError::Scope(format!(
            "重复的 DVCID 驱动器序列号 {duplicates:?}"
        )));
    }
    if shared_ie && invalid_ie {
        return Err(FcSwitchProofError::Scope(
            "共享 I/E 地址范围无效，最多支持 256 个槽位".into(),
        ));
    }
    let (observed, loaded) = inventory.map_err(FcSwitchProofError::Path)?;
    if &models != expected_models {
        return Err(FcSwitchProofError::Scope(
            "替代端口的驱动器厂商或型号已变化".into(),
        ));
    }
    if observed != drives || observed_path.loaded_drive_serials.as_ref() != Some(&loaded) {
        return Err(FcSwitchProofError::Scope(
            "机械手端口的驱动器登记范围或装载状态已变化".into(),
        ));
    }
    let proof = read_switch_pr(device.as_ref(), initial).map_err(FcSwitchProofError::Path)?;
    // Nonempty tables already require a complete nexus during readback.
    // An empty table alone cannot authorize selecting this path.
    if proof.status.keys.is_empty()
        && crate::scsi::reservation::FcPrNexus::try_read(device.as_ref())
            .map_err(FcSwitchProofError::Path)?
            .is_none()
    {
        return Err(FcSwitchProofError::Unbindable);
    }
    verify_observed_nexus(device.as_ref(), observed_path)
        .map_err(|e| FcSwitchProofError::Scope(e.to_string()))?;
    Ok(proof)
}

fn spawn_library_actors(
    config: &LibraryAttachConfig,
    authoritative: &LibraryConfig,
    models: &BTreeMap<String, (String, String)>,
    route: ActiveLibraryRoute,
    locks: &DeviceLocks,
) -> std::result::Result<SpawnedLibraryActors, String> {
    let serial = &authoritative.changer_serial;
    let dir = config.data_dir.join("libraries").join(serial);
    std::fs::create_dir_all(&dir).map_err(|e| format!("actor_attach_failed: {e}"))?;

    let owner = DeviceCatalog {
        serial: serial.clone(),
        route,
        catalog: config.catalog.clone(),
        storage: config.storage,
    };

    let mut runtimes = Vec::with_capacity(authoritative.drive_serials.len() + 1);
    let mut drive_handles = Vec::with_capacity(authoritative.drive_serials.len());
    let mut actors = Vec::with_capacity(authoritative.drive_serials.len() + 1);

    for drive_serial in &authoritative.drive_serials {
        let factory = Arc::clone(&config.provider_factory);
        let actor_locks = Arc::clone(locks);
        let mut spec = DynamicDeviceSpec::drive(drive_serial.clone());
        spec.expected_model = models.get(drive_serial).cloned();
        let files = match FileService::with_options(
            dir.join(format!("fdb-drive-{drive_serial}")),
            config.policy,
            None,
        ) {
            Ok(files) => files,
            Err(e) => {
                stop_and_join_actors(&mut actors);
                return Err(format!("actor_attach_failed: {e}"));
            }
        };
        let requires_fc = authoritative.changer_target_port.is_some();
        let (runtime, handle, join_handle) = match drive::spawn_drive_actor_with_probe(
            owner.clone(),
            drive_serial.clone(),
            config.node_id,
            files,
            config.node_tx.clone(),
            drive::DriveActorOptions {
                writable: config.writable,
                shared_ie: config.shared_ie.clone(),
            },
            (
                factory.periodic_drive_probe(&spec, requires_fc),
                move || {
                    let _device_locks = &actor_locks;
                    factory.open_actor_drive(&spec, requires_fc)
                },
            ),
        ) {
            Ok(spawned) => spawned,
            Err(e) => {
                stop_and_join_actors(&mut actors);
                return Err(format!("actor_attach_failed: {e}"));
            }
        };
        actors.push(SpawnedActor {
            exec: runtime.exec.clone(),
            handle: join_handle,
        });
        runtimes.push(runtime);
        drive_handles.push(handle);
    }

    let reclaim_owner = config.writable.then(|| owner.clone());

    let factory = Arc::clone(&config.provider_factory);
    let actor_locks = Arc::clone(locks);
    let changer_catalog = owner.catalog.clone();
    let changer_serial = serial.clone();
    let changer_model = models.get(serial).cloned();
    let (changer_rt, changer_join) = match changer::spawn_changer_actor_with_placement(
        owner,
        authoritative.drive_serials.clone(),
        config.node_id,
        config.node_tx.clone(),
        config.writable,
        false,
        config.shared_ie.clone(),
        runtimes
            .iter()
            .map(|runtime| runtime.status.clone())
            .collect(),
        move |probe| {
            let _device_locks = &actor_locks;
            let port =
                futures_executor::block_on(changer_catalog.onboard_changer_port(&changer_serial))
                    .map_err(crate::daemon::drive::catalog)?;
            let mut spec = DynamicDeviceSpec::changer(changer_serial.clone(), port);
            spec.expected_model = changer_model.clone();
            let device = factory.open_scoped(&spec)?;
            // This opener also supplies the capability poll. INQUIRY alone
            // cannot qualify an executor for an FC reservation domain.
            if let Some(port) = &spec.changer_target_port
                && !probe.matches_port(device.as_ref(), port)?
            {
                return Err(TapeError::NotReady(
                    "机械手执行路径缺少匹配的 FC initiator、WWPN 或 RTPI".into(),
                ));
            }
            Ok(device)
        },
    ) {
        Ok(spawned) => spawned,
        Err(e) => {
            stop_and_join_actors(&mut actors);
            return Err(format!("actor_attach_failed: {e}"));
        }
    };
    let changer_status = changer_rt.status.clone();
    actors.push(SpawnedActor {
        exec: changer_rt.exec.clone(),
        handle: changer_join,
    });
    runtimes.push(changer_rt);

    Ok(SpawnedLibraryActors {
        runtimes,
        changer_status,
        drive_handles,
        actors,
        reclaim_owner,
    })
}

struct AttachedLibrary {
    _locks: Vec<Box<dyn Any + Send>>,
    reclaim: Option<(DeviceCatalog, RetryEntry)>,
}

fn start_pending_reclaim(
    backend: &dyn AttachBackend,
    registry: &DynamicLibraryRegistry,
    serial: &str,
    attachment: &mut AttachedLibrary,
) {
    let Some((owner, retry)) = &mut attachment.reclaim else {
        return;
    };
    if retry.next_attempt > Instant::now() {
        return;
    }
    match backend.start_reclaim(owner.clone(), registry.drives_for_library(serial)) {
        Ok(()) => attachment.reclaim = None,
        Err(error) => {
            warn!(
                "节点 {} 启动带库 {serial} 的回收线程失败：{error}",
                backend.node_id()
            );
            retry.next_attempt = Instant::now() + retry.backoff;
            retry.backoff = retry.backoff.saturating_mul(2).min(RETRY_MAX_BACKOFF);
        }
    }
}

fn finalize_attachment(
    registry: &DynamicLibraryRegistry,
    attached: &mut BTreeMap<String, AttachedLibrary>,
    backend: &dyn AttachBackend,
    mut att: PendingAttachment,
) {
    let serial = att.authoritative.changer_serial.clone();
    let drive_count = att.authoritative.drive_serials.len();
    // Raft owns the actors after acknowledgement. Keep device locks while
    // retrying the independent reclaim worker, without attaching actors again.
    att.actors.clear();
    registry.register_library(
        att.authoritative.clone(),
        att.route,
        Some(att.changer_status.clone()),
        std::mem::take(&mut att.drive_handles),
        true,
    );
    registry.set_library_name(&serial, att.name.take());
    let mut library = AttachedLibrary {
        _locks: std::mem::take(&mut att.locks),
        reclaim: att.reclaim_owner.take().map(|owner| {
            (
                owner,
                RetryEntry {
                    next_attempt: Instant::now(),
                    backoff: RETRY_BASE_BACKOFF,
                },
            )
        }),
    };
    start_pending_reclaim(backend, registry, &serial, &mut library);
    attached.insert(serial.clone(), library);
    info!(
        "节点 {} 已动态挂载并注册物理带库 {serial}（驱动器 {drive_count} 台）",
        backend.node_id()
    );
}

struct RetryQueue {
    entries: BTreeMap<String, RetryEntry>,
    limit: usize,
    base_backoff: Duration,
    reconcile_at: Option<Instant>,
    cursor: Option<String>,
    rescan: bool,
}

impl RetryQueue {
    fn new(limit: usize, base_backoff: Duration) -> Self {
        Self {
            entries: BTreeMap::new(),
            limit,
            base_backoff,
            reconcile_at: None,
            cursor: None,
            rescan: false,
        }
    }

    fn schedule(&mut self, serial: String) {
        let now = Instant::now();
        if let Some(entry) = self.entries.get_mut(&serial) {
            entry.backoff = entry.backoff.saturating_mul(2).min(RETRY_MAX_BACKOFF);
            entry.next_attempt = now + entry.backoff;
        } else if self.has_capacity() {
            self.entries.insert(
                serial,
                RetryEntry {
                    next_attempt: now + self.base_backoff,
                    backoff: self.base_backoff,
                },
            );
        } else {
            if self.reconcile_at.is_none() {
                warn!("带库挂载重试队列已满，容量释放后从 FDB 补齐未挂载的库");
                self.reconcile_at = Some(now);
            } else if self.cursor.as_ref().is_some_and(|cursor| &serial <= cursor) {
                self.rescan = true;
            }
        }
    }

    fn defer_failed(&mut self, serial: String) {
        if self.reconcile_at.is_some() {
            // Give this slot to the next registry page even if this library
            // remains unavailable. Revisit skipped earlier entries next pass.
            self.entries.remove(&serial);
            if self.cursor.as_ref().is_none_or(|cursor| &serial <= cursor) {
                self.rescan = true;
            }
        } else {
            self.schedule(serial);
        }
    }

    fn has_capacity(&self) -> bool {
        self.entries.len() < self.limit
    }

    fn waiting(&self, serial: &str) -> bool {
        self.entries
            .get(serial)
            .is_some_and(|entry| entry.next_attempt > Instant::now())
    }

    fn reconcile(
        &mut self,
        backend: &dyn AttachBackend,
        registry: &DynamicLibraryRegistry,
        pending: &BTreeMap<String, PendingAttachment>,
        applied: &BTreeMap<String, AppliedLibraryBinding>,
    ) {
        if !self.has_capacity() || self.reconcile_at.is_none_or(|at| at > Instant::now()) {
            return;
        }
        let limit = self.limit - self.entries.len();
        match backend.managed_serials_page(self.cursor.as_deref(), limit) {
            Ok(serials) => {
                let exhausted = serials.len() < limit;
                for serial in serials {
                    self.cursor = Some(serial.clone());
                    if !self.entries.contains_key(&serial)
                        && (!registry.contains_route(&serial)
                            || applied
                                .get(&serial)
                                .is_some_and(|binding| binding.refresh_pending))
                        && !pending.contains_key(&serial)
                    {
                        self.schedule(serial);
                    }
                }
                if exhausted {
                    self.cursor = None;
                    self.reconcile_at = std::mem::take(&mut self.rescan).then(Instant::now);
                }
            }
            Err(reason) => {
                warn!(
                    "节点 {} 补齐 FDB 带库挂载重试失败：{reason}",
                    backend.node_id()
                );
                self.reconcile_at = Some(Instant::now() + RETRY_MAX_BACKOFF);
            }
        }
    }
}

fn poll_pending_attachments(
    registry: &DynamicLibraryRegistry,
    backend: &dyn AttachBackend,
    pending: &mut BTreeMap<String, PendingAttachment>,
    held_locks: &mut BTreeMap<String, AttachedLibrary>,
    retry_queue: &mut RetryQueue,
    applied: &BTreeMap<String, AppliedLibraryBinding>,
) {
    let mut settled = Vec::new();
    let mut stopped = Vec::new();
    for (serial, att) in pending.iter() {
        match att.reply_rx.try_recv() {
            Ok(Ok(())) => settled.push((serial.clone(), Ok(()))),
            Ok(Err(TapeError::Ltfs(detail)))
                if detail == crate::daemon::multilib::ATTACH_SHUTDOWN =>
            {
                stopped.push(serial.clone())
            }
            Ok(Err(err)) => {
                settled.push((serial.clone(), Err(format!("actor_attach_failed: {err}"))))
            }
            Err(TryRecvError::Disconnected) => stopped.push(serial.clone()),
            Err(TryRecvError::Empty) => {}
        }
    }
    for serial in stopped {
        // Drop joins the local actors before releasing their locks. Only a
        // leader with sustained absence evidence can pause the shared intent.
        pending.remove(&serial);
        retry_queue.entries.remove(&serial);
    }
    for (serial, outcome) in settled {
        if let Some(mut att) = pending.remove(&serial) {
            match outcome {
                Ok(()) => {
                    if applied
                        .get(&serial)
                        .is_some_and(|binding| binding.refresh_pending)
                    {
                        retry_queue.schedule(serial.clone());
                    } else {
                        retry_queue.entries.remove(&serial);
                    }
                    if let Some(binding) = applied.get(&serial)
                        && binding.fc.is_some()
                        && let Some(library) = &binding.library
                        && library.drive_serials == att.authoritative.drive_serials
                    {
                        // The runtime resolves the control port from FDB when it
                        // opens the device. Publish the binding this node applied.
                        att.authoritative = library.clone();
                    }
                    finalize_attachment(registry, held_locks, backend, att);
                }
                Err(reason) => {
                    drop(att);
                    warn!(
                        "节点 {} 挂起的带库 {serial} 动态挂载最终失败：{reason}",
                        backend.node_id()
                    );
                    backend.mark_blocked(&serial, &reason);
                    if retry_queue.has_capacity() {
                        retry_queue.schedule(serial);
                    } else {
                        retry_queue.defer_failed(serial);
                    }
                }
            }
        }
    }
}

fn start_or_queue_attachment(
    registry: &DynamicLibraryRegistry,
    backend: &dyn AttachBackend,
    pending: &mut BTreeMap<String, PendingAttachment>,
    managed: &ManagedPhysicalLibrary,
    route: ActiveLibraryRoute,
) -> AttachAttemptOutcome {
    let serial = managed.changer_serial.clone();
    if registry.contains_route(&serial) {
        return AttachAttemptOutcome::AlreadyPresent;
    }
    if pending.contains_key(&serial) {
        return AttachAttemptOutcome::Pending;
    }
    if pending.len() >= MAX_RETRY_QUEUE_LEN {
        return AttachAttemptOutcome::Failed;
    }
    match backend.may_attach(&serial) {
        Ok(true) => {}
        Ok(false) => return AttachAttemptOutcome::Failed,
        Err(err) => {
            warn!(
                "节点 {} 读取带库 {serial} 纳管续跑策略失败：{err}",
                backend.node_id()
            );
            return AttachAttemptOutcome::Failed;
        }
    }
    match backend.prepare_attachment(managed, route) {
        Ok(att) => {
            pending.insert(serial, att);
            AttachAttemptOutcome::Pending
        }
        Err(reason) => {
            warn!(
                "节点 {} 动态挂载物理带库 {serial} 失败：{reason}",
                backend.node_id()
            );
            backend.mark_blocked(&serial, &reason);
            AttachAttemptOutcome::Failed
        }
    }
}

fn poll_retry_queue(
    registry: &DynamicLibraryRegistry,
    backend: &dyn AttachBackend,
    pending: &mut BTreeMap<String, PendingAttachment>,
    retry_queue: &mut RetryQueue,
    applied: &mut BTreeMap<String, AppliedLibraryBinding>,
) {
    let now = Instant::now();
    let mut due: Vec<_> = retry_queue
        .entries
        .iter()
        .filter(|(serial, entry)| entry.next_attempt <= now && !pending.contains_key(*serial))
        .map(|(serial, entry)| (entry.next_attempt, serial.clone()))
        .collect();
    due.sort_unstable();
    for (_, serial) in due.into_iter().take(ATTACH_RETRY_BATCH) {
        if now.elapsed() >= ATTACH_RETRY_BUDGET || pending.len() >= MAX_RETRY_QUEUE_LEN {
            break;
        }
        if registry.contains_route(&serial)
            && applied
                .get(&serial)
                .is_none_or(|binding| !binding.refresh_pending)
        {
            retry_queue.entries.remove(&serial);
            continue;
        }
        match backend.load_managed(&serial) {
            Ok(Some((managed, route))) => {
                if let Some(binding) = applied.get_mut(&serial) {
                    let library = managed.to_library_config();
                    if binding
                        .library
                        .as_ref()
                        .is_some_and(|known| *known != library)
                    {
                        // A different FDB binding needs its own local Raft event.
                        retry_queue.entries.remove(&serial);
                        continue;
                    }
                    let result = match binding.fc {
                        Some((revision, Some(index))) => backend
                            .record_fc_binding(&library, revision, index)
                            .map(|()| true),
                        Some((revision, None)) => {
                            backend.refresh_snapshot_binding(&managed, route, revision)
                        }
                        None => Ok(true),
                    };
                    match result {
                        Ok(true) => binding.refresh_pending = false,
                        Ok(false) => {
                            retry_queue.entries.remove(&serial);
                            continue;
                        }
                        Err(error) => {
                            warn!("重试带库 {serial} 的 FC 绑定刷新失败：{error}");
                            retry_queue.defer_failed(serial);
                            continue;
                        }
                    }
                }
                match start_or_queue_attachment(registry, backend, pending, &managed, route) {
                    AttachAttemptOutcome::AlreadyPresent => {
                        retry_queue.entries.remove(&serial);
                    }
                    // Retain the current backoff until Raft acknowledges the attachment.
                    AttachAttemptOutcome::Pending => {}
                    AttachAttemptOutcome::Failed => {
                        retry_queue.defer_failed(serial);
                    }
                }
            }
            Ok(None) => {
                retry_queue.entries.remove(&serial);
            }
            Err(reason) => {
                warn!(
                    "节点 {} 后台重试读取 FDB 带库 {serial} 失败：{reason}",
                    backend.node_id()
                );
                retry_queue.defer_failed(serial);
            }
        }
    }
}

fn run_library_attacher(
    config: LibraryAttachConfig,
    rx: Receiver<LibraryHookEvent>,
    initial_retry_serials: Vec<String>,
) {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!("动态带库挂载线程无法创建 Tokio 运行时：{err}");
            return;
        }
    };
    let registry = config.registry.clone();
    let backend = ProductionAttachBackend::new(rt, config);
    let held_locks = run_library_attacher_loop(
        registry,
        rx,
        RetryQueue::new(MAX_RETRY_QUEUE_LEN, RETRY_BASE_BACKOFF),
        initial_retry_serials,
        &backend,
    );
    // Runtime shutdown cancels probes and waits for any blocking device
    // reads they started. Keep the attached devices locked until it returns.
    drop(backend);
    drop(held_locks);
}

fn reconcile_applied_library(
    lib: &LibraryConfig,
    registry: &DynamicLibraryRegistry,
    backend: &dyn AttachBackend,
    pending: &mut BTreeMap<String, PendingAttachment>,
    retry_queue: &mut RetryQueue,
) {
    let serial = lib.changer_serial.clone();
    if registry.contains_route(&serial) {
        retry_queue.entries.remove(&serial);
        return;
    }
    if pending.contains_key(&serial) || retry_queue.waiting(&serial) {
        return;
    }
    match backend.load_managed(&serial) {
        Ok(Some((managed, route))) => {
            if managed.to_library_config() != *lib {
                // A follower may commit the original log entry after
                // FDB has staged an alternate control port.
                if managed.drive_serials == lib.drive_serials {
                    return;
                }
                let reason = format!(
                    "catalog_mismatch: Raft 复制的带库 {serial} 设备范围与 FDB 权威记录不一致"
                );
                warn!(
                    "节点 {} 动态挂载物理带库 {serial} 失败：{reason}",
                    backend.node_id()
                );
                backend.mark_blocked(&serial, &reason);
                return;
            }
            match start_or_queue_attachment(registry, backend, pending, &managed, route) {
                AttachAttemptOutcome::AlreadyPresent => {
                    retry_queue.entries.remove(&serial);
                }
                AttachAttemptOutcome::Pending => {}
                AttachAttemptOutcome::Failed => {
                    retry_queue.schedule(serial);
                }
            }
        }
        Ok(None) => {
            let reason = format!("catalog_mismatch: FDB 权威清单中不存在物理带库 {serial}");
            warn!(
                "节点 {} 动态挂载物理带库 {serial} 失败：{reason}",
                backend.node_id()
            );
            backend.mark_blocked(&serial, &reason);
        }
        Err(reason) => {
            warn!(
                "节点 {} 动态挂载物理带库 {serial} 失败：{reason}",
                backend.node_id()
            );
            backend.mark_blocked(&serial, &reason);
            retry_queue.schedule(serial);
        }
    }
}

fn run_library_attacher_loop(
    registry: DynamicLibraryRegistry,
    rx: Receiver<LibraryHookEvent>,
    mut retry_queue: RetryQueue,
    initial_retry_serials: Vec<String>,
    backend: &dyn AttachBackend,
) -> BTreeMap<String, AttachedLibrary> {
    let mut held_locks: BTreeMap<String, AttachedLibrary> = BTreeMap::new();
    let mut pending: BTreeMap<String, PendingAttachment> = BTreeMap::new();
    // Keep locally applied evidence even when the bounded queue pages FDB.
    let mut applied = BTreeMap::<String, AppliedLibraryBinding>::new();
    for serial in initial_retry_serials {
        if !registry.contains_route(&serial) {
            retry_queue.schedule(serial);
        }
    }
    loop {
        poll_pending_attachments(
            &registry,
            backend,
            &mut pending,
            &mut held_locks,
            &mut retry_queue,
            &applied,
        );
        poll_retry_queue(
            &registry,
            backend,
            &mut pending,
            &mut retry_queue,
            &mut applied,
        );
        if pending.len() < MAX_RETRY_QUEUE_LEN {
            retry_queue.reconcile(backend, &registry, &pending, &applied);
        }
        for (serial, library) in &mut held_locks {
            start_pending_reclaim(backend, &registry, serial, library);
        }
        let wait = {
            let mut next: Option<Duration> = if pending.is_empty() {
                None
            } else {
                Some(PENDING_POLL_INTERVAL)
            };
            if pending.len() < MAX_RETRY_QUEUE_LEN
                && let Some(earliest) = retry_queue
                    .entries
                    .iter()
                    .filter(|(serial, _)| !pending.contains_key(*serial))
                    .map(|(_, entry)| entry.next_attempt)
                    .min()
            {
                let until = earliest.saturating_duration_since(Instant::now());
                next = Some(match next {
                    Some(cur) => cur.min(until),
                    None => until,
                });
            }
            if let Some(earliest) = held_locks
                .values()
                .filter_map(|library| {
                    library
                        .reclaim
                        .as_ref()
                        .map(|(_, retry)| retry.next_attempt)
                })
                .min()
            {
                let until = earliest.saturating_duration_since(Instant::now());
                next = Some(next.map_or(until, |current| current.min(until)));
            }
            if pending.len() < MAX_RETRY_QUEUE_LEN
                && retry_queue.has_capacity()
                && let Some(at) = retry_queue.reconcile_at
            {
                let until = at.saturating_duration_since(Instant::now());
                next = Some(next.map_or(until, |current| current.min(until)));
            }
            next
        };
        let event = match wait {
            None => match rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => break,
            },
            Some(timeout) => match rx.recv_timeout(timeout) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        let Some(event) = event else {
            continue;
        };
        poll_pending_attachments(
            &registry,
            backend,
            &mut pending,
            &mut held_locks,
            &mut retry_queue,
            &applied,
        );
        match event {
            LibraryHookEvent::Register(lib) => {
                let serial = lib.changer_serial.clone();
                if let Err(reason) = backend.record_raft_registration(&lib) {
                    warn!(
                        "节点 {} 保存带库 {serial} 的 Raft 登记回执失败：{reason}",
                        backend.node_id()
                    );
                }
                let binding = applied.entry(serial).or_insert(AppliedLibraryBinding {
                    library: Some(lib.clone()),
                    fc: None,
                    refresh_pending: false,
                });
                reconcile_applied_library(
                    binding.library.as_ref().unwrap_or(&lib),
                    &registry,
                    backend,
                    &mut pending,
                    &mut retry_queue,
                );
            }
            LibraryHookEvent::FcBinding {
                library,
                revision,
                index,
            } => {
                let serial = library.changer_serial.clone();
                let binding = applied.insert(
                    serial.clone(),
                    AppliedLibraryBinding {
                        library: Some(library.clone()),
                        fc: Some((revision, Some(index))),
                        refresh_pending: true,
                    },
                );
                // Raft applies entries in order and excludes stale binding revisions.
                debug_assert!(
                    binding
                        .and_then(|known| known.fc)
                        .is_none_or(|(known, _)| known <= revision)
                );
                if let Err(reason) = backend.record_fc_binding(&library, revision, index) {
                    warn!("保存带库 {serial} 的 Raft FC 切换回执失败：{reason}");
                    retry_queue.schedule(serial);
                    continue;
                }
                if let Some(binding) = applied.get_mut(&serial) {
                    binding.refresh_pending = false;
                }
                reconcile_applied_library(
                    &library,
                    &registry,
                    backend,
                    &mut pending,
                    &mut retry_queue,
                );
            }
            LibraryHookEvent::NoDeviceCandidate {
                serial,
                device,
                observation,
                minimum_absence,
                completion,
            } => backend.inspect_device_absence(DeviceAbsenceNotice {
                serial,
                device,
                observation,
                minimum_absence,
                completion,
            }),
            LibraryHookEvent::ReadReclaimPlacement { serial, reply } => {
                let _ = reply.send(backend.read_reclaim_placement(&serial));
            }
            LibraryHookEvent::ReadPendingRegistrations {
                after,
                limit,
                reply,
            } => {
                let _ = reply.send(backend.read_pending_registrations(after.as_deref(), limit));
            }
            LibraryHookEvent::ReconcileFromSnapshot {
                restored_serials,
                fc_revisions,
            } => {
                applied.retain(|serial, binding| {
                    binding.fc.map(|(revision, _)| revision) == fc_revisions.get(serial).copied()
                });
                for (serial, revision) in fc_revisions {
                    let binding = applied
                        .entry(serial.clone())
                        .or_insert(AppliedLibraryBinding {
                            library: None,
                            fc: Some((revision, None)),
                            refresh_pending: true,
                        });
                    if binding.refresh_pending {
                        retry_queue.schedule(serial);
                    }
                }
                info!(
                    "节点 {} 快照恢复触发带库挂载对账（快照缺失带库：{:?}）",
                    backend.node_id(),
                    restored_serials
                );
                // Page the full authority through the normal bounded attachment queue.
                // A new snapshot may include entries before the current paging cursor.
                if retry_queue.reconcile_at.is_some() && retry_queue.cursor.is_some() {
                    retry_queue.rescan = true;
                } else {
                    retry_queue.reconcile_at = Some(Instant::now());
                }
            }
        }
    }
    poll_pending_attachments(
        &registry,
        backend,
        &mut pending,
        &mut held_locks,
        &mut retry_queue,
        &applied,
    );
    drop(pending);
    held_locks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::http::discover::{
        CandidateDevicePr, CandidateLibrary, CandidateNodeVisibility,
    };

    #[tokio::test]
    #[ignore = "隔离 FDB"]
    async fn replication_failure_without_durable_status_is_indeterminate() {
        let _network = unsafe { foundationdb::boot() };
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let topology = crate::daemon::discovery::SimTopology::new();
        let discover = DiscoverConfig::new(
            1,
            Default::default(),
            Arc::new(topology.discovery_for(1)),
            Arc::new(BTreeSet::new),
        );
        let mut config = OnboardConfig::new(catalog, discover, mpsc::channel().0);
        config.replicate_timeout = Duration::ZERO;
        let serial = format!("NO-RECEIPT-{}", Uuid::new_v4());
        let library = LibraryConfig {
            changer_serial: serial.clone(),
            changer_target_port: None,
            drive_serials: vec![format!("D-{serial}")],
        };
        // No row in this isolated catalog: the conditional write cannot
        // establish a current receipt after the replication timeout.
        let record = LibraryOnboardRecord {
            changer_serial: serial,
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            drive_serials: library.drive_serials.clone(),
            phase: LibraryOnboardPhase::Onboarding,
            auto_resume: false,
            reason: None,
            updated_at_millis: 1,
        };
        let response = replicate_onboard_record(&config, &library, record.clone()).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "onboard_indeterminate");
        assert_eq!(body["namespace"], record.namespace.to_string());
        assert_eq!(body["changer_serial"], record.changer_serial);
    }

    fn clear_pr(serial: &str, kind: &str) -> CandidateDevicePr {
        CandidateDevicePr {
            serial: serial.into(),
            kind: kind.into(),
            visible: true,
            pr_occupied: false,
            pr_unsupported: false,
            generation: Some(1),
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: None,
        }
    }

    fn base_candidate() -> CandidateLibrary {
        CandidateLibrary {
            device_models: Default::default(),
            changer_serial: "CH-01".into(),
            vendor: "IBM".into(),
            product: "03584L32".into(),
            revision: "1.0".into(),
            drive_serials: vec!["DRV-01".into(), "DRV-02".into()],
            changer_target_ports: Vec::new(),
            nodes: vec![CandidateNodeVisibility {
                node_id: 1,
                endpoint: None,
                changer_visible: true,
                changer_paths: vec!["/dev/sg1".into()],
                changer_target_ports: Vec::new(),
                fc_port_path_counts: std::collections::BTreeMap::new(),
                fc_port_error_paths: 0,
                changer_path_details: vec![CandidateChangerPath {
                    fc_nexus: Some((1, 1)),
                    observed_drive_count: None,
                    dvcid_unavailable: false,
                    pr_unavailable: false,
                    device_path: "/dev/sg1".into(),
                    fc_target_port: None,
                    fc_target_port_error: None,
                    dvcid_drive_serials: Some(vec!["DRV-01".into(), "DRV-02".into()]),
                    observed_dvcid: Default::default(),
                    dvcid_error: None,
                    loaded_drive_serials: Some(Vec::new()),
                    pr: Some(crate::daemon::discovery::PrObservation::from_status(
                        &crate::scsi::reservation::PrStatus {
                            generation: 1,
                            keys: Vec::new(),
                            holder: None,
                        },
                    )),
                }],
                multipath_ambiguous: false,
                visible_drives: vec!["DRV-01".into(), "DRV-02".into()],
                missing_drives: Vec::new(),
                bindable_drives: vec!["DRV-01".into(), "DRV-02".into()],
                ambiguous_drives: std::collections::BTreeMap::new(),
                dvcid_error: None,
            }],
            pr_status: vec![
                clear_pr("CH-01", "changer"),
                clear_pr("DRV-01", "drive"),
                clear_pr("DRV-02", "drive"),
            ],
            eligible: true,
            blocking_reasons: Vec::new(),
        }
    }

    fn wrap(candidate: CandidateLibrary) -> ClusterDiscoveryResponse {
        ClusterDiscoveryResponse {
            candidates: vec![candidate],
            visible_changers: Vec::new(),
            onboard_targets: Vec::new(),
            node_errors: Vec::new(),
            scanned_nodes: vec![1],
            unresolved_devices: BTreeMap::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn fc_switch_preserves_remote_target_mapping_in_either_order() {
        use crate::scsi::{onboarding_test_fixture::SimLibrary, reservation};
        let lib = SimLibrary::with_serials("FC-MAP", vec!["FC-DRIVE".into()], 2, 1);
        lib.enable_changer_pr();
        lib.set_changer_pr_nexus(2, 0x5000000000000002, 2);
        let a = lib.changer_as(1);
        let b = lib.changer_as(2);
        let key = crate::managed_catalog::DeviceClaim { node: 1, round: 9 }.reservation();
        reservation::fence(&a, key).unwrap();
        let nexus = reservation::FcPrNexus::read(&a);
        let full = reservation::read_fc_registration_evidence(&b).unwrap();
        assert!(full.observes_registration(key.0, nexus));
        let modified = |map: serde_json::Value| {
            let mut value = serde_json::to_value(&full).unwrap();
            value["target_ports"] = map;
            serde_json::from_value::<FcEvidence>(value).unwrap()
        };
        let port = "0x5000a00000000002";
        let node = |id, proof| FcNodeEvidence {
            token: Uuid::nil(),
            namespace: Uuid::nil(),
            node: id,
            report: Default::default(),
            drives: BTreeMap::new(),
            changers: BTreeMap::from([(port.into(), proof)]),
            original_pr: None,
        };
        let mut peers = [node(1, modified(json!({}))), node(2, full.clone())];
        for _ in 0..2 {
            assert!(
                consistent_original_pr(&peers, port)
                    .unwrap()
                    .unwrap()
                    .observes_registration(key.0, nexus)
            );
            peers.reverse();
        }
        peers[0] = node(1, modified(json!({(nexus.unwrap().target.to_string()):3})));
        assert!(consistent_original_pr(&peers, port).is_err());
    }

    #[test]
    fn fc_switch_rejects_conflicting_original_pr_even_without_inventory() {
        let port = "0x5000a00000000001";
        let namespace = Uuid::new_v4();
        let token = Uuid::new_v4();
        let node = |id| FcNodeEvidence {
            token,
            namespace,
            node: id,
            report: Default::default(),
            drives: BTreeMap::new(),
            changers: BTreeMap::new(),
            original_pr: Some(FcEvidence::empty_for_test()),
        };
        let mut nodes = [node(1), node(2)];
        let first = nodes[0].original_pr.take().unwrap();
        nodes[0].changers.insert(port.into(), first);
        assert!(consistent_original_pr(&nodes, port).unwrap().is_some());
        nodes[1].original_pr.as_mut().unwrap().status.keys.push(42);
        assert!(consistent_original_pr(&nodes, port).is_err());
        nodes.reverse();
        assert!(consistent_original_pr(&nodes, port).is_err());
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和三个回环 HTTP 节点，模拟 FC"]
    async fn fc_switch_combines_locked_asymmetric_nodes() {
        let _network = unsafe { foundationdb::boot() };
        for original in [true, false] {
            exercise_split_probe(original, None, SplitFault::None).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_cancel_rejects_foreign_drive() {
        let _network = unsafe { foundationdb::boot() };
        exercise_split_probe(true, None, SplitFault::Foreign).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_recovers_loaded_library_only_on_original_port() {
        let _network = unsafe { foundationdb::boot() };
        for original in [true, false] {
            exercise_split_probe(original, Some(true), SplitFault::Loaded).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_checks_unbindable_changer_observation() {
        let _network = unsafe { foundationdb::boot() };
        for different in [true, false] {
            exercise_split_probe(false, Some(true), SplitFault::ChangerAlias(different)).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_isolates_failed_port_pr_in() {
        let _network = unsafe { foundationdb::boot() };
        for known in [false, true] {
            exercise_split_probe(false, Some(known), SplitFault::None).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_keeps_positive_drive_observation_after_full_status_failure() {
        let _network = unsafe { foundationdb::boot() };
        exercise_split_probe(false, None, SplitFault::Initial).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_scan_contention_keeps_original_registration() {
        let _network = unsafe { foundationdb::boot() };
        exercise_split_probe(false, None, SplitFault::Contention).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_blocks_late_registration_before_partial_pr_failure() {
        let _network = unsafe { foundationdb::boot() };
        for after in [2, 1] {
            exercise_split_probe(false, None, SplitFault::Late(after)).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_checks_both_alternates_in_either_order() {
        let _network = unsafe { foundationdb::boot() };
        for occupied_first in [false, true] {
            exercise_split_probe(false, None, SplitFault::Third(occupied_first)).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_rejects_interrupted_scan() {
        let _network = unsafe { foundationdb::boot() };
        exercise_split_probe(false, None, SplitFault::Interrupted).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_switch_rejects_lost_evidence_response() {
        let _network = unsafe { foundationdb::boot() };
        exercise_split_probe(false, None, SplitFault::Lost).await;
    }

    #[derive(Clone, Copy, PartialEq)]
    enum SplitFault {
        ChangerAlias(bool),
        Foreign,
        None,
        Initial,
        Contention,
        Interrupted,
        Loaded,
        Lost,
        Third(bool),
        Late(u32),
    }

    async fn exercise_split_probe(
        recover_original: bool,
        holder_known: Option<bool>,
        fault: SplitFault,
    ) {
        use crate::daemon::discovery::SimTopology;
        use crate::managed_catalog::{DeviceClaim, InitialRegistrationUpdate};
        use crate::scsi::{
            cdb::opcode,
            onboarding_test_fixture::{Fault, FaultAction, SimCartridge, SimLibrary},
            reservation,
        };
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let namespace = Uuid::new_v4();
        let serial = format!("SPLIT-{namespace}");
        let drives = vec![format!("D1-{namespace}"), format!("D2-{namespace}")];
        let original = "0x5000a00000000001";
        let third = "0x5000a00000000003";
        let alternate = if fault == SplitFault::Third(true) {
            third
        } else {
            "0x5000a00000000002"
        };
        let LibraryOnboardOutcome::Admitted {
            library,
            route,
            record,
        } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.clone(),
                namespace,
                name: None,
                changer_target_port: Some(original.into()),
                requested_changer_target_port: Some(original.into()),
                auto_resume: (fault == SplitFault::Loaded).then_some(true),
                drive_serials: drives.clone(),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let config = library.to_library_config();
        catalog
            .confirm_onboard_raft_registration(&config)
            .await
            .unwrap();
        let lib = SimLibrary::with_serials(serial.clone(), drives.clone(), 2, 1);
        lib.enable_changer_pr();
        if fault == SplitFault::Loaded {
            lib.insert_cartridge(SimCartridge::blank("LOAD01L8", 1024), 0)
                .unwrap();
            lib.load_into_drive("LOAD01L8", 0).unwrap();
        }
        lib.set_changer_pr_nexus(2, 0x5000000000000002, 2);
        let topology = SimTopology::new();
        let permits = Arc::new(tokio::sync::Semaphore::new(1));
        let conflicting_drive = fault == SplitFault::Initial;
        if let SplitFault::Third(first) = fault {
            let other = SimLibrary::with_serials(serial.clone(), drives.clone(), 2, 1);
            other.enable_changer_pr();
            other.set_changer_pr_nexus(3, 0x5000000000000003, 3);
            reservation::fence(
                &other.changer_as(3),
                DeviceClaim { node: 3, round: 42 }.reservation(),
            )
            .unwrap();
            let port = if first { "0x5000a00000000002" } else { third };
            topology.attach_changer(3, "/dev/sg32", &other, 3, Some(port));
        }
        if matches!(
            fault,
            SplitFault::Contention | SplitFault::Interrupted | SplitFault::Lost
        ) {
            let other = SimLibrary::with_serials(serial.clone(), vec![drives[0].clone()], 2, 1);
            other.enable_changer_pr();
            reservation::fence(
                &other.changer_as(3),
                DeviceClaim { node: 3, round: 42 }.reservation(),
            )
            .unwrap();
            let queue = permits.clone();
            let pending = std::sync::Mutex::new(None);
            topology.attach_custom(
                3,
                "/dev/sg32",
                Some(serial.clone()),
                Some(original),
                move || {
                    // Queue another scan behind discovery before its blocking task returns.
                    let mut waiter = pending.lock().unwrap();
                    if fault == SplitFault::Contention && waiter.is_none() {
                        let mut future = Box::pin(queue.clone().acquire_owned());
                        assert!(
                            future
                                .as_mut()
                                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                                .is_pending()
                        );
                        *waiter = Some(future);
                    }
                    Ok(Box::new(other.changer_as(3)))
                },
            );
        }
        if let Some(known) = holder_known {
            let a = lib.changer_as(1);
            let claim = DeviceClaim { node: 1, round: 10 };
            let nexus = reservation::FcPrNexus::read(&a).unwrap();
            let issue = Uuid::new_v4();
            if known {
                catalog
                    .begin_recall_changer_on_target(
                        &serial,
                        route,
                        claim,
                        &reservation::read_handoff_status(&a).unwrap(),
                        Some(nexus),
                    )
                    .await
                    .unwrap();
                catalog
                    .update_initial_registration(
                        &serial,
                        route,
                        &serial,
                        claim,
                        issue,
                        InitialRegistrationUpdate::IssueFrom(nexus),
                    )
                    .await
                    .unwrap();
            }
            reservation::fence(&a, claim.reservation()).unwrap();
            if known {
                catalog
                    .update_initial_registration(
                        &serial,
                        route,
                        &serial,
                        claim,
                        issue,
                        InitialRegistrationUpdate::Confirm,
                    )
                    .await
                    .unwrap();
                catalog
                    .confirm_recall_changer(&serial, route, claim)
                    .await
                    .unwrap();
            }
            if fault != SplitFault::Loaded {
                topology.attach_custom(1, "/dev/sg10", Some(serial.clone()), Some(original), {
                    let lib = lib.clone();
                    move || {
                        let a = lib.changer_as(1);
                        a.inject(Fault {
                            opcode: opcode::PERSISTENT_RESERVE_IN,
                            action: FaultAction::HostError(3),
                            after: 0,
                            remaining: 0,
                        });
                        Ok(Box::new(a))
                    }
                });
            }
            // Model a controller that supports inventory on the second
            // target under the original reservation. PR IN still uses B.
            use crate::scsi::{
                device::ScsiResult, onboarding_test_fixture::SimTransport, transport::ScsiTransport,
            };
            struct Alternate(SimTransport, SimTransport, bool);
            impl ScsiTransport for Alternate {
                fn identity(&self) -> &str {
                    self.0.identity()
                }
                fn pr_initiator_port(&self) -> Option<u64> {
                    self.0.pr_initiator_port()
                }
                fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
                    let mut port = self.0.pr_target_port()?;
                    if self.2 {
                        port.relative_id = Some(0);
                    }
                    Some(port)
                }
                fn execute_no_data(&self, _: &[u8], _: u32) -> crate::error::Result<ScsiResult> {
                    panic!("仅取证")
                }
                fn execute_write(
                    &self,
                    _: &[u8],
                    _: &[u8],
                    _: u32,
                ) -> crate::error::Result<ScsiResult> {
                    panic!("禁止 PR OUT")
                }
                fn execute_read(
                    &self,
                    cdb: &[u8],
                    buf: &mut [u8],
                    timeout: u32,
                ) -> crate::error::Result<ScsiResult> {
                    if matches!(cdb[0], opcode::INQUIRY | opcode::PERSISTENT_RESERVE_IN) {
                        self.0.execute_read(cdb, buf, timeout)
                    } else {
                        self.1.execute_read(cdb, buf, timeout)
                    }
                }
            }
            if let SplitFault::ChangerAlias(different) = fault {
                let alias = if different {
                    let other = SimLibrary::with_serials(serial.clone(), drives.clone(), 2, 1);
                    other.enable_changer_pr();
                    reservation::fence(
                        &other.changer_as(1),
                        DeviceClaim { node: 1, round: 11 }.reservation(),
                    )
                    .unwrap();
                    other
                } else {
                    lib.clone()
                };
                alias.set_changer_pr_nexus(3, 0x5000000000000003, 2);
                topology.attach_custom(
                    2,
                    "/dev/sg22",
                    Some(serial.clone()),
                    Some(alternate),
                    move || {
                        Ok(Box::new(Alternate(
                            alias.changer_as(3),
                            alias.changer_as(1),
                            true,
                        )))
                    },
                );
            }
            topology.attach_custom(1, "/dev/sg12", Some(serial.clone()), Some(alternate), {
                let lib = lib.clone();
                move || {
                    Ok(Box::new(Alternate(
                        lib.changer_as(2),
                        lib.changer_as(1),
                        false,
                    )))
                }
            });

            topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
            topology.attach_drive(1, "/dev/sg13", &lib, 1, 1, None);
        } else {
            // The old path disappeared before the freeze. No single node has the whole scope.
            topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
            topology.attach_drive(2, "/dev/sg21", &lib, 1, 2, None);
            topology.attach_custom(3, "/dev/sg30", Some(drives[0].clone()), None, {
                let initial = lib.clone();
                let opened = AtomicBool::new(false);
                let lib = if conflicting_drive || matches!(fault, SplitFault::Late(_)) {
                    let isolated = SimLibrary::with_serials(serial.clone(), drives.clone(), 2, 1);
                    reservation::fence(
                        &isolated.drive_as(0, 3),
                        DeviceClaim { node: 3, round: 42 }.reservation(),
                    )
                    .unwrap();
                    isolated
                } else {
                    lib.clone()
                };
                move || {
                    if fault == SplitFault::Interrupted {
                        std::thread::sleep(Duration::from_millis(350));
                    }
                    // Initial scan sees the same empty table as node 1. Only the
                    // second open sees the registration, then loses a PR IN reply.
                    if matches!(fault, SplitFault::Late(_))
                        && !opened.swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        return Ok(Box::new(initial.drive_as(0, 3)));
                    }
                    let drive = lib.drive_as(0, 3);
                    drive.inject(Fault {
                        opcode: opcode::PERSISTENT_RESERVE_IN,
                        action: FaultAction::HostError(3),
                        after: match fault {
                            SplitFault::Initial => 2,
                            SplitFault::Late(after) => after,
                            _ => 0,
                        },
                        remaining: 0,
                    });
                    Ok(Box::new(drive))
                }
            });
            topology.attach_drive(3, "/dev/sg31", &lib, 1, 3, None);
        }
        let token = catalog
            .start_onboard_fc_switch(&record, None)
            .await
            .unwrap();
        if holder_known.is_none() {
            if fault == SplitFault::Foreign {
                reservation::fence(
                    &lib.drive_as(0, 1),
                    DeviceClaim {
                        node: 1,
                        round: 999,
                    }
                    .reservation(),
                )
                .unwrap();
            }
            if recover_original {
                topology.attach_changer(1, "/dev/sg10", &lib, 1, Some(original));
                topology.attach_changer(2, "/dev/sg20", &lib, 3, Some(original));
            } else {
                topology.attach_changer(2, "/dev/sg20", &lib, 2, Some(alternate));
            }
        }
        let node_config = |id| {
            let registry = DynamicLibraryRegistry::new_empty();
            registry.register_library(
                config.clone(),
                route,
                Some(Default::default()),
                Vec::new(),
                false,
            );
            let mut discover = DiscoverConfig::new(
                id,
                Default::default(),
                Arc::new(topology.discovery_for(id)),
                Arc::new(BTreeSet::new),
            );
            if id == 3 {
                discover.local_scans = permits.clone();
                if fault == SplitFault::Interrupted {
                    discover.node_timeout = Duration::from_millis(150);
                }
            }
            OnboardConfig::new(catalog.clone(), discover, mpsc::channel().0)
                .with_fc_switch_probe(registry, Arc::new(topology.provider_factory_for(id)))
        };
        let mut local = node_config(1);
        let mut servers = Vec::new();
        if holder_known.is_none() || matches!(fault, SplitFault::ChangerAlias(_)) {
            for id in [2, 3] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                local
                    .discover
                    .peers
                    .insert(id, listener.local_addr().unwrap().to_string());
                let mut app = onboard_router(node_config(id));
                if id == 3 && fault == SplitFault::Lost {
                    app = app.layer(axum::middleware::map_response(|_: Response| async {
                        StatusCode::BAD_GATEWAY
                    }));
                }
                servers.push(tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap()
                }));
            }
        }
        if holder_known.is_some() {
            let mut scope = drives.clone();
            scope.push(serial.clone());
            let (report, _) = discover::collect_local_onboard_scope(&local.discover, &scope)
                .await
                .unwrap();
            let scan = discover::aggregate_cluster_discovery(
                vec![(1, None, report)],
                vec![],
                &BTreeSet::new(),
            );
            let paths = &scan.candidates[0].nodes[0].changer_path_details;
            let alt = paths
                .iter()
                .find(|p| p.fc_target_port.as_deref() == Some(alternate))
                .unwrap();
            assert_eq!(alt.dvcid_drive_serials.as_ref(), Some(&drives));
            assert!(
                alt.pr
                    .as_ref()
                    .is_some_and(|pr| pr.pr_occupied && pr.error.is_none())
            );
            assert!(validate_preflight(&scan, &serial, Some(alternate)).is_err());
            assert_eq!(
                validate_preflight_scope(&scan, &serial, Some(alternate), FcPreflight::Rebind)
                    .is_ok(),
                fault != SplitFault::Loaded
            );
        }
        let mut record = record;
        if fault == SplitFault::Loaded && recover_original {
            try_switch_fc_binding(
                &catalog,
                &local.discover,
                local.switch_probe.as_ref().unwrap(),
                &record,
                &AtomicBool::new(true),
            )
            .await
            .unwrap();
            record = catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.phase, LibraryOnboardPhase::Blocked);
            assert!(catalog.onboard_changer_port(&serial).await.is_err());
            topology.attach_changer(1, "/dev/sg10", &lib, 1, Some(original));
            tokio::time::sleep(Duration::from_millis(550)).await;
        }
        try_switch_fc_binding(
            &catalog,
            &local.discover,
            local.switch_probe.as_ref().unwrap(),
            &record,
            &AtomicBool::new(true),
        )
        .await
        .unwrap();
        for server in servers {
            server.abort();
        }
        let current = catalog
            .get_library_onboard_by_serial(&serial)
            .await
            .unwrap()
            .unwrap();
        if !(matches!(fault, SplitFault::None | SplitFault::ChangerAlias(false))
            || fault == SplitFault::Loaded && recover_original)
            || holder_known == Some(false)
        {
            assert_eq!(current.changer_target_port.as_deref(), Some(original));
            assert_eq!(current.phase, LibraryOnboardPhase::Blocked);
            assert_eq!(
                catalog
                    .onboard_attachment_fc_revision(&config)
                    .await
                    .unwrap(),
                0
            );
            let mut after = None;
            loop {
                let (next, pending) = catalog
                    .pending_raft_registrations_page(after.as_deref(), 64)
                    .await
                    .unwrap();
                assert!(
                    !pending
                        .iter()
                        .any(|(library, _)| library.changer_serial == serial)
                );
                if next.is_none() {
                    break;
                }
                after = next;
            }
            return;
        }
        assert_eq!(
            current.phase,
            LibraryOnboardPhase::Onboarding,
            "recover={recover_original}: {:?}",
            current.reason
        );
        assert!(
            catalog
                .onboard_fc_switch_record(&serial, token)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            current.changer_target_port.as_deref(),
            Some(if recover_original {
                original
            } else {
                alternate
            })
        );
        assert_eq!(current.namespace, namespace);
        if fault == SplitFault::Loaded {
            assert_eq!(
                catalog
                    .onboard_changer_port(&serial)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(original)
            );
            assert_eq!(lib.loaded_barcode(0).as_deref(), Some("LOAD01L8"));
        }
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn partial_original_port_cannot_cancel_an_alternate_with_full_drive_scope() {
        exercise_fc_switch_scope(SwitchScenario::PartialOriginal).await;
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fc_switch_readback_does_not_scan_devices_after_timeout() {
        exercise_fc_switch_scope(SwitchScenario::DelayedReadback).await;
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fc_switch_tries_next_port_after_full_status_fails() {
        exercise_fc_switch_scope(SwitchScenario::AlternateIoError).await;
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fc_switch_does_not_fall_through_a_reservation_conflict() {
        exercise_fc_switch_scope(SwitchScenario::AlternateConflict).await;
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fc_switch_tries_next_port_when_reopen_inquiry_fails() {
        exercise_fc_switch_scope(SwitchScenario::ReopenIoError).await;
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fc_switch_stops_when_reopen_model_changes() {
        exercise_fc_switch_scope(SwitchScenario::ReopenModel).await;
    }
    #[tokio::test]
    #[ignore = "隔离 FDB 与模拟设备"]
    async fn fc_switch_stops_on_count_before_io_error() {
        exercise_fc_switch_scope(SwitchScenario::ChangedCount).await;
    }
    #[tokio::test]
    #[ignore = "隔离 FDB 与模拟设备"]
    async fn fc_switch_stops_when_shared_ie_grows_on_reopen() {
        exercise_fc_switch_scope(SwitchScenario::ReopenSharedIe).await;
    }
    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟设备"]
    async fn fc_switch_stops_when_reopen_changer_changes() {
        exercise_fc_switch_scope(SwitchScenario::ReopenChangerModel).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB"]
    async fn fc_switch_stops_when_reopen_identity_has_changed() {
        exercise_fc_switch_scope(SwitchScenario::ReopenWrongIdentity).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 与模拟设备"]
    async fn fc_switch_stops_on_contradictory_full_status() {
        exercise_fc_switch_scope(SwitchScenario::Inconsistent).await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SwitchScenario {
        PartialOriginal,
        DelayedReadback,
        AlternateIoError,
        AlternateConflict,
        Inconsistent,
        ReopenIoError,
        ReopenWrongIdentity,
        ReopenModel,
        ChangedCount,
        ReopenSharedIe,
        ReopenChangerModel,
    }

    async fn exercise_fc_switch_scope(scenario: SwitchScenario) {
        use crate::daemon::discovery::SimTopology;
        use crate::scsi::cdb::opcode;
        use crate::scsi::device::ScsiResult;
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimLibrary};
        use crate::scsi::transport::ScsiTransport;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicU32, AtomicUsize};

        struct DelayedRead {
            inner: Box<dyn ScsiTransport + Send>,
            release: Mutex<Option<Receiver<()>>>,
            command_timeout: Arc<AtomicU32>,
            first_drive_reads: Arc<AtomicUsize>,
        }
        impl ScsiTransport for DelayedRead {
            fn pr_initiator_port(&self) -> Option<u64> {
                self.inner.pr_initiator_port()
            }

            fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
                self.inner.pr_target_port()
            }

            fn identity(&self) -> &str {
                self.inner.identity()
            }
            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> crate::error::Result<ScsiResult> {
                if cdb[0] == opcode::PERSISTENT_RESERVE_IN {
                    self.first_drive_reads.fetch_add(1, Ordering::Relaxed);
                    if let Some(release) = self.release.lock().unwrap().take() {
                        self.command_timeout.store(timeout, Ordering::Release);
                        release.recv_timeout(Duration::from_secs(5)).unwrap();
                    }
                }
                self.inner.execute_read(cdb, data, timeout)
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> crate::error::Result<ScsiResult> {
                panic!("PR 取证只读")
            }
            fn execute_write(
                &self,
                _: &[u8],
                _: &[u8],
                _: u32,
            ) -> crate::error::Result<ScsiResult> {
                panic!("PR 取证只读")
            }
        }

        struct MissingFullStatus {
            inner: Box<dyn ScsiTransport + Send>,
            scenario: SwitchScenario,
        }
        impl ScsiTransport for MissingFullStatus {
            fn pr_initiator_port(&self) -> Option<u64> {
                self.inner.pr_initiator_port()
            }

            fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
                self.inner.pr_target_port()
            }

            fn identity(&self) -> &str {
                self.inner.identity()
            }

            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> crate::error::Result<ScsiResult> {
                if cdb[0] == opcode::PERSISTENT_RESERVE_IN
                    && cdb[1] == crate::scsi::reservation::SA_IN_READ_FULL_STATUS
                {
                    if self.scenario == SwitchScenario::Inconsistent {
                        let response = self.inner.execute_read(cdb, data, timeout)?;
                        data[0] ^= 1; // FULL STATUS generation contradicts READ KEYS.
                        return Ok(response);
                    }
                    return if self.scenario == SwitchScenario::AlternateConflict {
                        Err(TapeError::ReservationConflict {
                            device: self.identity().to_owned(),
                        })
                    } else {
                        Err(TapeError::ScsiHost(3))
                    };
                }
                self.inner.execute_read(cdb, data, timeout)
            }

            fn execute_no_data(&self, _: &[u8], _: u32) -> crate::error::Result<ScsiResult> {
                panic!("PR 取证只读")
            }

            fn execute_write(
                &self,
                _: &[u8],
                _: &[u8],
                _: u32,
            ) -> crate::error::Result<ScsiResult> {
                panic!("PR 取证只读")
            }
        }

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let namespace = Uuid::new_v4();
        let serial = format!("FC-SCOPE-{namespace}");
        let drives = vec![format!("DRV-A-{namespace}"), format!("DRV-B-{namespace}")];
        let original = "0x5000a00000000001";
        let first_alternate = "0x5000a00000000002";
        let reject_first_port = matches!(
            scenario,
            SwitchScenario::AlternateIoError
                | SwitchScenario::AlternateConflict
                | SwitchScenario::Inconsistent
                | SwitchScenario::ReopenIoError
                | SwitchScenario::ReopenModel
                | SwitchScenario::ChangedCount
                | SwitchScenario::ReopenSharedIe
                | SwitchScenario::ReopenChangerModel
                | SwitchScenario::ReopenWrongIdentity
        );
        let alternate = if reject_first_port {
            "0x5000a00000000003"
        } else {
            first_alternate
        };
        let LibraryOnboardOutcome::Admitted {
            library,
            route,
            record,
        } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.clone(),
                namespace,
                name: None,
                changer_target_port: Some(original.into()),
                requested_changer_target_port: Some(original.into()),
                auto_resume: None,
                drive_serials: drives.clone(),
            })
            .await
            .unwrap()
        else {
            panic!("模拟带库登记失败");
        };
        let config = library.to_library_config();
        catalog
            .confirm_onboard_raft_registration(&config)
            .await
            .unwrap();
        let request = FcSwitchRequest {
            serial: serial.clone(),
            token: catalog
                .start_onboard_fc_switch(&record, None)
                .await
                .unwrap(),
        };

        let partial = SimLibrary::with_serials(serial.clone(), vec![drives[0].clone()], 2, 1);
        let complete = SimLibrary::with_serials(serial.clone(), drives.clone(), 2, 1);
        partial.enable_changer_pr();
        complete.enable_changer_pr();
        complete.set_changer_pr_nexus(2, 0x5000000000000002, 2);
        let topology = SimTopology::new();
        topology.attach_changer(1, "/dev/sg10", &partial, 1, Some(original));
        topology.attach_drive(1, "/dev/sg11", &partial, 0, 1, None);
        if reject_first_port {
            complete.set_changer_pr_nexus(3, 0x5000000000000003, 3);
            topology.attach_custom(
                2,
                "/dev/sg15",
                Some(serial.clone()),
                Some(first_alternate),
                {
                    let library = complete.clone();
                    let mut expanded_drives = drives.clone();
                    if scenario == SwitchScenario::ChangedCount {
                        expanded_drives.push("NEW".into());
                    }
                    let expanded =
                        SimLibrary::with_serials(serial.clone(), expanded_drives, 2, 257);
                    expanded.enable_changer_pr();
                    expanded.set_changer_pr_nexus(3, 0x5000000000000003, 3);
                    let replacement =
                        SimLibrary::with_serials("WRONG-CHANGER", drives.clone(), 2, 1);
                    let opens = AtomicUsize::new(0);
                    move || {
                        let reopening = opens.fetch_add(1, Ordering::AcqRel) > 0;
                        if reopening && scenario == SwitchScenario::ChangedCount {
                            let d = expanded.changer_as(3);
                            d.inject(Fault {
                                opcode: opcode::READ_ELEMENT_STATUS,
                                action: FaultAction::HostError(3),
                                after: 0,
                                remaining: 1,
                            });
                            return Ok(Box::new(d));
                        }
                        if reopening && scenario == SwitchScenario::ReopenSharedIe {
                            return Ok(Box::new(expanded.changer_as(3)));
                        }
                        if reopening && scenario == SwitchScenario::ReopenWrongIdentity {
                            return Ok(Box::new(replacement.changer_as(3)));
                        }
                        if reopening && scenario == SwitchScenario::ReopenChangerModel {
                            library.set_quirks(crate::scsi::onboarding_test_fixture::SimQuirks {
                                wrong_changer_model: true,
                                ..Default::default()
                            });
                        }
                        if reopening && scenario == SwitchScenario::ReopenModel {
                            library.set_quirks(crate::scsi::onboarding_test_fixture::SimQuirks {
                                dvcid_vendor_model: true,
                                ..Default::default()
                            });
                        }
                        let changer = library.changer_as(3);
                        if reopening && scenario == SwitchScenario::ReopenIoError {
                            changer.inject(Fault {
                                opcode: opcode::INQUIRY,
                                action: FaultAction::HostError(3),
                                after: 0,
                                remaining: 1,
                            });
                        }
                        if matches!(
                            scenario,
                            SwitchScenario::AlternateIoError
                                | SwitchScenario::AlternateConflict
                                | SwitchScenario::Inconsistent
                        ) {
                            return Ok(Box::new(MissingFullStatus {
                                inner: Box::new(changer),
                                scenario,
                            }));
                        }
                        Ok(Box::new(changer))
                    }
                },
            );
        }
        topology.attach_changer(2, "/dev/sg12", &complete, 2, Some(alternate));
        topology.attach_drive(2, "/dev/sg13", &complete, 0, 2, None);
        topology.attach_drive(2, "/dev/sg14", &complete, 1, 2, None);
        let registry = DynamicLibraryRegistry::new_empty();
        registry.register_library(config, route, Some(Default::default()), Vec::new(), false);

        let path_a = DiscoverConfig::new(
            1,
            Default::default(),
            Arc::new(topology.discovery_for(1)),
            Arc::new(BTreeSet::new),
        );
        let probe_a = FcSwitchProbe {
            registry: registry.clone(),
            provider_factory: Arc::new(topology.provider_factory_for(1)),
        };
        let first = scan_fc_switch(&catalog, &path_a, &probe_a, &request).await;
        assert!(first.is_err(), "只报告一个驱动器的原端口取消了切换");
        assert!(
            catalog
                .onboard_fc_switch_record(&serial, request.token)
                .await
                .unwrap()
                .is_some()
        );

        let mut path_b = DiscoverConfig::new(
            2,
            Default::default(),
            Arc::new(topology.discovery_for(2)),
            Arc::new(BTreeSet::new),
        );
        path_b.shared_ie = scenario == SwitchScenario::ReopenSharedIe;
        if scenario == SwitchScenario::DelayedReadback {
            let devices = SimTopology::new();
            devices.attach_changer(2, "/dev/sg12", &complete, 2, Some(alternate));
            let command_timeout = Arc::new(AtomicU32::new(0));
            let later_devices = Arc::new(AtomicUsize::new(0));
            let first_drive_reads = Arc::new(AtomicUsize::new(0));
            let (release, wait) = mpsc::channel();
            let wait = Mutex::new(Some(wait));
            devices.attach_custom(2, "/dev/sg13", Some(drives[0].clone()), None, {
                let complete = complete.clone();
                let command_timeout = command_timeout.clone();
                let first_drive_reads = first_drive_reads.clone();
                move || {
                    Ok(Box::new(DelayedRead {
                        inner: Box::new(complete.drive_as(0, 2)),
                        release: Mutex::new(wait.lock().unwrap().take()),
                        command_timeout: command_timeout.clone(),
                        first_drive_reads: first_drive_reads.clone(),
                    }))
                }
            });
            devices.attach_custom(2, "/dev/sg14", Some(drives[1].clone()), None, {
                let later_devices = later_devices.clone();
                move || {
                    later_devices.fetch_add(1, Ordering::Relaxed);
                    Ok(Box::new(complete.drive_as(1, 2)))
                }
            });
            devices.attach_custom(2, "/dev/sg10", Some(serial.clone()), Some(original), {
                let later_devices = later_devices.clone();
                move || {
                    later_devices.fetch_add(1, Ordering::Relaxed);
                    Ok(Box::new(partial.changer_as(2)))
                }
            });
            path_b.node_timeout = Duration::from_millis(350);
            path_b.local_scans = Arc::new(tokio::sync::Semaphore::new(1));
            let probe_b = FcSwitchProbe {
                registry,
                provider_factory: Arc::new(devices.provider_factory_for(2)),
            };
            let result = scan_fc_switch(&catalog, &path_b, &probe_b, &request).await;
            assert_eq!(result.unwrap_err(), "替代端口 PR 回读超时");
            let timeout = command_timeout.load(Ordering::Acquire);
            assert_ne!(timeout, 0, "首台驱动器的 PR IN 未发出");
            release.send(()).unwrap();
            let _permit =
                tokio::time::timeout(Duration::from_secs(3), path_b.local_scans.acquire())
                    .await
                    .expect("后台 PR 取证未退出")
                    .unwrap();
            assert_eq!(
                later_devices.load(Ordering::Relaxed),
                0,
                "到期后仍打开了下一设备"
            );
            assert_eq!(
                first_drive_reads.load(Ordering::Relaxed),
                1,
                "到期后首台驱动器仍接到后续 PR IN"
            );
            assert_eq!(timeout, 30_000, "请求截止时间不能缩短 PR IN 硬件超时");
            return;
        }
        let probe_b = FcSwitchProbe {
            registry,
            provider_factory: Arc::new(topology.provider_factory_for(2)),
        };
        let result = scan_fc_switch(&catalog, &path_b, &probe_b, &request).await;
        if matches!(
            scenario,
            SwitchScenario::AlternateConflict
                | SwitchScenario::ReopenModel
                | SwitchScenario::ChangedCount
                | SwitchScenario::ReopenSharedIe
                | SwitchScenario::ReopenChangerModel
                | SwitchScenario::ReopenWrongIdentity
                | SwitchScenario::Inconsistent
        ) {
            let error = result.unwrap_err();
            if scenario == SwitchScenario::ChangedCount {
                assert!(error.contains("数量"), "{error}");
            } else if scenario == SwitchScenario::ReopenSharedIe {
                assert!(error.contains("共享 I/E"), "{error}");
            } else if scenario == SwitchScenario::Inconsistent {
                assert!(error.contains("PR 完整状态"), "{error}");
            } else if scenario == SwitchScenario::AlternateConflict {
                assert!(error.contains("reservation conflict"), "{error}");
            } else if matches!(
                scenario,
                SwitchScenario::ReopenModel | SwitchScenario::ReopenChangerModel
            ) {
                assert!(error.contains("型号"), "{error}");
            } else {
                assert!(error.contains("与缓存"), "{error}");
            }
            assert_eq!(
                catalog
                    .onboard_fc_switch_record(&serial, request.token)
                    .await
                    .unwrap(),
                Some(record)
            );
            return;
        }
        result.unwrap();
        let rebound = catalog
            .get_library_onboard_by_serial(&serial)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rebound.changer_target_port.as_deref(), Some(alternate));
        assert_eq!(rebound.namespace, namespace);
        assert_eq!(rebound.drive_serials, record.drive_serials);
        assert!(
            topology
                .command_log()
                .iter()
                .all(|(_, _, op)| *op != crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT)
        );
    }

    #[test]
    fn attached_library_retries_an_unconfirmed_fc_refresh() {
        struct Backend {
            registry: DynamicLibraryRegistry,
            library: ManagedPhysicalLibrary,
            route: ActiveLibraryRoute,
            calls: Sender<bool>,
            failed: std::sync::atomic::AtomicBool,
        }
        impl AttachBackend for Backend {
            fn node_id(&self) -> u8 {
                1
            }
            fn record_fc_binding(
                &self,
                binding: &LibraryConfig,
                revision: u64,
                index: u64,
            ) -> std::result::Result<(), String> {
                assert_eq!((revision, index), (1, 42));
                if !self.failed.swap(true, Ordering::AcqRel) {
                    self.calls.send(false).unwrap();
                    return Err("模拟本机 FDB 刷新超时".into());
                }
                self.registry
                    .upsert_metadata_route(binding.clone(), self.route, None);
                self.calls.send(true).unwrap();
                Ok(())
            }
            fn load_managed(
                &self,
                _: &str,
            ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                Ok(Some((self.library.clone(), self.route)))
            }
            fn list_managed(
                &self,
            ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                Ok(vec![(self.library.clone(), self.route)])
            }
            fn mark_blocked(&self, _: &str, reason: &str) {
                panic!("{reason}");
            }
            fn prepare_attachment(
                &self,
                _: &ManagedPhysicalLibrary,
                _: ActiveLibraryRoute,
            ) -> std::result::Result<PendingAttachment, String> {
                panic!("刷新绑定不应重复挂载执行器");
            }
        }
        let namespace = Uuid::new_v4();
        let library = ManagedPhysicalLibrary {
            device_models: Default::default(),
            changer_serial: "FC-REFRESH".into(),
            name: None,
            changer_target_port: Some("0x5000a00000000002".into()),
            drive_serials: vec!["DRIVE".into()],
            namespace,
            created_at_millis: 1,
        };
        let route = ActiveLibraryRoute {
            route: crate::managed_catalog::PreparedLibraryRoute {
                namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [0; 32],
            initial_owner_epoch: 2,
        };
        let registry = DynamicLibraryRegistry::new_empty();
        let binding = library.to_library_config();
        registry.register_library(
            LibraryConfig {
                changer_target_port: Some("0x5000a00000000001".into()),
                ..binding.clone()
            },
            route,
            Some(Default::default()),
            Vec::new(),
            false,
        );
        let (events, incoming) = mpsc::channel();
        let (calls, observed) = mpsc::channel();
        let worker = thread::spawn({
            let registry = registry.clone();
            move || {
                run_library_attacher_loop(
                    registry.clone(),
                    incoming,
                    RetryQueue::new(1, Duration::from_millis(100)),
                    Vec::new(),
                    &Backend {
                        registry,
                        library,
                        route,
                        calls,
                        failed: Default::default(),
                    },
                );
            }
        });
        events
            .send(LibraryHookEvent::FcBinding {
                library: binding.clone(),
                revision: 1,
                index: 42,
            })
            .unwrap();
        let timeout = Duration::from_secs(2);
        assert!(!observed.recv_timeout(timeout).unwrap());
        events
            .send(LibraryHookEvent::ReconcileFromSnapshot {
                restored_serials: Vec::new(),
                fc_revisions: BTreeMap::from([(binding.changer_serial.clone(), 1)]),
            })
            .unwrap();
        let refreshed = observed.recv_timeout(timeout);
        drop(events);
        worker.join().unwrap();
        assert!(refreshed.unwrap());
        assert_eq!(registry.control_snapshot().1, vec![binding]);
    }

    #[test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    fn stalled_fc_probe_does_not_block_unrelated_attachment() {
        use crate::daemon::discovery::SimTopology;
        use std::collections::HashMap;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let admit = |prefix, port| {
            let namespace = Uuid::new_v4();
            rt.block_on(catalog.admit_library_onboard(LibraryOnboardInput {
                changer_serial: format!("{prefix}-{namespace}"),
                namespace,
                name: None,
                changer_target_port: port,
                requested_changer_target_port: None,
                auto_resume: None,
                drive_serials: vec![format!("DRV-{namespace}")],
            }))
            .unwrap()
        };
        let LibraryOnboardOutcome::Admitted { library: first, .. } =
            admit("FC-SLOW", Some("0x5000a00000000001".into()))
        else {
            panic!("第一台带库登记失败")
        };
        let LibraryOnboardOutcome::Admitted {
            library: second, ..
        } = admit("FC-OTHER", None)
        else {
            panic!("第二台带库登记失败")
        };
        let second_serial = second.changer_serial.clone();
        let first_serial = first.changer_serial.clone();
        let registry = DynamicLibraryRegistry::new_empty();
        registry.register_control_library(first.to_library_config(), Some(Default::default()));
        let topology = SimTopology::new();
        let (probe_started, started) = mpsc::channel();
        let release_probe = Arc::new(tokio::sync::Notify::new());
        let discover = DiscoverConfig::new(
            1,
            HashMap::new(),
            Arc::new(topology.discovery_for(1)),
            Arc::new(BTreeSet::new),
        )
        .with_authoritative_managed_serials(Arc::new({
            let release_probe = release_probe.clone();
            move || {
                let release_probe = release_probe.clone();
                let probe_started = probe_started.clone();
                Box::pin(async move {
                    let _ = probe_started.send(());
                    release_probe.notified().await;
                    Err("模拟原带库探测延迟".into())
                })
            }
        }));
        let (events, incoming) = mpsc::channel();
        let check_catalog = catalog.clone();
        let (node_tx, node_rx) = mpsc::channel();
        let data_dir = std::env::temp_dir().join(format!("attach-fc-stall-{}", Uuid::new_v4()));
        let config = LibraryAttachConfig {
            discovery: Some(discover),
            shared_ie: None,
            node_id: 1,
            data_dir: data_dir.clone(),
            policy: BatchPolicy::default(),
            writable: false,
            storage: ReadStorageBudget::default(),
            catalog,
            registry: registry.clone(),
            node_tx,
            provider_factory: Arc::new(topology.provider_factory_for(1)),
            lock_devices: Arc::new(|_| Ok(Vec::new())),
        };
        let worker = thread::spawn(move || run_library_attacher(config, incoming, Vec::new()));
        let observation = Arc::new(DeviceAbsenceObservation::new(false));
        let send_notice = || {
            let (completion, done) = mpsc::channel();
            events
                .send(LibraryHookEvent::NoDeviceCandidate {
                    serial: first_serial.clone(),
                    device: first_serial.clone(),
                    observation: observation.clone(),
                    minimum_absence: Duration::ZERO,
                    completion,
                })
                .unwrap();
            done
        };
        let timeout = Duration::from_secs(5);
        assert!(matches!(
            send_notice().recv_timeout(timeout),
            Err(RecvTimeoutError::Disconnected)
        ));
        let probe_done = send_notice();
        started.recv_timeout(timeout).unwrap();
        events
            .send(LibraryHookEvent::Register(second.to_library_config()))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut runtimes_to_stop = Vec::new();
        while let Ok(event) =
            node_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if let NodeInput::AttachRuntimes {
                library,
                runtimes,
                reply,
                ..
            } = event
            {
                assert_eq!(library.changer_serial, second_serial);
                runtimes_to_stop = runtimes;
                reply.send(Ok(())).unwrap();
                break;
            }
        }
        while !runtimes_to_stop.is_empty()
            && !registry.contains_route(&second_serial)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        let confirmed_before_release = registry.contains_route(&second_serial);
        let other = Arc::new(DeviceAbsenceObservation::new(false));
        for _ in 0..2 {
            let (completion, done) = mpsc::channel();
            events
                .send(LibraryHookEvent::NoDeviceCandidate {
                    serial: second_serial.clone(),
                    device: second_serial.clone(),
                    observation: other.clone(),
                    minimum_absence: Duration::ZERO,
                    completion,
                })
                .unwrap();
            assert!(matches!(
                done.recv_timeout(timeout),
                Err(RecvTimeoutError::Disconnected)
            ));
        }
        let second_phase = rt
            .block_on(check_catalog.get_library_onboard_by_serial(&second_serial))
            .unwrap()
            .unwrap()
            .phase;
        let probe_was_pending = matches!(probe_done.try_recv(), Err(TryRecvError::Empty));
        release_probe.notify_one();
        assert!(matches!(
            probe_done.recv_timeout(timeout),
            Err(RecvTimeoutError::Disconnected)
        ));
        drop(events);
        worker.join().unwrap();
        for runtime in runtimes_to_stop {
            let (done, stopped) = mpsc::channel();
            runtime
                .exec
                .send(ExecRequest::Shutdown { done: Some(done) })
                .unwrap();
            stopped.recv_timeout(timeout).unwrap();
        }
        if data_dir.exists() {
            std::fs::remove_dir_all(data_dir).unwrap();
        }
        assert_eq!(second_phase, LibraryOnboardPhase::Blocked);
        assert!(probe_was_pending, "A 库的探测应该仍在等待");
        assert!(
            confirmed_before_release,
            "B 库必须能在 A 库探测结束前完成挂载确认"
        );
    }

    #[test]
    fn preflight_accepts_healthy_non_fc_candidate() {
        let valid = validate_preflight(&wrap(base_candidate()), "CH-01", None).unwrap();
        assert_eq!(valid.changer_serial, "CH-01");
        assert_eq!(valid.changer_target_port, None);
        assert_eq!(valid.drive_serials, vec!["DRV-01", "DRV-02"]);
    }

    #[test]
    fn first_onboard_does_not_require_empty_drive_evidence() {
        let mut candidate = base_candidate();
        candidate.nodes[0].changer_path_details[0].loaded_drive_serials = None;
        let discovery = wrap(candidate);
        assert!(validate_preflight(&discovery, "CH-01", None).is_ok());
        let error =
            validate_preflight_scope(&discovery, "CH-01", None, FcPreflight::Rebind).unwrap_err();
        assert_eq!(error.blocking_reasons[0].code, "drive_inventory_unknown");
    }

    #[test]
    fn preflight_rejects_missing_changer_with_412() {
        let empty = ClusterDiscoveryResponse {
            candidates: Vec::new(),
            visible_changers: Vec::new(),
            onboard_targets: Vec::new(),
            node_errors: Vec::new(),
            scanned_nodes: vec![1],
            unresolved_devices: BTreeMap::new(),
            warnings: Vec::new(),
        };
        let err = validate_preflight(&empty, "CH-MISSING", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "changer_not_found");
    }

    #[test]
    fn preflight_rejects_pr_occupied_with_409() {
        let mut cand = base_candidate();
        cand.eligible = false;
        cand.pr_status[1].pr_occupied = true;
        cand.pr_status[1].keys = vec!["0xdeadbeef00000001".into()];
        cand.blocking_reasons.push(BlockingReason {
            code: "pr_occupied".into(),
            message: "PR occupied".into(),
            device_serial: Some("DRV-01".into()),
        });
        let err = validate_preflight(&wrap(cand), "CH-01", None).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.error, "pr_occupied");
        assert_eq!(err.blocking_reasons[0].code, "pr_occupied");
    }

    #[test]
    fn preflight_rejects_drive_already_managed_with_409() {
        let mut cand = base_candidate();
        cand.eligible = false;
        cand.blocking_reasons.push(BlockingReason {
            code: "drive_already_managed".into(),
            message: "already managed".into(),
            device_serial: Some("DRV-01".into()),
        });
        let err = validate_preflight(&wrap(cand), "CH-01", None).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.error, "drive_already_managed");
    }

    #[test]
    fn preflight_selects_lowest_verified_port_and_accepts_explicit_port() {
        let mut cand = base_candidate();
        cand.eligible = false;
        cand.changer_target_ports = vec!["0x500507630f001111".into(), "0x500507630f002222".into()];
        cand.nodes[0].changer_paths = vec!["/dev/sg1".into(), "/dev/sg2".into()];
        let mut second = cand.nodes[0].changer_path_details[0].clone();
        cand.nodes[0].changer_path_details[0].fc_target_port = Some("0x500507630f001111".into());
        second.device_path = "/dev/sg2".into();
        second.fc_target_port = Some("0x500507630f002222".into());
        cand.nodes[0].changer_path_details.push(second);
        cand.nodes[0].changer_target_ports = cand.changer_target_ports.clone();
        cand.nodes[0]
            .fc_port_path_counts
            .insert("0x500507630f001111".into(), 1);
        cand.nodes[0]
            .fc_port_path_counts
            .insert("0x500507630f002222".into(), 1);
        cand.nodes[0].multipath_ambiguous = true;
        cand.blocking_reasons.push(BlockingReason {
            code: "changer_multipath_ambiguous".into(),
            message: "multipath".into(),
            device_serial: Some("CH-01".into()),
        });

        let automatic = validate_preflight(&wrap(cand.clone()), "CH-01", None).unwrap();
        assert_eq!(
            automatic.changer_target_port.as_deref(),
            Some("0x500507630f001111")
        );

        let explicit =
            validate_preflight(&wrap(cand.clone()), "CH-01", Some("0x500507630f002222")).unwrap();
        assert_eq!(
            explicit.changer_target_port.as_deref(),
            Some("0x500507630f002222")
        );

        let mut missing_proof = cand.clone();
        missing_proof.nodes[0].changer_path_details[0].pr = None;
        let automatic = validate_preflight(&wrap(missing_proof), "CH-01", None).unwrap();
        assert_eq!(
            automatic.changer_target_port.as_deref(),
            Some("0x500507630f002222")
        );

        // With unknown changer_target_port -> 412
        let err = validate_preflight(&wrap(cand.clone()), "CH-01", Some("0x500507630f009999"))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            err.blocking_reasons[0].code,
            "changer_target_port_not_found"
        );

        let managed = "OTHER-MANAGED";
        for path in &mut cand.nodes[0].changer_path_details {
            path.dvcid_drive_serials
                .as_mut()
                .unwrap()
                .push(managed.into());
        }
        cand.blocking_reasons.push(BlockingReason {
            code: "drive_already_managed".into(),
            message: "驱动器已受管".into(),
            device_serial: Some(managed.into()),
        });
        let failure =
            validate_preflight(&wrap(cand), "CH-01", Some("0x500507630f001111")).unwrap_err();
        assert_eq!(failure.status, StatusCode::CONFLICT);
        assert_eq!(failure.error, "drive_already_managed");
    }

    #[test]
    fn preflight_rejects_partial_registration_on_other_port() {
        use crate::daemon::discovery::{DiscoveryFilter, NodeDeviceDiscovery, SimTopology};
        use crate::scsi::{
            cdb::opcode,
            onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
            reservation,
        };
        let serial = "CH-01";
        let a = "0x5000a00000000001";
        let b = "0x5000a00000000002";
        let good = SimLibrary::with_serials(serial, vec!["DR-01".into()], 2, 1);
        let busy = SimLibrary::with_serials(serial, vec!["DR-01".into()], 2, 1);
        good.enable_changer_pr();
        busy.enable_changer_pr();
        reservation::fence(&busy.changer_as(2), reservation::ReservationKey::new(2, 42)).unwrap();
        let topology = SimTopology::new();
        topology.attach_changer(1, "/dev/sg10", &good, 1, Some(a));
        topology.attach_drive(1, "/dev/sg11", &good, 0, 1, None);
        topology.attach_custom(1, "/dev/sg12", Some(serial.into()), Some(b), move || {
            let changer = busy.changer_as(2);
            changer.inject(Fault {
                opcode: opcode::PERSISTENT_RESERVE_IN,
                action: FaultAction::HostError(3),
                after: 1,
                remaining: 1,
            });
            Ok(Box::new(changer))
        });
        let report = topology
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .unwrap();
        let scan = discover::aggregate_cluster_discovery(
            vec![(1, None, report)],
            vec![],
            &BTreeSet::new(),
        );
        let pr = &scan.candidates[0].pr_status[0];
        assert!(pr.pr_occupied && !pr.keys.is_empty() && pr.error.is_some());
        for port in [Some(a), Some(b), None] {
            assert_eq!(
                validate_preflight(&scan, serial, port).unwrap_err().status,
                StatusCode::CONFLICT
            );
        }
    }

    #[test]
    fn preflight_selects_healthy_wwpn_only_after_evidence_free_outage() {
        use crate::daemon::discovery::{DiscoveryFilter, NodeDeviceDiscovery, SimTopology};
        use crate::scsi::{
            cdb::opcode,
            onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
        };
        let serial = "CH-OUTAGE";
        let healthy = "0x5000a00000000002";
        let offline = "0x5000a00000000001";
        let drive = "DR-OUTAGE";
        let lib = SimLibrary::with_serials(serial, vec![drive.into()], 2, 1);
        lib.enable_changer_pr();
        let other = SimLibrary::with_serials(serial, vec![drive.into()], 2, 1);
        other.enable_changer_pr();
        other.set_changer_pr_nexus(2, 0x5000000000000002, 2);
        for (node, command, after, confirmed, eligible) in [
            (1, opcode::INQUIRY, 0, true, true),
            (1, opcode::INQUIRY, 0, false, false),
            (1, opcode::INQUIRY, 1, true, false),
            (2, opcode::INQUIRY, 1, true, false),
            (1, opcode::MODE_SENSE_10, 0, true, true),
            (1, opcode::READ_ELEMENT_STATUS, 0, true, false),
            (1, opcode::PERSISTENT_RESERVE_IN, 1, true, false),
        ] {
            let topology = SimTopology::new();
            topology.attach_changer(1, "/dev/sg11", &lib, 1, Some(healthy));
            topology.attach_drive(1, "/dev/sg12", &lib, 0, 1, None);
            let other = other.clone();
            let open = move || {
                let changer = other.changer_as(2);
                changer.inject(Fault {
                    opcode: command,
                    action: FaultAction::HostError(3),
                    after,
                    remaining: 0,
                });
                Ok(Box::new(changer) as Box<dyn crate::scsi::transport::ScsiTransport + Send>)
            };
            if confirmed {
                topology.attach_custom(node, "/dev/sg10", Some(serial.into()), Some(offline), open);
            } else {
                topology.attach_custom_with_sysfs_serial(
                    node,
                    "/dev/sg10",
                    serial.into(),
                    Some(offline),
                    open,
                );
            }
            let report = |node| {
                topology
                    .discovery_for(node)
                    .discover(&DiscoveryFilter::default())
                    .unwrap()
            };
            if node == 2 {
                let isolated = discover::aggregate_cluster_discovery(
                    vec![(2, None, report(2))],
                    Vec::new(),
                    &BTreeSet::new(),
                );
                assert!(validate_preflight(&isolated, serial, None).is_err());
            }
            let scan = discover::aggregate_cluster_discovery(
                vec![(1, None, report(1)), (2, None, report(2))],
                Vec::new(),
                &BTreeSet::new(),
            );
            let actual = validate_preflight(&scan, serial, None);
            if eligible {
                let actual =
                    actual.unwrap_or_else(|error| panic!("{command:#x}: {}", error.detail));
                assert_eq!(actual.changer_target_port.as_deref(), Some(healthy));
                assert_eq!(actual.drive_serials, [drive]);
            } else {
                assert!(
                    actual.is_err(),
                    "{command:#x} after={after} confirmed={confirmed} node={node}"
                );
            }
        }
    }
    #[test]
    fn preflight_conflicting_drive_identity() {
        use crate::daemon::discovery::{DiscoveryFilter, NodeDeviceDiscovery, SimTopology};
        use crate::scsi::onboarding_test_fixture::SimLibrary;
        let t = SimTopology::new();
        let port = "0x5000a00000000001";
        let lib = SimLibrary::with_serials("C1", vec!["D1".into()], 2, 1);
        lib.enable_changer_pr();
        t.attach_changer(1, "/dev/sg10", &lib, 1, Some(port));
        for node in [1, 2] {
            t.attach_drive(node, "/dev/sg11", &lib, 0, node as u32, None);
        }
        let report = |id| {
            t.discovery_for(id)
                .discover(&DiscoveryFilter::default())
                .unwrap()
        };
        for vendor in [true, false] {
            let mut second = report(2);
            let drive = &mut second.drives[0];
            if vendor {
                drive.vendor = "OTHER".into()
            } else {
                drive.product = "OTHER".into()
            }
            let scan = discover::aggregate_cluster_discovery(
                vec![(1, None, report(1)), (2, None, second)],
                vec![],
                &BTreeSet::new(),
            );
            assert!(!scan.candidates[0].eligible);
            for choice in [None, Some(port)] {
                assert!(validate_preflight(&scan, "C1", choice).is_err());
            }
        }
    }

    #[test]
    fn preflight_rejects_drives_claimed_by_multiple_libraries() {
        use crate::daemon::discovery::{DiscoveryFilter, NodeDeviceDiscovery, SimTopology};
        use crate::scsi::onboarding_test_fixture::SimLibrary;
        let topology = SimTopology::new();
        let port = "0x5000a00000000001";
        for (node, serial) in [(1, "CH-A"), (2, "CH-B")] {
            let lib = SimLibrary::with_serials(serial, vec!["DR-01".into()], 2, 1);
            lib.enable_changer_pr();
            topology.attach_changer(node, "/dev/sg10", &lib, 1, Some(port));
            if node == 2 {
                topology.attach_drive(node, "/dev/sg11", &lib, 0, 1, None);
            }
        }
        let scan = discover::aggregate_cluster_discovery(
            (1..=2)
                .map(|id| {
                    (
                        id,
                        None,
                        topology
                            .discovery_for(id)
                            .discover(&DiscoveryFilter::default())
                            .unwrap(),
                    )
                })
                .collect(),
            vec![],
            &BTreeSet::new(),
        );
        assert_eq!(scan.candidates.len(), 2);
        for candidate in &scan.candidates {
            assert!(!candidate.eligible);
            for choice in [Some(port), None] {
                assert!(validate_preflight(&scan, &candidate.changer_serial, choice).is_err());
            }
        }
    }
    #[test]
    fn explicit_wwpn_uses_complete_peer_readback_on_the_same_port() {
        use crate::daemon::discovery::{DiscoveryFilter, NodeDeviceDiscovery, SimTopology};
        use crate::scsi::cdb::opcode;
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimLibrary};

        let serial = "CH-SAME-PORT";
        let port = "0x5000a00000000001";
        let drives = vec!["DR-SAME-PORT".into()];
        for (opcode, action) in [
            (opcode::READ_ELEMENT_STATUS, FaultAction::Busy),
            (opcode::PERSISTENT_RESERVE_IN, FaultAction::HostError(3)),
        ] {
            let good = SimLibrary::with_serials(serial, drives.clone(), 2, 1);
            let unavailable = SimLibrary::with_serials(serial, drives.clone(), 2, 1);
            good.enable_changer_pr();
            unavailable.enable_changer_pr();
            let topology = SimTopology::new();
            topology.attach_changer(1, "/dev/sg10", &good, 1, Some(port));
            topology.attach_drive(1, "/dev/sg11", &good, 0, 1, None);
            topology.attach_custom(2, "/dev/sg20", Some(serial.into()), Some(port), move || {
                let changer = unavailable.changer_as(2);
                changer.inject(Fault {
                    opcode,
                    action: action.clone(),
                    after: 0,
                    remaining: 1,
                });
                Ok(Box::new(changer))
            });
            let scan = discover::aggregate_cluster_discovery(
                (1..=2)
                    .map(|node| {
                        (
                            node,
                            None,
                            topology
                                .discovery_for(node)
                                .discover(&DiscoveryFilter::default())
                                .unwrap(),
                        )
                    })
                    .collect(),
                Vec::new(),
                &BTreeSet::new(),
            );
            let path = &scan.candidates[0].nodes[1].changer_path_details[0];
            if opcode == opcode::READ_ELEMENT_STATUS {
                assert!(path.dvcid_unavailable, "{path:?}");
            } else {
                assert!(path.pr_unavailable, "{path:?}");
            }
            let automatic = validate_preflight(&scan, serial, None)
                .unwrap_or_else(|failure| panic!("自动选择: {}", failure.detail));
            let explicit = validate_preflight(&scan, serial, Some(port))
                .unwrap_or_else(|failure| panic!("显式选择 {opcode:#x}: {}", failure.detail));
            assert_eq!(explicit.changer_target_port, automatic.changer_target_port);
            assert_eq!(explicit.drive_serials, automatic.drive_serials);

            let mut scan = scan;
            let path = &mut scan.candidates[0].nodes[1].changer_path_details[0];
            if opcode == opcode::READ_ELEMENT_STATUS {
                path.observed_drive_count = Some(2);
            } else {
                // A partially read PR table cannot be discarded as a transport outage.
                path.pr.as_mut().unwrap().generation = Some(1);
            }
            assert!(validate_preflight(&scan, serial, Some(port)).is_err());
        }
    }

    #[test]
    fn preflight_auto_selects_single_fc_port_when_unambiguous() {
        let mut cand = base_candidate();
        cand.changer_target_ports = vec!["0x500507630f001111".into()];
        cand.nodes[0].changer_target_ports = cand.changer_target_ports.clone();
        cand.nodes[0].changer_path_details[0].fc_target_port =
            Some(cand.changer_target_ports[0].clone());
        cand.nodes[0]
            .fc_port_path_counts
            .insert("0x500507630f001111".into(), 1);
        let valid = validate_preflight(&wrap(cand), "CH-01", None).unwrap();
        assert_eq!(
            valid.changer_target_port.as_deref(),
            Some("0x500507630f001111")
        );
    }

    #[test]
    fn preflight_rejects_pr_unsupported_with_412() {
        let mut cand = base_candidate();
        cand.pr_status[0].pr_unsupported = true;
        cand.pr_status[0].generation = None;
        let err = validate_preflight(&wrap(cand), "CH-01", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "pr_unsupported");
    }

    #[test]
    fn preflight_rejects_dvcid_mismatch_and_duplicate_with_412() {
        let mut cand = base_candidate();
        cand.eligible = false;
        cand.blocking_reasons.push(BlockingReason {
            code: "dvcid_mismatch".into(),
            message: "节点 1 与节点 2 DVCID 不一致".into(),
            device_serial: Some("CH-01".into()),
        });
        let err = validate_preflight(&wrap(cand), "CH-01", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "dvcid_mismatch");

        let mut dup = base_candidate();
        dup.eligible = false;
        dup.blocking_reasons.push(BlockingReason {
            code: "dvcid_duplicate_serial".into(),
            message: "重复 DVCID".into(),
            device_serial: Some("CH-01".into()),
        });
        let err = validate_preflight(&wrap(dup), "CH-01", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "dvcid_duplicate_serial");
    }

    #[test]
    fn preflight_rejects_dual_hba_same_wwpn_even_when_port_explicitly_requested() {
        let mut cand = base_candidate();
        cand.eligible = false;
        cand.changer_target_ports = vec!["0x500507630f001111".into()];
        cand.nodes[0].changer_paths = vec!["/dev/sg1".into(), "/dev/sg2".into()];
        let mut second = cand.nodes[0].changer_path_details[0].clone();
        cand.nodes[0].changer_path_details[0].fc_target_port = Some("0x500507630f001111".into());
        second.device_path = "/dev/sg2".into();
        second.fc_target_port = Some("0x500507630f002222".into());
        cand.nodes[0].changer_path_details.push(second);
        cand.nodes[0].changer_target_ports = vec!["0x500507630f001111".into()];
        cand.nodes[0]
            .fc_port_path_counts
            .insert("0x500507630f001111".into(), 2);
        cand.nodes[0].multipath_ambiguous = true;
        cand.blocking_reasons.push(BlockingReason {
            code: "changer_multipath_ambiguous".into(),
            message: "multipath".into(),
            device_serial: Some("CH-01".into()),
        });

        let err = validate_preflight(&wrap(cand), "CH-01", Some("0x500507630f001111")).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            err.blocking_reasons[0].code,
            "changer_target_port_ambiguous"
        );
    }

    #[test]
    fn preflight_rejects_ambiguous_drive_paths_and_fc_port_read_errors_with_412() {
        use crate::daemon::discovery::{
            DiscoveredChanger, DiscoveredDevicePath, DiscoveredDrive, NodeDiscoveryReport,
            PrObservation,
        };
        use crate::daemon::http::discover::aggregate_cluster_discovery;

        let ok_pr = PrObservation {
            probe_skipped: false,
            pr_occupied: false,
            pr_unsupported: false,
            generation: Some(1),
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: None,
        };

        // 1. 驱动器在唯一在线节点存在两条重复路径 -> 412 drive_path_ambiguous
        let dup_drive_report = NodeDiscoveryReport {
            changers: vec![DiscoveredChanger {
                serial: "CH-DRV-AMB".into(),
                vendor: "IBM".into(),
                product: "3573-TL".into(),
                revision: "1.0".into(),
                identity_conflict: false,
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
                    device_path: "/dev/sg1".into(),
                    fc_target_port: None,
                    fc_target_port_error: None,
                    pr: Some(ok_pr.clone()),
                    dvcid_drive_serials: Some(vec!["DRV-AMB-01".into()]),
                    loaded_drive_serials: Some(Vec::new()),
                    dvcid_error: None,
                }],
                fc_target_ports: Vec::new(),
                fc_port_path_counts: BTreeMap::new(),
                multipath_ambiguous: false,
                dvcid_drive_serials: vec!["DRV-AMB-01".into()],
                dvcid_error: None,
                pr: ok_pr.clone(),
            }],
            drives: vec![DiscoveredDrive {
                identity_conflict: false,
                serial: "DRV-AMB-01".into(),
                vendor: "IBM".into(),
                product: "ULT3580-TD8".into(),
                revision: "1.0".into(),
                paths: vec![
                    DiscoveredDevicePath {
                        fc_nexus: Some((1, 1)),
                        unconfirmed_dte: false,
                        dvcid_models: Default::default(),
                        observed_dvcid: Default::default(),
                        duplicate_dvcid: Default::default(),
                        observed_drive_count: None,
                        shared_ie_out_of_range: false,
                        dvcid_unavailable: false,
                        pr_unavailable: false,
                        device_path: "/dev/sg2".into(),
                        fc_target_port: None,
                        fc_target_port_error: None,
                        pr: Some(ok_pr.clone()),
                        dvcid_drive_serials: None,
                        loaded_drive_serials: Some(Vec::new()),
                        dvcid_error: None,
                    },
                    DiscoveredDevicePath {
                        fc_nexus: Some((1, 1)),
                        unconfirmed_dte: false,
                        dvcid_models: Default::default(),
                        observed_dvcid: Default::default(),
                        duplicate_dvcid: Default::default(),
                        observed_drive_count: None,
                        shared_ie_out_of_range: false,
                        dvcid_unavailable: false,
                        pr_unavailable: false,
                        device_path: "/dev/sg3".into(),
                        fc_target_port: None,
                        fc_target_port_error: None,
                        pr: Some(ok_pr.clone()),
                        dvcid_drive_serials: None,
                        loaded_drive_serials: Some(Vec::new()),
                        dvcid_error: None,
                    },
                ],
                fc_target_ports: Vec::new(),
                multipath_ambiguous: true,
                pr: ok_pr.clone(),
            }],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let disc = aggregate_cluster_discovery(
            vec![(1, None, dup_drive_report)],
            Vec::new(),
            &BTreeSet::new(),
        );
        let err = validate_preflight(&disc, "CH-DRV-AMB", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "drive_path_ambiguous");

        // 2. 换带器 FC 目标端口读取失败 -> 不得降级为非 FC，必须返回 412 changer_fc_port_error
        let port_err_report = NodeDiscoveryReport {
            changers: vec![DiscoveredChanger {
                serial: "CH-PORT-ERR".into(),
                vendor: "IBM".into(),
                product: "3573-TL".into(),
                revision: "1.0".into(),
                identity_conflict: false,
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
                    device_path: "/dev/sg1".into(),
                    fc_target_port: None,
                    fc_target_port_error: Some("port_name I/O error".into()),
                    pr: Some(ok_pr.clone()),
                    dvcid_drive_serials: Some(vec!["DRV-OK-01".into()]),
                    loaded_drive_serials: Some(Vec::new()),
                    dvcid_error: None,
                }],
                fc_target_ports: Vec::new(),
                fc_port_path_counts: BTreeMap::new(),
                multipath_ambiguous: false,
                dvcid_drive_serials: vec!["DRV-OK-01".into()],
                dvcid_error: None,
                pr: ok_pr.clone(),
            }],
            drives: vec![DiscoveredDrive {
                identity_conflict: false,
                serial: "DRV-OK-01".into(),
                vendor: "IBM".into(),
                product: "ULT3580-TD8".into(),
                revision: "1.0".into(),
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
                    device_path: "/dev/sg2".into(),
                    fc_target_port: None,
                    fc_target_port_error: None,
                    pr: Some(ok_pr.clone()),
                    dvcid_drive_serials: None,
                    loaded_drive_serials: Some(Vec::new()),
                    dvcid_error: None,
                }],
                fc_target_ports: Vec::new(),
                multipath_ambiguous: false,
                pr: ok_pr,
            }],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };
        let disc = aggregate_cluster_discovery(
            vec![(1, None, port_err_report)],
            Vec::new(),
            &BTreeSet::new(),
        );
        let err = validate_preflight(&disc, "CH-PORT-ERR", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "changer_fc_port_error");
    }

    #[test]
    fn preflight_explicit_wwpn_rejects_dvcid_failure_on_selected_port_without_inheriting_other_port()
     {
        use crate::daemon::discovery::{
            DiscoveredChanger, DiscoveredDevicePath, DiscoveredDrive, NodeDiscoveryReport,
            PrObservation,
        };
        use crate::daemon::http::discover::aggregate_cluster_discovery;

        let ok_pr = PrObservation {
            probe_skipped: false,
            pr_occupied: false,
            pr_unsupported: false,
            generation: Some(1),
            keys: Vec::new(),
            holder_key: None,
            holder_type: None,
            error: None,
        };
        let wwpn_a = "0x5000e1117018600a";
        let wwpn_b = "0x5000e1117018600b";
        let mut counts = BTreeMap::new();
        counts.insert(wwpn_a.to_owned(), 1);
        counts.insert(wwpn_b.to_owned(), 1);

        let mut report = NodeDiscoveryReport {
            changers: vec![DiscoveredChanger {
                serial: "CH-DUAL-WWPN".into(),
                vendor: "IBM".into(),
                product: "3573-TL".into(),
                revision: "1.0".into(),
                identity_conflict: false,
                paths: vec![
                    DiscoveredDevicePath {
                        fc_nexus: Some((1, 1)),
                        unconfirmed_dte: false,
                        dvcid_models: Default::default(),
                        observed_dvcid: Default::default(),
                        duplicate_dvcid: Default::default(),
                        observed_drive_count: None,
                        shared_ie_out_of_range: false,
                        dvcid_unavailable: false,
                        pr_unavailable: false,
                        device_path: "/dev/sg1".into(),
                        fc_target_port: Some(wwpn_a.into()),
                        fc_target_port_error: None,
                        pr: Some(ok_pr.clone()),
                        dvcid_drive_serials: Some(vec!["DRV-A01".into()]),
                        loaded_drive_serials: Some(Vec::new()),
                        dvcid_error: None,
                    },
                    DiscoveredDevicePath {
                        fc_nexus: Some((1, 2)),
                        unconfirmed_dte: false,
                        dvcid_models: Default::default(),
                        observed_dvcid: Default::default(),
                        duplicate_dvcid: Default::default(),
                        observed_drive_count: None,
                        shared_ie_out_of_range: false,
                        dvcid_unavailable: false,
                        pr_unavailable: false,
                        device_path: "/dev/sg2".into(),
                        fc_target_port: Some(wwpn_b.into()),
                        fc_target_port_error: None,
                        pr: Some(PrObservation {
                            probe_skipped: true,
                            ..PrObservation::probe_error("SCSI INQUIRY on WWPN B failed")
                        }),
                        dvcid_drive_serials: None,
                        loaded_drive_serials: Some(Vec::new()),
                        dvcid_error: Some("SCSI NOT READY on WWPN B".into()),
                    },
                ],
                fc_target_ports: vec![wwpn_a.into(), wwpn_b.into()],
                fc_port_path_counts: counts,
                multipath_ambiguous: true,
                dvcid_drive_serials: vec!["DRV-A01".into()],
                dvcid_error: Some("SCSI NOT READY on WWPN B".into()),
                pr: PrObservation::probe_error("SCSI INQUIRY on WWPN B failed"),
            }],
            drives: vec![DiscoveredDrive {
                identity_conflict: false,
                serial: "DRV-A01".into(),
                vendor: "IBM".into(),
                product: "ULT3580-TD8".into(),
                revision: "1.0".into(),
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
                    device_path: "/dev/sg3".into(),
                    fc_target_port: None,
                    fc_target_port_error: None,
                    pr: Some(ok_pr.clone()),
                    dvcid_drive_serials: None,
                    loaded_drive_serials: Some(Vec::new()),
                    dvcid_error: None,
                }],
                fc_target_ports: Vec::new(),
                multipath_ambiguous: false,
                pr: ok_pr,
            }],
            skipped_managed_serials: Vec::new(),
            unresolved_devices: Vec::new(),
            warnings: Vec::new(),
        };

        let disc = aggregate_cluster_discovery(
            vec![(1, None, report.clone())],
            Vec::new(),
            &BTreeSet::new(),
        );

        // 显式指定 WWPN B：不得继承 WWPN A 的 DVCID，必须返回 412 dvcid_failed
        let err = validate_preflight(&disc, "CH-DUAL-WWPN", Some(wwpn_b)).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "dvcid_failed");

        // 显式指定 WWPN A：WWPN A 的 DVCID 与路径绑定均正常，允许通过
        let valid = validate_preflight(&disc, "CH-DUAL-WWPN", Some(wwpn_a))
            .expect("WWPN A DVCID 正常时显式指定 WWPN A 应通过前置校验");
        assert_eq!(valid.changer_target_port.as_deref(), Some(wwpn_a));
        assert_eq!(valid.drive_serials, vec!["DRV-A01"]);

        // An error after READ KEYS, even with an empty key table, must
        // not be treated like an INQUIRY failure on the alternate.
        let mut partial = report.clone();
        let probe = partial.changers[0].paths[1].pr.as_mut().unwrap();
        probe.probe_skipped = false;
        probe.generation = Some(1);
        probe.error = Some("READ RESERVATION failed".into());
        let scan =
            aggregate_cluster_discovery(vec![(1, None, partial)], Vec::new(), &BTreeSet::new());
        let error = validate_preflight(&scan, "CH-DUAL-WWPN", Some(wwpn_a)).unwrap_err();
        assert_eq!(error.blocking_reasons[0].code, "pr_probe_error");

        // A verified alternate path with a different drive range is a
        // scope conflict even when the selected path is independently valid.
        let mut conflicting = report.clone();
        let alternative = &mut conflicting.changers[0].paths[1];
        alternative.dvcid_drive_serials = Some(vec!["DRV-A01".into(), "DRV-OTHER".into()]);
        alternative.dvcid_error = None;
        let conflicting =
            aggregate_cluster_discovery(vec![(1, None, conflicting)], Vec::new(), &BTreeSet::new());
        let err = validate_preflight(&conflicting, "CH-DUAL-WWPN", Some(wwpn_a)).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert!(
            err.blocking_reasons
                .iter()
                .any(|reason| reason.code == "dvcid_mismatch")
        );

        let mut incomplete = report.clone();
        let alternative = &mut incomplete.changers[0].paths[1];
        alternative.observed_drive_count = Some(2);
        alternative.loaded_drive_serials = None;
        alternative.dvcid_unavailable = true;
        let conflicting_count =
            aggregate_cluster_discovery(vec![(1, None, incomplete)], Vec::new(), &BTreeSet::new());
        let err = validate_preflight(&conflicting_count, "CH-DUAL-WWPN", Some(wwpn_a)).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert!(
            err.blocking_reasons
                .iter()
                .any(|reason| reason.code == "dvcid_mismatch")
        );

        let mut missing = report.clone();
        missing.changers[0].paths[0].pr = None;
        let incomplete = aggregate_cluster_discovery(
            vec![(1, None, report.clone()), (2, None, missing)],
            Vec::new(),
            &BTreeSet::new(),
        );
        let err = validate_preflight(&incomplete, "CH-DUAL-WWPN", Some(wwpn_a)).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "pr_probe_error");

        report.changers[0].pr.pr_occupied = true;
        let occupied = aggregate_cluster_discovery(
            vec![(1, None, report.clone())],
            Vec::new(),
            &BTreeSet::new(),
        );
        for port in [Some(wwpn_a), Some(wwpn_b), None] {
            let err = validate_preflight(&occupied, "CH-DUAL-WWPN", port).unwrap_err();
            assert_eq!(err.status, StatusCode::CONFLICT);
        }

        report.changers[0].pr.pr_occupied = false;
        let mut unrelated = report.drives[0].clone();
        unrelated.serial = "DRV-OUTSIDE".into();
        unrelated.pr.pr_occupied = true;
        report.drives.push(unrelated);
        let unoccupied = aggregate_cluster_discovery(
            vec![(1, None, report.clone())],
            Vec::new(),
            &BTreeSet::new(),
        );
        assert!(validate_preflight(&unoccupied, "CH-DUAL-WWPN", Some(wwpn_a)).is_ok());

        report.drives[0].pr.pr_occupied = true;
        let occupied =
            aggregate_cluster_discovery(vec![(1, None, report)], Vec::new(), &BTreeSet::new());
        let err = validate_preflight(&occupied, "CH-DUAL-WWPN", Some(wwpn_b)).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(
            err.blocking_reasons[0].device_serial.as_deref(),
            Some("DRV-A01")
        );
    }

    #[test]
    fn basic_request_validation_normalizes_ports_and_rejects_invalid_serials() {
        let mut options = LibraryOnboardOptions {
            name: Some("lab".into()),
            changer_target_port: Some("500507630F001111".into()),
            auto_resume: Some(false),
        };
        assert_eq!(
            validate_basic_request("CH-01", &options)
                .unwrap()
                .as_deref(),
            Some("0x500507630f001111")
        );
        assert!(validate_basic_request("bad/serial", &options).is_err());
        options.changer_target_port = Some("not-a-wwpn".into());
        assert!(validate_basic_request("CH-01", &options).is_err());
        assert!(
            serde_json::from_str::<LibraryOnboardOptions>(r#"{"namespace":"caller-id"}"#).is_err()
        );
    }

    #[test]
    fn onboard_receipt_returns_200_only_for_online_and_202_for_onboarding_and_blocked() {
        let mut rec = LibraryOnboardRecord {
            changer_serial: "CH-01".into(),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            drive_serials: vec!["DRV-01".into()],
            phase: LibraryOnboardPhase::Onboarding,
            auto_resume: false,
            reason: None,
            updated_at_millis: 1,
        };
        assert_eq!(onboard_receipt(&rec).status(), StatusCode::ACCEPTED);
        rec.phase = LibraryOnboardPhase::Blocked;
        rec.reason = Some("fault".into());
        assert_eq!(onboard_receipt(&rec).status(), StatusCode::ACCEPTED);
        rec.phase = LibraryOnboardPhase::Online;
        rec.reason = None;
        assert_eq!(onboard_receipt(&rec).status(), StatusCode::OK);
    }

    #[test]
    fn delayed_attach_runtimes_retains_locks_prevents_duplicates_and_finishes_on_ack() {
        use crate::daemon::node::RaftNodeStatus;
        use crate::managed_catalog::PreparedLibraryRoute;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct DropFlagGuard(Arc<AtomicBool>);
        impl Drop for DropFlagGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        struct FakeBackend {
            managed: ManagedPhysicalLibrary,
            route: ActiveLibraryRoute,
            prepare_calls: Arc<AtomicUsize>,
            lock_dropped: Arc<AtomicBool>,
            reply_txs: Arc<Mutex<Vec<Sender<crate::error::Result<()>>>>>,
            blocked_calls: Arc<Mutex<Vec<(String, String)>>>,
        }

        impl AttachBackend for FakeBackend {
            fn node_id(&self) -> u8 {
                1
            }

            fn load_managed(
                &self,
                serial: &str,
            ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                if serial == self.managed.changer_serial {
                    Ok(Some((self.managed.clone(), self.route)))
                } else {
                    Ok(None)
                }
            }

            fn list_managed(
                &self,
            ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                Ok(vec![(self.managed.clone(), self.route)])
            }

            fn mark_blocked(&self, serial: &str, reason: &str) {
                self.blocked_calls
                    .lock()
                    .unwrap()
                    .push((serial.to_owned(), reason.to_owned()));
            }

            fn prepare_attachment(
                &self,
                managed: &ManagedPhysicalLibrary,
                route: ActiveLibraryRoute,
            ) -> std::result::Result<PendingAttachment, String> {
                self.prepare_calls.fetch_add(1, Ordering::AcqRel);
                let (reply_tx, reply_rx) = mpsc::channel();
                self.reply_txs.lock().unwrap().push(reply_tx);
                Ok(PendingAttachment {
                    authoritative: managed.to_library_config(),
                    route,
                    name: managed.name.clone(),
                    changer_status: Arc::new(Mutex::new(RaftNodeStatus::default())),
                    drive_handles: Vec::new(),
                    actors: Vec::new(),
                    reclaim_owner: None,
                    locks: vec![Box::new(DropFlagGuard(self.lock_dropped.clone()))],
                    reply_rx,
                })
            }
        }

        let managed = ManagedPhysicalLibrary {
            device_models: Default::default(),
            changer_serial: "LIB-DELAY".into(),
            name: Some("delayed".into()),
            changer_target_port: None,
            drive_serials: vec!["DRV-DELAY-1".into()],
            namespace: Uuid::new_v4(),
            created_at_millis: 1,
        };
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace: managed.namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [0u8; 32],
            initial_owner_epoch: 2,
        };
        let lib_cfg = managed.to_library_config();
        let registry = DynamicLibraryRegistry::new_empty();
        let prepare_calls = Arc::new(AtomicUsize::new(0));
        let lock_dropped = Arc::new(AtomicBool::new(false));
        let reply_txs = Arc::new(Mutex::new(Vec::new()));
        let blocked_calls = Arc::new(Mutex::new(Vec::new()));

        let backend = FakeBackend {
            managed,
            route,
            prepare_calls: prepare_calls.clone(),
            lock_dropped: lock_dropped.clone(),
            reply_txs: reply_txs.clone(),
            blocked_calls: blocked_calls.clone(),
        };

        let (tx, rx) = mpsc::channel();
        let reg_clone = registry.clone();
        let handle = thread::spawn(move || {
            run_library_attacher_loop(
                reg_clone,
                rx,
                RetryQueue::new(MAX_RETRY_QUEUE_LEN, Duration::from_millis(50)),
                Vec::new(),
                &backend,
            );
        });

        // 1. Trigger initial attachment; Raft ack will NOT arrive before the 50ms timeout.
        tx.send(LibraryHookEvent::Register(lib_cfg.clone()))
            .unwrap();
        thread::sleep(Duration::from_millis(120));

        assert_eq!(prepare_calls.load(Ordering::Acquire), 1);
        assert!(
            !lock_dropped.load(Ordering::Acquire),
            "device locks must be retained while AttachRuntimes is still pending"
        );
        assert!(
            !registry.contains_route("LIB-DELAY"),
            "library must not be registered before Raft acknowledges AttachRuntimes"
        );

        // 2. Duplicate Register / ReconcileFromSnapshot while pending must NOT spawn a second attempt!
        tx.send(LibraryHookEvent::Register(lib_cfg.clone()))
            .unwrap();
        tx.send(LibraryHookEvent::ReconcileFromSnapshot {
            restored_serials: vec!["LIB-DELAY".into()],
            fc_revisions: BTreeMap::new(),
        })
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            prepare_calls.load(Ordering::Acquire),
            1,
            "duplicate attachment must be suppressed while previous attempt is still pending"
        );
        assert!(!lock_dropped.load(Ordering::Acquire));

        // 3. Once Raft finally acknowledges Ok(()), registry is updated and locks remain held!
        let reply_tx = reply_txs.lock().unwrap().remove(0);
        reply_tx.send(Ok(())).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !registry.contains_route("LIB-DELAY") {
            assert!(
                std::time::Instant::now() < deadline,
                "registry did not register library after delayed AttachRuntimes ack"
            );
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            !lock_dropped.load(Ordering::Acquire),
            "device locks must remain held after library is registered"
        );
        assert!(blocked_calls.lock().unwrap().is_empty());

        drop(tx);
        handle.join().unwrap();
        assert!(
            lock_dropped.load(Ordering::Acquire),
            "locks are cleanly released on attacher shutdown"
        );
    }

    #[test]
    fn slow_attach_retries_yield_to_registration_and_pending_ack() {
        struct SlowRetryBackend {
            template: ManagedPhysicalLibrary,
            route: ActiveLibraryRoute,
            slow_started: Sender<()>,
            resume_slow: Receiver<()>,
            register: Sender<String>,
            acknowledgements: Sender<Sender<crate::error::Result<()>>>,
        }

        impl AttachBackend for SlowRetryBackend {
            fn node_id(&self) -> u8 {
                1
            }

            fn record_raft_registration(
                &self,
                library: &LibraryConfig,
            ) -> std::result::Result<(), String> {
                self.register.send(library.changer_serial.clone()).unwrap();
                Ok(())
            }

            fn load_managed(
                &self,
                serial: &str,
            ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                if serial.starts_with("SLOW-") {
                    let _ = self.slow_started.send(());
                    let _ = self.resume_slow.recv_timeout(Duration::from_secs(3));
                    return Ok(None);
                }
                let mut library = self.template.clone();
                library.changer_serial = serial.into();
                Ok(Some((library, self.route)))
            }

            fn mark_blocked(&self, _: &str, reason: &str) {
                panic!("{reason}");
            }

            fn list_managed(
                &self,
            ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                Err("snapshot reconciliation must page the registry".into())
            }

            fn managed_serials_page(
                &self,
                after: Option<&str>,
                limit: usize,
            ) -> std::result::Result<Vec<String>, String> {
                Ok((0..24)
                    .map(|n| format!("SLOW-{n:02}"))
                    .filter(|serial| after.is_none_or(|after| serial.as_str() > after))
                    .take(limit)
                    .collect())
            }

            fn prepare_attachment(
                &self,
                managed: &ManagedPhysicalLibrary,
                route: ActiveLibraryRoute,
            ) -> std::result::Result<PendingAttachment, String> {
                let (reply, reply_rx) = mpsc::channel();
                self.acknowledgements.send(reply).unwrap();
                Ok(PendingAttachment {
                    authoritative: managed.to_library_config(),
                    route,
                    name: None,
                    changer_status: Default::default(),
                    drive_handles: Vec::new(),
                    actors: Vec::new(),
                    reclaim_owner: None,
                    locks: Vec::new(),
                    reply_rx,
                })
            }
        }

        let template = ManagedPhysicalLibrary {
            device_models: Default::default(),
            changer_serial: "HEALTHY-A".into(),
            name: None,
            changer_target_port: None,
            drive_serials: vec!["DRIVE".into()],
            namespace: Uuid::new_v4(),
            created_at_millis: 1,
        };
        let first = template.to_library_config();
        let second = LibraryConfig {
            changer_serial: "HEALTHY-B".into(),
            ..first.clone()
        };
        let route = ActiveLibraryRoute {
            route: crate::managed_catalog::PreparedLibraryRoute {
                namespace: template.namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [0; 32],
            initial_owner_epoch: 2,
        };
        let (slow_started, slow) = mpsc::channel();
        let (resume, resume_slow) = mpsc::channel();
        let (register, registered) = mpsc::channel();
        let (acknowledgements, confirmations) = mpsc::channel();
        let (events, incoming) = mpsc::channel();
        let registry = DynamicLibraryRegistry::new_empty();
        let worker_registry = registry.clone();
        events.send(LibraryHookEvent::Register(first)).unwrap();
        events
            .send(LibraryHookEvent::ReconcileFromSnapshot {
                restored_serials: Vec::new(),
                fc_revisions: BTreeMap::new(),
            })
            .unwrap();
        let worker = thread::spawn(move || {
            run_library_attacher_loop(
                worker_registry,
                incoming,
                RetryQueue::new(32, Duration::from_millis(300)),
                Vec::new(),
                &SlowRetryBackend {
                    template,
                    route,
                    slow_started,
                    resume_slow,
                    register,
                    acknowledgements,
                },
            );
        });
        let timeout = Duration::from_secs(3);
        assert_eq!(registered.recv_timeout(timeout).unwrap(), "HEALTHY-A");
        let first_ack = confirmations.recv_timeout(timeout).unwrap();
        slow.recv_timeout(timeout).unwrap();
        first_ack.send(Ok(())).unwrap();
        events.send(LibraryHookEvent::Register(second)).unwrap();
        // Hold the current lookup beyond this batch's time budget.
        thread::sleep(ATTACH_RETRY_BUDGET);
        resume.send(()).unwrap();
        let second_registered = registered.recv_timeout(timeout);
        let first_published = registry.contains_route("HEALTHY-A");
        drop(events);
        drop(resume);
        worker.join().unwrap();
        assert_eq!(second_registered.unwrap(), "HEALTHY-B");
        assert!(first_published);
    }

    #[test]
    fn failed_attachment_stops_and_joins_actor_threads_before_releasing_locks() {
        use crate::daemon::node::RaftNodeStatus;
        use crate::managed_catalog::PreparedLibraryRoute;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct OrderingLockGuard {
            actor_exited: Arc<AtomicBool>,
            lock_released: Arc<AtomicBool>,
            actor_was_dead_at_unlock: Arc<AtomicBool>,
            probe_count: Arc<AtomicUsize>,
            probes_at_unlock: Arc<AtomicUsize>,
        }
        impl Drop for OrderingLockGuard {
            fn drop(&mut self) {
                self.actor_was_dead_at_unlock
                    .store(self.actor_exited.load(Ordering::Acquire), Ordering::Release);
                self.probes_at_unlock
                    .store(self.probe_count.load(Ordering::Acquire), Ordering::Release);
                self.lock_released.store(true, Ordering::Release);
            }
        }

        struct RejectingBackend {
            managed: ManagedPhysicalLibrary,
            route: ActiveLibraryRoute,
            reject: AtomicBool,
            actor_exited: Arc<AtomicBool>,
            lock_released: Arc<AtomicBool>,
            actor_was_dead_at_unlock: Arc<AtomicBool>,
            probe_count: Arc<AtomicUsize>,
            probes_at_unlock: Arc<AtomicUsize>,
        }

        impl AttachBackend for RejectingBackend {
            fn node_id(&self) -> u8 {
                1
            }

            fn load_managed(
                &self,
                serial: &str,
            ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                if serial == self.managed.changer_serial {
                    Ok(Some((self.managed.clone(), self.route)))
                } else {
                    Ok(None)
                }
            }

            fn list_managed(
                &self,
            ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                Ok(vec![(self.managed.clone(), self.route)])
            }

            fn mark_blocked(&self, _serial: &str, _reason: &str) {}

            fn prepare_attachment(
                &self,
                managed: &ManagedPhysicalLibrary,
                route: ActiveLibraryRoute,
            ) -> std::result::Result<PendingAttachment, String> {
                let (exec_tx, exec_rx) = mpsc::channel::<ExecRequest>();
                let exited = self.actor_exited.clone();
                let probes = self.probe_count.clone();
                let handle = thread::spawn(move || {
                    loop {
                        probes.fetch_add(1, Ordering::AcqRel);
                        match exec_rx.recv_timeout(Duration::from_millis(5)) {
                            Ok(ExecRequest::Shutdown { done }) => {
                                if let Some(tx) = done {
                                    let _ = tx.send(());
                                }
                                break;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                        }
                    }
                    exited.store(true, Ordering::Release);
                });

                let (reply_tx, reply_rx) = mpsc::channel();
                // Simulate Raft rejecting AttachRuntimes (e.g. 2nd runtime staging failure).
                let mut actors = vec![SpawnedActor {
                    exec: exec_tx,
                    handle,
                }];
                let result = if self.reject.load(Ordering::Acquire) {
                    Err(crate::error::TapeError::Ltfs(
                        "injected AttachRuntimes failure".into(),
                    ))
                } else {
                    stop_and_join_actors(&mut actors);
                    Ok(())
                };
                reply_tx.send(result).unwrap();

                Ok(PendingAttachment {
                    authoritative: managed.to_library_config(),
                    route,
                    name: managed.name.clone(),
                    changer_status: Arc::new(Mutex::new(RaftNodeStatus::default())),
                    drive_handles: Vec::new(),
                    actors,
                    reclaim_owner: None,
                    locks: vec![Box::new(OrderingLockGuard {
                        actor_exited: self.actor_exited.clone(),
                        lock_released: self.lock_released.clone(),
                        actor_was_dead_at_unlock: self.actor_was_dead_at_unlock.clone(),
                        probe_count: self.probe_count.clone(),
                        probes_at_unlock: self.probes_at_unlock.clone(),
                    })],
                    reply_rx,
                })
            }
        }

        let managed = ManagedPhysicalLibrary {
            device_models: Default::default(),
            changer_serial: "LIB-FAIL".into(),
            name: None,
            changer_target_port: None,
            drive_serials: vec!["DRV-FAIL-1".into()],
            namespace: Uuid::new_v4(),
            created_at_millis: 1,
        };
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace: managed.namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [0u8; 32],
            initial_owner_epoch: 2,
        };
        let serial = managed.changer_serial.clone();
        let actor_exited = Arc::new(AtomicBool::new(false));
        let lock_released = Arc::new(AtomicBool::new(false));
        let actor_was_dead_at_unlock = Arc::new(AtomicBool::new(false));
        let probe_count = Arc::new(AtomicUsize::new(0));
        let probes_at_unlock = Arc::new(AtomicUsize::new(0));

        let backend = RejectingBackend {
            managed,
            route,
            reject: AtomicBool::new(true),
            actor_exited: actor_exited.clone(),
            lock_released: lock_released.clone(),
            actor_was_dead_at_unlock: actor_was_dead_at_unlock.clone(),
            probe_count: probe_count.clone(),
            probes_at_unlock: probes_at_unlock.clone(),
        };

        let registry = DynamicLibraryRegistry::new_empty();
        let mut pending = BTreeMap::new();
        let mut held = BTreeMap::new();
        let mut queue = RetryQueue::new(MAX_RETRY_QUEUE_LEN, RETRY_BASE_BACKOFF);
        queue.schedule(serial.clone());
        for expected in [400, 800, 1600, 3200, 5000, 5000] {
            queue.entries.get_mut(&serial).unwrap().next_attempt = Instant::now();
            poll_retry_queue(
                &registry,
                &backend,
                &mut pending,
                &mut queue,
                &mut BTreeMap::new(),
            );
            assert!(pending.contains_key(&serial));
            let before = Instant::now();
            poll_pending_attachments(
                &registry,
                &backend,
                &mut pending,
                &mut held,
                &mut queue,
                &BTreeMap::new(),
            );
            let retry = &queue.entries[&serial];
            assert_eq!(retry.backoff, Duration::from_millis(expected));
            assert!(retry.next_attempt >= before + retry.backoff);
        }

        assert!(
            actor_was_dead_at_unlock.load(Ordering::Acquire),
            "actor thread MUST be stopped and joined BEFORE device locks are released"
        );
        let probes_then = probes_at_unlock.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(
            probe_count.load(Ordering::Acquire),
            probes_then,
            "zero further device probes may occur after device locks are released"
        );
        assert!(!registry.contains_route("LIB-FAIL"));

        let mut saturated = RetryQueue::new(1, RETRY_BASE_BACKOFF);
        saturated.schedule(serial.clone());
        saturated.schedule("UNSEEN".into());
        saturated.entries.get_mut(&serial).unwrap().next_attempt = Instant::now();
        poll_retry_queue(
            &registry,
            &backend,
            &mut pending,
            &mut saturated,
            &mut BTreeMap::new(),
        );
        poll_pending_attachments(
            &registry,
            &backend,
            &mut pending,
            &mut held,
            &mut saturated,
            &BTreeMap::new(),
        );
        assert!(saturated.has_capacity());
        assert!(saturated.reconcile_at.is_some());

        backend.reject.store(false, Ordering::Release);
        queue.entries.get_mut(&serial).unwrap().next_attempt = Instant::now();
        poll_retry_queue(
            &registry,
            &backend,
            &mut pending,
            &mut queue,
            &mut BTreeMap::new(),
        );
        // The old attach has already acknowledged. Simulate applying an FC
        // binding before the attacher consumes that acknowledgement.
        let alternate = "0x5000a00000000002";
        let applied = BTreeMap::from([(
            serial.clone(),
            AppliedLibraryBinding {
                library: Some(LibraryConfig {
                    changer_target_port: Some(alternate.into()),
                    ..backend.managed.to_library_config()
                }),
                fc: Some((1, Some(42))),
                refresh_pending: false,
            },
        )]);
        poll_pending_attachments(
            &registry,
            &backend,
            &mut pending,
            &mut held,
            &mut queue,
            &applied,
        );
        assert!(registry.contains_route(&serial));
        assert_eq!(
            registry.control_snapshot().1[0]
                .changer_target_port
                .as_deref(),
            Some(alternate)
        );
        assert!(!queue.entries.contains_key(&serial));
    }

    #[test]
    fn skipped_startup_online_library_retries_automatically_when_lock_released() {
        exercise_attachment_retry(None);
    }

    #[test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
    fn reclaim_worker_retries_after_first_start_failure() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        exercise_attachment_retry(Some(Arc::new(
            ManagedCatalog::open(Some(&cluster)).unwrap(),
        )));
    }

    fn exercise_attachment_retry(catalog: Option<Arc<ManagedCatalog>>) {
        use crate::daemon::node::RaftNodeStatus;
        use crate::managed_catalog::PreparedLibraryRoute;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct LockRetryBackend {
            catalog: Option<Arc<ManagedCatalog>>,
            managed: ManagedPhysicalLibrary,
            permanently_blocked: ManagedPhysicalLibrary,
            route: ActiveLibraryRoute,
            lock_held: Arc<AtomicBool>,
            attempts: Arc<AtomicUsize>,
            reclaim_attempts: Arc<AtomicUsize>,
        }

        impl AttachBackend for LockRetryBackend {
            fn node_id(&self) -> u8 {
                1
            }

            fn load_managed(
                &self,
                serial: &str,
            ) -> std::result::Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                if serial == self.permanently_blocked.changer_serial {
                    Ok(Some((self.permanently_blocked.clone(), self.route)))
                } else if serial == self.managed.changer_serial {
                    Ok(Some((self.managed.clone(), self.route)))
                } else {
                    Ok(None)
                }
            }

            fn list_managed(
                &self,
            ) -> std::result::Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>, String>
            {
                Ok(vec![
                    (self.permanently_blocked.clone(), self.route),
                    (self.managed.clone(), self.route),
                ])
            }

            fn mark_blocked(&self, _serial: &str, _reason: &str) {}

            fn start_reclaim(
                &self,
                _: DeviceCatalog,
                _: Vec<drive::DriveHandle>,
            ) -> crate::error::Result<()> {
                if self.reclaim_attempts.fetch_add(1, Ordering::AcqRel) == 0 {
                    return Err(crate::error::TapeError::NotReady(
                        "模拟首次回收线程创建失败".into(),
                    ));
                }
                Ok(())
            }

            fn prepare_attachment(
                &self,
                managed: &ManagedPhysicalLibrary,
                route: ActiveLibraryRoute,
            ) -> std::result::Result<PendingAttachment, String> {
                self.attempts.fetch_add(1, Ordering::AcqRel);
                if managed.changer_serial == self.permanently_blocked.changer_serial
                    || self.lock_held.load(Ordering::Acquire)
                {
                    return Err("device_lock_failed: held by another process".into());
                }
                let (reply_tx, reply_rx) = mpsc::channel();
                reply_tx.send(Ok(())).unwrap();
                Ok(PendingAttachment {
                    authoritative: managed.to_library_config(),
                    route,
                    name: managed.name.clone(),
                    changer_status: Arc::new(Mutex::new(RaftNodeStatus::default())),
                    drive_handles: Vec::new(),
                    actors: Vec::new(),
                    reclaim_owner: self.catalog.as_ref().map(|catalog| DeviceCatalog {
                        serial: managed.changer_serial.clone(),
                        route,
                        catalog: catalog.clone(),
                        storage: ReadStorageBudget::default(),
                    }),
                    locks: Vec::new(),
                    reply_rx,
                })
            }
        }

        let managed = ManagedPhysicalLibrary {
            device_models: Default::default(),
            changer_serial: "LIB-ONLINE-RETRY".into(),
            name: Some("already-online".into()),
            changer_target_port: None,
            drive_serials: vec!["DRV-RETRY-1".into()],
            namespace: Uuid::new_v4(),
            created_at_millis: 1,
        };
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace: managed.namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [0u8; 32],
            initial_owner_epoch: 2,
        };
        let lock_held = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let reclaim_attempts = Arc::new(AtomicUsize::new(0));
        let backend = LockRetryBackend {
            catalog: catalog.clone(),
            reclaim_attempts: reclaim_attempts.clone(),
            permanently_blocked: ManagedPhysicalLibrary {
                changer_serial: "LIB-BLOCKED-RETRY".into(),
                ..managed.clone()
            },
            managed,
            route,
            lock_held: lock_held.clone(),
            attempts: attempts.clone(),
        };

        let registry = DynamicLibraryRegistry::new_empty();
        let (tx, rx) = mpsc::channel();
        let reg_clone = registry.clone();
        // Seed skipped startup library without sending any Raft RegisterLibrary event.
        let handle = thread::spawn(move || {
            run_library_attacher_loop(
                reg_clone,
                rx,
                RetryQueue::new(1, Duration::from_millis(30)),
                vec!["LIB-BLOCKED-RETRY".into(), "LIB-ONLINE-RETRY".into()],
                &backend,
            );
        });

        // Wait for at least one failed retry while lock is still held.
        let deadline = Instant::now() + Duration::from_secs(2);
        while attempts.load(Ordering::Acquire) == 0 {
            assert!(
                Instant::now() < deadline,
                "retry queue did not attempt attach"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !registry.contains_route("LIB-ONLINE-RETRY"),
            "library must not be registered while device lock is still held"
        );

        // Release the external lock; attacher must automatically attach and restore routes without restart.
        lock_held.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !registry.contains_route("LIB-ONLINE-RETRY") {
            assert!(
                Instant::now() < deadline,
                "skipped startup library was not automatically attached after lock release"
            );
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            registry.library_name("LIB-ONLINE-RETRY").as_deref(),
            Some("already-online")
        );

        if catalog.is_some() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while reclaim_attempts.load(Ordering::Acquire) < 2 {
                assert!(Instant::now() < deadline, "未重试回收线程");
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(reclaim_attempts.load(Ordering::Acquire), 2);
        }
        assert!(!registry.contains_route("LIB-BLOCKED-RETRY"));
        drop(tx);
        handle.join().unwrap();
    }
    #[test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟转发线程创建失败和重试，不访问硬件"]
    fn forward_thread_failure_isolated_to_library_and_retried() {
        exercise_actor_attachment_failure(false);
    }

    #[test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟设备"]
    fn failed_device_probe_initialization_leaves_no_route_and_retries() {
        exercise_actor_attachment_failure(true);
    }

    fn exercise_actor_attachment_failure(fail_probe: bool) {
        use crate::daemon::discovery::SimTopology;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct LockGuard(Arc<AtomicUsize>);
        impl Drop for LockGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let ns = Uuid::new_v4();
        let a = format!("FORWARD-A-{ns}");
        let b = format!("FORWARD-B-{ns}");
        let a_drive = format!("FORWARD-DA-{ns}");
        let b_drive = format!("FORWARD-DB-{ns}");
        for (serial, drive) in [(&a, &a_drive), (&b, &b_drive)] {
            rt.block_on(catalog.onboard_test_library_with_drives(serial, Uuid::new_v4(), &[drive]))
                .unwrap();
        }
        let a_config = rt
            .block_on(catalog.get_active_managed_library(&a))
            .unwrap()
            .unwrap()
            .0
            .to_library_config();
        let b_config = rt
            .block_on(catalog.get_active_managed_library(&b))
            .unwrap()
            .unwrap()
            .0
            .to_library_config();
        let data_dir = std::env::temp_dir().join(format!("tapers-forward-{ns}"));
        let registry = DynamicLibraryRegistry::new_empty();
        let (node_tx, node_rx) = mpsc::channel();
        let (hook, incoming) = mpsc::channel();
        let a_locks = Arc::new(AtomicUsize::new(0));
        let b_locks = Arc::new(AtomicUsize::new(0));
        let b_attempts = Arc::new(AtomicUsize::new(0));
        let lock_devices = {
            let a = a.clone();
            let a_locks = a_locks.clone();
            let b_locks = b_locks.clone();
            let b_attempts = b_attempts.clone();
            Arc::new(move |library: &LibraryConfig| {
                let counter = if library.changer_serial == a {
                    &a_locks
                } else {
                    b_attempts.fetch_add(1, Ordering::AcqRel);
                    &b_locks
                };
                assert_eq!(counter.fetch_add(1, Ordering::AcqRel), 0);
                Ok(vec![
                    Box::new(LockGuard(counter.clone())) as Box<dyn Any + Send>
                ])
            })
        };
        let backend = ProductionAttachBackend::new(
            rt,
            LibraryAttachConfig {
                discovery: None,
                shared_ie: None,
                node_id: 1,
                data_dir: data_dir.clone(),
                policy: BatchPolicy::default(),
                writable: false,
                storage: ReadStorageBudget::default(),
                catalog,
                registry: registry.clone(),
                node_tx,
                provider_factory: Arc::new(SimTopology::new().provider_factory_for(1)),
                lock_devices,
            },
        );
        let attach = thread::spawn({
            let b = b.clone();
            let registry = registry.clone();
            move || {
                if !fail_probe {
                    crate::daemon::multilib::FAIL_SCOPED_SENDER
                        .with(|scope| scope.replace(Some(b)));
                }
                run_library_attacher_loop(
                    registry,
                    incoming,
                    RetryQueue::new(16, Duration::from_millis(30)),
                    Vec::new(),
                    &backend,
                );
            }
        });
        let receive = |serial: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let NodeInput::AttachRuntimes {
                    library,
                    runtimes,
                    reply,
                    ..
                } = node_rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    assert_eq!(library.changer_serial, serial);
                    reply.send(Ok(())).unwrap();
                    break runtimes;
                }
            }
        };
        hook.send(LibraryHookEvent::Register(a_config)).unwrap();
        let a_runtimes = receive(&a);
        let probe_failed = Arc::new(AtomicBool::new(false));
        if fail_probe {
            *crate::daemon::multilib::FAIL_DEVICE_PROBE.lock().unwrap() =
                Some((format!("ltfsd-changer-probe-{b}"), probe_failed.clone()));
        }
        hook.send(LibraryHookEvent::Register(b_config)).unwrap();
        if fail_probe {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !probe_failed.load(Ordering::Acquire) || b_locks.load(Ordering::Acquire) != 0 {
                assert!(Instant::now() < deadline, "失败批次的设备锁应释放");
                thread::sleep(Duration::from_millis(5));
            }
            assert!(!registry.contains_route(&b));
            *crate::daemon::multilib::FAIL_DEVICE_PROBE.lock().unwrap() = None;
        }
        let b_runtimes = receive(&b);
        assert!(b_attempts.load(Ordering::Acquire) >= 2);
        assert!(registry.contains_route(&a));
        assert_eq!(a_locks.load(Ordering::Acquire), 1);
        drop(hook);
        attach.join().unwrap();
        assert_eq!(a_locks.load(Ordering::Acquire), 1);
        assert_eq!(b_locks.load(Ordering::Acquire), 1);
        for runtime in a_runtimes.into_iter().chain(b_runtimes) {
            let (done, stopped) = mpsc::channel();
            runtime
                .exec
                .send(ExecRequest::Shutdown { done: Some(done) })
                .unwrap();
            stopped.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while a_locks.load(Ordering::Acquire) != 0 || b_locks.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "执行器退出后未释放设备锁");
            thread::sleep(Duration::from_millis(5));
        }
        std::fs::remove_dir_all(data_dir).unwrap();
    }
}
