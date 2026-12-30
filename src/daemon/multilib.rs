//! 一个 Raft 日志管理多个逻辑库。每个库独立获得多数派许可、PR 隔离和执行线程。
//! 网关也通过同一日志获得有时效的许可，但不接触 SCSI；VIP 不随某个库的可用性撤销。
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    mpsc::{self, Receiver, RecvTimeoutError, Sender},
};
use std::time::{Duration, Instant};

#[cfg(feature = "fdb")]
use crate::managed_catalog::LibraryOnboardRecord;
#[cfg(feature = "fdb")]
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use raft::eraftpb::EntryType;
use raft::{Config, RawNode, StateRole, Storage as _};
use serde_json::{Value, json};
use slog::Drain;

use super::coordinator::{Coordinator, placement};
use super::directory::Directory;
use super::executor::{DeviceProvider, ExecEvent, ExecRequest};
use super::file_service::FileService;
use super::net::{AdminReply, DirectoryFetch, Network, NodeInput};
use super::node::{CoordinationConfig, NodeConfig, SharedStatus, on_ready, publish_status};
use super::raft_store::RaftStore;
use super::state::{Applied, Command, ControlSnapshot, ControlState};
use crate::error::{Result, TapeError};

pub const GATEWAY: &str = "@gateway";

/// Config-independent shared Raft group identifier for FDB-authoritative clusters.
/// Adding physical libraries dynamically never alters this identity.
pub fn fdb_cluster_group(peer_ids: &[u64]) -> String {
    use sha2::{Digest, Sha256};
    let mut ids = peer_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    format!(
        "fdb-cluster:{:x}",
        Sha256::digest(serde_json::to_vec(&ids).expect("peer ids encode"))
    )
}

pub(super) const ATTACH_SHUTDOWN: &str = "节点正在停机，拒绝动态注册带库";

fn invalid(s: impl Into<String>) -> TapeError {
    TapeError::Ltfs(s.into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryConfig {
    pub changer_serial: String,
    pub changer_target_port: Option<String>,
    pub drive_serials: Vec<String>,
}

/// 动态带库挂载钩子事件：由共享 Raft 循环在提交 `RegisterLibrary` 或通过快照追齐时发出。
#[derive(Debug, Clone)]
pub enum LibraryHookEvent {
    /// 新物理带库的 `Command::RegisterLibrary` 日志条目已提交并应用。
    Register(LibraryConfig),
    FcBinding {
        library: LibraryConfig,
        revision: u64,
        index: u64,
    },
    /// 共享 Raft Leader 对缺失的设备探测或机械手执行资格进行有界复核。
    #[cfg(feature = "fdb")]
    NoDeviceCandidate {
        serial: String,
        device: String,
        observation: Arc<DeviceAbsenceObservation>,
        minimum_absence: Duration,
        completion: Sender<()>,
    },
    /// 查询已固定的回收驱动器布局，即使 Leader 本机没有带库执行器。
    #[cfg(feature = "fdb")]
    ReadReclaimPlacement {
        serial: String,
        reply: Sender<ReclaimPlacementReply>,
    },
    #[cfg(feature = "fdb")]
    ReadPendingRegistrations {
        after: Option<String>,
        limit: usize,
        reply: Sender<PendingRegistrationsReply>,
    },
    /// 落后节点通过 `ClusterState::restore` 安装了 Raft 快照，
    /// 需对照 FDB 权威带库清单与快照中恢复的带库作用域补齐本地挂载。
    ReconcileFromSnapshot {
        /// 快照 `controls` 中存在但本节点 `running` 尚未挂载的非 `@` 带库序列号。
        restored_serials: Vec<String>,
        fc_revisions: BTreeMap<String, u64>,
    },
}

#[cfg(feature = "fdb")]
#[derive(Debug)]
pub struct DeviceAbsenceObservation {
    pub(crate) visible: bool,
    pub(crate) active: AtomicBool,
    basis: Mutex<Option<(LibraryOnboardRecord, Instant)>>,
}

#[cfg(feature = "fdb")]
impl DeviceAbsenceObservation {
    pub(crate) fn new(visible: bool) -> Self {
        Self {
            visible,
            active: AtomicBool::new(true),
            basis: Mutex::new(None),
        }
    }

    pub(crate) fn confirms(&self, record: &LibraryOnboardRecord, minimum: Duration) -> bool {
        let mut basis = self.basis.lock().unwrap();
        match basis.as_ref() {
            Some((observed, since)) if observed == record => since.elapsed() >= minimum,
            _ => {
                *basis = Some((record.clone(), Instant::now()));
                false
            }
        }
    }
}

#[cfg(feature = "fdb")]
pub(super) const MAX_ABSENCE_NOTICES: usize = 4;

#[cfg(feature = "fdb")]
type AbsenceNotices = BTreeMap<String, (String, Arc<DeviceAbsenceObservation>, Receiver<()>)>;

#[cfg(feature = "fdb")]
fn publish_absence_notice(
    notices: &mut AbsenceNotices,
    device_absences: &mut BTreeMap<String, DeviceAbsence>,
    hook: &Sender<LibraryHookEvent>,
    now: Instant,
    validity: Duration,
) {
    // Deduplicate per library. Never queue behind another
    // library's slow FC readback; retry the oldest eligible scope.
    notices.retain(|_, (id, observation, done)| {
        if matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            return true;
        }
        if let Some(missing) = device_absences.get_mut(id)
            && Arc::ptr_eq(&missing.observation, observation)
            && !missing.recheck
        {
            missing.next_notice = now + validity * 2;
        }
        false
    });
    if notices.len() < MAX_ABSENCE_NOTICES
        && let Some((id, missing)) = device_absences
            .iter_mut()
            .filter(|(id, m)| {
                now >= m.next_notice
                    && !notices.contains_key(
                        placement::drive_scope_parts(id).map_or(id.as_str(), |(lib, _)| lib),
                    )
            })
            .min_by_key(|(_, m)| m.next_notice)
    {
        missing.recheck = false;
        let (serial, device) = placement::drive_scope_parts(id).unwrap_or((id, id));
        let (completion, done) = mpsc::channel();
        let _ = hook.send(LibraryHookEvent::NoDeviceCandidate {
            serial: serial.to_owned(),
            device: device.to_owned(),
            observation: missing.observation.clone(),
            minimum_absence: validity * 2,
            completion,
        });
        notices.insert(
            serial.to_owned(),
            (id.clone(), missing.observation.clone(), done),
        );
    }
}
#[cfg(all(feature = "fdb", test))]
#[test]
fn pending_probe_deduplicates_one_library_without_starving_another() {
    let now = Instant::now();
    let mut notices = AbsenceNotices::new();
    let (hook, rx) = mpsc::channel();
    let mut missing = BTreeMap::from([("A".into(), DeviceAbsence::new(false, now))]);
    let tick = |notices: &mut AbsenceNotices, missing: &mut BTreeMap<String, DeviceAbsence>| {
        publish_absence_notice(notices, missing, &hook, now, Duration::from_secs(3))
    };
    tick(&mut notices, &mut missing);
    let LibraryHookEvent::NoDeviceCandidate {
        serial, completion, ..
    } = rx.try_recv().unwrap()
    else {
        panic!()
    };
    assert_eq!(serial, "A");
    missing.insert("@drive/A/D".into(), DeviceAbsence::new(false, now));
    missing.insert("B".into(), DeviceAbsence::new(false, now));
    tick(&mut notices, &mut missing);
    assert!(
        matches!(rx.try_recv(),Ok(LibraryHookEvent::NoDeviceCandidate{serial,..}) if serial=="B")
    );
    tick(&mut notices, &mut missing);
    assert!(rx.try_recv().is_err());
    drop(completion);
    tick(&mut notices, &mut missing);
    assert!(
        matches!(rx.try_recv(),Ok(LibraryHookEvent::NoDeviceCandidate{device,..}) if device=="D")
    );
}
#[cfg(feature = "fdb")]
struct DeviceAbsence {
    observation: Arc<DeviceAbsenceObservation>,
    next_notice: Instant,
    recheck: bool,
}

#[cfg(feature = "fdb")]
impl DeviceAbsence {
    fn new(visible: bool, now: Instant) -> Self {
        Self {
            observation: Arc::new(DeviceAbsenceObservation::new(visible)),
            next_notice: now,
            recheck: false,
        }
    }
}

#[cfg(feature = "fdb")]
impl Drop for DeviceAbsence {
    fn drop(&mut self) {
        self.observation.active.store(false, Ordering::Release);
    }
}

#[cfg(feature = "fdb")]
pub type ReclaimPlacementReply = std::result::Result<Option<(String, String)>, String>;

#[cfg(feature = "fdb")]
pub type PendingRegistrationsReply =
    std::result::Result<(Option<String>, Vec<(LibraryConfig, u64)>), PendingRegistrationsError>;

#[cfg(feature = "fdb")]
#[derive(Debug)]
pub enum PendingRegistrationsError {
    Timeout,
    Read(String),
}

#[cfg(feature = "fdb")]
const REGISTRATION_PAGE_SIZE: usize = 16;

#[cfg(feature = "fdb")]
struct OnboardRegistrationPoll {
    term: Option<u64>,
    after: Option<String>,
    limit: usize,
    successful_pages: u8,
    next: Instant,
    pending: Option<(u64, Receiver<PendingRegistrationsReply>)>,
    proposed_through: u64,
}

#[cfg(feature = "fdb")]
impl OnboardRegistrationPoll {
    fn new() -> Self {
        Self {
            term: None,
            after: None,
            limit: REGISTRATION_PAGE_SIZE,
            successful_pages: 0,
            next: Instant::now(),
            pending: None,
            proposed_through: 0,
        }
    }

    fn poll(
        &mut self,
        term: Option<u64>,
        applied: u64,
        hook: &Sender<LibraryHookEvent>,
    ) -> Vec<(LibraryConfig, u64)> {
        let now = Instant::now();
        if self.term != term {
            self.term = term;
            self.after = None;
            self.limit = REGISTRATION_PAGE_SIZE;
            self.successful_pages = 0;
            self.next = now;
            self.proposed_through = 0;
        }
        if let Some((requested_term, reply)) = &self.pending {
            let received = match reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return Vec::new(),
                result => result,
            };
            let current_term = term == Some(*requested_term);
            self.pending = None;
            if current_term {
                match received {
                    Ok(Ok((after, libraries))) => {
                        self.after = after;
                        // Require consecutive successes before probing a larger page.
                        if self.limit < REGISTRATION_PAGE_SIZE {
                            self.successful_pages += 1;
                            if self.successful_pages == 2 {
                                self.limit = (self.limit * 2).min(REGISTRATION_PAGE_SIZE);
                                self.successful_pages = 0;
                            }
                        }
                        if self.after.is_none() {
                            self.next = now + Duration::from_secs(5);
                        }
                        return libraries;
                    }
                    Ok(Err(PendingRegistrationsError::Timeout)) => {
                        self.limit = (self.limit / 2).max(1);
                        log::debug!("读取待登记带库超时，下次每页读取 {} 项", self.limit);
                    }
                    Ok(Err(PendingRegistrationsError::Read(reason))) => {
                        log::debug!("读取待登记带库失败：{reason}");
                    }
                    Err(_) => {}
                }
                self.successful_pages = 0;
            }
        }
        if let Some(term) = term
            && now >= self.next
            && applied >= self.proposed_through
        {
            self.next = now + Duration::from_secs(1);
            let (reply, response) = mpsc::channel();
            if hook
                .send(LibraryHookEvent::ReadPendingRegistrations {
                    after: self.after.clone(),
                    limit: self.limit,
                    reply,
                })
                .is_ok()
            {
                self.pending = Some((term, response));
            }
        }
        Vec::new()
    }
}

#[cfg(all(test, feature = "fdb"))]
#[test]
fn registration_poll_shrinks_timed_out_page_without_skipping_cursor() {
    const LIBRARY_COUNT: usize = 128;
    let (events, reads) = mpsc::channel();
    let mut poll = OnboardRegistrationPoll::new();
    let read_page = |poll: &mut OnboardRegistrationPoll| {
        poll.next = Instant::now();
        assert!(poll.poll(Some(1), 0, &events).is_empty());
        let LibraryHookEvent::ReadPendingRegistrations {
            after,
            limit,
            reply,
        } = reads.try_recv().unwrap()
        else {
            panic!("应读取待登记带库");
        };
        (after, limit, reply)
    };
    let (after, limit, reply) = read_page(&mut poll);
    assert_eq!((after, limit), (None, REGISTRATION_PAGE_SIZE));
    let after_first = format!("{limit:03}");
    reply
        .send(Ok((Some(after_first.clone()), Vec::new())))
        .unwrap();
    assert!(poll.poll(Some(1), 0, &events).is_empty());

    for limit_before in [16, 8, 4, 2, 1, 1] {
        let (after, limit, reply) = read_page(&mut poll);
        assert_eq!(after.as_deref(), Some(after_first.as_str()));
        assert_eq!(limit, limit_before);
        reply.send(Err(PendingRegistrationsError::Timeout)).unwrap();
        assert!(poll.poll(Some(1), 0, &events).is_empty());
    }

    // Resume the first scan at the exact cursor despite the transient timeouts.
    let mut scanned = REGISTRATION_PAGE_SIZE;
    let mut requests = 0;
    while scanned < LIBRARY_COUNT {
        let (after, limit, reply) = read_page(&mut poll);
        assert_eq!(after, Some(format!("{scanned:03}")));
        scanned = (scanned + limit).min(LIBRARY_COUNT);
        let next = (scanned < LIBRARY_COUNT).then(|| format!("{scanned:03}"));
        reply.send(Ok((next, Vec::new()))).unwrap();
        assert!(poll.poll(Some(1), 0, &events).is_empty());
        requests += 1;
    }
    assert!(requests <= 14, "FDB 恢复后，完成本轮扫描用了 {requests} 页");
    assert_eq!(poll.limit, REGISTRATION_PAGE_SIZE);
    assert!(poll.poll(Some(1), 0, &events).is_empty());
    assert!(matches!(reads.try_recv(), Err(mpsc::TryRecvError::Empty)));

    // The last library acquired a pending FC revision after the first scan.
    let last = (
        LibraryConfig {
            changer_serial: format!("LIB-{LIBRARY_COUNT:03}"),
            changer_target_port: Some("0x5000a00000000002".into()),
            drive_serials: vec!["DRV-LAST".into()],
        },
        2,
    );
    for start in (0..LIBRARY_COUNT).step_by(REGISTRATION_PAGE_SIZE) {
        let (after, limit, reply) = read_page(&mut poll);
        assert_eq!(after, (start > 0).then(|| format!("{start:03}")));
        assert_eq!(limit, REGISTRATION_PAGE_SIZE);
        let end = start + limit;
        let (next, candidates) = if end == LIBRARY_COUNT {
            (None, vec![last.clone()])
        } else {
            (Some(format!("{end:03}")), Vec::new())
        };
        reply.send(Ok((next, candidates.clone()))).unwrap();
        assert_eq!(poll.poll(Some(1), 0, &events), candidates);
    }
}

#[cfg(feature = "fdb")]
struct ReclaimPlacementPoll {
    term: Option<u64>,
    next: Instant,
    after: Option<String>,
    refresh_first: BTreeSet<String>,
    checked: BTreeMap<String, Instant>,
    requested: Instant,
    pending: Option<(u64, String, Receiver<ReclaimPlacementReply>)>,
}

#[cfg(feature = "fdb")]
impl ReclaimPlacementPoll {
    fn new(now: Instant) -> Self {
        Self {
            term: None,
            next: now,
            after: None,
            refresh_first: BTreeSet::new(),
            checked: BTreeMap::new(),
            requested: now,
            pending: None,
        }
    }

    fn can_pair(controls: &BTreeMap<String, ControlState>, serial: &str) -> bool {
        if serial.starts_with('@') {
            return false;
        }
        let prefix = format!("@drive/{serial}/");
        controls
            .range(prefix.clone()..)
            .take(2)
            .filter(|(scope, _)| scope.starts_with(&prefix))
            .count()
            == 2
    }

    // Keep the stable placement timer running between polls. Only the
    // actual voluntary migration needs a recent successful FDB observation.
    fn permits_move(
        &self,
        scope: &str,
        controls: &BTreeMap<String, ControlState>,
        now: Instant,
    ) -> bool {
        let Some((serial, _)) = placement::drive_scope_parts(scope) else {
            return true;
        };
        !Self::can_pair(controls, serial)
            || self
                .checked
                .get(serial)
                .is_some_and(|at| now.saturating_duration_since(*at) < Duration::from_secs(2))
    }
    fn invalidate(&mut self, serial: &str) {
        self.checked.remove(serial);
        if self.pending.as_ref().is_some_and(|(_, s, _)| s == serial) {
            self.pending = None;
        }
        self.refresh_first.insert(serial.to_owned());
    }
    fn preserve_unchecked_owners(
        &self,
        controls: &BTreeMap<String, ControlState>,
        input: &mut BTreeMap<String, placement::Library>,
    ) {
        // A draining leader stops polling before relinquishing leadership.
        // Treat every scope as unchecked while polling is suspended.
        // Only constrain voluntary placement. An expired owner is absent
        // from placement_input, so takeover keeps all eligible candidates.
        for (scope, library) in input {
            if let Some(owner) = library.owner
                && library.candidates.contains(&owner)
                && let Some((serial, _)) = placement::drive_scope_parts(scope)
                && !self.checked.contains_key(serial)
                && Self::can_pair(controls, serial)
            {
                library.candidates.retain(|node| *node == owner);
            }
        }
    }

    fn poll(
        &mut self,
        now: Instant,
        leader_term: Option<u64>,
        controls: &BTreeMap<String, ControlState>,
        hook: &Sender<LibraryHookEvent>,
        pairs: &mut BTreeMap<String, (String, String)>,
    ) {
        if self.term != leader_term {
            self.term = leader_term;
            self.checked.clear();
            self.refresh_first.extend(std::mem::take(pairs).into_keys());
            if let Some((_, serial, _)) = self.pending.take() {
                self.refresh_first.insert(serial);
            }
            self.after = None;
            self.next = now;
        }
        if let Some((term, serial, reply)) = &self.pending {
            let result = reply.try_recv();
            if matches!(result, Err(mpsc::TryRecvError::Empty))
                && now.saturating_duration_since(self.requested) < Duration::from_secs(2)
            {
                return;
            }
            self.checked.remove(serial);
            match result {
                Ok(result)
                    if leader_term == Some(*term)
                        && controls.contains_key(serial)
                        && now.saturating_duration_since(self.requested)
                            < Duration::from_secs(2) =>
                {
                    match result {
                        Ok(Some((source, destination))) => {
                            if let (Ok(source), Ok(destination)) = (
                                super::drive::scope(serial, &source),
                                super::drive::scope(serial, &destination),
                            ) && source != destination
                                && controls.contains_key(&source)
                                && controls.contains_key(&destination)
                            {
                                self.checked.insert(serial.clone(), self.requested);
                                pairs.insert(serial.clone(), (source, destination));
                            }
                        }
                        Ok(None) => {
                            self.checked.insert(serial.clone(), self.requested);
                            pairs.remove(serial);
                        }
                        Err(reason) => log::debug!("查询带库 {serial} 的回收布局失败：{reason}"),
                    }
                }
                _ => {}
            }
            self.pending = None;
        }
        let Some(term) = leader_term else { return };
        if now < self.next {
            return;
        }
        self.next = now + Duration::from_secs(1);
        let eligible = |serial: &&String| Self::can_pair(controls, serial);
        let priority = std::iter::from_fn(|| self.refresh_first.pop_first())
            .find(|serial| controls.contains_key(serial) && eligible(&serial));
        let serial = priority.or_else(|| {
            let serial = controls
                .keys()
                .filter(|serial| self.after.as_ref().is_none_or(|after| *serial > after))
                .find(eligible)
                .or_else(|| controls.keys().find(eligible))
                .cloned();
            self.after.clone_from(&serial);
            serial
        });
        if let Some(serial) = serial {
            let (reply, result) = mpsc::channel();
            if hook
                .send(LibraryHookEvent::ReadReclaimPlacement {
                    serial: serial.clone(),
                    reply,
                })
                .is_ok()
            {
                self.requested = now;
                self.pending = Some((term, serial, result));
            }
        }
    }
}

impl LibraryConfig {
    pub fn http_prefix(&self) -> String {
        format!(
            "/libraries/{}",
            crate::client::encode_query(&self.changer_serial)
        )
    }
}

#[derive(Debug, Clone)]
pub struct LibrariesConfig {
    pub default_library: String,
    pub libraries: Vec<LibraryConfig>,
    /// True when libraries are loaded dynamically from FDB (supports 0 libraries and runtime attach).
    dynamic: bool,
    /// 显式离线扩容允许旧快照暂时不含这些新库；正常启动时为空。
    additions: BTreeSet<String>,
    addition_floors: BTreeMap<String, u64>,
    drive_replacements: Vec<DriveReplacement>,
    drive_removals: Vec<DriveRemoval>,
    #[cfg(feature = "fdb")]
    read_drive_libraries: BTreeSet<String>,
    #[cfg(feature = "fdb")]
    drive_recall_libraries: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct DriveReplacement {
    library: String,
    old: String,
    new: String,
}

#[derive(Debug, Clone)]
struct DriveRemoval {
    library: String,
    serial: String,
}

impl LibrariesConfig {
    pub fn parse(value: &Value) -> Result<Self> {
        let default_library = value["default_library"]
            .as_str()
            .ok_or_else(|| invalid("多库配置需要 default_library"))?
            .to_owned();
        let rows = value["libraries"]
            .as_array()
            .ok_or_else(|| invalid("多库配置需要 libraries 数组"))?;
        let mut ids = BTreeSet::new();
        let mut devices = BTreeSet::new();
        let mut libraries = Vec::new();
        for row in rows {
            let changer_serial = row["changer_serial"].as_str().unwrap_or("").to_owned();
            if row.get("id").is_some() {
                return Err(invalid(
                    "不支持带库别名 id；请使用 changer_serial 作为唯一带库标识",
                ));
            }
            let id = changer_serial.clone();
            let changer_target_port = row
                .get("changer_target_port")
                .map(|port| {
                    let port = port
                        .as_str()
                        .ok_or_else(|| invalid("changer_target_port 必须是 FC WWPN 字符串"))?;
                    crate::scsi::inquiry::normalize_fc_target_port(port)
                })
                .transpose()?;
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                || !ids.insert(id.clone())
            {
                return Err(invalid(
                    "带库序列号必须唯一，且仅含 1..64 个字母、数字、- 或 _",
                ));
            }
            let mut drive_serials = row["drive_serials"]
                .as_array()
                .ok_or_else(|| invalid(format!("库 {id} 缺少 drive_serials")))?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("驱动序列号必须是字符串"))
                })
                .collect::<Result<Vec<_>>>()?;
            if changer_serial.trim().is_empty() || drive_serials.is_empty() {
                return Err(invalid(format!("库 {id} 需要换带器和至少一台驱动")));
            }
            drive_serials.sort();
            for serial in std::iter::once(&changer_serial).chain(&drive_serials) {
                if serial.trim().is_empty()
                    || serial.trim() != serial
                    || !devices.insert(serial.clone())
                {
                    return Err(invalid(format!(
                        "设备序列号为空、含首尾空白或跨库重复：{serial}"
                    )));
                }
            }
            libraries.push(LibraryConfig {
                changer_serial,
                changer_target_port,
                drive_serials,
            });
        }
        if !ids.contains(&default_library) {
            return Err(invalid("default_library 必须引用已配置的库"));
        }
        libraries.sort_by(|a, b| a.changer_serial.cmp(&b.changer_serial));
        Ok(Self {
            default_library,
            libraries,
            dynamic: false,
            additions: BTreeSet::new(),
            addition_floors: BTreeMap::new(),
            drive_replacements: Vec::new(),
            drive_removals: Vec::new(),
            #[cfg(feature = "fdb")]
            read_drive_libraries: BTreeSet::new(),
            #[cfg(feature = "fdb")]
            drive_recall_libraries: BTreeSet::new(),
        })
    }

    /// Empty 0-library configuration for FDB-authoritative startup before any
    /// physical library has been onboarded.
    pub fn empty() -> Self {
        Self {
            default_library: String::new(),
            libraries: Vec::new(),
            dynamic: true,
            additions: BTreeSet::new(),
            addition_floors: BTreeMap::new(),
            drive_replacements: Vec::new(),
            drive_removals: Vec::new(),
            #[cfg(feature = "fdb")]
            read_drive_libraries: BTreeSet::new(),
            #[cfg(feature = "fdb")]
            drive_recall_libraries: BTreeSet::new(),
        }
    }

    /// Build a dynamic FDB-authoritative configuration from 0 or more managed
    /// physical libraries (each automatically enabled for drive-level HA).
    #[cfg(feature = "fdb")]
    pub fn from_managed(libraries: Vec<LibraryConfig>) -> Result<Self> {
        let mut cfg = Self::empty();
        for library in libraries {
            cfg.register_library(library)?;
        }
        Ok(cfg)
    }

    pub fn is_dynamic(&self) -> bool {
        self.dynamic
    }

    /// Dynamically register a newly onboarded physical library into this config.
    /// Idempotent when the same `changer_serial` is already present with matching devices.
    pub fn register_library(&mut self, mut library: LibraryConfig) -> Result<()> {
        if library.changer_serial.is_empty()
            || library.changer_serial.len() > 64
            || !library
                .changer_serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || library.drive_serials.is_empty()
        {
            return Err(invalid(
                "动态注册带库需要有效的换带器与至少一台驱动器序列号",
            ));
        }
        library.drive_serials.sort();
        library.drive_serials.dedup();
        if let Some(existing) = self.resolve_library(&library.changer_serial) {
            if existing == &library {
                return Ok(());
            }
            return Err(invalid(format!(
                "带库 {} 已注册且设备范围不同",
                library.changer_serial
            )));
        }
        let serial = library.changer_serial.clone();
        self.libraries.push(library);
        self.libraries
            .sort_by(|a, b| a.changer_serial.cmp(&b.changer_serial));
        #[cfg(feature = "fdb")]
        {
            let lib = self.resolve_library(&serial).expect("just inserted");
            for drive in &lib.drive_serials {
                super::drive::scope(&serial, drive)?;
            }
            self.read_drive_libraries.insert(serial.clone());
            self.drive_recall_libraries.insert(serial);
        }
        #[cfg(not(feature = "fdb"))]
        let _ = serial;
        Ok(())
    }

    pub fn resolve_library(&self, selector: &str) -> Option<&LibraryConfig> {
        self.libraries.iter().find(|l| l.changer_serial == selector)
    }

    /// Enable isolated already-loaded drive readers. The runtime for this
    /// physical library is replaced by per-drive runtimes. A live migration
    /// from a cluster with device owners requires the offline cutover protocol.
    #[cfg(feature = "fdb")]
    pub fn with_loaded_drive_readers(mut self, serial: &str) -> Result<Self> {
        let library = self
            .resolve_library(serial)
            .ok_or_else(|| invalid("未配置驱动器读取带库"))?;
        for drive in &library.drive_serials {
            super::drive::scope(serial, drive)?;
        }
        self.read_drive_libraries.insert(serial.into());
        Ok(self)
    }

    /// Install a dedicated changer runtime beside the per-drive readers.
    #[cfg(feature = "fdb")]
    pub fn with_drive_recalls(mut self, serial: &str) -> Result<Self> {
        self = self.with_loaded_drive_readers(serial)?;
        self.drive_recall_libraries.insert(serial.into());
        Ok(self)
    }

    fn uses_changer_runtime(&self, serial: &str) -> bool {
        #[cfg(feature = "fdb")]
        {
            self.drive_recall_libraries.contains(serial)
        }
        #[cfg(not(feature = "fdb"))]
        {
            let _ = serial;
            false
        }
    }

    fn uses_loaded_drive_readers(&self, serial: &str) -> bool {
        #[cfg(feature = "fdb")]
        {
            self.read_drive_libraries.contains(serial)
        }
        #[cfg(not(feature = "fdb"))]
        {
            let _ = serial;
            false
        }
    }

    pub fn value(&self) -> Value {
        json!({"default_library":self.default_library,"libraries":self.libraries.iter().map(|l| {
            let mut row = json!({"changer_serial":l.changer_serial,"drive_serials":l.drive_serials});
            if let Some(port) = &l.changer_target_port {
                row["changer_target_port"] = json!(port);
            }
            row
        }).collect::<Vec<_>>()})
    }

    /// 默认库沿用原单库文件，其余库的文件按稳定 id 隔离。
    pub fn library_dir(&self, root: &Path, id: &str) -> PathBuf {
        if id == self.default_library {
            root.to_path_buf()
        } else {
            root.join("libraries").join(id)
        }
    }
}

pub(super) fn encode_command(library: &str, command: &Command) -> Vec<u8> {
    let command: Value = serde_json::from_slice(&command.encode()).expect("命令编码为 JSON");
    serde_json::to_vec(&json!({"cluster_version":2,"library":library,"command":command})).unwrap()
}

fn decode_command(data: &[u8], default: &str) -> Result<(String, Command)> {
    let value: Value =
        serde_json::from_slice(data).map_err(|e| invalid(format!("日志不是有效 JSON：{e}")))?;
    if value.get("cluster_version").is_some() {
        if value["cluster_version"] != 2 {
            return Err(invalid("不支持的多库日志版本"));
        }
        let scope = value["library"]
            .as_str()
            .ok_or_else(|| invalid("日志缺少库标识"))?;
        let command = Command::decode(&serde_json::to_vec(&value["command"]).unwrap())
            .ok_or_else(|| invalid("多库日志命令无法解析"))?;
        Ok((scope.to_owned(), command))
    } else {
        Command::decode(data)
            .map(|c| (default.to_owned(), c))
            .ok_or_else(|| invalid("旧日志命令无法解析"))
    }
}

#[derive(Clone)]
struct ClusterState {
    default_library: String,
    dynamic: bool,
    controls: BTreeMap<String, ControlState>,
    onboard_fc_revisions: BTreeMap<String, u64>,
    drive_replacements: Vec<DriveReplacement>,
    drive_removals: Vec<DriveRemoval>,
}

impl ClusterState {
    fn new(config: &LibrariesConfig) -> Self {
        let controls: BTreeMap<_, _> = config
            .libraries
            .iter()
            .map(|l| (l.changer_serial.clone(), ControlState::default()))
            .chain(std::iter::once((GATEWAY.into(), ControlState::default())))
            .collect();
        #[cfg(feature = "fdb")]
        let controls = {
            let mut controls = controls;
            for library in config
                .libraries
                .iter()
                .filter(|l| config.uses_loaded_drive_readers(&l.changer_serial))
            {
                for drive in &library.drive_serials {
                    let scope = super::drive::scope(&library.changer_serial, drive)
                        .expect("已验证驱动器作用域");
                    controls.insert(scope, ControlState::default());
                }
            }
            controls
        };
        Self {
            default_library: config.default_library.clone(),
            dynamic: config.dynamic,
            controls,
            onboard_fc_revisions: BTreeMap::new(),
            drive_replacements: config.drive_replacements.clone(),
            drive_removals: config.drive_removals.clone(),
        }
    }
    fn reconcile_drive_replacements(&mut self, library: &str) -> Result<()> {
        let Some(control) = self.controls.get_mut(library) else {
            return Ok(());
        };
        if control.catalog_frozen_index.is_some() {
            return Ok(());
        }
        for replacement in self
            .drive_replacements
            .iter()
            .filter(|r| r.library == library)
        {
            if let Some(drives) = control
                .management
                .get_mut("drives")
                .and_then(Value::as_object_mut)
                && let Some(previous) = drives.remove(&replacement.old)
            {
                let current = drives
                    .entry(replacement.new.clone())
                    .or_insert_with(|| json!({}));
                let (Some(current), Some(previous)) =
                    (current.as_object_mut(), previous.as_object())
                else {
                    return Err(invalid("驱动策略损坏，无法完成离线更换"));
                };
                // 回放旧日志时同一驱动的多次策略更新依次覆盖对应字段。
                current.extend(previous.clone());
            }
            let old_inventory = control.management["inventory"]["drives"]
                .as_array()
                .is_some_and(|drives| {
                    drives
                        .iter()
                        .any(|d| d["serial"].as_str() == Some(replacement.old.as_str()))
                });
            if old_inventory && control.management.is_object() {
                control.management["inventory"] = Value::Null;
            }
        }
        for removal in self.drive_removals.iter().filter(|r| r.library == library) {
            if let Some(drives) = control
                .management
                .get_mut("drives")
                .and_then(Value::as_object_mut)
            {
                drives.remove(&removal.serial);
            }
            let old_inventory = control.management["inventory"]["drives"]
                .as_array()
                .is_some_and(|drives| {
                    drives
                        .iter()
                        .any(|d| d["serial"].as_str() == Some(removal.serial.as_str()))
                });
            if old_inventory && control.management.is_object() {
                control.management["inventory"] = Value::Null;
            }
            if let Some(tasks) = control
                .management
                .get_mut("tasks")
                .and_then(Value::as_object_mut)
            {
                for task in tasks.values_mut() {
                    if task["request"]["resource"] == "drives"
                        && task["request"]["target"] == removal.serial
                        && (task["state"] == "queued" || task["state"] == "running")
                    {
                        task["state"] = json!("indeterminate");
                        task["result"] = json!({"reason":"驱动已从配置移除；任务未继续执行"});
                    }
                }
            }
        }
        Ok(())
    }
    fn snapshot(&self, source: u64, index: u64) -> Vec<u8> {
        let controls: BTreeMap<_, Value> = self
            .controls
            .iter()
            .map(|(id, control)| {
                (
                    id.clone(),
                    serde_json::from_slice(
                        &ControlSnapshot {
                            control: control.clone(),
                            source,
                            directory_index: index,
                        }
                        .encode(),
                    )
                    .unwrap(),
                )
            })
            .collect();
        serde_json::to_vec(&json!({"cluster_version":2,"default_library":self.default_library,"source":source,"directory_index":index,"controls":controls,"onboard_fc_revisions":self.onboard_fc_revisions})).unwrap()
    }
    fn restore(config: &LibrariesConfig, data: &[u8]) -> Result<(Self, u64, u64)> {
        let value: Value =
            serde_json::from_slice(data).map_err(|e| invalid(format!("控制快照损坏：{e}")))?;
        if value.get("cluster_version").is_none() {
            let legacy =
                ControlSnapshot::decode(data).ok_or_else(|| invalid("旧控制快照无法解析"))?;
            let default = config
                .libraries
                .iter()
                .find(|l| l.changer_serial == config.default_library)
                .unwrap();
            if let Some(serial) = legacy.control.management["inventory"]["library_serial"].as_str()
                && serial != default.changer_serial
            {
                return Err(invalid("默认库设备与旧库存身份不一致，拒绝迁移"));
            }
            let mut state = Self::new(config);
            // 旧 VIP 占用必须保留至原节点确认撤址，不能因升级清空。
            state.controls.get_mut(GATEWAY).unwrap().vips = legacy.control.vips.clone();
            state.controls.get_mut(GATEWAY).unwrap().executor = legacy.control.executor.clone();
            state
                .controls
                .insert(config.default_library.clone(), legacy.control);
            state.reconcile_drive_replacements(&config.default_library)?;
            return Ok((state, legacy.source, legacy.directory_index));
        }
        if value["cluster_version"] != 2 || value["default_library"] != config.default_library {
            return Err(invalid("控制快照版本或默认库不匹配"));
        }
        let rows = value["controls"]
            .as_object()
            .ok_or_else(|| invalid("控制快照缺少分库状态"))?;
        let directory_index = value["directory_index"]
            .as_u64()
            .ok_or_else(|| invalid("快照缺少目录索引"))?;
        let mut state = Self::new(config);
        if let Some(revisions) = value.get("onboard_fc_revisions") {
            state.onboard_fc_revisions = serde_json::from_value(revisions.clone())
                .map_err(|_| invalid("控制快照中的 FC 切换代次无效"))?;
        }
        let expected: BTreeSet<_> = state.controls.keys().cloned().collect();
        let actual: BTreeSet<_> = rows.keys().cloned().collect();
        let missing: BTreeSet<_> = expected.difference(&actual).cloned().collect();
        #[cfg(feature = "fdb")]
        let missing = {
            let mut missing = missing;
            for library in config.libraries.iter().filter(|library| {
                config.uses_changer_runtime(&library.changer_serial)
                    && rows.contains_key(&library.changer_serial)
            }) {
                let drives = library
                    .drive_serials
                    .iter()
                    .map(|drive| {
                        super::drive::scope(&library.changer_serial, drive)
                            .expect("已验证驱动器作用域")
                    })
                    .collect::<Vec<_>>();
                // 整库快照在离线启用驱动器级模式前生成，尚无该库的任何驱动器状态。
                // 已有部分作用域时仍拒绝缺失，避免丢弃已建立的驱动器状态。
                if drives.iter().all(|scope| missing.contains(scope)) {
                    for scope in drives {
                        missing.remove(&scope);
                    }
                }
            }
            missing
        };
        if !config.dynamic
            && (!actual.is_subset(&expected)
                || missing.iter().any(|id| {
                    config
                        .addition_floors
                        .get(id)
                        .is_none_or(|floor| directory_index > *floor)
                }))
        {
            return Err(invalid("快照与配置的库集合不匹配"));
        }
        for (id, row) in rows {
            state.controls.insert(
                id.clone(),
                ControlSnapshot::decode(&serde_json::to_vec(row).unwrap())
                    .ok_or_else(|| invalid(format!("库 {id} 的控制快照损坏")))?
                    .control,
            );
            state.reconcile_drive_replacements(id)?;
        }
        Ok((
            state,
            value["source"]
                .as_u64()
                .ok_or_else(|| invalid("快照缺少 source"))?,
            directory_index,
        ))
    }
}

pub struct LibraryRuntime {
    pub id: String,
    pub group: String,
    pub drives: usize,
    pub directory_file: Option<PathBuf>,
    pub exec: Sender<ExecRequest>,
    pub status: SharedStatus,
}

impl std::fmt::Debug for LibraryRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibraryRuntime")
            .field("id", &self.id)
            .field("group", &self.group)
            .field("drives", &self.drives)
            .finish()
    }
}

/// 把现有 HTTP/执行输入绑定到库，不允许调用方影响另一库。
pub fn scoped_sender(
    library: String,
    target: Sender<NodeInput>,
) -> std::io::Result<Sender<NodeInput>> {
    #[cfg(test)]
    if FAIL_SCOPED_SENDER.with(|scope| {
        let mut scope = scope.borrow_mut();
        if scope.as_deref() == Some(library.as_str()) {
            scope.take();
            true
        } else {
            false
        }
    }) {
        return Err(std::io::Error::other("注入设备事件转发线程创建失败"));
    }
    let (tx, rx) = mpsc::channel();
    let name = format!("ltfsd-forward-{library}");
    std::thread::Builder::new().name(name).spawn(move || {
        for event in rx {
            if target
                .send(NodeInput::Library {
                    library: library.clone(),
                    event: Box::new(event),
                })
                .is_err()
            {
                break;
            }
        }
    })?;
    Ok(tx)
}

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_SCOPED_SENDER: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "fdb")]
pub(super) fn wait_actor_ready(
    initialized: Receiver<std::io::Result<()>>,
    actor: std::thread::JoinHandle<()>,
) -> Result<std::thread::JoinHandle<()>> {
    let ready = initialized
        .recv()
        .unwrap_or_else(|_| Err(std::io::Error::other("设备执行器在完成初始化前已退出")));
    match ready {
        Ok(()) => Ok(actor),
        Err(error) => {
            let _ = actor.join();
            Err(error.into())
        }
    }
}

#[cfg(feature = "fdb")]
pub(super) struct DeviceProbe {
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "fdb")]
impl DeviceProbe {
    pub(super) fn spawn(
        name: String,
        run: impl FnOnce(Arc<std::sync::atomic::AtomicBool>) + Send + 'static,
    ) -> std::io::Result<Self> {
        #[cfg(test)]
        if let Some((_, failed)) = FAIL_DEVICE_PROBE
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(target, _)| target == &name)
        {
            failed.store(true, std::sync::atomic::Ordering::Release);
            return Err(std::io::Error::other("模拟设备探测线程创建失败"));
        }
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = stop.clone();
        let worker = std::thread::Builder::new()
            .name(name)
            .spawn(move || run(signal))?;
        Ok(Self {
            stop,
            worker: Some(worker),
        })
    }
}

#[cfg(all(test, feature = "fdb"))]
pub(super) static FAIL_DEVICE_PROBE: std::sync::Mutex<
    Option<(String, Arc<std::sync::atomic::AtomicBool>)>,
> = std::sync::Mutex::new(None);

#[cfg(feature = "fdb")]
impl Drop for DeviceProbe {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

/// 入口候选仅要求网络资格；其隔离/恢复步骤没有设备副作用。
// 一个虚拟资格槽复用已有候选协议；不会作为物理驱动对外报告。
pub struct GatewayProvider;
impl DeviceProvider for GatewayProvider {
    fn open_all(&self) -> Result<Vec<super::executor::ManagedDevice>> {
        Ok(Vec::new())
    }
    fn probe(&self) -> Result<usize> {
        Ok(0)
    }
}

pub fn run_gateway(
    provider: Box<dyn DeviceProvider>,
    rx: Receiver<ExecRequest>,
    events: Sender<ExecEvent>,
    files: Arc<FileService>,
) {
    let mut next = Instant::now();
    loop {
        if Instant::now() >= next {
            let _ = events.send(ExecEvent::Capability {
                drives: 1,
                eligible: provider.probe().is_ok(),
            });
            next = Instant::now() + Duration::from_millis(500);
        }
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(ExecRequest::AttachPermission { permission }) => files.set_permission(permission),
            Ok(ExecRequest::Takeover { round }) => {
                let _ = events.send(ExecEvent::Fenced { round });
            }
            Ok(ExecRequest::Recover { round }) => {
                let _ = events.send(ExecEvent::Serving {
                    round,
                    summary: "统一 HTTP 入口就绪".into(),
                });
            }
            Ok(ExecRequest::Shutdown { done }) => {
                if let Some(done) = done {
                    let _ = done.send(());
                }
                break;
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

struct Running {
    runtime: LibraryRuntime,
    coordinator: Coordinator,
    directory: Option<Directory>,
    catalog_job: Option<Receiver<Result<Directory>>>,
    directory_queue: VecDeque<(u64, Command, Applied)>,
    cfg: NodeConfig,
    local: String,
    last_status: String,
}

struct SnapshotJob {
    index: u64,
    control: Vec<u8>,
    result: Receiver<Result<BTreeMap<String, Directory>>>,
}

fn start_snapshot(
    path: PathBuf,
    running: &mut BTreeMap<String, Running>,
    index: u64,
    control: Vec<u8>,
) -> SnapshotJob {
    let directories: BTreeMap<_, _> = running
        .iter_mut()
        .filter_map(|(id, r)| r.directory.take().map(|d| (id.clone(), d)))
        .collect();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = write_bundle_refs(
            &path,
            directories.iter().map(|(id, d)| (id.as_str(), d)),
            index,
        )
        .map(|_| directories);
        let _ = tx.send(result);
    });
    SnapshotJob {
        index,
        control,
        result: rx,
    }
}

fn bulk_catalog(command: &Command, outcome: &Applied) -> bool {
    match (command, outcome) {
        (Command::ExecutorReport { command, .. }, Applied::Reported(inner)) => {
            bulk_catalog(command, inner)
        }
        (Command::TapeCommitted { parts, files, .. }, Applied::CatalogCommitted) => {
            *parts > 1 || *files > 4096
        }
        _ => false,
    }
}

fn apply_directory(r: &mut Running, index: u64, command: Command, outcome: Applied) -> Result<()> {
    let Some(mut directory) = r.directory.take() else {
        r.directory_queue.push_back((index, command, outcome));
        return Ok(());
    };
    if bulk_catalog(&command, &outcome) {
        let (tx, rx) = mpsc::channel();
        r.catalog_job = Some(rx);
        std::thread::spawn(move || {
            let result = directory
                .apply(index, &command, &outcome)
                .map(|_| directory);
            let _ = tx.send(result);
        });
    } else {
        directory.apply(index, &command, &outcome)?;
        r.directory = Some(directory);
    }
    Ok(())
}

fn directory_idle(r: &Running) -> bool {
    r.runtime.directory_file.is_none() || (r.directory.is_some() && r.directory_queue.is_empty())
}

fn poll_directories(running: &mut BTreeMap<String, Running>) -> Result<()> {
    for r in running.values_mut() {
        if let Some(job) = &r.catalog_job {
            match job.try_recv() {
                Ok(result) => {
                    r.directory = Some(result?);
                    r.catalog_job = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => return Err(invalid("目录合并线程退出")),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        // 有界批量追齐：只放行一条会被持续到达的 Raft 条目永久追平，导致队列无法清空。
        let until = Instant::now() + Duration::from_millis(10);
        for _ in 0..32 {
            if r.directory.is_none() {
                break;
            }
            let Some((index, command, outcome)) = r.directory_queue.pop_front() else {
                break;
            };
            apply_directory(r, index, command, outcome)?;
            if Instant::now() >= until {
                break;
            }
        }
    }
    Ok(())
}

/// 原子批量附加一组带库执行器：先在临时列表完成配置校验、实例号分配和协调器构建，
/// 仅当全部成功时才一次性写入 `config`、`state.controls` 与 `running`，避免部分插入
/// 导致失败时遗留无设备锁运行的执行器。
#[allow(clippy::too_many_arguments)]
fn attach_runtimes_batch(
    config: &mut LibrariesConfig,
    cfg: &NodeConfig,
    state: &mut ClusterState,
    running: &mut BTreeMap<String, Running>,
    library: LibraryConfig,
    added: Vec<LibraryRuntime>,
    wake: &Sender<NodeInput>,
    reserve_instances: impl FnOnce(usize) -> Result<std::ops::RangeInclusive<u64>>,
) -> Result<()> {
    let mut next_config = config.clone();
    next_config.register_library(library)?;
    let validity = cfg
        .coordination
        .as_ref()
        .ok_or_else(|| invalid("多库需要执行许可配置"))?
        .validity;

    let mut seen_ids = std::collections::HashSet::with_capacity(added.len());
    for runtime in &added {
        if !seen_ids.insert(runtime.id.as_str()) {
            return Err(invalid(format!(
                "批量附加包含重复执行器作用域 {}",
                runtime.id
            )));
        }
    }

    let count = added
        .iter()
        .filter(|runtime| !running.contains_key(&runtime.id))
        .count();
    let mut instances = if count == 0 {
        None
    } else {
        Some(reserve_instances(count)?)
    };
    let mut staged: Vec<(String, Running)> = Vec::with_capacity(added.len());
    for runtime in added {
        if running.contains_key(&runtime.id) {
            continue;
        }
        let coordination = CoordinationConfig {
            group: runtime.group.clone(),
            validity,
        };
        let mut coordinator = Coordinator::new(
            cfg.id,
            instances
                .as_mut()
                .and_then(Iterator::next)
                .ok_or_else(|| invalid("执行实例号批次不足"))?,
            coordination.clone(),
            cfg.cooldown,
            &runtime.exec,
        )?;
        coordinator.set_scope(
            runtime.id.clone(),
            next_config.uses_changer_runtime(&runtime.id),
        );
        let mut local_cfg = cfg.clone();
        local_cfg.coordination = Some(coordination);
        local_cfg.drives = runtime.drives;
        local_cfg.directory_file = runtime.directory_file.clone();
        local_cfg.status_file = None;
        let id = runtime.id.clone();
        staged.push((
            id,
            Running {
                runtime,
                coordinator,
                directory: None,
                catalog_job: None,
                directory_queue: VecDeque::new(),
                cfg: local_cfg,
                local: "启动中".into(),
                last_status: String::new(),
            },
        ));
    }

    *config = next_config;
    for (id, entry) in staged {
        entry.coordinator.set_activity_waker(wake.clone());
        state.controls.entry(id.clone()).or_default();
        running.insert(id, entry);
    }
    Ok(())
}

/// 单一 Raft 循环；每库独立 Coordinator 和 ReadIndex 上下文。所有快照一起覆盖同一全局索引。
#[allow(clippy::too_many_arguments)]
pub fn run(
    cfg: NodeConfig,
    config: LibrariesConfig,
    store: RaftStore,
    net: Box<dyn Network>,
    fetcher: Option<Arc<dyn DirectoryFetch>>,
    self_tx: Sender<NodeInput>,
    inbox: Receiver<NodeInput>,
    runtimes: Vec<LibraryRuntime>,
) -> Result<()> {
    run_with_library_hook(
        cfg, config, store, net, fetcher, self_tx, inbox, runtimes, None,
    )
}

/// 支持动态在线纳管的单一 Raft 循环；当共享 Raft 提交 `Command::RegisterLibrary` 或
/// 通过快照追齐时，向 `on_register_library` 发送事件以驱动本节点动态挂载执行器与路由。
#[allow(clippy::too_many_arguments)]
pub fn run_with_library_hook(
    cfg: NodeConfig,
    mut config: LibrariesConfig,
    mut store: RaftStore,
    net: Box<dyn Network>,
    fetcher: Option<Arc<dyn DirectoryFetch>>,
    self_tx: Sender<NodeInput>,
    inbox: Receiver<NodeInput>,
    runtimes: Vec<LibraryRuntime>,
    on_register_library: Option<Sender<LibraryHookEvent>>,
) -> Result<()> {
    let raft_cfg = Config {
        id: cfg.id,
        election_tick: cfg.election_ticks,
        heartbeat_tick: cfg.heartbeat_ticks,
        check_quorum: true,
        pre_vote: true,
        ..Default::default()
    };
    raft_cfg.validate().map_err(|e| invalid(e.to_string()))?;
    let logger = slog::Logger::root(slog_stdlog::StdLog.fuse(), slog::o!());
    let storage = store.raft_storage();
    let mut node =
        RawNode::new(&raft_cfg, storage.clone(), &logger).map_err(|e| invalid(e.to_string()))?;
    let mut applied = store.snapshot_index();
    let (mut state, source, directory_index) = match store.loaded_snapshot() {
        Some(s) => ClusterState::restore(&config, s.get_data())?,
        None => (ClusterState::new(&config), 0, 0),
    };
    let legacy_snapshot = store.loaded_snapshot().is_some_and(|s| {
        serde_json::from_slice::<Value>(s.get_data())
            .is_ok_and(|v| v.get("cluster_version").is_none())
    });
    let snapshot_additions: BTreeSet<String> = store
        .loaded_snapshot()
        .and_then(|s| serde_json::from_slice::<Value>(s.get_data()).ok())
        .and_then(|v| v["controls"].as_object().cloned())
        .map(|controls| {
            config
                .additions
                .iter()
                .filter(|id| !controls.contains_key(id.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // 未能本地挂载的设备仍参与集群调度。本机没有执行器或执行许可。
    #[cfg(feature = "fdb")]
    let mut device_absences = BTreeMap::<String, DeviceAbsence>::new();
    #[cfg(feature = "fdb")]
    let mut notices = AbsenceNotices::new();
    let mut remote_schedulers = BTreeMap::<String, Coordinator>::new();
    let validity = cfg
        .coordination
        .as_ref()
        .map(|coordination| coordination.validity);
    let mut running = BTreeMap::new();
    for runtime in runtimes {
        let coordination = CoordinationConfig {
            group: runtime.group.clone(),
            validity: cfg
                .coordination
                .as_ref()
                .ok_or_else(|| invalid("多库需要执行许可配置"))?
                .validity,
        };
        let mut coordinator = Coordinator::new(
            cfg.id,
            store.next_instance()?,
            coordination.clone(),
            cfg.cooldown,
            &runtime.exec,
        )?;
        coordinator.set_scope(runtime.id.clone(), config.uses_changer_runtime(&runtime.id));
        coordinator.set_activity_waker(self_tx.clone());
        let mut directory = runtime
            .directory_file
            .as_deref()
            .map(Directory::open)
            .transpose()?;
        if legacy_snapshot
            && runtime.id != config.default_library
            && let Some(d) = directory.as_mut()
        {
            d.apply(
                applied,
                &Command::Takeover { node: 0, term: 0 },
                &Applied::Nothing,
            )?;
        }
        let mut local_cfg = cfg.clone();
        local_cfg.coordination = Some(coordination);
        local_cfg.drives = runtime.drives;
        local_cfg.directory_file = runtime.directory_file.clone();
        local_cfg.status_file = None;
        running.insert(
            runtime.id.clone(),
            Running {
                runtime,
                coordinator,
                directory,
                catalog_job: None,
                directory_queue: VecDeque::new(),
                cfg: local_cfg,
                local: "启动中".into(),
                last_status: String::new(),
            },
        );
    }
    let expected_running: BTreeSet<_> = state
        .controls
        .keys()
        .filter(|id| !config.uses_loaded_drive_readers(id) || config.uses_changer_runtime(id))
        .collect();
    if !config.dynamic && running.keys().collect::<BTreeSet<_>>() != expected_running {
        return Err(invalid("运行时与配置库集合不一致"));
    }
    if legacy_snapshot
        && running
            .get(&config.default_library)
            .and_then(|r| r.directory.as_ref())
            .is_some_and(|d| d.applied_index() >= directory_index)
    {
        // 本机旧目录已齐全；新库起始为空，之后统一按全局索引推进。
        advance_directories(&mut running, directory_index)?;
    }
    if !snapshot_additions.is_empty()
        && running
            .iter()
            .filter(|(id, _)| !snapshot_additions.contains(*id))
            .all(|(_, r)| {
                r.directory
                    .as_ref()
                    .is_none_or(|d| d.applied_index() >= directory_index)
            })
    {
        for id in &snapshot_additions {
            if let Some(d) = running.get_mut(id).and_then(|r| r.directory.as_mut()) {
                d.apply(
                    directory_index,
                    &Command::Takeover { node: 0, term: 0 },
                    &Applied::Nothing,
                )?;
            }
        }
    }
    let behind = running
        .values()
        .filter_map(|r| r.directory.as_ref())
        .any(|d| d.applied_index() < directory_index);
    let mut directory_floor = running
        .values()
        .filter_map(|r| r.directory.as_ref().map(Directory::applied_index))
        .max()
        .unwrap_or(0);
    let mut pending = behind.then(|| (source, directory_index, applied, state.clone()));
    let mut fetching = false;
    let mut next_fetch = Instant::now();
    let mut next_tick = Instant::now() + cfg.tick;
    let mut waiters: HashMap<u64, Sender<AdminReply>> = HashMap::new();
    let mut placement_plan = placement::Plan::default();
    #[cfg(feature = "fdb")]
    let mut reclaim_placements = BTreeMap::new();
    #[cfg(feature = "fdb")]
    let mut reclaim_placement_poll = ReclaimPlacementPoll::new(Instant::now());
    #[cfg(feature = "fdb")]
    let mut onboard_registration_poll = OnboardRegistrationPoll::new();
    let mut request_id = 0u64;
    let mut shutdown: Option<(Instant, Vec<Receiver<()>>)> = None;
    let mut shutdown_vips = super::vip::ShutdownVips::default();
    let mut snapshot_job: Option<SnapshotJob> = None;
    let mut deferred_directory = None;
    loop {
        if let Some(job) = snapshot_job.as_ref() {
            match job.result.try_recv() {
                Ok(result) => {
                    for (id, directory) in result? {
                        running.get_mut(&id).unwrap().directory = Some(directory);
                    }
                    let job = snapshot_job.take().unwrap();
                    // 若期间安装了更新的控制快照，旧的后台结果只归还连接，不再压缩日志。
                    if job.index > store.snapshot_index() {
                        let snapshot = store.build_snapshot(job.index, job.control)?;
                        store.compact_to(&snapshot)?;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => return Err(invalid("目录快照线程退出")),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        poll_directories(&mut running)?;
        if let Some((deadline, receivers)) = &shutdown {
            let done = receivers
                .iter()
                .all(|r| !matches!(r.try_recv(), Err(mpsc::TryRecvError::Empty)));
            let held =
                shutdown_vips.pending(cfg.id, node.raft.leader_id, &state.controls[GATEWAY].vips);
            if done && !held && running.values().all(directory_idle) {
                if state.controls[GATEWAY].vips.values().any(|record| {
                    record
                        .holder
                        .as_ref()
                        .is_some_and(|holder| holder.node == cfg.id)
                }) {
                    log::info!("本机 VIP 已确认撤址；当前无 Leader，保留未提交的占用记录后退出");
                }
                return Ok(());
            }
            if Instant::now() >= *deadline {
                log::warn!(
                    "等待设备、目录任务或 VIP 撤址确认超过 {:?}，保留未确认状态后退出",
                    cfg.shutdown_grace
                );
                return Ok(());
            }
        }
        let deferred_ready = deferred_directory.is_some()
            && snapshot_job.is_none()
            && running.values().all(directory_idle);
        let input = if deferred_ready {
            deferred_directory.take().map(NodeInput::Directory)
        } else {
            match inbox.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
                Ok(input) => Some(input),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Err(invalid("多库输入通道关闭")),
            }
        };
        let (scope, event) = match input {
            Some(NodeInput::Library { library, event }) => (library, Some(*event)),
            event => (GATEWAY.to_owned(), event),
        };
        match event {
            Some(NodeInput::Shutdown) => {
                if shutdown.is_none() {
                    let mut done = Vec::new();
                    for r in running.values() {
                        r.runtime
                            .status
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .shutting_down = true;
                        let (tx, rx) = mpsc::channel();
                        let _ = r
                            .runtime
                            .exec
                            .send(ExecRequest::Shutdown { done: Some(tx) });
                        done.push(rx);
                    }
                    shutdown = Some((Instant::now() + cfg.shutdown_grace, done));
                }
            }
            Some(NodeInput::Raft(m)) => {
                if scope == GATEWAY {
                    if node.raft.state == StateRole::Leader
                        && let Some((scope, check)) =
                            super::coordinator::BusyDriveCheck::from_read_index(&m, cfg.id)
                        && let Some((scheduler, control)) = running
                            .get_mut(scope)
                            .map(|r| &mut r.coordinator)
                            .or_else(|| remote_schedulers.get_mut(scope))
                            .zip(state.controls.get(scope))
                    {
                        scheduler.observe_busy_drive_check(
                            check,
                            control,
                            node.raft.term,
                            Instant::now(),
                        );
                    }
                    let _ = node.step(*m);
                }
            }
            #[cfg(feature = "fdb")]
            Some(NodeInput::Exec(ExecEvent::ReclaimPlacement(pair))) => {
                if config.dynamic
                    && on_register_library.is_some()
                    && ReclaimPlacementPoll::can_pair(&state.controls, &scope)
                {
                    reclaim_placement_poll.invalidate(&scope);
                }
                if (!config.dynamic || on_register_library.is_none())
                    && config
                        .libraries
                        .iter()
                        .any(|library| library.changer_serial == scope)
                {
                    if let Some((source, destination)) = pair {
                        reclaim_placements.insert(
                            scope.clone(),
                            (
                                super::drive::scope(&scope, &source)?,
                                super::drive::scope(&scope, &destination)?,
                            ),
                        );
                    } else {
                        reclaim_placements.remove(&scope);
                    }
                }
            }
            Some(NodeInput::Exec(event)) => {
                let Some(r) = running.get_mut(&scope) else {
                    if config.dynamic {
                        log::debug!("忽略尚未挂载动态运行时的早期事件：{scope}");
                        continue;
                    }
                    return Err(invalid(format!("未知事件库 {scope}")));
                };
                r.coordinator
                    .event(event, &mut node, &state.controls[&scope], &mut r.local);
            }
            Some(NodeInput::Vip(command)) => {
                let valid = match &command {
                    Command::VipAcquire { node, .. } => *node == cfg.id && shutdown.is_none(),
                    Command::VipRelease { node, .. } => *node == cfg.id,
                    _ => false,
                };
                if scope == GATEWAY && valid {
                    shutdown_vips.observe(cfg.id, &state.controls[GATEWAY].vips, &command);
                    let _ = node.propose(vec![], encode_command(GATEWAY, &command));
                }
            }
            Some(NodeInput::Admin { cmd, reply }) => {
                let is_register_library = matches!(cmd, Command::RegisterLibrary { .. });
                let reject = if is_register_library {
                    if scope != GATEWAY || !config.dynamic {
                        Some("动态带库注册仅支持在动态集群网关作用域提交".into())
                    } else if shutdown.is_some() {
                        Some("节点正在停机".into())
                    } else {
                        None
                    }
                } else if scope.starts_with('@') || !running.contains_key(&scope) {
                    Some("管理命令需要明确的已配置带库".into())
                } else if matches!(cmd, Command::VipAcquire { .. } | Command::VipRelease { .. }) {
                    Some("禁止通过管理入口提交 VIP 命令".into())
                } else if shutdown.is_some() {
                    Some("节点正在停机".into())
                } else if matches!(cmd, Command::TapeReclaim { .. })
                    && state.controls[&scope]
                        .executor
                        .as_ref()
                        .and_then(|e| state.controls[&scope].candidates.get(&e.node))
                        .is_none_or(|c| c.drives < 2)
                {
                    Some("回收需要目标库 owner 的两台驱动器".into())
                } else {
                    None
                };
                if let Some(reason) = reject {
                    let _ = reply.send(AdminReply::Rejected(reason));
                } else if node.raft.state != StateRole::Leader {
                    let _ = reply.send(AdminReply::NotLeader(node.raft.leader_id));
                } else {
                    request_id += 1;
                    match node.propose(
                        request_id.to_be_bytes().to_vec(),
                        encode_command(&scope, &cmd),
                    ) {
                        Ok(()) => {
                            waiters.insert(request_id, reply);
                        }
                        Err(e) => {
                            let _ = reply.send(AdminReply::Rejected(e.to_string()));
                        }
                    }
                }
            }
            Some(NodeInput::Directory(result))
                if snapshot_job.is_some() || !running.values().all(directory_idle) =>
            {
                deferred_directory = Some(result);
            }
            Some(NodeInput::Directory(result)) => {
                fetching = false;
                next_fetch = Instant::now() + Duration::from_secs(1);
                if let (Ok((reported, file)), Some((_, want, at, base))) =
                    (result, pending.as_ref())
                {
                    let index = verified_bundle_index(&file, reported, *want)?;
                    install_bundle(&file, &mut running, index, &config.addition_floors)?;
                    directory_floor = index;
                    let entries = storage
                        .entries(
                            at + 1,
                            applied + 1,
                            None,
                            raft::GetEntriesContext::empty(false),
                        )
                        .map_err(|e| invalid(e.to_string()))?;
                    let mut shadow = base.clone();
                    for entry in entries {
                        if entry.get_entry_type() == EntryType::EntryNormal
                            && !entry.data.is_empty()
                        {
                            apply_entry(&mut shadow, &mut running, entry.index, &entry.data, true)?;
                        }
                    }
                    // 空 Raft 条目也必须推进各目录索引。
                    advance_directories(&mut running, applied)?;
                    pending = None;
                    log::info!(
                        "多库目录快照已装入：报告索引 {reported}，文件索引 {index}，本地应用索引 {applied}"
                    );
                }
            }
            Some(NodeInput::AttachRuntimes {
                library,
                fc_revision,
                runtimes: added,
                reply,
            }) => {
                let result = if shutdown.is_some() {
                    Err(invalid(ATTACH_SHUTDOWN))
                } else if state
                    .onboard_fc_revisions
                    .get(&library.changer_serial)
                    .copied()
                    .unwrap_or_default()
                    != fc_revision
                {
                    Err(invalid(
                        "设备运行时的 FC 绑定代次与本机已应用的 Raft 代次不同",
                    ))
                } else {
                    attach_runtimes_batch(
                        &mut config,
                        &cfg,
                        &mut state,
                        &mut running,
                        library,
                        added,
                        &self_tx,
                        |count| store.reserve_instances(count),
                    )
                };
                let _ = reply.send(result);
            }
            Some(NodeInput::Library { .. }) => return Err(invalid("禁止嵌套带库事件")),
            Some(NodeInput::ActivityReady) | None => {}
        }
        if Instant::now() >= next_tick {
            node.tick();
            next_tick = Instant::now() + cfg.tick;
        }
        if node.raft.state != StateRole::Leader {
            waiters.clear();
        }
        for (id, worker) in &mut running {
            if let Some(previous) = remote_schedulers.remove(id) {
                worker.coordinator.inherit_scheduler(previous);
                // Raft may have applied another sequence after the remote
                // scheduler observed candidates during the previous tick.
                let idle = directory_idle(worker);
                worker.coordinator.observe(&state.controls[id], idle);
            }
        }
        remote_schedulers.retain(|id, _| state.controls.contains_key(id));
        if config.dynamic
            && let Some(validity) = validity
        {
            for (id, control) in &state.controls {
                if id == GATEWAY || running.contains_key(id) {
                    continue;
                }
                let scheduler = remote_schedulers.entry(id.clone()).or_insert_with(|| {
                    let mut scheduler = Coordinator::scheduler(
                        cfg.id,
                        0,
                        CoordinationConfig {
                            group: id.clone(),
                            validity,
                        },
                        cfg.cooldown,
                    );
                    // A dynamic leader can coordinate the physical library
                    // before its local actor has been attached.
                    scheduler.set_scope(
                        id.clone(),
                        config.uses_changer_runtime(id)
                            || (cfg!(feature = "fdb") && !id.starts_with('@')),
                    );
                    scheduler
                });
                scheduler.observe(control, true);
            }
        }
        let coordinators = running
            .iter()
            .filter(|(id, _)| id.as_str() != GATEWAY)
            .map(|(id, r)| (id, &r.coordinator))
            .chain(remote_schedulers.iter());
        #[allow(unused_mut)]
        let mut placement_input: BTreeMap<_, _> = coordinators
            .clone()
            .map(|(id, coordinator)| (id.clone(), coordinator.placement_input(&state.controls[id])))
            .collect();
        #[cfg(feature = "fdb")]
        if let (Some(hook), Some(validity)) = (&on_register_library, validity) {
            if node.raft.state == StateRole::Leader && shutdown.is_none() {
                let now = Instant::now();
                device_absences.retain(|id, _| placement_input.contains_key(id));
                for (id, coordinator) in coordinators {
                    let control = &state.controls[id];
                    if control.executor.is_some() || !placement_input[id].candidates.is_empty() {
                        device_absences.remove(id);
                        continue;
                    }
                    let visible = coordinator.has_visible_device(control, now);
                    if visible && placement::drive_scope_parts(id).is_some() {
                        device_absences.remove(id);
                        continue;
                    }
                    // A changer that answers inquiry can still fail DVCID or PR
                    // checks. Keep the FC probe when all executor candidates are absent.
                    let missing = device_absences
                        .entry(id.clone())
                        .or_insert_with(|| DeviceAbsence::new(visible, now));
                    if missing.observation.visible != visible {
                        *missing = DeviceAbsence::new(visible, now);
                    }
                }
                publish_absence_notice(&mut notices, &mut device_absences, hook, now, validity);
            } else {
                device_absences.clear();
            }
        }
        #[cfg(feature = "fdb")]
        if config.dynamic
            && let Some(hook) = &on_register_library
        {
            let term = (node.raft.state == StateRole::Leader && shutdown.is_none())
                .then_some(node.raft.term);
            for (library, revision) in onboard_registration_poll.poll(term, applied, hook) {
                let cmd = if revision == 0 {
                    Command::RegisterLibrary {
                        changer_serial: library.changer_serial,
                        changer_target_port: library.changer_target_port,
                        drive_serials: library.drive_serials,
                    }
                } else {
                    let Some(port) = library.changer_target_port else {
                        continue;
                    };
                    Command::OnboardFcBinding {
                        changer_serial: library.changer_serial,
                        changer_target_port: port,
                        drive_serials: library.drive_serials,
                        revision,
                    }
                };
                if node.propose(vec![], encode_command(GATEWAY, &cmd)).is_ok() {
                    onboard_registration_poll.proposed_through = node.raft.raft_log.last_index();
                }
            }
            reclaim_placement_poll.poll(
                Instant::now(),
                term,
                &state.controls,
                hook,
                &mut reclaim_placements,
            );
            reclaim_placement_poll.preserve_unchecked_owners(&state.controls, &mut placement_input);
        }
        #[cfg(feature = "fdb")]
        let pairs = reclaim_placements.values().cloned().collect();
        #[cfg(not(feature = "fdb"))]
        let pairs = Vec::new();
        let plan = placement_plan.resolve(placement_input, pairs);
        for (id, r) in &mut running {
            if id != GATEWAY {
                #[cfg(feature = "fdb")]
                {
                    r.coordinator.reclaim_check_pending = on_register_library.is_some()
                        && !reclaim_placement_poll.permits_move(
                            id,
                            &state.controls,
                            Instant::now(),
                        );
                }
                r.coordinator.set_placement(
                    plan.get(id)
                        .map(|node| (*node, state.controls[id].candidates[node].instance)),
                );
            }
            // `tick` may send Recover immediately. Publish the frozen source
            // index it used before the executor can consume that request.
            r.runtime
                .status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .catalog_frozen_index = state.controls[id].catalog_frozen_index;
            r.coordinator.set_catalog_ready(directory_idle(r));
            r.coordinator.tick(
                &mut node,
                &state.controls[id],
                pending.is_none() && applied >= directory_floor,
                &r.runtime.exec,
                &mut r.local,
            );
        }
        for (id, scheduler) in &mut remote_schedulers {
            let control = &state.controls[id];
            #[cfg(feature = "fdb")]
            {
                scheduler.reclaim_check_pending = on_register_library.is_some()
                    && !reclaim_placement_poll.permits_move(id, &state.controls, Instant::now());
            }
            scheduler.set_placement(
                plan.get(id)
                    .map(|node| (*node, control.candidates[node].instance)),
            );
            scheduler.schedule(
                &mut node,
                control,
                pending.is_none() && applied >= directory_floor,
            );
        }
        let (snapshot, entries, reads) = on_ready(&mut node, &mut store, net.as_ref())?;
        if let Some(snapshot) = snapshot {
            applied = snapshot.get_metadata().index;
            let (new_state, source, index) = ClusterState::restore(&config, snapshot.get_data())?;
            state = new_state;
            // FDB/control-only runtimes have no local directory bundle to fetch.
            // Waiting for one would permanently block ReadIndex permissions
            // after snapshot catchup, even though the control state is applied.
            let needs_directory = running.values().any(|r| r.runtime.directory_file.is_some());
            pending = needs_directory.then(|| (source, index, applied, state.clone()));
            if !needs_directory {
                directory_floor = applied;
            }
            for r in running.values() {
                let _ = r.runtime.exec.send(ExecRequest::Stop {
                    round: None,
                    reason: if needs_directory {
                        "等待分库目录快照"
                    } else {
                        "控制快照已更新，重新确认执行轮次"
                    }
                    .into(),
                });
            }
            if let Some(hook) = on_register_library.as_ref()
                && config.dynamic
            {
                let restored_serials = missing_library_serials(&state, &running);
                let _ = hook.send(LibraryHookEvent::ReconcileFromSnapshot {
                    restored_serials,
                    fc_revisions: state.onboard_fc_revisions.clone(),
                });
            }
        }
        for entry in entries {
            if entry.get_entry_type() != EntryType::EntryNormal || entry.data.is_empty() {
                applied = applied.max(entry.index);
                continue;
            }
            let outcome = apply_entry(
                &mut state,
                &mut running,
                entry.index,
                &entry.data,
                pending.is_none(),
            )?;
            if let Some(hook) = on_register_library.as_ref()
                && let Ok((
                    _,
                    Command::RegisterLibrary {
                        changer_serial,
                        changer_target_port,
                        drive_serials,
                    },
                )) = decode_command(&entry.data, &state.default_library)
            {
                // Recheck promptly on manual resume, without dropping a
                // valid observation when the same registration is replayed.
                #[cfg(feature = "fdb")]
                if let Some(missing) = device_absences.get_mut(&changer_serial) {
                    missing.next_notice = Instant::now();
                    missing.recheck = true;
                }
                let _ = hook.send(LibraryHookEvent::Register(LibraryConfig {
                    changer_serial,
                    changer_target_port,
                    drive_serials,
                }));
            }
            if let Some(hook) = on_register_library.as_ref()
                && !matches!(outcome, Applied::CatalogRejected)
                && let Ok((
                    _,
                    Command::OnboardFcBinding {
                        changer_serial,
                        changer_target_port,
                        drive_serials,
                        revision,
                    },
                )) = decode_command(&entry.data, &state.default_library)
            {
                #[cfg(feature = "fdb")]
                device_absences.retain(|id, _| {
                    id != &changer_serial
                        && !placement::drive_scope_parts(id)
                            .is_some_and(|(serial, _)| serial == changer_serial)
                });
                let _ = hook.send(LibraryHookEvent::FcBinding {
                    library: LibraryConfig {
                        changer_serial,
                        changer_target_port: Some(changer_target_port),
                        drive_serials,
                    },
                    revision,
                    index: entry.index,
                });
            }
            applied = applied.max(entry.index);
            if let Ok(bytes) = <[u8; 8]>::try_from(entry.context.as_ref())
                && let Some(reply) = waiters.remove(&u64::from_be_bytes(bytes))
            {
                let response = match outcome {
                    Applied::Admin(Ok(v)) => AdminReply::Ok(v),
                    Applied::Admin(Err(e)) => AdminReply::Rejected(e),
                    Applied::CatalogRejected => {
                        AdminReply::Rejected("旧目录已暂停或冻结，拒绝新的变更".into())
                    }
                    _ => AdminReply::Ok("已应用".into()),
                };
                let _ = reply.send(response);
            }
        }
        if pending.is_none() {
            advance_directories(&mut running, applied)?;
        }
        // 确认已恢复/应用的全局控制位置；异步目录 job/queue/fetch 仍由独立屏障控制，
        // 不将控制 applied 当作各目录已完成的水位。
        node.advance_apply_to(applied);
        for (id, r) in &mut running {
            let idle = directory_idle(r);
            r.coordinator.observe(&state.controls[id], idle);
            r.runtime
                .status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .catalog_pending = r.catalog_job.is_some()
                || r.directory_queue
                    .iter()
                    .any(|(_, command, outcome)| bulk_catalog(command, outcome));
            r.coordinator.confirm(
                reads.clone(),
                &node,
                &state.controls[id],
                applied,
                pending.is_none() && applied >= directory_floor,
            );
            publish_status(
                &r.cfg,
                &node,
                &state.controls[id],
                &r.local,
                &None,
                &r.runtime.status,
                &mut r.last_status,
            );
        }
        if let Some(path) = &cfg.status_file {
            let text = json!({"id":cfg.id,"role":format!("{:?}",node.raft.state),"term":node.raft.term,"leader":node.raft.leader_id,"applied_index":applied,"default_library":config.default_library,"vips":state.controls[GATEWAY].vips.iter().map(|(a,r)|json!({"address":a.to_string(),"token":r.token,"holder":r.holder.as_ref().map(|h|json!({"node":h.node,"round":h.round}))})).collect::<Vec<_>>(),"libraries":running.iter().filter(|(id,_)|id.as_str()!=GATEWAY).map(|(id,r)| { let s = r.runtime.status.lock().unwrap_or_else(|e| e.into_inner()); (id.clone(),json!({"executor":s.executor.as_ref().map(|e|json!({"node":e.node,"round":e.round,"fenced":e.fenced})),"executor_ready":s.executor_ready,"catalog_quiesce_index":s.catalog_quiesce_index,"catalog_frozen_index":s.catalog_frozen_index,"local":s.local})) }).collect::<BTreeMap<_,_>>()});
            let tmp = path.with_extension("tmp");
            if std::fs::write(&tmp, text.to_string()).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
        let asked = storage.wanted().is_some_and(|want| applied >= want);
        if pending.is_none()
            && snapshot_job.is_none()
            && running.values().all(directory_idle)
            && applied >= directory_floor
            && applied > store.snapshot_index()
            && (store.due(&cfg.snapshot) || asked)
        {
            let control = state.snapshot(cfg.id, applied);
            if let Some(live) = &cfg.directory_file {
                snapshot_job = Some(start_snapshot(
                    Directory::snapshot_path(live),
                    &mut running,
                    applied,
                    control,
                ));
            } else {
                let snapshot = store.build_snapshot(applied, control)?;
                store.compact_to(&snapshot)?;
            }
        }
        if let Some((source, want, _, _)) = pending.as_ref()
            && !fetching
            && Instant::now() >= next_fetch
            && let (Some(fetcher), Some(live)) = (fetcher.as_ref(), cfg.directory_file.as_ref())
        {
            fetching = true;
            let (fetcher, tx, dest, source, want) = (
                fetcher.clone(),
                self_tx.clone(),
                Directory::incoming_path(live),
                *source,
                *want,
            );
            std::thread::spawn(move || {
                let result = fetcher
                    .fetch(source, want, &dest)
                    .map(|index| (index, dest))
                    .map_err(|e| e.to_string());
                let _ = tx.send(NodeInput::Directory(result));
            });
        }
    }
}

fn missing_library_serials(
    state: &ClusterState,
    running: &BTreeMap<String, Running>,
) -> Vec<String> {
    state
        .controls
        .keys()
        .filter(|id| !id.starts_with('@') && !running.contains_key(*id))
        .cloned()
        .collect()
}

fn apply_entry(
    state: &mut ClusterState,
    running: &mut BTreeMap<String, Running>,
    index: u64,
    data: &[u8],
    write: bool,
) -> Result<Applied> {
    let (scope, command) = decode_command(data, &state.default_library)?;
    if let Command::OnboardFcBinding {
        changer_serial,
        revision,
        ..
    } = &command
    {
        let Some(control) = state
            .controls
            .get_mut(changer_serial)
            .filter(|_| state.dynamic && scope == GATEWAY && *revision != 0)
        else {
            return Ok(Applied::CatalogRejected);
        };
        let applied = state
            .onboard_fc_revisions
            .entry(changer_serial.clone())
            .or_default();
        if *revision < *applied {
            return Ok(Applied::CatalogRejected);
        }
        if *revision > *applied {
            *applied = *revision;
            if let Some(old) = control.executor.take()
                && let Some(runtime) = running.get(changer_serial)
            {
                let _ = runtime.runtime.exec.send(ExecRequest::Stop {
                    round: Some(old.round),
                    reason: "已应用带库 FC 控制端口切换".into(),
                });
            }
        }
        return Ok(Applied::Nothing);
    }
    let control = if state.dynamic {
        state.controls.entry(scope.clone()).or_default()
    } else {
        state
            .controls
            .get_mut(&scope)
            .ok_or_else(|| invalid(format!("日志引用未配置的库 {scope}")))?
    };
    let outcome = control.apply(index, &command);
    if state.dynamic
        && let Command::RegisterLibrary {
            changer_serial,
            drive_serials,
            ..
        } = &command
    {
        state.controls.entry(changer_serial.clone()).or_default();
        #[cfg(feature = "fdb")]
        for drive in drive_serials {
            if let Ok(drive_scope) = super::drive::scope(changer_serial, drive) {
                state.controls.entry(drive_scope).or_default();
            }
        }
        #[cfg(not(feature = "fdb"))]
        let _ = drive_serials;
    }
    state.reconcile_drive_replacements(&scope)?;
    if write
        && let Some(r) = running
            .get_mut(&scope)
            .filter(|r| r.runtime.directory_file.is_some())
    {
        if r.directory_queue.is_empty() {
            apply_directory(r, index, command.clone(), outcome.clone())?;
        } else {
            r.directory_queue
                .push_back((index, command.clone(), outcome.clone()));
        }
    }
    // 历史 Acquire 必须由旧设备 owner 状态验证；网关 owner 是独立状态。
    // 直接拿新网关验证会丢掉快照之后提交的旧 VIP 撤址屏障。
    if scope == state.default_library
        && !matches!(outcome, Applied::CatalogRejected)
        && matches!(
            command,
            Command::VipAcquire { .. } | Command::VipRelease { .. }
        )
        && serde_json::from_slice::<Value>(data)
            .expect("日志 JSON 已解码")
            .get("cluster_version")
            .is_none()
    {
        let vips = state.controls[&scope].vips.clone();
        state.controls.get_mut(GATEWAY).unwrap().vips = vips;
    }
    Ok(outcome)
}

fn advance_directories(running: &mut BTreeMap<String, Running>, index: u64) -> Result<()> {
    for r in running.values_mut() {
        if r.directory_queue.is_empty()
            && let Some(d) = r.directory.as_mut()
        {
            d.apply(
                index,
                &Command::Takeover { node: 0, term: 0 },
                &Applied::Nothing,
            )?;
        }
    }
    Ok(())
}

/// 仅在内存回放控制链；空 Running、write=false，沿用正式 codec/apply 与重映射语义。
pub(crate) fn readonly_control_replay(
    config: &LibrariesConfig,
    snapshot_data: &[u8],
    entries: &[(u64, Vec<u8>)],
) -> Result<(u64, u64, BTreeMap<String, ControlState>)> {
    let (mut state, source, directory_index) = ClusterState::restore(config, snapshot_data)?;
    let mut running = BTreeMap::<String, Running>::new();
    for (index, data) in entries {
        apply_entry(&mut state, &mut running, *index, data, false)?;
    }
    debug_assert!(running.is_empty());
    Ok((source, directory_index, state.controls))
}

#[cfg(test)]
fn write_bundle(path: &Path, running: &BTreeMap<String, Running>, index: u64) -> Result<()> {
    write_bundle_refs(
        path,
        running
            .iter()
            .filter_map(|(id, r)| r.directory.as_ref().map(|d| (id.as_str(), d))),
        index,
    )
}

fn write_bundle_refs<'a>(
    path: &Path,
    directories: impl Iterator<Item = (&'a str, &'a Directory)>,
    index: u64,
) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut db = rusqlite::Connection::open(&tmp).map_err(|e| invalid(e.to_string()))?;
    db.execute_batch("CREATE TABLE meta(k TEXT PRIMARY KEY,v INTEGER NOT NULL); CREATE TABLE libraries(id TEXT NOT NULL,part INTEGER NOT NULL,data BLOB NOT NULL,PRIMARY KEY(id,part));").map_err(|e| invalid(e.to_string()))?;
    let tx = db.transaction().map_err(|e| invalid(e.to_string()))?;
    for (id, d) in directories {
        if d.applied_index() != index {
            return Err(invalid("分库目录与全局快照索引不一致"));
        }
        let part = path.with_extension(format!("{id}.part"));
        d.write_snapshot(&part)?;
        let mut file = std::fs::File::open(&part)?;
        let mut buffer = vec![0u8; 1 << 20];
        let mut sequence = 0u64;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            tx.execute(
                "INSERT INTO libraries VALUES(?1,?2,?3)",
                rusqlite::params![id, sequence, &buffer[..n]],
            )
            .map_err(|e| invalid(e.to_string()))?;
            sequence += 1;
        }
        std::fs::remove_file(part)?;
    }
    tx.execute("INSERT INTO meta VALUES('applied_index',?1)", [index])
        .map_err(|e| invalid(e.to_string()))?;
    tx.commit().map_err(|e| invalid(e.to_string()))?;
    drop(db);
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// 传输线程读索引后，源节点可能原子替换快照文件。校验和保证了接收文件完整，
/// 实际安装必须使用该文件自己的索引；绝不把新目录按旧索引解除服务屏障。
fn verified_bundle_index(path: &Path, reported: u64, minimum: u64) -> Result<u64> {
    let actual = Directory::applied_index_of(path)?;
    if actual < reported || actual < minimum {
        return Err(invalid("目录快照实际索引落后于传输头或控制快照"));
    }
    Ok(actual)
}

fn install_bundle(
    path: &Path,
    running: &mut BTreeMap<String, Running>,
    index: u64,
    additions: &BTreeMap<String, u64>,
) -> Result<()> {
    let db =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| invalid(e.to_string()))?;
    let mut stmt = db
        .prepare("SELECT DISTINCT id FROM libraries ORDER BY id")
        .map_err(|e| invalid(e.to_string()))?;
    let ids: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .map_err(|e| invalid(e.to_string()))?
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| invalid(e.to_string()))?;
    let expected: BTreeSet<String> = running
        .iter()
        .filter(|(_, r)| r.directory.is_some())
        .map(|(id, _)| id.clone())
        .collect();
    let actual: BTreeSet<String> = ids.iter().cloned().collect();
    let missing: BTreeSet<String> = expected.difference(&actual).cloned().collect();
    if !actual.is_subset(&expected)
        || missing
            .iter()
            .any(|id| additions.get(id).is_none_or(|floor| index > *floor))
    {
        return Err(invalid("目录快照包的库集合不匹配"));
    }
    // 先验证全部内容，再更换任一库；每次只缓存一个分片，不把整个集群目录读入内存。
    let mut parts = Vec::new();
    for id in ids {
        let live = running[&id].runtime.directory_file.as_ref().unwrap();
        let part = Directory::incoming_path(live);
        let mut file = std::fs::File::create(&part)?;
        let mut stmt = db
            .prepare("SELECT part,data FROM libraries WHERE id=?1 ORDER BY part")
            .map_err(|e| invalid(e.to_string()))?;
        let chunks = stmt
            .query_map([&id], |row| {
                Ok((row.get::<_, u64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| invalid(e.to_string()))?;
        for (expected, chunk) in chunks.enumerate() {
            let (sequence, bytes) = chunk.map_err(|e| invalid(e.to_string()))?;
            if sequence != expected as u64 || bytes.is_empty() || bytes.len() > 1 << 20 {
                return Err(invalid("目录快照分片缺失或长度异常"));
            }
            file.write_all(&bytes)?;
        }
        file.sync_all()?;
        drop(file);
        if Directory::applied_index_of(&part)? != index {
            return Err(invalid("分库目录快照索引不一致"));
        }
        parts.push((id, part));
    }
    for id in missing {
        let live = running[&id].runtime.directory_file.as_ref().unwrap();
        let part = Directory::incoming_path(live);
        let mut empty = Directory::open(Path::new(":memory:"))?;
        empty.apply(
            index,
            &Command::Takeover { node: 0, term: 0 },
            &Applied::Nothing,
        )?;
        empty.write_snapshot(&part)?;
        parts.push((id, part));
    }
    for (id, part) in parts {
        let r = running.get_mut(&id).unwrap();
        drop(r.directory.take());
        r.directory = Some(Directory::install(
            r.runtime.directory_file.as_ref().unwrap(),
            &part,
            index,
        )?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::node::RaftNodeStatus;
    use super::super::raft_store::SnapshotPolicy;
    use super::*;
    use crate::ltfs::index_projection::VolumePathRecord;
    use std::sync::Mutex;
    fn config() -> LibrariesConfig {
        LibrariesConfig::parse(&json!({"default_library":"a","libraries":[{"changer_serial":"b","drive_serials":["db"]},{"changer_serial":"a","drive_serials":["da"]}]})).unwrap()
    }
    struct ApplyNetwork;
    impl Network for ApplyNetwork {
        fn send(&self, _: raft::eraftpb::Message) {}
    }

    fn ready_apply_node(
        root: &Path,
        commands: &[Vec<u8>],
        applied: u64,
    ) -> (
        RaftStore,
        RawNode<super::super::raft_store::RaftStorageView>,
    ) {
        std::fs::create_dir_all(root).unwrap();
        let mut store = RaftStore::open(&root.join("raft.db"), &[1, 2, 3]).unwrap();
        let entries: Vec<_> = commands
            .iter()
            .enumerate()
            .map(|(i, data)| raft::eraftpb::Entry {
                index: i as u64 + 1,
                term: 7,
                data: data.clone().into(),
                ..Default::default()
            })
            .collect();
        store.append(&entries).unwrap();
        store
            .set_hardstate(&raft::eraftpb::HardState {
                term: 7,
                vote: 2,
                commit: entries.len() as u64,
                ..Default::default()
            })
            .unwrap();
        let node = RawNode::new(
            &Config {
                id: 1,
                applied,
                ..Default::default()
            },
            store.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        (store, node)
    }

    #[test]
    fn ready_apply_waits_for_multilib_controls_and_directories() {
        let root = std::env::temp_dir().join(format!("multilib-apply-{}", uuid::Uuid::new_v4()));
        let commands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|id| {
                encode_command(
                    id,
                    &Command::PoolCreate {
                        uuid: id.into(),
                        name: id.into(),
                        file_limit: 100,
                    },
                )
            })
            .collect();
        let (mut store, mut node) = ready_apply_node(&root, &commands, 0);
        let mut state = ClusterState::new(&config());
        let mut running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        let (_, entries, _) = on_ready(&mut node, &mut store, &ApplyNetwork).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            node.raft.raft_log.applied, 0,
            "多库 Ready 不得提前确认控制应用"
        );
        let mut applied = 0;
        for entry in entries {
            apply_entry(&mut state, &mut running, entry.index, &entry.data, true).unwrap();
            applied = entry.index;
            assert!(node.raft.raft_log.applied < applied);
        }
        advance_directories(&mut running, applied).unwrap();
        node.advance_apply_to(applied);
        assert_eq!(node.raft.raft_log.applied, 2);
        for r in running.values() {
            assert_eq!(r.directory.as_ref().unwrap().applied_index(), 2);
            assert_eq!(r.directory.as_ref().unwrap().pools().unwrap().len(), 1);
        }
        drop((running, node, store));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ready_apply_multilib_snapshot_does_not_claim_directory_catchup() {
        let root =
            std::env::temp_dir().join(format!("multilib-snapshot-apply-{}", uuid::Uuid::new_v4()));
        let (mut store, mut node) = ready_apply_node(&root, &[], 0);
        let state = ClusterState::new(&config());
        let mut snapshot = raft::eraftpb::Snapshot::default();
        snapshot.mut_metadata().index = 50;
        snapshot.mut_metadata().term = 7;
        snapshot
            .mut_metadata()
            .set_conf_state(raft::eraftpb::ConfState::from((vec![1, 2, 3], vec![])));
        snapshot.set_data(state.snapshot(2, 50).into());
        let mut message = raft::eraftpb::Message {
            msg_type: raft::eraftpb::MessageType::MsgSnapshot,
            from: 2,
            to: 1,
            term: 8,
            ..Default::default()
        };
        message.set_snapshot(snapshot);
        node.step(message).unwrap();
        let (snapshot, entries, _) = on_ready(&mut node, &mut store, &ApplyNetwork).unwrap();
        assert!(entries.is_empty());
        assert_eq!(node.raft.raft_log.applied, 0, "多库控制快照须先恢复再确认");
        let snapshot = snapshot.unwrap();
        let (_, source, directory_index) =
            ClusterState::restore(&config(), snapshot.get_data()).unwrap();
        let running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        let pending = Some((source, directory_index));
        node.advance_apply_to(snapshot.get_metadata().index);
        assert_eq!(node.raft.raft_log.applied, 50);
        assert_eq!(pending, Some((2, 50)));
        assert!(
            running
                .values()
                .all(|r| r.directory.as_ref().unwrap().applied_index() == 0)
        );
        drop((running, node, store));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ready_apply_multilib_tracks_control_separately_from_a_blocked_catalog_job() {
        let root =
            std::env::temp_dir().join(format!("multilib-job-apply-{}", uuid::Uuid::new_v4()));
        let commands = vec![
            encode_command(
                "b",
                &Command::PoolCreate {
                    uuid: "p".into(),
                    name: "p".into(),
                    file_limit: 100,
                },
            ),
            encode_command(
                "b",
                &Command::TapeAssign {
                    barcode: "T".into(),
                    pool: "p".into(),
                },
            ),
            encode_command(
                "b",
                &Command::CatalogPart {
                    barcode: "T".into(),
                    generation: 1,
                    part: 0,
                    files: (0..4097)
                        .map(|i| VolumePathRecord {
                            path: format!("/{i}"),
                            length: 1,
                            sha256: String::new(),
                            version: (0, 0),
                            deleted: false,
                            metadata: json!({}),
                        })
                        .collect(),
                },
            ),
        ];
        let (mut store, mut node) = ready_apply_node(&root, &commands, 3);
        let mut state = ClusterState::new(&config());
        let mut running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        for (i, data) in commands.iter().enumerate() {
            apply_entry(&mut state, &mut running, i as u64 + 1, data, true).unwrap();
        }
        let blocker = rusqlite::Connection::open(root.join("b.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let commands = [
            encode_command(
                "b",
                &Command::TapeCommitted {
                    barcode: "T".into(),
                    volume_uuid: "v".into(),
                    generation: 1,
                    files: 4097,
                    bytes_used: 4097,
                    bytes_written: 4097,
                    parts: 1,
                    full: true,
                },
            ),
            encode_command(
                "b",
                &Command::PoolCreate {
                    uuid: "queued".into(),
                    name: "queued".into(),
                    file_limit: 100,
                },
            ),
            encode_command(
                "a",
                &Command::PoolCreate {
                    uuid: "other".into(),
                    name: "other".into(),
                    file_limit: 100,
                },
            ),
        ];
        let mut message = raft::eraftpb::Message {
            msg_type: raft::eraftpb::MessageType::MsgAppend,
            from: 2,
            to: 1,
            term: 8,
            index: 3,
            log_term: 7,
            commit: 6,
            ..Default::default()
        };
        message.set_entries(
            commands
                .into_iter()
                .enumerate()
                .map(|(i, data)| raft::eraftpb::Entry {
                    index: i as u64 + 4,
                    term: 8,
                    data: data.into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>()
                .into(),
        );
        node.step(message).unwrap();
        let (_, entries, _) = on_ready(&mut node, &mut store, &ApplyNetwork).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            node.raft.raft_log.applied, 3,
            "后台目录任务不能让 Ready 提前确认控制应用"
        );
        for entry in entries {
            apply_entry(&mut state, &mut running, entry.index, &entry.data, true).unwrap();
        }
        advance_directories(&mut running, 6).unwrap();
        node.advance_apply_to(6);
        assert_eq!(node.raft.raft_log.applied, 6);
        assert_eq!(state.controls["b"].applied_index, 5);
        assert_eq!(state.controls["a"].applied_index, 6);
        assert!(running["b"].catalog_job.is_some());
        assert!(!directory_idle(&running["b"]));
        assert_eq!(Directory::applied_index_of(&root.join("b.db")).unwrap(), 3);
        assert_eq!(running["a"].directory.as_ref().unwrap().applied_index(), 6);
        blocker.execute_batch("COMMIT").unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !running.values().all(directory_idle) {
            poll_directories(&mut running).unwrap();
            advance_directories(&mut running, 6).unwrap();
            assert!(Instant::now() < until);
            std::thread::yield_now();
        }
        assert_eq!(running["b"].directory.as_ref().unwrap().applied_index(), 6);
        assert_eq!(node.raft.raft_log.applied, 6);
        drop((blocker, running, node, store));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn changer_fc_port_is_canonical_and_cannot_change_through_offline_edits() {
        let value = json!({"default_library":"A", "libraries":[{
            "changer_serial":"A", "drive_serials":["D1", "D2"],
            "changer_target_port":"5000E1117018605D"
        }]});
        let config = LibrariesConfig::parse(&value).unwrap();
        assert_eq!(
            config.libraries[0].changer_target_port.as_deref(),
            Some("0x5000e1117018605d")
        );
        assert_eq!(
            LibrariesConfig::parse(&config.value()).unwrap().value(),
            config.value()
        );
        for bad in [
            json!(null),
            json!(7),
            json!("0x0"),
            json!("0000000000000000"),
        ] {
            let mut changed = value.clone();
            changed["libraries"][0]["changer_target_port"] = bad;
            assert!(LibrariesConfig::parse(&changed).is_err());
        }
    }

    #[test]
    fn serial_is_the_only_library_identity() {
        let cfg = config();
        assert_eq!(cfg.resolve_library("b").unwrap().changer_serial, "b");
        assert!(cfg.resolve_library("missing").is_none());
        let fresh = LibrariesConfig::parse(&json!({"default_library":"SERIAL01","libraries":[{"changer_serial":"SERIAL01","drive_serials":["DRIVE01"]}]})).unwrap();
        assert_eq!(fresh.libraries[0].changer_serial, "SERIAL01");
        let mut value = cfg.value();
        value["libraries"][0]["id"] = json!("alias");
        assert!(LibrariesConfig::parse(&value).is_err());
        value = cfg.value();
        value["default_library"] = json!("alias");
        assert!(LibrariesConfig::parse(&value).is_err());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn drive_ha_restores_compacted_whole_library_control() {
        let legacy = LibrariesConfig::parse(&json!({
            "default_library": "B",
            "libraries": [{"changer_serial": "B", "drive_serials": ["D1", "D2"]}]
        }))
        .unwrap();
        let mut state = ClusterState::new(&legacy);
        state.controls.get_mut("B").unwrap().applied_index = 5998;
        state.controls.get_mut(GATEWAY).unwrap().applied_index = 5997;
        let snapshot = state.snapshot(2, 5999);

        let split = legacy.with_drive_recalls("B").unwrap();
        let (mut restored, source, index) = ClusterState::restore(&split, &snapshot).unwrap();
        let first = super::super::drive::scope("B", "D1").unwrap();
        let second = super::super::drive::scope("B", "D2").unwrap();
        assert_eq!((source, index), (2, 5999));
        assert_eq!(restored.controls["B"].applied_index, 5998);
        assert_eq!(restored.controls[GATEWAY].applied_index, 5997);
        assert_eq!(restored.controls[&first].applied_index, 0);
        assert_eq!(restored.controls[&second].applied_index, 0);

        restored.controls.get_mut(&first).unwrap().applied_index = 6001;
        let (reloaded, _, _) = ClusterState::restore(&split, &restored.snapshot(2, 6002)).unwrap();
        assert_eq!(reloaded.controls[&first].applied_index, 6001);
        restored.controls.remove(&second);
        assert!(ClusterState::restore(&split, &restored.snapshot(2, 6002)).is_err());

        state.controls.remove("B");
        assert!(ClusterState::restore(&split, &state.snapshot(2, 5999)).is_err());
    }

    #[test]
    fn reject_ambiguous_or_overlapping_libraries_and_persist_default() {
        let cfg = config();
        let mut value = cfg.value();
        value["libraries"][1]["drive_serials"] = json!(["da"]);
        assert!(LibrariesConfig::parse(&value).is_err());
        value = cfg.value();
        value["default_library"] = json!("missing");
        assert!(LibrariesConfig::parse(&value).is_err());
        value = cfg.value();
        value["libraries"][1]["id"] = json!("../escape");
        assert!(LibrariesConfig::parse(&value).is_err());
    }

    #[test]
    fn scoped_wire_and_snapshots_keep_duplicate_resources_separate() {
        let cfg = config();
        let mut state = ClusterState::new(&cfg);
        for (i, id) in ["a", "b"].into_iter().enumerate() {
            let cmd = Command::PoolCreate {
                uuid: "same".into(),
                name: format!("pool-{id}"),
                file_limit: 42,
            };
            let bytes = encode_command(id, &cmd);
            let (scope, decoded) = decode_command(&bytes, "wrong-default").unwrap();
            assert_eq!(scope, id);
            assert_eq!(decoded, cmd);
            state
                .controls
                .get_mut(id)
                .unwrap()
                .apply(i as u64 + 1, &decoded);
        }
        let (restored, source, index) = ClusterState::restore(&cfg, &state.snapshot(7, 9)).unwrap();
        assert_eq!((source, index), (7, 9));
        assert_eq!(state.controls, restored.controls);
        assert_eq!(restored.controls["a"].pools["same"].name, "pool-a");
        assert_eq!(restored.controls["b"].pools["same"].name, "pool-b");
        assert!(decode_command(br#"{"cluster_version":3}"#, "a").is_err());
        assert!(
            decode_command(
                br#"{"cluster_version":2,"library":"a","command":{"unknown":1}}"#,
                "a"
            )
            .is_err()
        );
        let legacy = Command::PoolCreate {
            uuid: "old".into(),
            name: "legacy".into(),
            file_limit: 5,
        };
        assert_eq!(
            decode_command(&legacy.encode(), "a").unwrap(),
            ("a".into(), legacy)
        );
    }
    #[test]
    fn legacy_snapshot_maps_only_to_explicit_default_and_preserves_vip_barrier() {
        let cfg = config();
        let mut control = ControlState::default();
        control.apply(
            1,
            &Command::PoolCreate {
                uuid: "legacy".into(),
                name: "old".into(),
                file_limit: 1,
            },
        );
        control.apply(2, &Command::Takeover { node: 3, term: 1 });
        control.apply(
            3,
            &Command::VipAcquire {
                address: "10.0.0.9".parse().unwrap(),
                node: 3,
                round: 2,
                expected_token: 0,
            },
        );
        let bytes = ControlSnapshot {
            control: control.clone(),
            source: 3,
            directory_index: 3,
        }
        .encode();
        let (restored, _, _) = ClusterState::restore(&cfg, &bytes).unwrap();
        assert_eq!(restored.controls["a"], control);
        assert!(restored.controls["b"].pools.is_empty());
        assert_eq!(restored.controls[GATEWAY].vips, control.vips);
    }
    #[test]
    fn legacy_vip_acquired_after_the_snapshot_keeps_its_withdrawal_barrier() {
        let mut state = ClusterState::new(&config());
        let mut running = BTreeMap::new();
        apply_entry(
            &mut state,
            &mut running,
            9,
            &Command::Takeover { node: 71, term: 2 }.encode(),
            false,
        )
        .unwrap();
        let address = "10.0.0.9".parse().unwrap();
        apply_entry(
            &mut state,
            &mut running,
            10,
            &Command::VipAcquire {
                address,
                node: 71,
                round: 9,
                expected_token: 0,
            }
            .encode(),
            false,
        )
        .unwrap();
        assert_eq!(
            state.controls[GATEWAY].vips.get(&address),
            state.controls["a"].vips.get(&address)
        );
        assert_eq!(
            state.controls[GATEWAY].vips[&address]
                .holder
                .as_ref()
                .unwrap()
                .node,
            71
        );
        assert!(state.controls[GATEWAY].executor.is_none());
        apply_entry(
            &mut state,
            &mut running,
            11,
            &Command::VipRelease {
                address,
                node: 71,
                round: 9,
                token: 10,
            }
            .encode(),
            false,
        )
        .unwrap();
        assert!(state.controls[GATEWAY].vips[&address].holder.is_none());
    }
    #[test]
    fn local_vip_withdrawal_without_quorum_finishes_multilib_shutdown() {
        struct Offline;
        impl Network for Offline {
            fn send(&self, _: raft::eraftpb::Message) {}
        }
        let root = std::env::temp_dir().join(format!("shutdown-vip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let libraries = config();
        let address = "192.0.2.100".parse().unwrap();
        let mut control = ControlState::default();
        control.apply(9, &Command::Takeover { node: 1, term: 1 });
        control.apply(
            10,
            &Command::VipAcquire {
                address,
                node: 1,
                round: 9,
                expected_token: 0,
            },
        );
        let mut state = ClusterState::new(&libraries);
        for value in state.controls.values_mut() {
            *value = control.clone();
        }
        let data = state.snapshot(1, 0);
        let path = root.join("raft.db");
        let mut store = RaftStore::open(&path, &[1, 2, 3]).unwrap();
        let mut snapshot = raft::eraftpb::Snapshot::default();
        snapshot.set_data(data.into());
        snapshot.mut_metadata().set_index(10);
        snapshot.mut_metadata().set_term(1);
        snapshot
            .mut_metadata()
            .set_conf_state(raft::eraftpb::ConfState::from((vec![1, 2, 3], vec![])));
        store.install_snapshot(&snapshot).unwrap();
        store
            .set_hardstate(&raft::eraftpb::HardState {
                term: 1,
                commit: 10,
                ..Default::default()
            })
            .unwrap();
        drop(store);
        let store = RaftStore::open(&path, &[1, 2, 3]).unwrap();
        let cfg = NodeConfig {
            id: 1,
            peers: vec![1, 2, 3],
            tick: Duration::from_millis(10),
            election_ticks: 10,
            heartbeat_ticks: 3,
            status_file: None,
            directory_file: None,
            cooldown: Duration::from_secs(1),
            snapshot: SnapshotPolicy::default(),
            shutdown_grace: Duration::from_secs(2),
            drives: 1,
            coordination: Some(CoordinationConfig {
                group: "test".into(),
                validity: Duration::from_secs(6),
            }),
        };
        let (tx, rx) = mpsc::channel();
        let (seen_tx, seen_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let mut finish_rx = Some(finish_rx);
        let mut workers = Vec::new();
        let mut runtimes = Vec::new();
        let names = libraries
            .libraries
            .iter()
            .map(|l| l.changer_serial.clone())
            .chain(std::iter::once(GATEWAY.to_owned()))
            .collect::<Vec<_>>();
        let count = names.len();
        for name in names {
            let (exec, requests) = mpsc::channel();
            let seen = seen_tx.clone();
            let finish = finish_rx.take();
            workers.push(std::thread::spawn(move || {
                while let Ok(request) = requests.recv() {
                    if let ExecRequest::Shutdown { done } = request {
                        seen.send(()).unwrap();
                        if let Some(finish) = finish {
                            finish.recv().unwrap();
                        }
                        done.unwrap().send(()).unwrap();
                        return;
                    }
                }
            }));
            runtimes.push(LibraryRuntime {
                id: name.clone(),
                group: name.clone(),
                drives: 1,
                directory_file: None,
                exec,
                status: Arc::new(Mutex::new(RaftNodeStatus::default())),
            });
        }
        let (completed, result) = mpsc::channel();
        let sender = tx.clone();
        let node = std::thread::spawn(move || {
            let outcome = run(
                cfg,
                libraries,
                store,
                Box::new(Offline),
                None,
                sender,
                rx,
                runtimes,
            );
            completed.send(outcome).unwrap();
        });
        tx.send(NodeInput::Shutdown).unwrap();
        for _ in 0..count {
            seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let proof = |node, round, token| {
            NodeInput::Vip(Command::VipRelease {
                address,
                node,
                round,
                token,
            })
        };
        tx.send(proof(1, 9, 10)).unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let waited_for_worker = !node.is_finished();
        finish_tx.send(()).unwrap();
        let early = match result.recv_timeout(Duration::from_millis(800)) {
            Ok(outcome) => {
                outcome.unwrap();
                true
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                result
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap()
                    .unwrap();
                false
            }
            Err(error) => panic!("节点结果通道异常: {error}"),
        };
        node.join().unwrap();
        for worker in workers {
            worker.join().unwrap();
        }
        // 本机退出不能伪造 Raft 提交，磁盘上的旧占用仍须保留。
        let store = RaftStore::open(&path, &[1, 2, 3]).unwrap();
        assert_eq!(store.snapshot_index(), 10);
        let bytes = store.loaded_snapshot().unwrap().get_data();
        let held = ClusterState::restore(&config(), bytes).unwrap().0.controls[GATEWAY].vips
            [&address]
            .clone();
        assert_eq!(held.token, 10);
        assert_eq!(held.holder.unwrap().node, 1);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
        assert!(waited_for_worker, "设备执行线程未结束时禁止提前退出");
        assert!(
            early,
            "设备已结束且本机确认撤址后，不应因失去多数派等满停机宽限"
        );
    }

    fn running(root: &Path, id: &str) -> Running {
        std::fs::create_dir_all(root).unwrap();
        let (exec, _rx) = mpsc::channel();
        let coordination = CoordinationConfig {
            group: id.into(),
            validity: Duration::from_secs(6),
        };
        let coordinator =
            Coordinator::new(1, 1, coordination.clone(), Duration::from_secs(1), &exec).unwrap();
        let path = root.join(format!("{id}.db"));
        let directory = Directory::open(&path).unwrap();
        let runtime = LibraryRuntime {
            id: id.into(),
            group: id.into(),
            drives: 1,
            directory_file: Some(path.clone()),
            exec,
            status: Arc::new(Mutex::new(RaftNodeStatus::default())),
        };
        let cfg = NodeConfig {
            id: 1,
            peers: vec![1, 2, 3],
            tick: Duration::from_millis(100),
            election_ticks: 10,
            heartbeat_ticks: 3,
            status_file: None,
            directory_file: Some(path),
            cooldown: Duration::from_secs(1),
            snapshot: SnapshotPolicy::default(),
            shutdown_grace: Duration::from_secs(1),
            drives: 1,
            coordination: Some(coordination),
        };
        Running {
            runtime,
            coordinator,
            directory: Some(directory),
            catalog_job: None,
            directory_queue: VecDeque::new(),
            cfg,
            local: String::new(),
            last_status: String::new(),
        }
    }

    #[test]
    fn catalog_freeze_is_scoped_to_one_library_and_fences_sqlite_projection() {
        let root = std::env::temp_dir().join(format!("library-freeze-{}", uuid::Uuid::new_v4()));
        let mut running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        let mut state = ClusterState::new(&config());
        let apply = |state: &mut ClusterState,
                     running: &mut BTreeMap<String, Running>,
                     id: &str,
                     index,
                     command| {
            apply_entry(state, running, index, &encode_command(id, &command), true).unwrap()
        };
        assert!(matches!(
            apply(&mut state, &mut running, "a", 1, Command::CatalogQuiesce),
            Applied::Admin(Ok(_))
        ));
        assert!(matches!(
            apply(
                &mut state,
                &mut running,
                "a",
                2,
                Command::CatalogFreeze { quiesce_index: 1 },
            ),
            Applied::Admin(Ok(_))
        ));
        let create = Command::PoolCreate {
            uuid: "p".into(),
            name: "pool".into(),
            file_limit: 100,
        };
        assert_eq!(
            apply(&mut state, &mut running, "a", 3, create.clone()),
            Applied::CatalogRejected
        );
        assert!(matches!(
            apply(&mut state, &mut running, "b", 4, create),
            Applied::Admin(Ok(_))
        ));
        advance_directories(&mut running, 4).unwrap();
        assert!(
            running["a"]
                .directory
                .as_ref()
                .unwrap()
                .pools()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            running["b"]
                .directory
                .as_ref()
                .unwrap()
                .pools()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(state.controls["a"].catalog_frozen_index, Some(2));
        assert_eq!(state.controls["b"].catalog_frozen_index, None);
        let (restored, _, _) = ClusterState::restore(&config(), &state.snapshot(1, 4)).unwrap();
        assert_eq!(restored.controls["a"].catalog_frozen_index, Some(2));
        assert_eq!(restored.controls["b"].catalog_frozen_index, None);
        let mut shadow = ClusterState::new(&config());
        apply_entry(
            &mut shadow,
            &mut running,
            5,
            &encode_command(
                "a",
                &Command::PoolCreate {
                    uuid: "shadow".into(),
                    name: "shadow".into(),
                    file_limit: 10,
                },
            ),
            false,
        )
        .unwrap();
        assert_eq!(state.controls["a"].catalog_frozen_index, Some(2));
        assert_eq!(
            running["a"]
                .directory
                .as_ref()
                .unwrap()
                .cutover_audit()
                .unwrap()
                .frozen_index,
            Some(2)
        );
        drop(running);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn bulk_merge_keeps_other_libraries_responsive_and_replays_in_order() {
        let root = std::env::temp_dir().join(format!("bulk-jobs-{}", uuid::Uuid::new_v4()));
        let mut running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        let mut state = ClusterState::new(&config());
        let apply = |state: &mut ClusterState,
                     running: &mut BTreeMap<String, Running>,
                     id: &str,
                     index,
                     command| {
            apply_entry(state, running, index, &encode_command(id, &command), true).unwrap()
        };
        apply(
            &mut state,
            &mut running,
            "b",
            1,
            Command::PoolCreate {
                uuid: "p".into(),
                name: "pool".into(),
                file_limit: 10000,
            },
        );
        apply(
            &mut state,
            &mut running,
            "b",
            2,
            Command::TapeAssign {
                barcode: "T".into(),
                pool: "p".into(),
            },
        );
        for part in 0..2 {
            let files = (0..3000)
                .map(|n| VolumePathRecord {
                    path: format!("/{part}/{n}"),
                    length: 1,
                    sha256: String::new(),
                    version: (0, 0),
                    deleted: false,
                    metadata: json!({"note":"x".repeat(64)}),
                })
                .collect();
            apply(
                &mut state,
                &mut running,
                "b",
                3 + u64::from(part),
                Command::CatalogPart {
                    barcode: "T".into(),
                    generation: 1,
                    part,
                    files,
                },
            );
        }
        // SQLite writer lock deterministically delays the real merge, without slowing Raft admission.
        let blocker = rusqlite::Connection::open(root.join("b.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let at = Instant::now();
        apply(
            &mut state,
            &mut running,
            "b",
            5,
            Command::TapeCommitted {
                barcode: "T".into(),
                volume_uuid: "v".into(),
                generation: 1,
                files: 6000,
                bytes_used: 6000,
                bytes_written: 6000,
                parts: 2,
                full: true,
            },
        );
        apply(
            &mut state,
            &mut running,
            "a",
            6,
            Command::PoolCreate {
                uuid: "other".into(),
                name: "other".into(),
                file_limit: 100,
            },
        );
        apply(
            &mut state,
            &mut running,
            "b",
            7,
            Command::PoolCreate {
                uuid: "queued".into(),
                name: "queued".into(),
                file_limit: 100,
            },
        );
        advance_directories(&mut running, 8).unwrap();
        assert!(
            at.elapsed() < Duration::from_millis(100),
            "bulk SQL must not execute on the caller thread"
        );
        assert!(!directory_idle(&running["b"]));
        assert_eq!(
            running["a"]
                .directory
                .as_ref()
                .unwrap()
                .pools()
                .unwrap()
                .len(),
            1
        );
        let reader = Directory::open_reader(&root.join("b.db")).unwrap();
        assert!(
            reader.stat("p", "/0/0").unwrap().is_none(),
            "uncommitted generation remains invisible"
        );
        blocker.execute_batch("COMMIT").unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !running.values().all(directory_idle) {
            poll_directories(&mut running).unwrap();
            advance_directories(&mut running, 8).unwrap();
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        let b = running["b"].directory.as_ref().unwrap();
        assert!(b.stat("p", "/0/0").unwrap().is_some());
        assert!(b.stat("p", "/1/2999").unwrap().is_some());
        assert_eq!(b.pools().unwrap().len(), 2);
        assert_eq!(b.applied_index(), 8);
        drop(reader);
        drop(blocker);
        drop(running);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_backlog_catches_up_while_new_log_entries_keep_arriving() {
        let root = std::env::temp_dir().join(format!("directory-catchup-{}", uuid::Uuid::new_v4()));
        let mut running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        for index in 1..=64 {
            running.get_mut("b").unwrap().directory_queue.push_back((
                index,
                Command::Takeover { node: 0, term: 0 },
                Applied::Nothing,
            ));
        }
        let mut state = ClusterState::new(&config());
        for index in 65..=84 {
            poll_directories(&mut running).unwrap();
            apply_entry(
                &mut state,
                &mut running,
                index,
                &encode_command(
                    "b",
                    &Command::PoolCreate {
                        uuid: format!("p{index}"),
                        name: format!("p{index}"),
                        file_limit: 100,
                    },
                ),
                true,
            )
            .unwrap();
        }
        assert!(
            directory_idle(&running["b"]),
            "continuous Raft traffic must not strand the directory backlog"
        );
        assert_eq!(
            running["b"]
                .directory
                .as_ref()
                .unwrap()
                .pools()
                .unwrap()
                .len(),
            20
        );
        drop(running);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_snapshot_pins_its_index_before_later_directory_commands() {
        let root = std::env::temp_dir().join(format!("snapshot-jobs-{}", uuid::Uuid::new_v4()));
        let mut running: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), running(&root, id)))
            .collect();
        advance_directories(&mut running, 1).unwrap();
        let path = root.join("bundle.db");
        let at = Instant::now();
        let job = start_snapshot(path.clone(), &mut running, 1, vec![1]);
        let mut state = ClusterState::new(&config());
        apply_entry(
            &mut state,
            &mut running,
            2,
            &encode_command(
                "a",
                &Command::PoolCreate {
                    uuid: "later".into(),
                    name: "later".into(),
                    file_limit: 100,
                },
            ),
            true,
        )
        .unwrap();
        assert!(at.elapsed() < Duration::from_millis(100));
        assert!(!directory_idle(&running["a"]));
        let directories = job
            .result
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        for (id, directory) in directories {
            running.get_mut(&id).unwrap().directory = Some(directory);
        }
        poll_directories(&mut running).unwrap();
        advance_directories(&mut running, 2).unwrap();
        assert_eq!(
            running["a"]
                .directory
                .as_ref()
                .unwrap()
                .pools()
                .unwrap()
                .len(),
            1
        );
        let mut target: BTreeMap<_, _> = ["a", "b"]
            .into_iter()
            .map(|id| (id.to_owned(), self::running(&root.join("target"), id)))
            .collect();
        install_bundle(&path, &mut target, job.index, &BTreeMap::new()).unwrap();
        assert!(
            target["a"]
                .directory
                .as_ref()
                .unwrap()
                .pools()
                .unwrap()
                .is_empty()
        );
        assert_eq!(target["a"].directory.as_ref().unwrap().applied_index(), 1);
        drop(target);
        drop(running);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn directory_bundle_restores_all_libraries_and_rejects_wrong_scope_before_install() {
        let root = std::env::temp_dir().join(format!("multi-bundle-{}", uuid::Uuid::new_v4()));
        let mut source = BTreeMap::new();
        let mut target = BTreeMap::new();
        for id in ["a", "b"] {
            let mut r = running(&root.join("source"), id);
            let directory = r.directory.as_mut().unwrap();
            directory
                .apply(
                    1,
                    &Command::PoolCreate {
                        uuid: "same".into(),
                        name: format!("pool-{id}"),
                        file_limit: 100,
                    },
                    &Applied::Admin(Ok("ok".into())),
                )
                .unwrap();
            if id == "a" {
                use crate::ltfs::index_projection::VolumePathRecord;
                directory
                    .apply(
                        2,
                        &Command::TapeAssign {
                            barcode: "same-tape".into(),
                            pool: "same".into(),
                        },
                        &Applied::Admin(Ok("ok".into())),
                    )
                    .unwrap();
                directory
                    .apply(
                        3,
                        &Command::CatalogPart {
                            barcode: "same-tape".into(),
                            generation: 1,
                            part: 0,
                            files: vec![VolumePathRecord {
                                path: "/large-metadata".into(),
                                length: 1,
                                sha256: String::new(),
                                version: (1, 1),
                                deleted: false,
                                metadata: json!({"value":"x".repeat(2<<20)}),
                            }],
                        },
                        &Applied::Nothing,
                    )
                    .unwrap();
                directory
                    .apply(
                        4,
                        &Command::TapeCommitted {
                            barcode: "same-tape".into(),
                            volume_uuid: "v".into(),
                            generation: 1,
                            files: 1,
                            bytes_used: 1,
                            bytes_written: 1,
                            parts: 1,
                            full: true,
                        },
                        &Applied::CatalogCommitted,
                    )
                    .unwrap();
            }
            source.insert(id.to_owned(), r);
            target.insert(id.to_owned(), running(&root.join("target"), id));
        }
        advance_directories(&mut source, 42).unwrap();
        let bundle = root.join("bundle.db");
        write_bundle(&bundle, &source, 42).unwrap();
        assert_eq!(Directory::applied_index_of(&bundle).unwrap(), 42);
        // 模拟传输头读取后源快照已被新版替换；必须按新版文件索引安装和等待日志追齐。
        assert_eq!(verified_bundle_index(&bundle, 40, 41).unwrap(), 42);
        assert!(verified_bundle_index(&bundle, 43, 41).is_err());
        assert!(verified_bundle_index(&bundle, 40, 43).is_err());
        install_bundle(&bundle, &mut target, 42, &BTreeMap::new()).unwrap();
        for (id, r) in &target {
            assert_eq!(
                r.directory.as_ref().unwrap().pools().unwrap()[0].name,
                format!("pool-{id}")
            );
            assert_eq!(r.directory.as_ref().unwrap().applied_index(), 42);
        }
        assert_eq!(
            target["a"]
                .directory
                .as_ref()
                .unwrap()
                .stat("same", "/large-metadata")
                .unwrap()
                .unwrap()
                .metadata["value"]
                .as_str()
                .unwrap()
                .len(),
            2 << 20
        );
        let db = rusqlite::Connection::open(&bundle).unwrap();
        assert!(
            db.query_row("SELECT count(*) FROM libraries WHERE id='a'", [], |r| r
                .get::<_, usize>(
                0
            ))
            .unwrap()
                > 1
        );
        db.execute("DELETE FROM libraries WHERE id='a' AND part=1", [])
            .unwrap();
        drop(db);
        assert!(install_bundle(&bundle, &mut target, 42, &BTreeMap::new()).is_err());
        assert_eq!(
            target["a"]
                .directory
                .as_ref()
                .unwrap()
                .stat("same", "/large-metadata")
                .unwrap()
                .unwrap()
                .metadata["value"]
                .as_str()
                .unwrap()
                .len(),
            2 << 20
        );
        write_bundle(&bundle, &source, 42).unwrap();
        let db = rusqlite::Connection::open(&bundle).unwrap();
        db.execute("DELETE FROM libraries WHERE id='b'", [])
            .unwrap();
        drop(db);
        assert!(install_bundle(&bundle, &mut target, 42, &BTreeMap::new()).is_err());
        assert_eq!(
            target["b"].directory.as_ref().unwrap().pools().unwrap()[0].name,
            "pool-b"
        );
        drop((source, target));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fdb_cluster_group_is_deterministic_and_independent_of_libraries() {
        let g1 = fdb_cluster_group(&[3, 1, 2]);
        let g2 = fdb_cluster_group(&[1, 2, 3, 2]);
        assert_eq!(g1, g2);
        assert!(g1.starts_with("fdb-cluster:"));
        assert_ne!(g1, fdb_cluster_group(&[1, 2, 4]));
    }

    #[test]
    fn zero_library_cluster_starts_and_dynamically_attaches_new_library_runtimes() {
        use std::sync::Mutex;

        struct MemNet(HashMap<u64, Sender<NodeInput>>);
        impl Network for MemNet {
            fn send(&self, msg: raft::eraftpb::Message) {
                if let Some(tx) = self.0.get(&msg.to) {
                    let _ = tx.send(NodeInput::Raft(Box::new(msg)));
                }
            }
        }

        let root = std::env::temp_dir().join(format!("multilib-dyn-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ids = vec![1u64, 2, 3];
        let group = fdb_cluster_group(&ids);
        let mut txs = HashMap::new();
        let mut rxs = HashMap::new();
        for &id in &ids {
            let (tx, rx) = mpsc::channel();
            txs.insert(id, tx);
            rxs.insert(id, rx);
        }

        let mut gateway_statuses = HashMap::new();
        let mut handles = Vec::new();
        for &id in &ids {
            let dir = root.join(format!("node-{id}"));
            std::fs::create_dir_all(&dir).unwrap();
            let store = RaftStore::open(&dir.join("raft.db"), &ids).unwrap();
            let tx = txs[&id].clone();
            let rx = rxs.remove(&id).unwrap();
            let gw_status = Arc::new(Mutex::new(crate::daemon::node::RaftNodeStatus::default()));
            gateway_statuses.insert(id, gw_status.clone());
            let (exec_tx, exec_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let files = FileService::control_only(None);
            std::thread::spawn(move || {
                run_gateway(Box::new(GatewayProvider), exec_rx, ev_tx, files)
            });
            let fwd = tx.clone();
            std::thread::spawn(move || {
                for ev in ev_rx {
                    if fwd.send(NodeInput::Exec(ev)).is_err() {
                        break;
                    }
                }
            });
            let gw_runtime = LibraryRuntime {
                id: GATEWAY.into(),
                group: format!("{group}:gateway"),
                drives: 0,
                directory_file: None,
                exec: exec_tx,
                status: gw_status,
            };
            let cfg = NodeConfig {
                id,
                peers: ids.clone(),
                tick: Duration::from_millis(20),
                election_ticks: 5,
                heartbeat_ticks: 1,
                status_file: None,
                directory_file: None,
                cooldown: Duration::from_millis(50),
                snapshot: crate::daemon::raft_store::SnapshotPolicy {
                    entries: 1000,
                    bytes: 16 << 20,
                },
                shutdown_grace: Duration::from_secs(2),
                drives: 0,
                coordination: Some(CoordinationConfig {
                    group: group.clone(),
                    validity: Duration::from_secs(2),
                }),
            };
            let net = Box::new(MemNet(txs.clone()));
            handles.push(std::thread::spawn(move || {
                run(
                    cfg,
                    LibrariesConfig::empty(),
                    store,
                    net,
                    None,
                    tx,
                    rx,
                    vec![gw_runtime],
                )
            }));
        }

        // Wait for @gateway to become executor_ready on some node (0 libraries)
        let deadline = Instant::now() + Duration::from_secs(10);
        while !gateway_statuses
            .values()
            .any(|s| s.lock().unwrap().executor_ready)
        {
            assert!(
                Instant::now() < deadline,
                "0-library gateway did not become ready"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        // Dynamically attach LIB-DYN (changer + 1 drive scope) on all 3 nodes without restarting!
        let lib = LibraryConfig {
            changer_serial: "LIB-DYN".into(),
            changer_target_port: None,
            drive_serials: vec!["DRV-DYN-1".into()],
        };
        let drive_scope = "LIB-DYN/drive/DRV-DYN-1".to_owned();
        let mut changer_statuses = HashMap::new();
        let mut drive_statuses = HashMap::new();
        for &id in &ids {
            let mut added = Vec::new();
            for (scope, map) in [
                ("LIB-DYN".to_owned(), &mut changer_statuses),
                (drive_scope.clone(), &mut drive_statuses),
            ] {
                let status = Arc::new(Mutex::new(crate::daemon::node::RaftNodeStatus::default()));
                map.insert(id, status.clone());
                let (exec_tx, exec_rx) = mpsc::channel();
                let (ev_tx, ev_rx) = mpsc::channel();
                let files = FileService::control_only(None);
                std::thread::spawn(move || {
                    run_gateway(Box::new(GatewayProvider), exec_rx, ev_tx, files)
                });
                let fwd = scoped_sender(scope.clone(), txs[&id].clone()).unwrap();
                std::thread::spawn(move || {
                    for ev in ev_rx {
                        if fwd.send(NodeInput::Exec(ev)).is_err() {
                            break;
                        }
                    }
                });
                added.push(LibraryRuntime {
                    id: scope.clone(),
                    group: scope,
                    drives: 1,
                    directory_file: None,
                    exec: exec_tx,
                    status,
                });
            }
            let (reply_tx, reply_rx) = mpsc::channel();
            txs[&id]
                .send(NodeInput::AttachRuntimes {
                    library: lib.clone(),
                    fc_revision: 0,
                    runtimes: added,
                    reply: reply_tx,
                })
                .unwrap();
            reply_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
        }

        // Wait for both dynamically attached scopes (changer & drive) to become executor_ready!
        let deadline = Instant::now() + Duration::from_secs(10);
        while !(changer_statuses
            .values()
            .any(|s| s.lock().unwrap().executor_ready)
            && drive_statuses
                .values()
                .any(|s| s.lock().unwrap().executor_ready))
        {
            assert!(
                Instant::now() < deadline,
                "dynamically attached changer/drive runtimes did not become ready"
            );
            std::thread::sleep(Duration::from_millis(25));
        }

        for tx in txs.values() {
            let _ = tx.send(NodeInput::Shutdown);
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn reclaim_placement_uses_committed_scopes_without_a_local_library() {
        let mut state = ClusterState::new(&LibrariesConfig::empty());
        let mut running = BTreeMap::new();
        let serial = "LIB-REMOTE";
        let source = super::super::drive::scope(serial, "SOURCE").unwrap();
        let destination = super::super::drive::scope(serial, "DESTINATION").unwrap();
        apply_entry(
            &mut state,
            &mut running,
            1,
            &encode_command(
                GATEWAY,
                &Command::RegisterLibrary {
                    changer_serial: serial.into(),
                    changer_target_port: None,
                    drive_serials: vec!["SOURCE".into(), "DESTINATION".into()],
                },
            ),
            false,
        )
        .unwrap();
        assert!(running.is_empty());
        let (hook, requests) = mpsc::channel();
        let now = Instant::now();
        let mut poll = ReclaimPlacementPoll::new(now);
        let mut pairs = BTreeMap::new();
        let read_reply = || {
            let LibraryHookEvent::ReadReclaimPlacement {
                serial: requested,
                reply,
            } = requests.try_recv().unwrap()
            else {
                panic!("缺少回收布局查询");
            };
            assert_eq!(requested, serial);
            reply
        };
        let plan = |pairs: &BTreeMap<String, (String, String)>| {
            placement::with_reclaim_pairs(
                BTreeMap::from([
                    (
                        source.clone(),
                        placement::Library {
                            candidates: BTreeSet::from([1, 2]),
                            owner: Some(1),
                        },
                    ),
                    (
                        destination.clone(),
                        placement::Library {
                            candidates: BTreeSet::from([2, 3]),
                            owner: Some(3),
                        },
                    ),
                ]),
                pairs.values().cloned(),
            )
        };
        poll.poll(now, Some(1), &state.controls, &hook, &mut pairs);
        read_reply()
            .send(Ok(Some(("SOURCE".into(), "DESTINATION".into()))))
            .unwrap();
        poll.poll(now, Some(1), &state.controls, &hook, &mut pairs);
        assert_eq!(
            plan(&pairs),
            BTreeMap::from([(source.clone(), 2), (destination.clone(), 2)])
        );

        let next = now + Duration::from_secs(1);
        poll.poll(next, Some(1), &state.controls, &hook, &mut pairs);
        let old_reply = read_reply();
        for n in 0..64 {
            apply_entry(
                &mut state,
                &mut running,
                2 + n,
                &encode_command(
                    GATEWAY,
                    &Command::RegisterLibrary {
                        changer_serial: format!("AAA-{n:02}"),
                        changer_target_port: None,
                        drive_serials: vec!["SOURCE".into(), "DESTINATION".into()],
                    },
                ),
                false,
            )
            .unwrap();
        }
        // A first-time leader has no old pairs to prioritize. The last
        // library must not move healthy owners before its first FDB read.
        let mut cold = ReclaimPlacementPoll::new(next);
        let (cold_hook, _rx) = mpsc::channel();
        let mut empty = BTreeMap::new();
        cold.poll(next, Some(3), &state.controls, &cold_hook, &mut empty);
        let owners = |candidates: BTreeSet<u64>| {
            BTreeMap::from([
                (
                    source.clone(),
                    placement::Library {
                        owner: Some(1),
                        candidates: [1, 2].into(),
                    },
                ),
                (
                    destination.clone(),
                    placement::Library {
                        owner: Some(1),
                        candidates,
                    },
                ),
            ])
        };
        let mut planner = placement::Plan::default();
        let resolve = |mut input: BTreeMap<String, placement::Library>,
                       planner: &mut placement::Plan| {
            cold.preserve_unchecked_owners(&state.controls, &mut input);
            planner.resolve(input, vec![]).clone()
        };
        assert_eq!(
            resolve(owners([1, 2].into()), &mut planner),
            BTreeMap::from([(source.clone(), 1), (destination.clone(), 1)])
        );
        assert_eq!(resolve(owners([2].into()), &mut planner)[&destination], 2);
        cold.poll(next, None, &state.controls, &cold_hook, &mut empty);
        let mut draining = owners([1, 2].into());
        cold.preserve_unchecked_owners(&state.controls, &mut draining);
        assert_eq!(draining[&destination].candidates, BTreeSet::from([1]));
        let mut expired = owners([2].into());
        cold.preserve_unchecked_owners(&state.controls, &mut expired);
        assert_eq!(expired[&destination].candidates, BTreeSet::from([2]));
        poll.poll(next, Some(2), &state.controls, &hook, &mut pairs);
        assert!(
            old_reply
                .send(Ok(Some(("SOURCE".into(), "DESTINATION".into()))))
                .is_err()
        );
        assert_eq!(plan(&pairs)[&source], 1);
        assert_eq!(plan(&pairs)[&destination], 3);
        // Prioritize the stale pair over the newly added libraries, and
        // continue to avoid a migration even after the stability window.
        read_reply().send(Ok(None)).unwrap();
        poll.poll(
            next + Duration::from_secs(20),
            Some(2),
            &state.controls,
            &hook,
            &mut pairs,
        );
        let mut fresh = ReclaimPlacementPoll::new(next);
        let mut latest = BTreeMap::new();
        fresh.refresh_first.insert(serial.to_owned());
        fresh.poll(next, Some(3), &state.controls, &cold_hook, &mut latest);
        let mut inputs = owners([1, 2].into());
        let LibraryHookEvent::ReadReclaimPlacement { reply, .. } = _rx.try_iter().last().unwrap()
        else {
            panic!()
        };
        reply.send(Ok(None)).unwrap();
        fresh.poll(next, Some(3), &state.controls, &cold_hook, &mut latest);
        fresh.preserve_unchecked_owners(&state.controls, &mut inputs);
        assert_eq!(inputs[&source].candidates.len(), 2);
        fresh.poll(
            next + Duration::from_secs(16),
            Some(3),
            &state.controls,
            &cold_hook,
            &mut latest,
        );
        assert!(!fresh.permits_move(&source, &state.controls, next + Duration::from_secs(16)));
        // Reject failed refreshes immediately and late successful replies.
        for (delay, answer) in [(0, Err("FDB".to_owned())), (3, Ok(None))] {
            let now = next + Duration::from_secs(20 + delay * 3);
            fresh.invalidate(serial);
            fresh.poll(now, Some(3), &state.controls, &cold_hook, &mut latest);
            let LibraryHookEvent::ReadReclaimPlacement { reply, .. } =
                _rx.try_iter().last().unwrap()
            else {
                panic!()
            };
            reply.send(Ok(None)).unwrap();
            fresh.poll(now, Some(3), &state.controls, &cold_hook, &mut latest);
            assert!(fresh.permits_move(&source, &state.controls, now));
            fresh.refresh_first.insert(serial.into());
            let due = now + Duration::from_secs(1);
            fresh.poll(due, Some(3), &state.controls, &cold_hook, &mut latest);
            let LibraryHookEvent::ReadReclaimPlacement { reply, .. } =
                _rx.try_iter().last().unwrap()
            else {
                panic!()
            };
            reply.send(answer).unwrap();
            let returned = due + Duration::from_secs(delay);
            fresh.poll(returned, Some(3), &state.controls, &cold_hook, &mut latest);
            assert!(!fresh.permits_move(&source, &state.controls, returned));
        }
        fresh.invalidate(serial);
        fresh.preserve_unchecked_owners(&state.controls, &mut inputs);
        assert_eq!(inputs[&source].candidates.len(), 1);
        assert_eq!(
            plan(&pairs),
            BTreeMap::from([(source, 1), (destination, 3)])
        );
    }

    #[test]
    fn lagging_follower_snapshot_catchup_invokes_library_reconcile_hook() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct PartitionNet {
            txs: HashMap<u64, Sender<NodeInput>>,
            isolate_node3: Arc<AtomicBool>,
        }
        impl Network for PartitionNet {
            fn send(&self, msg: raft::eraftpb::Message) {
                if self.isolate_node3.load(Ordering::Acquire) && (msg.to == 3 || msg.from == 3) {
                    return;
                }
                if let Some(tx) = self.txs.get(&msg.to) {
                    let _ = tx.send(NodeInput::Raft(Box::new(msg)));
                }
            }
        }

        let root = std::env::temp_dir().join(format!("multilib-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ids = vec![1u64, 2, 3];
        let group = fdb_cluster_group(&ids);
        let isolate_node3 = Arc::new(AtomicBool::new(true));
        let mut txs = HashMap::new();
        let mut rxs = HashMap::new();
        for &id in &ids {
            let (tx, rx) = mpsc::channel();
            txs.insert(id, tx);
            rxs.insert(id, rx);
        }

        let mut gateway_statuses = HashMap::new();
        let mut hook_rxs = HashMap::new();
        let mut handles = Vec::new();
        for &id in &ids {
            let dir = root.join(format!("n{id}"));
            std::fs::create_dir_all(&dir).unwrap();
            let store = RaftStore::open(&dir.join("raft.db"), &ids).unwrap();
            let tx = txs[&id].clone();
            let rx = rxs.remove(&id).unwrap();
            let gw_status = Arc::new(Mutex::new(crate::daemon::node::RaftNodeStatus::default()));
            gateway_statuses.insert(id, gw_status.clone());
            let (exec_tx, exec_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let gw_files = FileService::control_only(None);
            std::thread::spawn(move || {
                run_gateway(Box::new(GatewayProvider), exec_rx, ev_tx, gw_files)
            });
            let fwd = tx.clone();
            std::thread::spawn(move || {
                for ev in ev_rx {
                    if fwd.send(NodeInput::Exec(ev)).is_err() {
                        break;
                    }
                }
            });
            let gw_runtime = LibraryRuntime {
                id: GATEWAY.into(),
                group: format!("{group}:gateway"),
                drives: 0,
                directory_file: None,
                exec: exec_tx,
                status: gw_status,
            };
            let (hook_tx, hook_rx) = mpsc::channel();
            hook_rxs.insert(id, hook_rx);
            let cfg = NodeConfig {
                id,
                peers: ids.clone(),
                tick: Duration::from_millis(20),
                election_ticks: 5,
                heartbeat_ticks: 1,
                status_file: None,
                directory_file: None,
                cooldown: Duration::from_millis(50),
                snapshot: super::super::raft_store::SnapshotPolicy {
                    entries: 4,
                    bytes: 16 << 20,
                },
                shutdown_grace: Duration::from_secs(2),
                drives: 0,
                coordination: Some(CoordinationConfig {
                    group: group.clone(),
                    validity: Duration::from_secs(3),
                }),
            };
            let net = Box::new(PartitionNet {
                txs: txs.clone(),
                isolate_node3: isolate_node3.clone(),
            });
            handles.push(std::thread::spawn(move || {
                run_with_library_hook(
                    cfg,
                    LibrariesConfig::empty(),
                    store,
                    net,
                    None,
                    tx,
                    rx,
                    vec![gw_runtime],
                    Some(hook_tx),
                )
            }));
        }

        // Wait for quorum (nodes 1 & 2) to elect a leader while node 3 is isolated.
        let deadline = Instant::now() + Duration::from_secs(10);
        let leader_id = loop {
            if let Some(leader) = [1u64, 2].iter().find_map(|id| {
                let st = gateway_statuses[id].lock().unwrap();
                (st.leader != 0 && st.executor_ready).then_some(st.leader)
            }) {
                break leader;
            }
            assert!(
                Instant::now() < deadline,
                "quorum did not elect leader while node 3 isolated"
            );
            std::thread::sleep(Duration::from_millis(25));
        };

        // Commit RegisterLibrary and enough subsequent entries to force snapshot compaction on leader.
        for _ in 0..8 {
            let (reply_tx, reply_rx) = mpsc::channel();
            txs[&leader_id]
                .send(NodeInput::Admin {
                    cmd: Command::RegisterLibrary {
                        changer_serial: "LIB-SNAP".into(),
                        changer_target_port: None,
                        drive_serials: vec!["DRV-SNAP-1".into()],
                    },
                    reply: reply_tx,
                })
                .unwrap();
            let reply = reply_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                matches!(reply, AdminReply::Ok(_)),
                "unexpected admin reply: {reply:?}"
            );
        }
        // Give leader a moment to finish compacting snapshot.
        std::thread::sleep(Duration::from_millis(150));

        // Heal partition: node 3 must catch up via Raft snapshot and emit ReconcileFromSnapshot!
        isolate_node3.store(false, Ordering::Release);
        let hook_rx3 = hook_rxs.remove(&3).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_reconcile = false;
        while Instant::now() < deadline {
            match hook_rx3.recv_timeout(Duration::from_millis(100)) {
                Ok(LibraryHookEvent::ReconcileFromSnapshot {
                    restored_serials, ..
                }) if restored_serials.iter().any(|s| s == "LIB-SNAP") => {
                    saw_reconcile = true;
                    break;
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(
            saw_reconcile,
            "lagging follower did not emit ReconcileFromSnapshot with LIB-SNAP after snapshot catch-up"
        );

        for tx in txs.values() {
            let _ = tx.send(NodeInput::Shutdown);
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hot_attach_reserves_instances_in_one_commit() {
        let mut config = LibrariesConfig::empty();
        let cfg = NodeConfig {
            id: 1,
            peers: vec![1],
            tick: Duration::from_millis(50),
            heartbeat_ticks: 2,
            election_ticks: 10,
            cooldown: Duration::from_millis(50),
            snapshot: SnapshotPolicy::default(),
            shutdown_grace: Duration::from_secs(5),
            coordination: Some(CoordinationConfig {
                group: "test-group".into(),
                validity: Duration::from_secs(5),
            }),
            drives: 0,
            directory_file: None,
            status_file: None,
        };
        let mut state = ClusterState::new(&config);
        let mut running = BTreeMap::new();

        let drives: Vec<_> = (0..64).map(|n| format!("D{n}")).collect();
        let library = LibraryConfig {
            changer_serial: "LIB".into(),
            changer_target_port: None,
            drive_serials: drives.clone(),
        };
        let (sender, receiver) = mpsc::channel();
        let (wake, events) = mpsc::channel();
        let batch = std::iter::once("LIB".to_owned())
            .chain(drives.iter().map(|d| format!("@drive/LIB/{d}")))
            .map(|id| LibraryRuntime {
                id: id.clone(),
                group: id,
                drives: 1,
                directory_file: None,
                exec: sender.clone(),
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            })
            .collect();
        use crate::daemon::permission::{Permission, Phase};
        let other = Permission::default();
        let mut calls = 0;
        let start = Instant::now();
        assert!(other.renew(1, Phase::Serving, start + Duration::from_secs(1)));
        attach_runtimes_batch(
            &mut config,
            &cfg,
            &mut state,
            &mut running,
            library,
            batch,
            &wake,
            |count| {
                assert_eq!(count, 65);
                calls += 1;
                std::thread::sleep(Duration::from_millis(20));
                Ok(1..=65)
            },
        )
        .unwrap();
        eprintln!("hot attach {:?}, {calls} durable batch", start.elapsed());
        assert!(other.allows(1, Phase::Serving));
        assert!(other.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(1)));
        assert_eq!(running.len(), 65);
        assert_eq!(calls, 1, "{:?}", start.elapsed());
        let mut attached = 0;
        for request in receiver.try_iter() {
            let ExecRequest::AttachPermission { permission } = request else {
                panic!("unexpected attached runtime request");
            };
            assert!(permission.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(1)));
            assert!(matches!(events.try_recv(), Ok(NodeInput::ActivityReady)));
            attached += 1;
        }
        assert_eq!(attached, 65);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn attach_runtimes_batch_is_atomic_on_second_runtime_failure() {
        let mut config = LibrariesConfig::empty();
        let cfg = NodeConfig {
            id: 1,
            peers: vec![1],
            tick: Duration::from_millis(50),
            heartbeat_ticks: 2,
            election_ticks: 10,
            cooldown: Duration::from_millis(50),
            snapshot: SnapshotPolicy::default(),
            shutdown_grace: Duration::from_secs(5),
            coordination: Some(CoordinationConfig {
                group: "test-group".into(),
                validity: Duration::from_secs(5),
            }),
            drives: 0,
            directory_file: None,
            status_file: None,
        };
        let mut state = ClusterState::new(&config);
        let mut running = BTreeMap::new();
        let lib = LibraryConfig {
            changer_serial: "LIB-ATOMIC".into(),
            changer_target_port: None,
            drive_serials: vec!["DRV-A".into(), "DRV-B".into()],
        };

        // Case 1: durable batch allocation fails before staging.
        let (tx1, _rx1) = mpsc::channel();
        let (tx2, _rx2) = mpsc::channel();
        let batch1 = vec![
            LibraryRuntime {
                id: "@drive/LIB-ATOMIC/DRV-A".into(),
                group: "@drive/LIB-ATOMIC/DRV-A".into(),
                drives: 1,
                directory_file: None,
                exec: tx1,
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            },
            LibraryRuntime {
                id: "LIB-ATOMIC".into(),
                group: "LIB-ATOMIC".into(),
                drives: 0,
                directory_file: None,
                exec: tx2,
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            },
        ];
        let err = attach_runtimes_batch(
            &mut config,
            &cfg,
            &mut state,
            &mut running,
            lib.clone(),
            batch1,
            &mpsc::channel().0,
            |count| {
                assert_eq!(count, 2);
                Err(invalid("injected next_instance failure"))
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("injected next_instance failure"));
        assert!(
            running.is_empty(),
            "running must remain untouched when 2nd runtime fails"
        );
        assert!(
            !state.controls.contains_key("@drive/LIB-ATOMIC/DRV-A")
                && !state.controls.contains_key("LIB-ATOMIC"),
            "state.controls must remain untouched on staging failure"
        );
        assert!(
            config.resolve_library("LIB-ATOMIC").is_none(),
            "config must remain untouched on staging failure"
        );

        // Case 2: Coordinator::new() fails on the 2nd runtime (dropped exec receiver).
        let (tx1, _rx1) = mpsc::channel();
        let (tx2, rx2) = mpsc::channel();
        drop(rx2);
        let batch2 = vec![
            LibraryRuntime {
                id: "@drive/LIB-ATOMIC/DRV-A".into(),
                group: "@drive/LIB-ATOMIC/DRV-A".into(),
                drives: 1,
                directory_file: None,
                exec: tx1,
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            },
            LibraryRuntime {
                id: "LIB-ATOMIC".into(),
                group: "LIB-ATOMIC".into(),
                drives: 0,
                directory_file: None,
                exec: tx2,
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            },
        ];

        let err = attach_runtimes_batch(
            &mut config,
            &cfg,
            &mut state,
            &mut running,
            lib.clone(),
            batch2,
            &mpsc::channel().0,
            |_| Ok(11..=12),
        )
        .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(
            running.is_empty(),
            "running must remain untouched when Coordinator::new fails on 2nd runtime"
        );
        assert!(
            config.resolve_library("LIB-ATOMIC").is_none(),
            "config must remain untouched when Coordinator::new fails"
        );

        // Case 3: Duplicate runtime IDs in the same batch are rejected without partial mutation.
        let (tx1, _rx1) = mpsc::channel();
        let (tx2, _rx2) = mpsc::channel();
        let batch_dup = vec![
            LibraryRuntime {
                id: "LIB-ATOMIC".into(),
                group: "LIB-ATOMIC".into(),
                drives: 0,
                directory_file: None,
                exec: tx1,
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            },
            LibraryRuntime {
                id: "LIB-ATOMIC".into(),
                group: "LIB-ATOMIC".into(),
                drives: 0,
                directory_file: None,
                exec: tx2,
                status: Arc::new(std::sync::Mutex::new(RaftNodeStatus::default())),
            },
        ];
        assert!(
            attach_runtimes_batch(
                &mut config,
                &cfg,
                &mut state,
                &mut running,
                lib,
                batch_dup,
                &mpsc::channel().0,
                |_| panic!("重复作用域不应分配实例号"),
            )
            .is_err()
        );
        assert!(running.is_empty());
    }
}
