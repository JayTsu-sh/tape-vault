//! 控制 Leader 只做调度；设备 owner 可以是 Follower。所有设备结果经 Raft 提交。
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, mpsc::Sender};
use std::time::{Duration, Instant};

use raft::{RawNode, ReadState, StateRole};

use super::executor::{ExecEvent, ExecRequest};
use super::node::{CoordinationConfig, propose};
use super::permission::{Permission, Phase};
use super::raft_store::RaftStorageView;
use super::state::{Candidate, Command, ControlState};
use crate::error::{Result, TapeError};

const OWNER_CHECKS_PER_VALIDITY: u32 = 4;

// An old committed candidate can outlive a blocked INQUIRY. Require a
// recent report for a *new* changer assignment, never evict the incumbent
// or renew a lease based on this scheduling bound.
const CHANGER_TAKEOVER_WINDOW: Duration =
    Duration::from_millis(crate::scsi::inquiry::FC_PORT_VPD_TIMEOUT_MS as u64 / 2);

#[derive(Default)]
struct ChangerProbes {
    last_eligible: Option<Instant>,
    #[cfg(feature = "fdb")]
    busy: Option<(super::permission::DeviceActivityState, Instant)>,
    #[cfg(feature = "fdb")]
    next_progress: Option<Instant>,
    #[cfg(feature = "fdb")]
    repeated: bool,
    #[cfg(feature = "fdb")]
    progress: Option<(super::permission::DeviceActivityState, Instant)>,
}

struct Check {
    context: Vec<u8>,
    term: u64,
    round: u64,
    phase: Phase,
    deadline: Instant,
}

#[derive(Clone, Copy)]
pub(super) struct BusyDriveCheck {
    pub(super) node: u64,
    instance: u64,
    round: u64,
    serial: u64,
    term: u64,
    activity: u64,
}

impl BusyDriveCheck {
    fn encode(self, scope: &str) -> Vec<u8> {
        let Self {
            node,
            instance,
            round,
            serial,
            term,
            activity,
        } = self;
        format!("owner-busy:{scope}:{node}:{instance}:{round}:{serial}:{term}:{activity}")
            .into_bytes()
    }

    pub(super) fn from_read_index(
        message: &raft::eraftpb::Message,
        leader: u64,
    ) -> Option<(&str, Self)> {
        if message.get_msg_type() != raft::eraftpb::MessageType::MsgReadIndex
            || message.to != leader
        {
            return None;
        }
        let [entry] = message.get_entries() else {
            return None;
        };
        let (scope, check) = Self::decode(entry.get_data())?;
        (check.node == message.from).then_some((scope, check))
    }

    pub(super) fn decode(context: &[u8]) -> Option<(&str, Self)> {
        let mut fields = std::str::from_utf8(context).ok()?.split(':');
        if fields.next()? != "owner-busy" {
            return None;
        }
        let scope = fields.next()?;
        scope.strip_prefix("@drive/")?;
        let check = Self {
            node: fields.next()?.parse().ok()?,
            instance: fields.next()?.parse().ok()?,
            round: fields.next()?.parse().ok()?,
            serial: fields.next()?.parse().ok()?,
            term: fields.next()?.parse().ok()?,
            activity: fields.next()?.parse().ok()?,
        };
        fields.next().is_none().then_some((scope, check))
    }

    fn matches(self, ctl: &ControlState, term: u64, group: &str) -> bool {
        self.term == term
            && busy_owner(ctl, group).is_some_and(|a| {
                a.node == self.node
                    && a.instance == self.instance
                    && a.round == self.round
                    && a.sequence == self.activity
            })
    }
}

fn busy_owner<'a>(
    ctl: &'a ControlState,
    group: &str,
) -> Option<&'a super::permission::DeviceActivityState> {
    ready_owner_activity(ctl, group).filter(|a| a.busy)
}

fn ready_owner_activity<'a>(
    ctl: &'a ControlState,
    group: &str,
) -> Option<&'a super::permission::DeviceActivityState> {
    let a = ctl.device_activity.as_ref()?;
    let e = ctl.executor.as_ref()?;
    (ctl.executor_ready
        && e.fenced
        && a.node == e.node
        && a.round == e.round
        && a.instance == ctl.executor_instance
        && ctl
            .candidates
            .get(&a.node)
            .is_some_and(|c| c.eligible && c.instance == a.instance && c.group == group))
    .then_some(a)
}

/// 控制循环一次只准备一片目录；磁带目录的所有权直接移入队列，不复制完整目录。
enum PendingReport {
    Command(Command),
    Catalog(Box<CatalogReport>),
}

struct CatalogReport {
    barcode: String,
    volume_uuid: String,
    generation: u64,
    files_total: u64,
    bytes_used: u64,
    bytes_written: u64,
    full: bool,
    files: std::iter::Peekable<std::vec::IntoIter<crate::ltfs::index_projection::VolumePathRecord>>,
    part: u32,
    finished: bool,
}
impl CatalogReport {
    fn next_command(&mut self) -> Command {
        let mut files = Vec::new();
        let mut size = 0usize;
        while let Some(file) = self.files.peek() {
            let cost = file.path.len() + file.sha256.len() + file.metadata.to_string().len() + 72;
            if size + cost > super::state::CATALOG_PART_BYTES && !files.is_empty() {
                break;
            }
            size += cost;
            files.push(self.files.next().expect("已检查目录条目"));
        }
        if !files.is_empty() {
            let part = self.part;
            self.part = self.part.checked_add(1).expect("目录分片计数超限");
            Command::CatalogPart {
                barcode: self.barcode.clone(),
                generation: self.generation,
                part,
                files,
            }
        } else {
            self.finished = true;
            Command::TapeCommitted {
                barcode: self.barcode.clone(),
                volume_uuid: self.volume_uuid.clone(),
                generation: self.generation,
                files: self.files_total,
                bytes_used: self.bytes_used,
                bytes_written: self.bytes_written,
                parts: self.part,
                full: self.full,
            }
        }
    }
}

pub(super) struct Coordinator {
    id: u64,
    instance: u64,
    cfg: CoordinationConfig,
    scope: Option<String>,
    changer: Option<ChangerProbes>,
    cooldown: Duration,
    fc_fence_intervals: u32,
    lost_fence_round: Option<u64>,
    cooldown_until: Instant,
    permission: Arc<Permission>,
    capabilities: BTreeMap<u64, (u64, u64, Instant)>,
    busy_owner_check: Option<(BusyDriveCheck, Instant)>,
    scheduler_term: Option<(u64, Instant)>,
    drives: usize,
    up: u8,
    capability_sequence: u64,
    pending_healthy: Option<(usize, u64, Instant)>,
    // A replacement assignment may race the first ineligible report after
    // local loss. Require Raft to apply a new eligible probe before PR OUT.
    invalid_through: Option<u64>,
    round: Option<u64>,
    started_at: Instant,
    started: bool,
    recovering: bool,
    catalog_ready: bool,
    report_sequence: u64,
    reports: VecDeque<Command>,
    pending: VecDeque<PendingReport>,
    checks: VecDeque<Check>,
    serial: u64,
    next_check: Instant,
    next_report: Instant,
    next_assign: Instant,
    pub(super) reclaim_check_pending: bool,
    placement: Option<Preference>,
}

pub(crate) mod placement;

struct Preference {
    target: Option<(u64, u64)>,
    since: Instant,
    owner: Option<(u64, u64, u64)>,
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        self.retire_pending();
        if let Some(round) = self.round {
            self.permission.close(round);
        }
    }
}

impl Coordinator {
    pub(super) fn new(
        id: u64,
        instance: u64,
        cfg: CoordinationConfig,
        cooldown: Duration,
        exec: &Sender<ExecRequest>,
    ) -> Result<Self> {
        if cfg.group.is_empty() || cfg.validity < Duration::from_millis(100) {
            return Err(TapeError::Ltfs(
                "控制/执行分离需要非空设备组和至少 100ms 的执行许可".into(),
            ));
        }
        let coordinator = Self::scheduler(id, instance, cfg, cooldown);
        coordinator.permission.enable_activity(id, instance);
        exec.send(ExecRequest::AttachPermission {
            permission: coordinator.permission.clone(),
        })
        .map_err(|_| TapeError::Ltfs("设备执行线程已退出".into()))?;
        Ok(coordinator)
    }

    pub(super) fn scheduler(
        id: u64,
        instance: u64,
        cfg: CoordinationConfig,
        cooldown: Duration,
    ) -> Self {
        let now = Instant::now();
        Self {
            id,
            instance,
            cfg,
            scope: None,
            changer: None,
            cooldown,
            fc_fence_intervals: 3,
            lost_fence_round: None,
            cooldown_until: now,
            permission: Arc::new(Permission::default()),
            capabilities: BTreeMap::new(),
            busy_owner_check: None,
            scheduler_term: None,
            drives: 0,
            up: 0,
            capability_sequence: 0,
            pending_healthy: None,
            invalid_through: None,
            round: None,
            started_at: now,
            started: false,
            recovering: false,
            catalog_ready: true,
            report_sequence: 0,
            reports: VecDeque::new(),
            pending: VecDeque::new(),
            checks: VecDeque::new(),
            serial: 0,
            next_check: now,
            next_report: now,
            next_assign: now,
            reclaim_check_pending: false,
            placement: None,
        }
    }

    // Leave two full permit intervals for absence confirmation plus
    // delivery time. Staggered failures on other initiators may consume
    // that margin, so extend it on consecutive failures, up to 12 intervals.
    fn fence_cooldown(&mut self, auto_fc_resume: bool) -> Duration {
        if !auto_fc_resume {
            return self.cooldown;
        }
        let window = self.cfg.validity.saturating_mul(self.fc_fence_intervals);
        self.fc_fence_intervals = (self.fc_fence_intervals * 2).min(12);
        self.cooldown.max(window)
    }

    /// Attach local workers without renewing or losing remote capability leases.
    pub(super) fn inherit_scheduler(&mut self, mut previous: Self) {
        #[cfg(feature = "fdb")]
        if self.scope == previous.scope
            && self.cfg.group == previous.cfg.group
            && let (Some(current), Some(old)) = (self.changer.as_mut(), previous.changer.as_mut())
        {
            current.busy = old.busy.take();
            current.repeated = old.repeated;
            current.progress = old.progress.take();
        }
        self.capabilities = std::mem::take(&mut previous.capabilities);
        self.busy_owner_check = previous.busy_owner_check.take();
        self.scheduler_term = previous.scheduler_term.take();
        self.placement = previous.placement.take();
        self.next_assign = previous.next_assign;
    }

    pub(super) fn set_scope(&mut self, scope: String, changer: bool) {
        self.scope = Some(scope);
        self.changer = changer.then(ChangerProbes::default);
    }

    pub(super) fn set_activity_waker(&self, wake: Sender<super::net::NodeInput>) {
        self.permission.set_activity_waker(wake);
    }

    pub(super) fn placement_input(&self, ctl: &ControlState) -> placement::Library {
        let now = Instant::now();
        placement::Library {
            candidates: ctl
                .candidates
                .keys()
                .copied()
                .filter(|id| self.placement_candidate(ctl, *id, now))
                .collect(),
            owner: ctl
                .executor
                .as_ref()
                .filter(|e| {
                    self.fresh(ctl, e.node, now)
                        && ctl.candidates[&e.node].instance == ctl.executor_instance
                })
                .map(|e| e.node),
        }
    }

    pub(super) fn set_placement(&mut self, target: Option<(u64, u64)>) {
        if self.placement.as_ref().is_none_or(|p| p.target != target) {
            self.placement = Some(Preference {
                target,
                since: Instant::now(),
                owner: None,
            });
        }
    }

    fn propose(&self, node: &mut RawNode<RaftStorageView>, cmd: &Command) -> bool {
        match &self.scope {
            Some(scope) => node
                .propose(vec![], super::multilib::encode_command(scope, cmd))
                .is_ok(),
            None => propose(node, cmd),
        }
    }

    pub(super) fn set_catalog_ready(&mut self, ready: bool) {
        self.catalog_ready = ready;
    }

    fn report(&mut self, round: u64, command: Command) {
        if self.round != Some(round) {
            return;
        }
        self.pending.push_back(PendingReport::Command(command));
    }

    fn prepare_report(&mut self) {
        if !self.reports.is_empty() {
            return;
        }
        let Some(round) = self.round else {
            return;
        };
        let command = match self.pending.front_mut() {
            Some(PendingReport::Command(_)) => match self.pending.pop_front().unwrap() {
                PendingReport::Command(command) => command,
                _ => unreachable!(),
            },
            Some(PendingReport::Catalog(catalog)) => {
                let command = catalog.next_command();
                if catalog.finished {
                    self.pending.pop_front();
                }
                command
            }
            None => return,
        };
        self.report_sequence += 1;
        self.reports.push_back(Command::ExecutorReport {
            node: self.id,
            instance: self.instance,
            round,
            sequence: self.report_sequence,
            command: Box::new(command),
        });
    }

    fn retire_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        if pending
            .iter()
            .any(|p| matches!(p,PendingReport::Catalog(c) if c.files.len()>4096))
        {
            // 大目录换届后的析构也不应阻塞其他库的心跳；此线程只释放内存，不接触设备。
            std::thread::spawn(move || drop(pending));
        }
    }

    pub(super) fn event(
        &mut self,
        event: ExecEvent,
        node: &mut RawNode<RaftStorageView>,
        ctl: &ControlState,
        local: &mut String,
    ) {
        #[cfg(feature = "fdb")]
        let event = match event {
            ExecEvent::ChangerMoveProgress { round, deadline } => {
                let now = Instant::now();
                if self.round == Some(round)
                    && self.up >= 2
                    && now >= self.cooldown_until
                    && busy_owner(ctl, &self.cfg.group).is_some_and(|a| {
                        a.node == self.id && a.instance == self.instance && a.round == round
                    })
                    && self.permission.probing_move(now).map(|(r, d, ..)| (r, d))
                        == Some((round, deadline))
                    && let Some(changer) = self.changer.as_mut()
                {
                    // No Candidate report. Progress is only valid for the
                    // current busy owner and cannot qualify a new assignment.
                    changer.last_eligible = None;
                    if changer.next_progress.is_none_or(|next| now >= next) {
                        self.permission.repeat_move_busy(round);
                        changer.next_progress =
                            Some(now + (self.cfg.validity / 4).min(Duration::from_millis(500)));
                    }
                }
                return;
            }
            ExecEvent::ChangerPeerDeferred { activity, until } => {
                if self.changer.is_none()
                    || self.round.is_some()
                    || activity.node == self.id
                    || Instant::now() >= until
                    || busy_owner(ctl, &self.cfg.group) != Some(&activity)
                {
                    return;
                }
                ExecEvent::Capability {
                    drives: 1,
                    eligible: false,
                }
            }
            other => other,
        };
        let auto_fc_resume = matches!(
            &event,
            ExecEvent::FenceFailed {
                auto_fc_resume: true,
                ..
            }
        );
        match event {
            #[cfg(feature = "fdb")]
            ExecEvent::ReclaimPlacement(_)
            | ExecEvent::ChangerMoveProgress { .. }
            | ExecEvent::ChangerPeerDeferred { .. } => {}
            ExecEvent::Management { round, command } => self.report(round, command),
            ExecEvent::FileTask {
                task,
                round,
                pool,
                path,
                status,
                generation,
                reason,
            } => {
                self.report(
                    round,
                    Command::FileTask {
                        task,
                        round,
                        pool,
                        path,
                        status,
                        generation,
                        reason,
                    },
                );
            }
            ExecEvent::Capability { drives, eligible } => {
                self.drives = drives;
                if eligible {
                    self.up = self.up.saturating_add(1);
                } else {
                    // A local assignment can arrive before this negative
                    // observation is committed, even without a prior round.
                    self.invalidate_capability();
                }
                // 多库模式下单库通路丢失必须撤销该库资格，不能等待另一候选出现。
                // 其他库的许可由各自 Coordinator 继续维护。
                if !eligible
                    && self.scope.is_some()
                    && let Some(round) = self.round
                {
                    self.event(
                        ExecEvent::Lost {
                            round,
                            reason: "本库完整设备组或入口网络资格已失效".into(),
                        },
                        node,
                        ctl,
                        local,
                    );
                }
                let now = Instant::now();
                #[cfg(feature = "fdb")]
                if self.changer.is_some()
                    && self.up >= 2
                    && self.round.is_none()
                    && ctl.executor.is_none()
                    && let Some((round, started, _, _)) = self.permission.stopped_move()
                    && self.lost_fence_round == Some(round)
                    && ctl.history.last() == Some(&(round, self.id))
                    && now < self.cooldown_until
                    && now.duration_since(started) >= self.cooldown
                    && self.cooldown_until.duration_since(now)
                        <= Duration::from_millis(u64::from(
                            crate::scsi::inquiry::FC_PORT_VPD_TIMEOUT_MS,
                        ))
                {
                    // Only the stopped MOVE with a fresh matching catalog
                    // checkpoint gets credit for time already spent blocked.
                    self.cooldown_until = now;
                }
                let eligible = self.up >= 2 && now >= self.cooldown_until;
                if let Some(changer) = &mut self.changer {
                    changer.last_eligible = eligible.then_some(now);
                }
                // Keep probing. Suppress identical device reports while Raft
                // catches up, but never grant or refresh eligibility here.
                // A dropped proposal must be retried within the same bound.
                let refresh = (self.cfg.validity / 4).min(Duration::from_millis(500));
                let device = self
                    .scope
                    .as_deref()
                    .is_some_and(|s| s != super::multilib::GATEWAY);
                if device
                    && eligible
                    && self.pending_healthy.is_some_and(|(count, term, sent)| {
                        count == drives
                            && term == node.raft.term
                            && now.duration_since(sent) < refresh
                    })
                {
                    return;
                }
                if eligible
                    && device
                    && self.capability_refreshed(ctl, now)
                    && ctl.candidates.get(&self.id).is_some_and(|c| {
                        c.eligible
                            && c.instance == self.instance
                            && c.group == self.cfg.group
                            && c.drives == drives
                            && c.sequence == self.capability_sequence
                    })
                    && self
                        .capabilities
                        .get(&self.id)
                        .is_some_and(|&(instance, sequence, at)| {
                            instance == self.instance
                                && sequence == self.capability_sequence
                                && now.duration_since(at) < refresh
                        })
                {
                    return;
                }
                self.capability_sequence += 1;
                let proposed = self.propose(
                    node,
                    &Command::Candidate {
                        node: self.id,
                        instance: self.instance,
                        sequence: self.capability_sequence,
                        group: self.cfg.group.clone(),
                        drives,
                        eligible,
                    },
                );
                self.pending_healthy =
                    (proposed && eligible && device).then_some((drives, node.raft.term, now));
            }
            ExecEvent::Fenced { round } => self.report(
                round,
                Command::Fenced {
                    node: self.id,
                    round,
                },
            ),
            // Serving only confirms PR. Retain backoff across staggered
            // inventory failures until the library actually comes online.
            #[cfg(feature = "fdb")]
            ExecEvent::ChangerOnline { round } => {
                if self.round == Some(round) {
                    self.fc_fence_intervals = 3;
                }
            }
            ExecEvent::Serving { round, summary } => {
                if self.round == Some(round) {
                    *local = format!("轮次 {round}：恢复完成，等待发布。{summary}");
                    self.report(
                        round,
                        Command::ExecutorReady {
                            node: self.id,
                            round,
                        },
                    );
                }
            }
            ExecEvent::Committed {
                round,
                barcode,
                volume_uuid,
                generation,
                files_total,
                bytes_used,
                bytes_written,
                files,
                full,
            } => {
                if full
                    && ctl
                        .tape_summary
                        .get(&barcode)
                        .is_some_and(|s| s.generation > generation)
                {
                    self.report(
                        round,
                        Command::TapeState {
                            barcode,
                            state: super::state::tape_state::CHECK.into(),
                        },
                    );
                } else {
                    if self.round == Some(round) {
                        self.pending
                            .push_back(PendingReport::Catalog(Box::new(CatalogReport {
                                barcode,
                                volume_uuid,
                                generation,
                                files_total,
                                bytes_used,
                                bytes_written,
                                full,
                                files: files.into_iter().peekable(),
                                part: 0,
                                finished: false,
                            })));
                    } else if files.len() > 4096 {
                        std::thread::spawn(move || drop(files));
                    }
                }
            }
            ExecEvent::TapeState {
                round,
                barcode,
                state,
            }
            | ExecEvent::ReclaimAbandoned {
                round,
                barcode,
                state,
                ..
            } => self.report(round, Command::TapeState { barcode, state }),
            ExecEvent::Reclaimed {
                round,
                barcode,
                volume_uuid,
                ..
            } => self.report(
                round,
                Command::TapeReclaimed {
                    barcode,
                    volume_uuid,
                },
            ),
            ExecEvent::FenceFailed { round, reason, .. } | ExecEvent::Lost { round, reason } => {
                // Closing permission is immediate. Raft can apply Lost before
                // the worker returns from FDB. A late classification can only
                // extend this instance's cooldown, never revive a round.
                if auto_fc_resume && self.round.is_none() && self.lost_fence_round == Some(round) {
                    self.lost_fence_round = None;
                    self.cooldown_until = self
                        .cooldown_until
                        .max(Instant::now() + self.fence_cooldown(true));
                    self.invalidate_capability();
                    return;
                }
                if self.round == Some(round) {
                    self.permission.close(round);
                    self.lost_fence_round = (!auto_fc_resume).then_some(round);
                    self.cooldown_until = self
                        .cooldown_until
                        .max(Instant::now() + self.fence_cooldown(auto_fc_resume));
                    self.invalidate_capability();
                    *local = format!("轮次 {round} 已停止：{reason}");
                    self.report(
                        round,
                        Command::Abandoned {
                            node: self.id,
                            round,
                            reason,
                        },
                    );
                }
            }
        }
    }

    fn invalidate_capability(&mut self) {
        if let Some(changer) = &mut self.changer {
            changer.last_eligible = None;
        }
        self.pending_healthy = None;
        self.up = 0;
        if self.scope.is_some() {
            self.invalid_through = Some(self.capability_sequence);
        }
    }

    fn capability_refreshed(&self, ctl: &ControlState, now: Instant) -> bool {
        self.invalid_through.is_none_or(|sequence| {
            self.up >= 2
                && self.fresh(ctl, self.id, now)
                && ctl
                    .candidates
                    .get(&self.id)
                    .is_some_and(|c| c.instance == self.instance && c.sequence > sequence)
        })
    }

    pub(super) fn observe(&mut self, ctl: &ControlState, directory_idle: bool) {
        self.permission
            .observe_activity(ctl.device_activity.as_ref());
        let now = Instant::now();
        #[cfg(feature = "fdb")]
        if let Some(changer) = self.changer.as_mut() {
            if let Some((prior, _)) = &changer.progress
                && ready_owner_activity(ctl, &self.cfg.group).is_none_or(|a| {
                    a.node != prior.node || a.round != prior.round || a.instance != prior.instance
                })
            {
                changer.progress = None;
            }
            match busy_owner(ctl, &self.cfg.group) {
                Some(a) if changer.busy.as_ref().is_none_or(|(last, _)| last != a) => {
                    // Only a consecutive committed busy update is progress.
                    // A restored snapshot or an idle-to-busy transition is not.
                    changer.repeated = changer.busy.as_ref().is_some_and(|(last, _)| {
                        last.node == a.node
                            && last.instance == a.instance
                            && last.round == a.round
                            && last.sequence.checked_add(1) == Some(a.sequence)
                    });
                    if changer.repeated {
                        changer.progress = Some((a.clone(), now));
                    }
                    changer.busy = Some((a.clone(), now));
                }
                None => changer.busy = None,
                _ => {}
            }
        }
        for (&id, c) in &ctl.candidates {
            if id == self.id
                && c.instance == self.instance
                && c.sequence == self.capability_sequence
            {
                self.pending_healthy = None;
            }
            if self
                .capabilities
                .get(&id)
                .is_none_or(|(inst, seq, _)| (*inst, *seq) != (c.instance, c.sequence))
            {
                self.capabilities.insert(id, (c.instance, c.sequence, now));
            }
        }
        if directory_idle {
            while self.reports.front().is_some_and(|c| matches!(c,Command::ExecutorReport {sequence,..} if *sequence<=ctl.executor_report_sequence)) {
                self.reports.pop_front();
                // 已确认的报告立刻让出发送窗口；未确认的报告只按有界间隔重试。
                self.next_report = Instant::now();
            }
        }
    }

    /// This is a leader scheduling observation. Only ReadIndex confirmation
    /// grants permission, and the usual fencing still guards each command.
    pub(super) fn observe_busy_drive_check(
        &mut self,
        check: BusyDriveCheck,
        ctl: &ControlState,
        term: u64,
        now: Instant,
    ) {
        if check.matches(ctl, term, &self.cfg.group)
            && self.busy_owner_check.is_none_or(|(last, _)| {
                (last.term, last.round, last.serial) < (check.term, check.round, check.serial)
            })
        {
            self.busy_owner_check = Some((check, now));
        }
    }

    fn fresh(&self, ctl: &ControlState, id: u64, now: Instant) -> bool {
        ctl.candidates
            .get(&id)
            .is_some_and(|c| c.eligible && self.fresh_capability(id, c, now))
    }

    fn placement_candidate(&self, ctl: &ControlState, id: u64, now: Instant) -> bool {
        if !self.fresh(ctl, id, now) {
            return false;
        }
        self.changer.is_none()
            || ctl.executor.as_ref().is_some_and(|e| {
                e.node == id && ctl.candidates[&id].instance == ctl.executor_instance
            })
            || now.duration_since(self.capabilities[&id].2) < CHANGER_TAKEOVER_WINDOW
    }

    fn fresh_capability(&self, id: u64, candidate: &Candidate, now: Instant) -> bool {
        candidate.group == self.cfg.group
            && self
                .capabilities
                .get(&id)
                .is_some_and(|(instance, sequence, at)| {
                    *instance == candidate.instance
                        && *sequence == candidate.sequence
                        && now.duration_since(*at) < self.cfg.validity * 2
                })
    }

    #[cfg(feature = "fdb")]
    pub(super) fn has_visible_device(&self, ctl: &ControlState, now: Instant) -> bool {
        // Dynamic device actors report one slot after successfully opening the
        // scoped device. Eligibility also requires warm-up and fence cooldown.
        ctl.candidates.iter().any(|(&id, candidate)| {
            candidate.drives > 0 && self.fresh_capability(id, candidate, now)
        })
    }

    #[cfg(feature = "fdb")]
    fn drive_probe_observation(
        &self,
        ctl: &ControlState,
        now: Instant,
    ) -> Option<(super::drive::probe::Role, Option<bool>)> {
        use super::drive::probe::Role;
        let owner = ctl.executor.as_ref()?;
        // A quiet standby's own candidate expires naturally. It can remain
        // quiet only for this exact, still-fresh busy owner. This exception
        // affects scheduling alone, never placement, visibility or permission.
        if owner.node != self.id
            && self.up >= 2
            && now >= self.cooldown_until
            && self
                .permission
                .device_probe
                .get()
                .is_some_and(|p| p.waiting_for(owner.round))
            && self.fresh(ctl, owner.node, now)
            && busy_owner(ctl, &self.cfg.group).is_some()
            && ctl.candidates.get(&self.id).is_some_and(|c| {
                c.eligible && c.instance == self.instance && c.group == self.cfg.group
            })
        {
            return Some((Role::Standby(owner.round), Some(true)));
        }
        if !ctl.executor_ready
            || !owner.fenced
            || self.up < 2
            || now < self.cooldown_until
            || !self.fresh(ctl, self.id, now)
            || !self.fresh(ctl, owner.node, now)
            || ctl.candidates.get(&self.id)?.instance != self.instance
            || ctl.candidates.get(&owner.node)?.instance != ctl.executor_instance
            || !self.capability_refreshed(ctl, now)
        {
            return None;
        }
        let role = if owner.node == self.id {
            self.permission
                .allows(owner.round, Phase::Serving)
                .then_some(Role::Serving(owner.round))?
        } else {
            Role::Standby(owner.round)
        };
        let busy = ctl
            .device_activity
            .as_ref()
            .filter(|activity| {
                activity.node == owner.node
                    && activity.instance == ctl.executor_instance
                    && activity.round == owner.round
            })
            .map(|activity| activity.busy);
        Some((role, busy))
    }

    pub(super) fn tick(
        &mut self,
        node: &mut RawNode<RaftStorageView>,
        ctl: &ControlState,
        directory_ready: bool,
        exec: &Sender<ExecRequest>,
        local: &mut String,
    ) {
        let now = Instant::now();
        let own = ctl
            .executor
            .as_ref()
            .filter(|e| e.node == self.id && ctl.executor_instance == self.instance)
            .map(|e| e.round);
        if own != self.round {
            #[cfg(feature = "fdb")]
            if let Some(probe) = self.permission.device_probe.get() {
                // Serialize a new assignment against a standby entering a wait.
                probe.assignment_changed();
            }
            if let Some(round) = self.round.take() {
                self.permission.close(round);
                let _ = exec.send(ExecRequest::Stop {
                    round: Some(round),
                    reason: "设备 owner 已变更".into(),
                });
            }
            if own.is_some() {
                self.lost_fence_round = None;
            }
            self.round = own;
            self.started_at = now;
            self.started = false;
            self.recovering = false;
            self.report_sequence = 0;
            self.next_report = now;
            self.reports.clear();
            self.retire_pending();
            self.checks.clear();
            self.next_check = now;
        }
        if let Some(round) = own {
            while let Some(update) = self.permission.next_activity() {
                if update.round == round {
                    self.report(
                        round,
                        Command::DeviceActivity {
                            sequence: update.sequence,
                            busy: update.busy,
                        },
                    );
                }
            }
            let e = ctl.executor.as_ref().unwrap();
            let phase = if ctl.executor_ready {
                Phase::Serving
            } else if e.fenced {
                Phase::Execution
            } else {
                Phase::Fencing
            };
            let alive = self.permission.allows(round, Phase::Fencing)
                || self.permission.allows(round, Phase::Execution)
                || self.permission.allows(round, Phase::Serving);
            if (!directory_ready
                || (self.started && !alive && !self.permission.classifying_failure(round, now))
                || (!self.started
                    && !alive
                    && now.duration_since(self.started_at) > self.cfg.validity))
                && now >= self.cooldown_until
            {
                self.event(
                    ExecEvent::Lost {
                        round,
                        reason: "目录未就绪或多数派执行许可已失效".into(),
                    },
                    node,
                    ctl,
                    local,
                );
                let _ = exec.send(ExecRequest::Stop {
                    round: Some(round),
                    reason: local.clone(),
                });
            }
            if directory_ready && now >= self.cooldown_until && now >= self.next_check {
                let term = node.raft.term;
                self.checks.retain(|check| {
                    check.term == term && check.phase == phase && check.deadline > now
                });
                // Later reads overlap earlier ones without superseding their original deadlines.
                if self.checks.len() == OWNER_CHECKS_PER_VALIDITY as usize {
                    self.checks.pop_front();
                }
                self.serial += 1;
                let scope = self.scope.as_deref().unwrap_or("");
                let busy = ctl.device_activity.as_ref().and_then(|activity| {
                    let check = BusyDriveCheck {
                        node: self.id,
                        instance: self.instance,
                        round,
                        serial: self.serial,
                        term,
                        activity: activity.sequence,
                    };
                    (scope.starts_with("@drive/")
                        && self.permission.command_in_flight(round, now)
                        && check.matches(ctl, term, &self.cfg.group))
                    .then_some(check)
                });
                let context = if let Some(busy) = busy {
                    let context = busy.encode(scope);
                    if node.raft.state == StateRole::Leader {
                        self.observe_busy_drive_check(busy, ctl, term, now);
                    }
                    context
                } else {
                    format!(
                        "owner:{scope}:{}:{}:{round}:{}",
                        self.id, self.instance, self.serial
                    )
                    .into_bytes()
                };
                self.checks.push_back(Check {
                    context: context.clone(),
                    term,
                    round,
                    phase,
                    deadline: now + self.cfg.validity,
                });
                node.read_index(context);
                self.next_check = now + self.cfg.validity / OWNER_CHECKS_PER_VALIDITY;
            }
            #[cfg(feature = "fdb")]
            let path_checked = self
                .permission
                .device_probe
                .get()
                .is_none_or(|p| p.ready_to_fence());
            #[cfg(not(feature = "fdb"))]
            let path_checked = true;
            if !self.started
                && path_checked
                && self.catalog_ready
                && self.capability_refreshed(ctl, now)
                // A delayed assignment or snapshot can arrive while this
                // node's independent probe is still waiting on the device.
                && self.changer.as_ref().is_none_or(|changer| {
                    changer.last_eligible.is_some_and(|at| now.duration_since(at) < CHANGER_TAKEOVER_WINDOW)
                })
                && self.permission.allows(round, Phase::Fencing)
            {
                self.started = true;
                *local = format!("轮次 {round}：正在隔离设备");
                let _ = exec.send(ExecRequest::Takeover { round });
            }
            if self.started
                && !self.recovering
                && self.catalog_ready
                && e.fenced
                && self.permission.allows(round, Phase::Execution)
            {
                self.recovering = true;
                *local = format!("轮次 {round}：隔离已提交，正在恢复卷");
                let _ = exec.send(ExecRequest::Recover { round });
            }
            if ctl.executor_ready && self.permission.allows(round, Phase::Serving) {
                *local = format!(
                    "轮次 {round}：服务中（设备 owner，控制 Leader {}）",
                    node.raft.leader_id
                );
            }
            if now >= self.next_report {
                self.prepare_report();
                if let Some(cmd) = self.reports.front() {
                    self.propose(node, cmd);
                    self.next_report = now + (self.cfg.validity / 4).min(Duration::from_secs(1));
                }
            }
        }
        #[cfg(feature = "fdb")]
        if let Some(changer) = self.changer.as_ref() {
            let peer = changer.busy.as_ref().and_then(|(a, at)| {
                let until = *at + CHANGER_TAKEOVER_WINDOW.min(self.cfg.validity);
                (a.node != self.id
                    && (changer.repeated || self.fresh(ctl, a.node, now))
                    && directory_ready
                    && node.raft.leader_id != 0
                    && now < until
                    && busy_owner(ctl, &self.cfg.group) == Some(a))
                .then(|| (a.clone(), until))
            });
            *self
                .permission
                .busy_changer_peer
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = peer;
        }
        #[cfg(feature = "fdb")]
        if let Some(probe) = self.permission.device_probe.get() {
            let (role, busy) = if directory_ready && node.raft.leader_id != 0 {
                self.drive_probe_observation(ctl, now)
                    .map(|(role, busy)| (Some(role), busy))
                    .unwrap_or_default()
            } else {
                (None, None)
            };
            let changer = self
                .changer
                .as_ref()
                .and_then(|_| ctl.device_activity.as_ref());
            probe.update_scoped(role, busy, self.cfg.validity, now, changer);
        }
        self.schedule(node, ctl, directory_ready);
    }

    pub(super) fn schedule(
        &mut self,
        node: &mut RawNode<RaftStorageView>,
        ctl: &ControlState,
        directory_ready: bool,
    ) {
        let now = Instant::now();
        if node.raft.state == StateRole::Leader && now >= self.next_assign {
            let term = node.raft.term;
            if self.scheduler_term.is_none_or(|(last, _)| last != term) {
                self.scheduler_term = Some((term, now));
            }
            // Give the current busy owner two ReadIndex periods to learn the
            // new Leader. Explicit path loss is excluded by busy_owner.
            let election_grace = self
                .scope
                .as_deref()
                .is_some_and(|s| s.starts_with("@drive/"))
                && now.duration_since(self.scheduler_term.unwrap().1)
                    < (self.cfg.validity / OWNER_CHECKS_PER_VALIDITY) * 2
                && busy_owner(ctl, &self.cfg.group).is_some();
            #[cfg(feature = "fdb")]
            // Idle can commit just before the first complete post-MOVE probe.
            // Bridge only the original owner, never past the last progress
            // report's validity. Idle itself cannot start or renew this bound.
            let changer_active = self
                .changer
                .as_ref()
                .and_then(|c| c.progress.as_ref())
                .is_some_and(|(last, at)| {
                    now.duration_since(*at) < self.cfg.validity
                        && ready_owner_activity(ctl, &self.cfg.group).is_some_and(|a| {
                            a.node == last.node
                                && a.instance == last.instance
                                && a.round == last.round
                        })
                });
            #[cfg(not(feature = "fdb"))]
            let changer_active = false;
            let healthy_owner = ctl.executor.as_ref().is_some_and(|e| {
                self.fresh(ctl, e.node, now)
                    && ctl
                        .candidates
                        .get(&e.node)
                        .is_some_and(|c| c.instance == ctl.executor_instance)
            }) || self.busy_owner_check.is_some_and(|(check, at)| {
                now.duration_since(at) < self.cfg.validity
                    && check.matches(ctl, term, &self.cfg.group)
            }) || election_grace
                || changer_active;
            let (chosen, replace) = if let Some(preference) = self.placement.as_mut() {
                let owner = ctl
                    .executor
                    .as_ref()
                    .map(|e| (e.node, ctl.executor_instance, e.round));
                if preference.owner != owner {
                    preference.owner = owner;
                    preference.since = now;
                }
                // 失效 owner 可立即替换；健康迁移须等当前轮次恢复完成、目标稳定。
                // 短目录任务只阻止当下迁移，不清空稳定期，避免周期快照饿死再均衡。
                if !ctl.executor_ready {
                    preference.since = now;
                }
                let stable = now.duration_since(preference.since) >= self.cfg.validity * 2
                    && self.catalog_ready
                    && directory_ready;
                let target = preference.target;
                let chosen = target
                    .filter(|(id, instance)| {
                        self.placement_candidate(ctl, *id, now)
                            && ctl.candidates[id].instance == *instance
                    })
                    .map(|(id, _)| id);
                let differs =
                    chosen.is_some_and(|id| ctl.executor.as_ref().is_none_or(|e| e.node != id));
                (
                    chosen,
                    !healthy_owner || (differs && stable && !self.reclaim_check_pending),
                )
            } else {
                // 单库与 gateway 保留 Leader 优先；设备库由多库主循环统一分散。
                let leader_should_own = self.fresh(ctl, self.id, now)
                    && ctl.executor.as_ref().is_none_or(|e| e.node != self.id);
                let chosen = std::iter::once(self.id)
                    .chain(ctl.candidates.keys().copied().filter(|id| *id != self.id))
                    .find(|id| self.fresh(ctl, *id, now));
                (chosen, leader_should_own || !healthy_owner)
            };
            if ctl.catalog_quiesce_index.is_some() && ctl.catalog_frozen_index.is_none() {
                // 暂停期间 AssignExecutor 会被状态机拒绝。重启/失联的旧实例
                // 不能再提交自己的退出报告，须经多数派撤销后才能完成冻结。
                if !healthy_owner && let Some(owner) = ctl.executor.as_ref() {
                    self.propose(
                        node,
                        &Command::Abandoned {
                            node: owner.node,
                            round: owner.round,
                            reason: "旧目录已暂停，撤销失效的 owner 实例".into(),
                        },
                    );
                }
            } else if replace {
                if let Some(id) = chosen {
                    let instance = ctl.candidates[&id].instance;
                    let command = if healthy_owner {
                        ctl.device_activity
                            .as_ref()
                            .filter(|a| {
                                !a.busy
                                    && ctl.executor_ready
                                    && a.instance == ctl.executor_instance
                                    && ctl.executor.as_ref().is_some_and(|e| {
                                        e.fenced && e.node == a.node && e.round == a.round
                                    })
                            })
                            .map(|a| Command::RebalanceExecutor {
                                node: id,
                                instance,
                                term: node.raft.term,
                                expected_round: a.round,
                                expected_instance: a.instance,
                                idle_sequence: a.sequence,
                                group: self.cfg.group.clone(),
                            })
                    } else {
                        Some(Command::AssignExecutor {
                            node: id,
                            instance,
                            term: node.raft.term,
                            expected_round: ctl.executor.as_ref().map(|e| e.round),
                            group: self.cfg.group.clone(),
                        })
                    };
                    if let Some(command) = command {
                        self.propose(node, &command);
                    }
                } else if self.scope.is_some()
                    && let Some(owner) = ctl.executor.as_ref()
                {
                    // 重启后旧实例可能永远不再上报 Abandoned；没有任何合格候选时显式撤销旧 owner。
                    self.propose(
                        node,
                        &Command::Abandoned {
                            node: owner.node,
                            round: owner.round,
                            reason: "本库没有具备有效完整通路的候选节点".into(),
                        },
                    );
                }
            }
            self.next_assign = now + Duration::from_millis(100);
        }
    }

    pub(super) fn confirm(
        &mut self,
        reads: Vec<ReadState>,
        node: &RawNode<RaftStorageView>,
        ctl: &ControlState,
        applied: u64,
        directory_ready: bool,
    ) {
        if !directory_ready || ctl.executor_instance != self.instance || reads.is_empty() {
            return;
        }
        let current_phase = if ctl.executor_ready {
            Phase::Serving
        } else if ctl.executor.as_ref().is_some_and(|e| e.fenced) {
            Phase::Execution
        } else {
            Phase::Fencing
        };
        let Some(executor) = ctl.executor.as_ref().filter(|e| e.node == self.id) else {
            return;
        };
        let now = Instant::now();
        let Some(confirmed) = self.checks.iter().rposition(|check| {
            check.term == node.raft.term
                && check.phase == current_phase
                && check.round == executor.round
                && check.deadline > now
                && reads
                    .iter()
                    .any(|r| r.request_ctx == check.context && r.index <= applied)
        }) else {
            return;
        };
        let check = &self.checks[confirmed];
        self.permission
            .renew(check.round, check.phase, check.deadline);
        self.checks.drain(..=confirmed);
    }
}

#[cfg(test)]
mod placement_tests {
    #[test]
    fn duplicate_healthy_device_probes_yield_to_raft_permission_traffic() {
        let mut case = Case::new();
        case.coordinator.set_scope("@drive/ACQ/D".into(), false);
        let probe = |case: &mut Case, eligible| {
            case.coordinator.event(
                ExecEvent::Capability {
                    drives: usize::from(eligible),
                    eligible,
                },
                &mut case.node,
                &case.control,
                &mut String::new(),
            )
        };
        // Apply the first warm-up report as ineligible. Case::new otherwise
        // seeds the same sequence with an already-eligible candidate.
        probe(&mut case, true);
        case.control.candidates.get_mut(&2).unwrap().eligible = false;
        probe(&mut case, true);
        let first = case.coordinator.capability_sequence;
        assert_eq!(first, 2);
        let candidate = case.control.candidates.get_mut(&2).unwrap();
        candidate.sequence = first;
        candidate.eligible = true;
        case.coordinator.observe(&case.control, true);
        let index = case.node.raft.raft_log.last_index();
        for _ in 0..8 {
            probe(&mut case, true);
        }
        assert_eq!(
            case.node.raft.raft_log.last_index(),
            index,
            "unchanged path flooded Raft"
        );
        let previous = case.coordinator.capabilities[&2].2;
        case.coordinator.capabilities.get_mut(&2).unwrap().2 =
            previous - Duration::from_millis(500);
        probe(&mut case, true);
        assert_eq!(case.coordinator.capability_sequence, first + 1);
        assert_eq!(
            case.coordinator.capabilities[&2].2,
            previous - Duration::from_millis(500)
        );
        let first = case.coordinator.capability_sequence;
        // A delayed Raft apply must not amplify probe traffic. The previous
        // report remains the only evidence until the refresh actually commits.
        for _ in 0..8 {
            probe(&mut case, true);
        }
        assert_eq!(
            case.coordinator.capability_sequence, first,
            "in-flight refresh duplicated"
        );
        assert_eq!(
            case.coordinator.capabilities[&2].2,
            previous - Duration::from_millis(500)
        );
        case.coordinator.pending_healthy.as_mut().unwrap().2 -= Duration::from_millis(500);
        probe(&mut case, true);
        assert_eq!(
            case.coordinator.capability_sequence,
            first + 1,
            "lost proposal must retry"
        );
        let first = case.coordinator.capability_sequence;
        probe(&mut case, false);
        assert_eq!(case.coordinator.capability_sequence, first + 1);
        probe(&mut case, true);
        probe(&mut case, true);
        assert_eq!(case.coordinator.capability_sequence, first + 3);
    }
    #[test]
    fn pending_changer_probe_does_not_mask_new_term_or_device_change() {
        let mut case = Case::new();
        case.coordinator.set_scope("LIB".into(), true);
        let probe = |case: &mut Case, drives| {
            case.coordinator.event(
                ExecEvent::Capability {
                    drives,
                    eligible: true,
                },
                &mut case.node,
                &case.control,
                &mut String::new(),
            );
            case.coordinator.capability_sequence
        };
        assert_eq!(probe(&mut case, 1), 1);
        // Sequence one is the ineligible warm-up, not the seeded healthy path.
        case.control.candidates.get_mut(&2).unwrap().eligible = false;
        assert_eq!(probe(&mut case, 1), 2);
        assert_eq!(probe(&mut case, 1), 2);
        assert_eq!(probe(&mut case, 2), 3);
        case.node.raft.term += 1;
        assert_eq!(probe(&mut case, 2), 4);
        case.coordinator.invalidate_capability();
        assert!(case.coordinator.pending_healthy.is_none());
        assert_eq!(probe(&mut case, 2), 5);
        assert!(
            !case
                .coordinator
                .capability_refreshed(&case.control, Instant::now())
        );
    }
    #[test]
    fn path_loss_before_local_assignment_invalidates_old_eligibility() {
        let mut case = Case::new();
        case.coordinator.set_scope("@drive/ACQ/D".into(), false);
        case.coordinator.capability_sequence = 1;
        case.coordinator.event(
            ExecEvent::Capability {
                drives: 0,
                eligible: false,
            },
            &mut case.node,
            &case.control,
            &mut String::new(),
        );
        assert!(case.coordinator.round.is_none());
        case.control
            .apply(43, &Command::Takeover { node: 2, term: 1 });
        case.control.executor_instance = 1;
        assert!(case.coordinator.permission.renew(
            43,
            Phase::Fencing,
            Instant::now() + Duration::from_secs(5)
        ));
        case.tick();
        assert!(
            !case.coordinator.started,
            "local probe loss must fence a new assignment before the report commits"
        );
    }
    #[test]
    fn reassigned_before_capability_refresh_cannot_start_reload() {
        let mut case = Case::new();
        case.coordinator.set_scope("@drive/ACQ/D".into(), false);
        case.coordinator.capability_sequence = 1;
        case.control.executor.as_mut().unwrap().node = 2;
        case.coordinator.set_placement(Some((2, 1)));
        case.tick();
        case.coordinator.event(
            ExecEvent::Lost {
                round: 42,
                reason: "release".into(),
            },
            &mut case.node,
            &case.control,
            &mut String::new(),
        );
        // The next assignment overtakes the first post-release capability
        // report. It refers to the same instance but the old eligible probe.
        case.control
            .apply(43, &Command::Takeover { node: 2, term: 1 });
        case.control.executor_instance = 1;
        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(
            case.coordinator
                .permission
                .renew(43, Phase::Fencing, deadline)
        );
        case.tick();
        assert!(
            !case
                .requests
                .try_iter()
                .any(|r| matches!(r, ExecRequest::Takeover { round: 43 })),
            "stale eligibility started reload before the cooldown report"
        );
        for sequence in 2..=3 {
            case.coordinator.event(
                ExecEvent::Capability {
                    drives: 1,
                    eligible: true,
                },
                &mut case.node,
                &case.control,
                &mut String::new(),
            );
            case.tick();
            assert!(!case.coordinator.started);
            let c = case.control.candidates.get_mut(&2).unwrap();
            c.sequence = sequence;
            c.eligible = sequence == 3;
            case.coordinator.observe(&case.control, true);
        }
        case.tick();
        assert!(
            case.requests
                .try_iter()
                .any(|r| matches!(r, ExecRequest::Takeover { round: 43 }))
        );
    }
    use super::super::raft_store::RaftStore;
    use super::super::state::Candidate;
    use super::*;
    use std::sync::mpsc;

    struct Case {
        root: std::path::PathBuf,
        coordinator: Coordinator,
        node: RawNode<RaftStorageView>,
        control: ControlState,
        exec: Sender<ExecRequest>,
        requests: mpsc::Receiver<ExecRequest>,
        _store: RaftStore,
    }
    impl Case {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("placement-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let store = RaftStore::open(&root.join("raft.db"), &[2]).unwrap();
            let mut node = RawNode::new(
                &raft::Config {
                    id: 2,
                    ..Default::default()
                },
                store.raft_storage(),
                &slog::Logger::root(slog::Discard, slog::o!()),
            )
            .unwrap();
            node.campaign().unwrap();
            let (exec, requests) = mpsc::channel();
            let mut coordinator = Coordinator::new(
                2,
                1,
                CoordinationConfig {
                    group: "lib".into(),
                    validity: Duration::from_secs(6),
                },
                Duration::ZERO,
                &exec,
            )
            .unwrap();
            let mut control = ControlState::default();
            control.apply(42, &Command::Takeover { node: 1, term: 1 });
            control.executor_instance = 1;
            control.executor.as_mut().unwrap().fenced = true;
            control.executor_ready = true;
            control.device_activity = Some(super::super::permission::DeviceActivityState {
                node: 1,
                instance: 1,
                round: 42,
                sequence: 1,
                busy: false,
            });
            for id in 1..=3 {
                control.candidates.insert(
                    id,
                    Candidate {
                        instance: 1,
                        sequence: 1,
                        group: "lib".into(),
                        drives: 1,
                        eligible: true,
                    },
                );
            }
            coordinator.observe(&control, true);
            Self {
                root,
                coordinator,
                node,
                control,
                exec,
                requests,
                _store: store,
            }
        }
        fn tick(&mut self) {
            self.coordinator.next_assign = Instant::now();
            self.coordinator.tick(
                &mut self.node,
                &self.control,
                true,
                &self.exec,
                &mut String::new(),
            );
        }
        fn stable(&mut self) {
            let preference = self.coordinator.placement.as_mut().unwrap();
            preference.owner = Some((1, 1, 42));
            preference.since =
                Instant::now() - self.coordinator.cfg.validity * 2 - Duration::from_millis(1);
        }
        fn last_command(&mut self) -> Command {
            let ready = self.node.ready();
            let data = &ready.entries().last().unwrap().data;
            if self.coordinator.scope.is_some() {
                let envelope: serde_json::Value = serde_json::from_slice(data).unwrap();
                Command::decode(&serde_json::to_vec(&envelope["command"]).unwrap()).unwrap()
            } else {
                Command::decode(data).unwrap()
            }
        }
    }
    impl Drop for Case {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn paused_standby_assignment_waits_for_a_full_open_before_fencing() {
        use super::super::drive::probe::{Evidence, Role, Schedule};
        use super::super::executor::DeviceKind;
        let mut case = Case::new();
        case.coordinator.set_scope("@drive/ACQ/D".into(), false);
        let p = Arc::new(Schedule::default());
        case.coordinator
            .permission
            .device_probe
            .set(p.clone())
            .unwrap();
        let now = Instant::now();
        p.update(
            Some(Role::Standby(42)),
            Some(true),
            case.coordinator.cfg.validity,
            now,
        );
        p.begin_probe();
        p.checked(Evidence::Full);
        assert!(p.defer(now, DeviceKind::Drive));
        // The old owner disappeared first. Its absence already removed
        // the standby hint before the assignment reached this node.
        p.update(None, None, case.coordinator.cfg.validity, now);
        assert!(!p.begin_probe());
        case.control
            .apply(43, &Command::Takeover { node: 2, term: 1 });
        case.control.executor_instance = 1;
        assert!(case.coordinator.permission.renew(
            43,
            Phase::Fencing,
            now + Duration::from_secs(5)
        ));
        case.tick();
        assert!(!case.coordinator.started);
        assert!(
            !p.checked(Evidence::Full),
            "pre-assignment open released standby"
        );
        case.tick();
        assert!(!case.coordinator.started);
        assert!(!p.begin_probe());
        p.checked(Evidence::Limited);
        case.tick();
        assert!(!case.coordinator.started);
        assert!(!p.begin_probe());
        p.checked(Evidence::Full);
        case.tick();
        assert!(
            case.requests
                .try_iter()
                .any(|r| matches!(r, ExecRequest::Takeover { round: 43 }))
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn paused_standby_cannot_renew_its_candidate_or_follow_a_dead_owner() {
        use super::super::drive::probe::{Evidence, Role, Schedule};
        use super::super::executor::DeviceKind;
        let mut case = Case::new();
        let c = &mut case.coordinator;
        c.up = 2;
        let ctl = &mut case.control;
        ctl.device_activity.as_mut().unwrap().busy = true;
        let p = Arc::new(Schedule::default());
        c.permission.device_probe.set(p.clone()).unwrap();
        let now = Instant::now();
        let role = Some(Role::Standby(42));
        p.update(role, Some(true), c.cfg.validity, now);
        p.begin_probe();
        p.checked(Evidence::Full);
        assert!(p.defer(now, DeviceKind::Drive));
        c.capabilities.get_mut(&2).unwrap().2 = now - c.cfg.validity * 3;
        assert!(!c.placement_candidate(ctl, 2, now));
        assert_eq!(
            c.drive_probe_observation(ctl, now),
            Some((role.unwrap(), Some(true)))
        );
        assert!(!c.placement_candidate(ctl, 2, now));
        ctl.device_activity.as_mut().unwrap().busy = false;
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        ctl.device_activity.as_mut().unwrap().busy = true;
        ctl.candidates.get_mut(&1).unwrap().eligible = false;
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        ctl.candidates.get_mut(&1).unwrap().eligible = true;
        assert_eq!(
            c.drive_probe_observation(ctl, now + c.cfg.validity * 2),
            None
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn adaptive_probing_requires_fresh_identity_and_a_serving_owner() {
        use crate::daemon::drive::probe::Role;
        let mut case = Case::new();
        let c = &mut case.coordinator;
        let ctl = &mut case.control;
        let now = Instant::now();
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        c.up = 2;
        assert_eq!(
            c.drive_probe_observation(ctl, now),
            Some((Role::Standby(42), Some(false)))
        );
        let original_activity = ctl.device_activity.clone().unwrap();
        let mut activity = original_activity.clone();
        activity.busy = true;
        ctl.device_activity = Some(activity.clone());
        assert_eq!(
            c.drive_probe_observation(ctl, now),
            Some((Role::Standby(42), Some(true)))
        );
        for mismatch in [
            crate::daemon::permission::DeviceActivityState {
                node: 3,
                ..activity.clone()
            },
            crate::daemon::permission::DeviceActivityState {
                instance: 2,
                ..activity.clone()
            },
            crate::daemon::permission::DeviceActivityState {
                round: 41,
                ..activity.clone()
            },
        ] {
            ctl.device_activity = Some(mismatch);
            assert_eq!(
                c.drive_probe_observation(ctl, now),
                Some((Role::Standby(42), None))
            );
        }
        ctl.device_activity = None;
        assert_eq!(
            c.drive_probe_observation(ctl, now),
            Some((Role::Standby(42), None))
        );
        ctl.device_activity = Some(original_activity);
        assert_eq!(
            c.drive_probe_observation(ctl, now + c.cfg.validity * 2),
            None
        );
        ctl.executor_ready = false;
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        ctl.executor_ready = true;
        ctl.executor_instance = 2;
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        ctl.executor_instance = 1;
        ctl.executor.as_mut().unwrap().node = c.id;
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        assert!(c.permission.renew(42, Phase::Serving, now + c.cfg.validity));
        assert_eq!(
            c.drive_probe_observation(ctl, now),
            Some((Role::Serving(42), None))
        );
        let activity = ctl.device_activity.as_mut().unwrap();
        activity.node = c.id;
        activity.busy = true;
        assert_eq!(
            c.drive_probe_observation(ctl, now),
            Some((Role::Serving(42), Some(true)))
        );
        c.permission.close(42);
        assert_eq!(c.drive_probe_observation(ctl, now), None);
        ctl.executor.as_mut().unwrap().node = 1;
        c.invalidate_capability();
        assert_eq!(c.drive_probe_observation(ctl, now), None);
    }

    #[test]
    fn accepts_older_unexpired_read_index_after_sending_the_next_check() {
        let mut case = Case::new();
        case.control.executor.as_mut().unwrap().node = 2;
        case.coordinator.set_placement(Some((2, 1)));
        case.tick();

        let first = case.coordinator.checks.back().unwrap();
        let first_context = first.context.clone();
        let first_deadline = first.deadline;
        case.coordinator.next_check = Instant::now();
        case.tick();
        let next_context = case.coordinator.checks.back().unwrap().context.clone();
        assert_ne!(first_context, next_context);

        case.coordinator.confirm(
            vec![ReadState {
                index: 43,
                request_ctx: first_context.clone(),
            }],
            &case.node,
            &case.control,
            42,
            true,
        );
        assert!(!case.coordinator.permission.allows(42, Phase::Serving));

        case.coordinator.confirm(
            vec![ReadState {
                index: 43,
                request_ctx: first_context,
            }],
            &case.node,
            &case.control,
            43,
            true,
        );
        assert_eq!(
            case.coordinator.permission.deadline(42, Phase::Serving),
            Some(first_deadline)
        );

        case.coordinator.permission.close(42);
        case.coordinator.confirm(
            vec![ReadState {
                index: 43,
                request_ctx: next_context,
            }],
            &case.node,
            &case.control,
            43,
            true,
        );
        assert!(!case.coordinator.permission.allows(42, Phase::Serving));
    }

    #[test]
    fn submits_first_busy_report_after_idle_without_waiting_for_retry() {
        let mut case = Case::new();
        case.control.executor.as_mut().unwrap().node = 2;
        case.coordinator.set_placement(Some((2, 1)));
        case.tick();

        let idle_index = case.node.raft.raft_log.last_index();
        case.coordinator.report(
            42,
            Command::DeviceActivity {
                sequence: 2,
                busy: true,
            },
        );
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), idle_index + 1);
        assert!(matches!(
            case.last_command(),
            Command::ExecutorReport {
                round: 42,
                sequence: 1,
                command,
                ..
            } if matches!(*command, Command::DeviceActivity { sequence: 2, busy: true })
        ));

        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), idle_index + 1);
    }

    #[test]
    fn placement_keeps_a_balanced_follower_owner_instead_of_preferring_the_leader() {
        let mut case = Case::new();
        case.coordinator.set_placement(Some((1, 1)));
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
    }

    #[test]
    fn placement_rebalances_only_after_stability_then_uses_the_normal_raft_command() {
        let mut case = Case::new();
        case.coordinator.set_placement(Some((3, 1)));
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(
            case.node.raft.raft_log.last_index(),
            before,
            "健康 owner 不得立即迁移"
        );
        case.stable();
        case.coordinator.reclaim_check_pending = true;
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
        case.coordinator.reclaim_check_pending = false;
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::RebalanceExecutor {
                node: 3,
                instance: 1,
                expected_round: 42,
                ..
            }
        ));
        assert!(
            case.requests.try_iter().all(|request| !matches!(
                request,
                ExecRequest::Takeover { .. } | ExecRequest::Recover { .. }
            )),
            "placement 只提案，不能绕过多数派和 fencing 发设备请求"
        );
        assert_eq!(
            case.control.executor.as_ref().unwrap().node,
            1,
            "未提交前不改变实际 owner"
        );
    }

    #[test]
    fn positioning_owner_survives_a_blocked_probe_but_can_still_fail_over() {
        let mut case = Case::new();
        let now = Instant::now();
        case.coordinator.set_scope("@drive/LIB/D1".into(), false);
        case.coordinator.set_placement(Some((3, 1)));
        case.stable();
        let activity = case.control.device_activity.as_mut().unwrap();
        activity.busy = true;
        activity.sequence = 2;
        case.coordinator.capabilities.get_mut(&1).unwrap().2 =
            now - case.coordinator.cfg.validity * 2;
        let term = case.node.raft.term;
        let peer = RaftStore::open(&case.root.join("peer.db"), &[1, 2]).unwrap();
        let mut owner = RawNode::new(
            &raft::Config {
                id: 1,
                ..Default::default()
            },
            peer.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        owner.raft.become_follower(term, 2);
        owner.read_index(format!("owner-busy:@drive/LIB/D1:1:1:42:1:{term}:2").into_bytes());
        let message = owner.raft.msgs.pop().unwrap();
        assert!(BusyDriveCheck::from_read_index(&message, 3).is_none());
        let (scope, check) = BusyDriveCheck::from_read_index(&message, 2).unwrap();
        assert_eq!(scope, "@drive/LIB/D1");
        case.coordinator
            .observe_busy_drive_check(check, &case.control, term, now);
        assert_eq!(case.coordinator.busy_owner_check.unwrap().1, now);
        case.coordinator.scheduler_term = Some((term, now - case.coordinator.cfg.validity));
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
        assert!(!case.coordinator.fresh(&case.control, 1, now));

        // A duplicate, another activity or an earlier term cannot refresh
        // the owner observation. The next healthy candidate can then fence.
        let expired = now - case.coordinator.cfg.validity;
        case.coordinator.scheduler_term = Some((term, expired));
        case.coordinator.busy_owner_check.as_mut().unwrap().1 = expired;
        case.coordinator
            .observe_busy_drive_check(check, &case.control, term, now);
        case.coordinator.observe_busy_drive_check(
            BusyDriveCheck {
                serial: 2,
                activity: 1,
                ..check
            },
            &case.control,
            term,
            now,
        );
        case.coordinator.observe_busy_drive_check(
            BusyDriveCheck {
                serial: 2,
                term: term - 1,
                ..check
            },
            &case.control,
            term,
            now,
        );
        assert_eq!(case.coordinator.busy_owner_check.unwrap().1, expired);
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::AssignExecutor {
                node: 3,
                expected_round: Some(42),
                ..
            }
        ));
    }

    #[test]
    fn positioning_owner_gets_bounded_time_to_contact_the_new_leader() {
        let mut case = Case::new();
        case.coordinator.set_scope("@drive/LIB/D1".into(), false);
        case.coordinator.set_placement(Some((3, 1)));
        case.control.device_activity.as_mut().unwrap().busy = true;
        let now = Instant::now();
        let term = case.node.raft.term;
        case.coordinator.capabilities.get_mut(&1).unwrap().2 =
            now - case.coordinator.cfg.validity * 2;
        case.coordinator.scheduler_term = Some((term - 1, now));
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);

        case.coordinator.scheduler_term = Some((term, now - case.coordinator.cfg.validity));
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::AssignExecutor { node: 3, .. }
        ));
    }

    #[test]
    fn explicit_device_loss_overrides_a_recent_positioning_check() {
        let mut case = Case::new();
        case.coordinator.set_scope("@drive/LIB/D1".into(), false);
        case.coordinator.set_placement(Some((3, 1)));
        case.control.device_activity.as_mut().unwrap().busy = true;
        let term = case.node.raft.term;
        let now = Instant::now();
        case.coordinator.observe_busy_drive_check(
            BusyDriveCheck {
                node: 1,
                instance: 1,
                round: 42,
                serial: 1,
                term,
                activity: 1,
            },
            &case.control,
            term,
            now,
        );
        case.control.candidates.get_mut(&1).unwrap().eligible = false;
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::AssignExecutor {
                node: 3,
                expected_round: Some(42),
                ..
            }
        ));
    }

    #[test]
    fn placement_failed_owner_moves_immediately_to_the_selected_healthy_candidate() {
        let mut case = Case::new();
        case.coordinator.reclaim_check_pending = true;
        case.control.candidates.get_mut(&1).unwrap().eligible = false;
        case.coordinator.set_placement(Some((3, 1)));
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::AssignExecutor {
                node: 3,
                expected_round: Some(42),
                ..
            }
        ));
    }

    #[test]
    fn placement_target_flapping_restarts_the_stability_window() {
        let mut case = Case::new();
        case.coordinator.set_placement(Some((3, 1)));
        case.stable();
        case.coordinator.set_placement(Some((2, 1)));
        case.coordinator.set_placement(Some((3, 1)));
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
    }

    #[test]
    fn placement_catalog_and_recovering_owner_delay_a_healthy_move() {
        for ready in [true, false] {
            let mut case = Case::new();
            case.control.executor_ready = ready;
            case.coordinator.set_catalog_ready(!ready);
            case.coordinator.set_placement(Some((3, 1)));
            case.stable();
            let before = case.node.raft.raft_log.last_index();
            case.tick();
            assert_eq!(case.node.raft.raft_log.last_index(), before);
        }
    }

    #[test]
    fn placement_a_short_catalog_job_does_not_starve_a_stable_rebalance() {
        let mut case = Case::new();
        case.coordinator.set_placement(Some((3, 1)));
        case.stable();
        case.coordinator.set_catalog_ready(false);
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
        case.coordinator.set_catalog_ready(true);
        case.tick();
        assert_eq!(
            case.node.raft.raft_log.last_index(),
            before + 1,
            "短目录任务不得清空已稳定的迁移目标"
        );
        assert!(matches!(
            case.last_command(),
            Command::RebalanceExecutor {
                node: 3,
                expected_round: 42,
                ..
            }
        ));
    }

    #[test]
    fn placement_busy_or_unobserved_device_activity_defers_healthy_moves_only() {
        for proof in [
            None,
            Some(super::super::permission::DeviceActivityState {
                node: 1,
                instance: 1,
                round: 42,
                sequence: 2,
                busy: true,
            }),
        ] {
            let mut case = Case::new();
            case.control.device_activity = proof;
            case.coordinator.set_placement(Some((3, 1)));
            case.stable();
            let before = case.node.raft.raft_log.last_index();
            case.tick();
            assert_eq!(case.node.raft.raft_log.last_index(), before);
            case.control.candidates.get_mut(&1).unwrap().eligible = false;
            case.tick();
            assert!(matches!(
                case.last_command(),
                Command::AssignExecutor { node: 3, .. }
            ));
        }
    }

    #[test]
    fn serving_before_first_inventory_preserves_fc_backoff() {
        let mut case = Case::new();
        let c = &mut case.coordinator;
        c.round = Some(42);
        c.fence_cooldown(true);
        c.event(
            ExecEvent::Serving {
                round: 42,
                summary: String::new(),
            },
            &mut case.node,
            &case.control,
            &mut String::new(),
        );
        assert_eq!(c.fc_fence_intervals, 6);
        #[cfg(feature = "fdb")]
        for (round, expected) in [(41, 6), (42, 3)] {
            c.event(
                ExecEvent::ChangerOnline { round },
                &mut case.node,
                &case.control,
                &mut String::new(),
            );
            assert_eq!(c.fc_fence_intervals, expected);
        }
    }

    #[test]
    fn fc_fence_backoff_covers_permit_windows_and_staggered_failures() {
        for (permit, cooldown, windows) in [
            (3, 4, [9, 18, 36, 36]),
            (15, 20, [45, 90, 180, 180]),
            (3, 12, [12, 18, 36, 36]),
        ] {
            let mut case = Case::new();
            let c = &mut case.coordinator;
            c.cfg.validity = Duration::from_secs(permit);
            c.cooldown = Duration::from_secs(cooldown);
            assert_eq!(c.fence_cooldown(false), c.cooldown);
            for expected in windows {
                assert_eq!(c.fence_cooldown(true), Duration::from_secs(expected));
            }
        }
    }

    #[test]
    fn placement_does_not_use_a_stale_target_instance() {
        let mut case = Case::new();
        case.control.candidates.get_mut(&1).unwrap().eligible = false;
        case.coordinator.set_placement(Some((3, 2)));
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn device_visibility_uses_fresh_probe_evidence_during_fence_cooldown() {
        let mut case = Case::new();
        for candidate in case.control.candidates.values_mut() {
            candidate.eligible = false;
        }
        case.control.candidates.get_mut(&1).unwrap().group = "other".into();
        case.control.candidates.get_mut(&2).unwrap().instance += 1;
        let now = Instant::now();
        assert!(case.coordinator.has_visible_device(&case.control, now));
        assert!(
            case.coordinator
                .placement_input(&case.control)
                .candidates
                .is_empty()
        );

        let candidate = case.control.candidates.get_mut(&3).unwrap();
        candidate.drives = 0;
        assert!(!case.coordinator.has_visible_device(&case.control, now));

        case.control.candidates.get_mut(&3).unwrap().drives = 1;
        case.coordinator.capabilities.get_mut(&3).unwrap().2 =
            now - case.coordinator.cfg.validity * 2;
        assert!(!case.coordinator.has_visible_device(&case.control, now));
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn changer_busy_reports_keep_only_the_original_assignment_alive() {
        let mut case = Case::new();
        case.coordinator.set_scope("LIB".into(), true);
        case.coordinator.set_placement(Some((2, 1)));
        case.control.device_activity.as_mut().unwrap().busy = true;
        case.control.device_activity.as_mut().unwrap().sequence = 2;
        case.coordinator.observe(&case.control, true);
        case.control.device_activity.as_mut().unwrap().sequence = 3;
        case.coordinator.observe(&case.control, true);
        let now = Instant::now();
        case.coordinator.capabilities.get_mut(&1).unwrap().2 = now - Duration::from_secs(14);
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(
            case.node.raft.raft_log.last_index(),
            before,
            "the current command is still alive"
        );
        let mut attached = Coordinator::scheduler(
            2,
            1,
            CoordinationConfig {
                group: "lib".into(),
                validity: Duration::from_secs(6),
            },
            Duration::ZERO,
        );
        attached.set_scope("LIB".into(), true);
        let previous = std::mem::replace(&mut case.coordinator, attached);
        case.coordinator.inherit_scheduler(previous);
        case.coordinator.observe(&case.control, true);
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);
        // Completion may beat the next full independent port probe.
        let idle = case.control.device_activity.as_mut().unwrap();
        idle.busy = false;
        idle.sequence += 1;
        case.coordinator.observe(&case.control, true);
        case.tick();
        assert_eq!(
            case.node.raft.raft_log.last_index(),
            before,
            "idle after a long MOVE"
        );
        case.control.executor = None;
        case.control.executor_ready = false;
        case.control.device_activity = None;
        let input = case.coordinator.placement_input(&case.control);
        assert!(
            !input.candidates.contains(&1),
            "a partial check cannot qualify a replacement"
        );
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::AssignExecutor { node: 2, .. }
        ));
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn stale_deferred_peer_sample_cannot_revoke_the_new_changer_owner() {
        let mut case = Case::new();
        case.coordinator.set_scope("LIB".into(), true);
        case.control.device_activity.as_mut().unwrap().busy = true;
        case.coordinator.observe(&case.control, true);
        case.tick();
        let (activity, until) = case
            .coordinator
            .permission
            .busy_changer_peer
            .lock()
            .unwrap()
            .clone()
            .unwrap();
        let old = ExecEvent::ChangerPeerDeferred { activity, until };
        case.control.device_activity.as_mut().unwrap().sequence += 1;
        let index = case.node.raft.raft_log.last_index();
        case.coordinator.event(
            old.clone(),
            &mut case.node,
            &case.control,
            &mut String::new(),
        );
        assert_eq!(case.node.raft.raft_log.last_index(), index);
        case.control
            .apply(43, &Command::Takeover { node: 2, term: 1 });
        case.control.executor_instance = 1;
        case.tick();
        assert!(case.coordinator.permission.renew(
            43,
            Phase::Fencing,
            Instant::now() + Duration::from_secs(2)
        ));
        case.coordinator
            .event(old, &mut case.node, &case.control, &mut String::new());
        assert!(case.coordinator.permission.allows(43, Phase::Fencing));
    }

    #[test]
    fn changer_skips_blocked_standbys_without_displacing_a_serving_owner() {
        let mut case = Case::new();
        case.coordinator.set_scope("LIB".into(), true);
        let now = Instant::now();
        // At the B library, the standby was picked 9.89 s into its
        // own 10 s port query, just before reporting a timeout too.
        for (_, _, at) in case.coordinator.capabilities.values_mut() {
            *at = now - Duration::from_millis(9890);
        }
        let input = case.coordinator.placement_input(&case.control);
        assert_eq!(input.owner, Some(1));
        assert_eq!(input.candidates, [1].into());
        case.coordinator.set_placement(Some((2, 1)));
        case.stable();
        let before = case.node.raft.raft_log.last_index();
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);

        // Losing the incumbent cannot make the other old reports newer.
        case.control.executor = None;
        case.control.executor_ready = false;
        case.control.candidates.get_mut(&1).unwrap().eligible = false;
        case.coordinator.observe(&case.control, true);
        assert!(
            case.coordinator
                .placement_input(&case.control)
                .candidates
                .is_empty()
        );
        case.tick();
        assert_eq!(case.node.raft.raft_log.last_index(), before);

        // The first genuinely refreshed peer can take over immediately.
        case.control.candidates.get_mut(&3).unwrap().sequence += 1;
        case.coordinator.observe(&case.control, true);
        assert_eq!(
            case.coordinator.placement_input(&case.control).candidates,
            [3].into()
        );
        case.coordinator.set_placement(Some((3, 1)));
        case.tick();
        assert!(matches!(
            case.last_command(),
            Command::AssignExecutor {
                node: 3,
                expected_round: None,
                ..
            }
        ));
    }

    #[test]
    fn changer_assignment_rechecks_the_local_probe_before_fencing() {
        let mut case = Case::new();
        case.coordinator.set_scope("LIB".into(), true);
        case.coordinator.set_placement(Some((2, 1)));
        case.control
            .apply(43, &Command::Takeover { node: 2, term: 1 });
        case.control.executor_instance = 1;
        let probe = |case: &mut Case, eligible| {
            case.coordinator.event(
                ExecEvent::Capability {
                    drives: usize::from(eligible),
                    eligible,
                },
                &mut case.node,
                &case.control,
                &mut String::new(),
            );
        };
        probe(&mut case, true);
        probe(&mut case, true);
        case.control.candidates.get_mut(&2).unwrap().sequence =
            case.coordinator.capability_sequence;
        case.coordinator.changer.as_mut().unwrap().last_eligible =
            Some(Instant::now() - CHANGER_TAKEOVER_WINDOW);
        case.coordinator.observe(&case.control, true);
        assert!(case.coordinator.permission.renew(
            43,
            Phase::Fencing,
            Instant::now() + Duration::from_secs(5)
        ));
        case.tick();
        assert!(!case.coordinator.started);
        assert!(
            case.requests
                .try_iter()
                .all(|r| !matches!(r, ExecRequest::Takeover { .. }))
        );

        probe(&mut case, true);
        case.tick();
        assert!(
            case.requests
                .try_iter()
                .any(|r| matches!(r, ExecRequest::Takeover { round: 43 }))
        );
        probe(&mut case, false);
        assert!(!case.coordinator.permission.allows(43, Phase::Fencing));
        assert!(
            case.coordinator
                .changer
                .as_ref()
                .unwrap()
                .last_eligible
                .is_none()
        );
    }

    #[test]
    fn changer_window_cannot_override_expiration_or_change_drive_placement() {
        let mut case = Case::new();
        case.coordinator.set_scope("LIB".into(), true);
        let now = Instant::now();
        let at = now - CHANGER_TAKEOVER_WINDOW;
        case.coordinator.capabilities.get_mut(&2).unwrap().2 = at;
        assert!(!case.coordinator.placement_candidate(&case.control, 2, now));
        assert!(case.coordinator.placement_candidate(
            &case.control,
            2,
            now - Duration::from_millis(1)
        ));
        case.coordinator.cfg.validity = Duration::from_secs(1);
        assert!(!case.coordinator.placement_candidate(
            &case.control,
            2,
            at + Duration::from_secs(2)
        ));
        case.coordinator.cfg.validity = Duration::from_secs(6);
        case.coordinator.set_scope("@drive/LIB/D1".into(), false);
        assert!(case.coordinator.placement_candidate(&case.control, 2, now));
    }

    #[test]
    fn placement_input_excludes_expired_paths_wrong_groups_and_restarted_instances() {
        let mut case = Case::new();
        assert_eq!(
            case.coordinator
                .placement_input(&case.control)
                .candidates
                .len(),
            3
        );
        case.control.candidates.get_mut(&1).unwrap().group = "other".into();
        case.control.candidates.get_mut(&2).unwrap().instance = 2;
        case.coordinator.capabilities.get_mut(&3).unwrap().2 =
            Instant::now() - case.coordinator.cfg.validity * 2 - Duration::from_millis(1);
        let input = case.coordinator.placement_input(&case.control);
        assert!(input.candidates.is_empty());
        assert!(input.owner.is_none());
        case.control.candidates.get_mut(&3).unwrap().sequence += 1;
        case.coordinator.observe(&case.control, true);
        assert_eq!(
            case.coordinator.placement_input(&case.control).candidates,
            [2, 3].into()
        );
        case.control.candidates.get_mut(&3).unwrap().eligible = false;
        assert_eq!(
            case.coordinator.placement_input(&case.control).candidates,
            [2].into()
        );
    }
}

#[cfg(test)]
mod catalog_latency_tests {
    use super::super::{raft_store::RaftStore, state::Candidate};
    use super::*;
    use crate::ltfs::index_projection::VolumePathRecord;
    #[test]
    fn quiesced_directory_retires_stale_owner_without_assigning_a_replacement() {
        for (healthy, frozen) in [(false, false), (true, false), (true, true)] {
            let dir = std::env::temp_dir().join(format!("quiesced-owner-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let store = RaftStore::open(&dir.join("raft.db"), &[1]).unwrap();
            let mut node = RawNode::new(
                &raft::Config {
                    id: 1,
                    ..Default::default()
                },
                store.raft_storage(),
                &slog::Logger::root(slog::Discard, slog::o!()),
            )
            .unwrap();
            node.campaign().unwrap();
            let (tx, _rx) = std::sync::mpsc::channel();
            let mut c = Coordinator::new(
                1,
                1,
                CoordinationConfig {
                    group: "test".into(),
                    validity: Duration::from_secs(6),
                },
                Duration::ZERO,
                &tx,
            )
            .unwrap();
            let mut ctl = ControlState::default();
            ctl.apply(42, &Command::Takeover { node: 2, term: 1 });
            ctl.executor_instance = 1;
            ctl.catalog_quiesce_index = Some(43);
            ctl.catalog_frozen_index = frozen.then_some(44);
            for id in [1, 2] {
                ctl.candidates.insert(
                    id,
                    Candidate {
                        instance: if id == 2 && (!healthy || frozen) {
                            2
                        } else {
                            1
                        },
                        sequence: 1,
                        group: "test".into(),
                        drives: 1,
                        eligible: true,
                    },
                );
            }
            c.observe(&ctl, true);
            let before = node.raft.raft_log.last_index();
            c.tick(&mut node, &ctl, true, &tx, &mut String::new());
            if healthy && !frozen {
                assert_eq!(
                    node.raft.raft_log.last_index(),
                    before,
                    "暂停时不得提交必然被拒绝的新 owner 分配"
                );
            } else {
                let ready = node.ready();
                let command = Command::decode(&ready.entries().last().unwrap().data).unwrap();
                if frozen {
                    assert!(
                        matches!(command, Command::AssignExecutor { node: 1, .. }),
                        "冻结完成后保留 FDB owner 接管能力: {command:?}"
                    );
                } else {
                    assert!(
                        matches!(
                            command,
                            Command::Abandoned {
                                node: 2,
                                round: 42,
                                ..
                            }
                        ),
                        "暂停中的过期实例须先撤销: {command:?}"
                    );
                    ctl.apply(45, &command);
                    assert!(ctl.executor.is_none());
                    assert!(matches!(
                        ctl.apply(46, &Command::CatalogFreeze { quiesce_index: 43 }),
                        super::super::state::Applied::Admin(Ok(_))
                    ));
                }
            }
            drop(node);
            drop(store);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn busy_catalog_keeps_candidate_fresh_without_acking_report_early() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut c = Coordinator::new(
            72,
            2,
            CoordinationConfig {
                group: "test".into(),
                validity: Duration::from_secs(6),
            },
            Duration::ZERO,
            &tx,
        )
        .unwrap();
        c.capabilities
            .insert(71, (1, 8, Instant::now() - Duration::from_secs(20)));
        c.reports.push_back(Command::ExecutorReport {
            node: 72,
            instance: 2,
            round: 1,
            sequence: 1,
            command: Box::new(Command::ExecutorReady { node: 72, round: 1 }),
        });
        let mut ctl = ControlState::default();
        ctl.candidates.insert(
            71,
            Candidate {
                instance: 1,
                sequence: 9,
                group: "test".into(),
                drives: 2,
                eligible: true,
            },
        );
        ctl.executor_report_sequence = 1;
        c.observe(&ctl, false);
        assert!(c.fresh(&ctl, 71, Instant::now()));
        assert_eq!(c.reports.len(), 1);
        c.observe(&ctl, true);
        assert!(c.reports.is_empty());
    }

    #[test]
    fn catalog_stream_keeps_all_parts_before_commit_and_later_reports() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut c = Coordinator::new(
            1,
            1,
            CoordinationConfig {
                group: "test".into(),
                validity: Duration::from_secs(6),
            },
            Duration::ZERO,
            &tx,
        )
        .unwrap();
        c.round = Some(1);
        let records: Vec<_> = (0..2000)
            .map(|i| VolumePathRecord {
                path: format!("/entry/{i}"),
                length: 1,
                sha256: String::new(),
                version: (1, i),
                deleted: false,
                metadata: serde_json::json!({"note":"x".repeat(2048)}),
            })
            .collect();
        c.pending
            .push_back(PendingReport::Catalog(Box::new(CatalogReport {
                barcode: "TEST01L8".into(),
                volume_uuid: "uuid".into(),
                generation: 2,
                files_total: 2000,
                bytes_used: 2000,
                bytes_written: 3000,
                full: true,
                files: records.into_iter().peekable(),
                part: 0,
                finished: false,
            })));
        c.report(1, Command::ExecutorReady { node: 1, round: 1 });
        let mut paths = std::collections::BTreeSet::new();
        let mut parts = 0;
        let mut committed = false;
        let mut sequence = 0;
        while !c.pending.is_empty() || !c.reports.is_empty() {
            c.prepare_report();
            assert_eq!(c.reports.len(), 1);
            let cmd = c.reports.front().unwrap().clone();
            c.prepare_report();
            assert_eq!(c.reports.len(), 1, "未确认当前分片时不得准备后续报告");
            let Command::ExecutorReport {
                sequence: seq,
                command,
                ..
            } = cmd
            else {
                panic!()
            };
            sequence += 1;
            assert_eq!(seq, sequence);
            match *command {
                Command::CatalogPart { part, files, .. } => {
                    assert!(!committed);
                    assert_eq!(part, parts);
                    parts += 1;
                    for r in files {
                        assert!(paths.insert(r.path));
                    }
                }
                Command::TapeCommitted {
                    parts: count,
                    files,
                    ..
                } => {
                    assert_eq!(count, parts);
                    assert_eq!(files, 2000);
                    assert_eq!(paths.len(), 2000);
                    committed = true;
                }
                Command::ExecutorReady { .. } => assert!(committed),
                other => panic!("意外报告: {other:?}"),
            }
            let ctl = ControlState {
                executor_report_sequence: sequence,
                ..Default::default()
            };
            c.observe(&ctl, true);
        }
        assert!(committed);
        assert!(parts > 1);
    }

    #[test]
    fn pending_catalog_keeps_fresh_permission_but_delays_device_takeover() {
        let dir = std::env::temp_dir().join(format!("catalog-start-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = RaftStore::open(&dir.join("raft.db"), &[1]).unwrap();
        let mut node = RawNode::new(
            &raft::Config {
                id: 1,
                ..Default::default()
            },
            store.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut c = Coordinator::new(
            1,
            1,
            CoordinationConfig {
                group: "test".into(),
                validity: Duration::from_secs(6),
            },
            Duration::ZERO,
            &tx,
        )
        .unwrap();
        let mut ctl = ControlState::default();
        ctl.apply(1, &Command::Takeover { node: 1, term: 1 });
        ctl.executor_instance = 1;
        c.round = Some(1);
        c.started_at = Instant::now() - Duration::from_secs(60);
        c.next_assign = Instant::now() + Duration::from_secs(60);
        c.next_check = c.next_assign;
        c.permission
            .renew(1, Phase::Fencing, Instant::now() + Duration::from_secs(6));
        c.set_catalog_ready(false);
        c.tick(&mut node, &ctl, true, &tx, &mut String::new());
        assert!(!c.started);
        assert!(c.permission.allows(1, Phase::Fencing));
        c.set_catalog_ready(true);
        c.tick(&mut node, &ctl, true, &tx, &mut String::new());
        assert!(c.started);
        assert!(
            rx.try_iter()
                .any(|r| matches!(r, ExecRequest::Takeover { round: 1 }))
        );
        drop(node);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn delayed_report_ack_does_not_flood_raft_with_duplicate_parts() {
        let dir = std::env::temp_dir().join(format!("catalog-retry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = RaftStore::open(&dir.join("raft.db"), &[1]).unwrap();
        let mut node = RawNode::new(
            &raft::Config {
                id: 1,
                ..Default::default()
            },
            store.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        node.campaign().unwrap();
        assert_eq!(node.raft.state, StateRole::Leader);
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut c = Coordinator::new(
            1,
            1,
            CoordinationConfig {
                group: "test".into(),
                validity: Duration::from_secs(6),
            },
            Duration::ZERO,
            &tx,
        )
        .unwrap();
        let mut ctl = ControlState::default();
        ctl.apply(
            1,
            &Command::Takeover {
                node: 1,
                term: node.raft.term,
            },
        );
        ctl.executor_instance = 1;
        c.round = Some(1);
        c.started = true;
        c.recovering = true;
        c.next_assign = Instant::now() + Duration::from_secs(60);
        c.next_check = c.next_assign;
        c.permission
            .renew(1, Phase::Execution, Instant::now() + Duration::from_secs(6));
        c.report(
            1,
            Command::CatalogPart {
                barcode: "TEST01L8".into(),
                generation: 2,
                part: 0,
                files: vec![VolumePathRecord {
                    path: "/entry".into(),
                    length: 1,
                    sha256: String::new(),
                    version: (1, 1),
                    deleted: false,
                    metadata: serde_json::json!({"note":"x".repeat(4096)}),
                }],
            },
        );
        let before = node.raft.raft_log.last_index();
        let until = Instant::now() + Duration::from_millis(150);
        while Instant::now() < until {
            c.tick(&mut node, &ctl, true, &tx, &mut String::new());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            node.raft.raft_log.last_index() - before,
            1,
            "等待目录确认时不得每30ms追加同一分片"
        );
        c.report(1, Command::ExecutorReady { node: 1, round: 1 });
        ctl.executor_report_sequence = 1;
        c.observe(&ctl, true);
        c.tick(&mut node, &ctl, true, &tx, &mut String::new());
        assert_eq!(
            node.raft.raft_log.last_index() - before,
            2,
            "确认后应立即发送下一份报告"
        );
        drop(node);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_catalog_has_zero_parts_and_a_commit() {
        let mut catalog = CatalogReport {
            barcode: "empty".into(),
            volume_uuid: "uuid".into(),
            generation: 2,
            files_total: 0,
            bytes_used: 0,
            bytes_written: 0,
            full: true,
            files: Vec::new().into_iter().peekable(),
            part: 0,
            finished: false,
        };
        assert!(matches!(
            catalog.next_command(),
            Command::TapeCommitted {
                parts: 0,
                files: 0,
                ..
            }
        ));
        assert!(catalog.finished);
    }

    #[test]
    fn bulk_catalog_event_does_not_expire_the_control_loop_permit() {
        let dir = std::env::temp_dir().join(format!("catalog-permit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = RaftStore::open(&dir.join("raft.db"), &[1]).unwrap();
        let mut node = RawNode::new(
            &raft::Config {
                id: 1,
                ..Default::default()
            },
            store.raft_storage(),
            &slog::Logger::root(slog::Discard, slog::o!()),
        )
        .unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut c = Coordinator::new(
            1,
            1,
            CoordinationConfig {
                group: "test".into(),
                validity: Duration::from_millis(100),
            },
            Duration::ZERO,
            &tx,
        )
        .unwrap();
        c.round = Some(1);
        let files: Vec<_> = (0..12000)
            .map(|i| VolumePathRecord {
                path: format!("/bulk/{i}"),
                length: 1,
                sha256: String::new(),
                version: (1, i),
                deleted: false,
                metadata: serde_json::json!({"note":"x".repeat(4096)}),
            })
            .collect();
        c.permission.renew(
            1,
            Phase::Serving,
            Instant::now() + Duration::from_millis(100),
        );
        let start = Instant::now();
        c.event(
            ExecEvent::Committed {
                round: 1,
                barcode: "TEST01L8".into(),
                volume_uuid: "u".into(),
                generation: 2,
                files_total: files.len() as u64,
                bytes_used: 0,
                bytes_written: 0,
                files,
                full: true,
            },
            &mut node,
            &ControlState::default(),
            &mut String::new(),
        );
        assert!(
            c.permission.allows(1, Phase::Serving),
            "单个目录事件占用控制循环 {:?}，导致许可超时",
            start.elapsed()
        );
        drop(c);
        drop(node);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
