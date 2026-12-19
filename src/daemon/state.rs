//! 经 Raft 复制的控制状态。这里只有"谁是当前执行者、轮次多少、是否已确认隔离"。
//! 所有节点按相同顺序应用相同条目，得到相同结论；应用过程不做任何设备 I/O。

use crate::ltfs::index_projection::VolumePathRecord;
use serde_json::{Value, json};
use std::net::Ipv4Addr;

/// 写入 Raft 日志的命令。用 JSON 编码，便于排查和以后扩展。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// 停止新的目录变更和设备接管；当前 owner 可完成在途报告后退出。
    CatalogQuiesce,
    /// 只有原暂停轮次仍有效时才能恢复旧目录写入；冻结后不允许恢复。
    CatalogResume {
        quiesce_index: u64,
    },
    /// 当前 owner 已退出且任务已结束后，永久封住旧目录权威；
    /// 设备接任控制仍可推进，供 FDB owner 使用。
    CatalogFreeze {
        quiesce_index: u64,
    },
    /// 集群管理请求；配置及持久任务均由状态机决定。
    Manage {
        request: Value,
    },
    /// 当前 owner 对已装载磁带的容量观测；经实例/轮次/序号绑定的执行报告复制。
    ObserveTape {
        barcode: String,
        observation: Value,
    },
    /// 当前 owner 的管理任务报告；必须绑定执行轮次。
    ManagementReport {
        task: u64,
        round: u64,
        phase: String,
        result: Value,
    },
    /// 文件任务的受理和终态，经当前设备 owner 报告并由目录副本持久保存。
    FileTask {
        task: u64,
        round: u64,
        pool: String,
        path: String,
        status: String,
        generation: Option<u64>,
        reason: String,
    },
    /// 在线纳管后经共享 Raft 复制新物理带库设备范围，驱动全集群在线节点动态挂载执行器与路由。
    RegisterLibrary {
        changer_serial: String,
        changer_target_port: Option<String>,
        drive_serials: Vec<String>,
    },
    /// 复制作业已验证的 FC 控制绑定，并隔离旧轮次。
    OnboardFcBinding {
        changer_serial: String,
        changer_target_port: String,
        drive_serials: Vec<String>,
        revision: u64,
    },
    /// 仅预约 VIP；只有当前设备 owner 可申请，地址发布还须本地服务许可。
    VipAcquire {
        address: Ipv4Addr,
        node: u64,
        round: u64,
        expected_token: u64,
    },
    /// 本机网络线程已删除地址并回读为空；不能由超时或 owner 变更代替。
    VipRelease {
        address: Ipv4Addr,
        node: u64,
        round: u64,
        token: u64,
    },
    /// 执行报告也经过共识，且仅能改变同一实例的当前轮次。
    ExecutorReport {
        node: u64,
        instance: u64,
        round: u64,
        sequence: u64,
        command: Box<Command>,
    },
    ExecutorReady {
        node: u64,
        round: u64,
    },
    /// 节点实例的能力观测；不改变 Raft 成员，也不授予设备访问权。
    Candidate {
        node: u64,
        instance: u64,
        sequence: u64,
        group: String,
        drives: usize,
        eligible: bool,
    },
    /// 控制 Leader 为指定实例申请接管；前态不匹配的迟到请求不生效。
    AssignExecutor {
        node: u64,
        instance: u64,
        term: u64,
        expected_round: Option<u64>,
        group: String,
    },
    /// 健康迁移只能消费当前实例已提交的空闲证明；与开始设备任务同序仲裁。
    RebalanceExecutor {
        node: u64,
        instance: u64,
        term: u64,
        expected_round: u64,
        expected_instance: u64,
        idle_sequence: u64,
        group: String,
    },
    /// 仅由当前实例的 ExecutorReport 携带，直接提交不改变状态。
    DeviceActivity {
        sequence: u64,
        busy: bool,
    },
    /// 新 Leader 声明接管。它被提交时的日志索引就是该执行者的轮次。
    Takeover {
        node: u64,
        term: u64,
    },
    /// 执行者报告：本轮已对全部设备完成隔离并回读确认。
    Fenced {
        node: u64,
        round: u64,
    },
    /// 执行者放弃本轮（隔离失败、失去预留、计划移交）。
    Abandoned {
        node: u64,
        round: u64,
        reason: String,
    },
    /// 新建磁带池。UUID 是身份，名称只是标签（LTFS 2.5.1 F.4）。
    PoolCreate {
        uuid: String,
        name: String,
        file_limit: u64,
    },
    /// 把一盘带（按条码）归入某个池。
    TapeAssign {
        barcode: String,
        pool: String,
    },
    /// 解除归属。
    TapeUnassign {
        barcode: String,
    },
    /// 磁带的追加资格或健康发生变化（执行者在写满、到文件数上限、池标记不符等时上报）。
    TapeState {
        barcode: String,
        state: String,
    },
    /// 开始回收一盘带：把它上面还活着的文件搬到同池的其他带上，然后重新格式化它。
    /// 只改状态；真正的搬迁由执行者做，中途换届也能从状态里接着干。
    TapeReclaim {
        barcode: String,
    },
    /// 回收完成：源带已重新格式化。这是唯一允许摘要代数回退的地方（带真的被重写了）。
    TapeReclaimed {
        barcode: String,
        volume_uuid: String,
    },
    /// 一次卷提交的目录记录的一片。先进暂存，等同一批的 `TapeCommitted` 到达才可见。
    CatalogPart {
        barcode: String,
        generation: u64,
        part: u32,
        files: Vec<VolumePathRecord>,
    },
    /// 一次卷提交的摘要。应用它时，若 `parts` 片齐全，该批目录记录原子地并入目录。
    /// `full` 为真表示这批是该带的完整列表（接管时对账用），并入前先清掉该带的旧记录。
    TapeCommitted {
        barcode: String,
        volume_uuid: String,
        generation: u64,
        files: u64,
        bytes_used: u64,
        /// 带上实际写掉的字节；读不到容量时为 0
        bytes_written: u64,
        parts: u32,
        full: bool,
    },
}

/// 目录条目单片的大小上限（字节，按 JSON 编码后估算）。
pub const CATALOG_PART_BYTES: usize = 1 << 20;

/// 把一批文件记录切成若干片，每片编码后不超过约 1 MiB。
pub fn split_catalog(files: &[VolumePathRecord]) -> Vec<Vec<VolumePathRecord>> {
    let mut out = vec![Vec::new()];
    let mut size = 0usize;
    for f in files {
        let cost = f.path.len() + f.sha256.len() + f.metadata.to_string().len() + 72;
        if size + cost > CATALOG_PART_BYTES && !out.last().is_some_and(Vec::is_empty) {
            out.push(Vec::new());
            size = 0;
        }
        size += cost;
        out.last_mut().expect("非空").push(f.clone());
    }
    out
}

impl Command {
    pub fn encode(&self) -> Vec<u8> {
        let v = match self {
            Command::CatalogQuiesce => json!({"op":"catalog_quiesce"}),
            Command::CatalogResume { quiesce_index } => {
                json!({"op":"catalog_resume","quiesce_index":quiesce_index})
            }
            Command::CatalogFreeze { quiesce_index } => {
                json!({"op":"catalog_freeze","quiesce_index":quiesce_index})
            }
            Command::Manage { request } => json!({"op":"manage","request":request}),
            Command::ObserveTape {
                barcode,
                observation,
            } => json!({"op":"observe_tape","barcode":barcode,"observation":observation}),
            Command::ManagementReport {
                task,
                round,
                phase,
                result,
            } => {
                json!({"op":"management_report","task":task,"round":round,"phase":phase,"result":result})
            }
            Command::FileTask {
                task,
                round,
                pool,
                path,
                status,
                generation,
                reason,
            } => {
                json!({"op":"file_task","task":task,"round":round,"pool":pool,"path":path,"status":status,"generation":generation,"reason":reason})
            }
            Command::RegisterLibrary {
                changer_serial,
                changer_target_port,
                drive_serials,
            } => {
                json!({
                    "op": "register_library",
                    "changer_serial": changer_serial,
                    "changer_target_port": changer_target_port,
                    "drive_serials": drive_serials,
                })
            }
            Command::OnboardFcBinding {
                changer_serial,
                changer_target_port,
                drive_serials,
                revision,
            } => json!({
                "op": "onboard_fc_binding",
                "changer_serial": changer_serial,
                "changer_target_port": changer_target_port,
                "drive_serials": drive_serials,
                "revision": revision,
            }),
            Command::VipAcquire {
                address,
                node,
                round,
                expected_token,
            } => {
                json!({"op":"vip_acquire","address":address.to_string(),"node":node,"round":round,"expected_token":expected_token})
            }
            Command::VipRelease {
                address,
                node,
                round,
                token,
            } => {
                json!({"op":"vip_release","address":address.to_string(),"node":node,"round":round,"token":token})
            }
            Command::ExecutorReport {
                node,
                instance,
                round,
                sequence,
                command,
            } => {
                json!({"op":"executor_report","node":node,"instance":instance,"round":round,"sequence":sequence,"command":serde_json::from_slice::<Value>(&command.encode()).expect("控制命令 JSON")})
            }
            Command::ExecutorReady { node, round } => {
                json!({"op":"executor_ready","node":node,"round":round})
            }
            Command::Candidate {
                node,
                instance,
                sequence,
                group,
                drives,
                eligible,
            } => {
                json!({"op":"candidate", "node":node, "instance":instance, "sequence":sequence, "group":group, "drives":drives, "eligible":eligible})
            }
            Command::AssignExecutor {
                node,
                instance,
                term,
                expected_round,
                group,
            } => {
                json!({"op":"assign_executor", "node":node, "instance":instance, "term":term, "expected_round":expected_round, "group":group})
            }
            Command::RebalanceExecutor {
                node,
                instance,
                term,
                expected_round,
                expected_instance,
                idle_sequence,
                group,
            } => {
                json!({"op":"rebalance_executor","node":node,"instance":instance,"term":term,"expected_round":expected_round,"expected_instance":expected_instance,"idle_sequence":idle_sequence,"group":group})
            }
            Command::DeviceActivity { sequence, busy } => {
                json!({"op":"device_activity","sequence":sequence,"busy":busy})
            }
            Command::Takeover { node, term } => {
                json!({"op": "takeover", "node": node, "term": term})
            }
            Command::Fenced { node, round } => {
                json!({"op": "fenced", "node": node, "round": round})
            }
            Command::Abandoned {
                node,
                round,
                reason,
            } => {
                json!({"op": "abandoned", "node": node, "round": round, "reason": reason})
            }
            Command::PoolCreate {
                uuid,
                name,
                file_limit,
            } => {
                json!({"op": "pool_create", "uuid": uuid, "name": name, "file_limit": file_limit})
            }
            Command::TapeAssign { barcode, pool } => {
                json!({"op": "tape_assign", "barcode": barcode, "pool": pool})
            }
            Command::TapeUnassign { barcode } => json!({"op": "tape_unassign", "barcode": barcode}),
            Command::TapeState { barcode, state } => {
                json!({"op": "tape_state", "barcode": barcode, "state": state})
            }
            Command::TapeReclaim { barcode } => json!({"op": "tape_reclaim", "barcode": barcode}),
            Command::TapeReclaimed {
                barcode,
                volume_uuid,
            } => {
                json!({"op": "tape_reclaimed", "barcode": barcode, "volume_uuid": volume_uuid})
            }
            Command::CatalogPart {
                barcode,
                generation,
                part,
                files,
            } => json!({
                "op": "catalog_part", "barcode": barcode, "generation": generation, "part": part,
                "files": files.iter().map(|f| json!([f.path, f.length, f.sha256, f.version.0, f.version.1, f.deleted, f.metadata])).collect::<Vec<_>>(),
            }),
            Command::TapeCommitted {
                barcode,
                volume_uuid,
                generation,
                files,
                bytes_used,
                bytes_written,
                parts,
                full,
            } => json!({
                "op": "tape_committed", "barcode": barcode, "volume_uuid": volume_uuid, "generation": generation,
                "files": files, "bytes_used": bytes_used, "bytes_written": bytes_written, "parts": parts, "full": full,
            }),
        };
        v.to_string().into_bytes()
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let v: Value = serde_json::from_slice(data).ok()?;
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        match v.get("op")?.as_str()? {
            "catalog_quiesce" => return Some(Command::CatalogQuiesce),
            "catalog_resume" => {
                return Some(Command::CatalogResume {
                    quiesce_index: v.get("quiesce_index")?.as_u64()?,
                });
            }
            "catalog_freeze" => {
                return Some(Command::CatalogFreeze {
                    quiesce_index: v.get("quiesce_index")?.as_u64()?,
                });
            }
            "observe_tape" => {
                return Some(Command::ObserveTape {
                    barcode: text("barcode")?,
                    observation: v.get("observation")?.clone(),
                });
            }
            "manage" => {
                return Some(Command::Manage {
                    request: v.get("request")?.clone(),
                });
            }
            "management_report" => {
                return Some(Command::ManagementReport {
                    task: v.get("task")?.as_u64()?,
                    round: v.get("round")?.as_u64()?,
                    phase: text("phase")?,
                    result: v.get("result")?.clone(),
                });
            }
            "file_task" => {
                return Some(Command::FileTask {
                    task: v.get("task")?.as_u64()?,
                    round: v.get("round")?.as_u64()?,
                    pool: text("pool")?,
                    path: text("path")?,
                    status: text("status")?,
                    generation: v.get("generation").and_then(Value::as_u64),
                    reason: text("reason")?,
                });
            }
            "onboard_fc_binding" => {
                return Some(Command::OnboardFcBinding {
                    changer_serial: text("changer_serial")?,
                    changer_target_port: text("changer_target_port")?,
                    drive_serials: v
                        .get("drive_serials")?
                        .as_array()?
                        .iter()
                        .map(|item| item.as_str().map(str::to_owned))
                        .collect::<Option<Vec<_>>>()?,
                    revision: v.get("revision")?.as_u64()?,
                });
            }
            "register_library" => {
                let changer_serial = text("changer_serial")?;
                let changer_target_port = match v.get("changer_target_port") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.clone()),
                    Some(_) => return None,
                };
                let drive_serials = v
                    .get("drive_serials")?
                    .as_array()?
                    .iter()
                    .map(|item| item.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()?;
                return Some(Command::RegisterLibrary {
                    changer_serial,
                    changer_target_port,
                    drive_serials,
                });
            }
            "vip_acquire" => {
                return Some(Command::VipAcquire {
                    address: text("address")?.parse().ok()?,
                    node: v.get("node")?.as_u64()?,
                    round: v.get("round")?.as_u64()?,
                    expected_token: v.get("expected_token")?.as_u64()?,
                });
            }
            "vip_release" => {
                return Some(Command::VipRelease {
                    address: text("address")?.parse().ok()?,
                    node: v.get("node")?.as_u64()?,
                    round: v.get("round")?.as_u64()?,
                    token: v.get("token")?.as_u64()?,
                });
            }
            "executor_report" => {
                let inner = v.get("command")?;
                // 不递归接收任意嵌套，避免网络输入耗尽栈；报告不能伪装成管理命令。
                if !matches!(
                    inner.get("op")?.as_str()?,
                    "device_activity"
                        | "fenced"
                        | "abandoned"
                        | "executor_ready"
                        | "tape_state"
                        | "catalog_part"
                        | "tape_committed"
                        | "tape_reclaimed"
                        | "management_report"
                        | "file_task"
                        | "observe_tape"
                ) {
                    return None;
                }
                return Some(Command::ExecutorReport {
                    node: v.get("node")?.as_u64()?,
                    instance: v.get("instance")?.as_u64()?,
                    round: v.get("round")?.as_u64()?,
                    sequence: v.get("sequence")?.as_u64()?,
                    command: Box::new(Self::decode(inner.to_string().as_bytes())?),
                });
            }
            "executor_ready" => {
                return Some(Command::ExecutorReady {
                    node: v.get("node")?.as_u64()?,
                    round: v.get("round")?.as_u64()?,
                });
            }
            "candidate" => {
                return Some(Command::Candidate {
                    node: v.get("node")?.as_u64()?,
                    instance: v.get("instance")?.as_u64()?,
                    sequence: v.get("sequence")?.as_u64()?,
                    group: text("group")?,
                    drives: usize::try_from(v.get("drives")?.as_u64()?).ok()?,
                    eligible: v.get("eligible")?.as_bool()?,
                });
            }
            "device_activity" => {
                return Some(Command::DeviceActivity {
                    sequence: v.get("sequence")?.as_u64()?,
                    busy: v.get("busy")?.as_bool()?,
                });
            }
            "rebalance_executor" => {
                return Some(Command::RebalanceExecutor {
                    node: v.get("node")?.as_u64()?,
                    instance: v.get("instance")?.as_u64()?,
                    term: v.get("term")?.as_u64()?,
                    expected_round: v.get("expected_round")?.as_u64()?,
                    expected_instance: v.get("expected_instance")?.as_u64()?,
                    idle_sequence: v.get("idle_sequence")?.as_u64()?,
                    group: text("group")?,
                });
            }
            "assign_executor" => {
                return Some(Command::AssignExecutor {
                    node: v.get("node")?.as_u64()?,
                    instance: v.get("instance")?.as_u64()?,
                    term: v.get("term")?.as_u64()?,
                    expected_round: match v.get("expected_round")? {
                        Value::Null => None,
                        n => Some(n.as_u64()?),
                    },
                    group: text("group")?,
                });
            }
            "pool_create" => {
                return Some(Command::PoolCreate {
                    uuid: text("uuid")?,
                    name: text("name")?,
                    file_limit: v.get("file_limit")?.as_u64()?,
                });
            }
            "tape_assign" => {
                return Some(Command::TapeAssign {
                    barcode: text("barcode")?,
                    pool: text("pool")?,
                });
            }
            "tape_unassign" => {
                return Some(Command::TapeUnassign {
                    barcode: text("barcode")?,
                });
            }
            "tape_state" => {
                return Some(Command::TapeState {
                    barcode: text("barcode")?,
                    state: text("state")?,
                });
            }
            "tape_reclaim" => {
                return Some(Command::TapeReclaim {
                    barcode: text("barcode")?,
                });
            }
            "tape_reclaimed" => {
                return Some(Command::TapeReclaimed {
                    barcode: text("barcode")?,
                    volume_uuid: text("volume_uuid")?,
                });
            }
            "catalog_part" => {
                let files = v
                    .get("files")?
                    .as_array()?
                    .iter()
                    .map(|f| {
                        Some(VolumePathRecord {
                            path: f.get(0)?.as_str()?.to_string(),
                            length: f.get(1)?.as_u64()?,
                            sha256: f.get(2)?.as_str()?.to_string(),
                            version: (
                                f.get(3).and_then(Value::as_u64).unwrap_or(0),
                                f.get(4).and_then(Value::as_u64).unwrap_or(0),
                            ),
                            // 旧日志里的条目没有这一项：都是文件
                            deleted: f.get(5).and_then(Value::as_bool).unwrap_or(false),
                            metadata: f.get(6).cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?;
                return Some(Command::CatalogPart {
                    barcode: text("barcode")?,
                    generation: v.get("generation")?.as_u64()?,
                    part: v.get("part")?.as_u64()? as u32,
                    files,
                });
            }
            "tape_committed" => {
                return Some(Command::TapeCommitted {
                    barcode: text("barcode")?,
                    volume_uuid: text("volume_uuid")?,
                    generation: v.get("generation")?.as_u64()?,
                    files: v.get("files")?.as_u64()?,
                    bytes_used: v.get("bytes_used")?.as_u64()?,
                    bytes_written: v.get("bytes_written").and_then(Value::as_u64).unwrap_or(0),
                    parts: v.get("parts")?.as_u64()? as u32,
                    full: v.get("full")?.as_bool()?,
                });
            }
            _ => {}
        }
        let node = v.get("node")?.as_u64()?;
        match v.get("op")?.as_str()? {
            "takeover" => Some(Command::Takeover {
                node,
                term: v.get("term")?.as_u64()?,
            }),
            "fenced" => Some(Command::Fenced {
                node,
                round: v.get("round")?.as_u64()?,
            }),
            "abandoned" => Some(Command::Abandoned {
                node,
                round: v.get("round")?.as_u64()?,
                reason: v.get("reason")?.as_str()?.to_string(),
            }),
            _ => None,
        }
    }
}

/// 快照里的内容：整份控制状态，加上"目录库到哪里去拉"。
///
/// 目录库（文件记录）可以到几百 MB，塞不进 Raft 消息，所以快照里只放一个指针：
/// 生成这份快照的节点编号，以及它的目录库快照覆盖到的日志索引。接收方经节点间通道
/// 另行拉取那个文件（`net::DirectoryFetch`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ControlSnapshot {
    pub control: ControlState,
    /// 生成这份快照的节点：目录库要从它那里拉
    pub source: u64,
    /// 它的目录库快照覆盖到哪个日志索引；0 表示该节点没有目录库
    pub directory_index: u64,
}

impl ControlSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let c = &self.control;
        json!({
            "management": c.management,
            "source": self.source,
            "directory_index": self.directory_index,
            "applied_index": c.applied_index,
            "executor": c.executor.as_ref().map(|e| json!([e.node, e.term, e.round, e.fenced])),
            "executor_instance": c.executor_instance,
            "executor_report_sequence": c.executor_report_sequence,
            "executor_ready": c.executor_ready,
            "device_activity": c.device_activity.as_ref().map(|a| json!({"node":a.node,"instance":a.instance,"round":a.round,"sequence":a.sequence,"busy":a.busy})),
            "catalog_quiesce_index": c.catalog_quiesce_index,
            "catalog_frozen_index": c.catalog_frozen_index,
            "vips": c.vips.iter().map(|(a,r)| json!([a.to_string(),r.token,r.holder.as_ref().map(|h|json!([h.node,h.round]))])).collect::<Vec<_>>(),
            "candidates": c.candidates.iter().map(|(n,c)| json!([n,c.instance,c.sequence,c.group,c.drives,c.eligible])).collect::<Vec<_>>(),
            "history": c.history.iter().map(|(r, n)| json!([r, n])).collect::<Vec<_>>(),
            "pools": c.pools.iter().map(|(u, p)| json!([u, p.name, p.file_limit])).collect::<Vec<_>>(),
            "tapes": c.tapes.iter().map(|(b, u)| json!([b, u])).collect::<Vec<_>>(),
            "tape_state": c.tape_state.iter().map(|(b, s)| json!([b, s])).collect::<Vec<_>>(),
            "tape_summary": c
                .tape_summary
                .iter()
                .map(|(b, s)| json!([b, s.volume_uuid, s.generation, s.files, s.bytes_used, s.bytes_written]))
                .collect::<Vec<_>>(),
        })
        .to_string()
        .into_bytes()
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let v: Value = serde_json::from_slice(data).ok()?;
        let rows = |k: &str| -> Option<&Vec<Value>> { v.get(k)?.as_array() };
        let s = |x: Option<&Value>| -> Option<String> { Some(x?.as_str()?.to_string()) };
        let n = |x: Option<&Value>| -> Option<u64> { x?.as_u64() };
        let optional_index = |key: &str| -> Option<Option<u64>> {
            match v.get(key) {
                None | Some(Value::Null) => Some(None),
                Some(value) => value.as_u64().map(Some),
            }
        };
        let mut c = ControlState {
            management: v.get("management").cloned().unwrap_or(Value::Null),
            applied_index: n(v.get("applied_index"))?,
            executor_instance: v
                .get("executor_instance")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            executor_report_sequence: v
                .get("executor_report_sequence")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            executor_ready: v
                .get("executor_ready")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            device_activity: match v.get("device_activity")? {
                Value::Null => None,
                a => {
                    if a.as_object()?.len() != 5 {
                        return None;
                    }
                    Some(super::permission::DeviceActivityState {
                        node: a.get("node")?.as_u64()?,
                        instance: a.get("instance")?.as_u64()?,
                        round: a.get("round")?.as_u64()?,
                        sequence: a.get("sequence")?.as_u64()?,
                        busy: a.get("busy")?.as_bool()?,
                    })
                }
            },
            catalog_quiesce_index: optional_index("catalog_quiesce_index")?,
            catalog_frozen_index: optional_index("catalog_frozen_index")?,
            ..Default::default()
        };
        if c.catalog_quiesce_index
            .is_some_and(|i| i == 0 || i > c.applied_index)
            || c.catalog_frozen_index.is_some_and(|i| {
                i == 0 || i > c.applied_index || c.catalog_quiesce_index.is_none_or(|q| q > i)
            })
        {
            return None;
        }
        if let Some(rows) = v.get("vips") {
            for r in rows.as_array()? {
                let address = s(r.get(0))?.parse().ok()?;
                let token = n(r.get(1))?;
                if token == 0 || token > c.applied_index {
                    return None;
                }
                let holder = match r.get(2)? {
                    Value::Null => None,
                    h => {
                        let node = n(h.get(0))?;
                        let round = n(h.get(1))?;
                        if node == 0 || round == 0 || round > token {
                            return None;
                        }
                        Some(VipOwner { node, round })
                    }
                };
                if c.vips
                    .insert(address, VipRecord { token, holder })
                    .is_some()
                {
                    return None;
                }
            }
        }
        if let Some(rows) = v.get("candidates") {
            for r in rows.as_array()? {
                c.candidates.insert(
                    n(r.get(0))?,
                    Candidate {
                        instance: n(r.get(1))?,
                        sequence: n(r.get(2))?,
                        group: s(r.get(3))?,
                        drives: usize::try_from(n(r.get(4))?).ok()?,
                        eligible: r.get(5)?.as_bool()?,
                    },
                );
            }
        }
        if let Some(e) = v.get("executor").filter(|e| !e.is_null()) {
            c.executor = Some(Executor {
                node: n(e.get(0))?,
                term: n(e.get(1))?,
                round: n(e.get(2))?,
                fenced: e.get(3)?.as_bool()?,
            });
        }
        if let Some(a) = &c.device_activity
            && (a.node == 0
                || a.instance == 0
                || a.round == 0
                || a.sequence == 0
                || c.executor_instance != a.instance
                || !c.executor_ready
                || c.executor
                    .as_ref()
                    .is_none_or(|e| !e.fenced || e.node != a.node || e.round != a.round))
        {
            return None;
        }
        for r in rows("history")? {
            c.history.push((n(r.get(0))?, n(r.get(1))?));
        }
        for r in rows("pools")? {
            c.pools.insert(
                s(r.get(0))?,
                Pool {
                    name: s(r.get(1))?,
                    file_limit: n(r.get(2))?,
                },
            );
        }
        for r in rows("tapes")? {
            c.tapes.insert(s(r.get(0))?, s(r.get(1))?);
        }
        for r in rows("tape_state")? {
            c.tape_state.insert(s(r.get(0))?, s(r.get(1))?);
        }
        for r in rows("tape_summary")? {
            c.tape_summary.insert(
                s(r.get(0))?,
                TapeSummary {
                    volume_uuid: s(r.get(1))?,
                    generation: n(r.get(2))?,
                    files: n(r.get(3))?,
                    bytes_used: n(r.get(4))?,
                    bytes_written: n(r.get(5)).unwrap_or(0),
                },
            );
        }
        if !super::management::valid_snapshot(&c.management) {
            return None;
        }
        Some(Self {
            control: c,
            source: n(v.get("source"))?,
            directory_index: n(v.get("directory_index"))?,
        })
    }
}

/// 当前执行者。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executor {
    pub node: u64,
    pub term: u64,
    /// 执行轮次 = `Takeover` 条目的日志索引。全局唯一、单调，写进预留键。
    pub round: u64,
    /// `Fenced` 已提交，且提交时它仍是最新的执行者。只有这时才允许恢复卷。
    pub fenced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VipOwner {
    pub node: u64,
    pub round: u64,
}

/// 释放后也保留最后的 token，阻止释放前的迟到申请重新取得地址。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VipRecord {
    pub token: u64,
    pub holder: Option<VipOwner>,
}

/// 应用一条命令后，本地需要知道的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// 旧目录已冻结；目录投影仅推进日志索引，不得应用该命令的数据变更。
    CatalogRejected,
    Reported(Box<Applied>),
    Management(Value),
    /// 出现了新的执行者（可能是自己，也可能是别人）。
    NewExecutor(Executor),
    /// 某一轮的隔离得到确认，可以进入恢复。
    FenceConfirmed(Executor),
    /// `Fenced` 到达时该轮已被更新的 `Takeover` 取代，作废。
    FenceSuperseded {
        node: u64,
        round: u64,
    },
    /// 当前执行者放弃。
    ExecutorGone {
        node: u64,
        round: u64,
    },
    /// 一次卷提交的摘要被接受：目录库应当把对应的暂存记录并入目录。
    CatalogCommitted,
    /// 一盘带回收完毕、已重新格式化：目录库应当清掉它名下的全部记录。
    Reclaimed,
    /// 管理命令的结论。`Err` 表示被状态机拒绝（所有节点结论相同），状态未变。
    Admin(std::result::Result<String, String>),
    Nothing,
}

/// 磁带状态的取值。追加资格与健康合在一个字段里，首版够用（37 的四个维度里的两个）。
pub mod tape_state {
    /// 可以继续写
    pub const APPENDABLE: &str = "appendable";
    /// 文件数到上限：还有空间，但不再接收新文件
    pub const DATA_FULL: &str = "data_full";
    /// 空间用尽（扣除保留空间）
    pub const FULL: &str = "full";
    /// 卷根的池标记与归属不符，或带上是别的数据：不使用，等人处理
    pub const LABEL_MISMATCH: &str = "label_mismatch";
    /// 装载、挂载或格式化失败
    pub const CHECK: &str = "check";
    /// 正在回收：不再作为写入带候选，带上还活着的文件正在搬到同池的其他带上
    pub const RECLAIMING: &str = "reclaiming";
    /// 迁出核验已持久化；源带可能已经清空，接管须完成初始化。
    pub const REFORMATTING: &str = "reformatting";
    pub const ALL: &[&str] = &[
        APPENDABLE,
        DATA_FULL,
        FULL,
        LABEL_MISMATCH,
        CHECK,
        RECLAIMING,
        REFORMATTING,
    ];
}

/// 默认的每盘带文件数软上限。推导见研究笔记 pooling-slice-plan.md。
pub const DEFAULT_FILE_LIMIT: u64 = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    pub name: String,
    pub file_limit: u64,
}

/// 接管历史在内存里只留最近这么多条。它只是给人看的，留全份会随运行时间无界增长，
/// 也会让每份快照变大。
pub const HISTORY_KEPT: usize = 64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlState {
    /// 两阶段切换屏障，均为本库 Raft 日志索引；不会随 owner 轮换清除。
    pub catalog_quiesce_index: Option<u64>,
    pub catalog_frozen_index: Option<u64>,
    pub management: Value,
    /// 地址占用记录不随 owner 变更、超时或失联清除。
    pub vips: std::collections::BTreeMap<Ipv4Addr, VipRecord>,
    pub executor: Option<Executor>,
    pub executor_instance: u64,
    pub executor_report_sequence: u64,
    pub executor_ready: bool,
    pub device_activity: Option<super::permission::DeviceActivityState>,
    pub candidates: std::collections::BTreeMap<u64, Candidate>,
    pub applied_index: u64,
    /// 历次接管的简要记录：(轮次, 节点)，只留最近 `HISTORY_KEPT` 条
    pub history: Vec<(u64, u64)>,
    /// 池 UUID → 池
    pub pools: std::collections::BTreeMap<String, Pool>,
    /// 条码 → 所属池的 UUID。不在这里的磁带即未归属，系统绝不触碰。
    pub tapes: std::collections::BTreeMap<String, String>,
    /// 条码 → 磁带状态。缺省即 appendable。取值见 `tape_state` 模块。
    pub tape_state: std::collections::BTreeMap<String, String>,
    /// 条码 → 最近一次卷提交的摘要。文件记录本身只在目录库里，不放内存。
    pub tape_summary: std::collections::BTreeMap<String, TapeSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub instance: u64,
    pub sequence: u64,
    pub group: String,
    pub drives: usize,
    pub eligible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TapeSummary {
    pub volume_uuid: String,
    pub generation: u64,
    pub files: u64,
    /// 索引里这些文件的字节数（只算活着的）
    pub bytes_used: u64,
    /// 带上实际写掉的字节（容量读数）。与 `bytes_used` 的差额是被重写的旧副本和放弃的块
    pub bytes_written: u64,
}

impl ControlState {
    pub fn apply(&mut self, index: u64, cmd: &Command) -> Applied {
        self.applied_index = index;
        if self.catalog_frozen_index.is_some()
            && !matches!(
                cmd,
                Command::CatalogFreeze { .. }
                    | Command::Candidate { .. }
                    | Command::VipRelease { .. }
                    | Command::RebalanceExecutor { .. }
                    | Command::AssignExecutor { .. }
                    | Command::Takeover { .. }
                    | Command::ExecutorReport { .. }
                    | Command::Fenced { .. }
                    | Command::ExecutorReady { .. }
                    | Command::Abandoned { .. }
            )
        {
            return Applied::CatalogRejected;
        }
        if self.catalog_quiesce_index.is_some()
            && matches!(
                cmd,
                Command::Manage { .. }
                    | Command::PoolCreate { .. }
                    | Command::TapeAssign { .. }
                    | Command::TapeUnassign { .. }
                    | Command::TapeReclaim { .. }
                    | Command::RebalanceExecutor { .. }
                    | Command::AssignExecutor { .. }
                    | Command::Takeover { .. }
            )
            && self.catalog_frozen_index.is_none()
        {
            return Applied::CatalogRejected;
        }
        match cmd {
            Command::CatalogQuiesce => {
                if super::management::active_tasks(&self.management)
                    || self
                        .tape_state
                        .values()
                        .any(|s| s == tape_state::RECLAIMING || s == tape_state::REFORMATTING)
                {
                    return Applied::Admin(Err("管理任务或回收仍未结束，不能暂停旧目录".into()));
                }
                let quiesce = *self.catalog_quiesce_index.get_or_insert(index);
                Applied::Admin(Ok(json!({"quiesce_index":quiesce}).to_string()))
            }
            Command::CatalogResume { quiesce_index } => {
                if *quiesce_index == 0 || self.catalog_quiesce_index != Some(*quiesce_index) {
                    return Applied::Admin(Err("目录暂停轮次已变化".into()));
                }
                self.catalog_quiesce_index = None;
                Applied::Admin(Ok(json!({"resumed":true}).to_string()))
            }
            Command::CatalogFreeze { quiesce_index } => {
                if *quiesce_index == 0 || self.catalog_quiesce_index != Some(*quiesce_index) {
                    return Applied::Admin(Err("目录暂停轮次已变化".into()));
                }
                if let Some(frozen) = self.catalog_frozen_index {
                    return Applied::Admin(Ok(json!({"frozen_index":frozen}).to_string()));
                }
                if self.executor.is_some()
                    || super::management::active_tasks(&self.management)
                    || self
                        .tape_state
                        .values()
                        .any(|s| s == tape_state::RECLAIMING || s == tape_state::REFORMATTING)
                {
                    return Applied::Admin(Err("设备 owner、管理任务或回收仍未结束".into()));
                }
                self.catalog_frozen_index = Some(index);
                Applied::Admin(Ok(json!({"frozen_index":index}).to_string()))
            }
            Command::Manage { request } => {
                Applied::Admin(super::management::apply(self, index, request))
            }
            Command::ObserveTape {
                barcode,
                observation,
            } => {
                super::management::observe_tape(self, barcode, observation, index);
                Applied::Nothing
            }
            Command::ManagementReport {
                task,
                round,
                phase,
                result,
            } => {
                if super::management::report(self, *task, *round, phase, result) {
                    Applied::Management(super::management::directory_changes(self, *task))
                } else {
                    Applied::Nothing
                }
            }
            Command::RegisterLibrary { .. } | Command::OnboardFcBinding { .. } => Applied::Nothing,
            Command::VipAcquire {
                address,
                node,
                round,
                expected_token,
            } => {
                let record = self.vips.get(address).cloned().unwrap_or_default();
                if index > record.token
                    && record.token == *expected_token
                    && record.holder.is_none()
                    && *node != 0
                    && self
                        .executor
                        .as_ref()
                        .is_some_and(|e| e.node == *node && e.round == *round)
                {
                    self.vips.insert(
                        *address,
                        VipRecord {
                            token: index,
                            holder: Some(VipOwner {
                                node: *node,
                                round: *round,
                            }),
                        },
                    );
                }
                Applied::Nothing
            }
            Command::VipRelease {
                address,
                node,
                round,
                token,
            } => {
                if let Some(record) = self.vips.get_mut(address)
                    && record.token == *token
                    && record
                        .holder
                        .as_ref()
                        .is_some_and(|h| h.node == *node && h.round == *round)
                {
                    record.holder = None;
                }
                Applied::Nothing
            }
            Command::ExecutorReport {
                node,
                instance,
                round,
                sequence,
                command,
            } => {
                if self.catalog_frozen_index.is_some()
                    && !matches!(
                        command.as_ref(),
                        Command::DeviceActivity { .. }
                            | Command::Fenced { .. }
                            | Command::ExecutorReady { .. }
                            | Command::Abandoned { .. }
                    )
                {
                    return Applied::CatalogRejected;
                }
                let Some(e) = self
                    .executor
                    .as_ref()
                    .filter(|e| e.node == *node && e.round == *round)
                else {
                    return Applied::Nothing;
                };
                if self.executor_instance != *instance
                    || self.executor_report_sequence.checked_add(1) != Some(*sequence)
                    || !self
                        .candidates
                        .get(node)
                        .is_some_and(|c| c.instance == *instance)
                {
                    return Applied::Nothing;
                }
                let valid = match command.as_ref() {
                    Command::Fenced { node: n, round: r }
                    | Command::Abandoned {
                        node: n, round: r, ..
                    } => n == node && r == round,
                    Command::ExecutorReady { node: n, round: r } => {
                        e.fenced && n == node && r == round
                    }
                    Command::DeviceActivity { sequence, .. } => {
                        e.fenced
                            && self.executor_ready
                            && self
                                .device_activity
                                .as_ref()
                                .map_or(Some(1), |a| a.sequence.checked_add(1))
                                == Some(*sequence)
                    }
                    Command::TapeState { .. }
                    | Command::FileTask { .. }
                    | Command::ManagementReport { .. }
                    | Command::ObserveTape { .. }
                    | Command::CatalogPart { .. }
                    | Command::TapeCommitted { .. }
                    | Command::TapeReclaimed { .. } => e.fenced,
                    _ => false,
                };
                if !valid {
                    return Applied::Nothing;
                }
                self.executor_report_sequence = *sequence;
                if let Command::DeviceActivity { sequence, busy } = command.as_ref() {
                    self.device_activity = Some(super::permission::DeviceActivityState {
                        node: *node,
                        instance: *instance,
                        round: *round,
                        sequence: *sequence,
                        busy: *busy,
                    });
                    return Applied::Reported(Box::new(Applied::Nothing));
                }
                Applied::Reported(Box::new(self.apply(index, command)))
            }
            Command::ExecutorReady { node, round } => {
                if self
                    .executor
                    .as_ref()
                    .is_some_and(|e| e.node == *node && e.round == *round && e.fenced)
                {
                    self.executor_ready = true;
                }
                Applied::Nothing
            }
            Command::Candidate {
                node,
                instance,
                sequence,
                group,
                drives,
                eligible,
            } => {
                if *node == 0
                    || *instance == 0
                    || *sequence == 0
                    || group.is_empty()
                    || self.candidates.get(node).is_some_and(|old| {
                        *instance < old.instance
                            || (*instance == old.instance && *sequence <= old.sequence)
                    })
                {
                    return Applied::Nothing;
                }
                self.candidates.insert(
                    *node,
                    Candidate {
                        instance: *instance,
                        sequence: *sequence,
                        group: group.clone(),
                        drives: *drives,
                        eligible: *eligible && *drives > 0,
                    },
                );
                Applied::Nothing
            }
            Command::DeviceActivity { .. } => Applied::Nothing,
            Command::RebalanceExecutor {
                node,
                instance,
                term,
                expected_round,
                expected_instance,
                idle_sequence,
                group,
            } => {
                if !self.executor_ready
                    || self.executor_instance != *expected_instance
                    || self
                        .executor
                        .as_ref()
                        .is_none_or(|e| !e.fenced || e.round != *expected_round)
                    || self.device_activity.as_ref().is_none_or(|a| {
                        a.busy
                            || a.round != *expected_round
                            || a.instance != *expected_instance
                            || a.sequence != *idle_sequence
                            || self.executor.as_ref().is_none_or(|e| e.node != a.node)
                    })
                {
                    return Applied::Nothing;
                }
                self.apply(
                    index,
                    &Command::AssignExecutor {
                        node: *node,
                        instance: *instance,
                        term: *term,
                        expected_round: Some(*expected_round),
                        group: group.clone(),
                    },
                )
            }
            Command::AssignExecutor {
                node,
                instance,
                term,
                expected_round,
                group,
            } => {
                if self.executor.as_ref().map(|e| e.round) != *expected_round
                    || !self
                        .candidates
                        .get(node)
                        .is_some_and(|c| c.instance == *instance && c.eligible && c.group == *group)
                {
                    return Applied::Nothing;
                }
                let outcome = self.apply(
                    index,
                    &Command::Takeover {
                        node: *node,
                        term: *term,
                    },
                );
                self.executor_instance = *instance;
                outcome
            }
            Command::Takeover { node, term } => {
                super::management::interrupt(self);
                self.executor_instance = 0;
                self.executor_report_sequence = 0;
                self.executor_ready = false;
                self.device_activity = None;
                let e = Executor {
                    node: *node,
                    term: *term,
                    round: index,
                    fenced: false,
                };
                self.history.push((index, *node));
                if self.history.len() > HISTORY_KEPT {
                    let drop = self.history.len() - HISTORY_KEPT;
                    self.history.drain(..drop);
                }
                self.executor = Some(e.clone());
                Applied::NewExecutor(e)
            }
            Command::Fenced { node, round } => match self.executor.as_mut() {
                Some(e) if e.round == *round && e.node == *node => {
                    e.fenced = true;
                    Applied::FenceConfirmed(e.clone())
                }
                _ => Applied::FenceSuperseded {
                    node: *node,
                    round: *round,
                },
            },
            Command::Abandoned { node, round, .. } => match &self.executor {
                Some(e) if e.round == *round && e.node == *node => {
                    super::management::interrupt(self);
                    self.executor = None;
                    self.executor_ready = false;
                    self.device_activity = None;
                    Applied::ExecutorGone {
                        node: *node,
                        round: *round,
                    }
                }
                _ => Applied::Nothing,
            },
            Command::PoolCreate {
                uuid,
                name,
                file_limit,
            } => Applied::Admin(self.pool_create(uuid, name, *file_limit)),
            Command::TapeAssign { barcode, pool } => {
                Applied::Admin(self.tape_assign(barcode, pool))
            }
            Command::TapeUnassign { barcode } => Applied::Admin(self.tape_unassign(barcode)),
            Command::TapeState { barcode, state } => {
                if self.tapes.contains_key(barcode)
                    && tape_state::ALL.contains(&state.as_str())
                    && (state != tape_state::REFORMATTING
                        || self
                            .tape_state
                            .get(barcode)
                            .is_some_and(|s| s == tape_state::RECLAIMING))
                {
                    if state == tape_state::REFORMATTING {
                        super::management::invalidate_capacity(
                            self,
                            barcode,
                            "磁带即将重新格式化",
                            index,
                        );
                    }
                    self.tape_state.insert(barcode.clone(), state.clone());
                }
                Applied::Nothing
            }
            Command::TapeReclaim { barcode } => Applied::Admin(self.tape_reclaim(barcode)),
            Command::TapeReclaimed {
                barcode,
                volume_uuid,
            } => {
                // 只认"确实在回收中"的带：迟到的重复上报不能把一盘已经重新写入的带清空
                if self
                    .tape_state
                    .get(barcode)
                    .is_some_and(|s| s == tape_state::RECLAIMING || s == tape_state::REFORMATTING)
                {
                    super::management::invalidate_other_volume(self, barcode, volume_uuid, index);
                    // 带被重新格式化了，摘要必须跟着回到第 1 代——这是唯一允许代数回退的地方
                    self.tape_summary.insert(
                        barcode.clone(),
                        TapeSummary {
                            volume_uuid: volume_uuid.clone(),
                            generation: 1,
                            files: 0,
                            bytes_used: 0,
                            bytes_written: 0,
                        },
                    );
                    self.tape_state
                        .insert(barcode.clone(), tape_state::APPENDABLE.to_string());
                    Applied::Reclaimed
                } else {
                    Applied::Nothing
                }
            }
            // 文件记录进目录库的暂存表，这里不处理
            Command::CatalogPart { .. } => Applied::Nothing,
            Command::FileTask { .. } => Applied::Nothing,
            Command::TapeCommitted {
                barcode,
                volume_uuid,
                generation,
                files,
                bytes_used,
                bytes_written,
                ..
            } => {
                // 只接受已归属的带，且代数不回退：迟到的旧批次不能把摘要改回去
                let newer = self
                    .tape_summary
                    .get(barcode)
                    .is_none_or(|s| *generation >= s.generation);
                if self.tapes.contains_key(barcode) && newer {
                    if self
                        .tape_summary
                        .get(barcode)
                        .is_some_and(|s| s.volume_uuid != *volume_uuid)
                    {
                        super::management::invalidate_other_volume(
                            self,
                            barcode,
                            volume_uuid,
                            index,
                        );
                    }
                    self.tape_summary.insert(
                        barcode.clone(),
                        TapeSummary {
                            volume_uuid: volume_uuid.clone(),
                            generation: *generation,
                            files: *files,
                            bytes_used: *bytes_used,
                            bytes_written: *bytes_written,
                        },
                    );
                    Applied::CatalogCommitted
                } else {
                    Applied::Nothing
                }
            }
        }
    }
}

impl ControlState {
    fn pool_create(
        &mut self,
        uuid: &str,
        name: &str,
        file_limit: u64,
    ) -> std::result::Result<String, String> {
        if super::management::active_tasks(&self.management) {
            return Err("存在未结束管理任务".into());
        }
        if name.is_empty() || name.contains('/') {
            return Err(format!("池名非法: {:?}", name));
        }
        if self.pools.contains_key(uuid) {
            return Err(format!("池 UUID 已存在: {}", uuid));
        }
        if self.pools.values().any(|p| p.name == name) {
            return Err(format!("池名已存在: {}", name));
        }
        if file_limit == 0 {
            return Err("文件数上限必须大于 0".to_string());
        }
        self.pools.insert(
            uuid.to_string(),
            Pool {
                name: name.to_string(),
                file_limit,
            },
        );
        Ok(uuid.to_string())
    }

    fn tape_unassign(&mut self, barcode: &str) -> std::result::Result<String, String> {
        if super::management::active_tasks(&self.management) {
            return Err("存在未结束管理任务".into());
        }
        if !self.tapes.contains_key(barcode) {
            return Err(format!("{} 未归属任何池", barcode));
        }
        // 37 的前提：带上还有目录记录的文件时不能解除归属（否则这些文件从池里消失）
        if let Some(s) = self.tape_summary.get(barcode).filter(|s| s.files > 0) {
            return Err(format!(
                "{} 上还有 {} 个文件，不能解除归属",
                barcode, s.files
            ));
        }
        if let Some(options) = self
            .management
            .get_mut("tapes")
            .and_then(Value::as_object_mut)
        {
            options.remove(barcode);
            self.management["revision"] = json!(self.applied_index);
        }
        self.tapes.remove(barcode);
        self.tape_summary.remove(barcode);
        self.tape_state.remove(barcode);
        Ok(format!("{} 已解除归属", barcode))
    }

    /// 开始回收。只改状态：执行者按状态自己去干，中途换届后新执行者接着干。
    fn tape_reclaim(&mut self, barcode: &str) -> std::result::Result<String, String> {
        if super::management::active_tasks(&self.management) {
            return Err("存在未结束管理任务".into());
        }
        if !super::management::tape_allowed(&self.management, barcode) {
            return Err("回收源带离线或在黑名单中".into());
        }
        if !self.tapes.contains_key(barcode) {
            return Err(format!("{} 未归属任何池", barcode));
        }
        let state = self
            .tape_state
            .get(barcode)
            .map(String::as_str)
            .unwrap_or(tape_state::APPENDABLE);
        match state {
            tape_state::RECLAIMING | tape_state::REFORMATTING => {
                return Err(format!("{} 已在回收中", barcode));
            }
            // 这两种状态说明带本身有问题：回收要读它的全部内容再格式化，先人工弄清楚
            tape_state::LABEL_MISMATCH | tape_state::CHECK => {
                return Err(format!(
                    "{} 当前状态是 {}，先人工处理再回收",
                    barcode, state
                ));
            }
            _ => {}
        }
        // 与 EE 一致（GLESR211E）：搬出来的文件要有地方放。同池里没有别的可写带，
        // 受理了也只会让这盘带停在 reclaiming 上没有出口
        let pool = &self.tapes[barcode];
        let has_target = self.tapes.iter().any(|(b, u)| {
            u == pool
                && b != barcode
                && super::management::tape_allowed(&self.management, b)
                && self
                    .tape_state
                    .get(b)
                    .map(String::as_str)
                    .unwrap_or(tape_state::APPENDABLE)
                    == tape_state::APPENDABLE
        });
        if !has_target {
            return Err(format!("{} 所在的池里没有别的可写带作为回收目标", barcode));
        }
        self.tape_state
            .insert(barcode.to_string(), tape_state::RECLAIMING.to_string());
        Ok(format!("{} 开始回收", barcode))
    }

    /// `pool` 可以是池名或 UUID。
    pub fn resolve_pool(&self, pool: &str) -> Option<String> {
        if self.pools.contains_key(pool) {
            return Some(pool.to_string());
        }
        self.pools
            .iter()
            .find(|(_, p)| p.name == pool)
            .map(|(u, _)| u.clone())
    }

    fn tape_assign(&mut self, barcode: &str, pool: &str) -> std::result::Result<String, String> {
        if super::management::active_tasks(&self.management) {
            return Err("存在未结束管理任务".into());
        }
        if barcode.is_empty() {
            return Err("条码为空".to_string());
        }
        let uuid = self
            .resolve_pool(pool)
            .ok_or_else(|| format!("没有这个池: {}", pool))?;
        if let Some(cur) = self.tapes.get(barcode) {
            let cur_name = self.pools.get(cur).map(|p| p.name.as_str()).unwrap_or("?");
            return Err(format!("{} 已归属池 {}", barcode, cur_name));
        }
        super::management::require_data_tape(&self.management, barcode)?;
        super::management::check_media(
            self.management["pools"][&uuid]["mediarestriction"]
                .as_str()
                .unwrap_or("none"),
            barcode,
        )?;
        self.tapes.insert(barcode.to_string(), uuid);
        Ok(format!(
            "{} 已归入池 {}",
            barcode, self.pools[&self.tapes[barcode]].name
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_roundtrip() {
        for c in [
            Command::CatalogQuiesce,
            Command::CatalogResume { quiesce_index: 7 },
            Command::CatalogFreeze { quiesce_index: 7 },
            Command::Takeover { node: 2, term: 7 },
            Command::Fenced { node: 2, round: 41 },
            Command::Abandoned {
                node: 2,
                round: 41,
                reason: "预留被抢占".into(),
            },
        ] {
            assert_eq!(Command::decode(&c.encode()), Some(c));
        }
        assert_eq!(Command::decode(b"{}"), None);
    }

    #[test]
    fn catalog_freeze_requires_drained_owner_and_survives_snapshot() {
        let mut s = ControlState::default();
        s.apply(1, &Command::Takeover { node: 2, term: 1 });
        s.apply(2, &Command::Fenced { node: 2, round: 1 });
        assert!(matches!(
            s.apply(3, &Command::CatalogQuiesce),
            Applied::Admin(Ok(_))
        ));
        assert_eq!(s.catalog_quiesce_index, Some(3));
        assert_eq!(
            s.apply(4, &Command::Takeover { node: 3, term: 2 }),
            Applied::CatalogRejected
        );
        assert_eq!(s.executor.as_ref().unwrap().node, 2);
        assert!(matches!(
            s.apply(5, &Command::CatalogFreeze { quiesce_index: 3 }),
            Applied::Admin(Err(_))
        ));
        assert_eq!(s.catalog_frozen_index, None);
        assert!(matches!(
            s.apply(
                6,
                &Command::Abandoned {
                    node: 2,
                    round: 1,
                    reason: "安全退出".into(),
                }
            ),
            Applied::ExecutorGone { .. }
        ));
        assert!(matches!(
            s.apply(7, &Command::CatalogFreeze { quiesce_index: 3 }),
            Applied::Admin(Ok(_))
        ));
        assert_eq!(s.catalog_frozen_index, Some(7));
        assert_eq!(
            s.apply(
                8,
                &Command::CatalogPart {
                    barcode: "A001L8".into(),
                    generation: 1,
                    part: 0,
                    files: Vec::new(),
                }
            ),
            Applied::CatalogRejected
        );
        assert_eq!(
            s.apply(9, &Command::CatalogResume { quiesce_index: 3 }),
            Applied::CatalogRejected
        );
        let snapshot = ControlSnapshot {
            control: s.clone(),
            source: 1,
            directory_index: 9,
        };
        assert_eq!(
            ControlSnapshot::decode(&snapshot.encode()),
            Some(snapshot.clone())
        );
        let mut broken: Value = serde_json::from_slice(&snapshot.encode()).unwrap();
        broken["catalog_quiesce_index"] = json!("3");
        assert!(ControlSnapshot::decode(&serde_json::to_vec(&broken).unwrap()).is_none());
        broken["catalog_quiesce_index"] = json!(3);
        broken["catalog_frozen_index"] = json!(0);
        assert!(ControlSnapshot::decode(&serde_json::to_vec(&broken).unwrap()).is_none());
    }

    #[test]
    fn frozen_catalog_allows_only_owner_lifecycle_reports() {
        let mut state = ControlState::default();
        assert!(matches!(
            state.apply(1, &Command::CatalogQuiesce),
            Applied::Admin(Ok(_))
        ));
        assert!(matches!(
            state.apply(2, &Command::CatalogFreeze { quiesce_index: 1 }),
            Applied::Admin(Ok(_))
        ));
        state.apply(
            3,
            &Command::Candidate {
                node: 71,
                instance: 1,
                sequence: 1,
                group: "fdb".into(),
                drives: 1,
                eligible: true,
            },
        );
        assert!(matches!(
            state.apply(
                4,
                &Command::AssignExecutor {
                    node: 71,
                    instance: 1,
                    term: 1,
                    expected_round: None,
                    group: "fdb".into(),
                }
            ),
            Applied::NewExecutor(_)
        ));
        assert!(matches!(
            state.apply(
                5,
                &Command::ExecutorReport {
                    node: 71,
                    instance: 1,
                    round: 4,
                    sequence: 1,
                    command: Box::new(Command::Fenced { node: 71, round: 4 }),
                }
            ),
            Applied::Reported(_)
        ));
        assert!(matches!(
            state.apply(
                6,
                &Command::ExecutorReport {
                    node: 71,
                    instance: 1,
                    round: 4,
                    sequence: 2,
                    command: Box::new(Command::ExecutorReady { node: 71, round: 4 }),
                }
            ),
            Applied::Reported(_)
        ));
        assert!(state.executor_ready);
        assert_eq!(
            state.apply(
                7,
                &Command::ExecutorReport {
                    node: 71,
                    instance: 1,
                    round: 4,
                    sequence: 3,
                    command: Box::new(Command::TapeState {
                        barcode: "FROZEN1".into(),
                        state: "full".into(),
                    }),
                }
            ),
            Applied::CatalogRejected
        );
        assert_eq!(state.executor_report_sequence, 2);
        assert_eq!(state.catalog_frozen_index, Some(2));
    }

    #[test]
    fn catalog_quiesce_refuses_inflight_management_and_reclaim() {
        let mut s = ControlState {
            management: json!({"tasks":{"1":{"state":"running"}}}),
            ..Default::default()
        };
        assert!(matches!(
            s.apply(2, &Command::CatalogQuiesce),
            Applied::Admin(Err(_))
        ));
        assert_eq!(s.catalog_quiesce_index, None);
        s.management = Value::Null;
        s.tape_state
            .insert("T1".into(), tape_state::RECLAIMING.into());
        assert!(matches!(
            s.apply(3, &Command::CatalogQuiesce),
            Applied::Admin(Err(_))
        ));
        assert_eq!(s.catalog_quiesce_index, None);
    }

    #[test]
    fn round_is_the_log_index_of_the_takeover() {
        let mut s = ControlState::default();
        let a = s.apply(5, &Command::Takeover { node: 1, term: 2 });
        assert_eq!(
            a,
            Applied::NewExecutor(Executor {
                node: 1,
                term: 2,
                round: 5,
                fenced: false
            })
        );
        assert!(
            matches!(s.apply(6, &Command::Fenced { node: 1, round: 5 }), Applied::FenceConfirmed(e) if e.fenced)
        );
    }

    /// 隔离途中换届：B 的 Fenced 在 C 的 Takeover 之后才被应用，必须作废。
    #[test]
    fn fenced_after_a_newer_takeover_is_superseded() {
        let mut s = ControlState::default();
        s.apply(5, &Command::Takeover { node: 2, term: 2 });
        s.apply(6, &Command::Takeover { node: 3, term: 3 });
        assert_eq!(
            s.apply(7, &Command::Fenced { node: 2, round: 5 }),
            Applied::FenceSuperseded { node: 2, round: 5 }
        );
        assert_eq!(
            s.executor.as_ref().map(|e| (e.node, e.round, e.fenced)),
            Some((3, 6, false))
        );
        // 迟到的放弃也不影响新执行者
        assert_eq!(
            s.apply(
                8,
                &Command::Abandoned {
                    node: 2,
                    round: 5,
                    reason: String::new()
                }
            ),
            Applied::Nothing
        );
        assert!(s.executor.is_some());
    }

    #[test]
    fn admin_commands_roundtrip_and_are_validated_deterministically() {
        for c in [
            Command::PoolCreate {
                uuid: "u-1".into(),
                name: "archive".into(),
                file_limit: 200_000,
            },
            Command::TapeAssign {
                barcode: "TR8000L08".into(),
                pool: "archive".into(),
            },
            Command::TapeUnassign {
                barcode: "TR8000L08".into(),
            },
        ] {
            assert_eq!(Command::decode(&c.encode()), Some(c));
        }
        let mut s = ControlState::default();
        let mk = |u: &str, n: &str| Command::PoolCreate {
            uuid: u.into(),
            name: n.into(),
            file_limit: 10,
        };
        assert_eq!(
            s.apply(1, &mk("u-1", "archive")),
            Applied::Admin(Ok("u-1".into()))
        );
        assert!(
            matches!(s.apply(2, &mk("u-2", "archive")), Applied::Admin(Err(_))),
            "重名"
        );
        assert!(
            matches!(s.apply(3, &mk("u-1", "other")), Applied::Admin(Err(_))),
            "UUID 重复"
        );
        assert!(matches!(
            s.apply(
                4,
                &Command::TapeAssign {
                    barcode: "T1".into(),
                    pool: "nope".into()
                }
            ),
            Applied::Admin(Err(_))
        ));
        // 池名或 UUID 都可以
        assert!(matches!(
            s.apply(
                5,
                &Command::TapeAssign {
                    barcode: "T1".into(),
                    pool: "archive".into()
                }
            ),
            Applied::Admin(Ok(_))
        ));
        assert!(matches!(
            s.apply(
                6,
                &Command::TapeAssign {
                    barcode: "T2".into(),
                    pool: "u-1".into()
                }
            ),
            Applied::Admin(Ok(_))
        ));
        assert!(
            matches!(
                s.apply(
                    7,
                    &Command::TapeAssign {
                        barcode: "T1".into(),
                        pool: "archive".into()
                    }
                ),
                Applied::Admin(Err(_))
            ),
            "已归属"
        );
        assert_eq!(s.tapes.len(), 2);
        assert!(matches!(
            s.apply(
                8,
                &Command::TapeUnassign {
                    barcode: "T1".into()
                }
            ),
            Applied::Admin(Ok(_))
        ));
        assert!(matches!(
            s.apply(
                9,
                &Command::TapeUnassign {
                    barcode: "T1".into()
                }
            ),
            Applied::Admin(Err(_))
        ));
        assert_eq!(s.tapes.keys().collect::<Vec<_>>(), vec!["T2"]);
        // 被拒绝的命令不改变状态
        assert_eq!(s.pools.len(), 1);
    }

    #[test]
    fn file_task_executor_report_roundtrips() {
        let report = Command::ExecutorReport {
            node: 1,
            instance: 2,
            round: 7,
            sequence: 3,
            command: Box::new(Command::FileTask {
                task: (7 << 32) | 1,
                round: 7,
                pool: "pool".into(),
                path: "/file".into(),
                status: "staged".into(),
                generation: None,
                reason: String::new(),
            }),
        };
        assert_eq!(Command::decode(&report.encode()), Some(report));
    }

    #[test]
    fn catalog_commands_roundtrip_and_split() {
        let files: Vec<VolumePathRecord> = (0..10_000)
            .map(|i| VolumePathRecord { metadata: json!({"modify_time": "2026-09-24T01:02:03.123456789Z", "xattrs": [{"key": "note", "value": "数据", "base64": false}]}), path: format!("/dir/sub/object-{:08}.bin", i), length: i, sha256: "ab".repeat(32), version: (7, i), deleted: i % 5 == 0 })
            .collect();
        let parts = split_catalog(&files);
        assert!(parts.len() >= 2, "一万条记录超过 1 MiB，应当分片");
        assert_eq!(parts.iter().map(Vec::len).sum::<usize>(), files.len());
        for (i, p) in parts.iter().enumerate() {
            let c = Command::CatalogPart {
                barcode: "T1".into(),
                generation: 7,
                part: i as u32,
                files: p.clone(),
            };
            let enc = c.encode();
            assert!(enc.len() < 2 * CATALOG_PART_BYTES, "{}", enc.len());
            assert_eq!(Command::decode(&enc), Some(c));
        }
        assert_eq!(split_catalog(&[]), vec![Vec::<VolumePathRecord>::new()]);
        // 加墓碑之前写进日志的条目只有五项：解出来是文件
        let old = r#"{"op":"catalog_part","barcode":"T1","generation":3,"part":0,"files":[["/a",5,"",2,9]]}"#;
        match Command::decode(old.as_bytes()) {
            Some(Command::CatalogPart { files, .. }) => {
                assert_eq!((files[0].version, files[0].deleted), ((2, 9), false))
            }
            other => panic!("{:?}", other),
        }
        let t = Command::TapeCommitted {
            barcode: "T1".into(),
            volume_uuid: "v".into(),
            generation: 7,
            files: 3,
            bytes_used: 9,
            bytes_written: 12,
            parts: 2,
            full: true,
        };
        assert_eq!(Command::decode(&t.encode()), Some(t));
    }

    /// 快照要能原样装回来：压缩之后节点就是从它恢复的，丢什么都等于丢状态。
    #[test]
    fn a_snapshot_restores_the_whole_control_state() {
        let mut s = ControlState::default();
        s.apply(
            1,
            &Command::PoolCreate {
                uuid: "u-1".into(),
                name: "archive".into(),
                file_limit: 100,
            },
        );
        s.apply(
            2,
            &Command::TapeAssign {
                barcode: "T1".into(),
                pool: "archive".into(),
            },
        );
        s.apply(
            3,
            &Command::TapeAssign {
                barcode: "T2".into(),
                pool: "archive".into(),
            },
        );
        s.apply(4, &Command::Takeover { node: 2, term: 3 });
        s.apply(5, &Command::Fenced { node: 2, round: 4 });
        s.apply(
            6,
            &Command::TapeState {
                barcode: "T2".into(),
                state: tape_state::FULL.into(),
            },
        );
        s.apply(
            7,
            &Command::TapeCommitted {
                barcode: "T1".into(),
                volume_uuid: "v-9".into(),
                generation: 12,
                files: 40,
                bytes_used: 900,
                bytes_written: 1200,
                parts: 1,
                full: false,
            },
        );
        let snap = ControlSnapshot {
            control: s.clone(),
            source: 2,
            directory_index: 7,
        };
        let back = ControlSnapshot::decode(&snap.encode()).expect("能解回来");
        assert_eq!(back, snap);
        assert_eq!(
            back.control.executor.unwrap(),
            Executor {
                node: 2,
                term: 3,
                round: 4,
                fenced: true
            }
        );
        assert_eq!(back.control.tape_summary["T1"].generation, 12);
        assert_eq!(back.control.tape_state["T2"], tape_state::FULL);
        assert_eq!(ControlSnapshot::decode(b"{}"), None);
        // 从快照恢复之后接着应用，结论与一路应用下来的一致
        let mut restored = ControlSnapshot::decode(&snap.encode()).unwrap().control;
        let next = Command::TapeUnassign {
            barcode: "T2".into(),
        };
        assert_eq!(restored.apply(8, &next), s.apply(8, &next));
        assert_eq!(restored, s);
    }

    #[test]
    fn reformatting_requires_reclaim_and_survives_snapshot_until_completion() {
        let mut s = ControlState::default();
        s.apply(
            1,
            &Command::PoolCreate {
                uuid: "p".into(),
                name: "pool".into(),
                file_limit: 100,
            },
        );
        for (i, barcode) in ["T1", "T2"].into_iter().enumerate() {
            s.apply(
                2 + i as u64,
                &Command::TapeAssign {
                    barcode: barcode.into(),
                    pool: "p".into(),
                },
            );
        }
        let phase = Command::TapeState {
            barcode: "T1".into(),
            state: tape_state::REFORMATTING.into(),
        };
        s.apply(4, &phase);
        assert_ne!(
            s.tape_state.get("T1").map(String::as_str),
            Some(tape_state::REFORMATTING)
        );
        s.apply(
            5,
            &Command::TapeReclaim {
                barcode: "T1".into(),
            },
        );
        s.apply(6, &phase);
        assert_eq!(s.tape_state["T1"], tape_state::REFORMATTING);
        let snapshot = ControlSnapshot {
            control: s,
            source: 1,
            directory_index: 6,
        };
        let mut s = ControlSnapshot::decode(&snapshot.encode()).unwrap().control;
        assert_eq!(s.tape_state["T1"], tape_state::REFORMATTING);
        for barcode in ["T1", "T2"] {
            assert!(matches!(
                s.apply(
                    7,
                    &Command::TapeReclaim {
                        barcode: barcode.into()
                    }
                ),
                Applied::Admin(Err(_))
            ));
        }
        assert_eq!(
            s.apply(
                8,
                &Command::TapeReclaimed {
                    barcode: "T1".into(),
                    volume_uuid: "new".into()
                }
            ),
            Applied::Reclaimed
        );
        s.apply(9, &phase);
        assert_eq!(
            s.tape_state["T1"],
            tape_state::APPENDABLE,
            "迟到的初始化请求不能再次清空源带"
        );
    }

    /// 回收会格式化源带，所以入口的校验要严：只对已归属、且状态说明带本身没问题的带受理，
    /// 而且同池里得有别的可写带能接收搬出来的文件（EE 的 GLESR211E）。
    #[test]
    fn reclaim_is_only_accepted_for_an_assigned_healthy_tape() {
        let mut s = ControlState::default();
        s.apply(
            1,
            &Command::PoolCreate {
                uuid: "u".into(),
                name: "p".into(),
                file_limit: 10,
            },
        );
        let reclaim = |b: &str| Command::TapeReclaim { barcode: b.into() };
        assert!(
            matches!(s.apply(2, &reclaim("T1")), Applied::Admin(Err(_))),
            "未归属的带不受理"
        );
        s.apply(
            3,
            &Command::TapeAssign {
                barcode: "T1".into(),
                pool: "p".into(),
            },
        );
        assert!(
            matches!(s.apply(4, &reclaim("T1")), Applied::Admin(Err(e)) if e.contains("目标")),
            "池里只有这一盘带，没有目标"
        );
        assert_eq!(s.tape_state.get("T1"), None, "被拒绝的命令不改状态");
        s.apply(
            5,
            &Command::TapeAssign {
                barcode: "T2".into(),
                pool: "p".into(),
            },
        );
        s.apply(
            6,
            &Command::TapeState {
                barcode: "T2".into(),
                state: tape_state::FULL.into(),
            },
        );
        assert!(
            matches!(s.apply(7, &reclaim("T1")), Applied::Admin(Err(_))),
            "写满的带不算目标"
        );
        s.apply(
            8,
            &Command::TapeState {
                barcode: "T2".into(),
                state: tape_state::APPENDABLE.into(),
            },
        );
        assert!(matches!(s.apply(4, &reclaim("T1")), Applied::Admin(Ok(_))));
        assert_eq!(s.tape_state["T1"], tape_state::RECLAIMING);
        assert!(
            matches!(s.apply(5, &reclaim("T1")), Applied::Admin(Err(_))),
            "重复下发不受理"
        );
        assert!(
            matches!(s.apply(5, &reclaim("T2")), Applied::Admin(Err(_))),
            "T1 在回收中，不能再当 T2 的目标"
        );

        // 带本身有问题的，先人工处理
        s.apply(
            6,
            &Command::TapeState {
                barcode: "T1".into(),
                state: tape_state::CHECK.into(),
            },
        );
        assert!(matches!(s.apply(7, &reclaim("T1")), Applied::Admin(Err(_))));

        // 完成：摘要回到第 1 代（唯一允许代数回退的地方），状态恢复可写
        s.apply(
            8,
            &Command::TapeState {
                barcode: "T1".into(),
                state: tape_state::FULL.into(),
            },
        );
        s.apply(
            9,
            &Command::TapeCommitted {
                barcode: "T1".into(),
                volume_uuid: "old".into(),
                generation: 40,
                files: 7,
                bytes_used: 90,
                bytes_written: 100,
                parts: 1,
                full: false,
            },
        );
        let done = Command::TapeReclaimed {
            barcode: "T1".into(),
            volume_uuid: "new".into(),
        };
        assert_eq!(
            s.apply(10, &done),
            Applied::Nothing,
            "不在回收中的带不接受完成上报"
        );
        assert_eq!(s.tape_summary["T1"].generation, 40);
        assert!(matches!(s.apply(11, &reclaim("T1")), Applied::Admin(Ok(_))));
        assert_eq!(s.apply(12, &done), Applied::Reclaimed);
        assert_eq!(
            s.tape_summary["T1"],
            TapeSummary {
                volume_uuid: "new".into(),
                generation: 1,
                files: 0,
                bytes_used: 0,
                bytes_written: 0
            }
        );
        assert_eq!(s.tape_state["T1"], tape_state::APPENDABLE);
        // 迟到的重复上报不能把一盘已经重新写入的带清空
        s.apply(
            13,
            &Command::TapeCommitted {
                barcode: "T1".into(),
                volume_uuid: "new".into(),
                generation: 2,
                files: 3,
                bytes_used: 30,
                bytes_written: 30,
                parts: 1,
                full: false,
            },
        );
        assert_eq!(s.apply(14, &done), Applied::Nothing);
        assert_eq!(s.tape_summary["T1"].files, 3);
        assert_eq!(
            Command::decode(&reclaim("T1").encode()),
            Some(reclaim("T1"))
        );
        assert_eq!(Command::decode(&done.encode()), Some(done));
    }

    /// 接管历史不能无界增长：它每换一次届就加一条，还要进每一份快照。
    #[test]
    fn takeover_history_is_bounded() {
        let mut s = ControlState::default();
        for i in 1..=(HISTORY_KEPT as u64 * 3) {
            s.apply(i, &Command::Takeover { node: 1, term: i });
        }
        assert_eq!(s.history.len(), HISTORY_KEPT);
        assert_eq!(s.history[0].0, HISTORY_KEPT as u64 * 2 + 1, "留的是最近的");
        assert_eq!(s.executor.unwrap().round, HISTORY_KEPT as u64 * 3);
    }

    #[test]
    fn summaries_only_move_forward_and_block_unassign() {
        let mut s = ControlState::default();
        s.apply(
            1,
            &Command::PoolCreate {
                uuid: "u".into(),
                name: "p".into(),
                file_limit: 10,
            },
        );
        let commit = |g: u64, files: u64| Command::TapeCommitted {
            barcode: "T1".into(),
            volume_uuid: "v".into(),
            generation: g,
            files,
            bytes_used: 1,
            bytes_written: 1,
            parts: 1,
            full: false,
        };
        assert_eq!(
            s.apply(2, &commit(5, 1)),
            Applied::Nothing,
            "未归属的带不接受"
        );
        s.apply(
            3,
            &Command::TapeAssign {
                barcode: "T1".into(),
                pool: "p".into(),
            },
        );
        assert_eq!(s.apply(4, &commit(5, 2)), Applied::CatalogCommitted);
        assert_eq!(
            s.apply(5, &commit(4, 1)),
            Applied::Nothing,
            "代数回退的迟到批次被忽略"
        );
        assert_eq!(s.tape_summary["T1"].generation, 5);
        assert!(matches!(
            s.apply(
                6,
                &Command::TapeUnassign {
                    barcode: "T1".into()
                }
            ),
            Applied::Admin(Err(_))
        ));
        assert_eq!(s.apply(7, &commit(6, 0)), Applied::CatalogCommitted);
        assert!(matches!(
            s.apply(
                8,
                &Command::TapeUnassign {
                    barcode: "T1".into()
                }
            ),
            Applied::Admin(Ok(_))
        ));
    }
}

#[cfg(test)]
mod activity_tests;
