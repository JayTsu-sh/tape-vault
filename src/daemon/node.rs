//! 共享 Raft 配置、控制状态发布及 Ready 持久化。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::warn;
use raft::RawNode;
use raft::eraftpb::{Entry, Message, Snapshot};
use serde_json::json;

use super::directory::PoolRow;
use super::net::Network;
use super::raft_store::{RaftStorageView, RaftStore, SnapshotPolicy};
use super::state::{Command, ControlState, Executor};
use crate::error::Result;

#[cfg(test)]
use {
    super::{directory::Directory, state::ControlSnapshot},
    raft::{Config, Storage as _},
};

#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub id: u64,
    pub peers: Vec<u64>,
    pub tick: Duration,
    pub election_ticks: usize,
    pub heartbeat_ticks: usize,
    /// 状态文件写到哪里；`None` 不写
    pub status_file: Option<PathBuf>,
    /// 本地目录库文件；`None` 不落库（测试里用）
    pub directory_file: Option<PathBuf>,
    /// 隔离失败或失去预留后，多久之内即使再次当选也不接管（直接让出领导权）
    pub cooldown: Duration,
    /// 多久做一次快照并压缩日志
    pub snapshot: SnapshotPolicy,
    /// 计划停机时最多等执行线程多久（落带、退带、释放预留）
    pub shutdown_grace: Duration,
    /// 本节点配置的驱动器数。回收需要两台（一台放写入带、一台放源带），
    /// 不够时 Leader 在受理阶段就同步拒绝，不进日志。
    pub drives: usize,
    /// 本节点的多数派执行许可配置。
    pub coordination: Option<CoordinationConfig>,
}

#[derive(Debug, Clone)]
pub struct CoordinationConfig {
    /// 同一受管逻辑库的精确设备集合标识，各节点必须一致。
    pub group: String,
    /// 从 ReadIndex 请求发起到许可失效的最大时长，不改变任何设备超时。
    pub validity: Duration,
}

/// 对外可见的节点状态快照。
#[derive(Debug, Clone, Default)]
pub struct RaftNodeStatus {
    pub management: Arc<serde_json::Value>,
    pub vips: std::collections::BTreeMap<std::net::Ipv4Addr, super::state::VipRecord>,
    pub id: u64,
    /// 已开始计划停机；HTTP VIP 应先撤下，设备许可仍可续持到安全收尾。
    pub shutting_down: bool,
    pub role: String,
    pub term: u64,
    pub leader: u64,
    pub executor: Option<Executor>,
    pub executor_ready: bool,
    pub catalog_quiesce_index: Option<u64>,
    pub catalog_frozen_index: Option<u64>,
    /// 本库正在原子合并大目录；数据入口暂缓，设备许可继续续期。
    pub catalog_pending: bool,
    pub candidates: std::collections::BTreeMap<u64, super::state::Candidate>,
    /// 本节点执行线程的最新状态
    pub local: String,
    pub applied_index: u64,
    /// 池与磁带归属（来自已应用的日志；任何节点都可读，有界陈旧）
    pub pools: Vec<PoolRow>,
    /// 条码 → 概况
    pub tapes: std::collections::BTreeMap<String, TapeRow>,
    /// 本节点配置的驱动器数
    pub drives: usize,
    /// 本节点执行线程最近一次回收的结果（做完或放弃）。节点本地事实，换届后清空。
    pub last_reclaim: Option<ReclaimRecord>,
}

/// 最近一次回收的结果。`outcome` 是 `done` 或 `abandoned`，`detail` 是搬迁量或放弃原因。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReclaimRecord {
    pub round: u64,
    pub barcode: String,
    pub outcome: String,
    pub detail: String,
}

/// 一盘带在控制状态里的概况。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TapeRow {
    pub volume_uuid: String,
    pub state: String,
    pub generation: u64,
    /// 索引里的文件数
    pub files: u64,
    /// 索引里这些文件的字节数（只算活着的）
    pub bytes_used: u64,
    /// 带上实际写掉的字节（容量读数）。减去 `bytes_used` 就是同一盘带上被重写的旧副本
    /// 和收尾放弃的块；再减去目录里还指向它的字节，才是完整的可回收空间。
    pub bytes_written: u64,
}

pub type SharedStatus = Arc<Mutex<RaftNodeStatus>>;

pub(super) fn propose(node: &mut RawNode<RaftStorageView>, cmd: &Command) -> bool {
    match node.propose(vec![], cmd.encode()) {
        Ok(()) => true,
        Err(e) => {
            warn!("提交 {:?} 失败: {}", cmd, e);
            false
        }
    }
}

pub(super) fn on_ready(
    node: &mut RawNode<RaftStorageView>,
    store: &mut RaftStore,
    net: &dyn Network,
) -> Result<(Option<Snapshot>, Vec<Entry>, Vec<raft::ReadState>)> {
    let mut committed = Vec::new();
    if !node.has_ready() {
        return Ok((None, committed, Vec::new()));
    }
    let send = |msgs: Vec<Message>| {
        for m in msgs {
            net.send(m);
        }
    };
    let mut ready = node.ready();
    let reads = ready.take_read_states();
    send(ready.take_messages());
    // 同一 Ready 的快照、后续日志和完整 HardState 必须原子持久化。
    let installed = (!ready.snapshot().is_empty()).then(|| ready.snapshot().clone());
    store.persist_ready(installed.as_ref(), ready.entries(), ready.hs())?;
    committed.extend(ready.take_committed_entries());
    send(ready.take_persisted_messages());
    let mut light = node.advance_append(ready);
    if let Some(commit) = light.commit_index() {
        store.set_commit(commit)?;
    }
    send(light.take_messages());
    committed.extend(light.take_committed_entries());
    Ok((installed, committed, reads))
}

pub(super) fn publish_status(
    cfg: &NodeConfig,
    node: &RawNode<RaftStorageView>,
    ctl: &ControlState,
    local: &str,
    last_reclaim: &Option<ReclaimRecord>,
    shared: &SharedStatus,
    last: &mut String,
) {
    let (shutting_down, catalog_pending) = {
        let previous = shared.lock().unwrap_or_else(|e| e.into_inner());
        (previous.shutting_down, previous.catalog_pending)
    };
    let st = RaftNodeStatus {
        management: {
            let previous = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .management
                .clone();
            if previous["revision"] == ctl.management["revision"]
                && (ctl.management.is_null() || ctl.management["revision"].is_number())
            {
                previous
            } else {
                Arc::new(ctl.management.clone())
            }
        },
        vips: ctl.vips.clone(),
        id: cfg.id,
        shutting_down,
        drives: cfg.drives,
        last_reclaim: last_reclaim.clone(),
        role: format!("{:?}", node.raft.state),
        term: node.raft.term,
        leader: node.raft.leader_id,
        executor: ctl.executor.clone(),
        executor_ready: ctl.executor_ready,
        catalog_quiesce_index: ctl.catalog_quiesce_index,
        catalog_frozen_index: ctl.catalog_frozen_index,
        catalog_pending,
        candidates: ctl.candidates.clone(),
        local: local.to_string(),
        applied_index: ctl.applied_index,
        pools: ctl
            .pools
            .iter()
            .map(|(uuid, p)| PoolRow {
                uuid: uuid.clone(),
                name: p.name.clone(),
                file_limit: p.file_limit,
                tapes: ctl
                    .tapes
                    .iter()
                    .filter(|(_, u)| *u == uuid)
                    .map(|(b, _)| b.clone())
                    .collect(),
            })
            .collect(),
        tapes: ctl
            .tapes
            .keys()
            .map(|b| {
                let state = ctl
                    .tape_state
                    .get(b)
                    .cloned()
                    .unwrap_or_else(|| super::state::tape_state::APPENDABLE.to_string());
                let su = ctl.tape_summary.get(b).cloned().unwrap_or_default();
                (
                    b.clone(),
                    TapeRow {
                        volume_uuid: su.volume_uuid,
                        state,
                        generation: su.generation,
                        files: su.files,
                        bytes_used: su.bytes_used,
                        bytes_written: su.bytes_written,
                    },
                )
            })
            .collect(),
    };
    let text = json!({
        "id": st.id, "role": st.role, "term": st.term, "leader": st.leader,
        "shutting_down": st.shutting_down,
        "vips": st.vips.iter().map(|(a,r)| json!({"address":a.to_string(),"token":r.token,"holder":r.holder.as_ref().map(|h|json!({"node":h.node,"round":h.round}))})).collect::<Vec<_>>(),
        "executor": st.executor.as_ref().map(|e| json!({"node": e.node, "round": e.round, "term": e.term, "fenced": e.fenced})),
        "executor_ready": st.executor_ready,
        "candidates": st.candidates.iter().map(|(id,c)| json!({"node": id,"instance":c.instance,"sequence":c.sequence,"group":c.group,"drives":c.drives,"eligible":c.eligible})).collect::<Vec<_>>(),
        "local": st.local, "applied_index": st.applied_index, "drives": st.drives,
        "last_reclaim": st.last_reclaim.as_ref().map(|r| json!({"round": r.round, "barcode": r.barcode, "outcome": r.outcome, "detail": r.detail})),
        "tapes": st.tapes.iter().map(|(b, t)| json!({"barcode": b, "state": t.state, "generation": t.generation, "files": t.files, "bytes_used": t.bytes_used, "bytes_written": t.bytes_written})).collect::<Vec<_>>(),
        "pools": st.pools.iter().map(|p| json!({"uuid": p.uuid, "name": p.name, "file_limit": p.file_limit, "tapes": p.tapes})).collect::<Vec<_>>(),
    })
    .to_string();
    // 共享结构每轮都刷新：执行线程换带时会直接往里塞一条"这盘带已满"（免得马上又选中它），
    // 那条记录的代数和文件数是占位的 0。`last` 只用来决定要不要重写状态文件，
    // 拿它挡住共享结构的刷新，占位值会一直留在那里对外显示。
    *shared.lock().unwrap_or_else(|e| e.into_inner()) = st;
    if text == *last {
        return;
    }
    *last = text.clone();
    if let Some(path) = &cfg.status_file {
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, &text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

#[cfg(test)]
mod ready_apply_tests {
    use super::*;
    use raft::eraftpb::{ConfState, HardState, MessageType};

    struct Sink;
    impl Network for Sink {
        fn send(&self, _: Message) {}
    }

    fn entry(index: u64, term: u64) -> Entry {
        Entry {
            index,
            term,
            data: Command::PoolCreate {
                uuid: format!("p{index}"),
                name: format!("p{index}"),
                file_limit: 100,
            }
            .encode()
            .into(),
            ..Default::default()
        }
    }

    fn follower(root: &std::path::Path) -> (RaftStore, RawNode<RaftStorageView>) {
        std::fs::create_dir(root).unwrap();
        let mut store = RaftStore::open(&root.join("raft.db"), &[1, 2, 3]).unwrap();
        store.append(&[entry(1, 7), entry(2, 7)]).unwrap();
        store
            .set_hardstate(&HardState {
                term: 7,
                vote: 2,
                commit: 2,
                ..Default::default()
            })
            .unwrap();
        let node = RawNode::new(
            &Config {
                id: 1,
                ..Default::default()
            },
            store.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        (store, node)
    }

    #[test]
    fn ready_apply_waits_for_single_library_control_and_directory() {
        let root = std::env::temp_dir().join(format!("ready-apply-{}", uuid::Uuid::new_v4()));
        let (mut store, mut node) = follower(&root);
        let mut control = ControlState::default();
        let mut directory = Directory::open(&root.join("directory.db")).unwrap();
        let (_, entries, _) = on_ready(&mut node, &mut store, &Sink).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(node.raft.raft_log.applied, 0, "Ready 交付不等于实际应用");
        for entry in entries {
            let command = Command::decode(&entry.data).unwrap();
            let outcome = control.apply(entry.index, &command);
            directory.apply(entry.index, &command, &outcome).unwrap();
            assert!(node.raft.raft_log.applied < entry.index);
            node.advance_apply_to(entry.index);
        }
        assert_eq!(control.applied_index, 2);
        assert_eq!(directory.applied_index(), 2);
        assert_eq!(node.raft.raft_log.applied, 2);
        let (snapshot, entries, reads) = on_ready(&mut node, &mut store, &Sink).unwrap();
        assert!(snapshot.is_none() && entries.is_empty() && reads.is_empty());
        assert_eq!(node.raft.raft_log.applied, 2, "空 Ready 不改变应用位置");
        drop((directory, node, store));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ready_apply_waits_for_light_ready_entries_including_the_leader_noop() {
        let root = std::env::temp_dir().join(format!("light-apply-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let mut store = RaftStore::open(&root.join("raft.db"), &[1]).unwrap();
        let mut node = RawNode::new(
            &Config {
                id: 1,
                ..Default::default()
            },
            store.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        node.campaign().unwrap();
        node.propose(vec![], entry(2, 1).data.to_vec()).unwrap();
        assert_eq!(
            node.raft.raft_log.committed, 0,
            "只有持久化后才产生本轮 LightReady 提交"
        );
        let (_, entries, _) = on_ready(&mut node, &mut store, &Sink).unwrap();
        assert_eq!(
            entries.iter().map(|e| e.index).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(entries[0].data.is_empty());
        assert_eq!(
            node.raft.raft_log.applied, 0,
            "LightReady 也必须等待实际应用"
        );
        let mut control = ControlState::default();
        for entry in entries {
            if let Some(command) = Command::decode(&entry.data) {
                control.apply(entry.index, &command);
            }
            node.advance_apply_to(entry.index);
        }
        assert_eq!(control.applied_index, 2);
        assert_eq!(node.raft.raft_log.applied, 2);
        node.propose(vec![], entry(3, 1).data.to_vec()).unwrap();
        let (_, entries, _) = on_ready(&mut node, &mut store, &Sink).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(node.raft.raft_log.applied, 2);
        control.apply(3, &Command::decode(&entries[0].data).unwrap());
        node.advance_apply_to(3);
        assert_eq!(node.raft.raft_log.applied, control.applied_index);
        drop((node, store));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ready_apply_waits_for_received_control_snapshot() {
        snapshot_case(false);
    }

    #[test]
    fn ready_apply_waits_for_received_snapshot_and_following_entries() {
        snapshot_case(true);
    }

    fn snapshot_case(with_entries: bool) {
        let root = std::env::temp_dir().join(format!("snapshot-apply-{}", uuid::Uuid::new_v4()));
        let (mut store, mut node) = follower(&root);
        let mut base = ControlState::default();
        base.apply(50, &Command::decode(&entry(50, 7).data).unwrap());
        let mut snapshot = Snapshot::default();
        snapshot.mut_metadata().index = 50;
        snapshot.mut_metadata().term = 7;
        snapshot
            .mut_metadata()
            .set_conf_state(ConfState::from((vec![1, 2, 3], vec![])));
        snapshot.set_data(
            ControlSnapshot {
                control: base,
                source: 2,
                directory_index: 50,
            }
            .encode()
            .into(),
        );
        node.step(Message {
            msg_type: MessageType::MsgSnapshot,
            from: 2,
            to: 1,
            term: 8,
            snapshot: Some(snapshot).into(),
            ..Default::default()
        })
        .unwrap();
        if with_entries {
            let mut message = Message {
                msg_type: MessageType::MsgAppend,
                from: 2,
                to: 1,
                term: 8,
                index: 50,
                log_term: 7,
                commit: 52,
                ..Default::default()
            };
            message.set_entries(vec![entry(51, 8), entry(52, 8)].into());
            node.step(message).unwrap();
        }
        let (snapshot, entries, _) = on_ready(&mut node, &mut store, &Sink).unwrap();
        assert_eq!(
            node.raft.raft_log.applied, 0,
            "持久化快照不能代替控制状态恢复"
        );
        let snapshot = snapshot.unwrap();
        let restored = ControlSnapshot::decode(snapshot.get_data()).unwrap();
        let mut control = restored.control;
        let directory = Directory::open(&root.join("directory.db")).unwrap();
        let directory_pending = directory.applied_index() < restored.directory_index;
        node.advance_apply_to(snapshot.get_metadata().index);
        assert_eq!(node.raft.raft_log.applied, control.applied_index);
        assert_eq!(node.raft.raft_log.applied, 50);
        assert!(
            directory_pending,
            "控制恢复后目录仍须独立拉取，不能称目录已应用"
        );
        for entry in entries {
            control.apply(entry.index, &Command::decode(&entry.data).unwrap());
            node.advance_apply_to(entry.index);
        }
        assert_eq!(
            node.raft.raft_log.applied,
            if with_entries { 52 } else { 50 }
        );
        assert_eq!(directory.applied_index(), 0);
        drop((directory, node, store));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod ready_persistence_tests {
    use super::*;
    use protobuf::Message as _;
    use raft::eraftpb::{ConfState, HardState, MessageType};
    struct RecordingNetwork {
        messages: Mutex<Vec<Message>>,
        path: PathBuf,
    }
    impl Network for RecordingNetwork {
        fn send(&self, message: Message) {
            let db = rusqlite::Connection::open(&self.path).unwrap();
            let bytes: Vec<u8> = db
                .query_row("SELECT data FROM hardstate WHERE id=1", [], |row| {
                    row.get(0)
                })
                .unwrap();
            let hs = HardState::parse_from_bytes(&bytes).unwrap();
            let entries: u64 = db
                .query_row(
                    "SELECT COUNT(*) FROM entries WHERE idx IN(51,52)",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                (hs.term, hs.vote, hs.commit, entries),
                (8, 0, 52, 2),
                "成功回复前必须读到完整 Ready 的持久状态"
            );
            self.messages.lock().unwrap().push(message);
        }
    }
    #[test]
    fn a_ready_with_snapshot_and_entries_rolls_back_when_an_entry_write_fails() {
        ready_case(Some("entry"));
    }
    #[test]
    fn a_ready_with_snapshot_and_entries_rolls_back_when_hardstate_write_fails() {
        ready_case(Some("hardstate"));
    }
    #[test]
    fn a_complete_ready_is_durable_before_success_replies_and_survives_reopen() {
        ready_case(None);
    }
    fn ready_case(failure: Option<&str>) {
        let root = std::env::temp_dir().join(format!("ready-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("raft.db");
        let mut store = RaftStore::open(&path, &[1, 2, 3]).unwrap();
        let entry = |index, term| Entry {
            index,
            term,
            ..Default::default()
        };
        store.append(&[entry(1, 1), entry(2, 1)]).unwrap();
        store
            .set_hardstate(&HardState {
                term: 7,
                vote: 2,
                commit: 2,
                ..Default::default()
            })
            .unwrap();
        let connection = rusqlite::Connection::open(&path).unwrap();
        if let Some(failure) = failure {
            connection.execute_batch(if failure == "entry" {
                "CREATE TRIGGER fail_entry BEFORE INSERT ON entries WHEN NEW.idx=52 BEGIN SELECT RAISE(ABORT,'injected entry failure'); END;"
            } else {
                "CREATE TRIGGER fail_hardstate BEFORE INSERT ON hardstate BEGIN SELECT RAISE(ABORT,'injected hardstate failure'); END;"
            }).unwrap();
        }
        drop(connection);
        let logger = slog::Logger::root(slog::Discard, slog::o!());
        let mut node = RawNode::new(
            &Config {
                id: 1,
                ..Default::default()
            },
            store.raft_storage(),
            &logger,
        )
        .unwrap();
        let mut snap = Snapshot::default();
        snap.mut_metadata().set_index(50);
        snap.mut_metadata().set_term(7);
        snap.mut_metadata()
            .set_conf_state(ConfState::from((vec![1, 2, 3], vec![])));
        let mut message = Message::default();
        message.set_msg_type(MessageType::MsgSnapshot);
        message.from = 2;
        message.to = 1;
        message.term = 8;
        message.set_snapshot(snap);
        node.step(message).unwrap();
        let mut message = Message::default();
        message.set_msg_type(MessageType::MsgAppend);
        message.from = 2;
        message.to = 1;
        message.term = 8;
        message.index = 50;
        message.log_term = 7;
        message.commit = 52;
        message.set_entries(vec![entry(51, 8), entry(52, 8)].into());
        node.step(message).unwrap();
        let network = RecordingNetwork {
            messages: Mutex::new(Vec::new()),
            path: path.clone(),
        };
        let outcome = on_ready(&mut node, &mut store, &network);
        assert_eq!(outcome.is_err(), failure.is_some());
        if failure.is_none() {
            let (snapshot, committed, _) = outcome.unwrap();
            assert_eq!(snapshot.unwrap().get_metadata().index, 50);
            assert_eq!(
                committed
                    .iter()
                    .map(|entry| entry.index)
                    .collect::<Vec<_>>(),
                vec![51, 52]
            );
        }
        let in_memory = store
            .raft_storage()
            .initial_state()
            .unwrap()
            .hard_state
            .commit;
        let replies = network.messages.lock().unwrap().len();
        drop(node);
        drop(store);
        let reopened = RaftStore::open(&path, &[1, 2, 3]).unwrap();
        let hs = reopened.raft_storage().initial_state().unwrap().hard_state;
        let restored = (
            reopened.snapshot_index(),
            reopened.raft_storage().last_index().unwrap(),
            hs.term,
            hs.vote,
            hs.commit,
        );
        RawNode::new(
            &Config {
                id: 1,
                ..Default::default()
            },
            reopened.raft_storage(),
            &logger,
        )
        .unwrap();
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
        if failure.is_some() {
            assert_eq!(replies, 0, "未落盘的 follower 不得回复复制成功");
            assert_eq!(in_memory, 2, "Ready 失败不得改变持久缓存");
            assert_eq!(
                restored,
                (0, 2, 7, 2, 2),
                "snapshot、entries、term、vote、commit 必须整轮原子回滚"
            );
        } else {
            assert!(replies > 0);
            assert_eq!(in_memory, 52);
            assert_eq!(restored, (50, 52, 8, 0, 52));
        }
    }
}
