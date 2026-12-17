//! 物理带库在线纳管 API（`PUT/GET /admin/libraries/onboard/{operation}`）、
//! 跨节点 Raft 范围复制与动态运行时挂载器。

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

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

use crate::daemon::changer;
use crate::daemon::discovery::{
    ChangerPathBinding, DeviceProviderFactory, DynamicDeviceSpec, evaluate_changer_port_counts,
};
use crate::daemon::drive;
use crate::daemon::executor::DeviceCatalog;
use crate::daemon::file_service::{BatchPolicy, FileService};
use crate::daemon::http::discover::{
    self, BlockingReason, ClusterDiscoveryResponse, DiscoverConfig,
};
use crate::daemon::http::{DynamicLibraryRegistry, json_reply as reply};
use crate::daemon::media_read::ReadStorageBudget;
use crate::daemon::multilib::LibraryConfig;
use crate::daemon::net::{AdminReply, NodeInput};
use crate::daemon::state::Command;
use crate::managed_catalog::{
    CatalogError, LibraryOnboardInput, LibraryOnboardOutcome, LibraryOnboardPhase,
    LibraryOnboardRecord, ManagedCatalog,
};

/// 物理带库在线纳管提交与查询路径。
pub const ONBOARD_PATH: &str = "/admin/libraries/onboard/{operation}";
/// 节点内部 Raft 范围复制转发路径（仅用于将 `RegisterLibrary` 提案转发至当前 Raft Leader）。
pub const INTERNAL_REPLICATE_PATH: &str = "/internal/libraries/replicate";

const MAX_ONBOARD_BODY_BYTES: usize = 16 * 1024;
const DEFAULT_REPLICATE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REPLICATE_ATTEMPTS: usize = 5;

/// `PUT /admin/libraries/onboard/{operation}` 请求体。
///
/// 采用整库全量纳管语义：驱动器列表由服务端在只读前置发现中通过机械手 DVCID
/// 自动读取并校验，不允许用户手工裁剪驱动器子集。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnboardLibraryRequest {
    pub version: u8,
    pub changer_serial: String,
    pub namespace: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changer_target_port: Option<String>,
}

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
}

impl OnboardConfig {
    pub fn new(
        catalog: Arc<ManagedCatalog>,
        mut discover: DiscoverConfig,
        node_tx: Sender<NodeInput>,
    ) -> Self {
        if discover.authoritative_managed_serials.is_none() {
            discover = discover.with_catalog(Arc::clone(&catalog));
        }
        Self {
            catalog,
            discover,
            node_tx,
            replicate_timeout: DEFAULT_REPLICATE_TIMEOUT,
        }
    }
}

#[derive(Clone)]
struct OnboardState {
    config: OnboardConfig,
}

/// 挂载物理带库在线纳管 HTTP 路由（`PUT/GET /admin/libraries/onboard/{operation}`
/// 与内部 Raft 复制转发端点 `POST /internal/libraries/replicate`）。
pub fn onboard_router(config: OnboardConfig) -> Router {
    let state = Arc::new(OnboardState { config });
    Router::new()
        .route(
            ONBOARD_PATH,
            get(handle_onboard_status).put(handle_onboard_submit),
        )
        .route(INTERNAL_REPLICATE_PATH, post(handle_internal_replicate))
        .with_state(state)
}

/// 对跨节点只读发现结果执行严格的前置纳管校验（纯逻辑，无 I/O、无 FDB 写入）。
pub fn validate_preflight(
    discovery: &ClusterDiscoveryResponse,
    changer_serial: &str,
    requested_port: Option<&str>,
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

    if candidate
        .blocking_reasons
        .iter()
        .any(|r| r.code == "drive_already_managed")
    {
        return Err(PreflightFailure {
            status: StatusCode::CONFLICT,
            error: "drive_already_managed",
            detail: format!("物理带库 {changer_serial} 包含已被本集群其他带库纳管的驱动器"),
            blocking_reasons: candidate.blocking_reasons.clone(),
        });
    }

    let non_multipath_blockers: Vec<BlockingReason> = candidate
        .blocking_reasons
        .iter()
        .filter(|r| r.code != "changer_multipath_ambiguous")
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

    if candidate.drive_serials.is_empty() {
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

    // 纵深防御：核对所有目标设备（机械手 + 全部驱动器）均至少在 1 个在线节点可见且 PR 空闲。
    let mut pr_blockers = Vec::new();
    for pr in &candidate.pr_status {
        if !pr.visible {
            pr_blockers.push(BlockingReason {
                code: "drive_not_visible".into(),
                message: format!("设备 {} 在全集群在线节点均不可见", pr.serial),
                device_serial: Some(pr.serial.clone()),
            });
        } else if pr.pr_occupied {
            pr_blockers.push(BlockingReason {
                code: "pr_occupied".into(),
                message: format!("设备 {} 存在外部持久预留（PR）占用", pr.serial),
                device_serial: Some(pr.serial.clone()),
            });
        } else if pr.pr_unsupported {
            pr_blockers.push(BlockingReason {
                code: "pr_unsupported".into(),
                message: format!(
                    "设备 {} 不支持 PERSISTENT RESERVE IN，无法确认其 PR 状态",
                    pr.serial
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

    let has_multipath = candidate.changer_target_ports.len() > 1
        || candidate.nodes.iter().any(|n| n.multipath_ambiguous);

    let effective_port = match requested_port {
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
            for n in candidate.nodes.iter().filter(|n| n.changer_visible) {
                match evaluate_changer_port_counts(
                    n.changer_paths.len(),
                    &n.fc_port_path_counts,
                    Some(port),
                ) {
                    ChangerPathBinding::Unique(_) => {
                        any_unique = true;
                        break;
                    }
                    ChangerPathBinding::Ambiguous { path_count, .. } => {
                        max_ambiguous_paths = max_ambiguous_paths.max(path_count);
                    }
                    ChangerPathBinding::NotFound | ChangerPathBinding::FcPortRequired => {}
                }
            }
            if !any_unique {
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
            Some(port.to_owned())
        }
        None => {
            if has_multipath {
                return Err(PreflightFailure {
                    status: StatusCode::PRECONDITION_FAILED,
                    error: "preflight_failed",
                    detail: format!(
                        "机械手 {changer_serial} 存在多条控制路径，纳管时须通过 changer_target_port 指定唯一 FC 目标端口"
                    ),
                    blocking_reasons: vec![BlockingReason {
                        code: "changer_multipath_ambiguous".into(),
                        message: format!(
                            "机械手 {changer_serial} 存在多条控制路径，纳管时须通过 changer_target_port 指定唯一 FC 目标端口"
                        ),
                        device_serial: Some(changer_serial.to_owned()),
                    }],
                });
            }
            let effective = if candidate.changer_target_ports.len() == 1 {
                Some(candidate.changer_target_ports[0].clone())
            } else {
                None
            };
            let any_unique = candidate
                .nodes
                .iter()
                .filter(|n| n.changer_visible)
                .any(|n| {
                    matches!(
                        evaluate_changer_port_counts(
                            n.changer_paths.len(),
                            &n.fc_port_path_counts,
                            effective.as_deref(),
                        ),
                        ChangerPathBinding::Unique(_)
                    )
                });
            if !any_unique {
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
            effective
        }
    };

    Ok(ValidatedPreflight {
        changer_serial: candidate.changer_serial.clone(),
        changer_target_port: effective_port,
        drive_serials: candidate.drive_serials.clone(),
    })
}

fn validate_basic_request(
    operation: Uuid,
    req: &OnboardLibraryRequest,
) -> std::result::Result<Option<String>, String> {
    if req.version != 1 {
        return Err(format!(
            "不支持的纳管请求版本 {}（仅支持 version=1）",
            req.version
        ));
    }
    if operation.is_nil() {
        return Err("纳管 operation UUID 不能为 nil".into());
    }
    if req.namespace.is_nil() {
        return Err("纳管 namespace UUID 不能为 nil".into());
    }
    let serial = req.changer_serial.as_str();
    if serial.is_empty()
        || serial.len() > 64
        || !serial
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("changer_serial 必须仅含 1..64 个字母、数字、- 或 _".into());
    }
    if let Some(name) = req.name.as_deref() {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed != name
            || trimmed.len() > 128
            || trimmed.bytes().any(|b| b == 0 || b.is_ascii_control())
        {
            return Err("带库名称不能为空、含首尾空白、控制字符或超过 128 字节".into());
        }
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

fn parse_operation(raw: &str) -> std::result::Result<Uuid, Response> {
    let op = Uuid::parse_str(raw).map_err(|_| {
        reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_operation", "detail": "operation 必须是有效的 UUID"}),
        )
    })?;
    if op.is_nil() {
        return Err(reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_operation", "detail": "纳管 operation UUID 不能为 nil"}),
        ));
    }
    Ok(op)
}

async fn handle_onboard_status(
    State(state): State<Arc<OnboardState>>,
    Path(operation): Path<String>,
) -> Response {
    let op = match parse_operation(&operation) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
    match state.config.catalog.get_library_onboard(op).await {
        Ok(Some(record)) => reply(StatusCode::OK, json!(record)),
        Ok(None) => reply(
            StatusCode::NOT_FOUND,
            json!({"error": "onboard_not_found", "detail": "纳管操作记录不存在"}),
        ),
        Err(err) => catalog_error_response(err),
    }
}

fn request_matches_existing(
    req: &OnboardLibraryRequest,
    normalized_port: Option<&str>,
    existing: &LibraryOnboardRecord,
) -> bool {
    existing.changer_serial == req.changer_serial
        && existing.namespace == req.namespace
        && existing.name == req.name
        && existing.requested_changer_target_port.as_deref() == normalized_port
}

async fn handle_onboard_submit(
    State(state): State<Arc<OnboardState>>,
    Path(operation): Path<String>,
    request: Request,
) -> Response {
    let op = match parse_operation(&operation) {
        Ok(op) => op,
        Err(resp) => return resp,
    };
    let Ok(bytes) = axum::body::to_bytes(request.into_body(), MAX_ONBOARD_BODY_BYTES).await else {
        return reply(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid_request", "detail": "纳管请求体过长或读取失败"}),
        );
    };
    let req: OnboardLibraryRequest = match serde_json::from_slice(&bytes) {
        Ok(req) => req,
        Err(err) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_request", "detail": format!("纳管请求 JSON 无效：{err}")}),
            );
        }
    };
    let normalized_port = match validate_basic_request(op, &req) {
        Ok(port) => port,
        Err(detail) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid_request", "detail": detail}),
            );
        }
    };

    // 1. 先检查同一 operation 是否已有持久记录（幂等重放 / blocked 原地恢复）。
    match state.config.catalog.get_library_onboard(op).await {
        Ok(Some(existing)) => {
            if !request_matches_existing(&req, normalized_port.as_deref(), &existing) {
                return reply(
                    StatusCode::CONFLICT,
                    json!({
                        "error": "onboard_conflict",
                        "detail": "相同 operation UUID 的纳管参数与原请求不一致"
                    }),
                );
            }
            match existing.phase {
                LibraryOnboardPhase::Online => return onboard_receipt(&existing),
                LibraryOnboardPhase::Onboarding => {
                    let lib_cfg = LibraryConfig {
                        changer_serial: existing.changer_serial.clone(),
                        changer_target_port: existing.changer_target_port.clone(),
                        drive_serials: existing.drive_serials.clone(),
                    };
                    if let Err(err) = replicate_library_scope(&state.config, &lib_cfg).await {
                        warn!(
                            "物理带库 {} 纳管操作 {} 重放期间 Raft 范围复制失败：{err}",
                            existing.changer_serial, op
                        );
                    }
                    return onboard_receipt(&existing);
                }
                LibraryOnboardPhase::Blocked => {
                    let resumed = state
                        .config
                        .catalog
                        .admit_library_onboard(LibraryOnboardInput {
                            operation: op,
                            changer_serial: existing.changer_serial.clone(),
                            namespace: existing.namespace,
                            name: existing.name.clone(),
                            changer_target_port: existing.changer_target_port.clone(),
                            requested_changer_target_port: existing
                                .requested_changer_target_port
                                .clone(),
                            drive_serials: existing.drive_serials.clone(),
                        })
                        .await;
                    return finish_admission(&state.config, op, resumed).await;
                }
            }
        }
        Ok(None) => {}
        Err(err) => return catalog_error_response(err),
    }

    // 2. 拒绝正由其他 operation 纳管（onboarding/blocked）或已受管的 changer_serial（零 FDB 写入）。
    match state
        .config
        .catalog
        .get_library_onboard_by_serial(&req.changer_serial)
        .await
    {
        Ok(Some(other)) if other.phase != LibraryOnboardPhase::Online => {
            return reply(
                StatusCode::CONFLICT,
                json!({
                    "error": "library_already_onboarding",
                    "detail": format!(
                        "物理带库 {} 正由操作 {} 纳管中（阶段：{}）",
                        req.changer_serial,
                        other.operation,
                        other.phase.as_str()
                    )
                }),
            );
        }
        Ok(_) => {}
        Err(err) => return catalog_error_response(err),
    }
    match state
        .config
        .catalog
        .get_managed_library(&req.changer_serial)
        .await
    {
        Ok(Some(_)) => {
            return reply(
                StatusCode::CONFLICT,
                json!({
                    "error": "library_already_managed",
                    "detail": format!("物理带库 {} 已受管，禁止重复纳管", req.changer_serial)
                }),
            );
        }
        Ok(None) => {}
        Err(err) => return catalog_error_response(err),
    }

    // 3. 实时跨节点只读发现 + 严格前置校验（任何失败均返回 4xx 且零 FDB 写入）。
    let discovery = discover::collect_cluster_discovery(
        &state.config.discover,
        &state.config.discover.local_scans,
    )
    .await;
    let preflight =
        match validate_preflight(&discovery, &req.changer_serial, normalized_port.as_deref()) {
            Ok(valid) => valid,
            Err(failure) => {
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

    // 4. FDB 原子意图落盘 + 初始化驱动器级 HA 路由与原生逻辑带库支持。
    let outcome = state
        .config
        .catalog
        .admit_library_onboard(LibraryOnboardInput {
            operation: op,
            changer_serial: preflight.changer_serial,
            namespace: req.namespace,
            name: req.name,
            changer_target_port: preflight.changer_target_port,
            requested_changer_target_port: normalized_port,
            drive_serials: preflight.drive_serials,
        })
        .await;
    finish_admission(&state.config, op, outcome).await
}

async fn finish_admission(
    config: &OnboardConfig,
    op: Uuid,
    outcome: std::result::Result<LibraryOnboardOutcome, CatalogError>,
) -> Response {
    match outcome {
        Ok(LibraryOnboardOutcome::Conflict(detail)) => reply(
            StatusCode::CONFLICT,
            json!({"error": "onboard_conflict", "detail": detail}),
        ),
        Ok(LibraryOnboardOutcome::Existing { record, .. }) => onboard_receipt(&record),
        Ok(
            LibraryOnboardOutcome::Admitted {
                library, record, ..
            }
            | LibraryOnboardOutcome::Resumed {
                library, record, ..
            },
        ) => {
            let lib_cfg = library.to_library_config();
            if let Err(reason) = replicate_library_scope(config, &lib_cfg).await {
                let structured = format!("raft_replicate_failed: {reason}");
                warn!(
                    "物理带库 {} 纳管操作 {} Raft 复制失败，转入 blocked：{structured}",
                    library.changer_serial, op
                );
                return match config
                    .catalog
                    .mark_library_onboard_blocked(op, &structured)
                    .await
                {
                    Ok(blocked) => onboard_receipt(&blocked),
                    Err(err) => catalog_error_response(err),
                };
            }
            onboard_receipt(&record)
        }
        Err(err) => catalog_error_response(err),
    }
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
    let endpoint_owned = endpoint.to_owned();
    let fut = async move {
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
            .uri(INTERNAL_REPLICATE_PATH)
            .header(axum::http::header::HOST, &endpoint_owned)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))
            .map_err(|e| LocalProposeError::Failed(format!("构造转发请求失败：{e}")))?;
        let resp = sender.send_request(req).await.map_err(|e| {
            LocalProposeError::Failed(format!("向 {endpoint_owned} 转发复制请求失败：{e}"))
        })?;
        let status = resp.status();
        let bytes = Limited::new(resp.into_body(), MAX_ONBOARD_BODY_BYTES)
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
            return Ok(());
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

    for attempt in 0..MAX_REPLICATE_ATTEMPTS {
        let res = match target_leader {
            None => {
                propose_local_register_library(&config.node_tx, library, config.replicate_timeout)
                    .await
            }
            Some(id) if id == config.discover.local_node_id => {
                propose_local_register_library(&config.node_tx, library, config.replicate_timeout)
                    .await
            }
            Some(id) => {
                if let Some(addr) = config.discover.peers.get(&id) {
                    forward_replicate_to_peer(addr, library, config.replicate_timeout).await
                } else {
                    Err(LocalProposeError::Failed(format!(
                        "未知的 Raft Leader 节点 ID {id}"
                    )))
                }
            }
        };

        match res {
            Ok(()) => return Ok(()),
            Err(LocalProposeError::NotLeader(0)) => {
                last_error = "集群当前无 Raft Leader，无法复制新带库配置".into();
                target_leader = None;
                if attempt + 1 < MAX_REPLICATE_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
            Err(LocalProposeError::NotLeader(leader)) => {
                last_error = format!("重定向至 Raft Leader 节点 {leader}");
                target_leader = Some(leader);
                if attempt + 1 < MAX_REPLICATE_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            Err(LocalProposeError::Failed(msg)) => {
                last_error = msg;
                if attempt + 1 < MAX_REPLICATE_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
        }
    }

    Err(last_error)
}

/// 动态物理带库挂载器配置（每节点一份，驱动在线热拉起执行器、设备锁与路由注册）。
pub struct LibraryAttachConfig {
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

/// 启动后台动态物理带库挂载线程：接收来自共享 Raft 的 `LibraryConfig` 事件，
/// 从 FDB 核对权威路由后获取设备锁、拉起驱动器与机械手执行器、附加到 Raft 并注册到动态路由表。
pub fn spawn_library_attacher(
    config: LibraryAttachConfig,
) -> std::io::Result<(Sender<LibraryConfig>, thread::JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel::<LibraryConfig>();
    let handle = thread::Builder::new()
        .name(format!("ltfsd-attach-n{}", config.node_id))
        .spawn(move || run_library_attacher(config, rx))?;
    Ok((tx, handle))
}

fn run_library_attacher(config: LibraryAttachConfig, rx: Receiver<LibraryConfig>) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!("动态带库挂载线程无法创建 Tokio 运行时：{err}");
            return;
        }
    };
    let mut held_locks: Vec<Box<dyn Any + Send>> = Vec::new();
    while let Ok(lib) = rx.recv() {
        let serial = lib.changer_serial.clone();
        if config.registry.contains_route(&serial) {
            continue;
        }
        match attach_single_library(&rt, &config, &lib) {
            Ok(locks) => {
                held_locks.extend(locks);
                info!(
                    "节点 {} 已动态挂载并注册物理带库 {}（驱动器 {} 台）",
                    config.node_id,
                    serial,
                    lib.drive_serials.len()
                );
            }
            Err(reason) => {
                warn!(
                    "节点 {} 动态挂载物理带库 {} 失败：{reason}",
                    config.node_id, serial
                );
                if let Err(fdb_err) = rt.block_on(
                    config
                        .catalog
                        .mark_library_onboard_blocked_by_serial(&serial, &reason),
                ) {
                    warn!(
                        "节点 {} 写入带库 {} blocked 状态失败：{fdb_err}",
                        config.node_id, serial
                    );
                }
            }
        }
    }
    drop(held_locks);
}

fn attach_single_library(
    rt: &tokio::runtime::Runtime,
    config: &LibraryAttachConfig,
    lib: &LibraryConfig,
) -> std::result::Result<Vec<Box<dyn Any + Send>>, String> {
    let serial = &lib.changer_serial;
    let Some((managed, route)) = rt
        .block_on(config.catalog.get_active_managed_library(serial))
        .map_err(|e| format!("catalog_unavailable: {e}"))?
    else {
        return Err(format!(
            "catalog_mismatch: FDB 权威清单中不存在物理带库 {serial}"
        ));
    };
    let authoritative = managed.to_library_config();
    if authoritative != *lib {
        return Err(format!(
            "catalog_mismatch: Raft 复制的带库 {serial} 设备范围与 FDB 权威记录不一致"
        ));
    }

    let locks =
        (config.lock_devices)(&authoritative).map_err(|e| format!("device_lock_failed: {e}"))?;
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

    for drive_serial in &authoritative.drive_serials {
        let factory = Arc::clone(&config.provider_factory);
        let spec = DynamicDeviceSpec::drive(drive_serial.clone());
        let files = FileService::with_options(
            dir.join(format!("fdb-drive-{drive_serial}")),
            config.policy,
            None,
        )
        .map_err(|e| format!("actor_attach_failed: {e}"))?;
        let (runtime, handle) = drive::spawn_drive_actor(
            owner.clone(),
            drive_serial.clone(),
            config.node_id,
            files,
            config.node_tx.clone(),
            config.writable,
            move || factory.open_scoped(&spec),
        )
        .map_err(|e| format!("actor_attach_failed: {e}"))?;
        runtimes.push(runtime);
        drive_handles.push(handle);
    }

    if config.writable {
        drive::spawn_local_reclaim(owner.clone(), config.node_id, drive_handles.clone())
            .map_err(|e| format!("actor_attach_failed: {e}"))?;
    }

    let factory = Arc::clone(&config.provider_factory);
    let changer_spec =
        DynamicDeviceSpec::changer(serial.clone(), authoritative.changer_target_port.clone());
    let changer_rt = changer::spawn_changer_actor(
        owner,
        authoritative.drive_serials.clone(),
        config.node_id,
        config.node_tx.clone(),
        config.writable,
        move || factory.open_scoped(&changer_spec),
    )
    .map_err(|e| format!("actor_attach_failed: {e}"))?;
    let changer_status = changer_rt.status.clone();
    runtimes.push(changer_rt);

    let (reply_tx, reply_rx) = mpsc::channel();
    config
        .node_tx
        .send(NodeInput::AttachRuntimes {
            library: authoritative.clone(),
            runtimes,
            reply: reply_tx,
        })
        .map_err(|_| "actor_attach_failed: 本机 Raft 循环已停止".to_owned())?;
    reply_rx
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "actor_attach_failed: 等待 Raft 附加动态带库超时".to_owned())?
        .map_err(|e| format!("actor_attach_failed: {e}"))?;

    config.registry.register_library(
        authoritative,
        route,
        Some(changer_status),
        drive_handles,
        true,
    );
    config.registry.set_library_name(serial, managed.name);
    Ok(locks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::http::discover::{
        CandidateDevicePr, CandidateLibrary, CandidateNodeVisibility,
    };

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
                multipath_ambiguous: false,
                visible_drives: vec!["DRV-01".into(), "DRV-02".into()],
                missing_drives: Vec::new(),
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
            node_errors: Vec::new(),
            scanned_nodes: vec![1],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn preflight_accepts_healthy_non_fc_candidate() {
        let valid = validate_preflight(&wrap(base_candidate()), "CH-01", None).unwrap();
        assert_eq!(valid.changer_serial, "CH-01");
        assert_eq!(valid.changer_target_port, None);
        assert_eq!(valid.drive_serials, vec!["DRV-01", "DRV-02"]);
    }

    #[test]
    fn preflight_rejects_missing_changer_with_412() {
        let empty = ClusterDiscoveryResponse {
            candidates: Vec::new(),
            node_errors: Vec::new(),
            scanned_nodes: vec![1],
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
    fn preflight_requires_fc_target_port_for_multipath_and_accepts_disambiguated_port() {
        let mut cand = base_candidate();
        cand.eligible = false;
        cand.changer_target_ports = vec!["0x500507630f001111".into(), "0x500507630f002222".into()];
        cand.nodes[0].changer_paths = vec!["/dev/sg1".into(), "/dev/sg2".into()];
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

        // Without changer_target_port -> 412
        let err = validate_preflight(&wrap(cand.clone()), "CH-01", None).unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(err.blocking_reasons[0].code, "changer_multipath_ambiguous");

        // With unknown changer_target_port -> 412
        let err = validate_preflight(&wrap(cand.clone()), "CH-01", Some("0x500507630f009999"))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(
            err.blocking_reasons[0].code,
            "changer_target_port_not_found"
        );

        // With valid changer_target_port -> passes!
        let valid = validate_preflight(&wrap(cand), "CH-01", Some("0x500507630f001111")).unwrap();
        assert_eq!(
            valid.changer_target_port.as_deref(),
            Some("0x500507630f001111")
        );
    }

    #[test]
    fn preflight_auto_selects_single_fc_port_when_unambiguous() {
        let mut cand = base_candidate();
        cand.changer_target_ports = vec!["0x500507630f001111".into()];
        cand.nodes[0].changer_target_ports = cand.changer_target_ports.clone();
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
    fn basic_request_validation_rejects_nil_uuids_and_bad_serials() {
        let good_op = Uuid::new_v4();
        let good_ns = Uuid::new_v4();
        let req = OnboardLibraryRequest {
            version: 1,
            changer_serial: "CH-01".into(),
            namespace: good_ns,
            name: Some("lab".into()),
            changer_target_port: Some("500507630F001111".into()),
        };
        assert_eq!(
            validate_basic_request(good_op, &req).unwrap().as_deref(),
            Some("0x500507630f001111")
        );
        assert!(validate_basic_request(Uuid::nil(), &req).is_err());

        let mut bad_version = req.clone();
        bad_version.version = 2;
        assert!(validate_basic_request(good_op, &bad_version).is_err());

        let mut nil_ns = req.clone();
        nil_ns.namespace = Uuid::nil();
        assert!(validate_basic_request(good_op, &nil_ns).is_err());

        let mut bad_serial = req.clone();
        bad_serial.changer_serial = "bad/serial".into();
        assert!(validate_basic_request(good_op, &bad_serial).is_err());

        let mut bad_port = req;
        bad_port.changer_target_port = Some("not-a-wwpn".into());
        assert!(validate_basic_request(good_op, &bad_port).is_err());
    }

    #[test]
    fn request_matches_existing_enforces_strict_changer_target_port_replay() {
        let op = Uuid::new_v4();
        let ns = Uuid::new_v4();
        let base_req = OnboardLibraryRequest {
            version: 1,
            changer_serial: "CH-01".into(),
            namespace: ns,
            name: Some("lab".into()),
            changer_target_port: Some("0x500507630f001111".into()),
        };
        let with_requested_port = LibraryOnboardRecord {
            operation: op,
            changer_serial: "CH-01".into(),
            namespace: ns,
            name: Some("lab".into()),
            changer_target_port: Some("0x500507630f001111".into()),
            requested_changer_target_port: Some("0x500507630f001111".into()),
            drive_serials: vec!["DRV-01".into()],
            phase: LibraryOnboardPhase::Online,
            reason: None,
            updated_at_millis: 1,
        };
        // Exact replay matches
        assert!(request_matches_existing(
            &base_req,
            Some("0x500507630f001111"),
            &with_requested_port
        ));
        // Omitting originally specified changer_target_port is rejected
        let mut omitted_port_req = base_req.clone();
        omitted_port_req.changer_target_port = None;
        assert!(!request_matches_existing(
            &omitted_port_req,
            None,
            &with_requested_port
        ));

        // When original request omitted changer_target_port (auto-selected single FC port),
        // replay omitting it matches, while replay adding a port is rejected.
        let mut auto_selected = with_requested_port;
        auto_selected.requested_changer_target_port = None;
        assert!(request_matches_existing(
            &omitted_port_req,
            None,
            &auto_selected
        ));
        assert!(!request_matches_existing(
            &base_req,
            Some("0x500507630f001111"),
            &auto_selected
        ));
    }

    #[test]
    fn onboard_receipt_returns_200_only_for_online_and_202_for_onboarding_and_blocked() {
        let mut rec = LibraryOnboardRecord {
            operation: Uuid::new_v4(),
            changer_serial: "CH-01".into(),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            drive_serials: vec!["DRV-01".into()],
            phase: LibraryOnboardPhase::Onboarding,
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
}
