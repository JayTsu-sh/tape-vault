//! 本地执行许可。截止时间从发起多数派确认时计算，不从迟到的回复计算。
//! 关闭或过期的轮次不可复活；新轮次必须重新隔离设备。

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Result, TapeError};
use crate::scsi::cdb::opcode;
use crate::scsi::device::ScsiResult;
use crate::scsi::transport::ScsiTransport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Fencing,
    Execution,
    Serving,
}

mod activity;
#[cfg(feature = "fdb")]
mod move_stop;
pub(super) use activity::ActivityUpdate;
pub use activity::{DeviceActivityGuard, DeviceActivityState};

#[derive(Debug, Default)]
pub struct Permission {
    state: Mutex<Option<Grant>>,
    dispatch_generation: AtomicU64,
    activity: activity::ActivityRegistry,
    #[cfg(feature = "fdb")]
    move_stop: Mutex<Option<move_stop::Stop>>,
    #[cfg(feature = "fdb")]
    pub(super) busy_changer_peer: Mutex<Option<(DeviceActivityState, Instant)>>,
    #[cfg(feature = "fdb")]
    pub(super) device_probe: std::sync::OnceLock<Arc<super::drive::probe::Schedule>>,
}

#[derive(Debug)]
struct Grant {
    round: u64,
    phase: Phase,
    deadline: Instant,
    closed: bool,
    classifying_failure: bool,
    commands: Vec<(Instant, bool)>,
    #[cfg(feature = "fdb")]
    move_path: Option<(Instant, u64, u64)>,
    pending_paths: usize,
    pinned_lane: Option<(uuid::Uuid, usize)>,
    last_dispatcher: Option<uuid::Uuid>,
}

#[cfg(feature = "fdb")]
impl Grant {
    fn sole_move(&self, now: Instant) -> Option<Instant> {
        match self.commands.as_slice() {
            [(deadline, true)]
                if !self.closed
                    && self.phase == Phase::Serving
                    && self.deadline > now
                    && *deadline > now =>
            {
                Some(*deadline)
            }
            _ => None,
        }
    }
}

impl Permission {
    #[cfg(feature = "fdb")]
    pub(super) fn device_busy(&self, round: u64) -> bool {
        self.activity.busy(round)
    }

    /// Wait for the exact busy claim before starting Serving-phase device I/O.
    pub fn begin_device_activity(&self, round: u64) -> Result<DeviceActivityGuard<'_>> {
        // Recovery is never eligible for a healthy rebalance. Its existing
        // Execution lease and per-CDB checks remain the device authority.
        if self.allows(round, Phase::Execution) {
            return Ok(self.activity.recovering(round));
        }
        let deadline =
            self.deadline(round, Phase::Serving)
                .ok_or_else(|| TapeError::OwnershipLost {
                    device: "library".into(),
                    detail: "当前设备执行许可不可用".into(),
                })?;
        self.activity
            .begin(round, deadline, || self.allows(round, Phase::Serving))
    }
    pub(super) fn enable_activity(&self, node: u64, instance: u64) {
        self.activity.enable(node, instance);
    }
    pub(super) fn set_activity_waker(&self, wake: std::sync::mpsc::Sender<super::net::NodeInput>) {
        self.activity.set_waker(wake);
    }
    #[cfg(feature = "fdb")]
    pub(super) fn repeat_move_busy(&self, round: u64) {
        self.activity.repeat_busy(round);
    }
    pub(super) fn next_activity(&self) -> Option<ActivityUpdate> {
        self.activity.next()
    }
    pub(super) fn observe_activity(&self, proof: Option<&DeviceActivityState>) {
        self.activity.observe(proof);
    }

    /// An already dispatched CDB can serialize even an independent INQUIRY on
    /// the same LUN. This observation is for owner scheduling, never I/O admission.
    pub(super) fn command_in_flight(&self, round: u64, now: Instant) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|g| {
                g.round == round
                    && g.phase == Phase::Serving
                    && !g.closed
                    && g.deadline > now
                    && g.commands.iter().any(|(deadline, _)| *deadline > now)
            })
    }

    #[cfg(feature = "fdb")]
    pub(super) fn active_move(&self, now: Instant) -> Option<(u64, Instant)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let grant = state.as_ref()?;
        Some((grant.round, grant.sole_move(now)?))
    }

    /// A scoped MOVE is the only command allowed to defer a periodic ports
    /// query. Never use this scheduling hint to reconstruct an FC nexus.
    #[cfg(feature = "fdb")]
    pub(super) fn probing_move(&self, now: Instant) -> Option<(u64, Instant, u64, u64)> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let g = state.as_ref()?;
        let (deadline, initiator, target) = g.move_path?;
        (g.sole_move(now)? == deadline).then_some((g.round, deadline, initiator, target))
    }

    pub fn renew(&self, round: u64, phase: Phase, deadline: Instant) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if round == 0 || deadline <= now {
            return false;
        }
        if let Some(old) = state.as_ref() {
            if round < old.round
                || (round == old.round && (old.closed || old.deadline <= now || phase < old.phase))
            {
                return false;
            }
            if round == old.round && deadline <= old.deadline && phase == old.phase {
                return true;
            }
        }
        #[cfg(feature = "fdb")]
        let move_path = state
            .as_ref()
            .filter(|g| g.round == round)
            .and_then(|g| g.move_path);
        let (commands, pending_paths, pinned_lane, last_dispatcher) = state
            .as_mut()
            .filter(|old| old.round == round)
            .map(|old| {
                (
                    std::mem::take(&mut old.commands),
                    old.pending_paths,
                    old.pinned_lane,
                    old.last_dispatcher,
                )
            })
            .unwrap_or_default();
        *state = Some(Grant {
            round,
            phase,
            deadline,
            closed: false,
            classifying_failure: false,
            commands,
            #[cfg(feature = "fdb")]
            move_path,
            pending_paths,
            pinned_lane,
            last_dispatcher,
        });
        drop(state);
        if phase == Phase::Serving {
            self.activity.serving(round);
        }
        true
    }

    pub fn allows(&self, round: u64, phase: Phase) -> bool {
        self.deadline(round, phase).is_some()
    }

    /// 返回仍有效的截止时间，供内核 VIP 地址寿命使用；不得据此延长许可。
    pub fn deadline(&self, round: u64, phase: Phase) -> Option<Instant> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|g| {
                g.round == round && !g.closed && g.phase == phase && g.deadline > Instant::now()
            })
            .map(|g| g.deadline)
    }

    // Revoke immediately, but leave the coordinator the remainder of the
    // existing grant to receive the actual failure classification. A closed
    // grant never permits I/O or renewal, even during this interval.
    #[cfg(feature = "fdb")]
    pub(super) fn close_for_classification(&self, round: u64) {
        self.close_inner(round, true);
    }

    pub(super) fn classifying_failure(&self, round: u64, now: Instant) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|g| g.round == round && g.classifying_failure && g.deadline > now)
    }

    pub fn close(&self, round: u64) {
        self.close_inner(round, false);
    }

    fn close_inner(&self, round: u64, classifying: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.as_ref().is_none_or(|g| g.round < round) {
            *state = Some(Grant {
                round,
                phase: Phase::Fencing,
                deadline: Instant::now(),
                closed: true,
                classifying_failure: false,
                commands: Vec::new(),
                #[cfg(feature = "fdb")]
                move_path: None,
                pending_paths: 0,
                pinned_lane: None,
                last_dispatcher: None,
            });
        } else if let Some(g) = state.as_mut().filter(|g| g.round == round) {
            g.classifying_failure = classifying && !g.closed;
            g.closed = true;
        }
        drop(state);
        self.activity.close(round);
    }
}

// A sibling may be between the initial permit check and final CDB gate. A
// pin must exclude that window too, including path discovery during recheck.
struct PendingPath<'a> {
    permission: &'a Permission,
    round: u64,
    pending: bool,
}

impl Drop for PendingPath<'_> {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(grant) = state.as_mut().filter(|g| g.round == self.round) {
            grant.pending_paths -= 1;
        }
    }
}

struct InFlightCommand<'a> {
    permission: &'a Permission,
    round: u64,
    deadline: Instant,
    moving: bool,
}

impl Drop for InFlightCommand<'_> {
    fn drop(&mut self) {
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(grant) = state.as_mut().filter(|g| g.round == self.round)
            && let Some(index) = grant
                .commands
                .iter()
                .position(|entry| *entry == (self.deadline, self.moving))
        {
            grant.commands.swap_remove(index);
            #[cfg(feature = "fdb")]
            if self.moving {
                grant.move_path = None;
            }
        }
    }
}

/// 在每条 CDB 提交前、返回后核验许可。已在内核执行的命令不能由时钟撤销；
/// 新 owner 仍必须执行设备级 PREEMPT AND ABORT 和回读，不能把许可超时当作隔离成功。
pub struct GuardedTransport {
    handle_id: uuid::Uuid,
    proof_id: Mutex<uuid::Uuid>,
    proof_generation: AtomicU64,
    handle_continuous: AtomicBool,
    pinned_lane: AtomicUsize,
    #[cfg(feature = "fdb")]
    sg_home: AtomicUsize,
    #[cfg(feature = "fdb")]
    home_checks: std::sync::Weak<SgHomeChecks>,
    inner: Box<dyn ScsiTransport + Send>,
    permission: Arc<Permission>,
    round: u64,
    #[cfg(feature = "fdb")]
    pub(super) fence_nexus: Option<crate::scsi::reservation::FcPrNexus>,
    #[cfg(feature = "fdb")]
    move_intent: std::cell::Cell<Option<crate::managed_catalog::ChangerMoveIntent>>,
    command_unconfirmed: Arc<AtomicBool>,
}

struct LanePin {
    permission: Arc<Permission>,
    round: u64,
    handle: uuid::Uuid,
}

impl Drop for LanePin {
    fn drop(&mut self) {
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(grant) = state.as_mut().filter(|g| g.round == self.round)
            && let Some((owner, depth)) = grant.pinned_lane
            && owner == self.handle
        {
            grant.pinned_lane = (depth > 1).then(|| (owner, depth - 1));
        }
    }
}

// Owned by one worker attempt across mutable mount checks and FDB awaits.
// The handle holds only a weak link, so cancellation releases the lane too.
#[cfg(feature = "fdb")]
pub(super) struct SgHomeChecks {
    _pin: LanePin,
    generation: std::sync::OnceLock<u32>,
    changed: AtomicBool,
}

#[cfg(feature = "fdb")]
impl SgHomeChecks {
    pub(super) fn registration_changed(&self) -> bool {
        self.changed.load(Ordering::Acquire)
    }
}

impl GuardedTransport {
    pub fn new(
        inner: Box<dyn ScsiTransport + Send>,
        permission: Arc<Permission>,
        round: u64,
    ) -> Self {
        Self {
            handle_id: uuid::Uuid::new_v4(),
            proof_id: Mutex::new(uuid::Uuid::new_v4()),
            proof_generation: AtomicU64::new(
                permission.dispatch_generation.load(Ordering::Acquire),
            ),
            handle_continuous: AtomicBool::new(true),
            pinned_lane: AtomicUsize::new(0),
            #[cfg(feature = "fdb")]
            sg_home: AtomicUsize::new(0),
            #[cfg(feature = "fdb")]
            home_checks: Default::default(),
            inner,
            permission,
            round,
            #[cfg(feature = "fdb")]
            fence_nexus: None,
            #[cfg(feature = "fdb")]
            move_intent: Default::default(),
            command_unconfirmed: Arc::new(AtomicBool::new(false)),
        }
    }

    // A second handle to the same LUN must retain this round's unresolved commands.
    #[cfg(feature = "fdb")]
    pub(super) fn for_same_device(&self, inner: Box<dyn ScsiTransport + Send>) -> Self {
        Self {
            handle_id: uuid::Uuid::new_v4(),
            proof_id: Mutex::new(uuid::Uuid::new_v4()),
            proof_generation: AtomicU64::new(
                self.permission.dispatch_generation.load(Ordering::Acquire),
            ),
            handle_continuous: AtomicBool::new(true),
            pinned_lane: AtomicUsize::new(0),
            #[cfg(feature = "fdb")]
            sg_home: AtomicUsize::new(0),
            #[cfg(feature = "fdb")]
            home_checks: Default::default(),
            inner,
            permission: Arc::clone(&self.permission),
            round: self.round,
            fence_nexus: self.fence_nexus,
            #[cfg(feature = "fdb")]
            move_intent: Default::default(),
            command_unconfirmed: Arc::clone(&self.command_unconfirmed),
        }
    }

    #[cfg(feature = "fdb")]
    pub(super) fn checking_sg_home(&self) -> bool {
        self.home_checks.strong_count() != 0
    }

    fn lane_pinned(&self) -> bool {
        #[cfg(feature = "fdb")]
        if self.checking_sg_home() {
            return true;
        }
        self.pinned_lane.load(Ordering::Acquire) != 0
    }

    fn claim_lane(&self, expected: Option<uuid::Uuid>) -> Result<LanePin> {
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.command_deadline(state.as_ref(), &[], Instant::now())?;
        let grant = state.as_mut().expect("valid grant");
        if expected.is_none() || self.guarded_handle_id() != expected {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变"));
        }
        if !grant.commands.is_empty() || grant.pending_paths != 0 {
            return Err(TapeError::ReadIntegrity(
                "当前设备还有未完成的命令或路径核验",
            ));
        }
        // A sibling may have issued and completed a command between the
        // proof acquisition and this gate. The current dispatcher and its
        // generation must still match even when no commands remain in flight.
        if grant
            .last_dispatcher
            .is_some_and(|last| last != self.handle_id)
        {
            return Err(TapeError::ReadIntegrity("设备执行通道已有其他发令者"));
        }
        grant.last_dispatcher = Some(self.handle_id);
        let depth = grant.pinned_lane.map_or(1, |(_, depth)| depth + 1);
        grant.pinned_lane = Some((self.handle_id, depth));
        Ok(LanePin {
            permission: Arc::clone(&self.permission),
            round: self.round,
            handle: self.handle_id,
        })
    }

    #[cfg(feature = "fdb")]
    pub(super) fn begin_sg_home(&mut self, lane: uuid::Uuid) -> Result<Arc<SgHomeChecks>> {
        if self.lane_pinned() || !self.commands_confirmed() {
            return Err(TapeError::ReadIntegrity("归槽前仍有未结清命令或固定证明"));
        }
        let checks = Arc::new(SgHomeChecks {
            _pin: self.claim_lane(Some(lane))?,
            generation: std::sync::OnceLock::new(),
            changed: AtomicBool::new(false),
        });
        self.home_checks = Arc::downgrade(&checks);
        Ok(checks)
    }

    // Only the final managed SG unload needs a distinct non-dispatch
    // outcome. Leave all other pinned operations' error contracts alone.
    #[cfg(feature = "fdb")]
    pub(super) fn pin_sg_home(
        &self,
        lane: uuid::Uuid,
    ) -> Result<crate::scsi::transport::GuardedLaneScope<'_>> {
        let pin = self.pin_guarded_lane(Some(lane))?;
        Ok(crate::scsi::transport::GuardedLaneScope::with_release(
            &self.sg_home,
            move || drop(pin),
        ))
    }

    #[cfg(feature = "fdb")]
    pub(super) fn commands_confirmed(&self) -> bool {
        !self.command_unconfirmed.load(Ordering::Acquire)
    }

    fn check_completion(&self, _cdb: &[u8], _bytes: usize, result: &Result<ScsiResult>) {
        if matches!(
            result,
            Err(TapeError::Io(_)
                | TapeError::Nix(_)
                | TapeError::ScsiHost(_)
                | TapeError::ScsiDriver(_))
        ) {
            self.command_unconfirmed.store(true, Ordering::Release);
        }
        #[cfg(feature = "fdb")]
        if let Some(probe) = self.permission.device_probe.get() {
            probe.completion(self.round, _cdb, _bytes, result);
        }
    }

    fn command_deadline(&self, grant: Option<&Grant>, cdb: &[u8], now: Instant) -> Result<Instant> {
        let pr = matches!(cdb.first(), Some(0x5e | 0x5f | 0x12));
        // Execution 阶段只能释放/注销自己的 PR，不可重新注册或抢回。
        let changes_pr = cdb.first() == Some(&0x5f)
            && !matches!(cdb.get(1).map(|v| v & 0x1f), Some(0x00 | 0x02 | 0x06));
        let grant = grant
            .filter(|g| {
                g.round == self.round
                    && !g.closed
                    && g.deadline > now
                    && match g.phase {
                        Phase::Fencing => pr,
                        Phase::Execution | Phase::Serving => !changes_pr,
                    }
            })
            .ok_or_else(|| TapeError::OwnershipLost {
                device: self.identity().to_string(),
                detail: format!("轮次 {} 的多数派执行许可已失效或阶段不符", self.round),
            })?;
        if grant
            .pinned_lane
            .is_some_and(|(owner, _)| owner != self.handle_id)
        {
            return Err(TapeError::Refused {
                reason: format!("设备 {} 的原本地执行通道已固定", self.identity()),
            });
        }
        Ok(grant.deadline)
    }

    fn check(&self, cdb: &[u8]) -> Result<Instant> {
        let state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.command_deadline(state.as_ref(), cdb, Instant::now())
    }

    fn begin_path(&self, cdb: &[u8]) -> Result<(Instant, PendingPath<'_>)> {
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadline = self.command_deadline(state.as_ref(), cdb, Instant::now())?;
        state.as_mut().expect("valid grant").pending_paths += 1;
        Ok((
            deadline,
            PendingPath {
                permission: &self.permission,
                round: self.round,
                pending: true,
            },
        ))
    }

    fn begin_command(
        &self,
        cdb: &[u8],
        timeout_ms: u32,
        write_payload: Option<&[u8]>,
        pending: Option<&mut PendingPath<'_>>,
    ) -> Result<Option<InFlightCommand<'_>>> {
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        self.command_deadline(state.as_ref(), cdb, now)?;
        if cdb.first() == Some(&0x5f)
            && matches!(cdb.get(1).map(|v| v & 0x1f), Some(0x00 | 0x06))
            && write_payload.is_some_and(|buf| buf.get(8..16) != Some(&[0u8; 8][..]))
            && !state.as_ref().is_some_and(|g| g.phase == Phase::Fencing)
        {
            return Err(TapeError::OwnershipLost {
                device: self.identity().into(),
                detail: "持有期间禁止重新注册 PR".into(),
            });
        }
        Ok(state.as_mut().map(|grant| {
            self.mark_dispatcher(grant);
            if let Some(pending) = pending {
                grant.pending_paths -= 1;
                pending.pending = false;
            }
            let deadline = now + Duration::from_millis(u64::from(timeout_ms));
            let moving = cdb.len() == 12 && cdb[0] == opcode::MOVE_MEDIUM;
            #[cfg(feature = "fdb")]
            if moving {
                grant.move_path = self.move_intent.get().and_then(|intent| {
                    let path = self.fence_nexus.filter(|path| path.valid())?;
                    (grant.commands.is_empty() && Self::matches_move(cdb, intent)).then_some((
                        deadline,
                        path.initiator,
                        path.target,
                    ))
                });
            }
            grant.commands.push((deadline, moving));
            InFlightCommand {
                moving,
                permission: &self.permission,
                round: self.round,
                deadline,
            }
        }))
    }

    fn mark_dispatcher(&self, grant: &mut Grant) {
        if grant
            .last_dispatcher
            .is_some_and(|last| last != self.handle_id)
        {
            self.permission
                .dispatch_generation
                .fetch_add(1, Ordering::AcqRel);
        }
        grant.last_dispatcher = Some(self.handle_id);
    }

    fn proof_is_current(&self) -> bool {
        self.handle_continuous.load(Ordering::Acquire)
            && !self.command_unconfirmed.load(Ordering::Acquire)
            && self.proof_generation.load(Ordering::Acquire)
                == self.permission.dispatch_generation.load(Ordering::Acquire)
    }

    fn wait_path(&self, deadline: Instant) -> Result<bool> {
        let result = self.inner.wait_for_device_path(deadline);
        if !matches!(result, Ok(false)) {
            self.handle_continuous.store(false, Ordering::Release);
        }
        #[cfg(feature = "fdb")]
        if !matches!(result, Ok(false))
            && let Some(probe) = self.permission.device_probe.get()
        {
            probe.expedite();
        }
        result
    }

    fn check_before_dispatch(&self, cdb: &[u8]) -> Result<PendingPath<'_>> {
        // An optional monitor may ignore its own failed sample. A lost
        // registration bracket still stops every subsequent CDB in this attempt.
        #[cfg(feature = "fdb")]
        if self
            .home_checks
            .upgrade()
            .is_some_and(|home| home.registration_changed())
        {
            return Err(TapeError::ReadIntegrity("归槽核验期间 PR 注册代次已变化"));
        }
        let (deadline, pending) = self.begin_path(cdb)?;
        if self.wait_path(deadline)? {
            self.check(cdb)?;
            // Only a successful path recheck under a live grant proves
            // this particular CDB was stopped here, before submission.
            #[cfg(feature = "fdb")]
            if self.sg_home.load(Ordering::Acquire) != 0
                && (cdb.first() == Some(&opcode::PERSISTENT_RESERVE_IN)
                    || cdb == crate::scsi::cdb::load_unload(false))
            {
                return Err(TapeError::SgPathRecheckedBeforeDispatch { opcode: cdb[0] });
            }
            // Tape READ admission can include a shorter PR window than the
            // device lease. End the read so a new attempt rechecks that proof.
            if cdb.first() == Some(&opcode::READ_6) {
                return Err(TapeError::OwnershipLost {
                    device: self.identity().to_owned(),
                    detail: "路径已重新核验，发出磁带 READ 前须重新完成读取准入".into(),
                });
            }
        }
        if self.lane_pinned() && !self.proof_is_current() {
            return Err(TapeError::ReadIntegrity("原设备执行通道已改变，禁止发令"));
        }
        Ok(pending)
    }

    /// A stopped path can take time to revalidate. Enforce the caller's
    /// submission deadline after that wait and the command registration.
    #[cfg(feature = "fdb")]
    pub(super) fn execute_no_data_before(
        &self,
        cdb: &[u8],
        timeout_ms: u32,
        submit_before: Instant,
    ) -> Result<Option<ScsiResult>> {
        if Instant::now() >= submit_before {
            return Ok(None);
        }
        let mut pending = self.check_before_dispatch(cdb)?;
        let command = self.begin_command(cdb, timeout_ms, None, Some(&mut pending))?;
        if Instant::now() >= submit_before {
            return Ok(None);
        }
        self.submit_no_data(cdb, timeout_ms, command).map(Some)
    }

    fn submit_no_data(
        &self,
        cdb: &[u8],
        timeout_ms: u32,
        command: Option<InFlightCommand<'_>>,
    ) -> Result<ScsiResult> {
        let result = self.inner.execute_no_data(cdb, timeout_ms);
        #[cfg(feature = "fdb")]
        if let Some(movement) = command.as_ref().filter(|c| c.moving) {
            self.complete_interrupted_move(movement.deadline, cdb, &result);
        }
        self.check_completion(cdb, 0, &result);
        let result = result?;
        self.check(cdb)?;
        drop(command);
        Ok(result)
    }
}

impl ScsiTransport for GuardedTransport {
    #[cfg(feature = "fdb")]
    fn prepare_write_buffer(&self, bytes: usize) {
        self.inner.prepare_write_buffer(bytes);
    }

    #[cfg(feature = "fdb")]
    fn check_pr_generation(&self, generation: u32) -> Result<()> {
        if let Some(home) = self.home_checks.upgrade()
            && (*home.generation.get_or_init(|| generation) != generation
                || home.registration_changed())
        {
            home.changed.store(true, Ordering::Release);
            return Err(TapeError::ReadIntegrity("归槽核验期间 PR 注册代次已变化"));
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn fenced_fc_path(&self) -> Option<(u64, u64, u16)> {
        self.fence_nexus
            .map(|n| (n.initiator, n.target, n.relative_target))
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
        let (deadline, _pending) = self.begin_path(&[])?;
        let rechecked = self.wait_path(deadline.min(permit_deadline))?;
        self.check(&[])?;
        Ok(rechecked)
    }

    fn execute_no_data(&self, cdb: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        let mut pending = self.check_before_dispatch(cdb)?;
        let command = self.begin_command(cdb, timeout_ms, None, Some(&mut pending))?;
        self.submit_no_data(cdb, timeout_ms, command)
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        let mut pending = self.check_before_dispatch(cdb)?;
        let command = self.begin_command(cdb, timeout_ms, None, Some(&mut pending))?;
        let result = self.inner.execute_read(cdb, buf, timeout_ms);
        self.check_completion(cdb, buf.len(), &result);
        let result = result?;
        self.check(cdb)?;
        drop(command);
        Ok(result)
    }

    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        self.execute_write_with_dispatch(cdb, buf, timeout_ms)
            .into_result()
    }

    fn execute_write_with_dispatch(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout_ms: u32,
    ) -> crate::scsi::transport::ScsiWriteDispatch {
        use crate::scsi::transport::ScsiWriteDispatch::{Dispatched, NotDispatched};
        let mut pending = match self.check_before_dispatch(cdb) {
            Ok(pending) => pending,
            Err(error) => return NotDispatched(error),
        };
        let command = match self.begin_command(cdb, timeout_ms, Some(buf), Some(&mut pending)) {
            Ok(command) => command,
            Err(error) => return NotDispatched(error),
        };
        let result = self.inner.execute_write(cdb, buf, timeout_ms);
        self.check_completion(cdb, buf.len(), &result);
        let result = result.and_then(|result| {
            self.check(cdb)?;
            Ok(result)
        });
        drop(command);
        Dispatched(result)
    }

    fn has_sg_session_epoch(&self) -> bool {
        self.inner.has_sg_session_epoch()
    }

    #[cfg(feature = "fdb")]
    fn retained_home_read(&self) -> Result<Option<crate::scsi::transport::RetainedHomeRead>> {
        self.check(&[])?;
        self.inner.retained_home_read()
    }

    fn retained_partition_record(
        &self,
        partition: u8,
        block: u64,
    ) -> Result<Option<crate::scsi::transport::RetainedPartitionRecord>> {
        self.check(&[])?;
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
    fn ie_station_continuity(&self, address: u16) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.ie_station_continuity(address)
    }
    fn ie_lock_state(
        &self,
        address: u16,
        operation: uuid::Uuid,
    ) -> Result<crate::scsi::transport::IeLockState> {
        self.check(&[])?;
        self.inner.ie_lock_state(address, operation)
    }

    fn acquire_ie_lock(
        &self,
        address: u16,
        operation: uuid::Uuid,
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<[u8; 24]> {
        self.check(&[])?;
        let lock = self.inner.acquire_ie_lock(address, operation, holder)?;
        self.check(&[])?;
        Ok(lock)
    }

    fn release_ie_lock(
        &self,
        address: u16,
        operation: uuid::Uuid,
        token: [u8; 24],
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        self.check(&[])?;
        self.inner
            .release_ie_lock(address, operation, token, holder)?;
        self.check(&[]).map(|_| ())
    }

    fn drive_mount_generation(
        &self,
        address: u16,
    ) -> Option<crate::scsi::transport::DriveMountGeneration> {
        self.check(&[]).ok()?;
        self.inner.drive_mount_generation(address)
    }

    fn element_media_identity(&self, address: u16) -> Option<uuid::Uuid> {
        self.check(&[]).ok()?;
        self.inner.element_media_identity(address)
    }

    fn ie_slot_generation(&self, address: u16) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.ie_slot_generation(address)
    }

    fn ie_door_scope(&self) -> Option<Vec<u16>> {
        self.check(&[]).ok()?;
        self.inner.ie_door_scope()
    }

    fn ie_door_cycle(
        &self,
        operation: uuid::Uuid,
    ) -> Result<Option<crate::scsi::transport::IeDoorCycle>> {
        self.check(&[])?;
        self.inner.ie_door_cycle(operation)
    }

    fn ie_door_revision(&self) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.ie_door_revision()
    }

    fn revoke_unused_ie_door(
        &self,
        operation: uuid::Uuid,
        revision: [u8; 24],
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<bool> {
        self.check(&[])?;
        let revoked = self
            .inner
            .revoke_unused_ie_door(operation, revision, holder)?;
        self.check(&[])?;
        Ok(revoked)
    }

    fn open_ie_door(
        &self,
        scope: &[u16],
        pickup: Option<crate::scsi::transport::IePickupProof>,
        operation: uuid::Uuid,
        revision: [u8; 24],
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        self.check(&[])?;
        self.inner
            .open_ie_door(scope, pickup, operation, revision, holder)?;
        self.check(&[]).map(|_| ())
    }

    fn changer_inventory_revision(&self) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.changer_inventory_revision()
    }
    fn storage_placement(&self, address: u16) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.storage_placement(address)
    }
    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }
    fn guarded_handle_id(&self) -> Option<uuid::Uuid> {
        self.proof_is_current()
            .then(|| *self.proof_id.lock().unwrap_or_else(|e| e.into_inner()))
    }
    fn qualify_guarded_lane(&self) -> Result<Option<uuid::Uuid>> {
        if self.lane_pinned() {
            self.check(&[])?;
            return self
                .guarded_handle_id()
                .map(Some)
                .ok_or(TapeError::ReadIntegrity("原固定设备执行通道已改变"));
        }
        // Consume any changed discovery revision before pinning. This is a
        // path check, not a SCSI command or a new physical proof.
        let (deadline, pending) = self.begin_path(&[])?;
        self.wait_path(deadline)?;
        drop(pending);
        let mut state = self
            .permission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.command_deadline(state.as_ref(), &[], Instant::now())?;
        let grant = state.as_mut().expect("valid grant");
        if grant.pinned_lane.is_some()
            || !grant.commands.is_empty()
            || grant.pending_paths != 0
            || self.command_unconfirmed.load(Ordering::Acquire)
        {
            return Err(TapeError::ReadIntegrity(
                "设备执行通道仍有原未结清命令或固定证明",
            ));
        }
        // Bind the proof to the one local dispatcher. If a sibling completed
        // a command even before this qualification, a previously cached
        // physical baseline must be independently checked again.
        self.mark_dispatcher(grant);
        let mut proof = self.proof_id.lock().unwrap_or_else(|e| e.into_inner());
        if !self.proof_is_current() {
            *proof = uuid::Uuid::new_v4();
            self.proof_generation.store(
                self.permission.dispatch_generation.load(Ordering::Acquire),
                Ordering::Release,
            );
            self.handle_continuous.store(true, Ordering::Release);
        }
        Ok(Some(*proof))
    }
    fn pin_guarded_lane(
        &self,
        expected: Option<uuid::Uuid>,
    ) -> Result<crate::scsi::transport::GuardedLaneScope<'_>> {
        let pin = self.claim_lane(expected)?;
        Ok(crate::scsi::transport::GuardedLaneScope::with_release(
            &self.pinned_lane,
            move || drop(pin),
        ))
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        Some((self.round, Arc::as_ptr(&self.permission) as usize))
    }
    fn identity(&self) -> &str {
        self.inner.identity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::transport::ScsiWriteDispatch;
    use std::time::Duration;

    #[cfg(feature = "fdb")]
    #[test]
    fn closing_for_classification_never_keeps_execution_rights() {
        let p = Permission::default();
        let end = Instant::now() + Duration::from_secs(3);
        assert!(p.renew(10, Phase::Fencing, end));
        p.close_for_classification(10);
        assert!(p.classifying_failure(10, Instant::now()));
        assert!(!p.allows(10, Phase::Fencing));
        assert!(!p.renew(10, Phase::Fencing, end));
        assert!(!p.classifying_failure(10, end));
        assert!(p.renew(11, Phase::Fencing, end));
        assert!(!p.classifying_failure(11, Instant::now()));
    }

    struct RecheckedPath(Option<Arc<Permission>>, bool);

    impl ScsiTransport for RecheckedPath {
        fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
            if let Some(permit) = &self.0 {
                permit.close(1);
            }
            Ok(self.1)
        }

        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("路径核验期间执行许可失效，不得发令");
        }

        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }

        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }

        fn identity(&self) -> &str {
            "TEST"
        }
    }

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn simulated_mutation_proof_survives_actual_actor_transport_layers() {
        use crate::daemon::executor::{monitor::Tracked, operation_guard::Guard};
        use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
        use crate::scsi::{cdb, reservation};
        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let device = library.drive(0);
        let key = reservation::ReservationKey(42);
        reservation::fence(&device, key).unwrap();

        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(3)));
        let guarded = GuardedTransport::new(Box::new(device), permit, 1);
        let tracked = Tracked::new(&guarded, "mutation-test");
        let checked = Guard::new_bracketed_read(&tracked, || {
            reservation::verify_holder_without_ua_retry(&guarded, key)
        });
        assert!(checked.supports_single_medium_mutation());
        let previous = checked.medium_change_token().unwrap();
        let previous_session = checked.session_epoch().unwrap();
        checked
            .execute_no_data(&cdb::write_filemarks(0), 1_000)
            .unwrap()
            .require_good()
            .unwrap();
        let current = checked.medium_change_token().unwrap();
        let current_session = checked.session_epoch().unwrap();
        assert!(checked.verify_single_medium_mutation(
            cdb::opcode::WRITE_FILEMARKS_6,
            previous,
            previous_session,
            current,
            current_session,
        ));
        checked.verify_proof().unwrap();
    }

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn sg_session_evidence_qualifies_only_pinned_managed_shared_lane() {
        use crate::daemon::executor::{monitor::Tracked, operation_guard::Guard};
        use crate::ltfs::{
            mkltfs::{MkltfsOptions, mkltfs},
            volume::LtfsVolume,
        };
        use crate::scsi::{
            onboarding_test_fixture::{SimCartridge, SimLibrary, SimTransport},
            reservation,
        };
        struct SgObservation {
            device: SimTransport,
            supported: bool,
        }
        impl ScsiTransport for SgObservation {
            fn identity(&self) -> &str {
                self.device.identity()
            }
            fn execute_read(
                &self,
                cdb: &[u8],
                bytes: &mut [u8],
                timeout: u32,
            ) -> Result<ScsiResult> {
                self.device.execute_read(cdb, bytes, timeout)
            }
            fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.device.execute_no_data(cdb, timeout)
            }
            fn execute_write(&self, cdb: &[u8], bytes: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.device.execute_write(cdb, bytes, timeout)
            }
            fn session_epoch(&self) -> Option<u64> {
                self.device.session_epoch()
            }
            fn has_sg_session_epoch(&self) -> bool {
                self.supported
            }
        }
        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let key = reservation::ReservationKey(42);
        reservation::fence(&device, key).unwrap();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(30)));
        let guarded = GuardedTransport::new(
            Box::new(SgObservation {
                device,
                supported: true,
            }),
            permit,
            1,
        );
        let tracked = Tracked::new(&guarded, "shared-sg-observation");
        let checked = Guard::new_bracketed_read(&tracked, || {
            reservation::verify_holder_without_ua_retry(&guarded, key)
        });
        assert!(checked.medium_change_token().is_none());
        let mut volume = LtfsVolume::mount(&checked).unwrap();
        volume.set_reservation_guard(Some(key));
        let lane = volume.deferred_shared_issue_guard().unwrap();
        lane.check().unwrap();
        let sibling = guarded.for_same_device(Box::new(SgObservation {
            device: library.drive(0),
            supported: true,
        }));
        assert!(
            sibling
                .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 1000)
                .is_err()
        );
        lane.check().unwrap();
        drop(lane);
        let unsupported = SgObservation {
            device: library.drive(0),
            supported: false,
        };
        let unsupported = guarded.for_same_device(Box::new(unsupported));
        let tracked = Tracked::new(&unsupported, "unsupported-shared-observation");
        let checked = Guard::new_bracketed_read(&tracked, || Ok(()));
        let mut volume = LtfsVolume::mount(&checked).unwrap();
        volume.set_reservation_guard(Some(key));
        assert!(volume.deferred_shared_issue_guard().is_err());
    }

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn cold_recovery_mount_requalifies_before_reading_original_physical_baseline() {
        use crate::daemon::executor::{monitor::Tracked, operation_guard::Guard};
        use crate::ltfs::{
            mkltfs::{MkltfsOptions, mkltfs},
            volume::LtfsVolume,
        };
        use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary, SimTransport};
        use crate::scsi::reservation;
        struct RecheckSim {
            device: SimTransport,
            recheck: Arc<AtomicBool>,
        }
        impl ScsiTransport for RecheckSim {
            fn identity(&self) -> &str {
                self.device.identity()
            }
            fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
                Ok(self.recheck.swap(false, Ordering::AcqRel))
            }
            fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout: u32) -> Result<ScsiResult> {
                self.device.execute_read(cdb, buf, timeout)
            }
            fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.device.execute_no_data(cdb, timeout)
            }
            fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.device.execute_write(cdb, buf, timeout)
            }
            fn session_epoch(&self) -> Option<u64> {
                self.device.session_epoch()
            }
            fn medium_change_token(&self) -> Option<[u8; 32]> {
                self.device.medium_change_token()
            }
        }
        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("L00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("L00001L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let key = reservation::ReservationKey::new(1, 1);
        reservation::fence(&device, key).unwrap();
        let baseline = LtfsVolume::mount(&device)
            .unwrap()
            .committed_index_construct();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(30)));
        let recheck = Arc::new(AtomicBool::new(true));
        let guarded = GuardedTransport::new(
            Box::new(RecheckSim {
                device,
                recheck: Arc::clone(&recheck),
            }),
            permit,
            1,
        );
        let tracked = Tracked::new(&guarded, "cold-recovery-lane");
        let checked = Guard::new(&tracked, || Ok(()));
        let old = checked.guarded_handle_id().unwrap();
        let mounted = LtfsVolume::mount_for_deferred_recovery(&checked, key).unwrap();
        assert_eq!(
            mounted
                .verified_deferred_recovery_index_construct()
                .unwrap(),
            baseline
        );
        let fresh = checked
            .guarded_handle_id()
            .expect("fresh verified path has a qualified lane");
        assert_ne!(fresh, old);
        assert!(checked.pin_guarded_lane(Some(old)).is_err());
        assert!(checked.pin_guarded_lane(Some(fresh)).is_ok());

        // A first new group that sees another pre-admission scope recheck must
        // independently verify the original clean index and EOD before writing.
        let mut ordinary = LtfsVolume::mount(&checked).unwrap();
        ordinary.set_reservation_guard(Some(key));
        let expected = ordinary.body_append_start().unwrap();
        recheck.store(true, Ordering::Release);
        let (start, lane) = ordinary.first_deferred_body_start().unwrap();
        assert_eq!(start, expected);
        let body_lane = checked.guarded_handle_id().unwrap();
        assert_ne!(body_lane, fresh);
        assert!(checked.pin_guarded_lane(Some(fresh)).is_err());
        // Exercise the actual LTFS write and strict body barrier under the new
        // scope, rather than merely accepting a UUID from the mock transport.
        let bytes = vec![0x31; start.block_size as usize];
        ordinary
            .append_managed_file("/fresh", &mut &bytes[..], None, bytes.len() as u64, 8)
            .unwrap();
        ordinary
            .persist_original_body_append(key, start.block + 1)
            .unwrap();
        assert_eq!(checked.guarded_handle_id(), Some(body_lane));
        drop(lane);
    }

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn paged_cold_recovery_pins_fresh_lane_before_mount_and_body_proof() {
        use crate::daemon::executor::{monitor::Tracked, operation_guard::Guard};
        use crate::ltfs::{
            mkltfs::{MkltfsOptions, mkltfs},
            volume::LtfsVolume,
        };
        use crate::scsi::{
            onboarding_test_fixture::{SimCartridge, SimLibrary},
            reservation,
            transport::pin_recovery_lane,
        };
        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("L00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("L00001L8", 0).unwrap();
        let raw = library.drive(0);
        mkltfs(&raw, &MkltfsOptions::default()).unwrap();
        let key = reservation::ReservationKey::new(1, 1);
        reservation::fence(&raw, key).unwrap();
        let original = LtfsVolume::mount(&raw).unwrap().committed_index_construct();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(30)));
        let guarded = GuardedTransport::new(Box::new(raw), permit, 1);
        let tur = crate::scsi::cdb::test_unit_ready();
        guarded
            .execute_no_data(&tur, 1000)
            .unwrap()
            .into_good()
            .unwrap();
        let preceding_handle = guarded.guarded_handle_id().unwrap();
        let sibling = guarded.for_same_device(Box::new(library.drive(0)));
        sibling
            .execute_no_data(&tur, 1000)
            .unwrap()
            .into_good()
            .unwrap();
        assert_eq!(guarded.guarded_handle_id(), None);
        let tracked = Tracked::new(&guarded, "recover-writer");
        let checked = Guard::new_bracketed_read(&tracked, || {
            reservation::verify_holder_without_ua_retry(&guarded, key)
        });

        let (handle, lane) = pin_recovery_lane(&checked).unwrap();
        assert_ne!(handle, preceding_handle);
        assert!(checked.pin_guarded_lane(Some(preceding_handle)).is_err());
        assert!(sibling.execute_no_data(&tur, 1000).is_err());
        let mounted = LtfsVolume::mount_for_deferred_recovery(&checked, key).unwrap();
        assert_eq!(
            mounted
                .verified_deferred_recovery_index_construct()
                .unwrap(),
            original
        );
        checked.verify_proof().unwrap();
        assert_eq!(checked.guarded_handle_id(), Some(handle));
        assert!(sibling.execute_no_data(&tur, 1000).is_err());
        drop(lane);
        sibling
            .execute_no_data(&tur, 1000)
            .unwrap()
            .into_good()
            .unwrap();
        assert_eq!(checked.guarded_handle_id(), None);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn guarded_handle_identity_distinguishes_reopened_lane_under_same_permission() {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(3)));
        let original = GuardedTransport::new(Box::new(RecheckedPath(None, true)), permit, 1);
        let reopened = original.for_same_device(Box::new(RecheckedPath(None, false)));
        assert_eq!(original.execution_guard(), reopened.execution_guard());
        assert_ne!(original.guarded_handle_id(), reopened.guarded_handle_id());
        assert_eq!(original.identity(), reopened.identity());
        let tracked = crate::daemon::executor::monitor::Tracked::new(&original, "write");
        let guard = crate::daemon::executor::operation_guard::Guard::new(&tracked, || Ok(()));
        assert_eq!(original.guarded_handle_id(), guard.guarded_handle_id());
        assert!(
            original
                .wait_for_device_path(Instant::now() + Duration::from_secs(3))
                .unwrap()
        );
        assert!(guard.guarded_handle_id().is_none());
        assert!(reopened.guarded_handle_id().is_some());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn pinned_lane_refuses_all_alternate_handle_commands_until_last_scope_ends() {
        use std::sync::atomic::AtomicUsize;
        struct Count(Arc<AtomicUsize>);
        impl ScsiTransport for Count {
            fn identity(&self) -> &str {
                "shared LUN"
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(ScsiResult {
                    status: 0,
                    transferred: 0,
                    duration_ms: 1,
                    sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
                })
            }
            fn execute_read(&self, cdb: &[u8], _: &mut [u8], timeout: u32) -> Result<ScsiResult> {
                self.execute_no_data(cdb, timeout)
            }
            fn execute_write(&self, cdb: &[u8], _: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.execute_no_data(cdb, timeout)
            }
        }
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Execution, Instant::now() + Duration::from_secs(3)));
        let commands = Arc::new(AtomicUsize::new(0));
        let mut owner = GuardedTransport::new(Box::new(Count(commands.clone())), permit.clone(), 1);
        let alternate = owner.for_same_device(Box::new(Count(commands.clone())));
        let lane = owner.qualify_guarded_lane().unwrap().unwrap();
        let checking = owner.begin_sg_home(lane).unwrap();
        assert!(alternate.execute_no_data(&[0x92], 1000).is_err());
        assert!(owner.begin_sg_home(lane).is_err());
        assert_eq!(owner.qualify_guarded_lane().unwrap(), Some(lane));
        assert!(permit.renew(1, Phase::Execution, Instant::now() + Duration::from_secs(3)));
        assert!(alternate.execute_no_data(&[0x92], 1000).is_err());
        assert_eq!(commands.load(Ordering::Relaxed), 0);
        drop(checking);
        let scope = owner.pin_guarded_lane(owner.guarded_handle_id()).unwrap();
        let nested = owner.pin_guarded_lane(owner.guarded_handle_id()).unwrap();
        assert!(
            alternate
                .pin_guarded_lane(alternate.guarded_handle_id())
                .is_err()
        );
        assert!(matches!(
            alternate.execute_read(&[0x12], &mut [0], 1000),
            Err(TapeError::Refused { .. })
        ));
        assert!(permit.allows(1, Phase::Execution));
        assert!(matches!(
            alternate.execute_write_with_dispatch(&[0x0a], &[0], 1000),
            ScsiWriteDispatch::NotDispatched(TapeError::Refused { .. })
        ));
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(3)));
        drop(scope);
        assert!(alternate.execute_no_data(&[0x92], 1000).is_err());
        owner.execute_no_data(&[0x92], 1000).unwrap();
        assert_eq!(commands.load(Ordering::Relaxed), 1);
        drop(nested);
        alternate.execute_no_data(&[0x92], 1000).unwrap();
        assert_eq!(commands.load(Ordering::Relaxed), 2);
        let qualified = owner.qualify_guarded_lane().unwrap().unwrap();
        alternate.execute_no_data(&[0x92], 1000).unwrap();
        assert!(owner.pin_guarded_lane(Some(qualified)).is_err());
        let fresh = owner.qualify_guarded_lane().unwrap().unwrap();
        assert_ne!(fresh, qualified);
        assert!(owner.pin_guarded_lane(Some(fresh)).is_ok());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn lane_cannot_be_pinned_while_an_alternate_handle_checks_path_or_executes() {
        use std::sync::mpsc::{Receiver, Sender, channel};
        struct PausedCommand {
            progress: Sender<()>,
            resume: Receiver<()>,
        }
        impl ScsiTransport for PausedCommand {
            fn identity(&self) -> &str {
                "shared LUN"
            }
            fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
                self.progress.send(()).unwrap();
                self.resume.recv().unwrap();
                Ok(false)
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                self.progress.send(()).unwrap();
                self.resume.recv().unwrap();
                Ok(ScsiResult {
                    status: 0,
                    transferred: 0,
                    duration_ms: 1,
                    sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
                })
            }
            fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(
            1,
            Phase::Execution,
            Instant::now() + Duration::from_secs(30)
        ));
        let owner = GuardedTransport::new(Box::new(RecheckedPath(None, false)), permit, 1);
        let (progress, reached) = channel();
        let (proceed, resume) = channel();
        let alternate = owner.for_same_device(Box::new(PausedCommand { progress, resume }));
        let worker = std::thread::spawn(move || alternate.execute_no_data(&[0x92], 1000));
        reached.recv_timeout(Duration::from_secs(3)).unwrap();
        let while_checking = owner.pin_guarded_lane(owner.guarded_handle_id()).is_err();
        proceed.send(()).unwrap();
        reached.recv_timeout(Duration::from_secs(3)).unwrap();
        let while_executing = owner.pin_guarded_lane(owner.guarded_handle_id()).is_err();
        proceed.send(()).unwrap();
        worker.join().unwrap().unwrap();
        assert!(while_checking);
        assert!(while_executing);
        assert!(owner.pin_guarded_lane(owner.guarded_handle_id()).is_err());
        let qualified = owner.qualify_guarded_lane().unwrap();
        assert!(owner.pin_guarded_lane(qualified).is_ok());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn pinned_lane_recheck_never_dispatches_mutating_command() {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(3)));
        // The fixture panics if a WRITE is dispatched.
        let guarded = GuardedTransport::new(Box::new(RecheckedPath(None, true)), permit, 1);
        let _scope = guarded
            .pin_guarded_lane(guarded.guarded_handle_id())
            .unwrap();
        assert!(guarded.execute_write(&[0x0a], &[1], 1000).is_err());
        assert!(guarded.guarded_handle_id().is_none());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn pinned_recovery_read_then_path_recheck_refuses_barrier() {
        struct ReadThenRecheck(std::cell::Cell<bool>);
        impl ScsiTransport for ReadThenRecheck {
            fn identity(&self) -> &str {
                "cold-recovery-path"
            }
            fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
                Ok(self.0.get())
            }
            fn execute_read(&self, _: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
                self.0.set(true);
                Ok(ScsiResult {
                    status: 0,
                    sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
                    transferred: buf.len(),
                    duration_ms: 1,
                })
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("invalidated recovery lane must not issue WFM")
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("invalidated recovery lane must not issue WRITE")
            }
        }
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(3)));
        let guarded = GuardedTransport::new(
            Box::new(ReadThenRecheck(std::cell::Cell::new(false))),
            permit,
            1,
        );
        let _scope = guarded
            .pin_guarded_lane(guarded.guarded_handle_id())
            .unwrap();
        guarded
            .execute_read(&crate::scsi::cdb::read_6(false, 1), &mut [0], 1000)
            .unwrap();
        assert!(
            guarded
                .execute_no_data(&crate::scsi::cdb::write_filemarks(0), 1000)
                .is_err()
        );
        assert!(guarded.guarded_handle_id().is_none());
    }

    #[test]
    fn positioning_dispatch_denies_revocation_during_path_check() {
        for direction in ["no-data", "read", "write"] {
            let permit = Arc::new(Permission::default());
            assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(3)));
            let guarded = GuardedTransport::new(
                Box::new(RecheckedPath(Some(permit.clone()), false)),
                permit,
                1,
            );
            let result = match direction {
                "no-data" => guarded.execute_no_data(&[0x92], 30_000),
                "read" => guarded.execute_read(&[0x08], &mut [0; 1], 30_000),
                _ => guarded.execute_write(&[0x0a], &[0; 1], 30_000),
            };
            assert!(matches!(result, Err(TapeError::OwnershipLost { .. })));
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn no_data_deadline_expired_during_path_wait_does_not_submit() {
        struct DeadlinePath(Instant, Arc<AtomicBool>);
        impl ScsiTransport for DeadlinePath {
            fn identity(&self) -> &str {
                "TEST"
            }
            fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
                self.1.store(true, Ordering::Release);
                std::thread::sleep(
                    self.0.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
                );
                Ok(false)
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("expired submission must not issue a CDB");
            }
            fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Execution, Instant::now() + Duration::from_secs(5)));
        let submit_before = Instant::now() + Duration::from_millis(200);
        let waited = Arc::new(AtomicBool::new(false));
        let guarded = GuardedTransport::new(
            Box::new(DeadlinePath(submit_before, Arc::clone(&waited))),
            Arc::clone(&permit),
            1,
        );
        assert!(
            guarded
                .execute_no_data_before(&[0x92], 1000, submit_before)
                .unwrap()
                .is_none()
        );
        assert!(waited.load(Ordering::Acquire));
        let state = permit.state.lock().unwrap();
        let grant = state.as_ref().unwrap();
        assert!(grant.commands.is_empty());
        assert_eq!(grant.pending_paths, 0);
    }

    #[test]
    fn positioning_final_gate_preserves_registration_phase() {
        let permit = Arc::new(Permission::default());
        let end = Instant::now() + Duration::from_secs(3);
        assert!(permit.renew(1, Phase::Fencing, end));
        let drive = GuardedTransport::new(Box::new(RecheckedPath(None, false)), permit.clone(), 1);
        let cdb = [0x5f, 0x06];
        let mut payload = [0; 24];
        payload[15] = 1;
        assert!(
            drive
                .begin_command(&cdb, 1000, Some(&payload), None)
                .is_ok()
        );
        assert!(permit.renew(1, Phase::Execution, end));
        assert!(matches!(
            drive.begin_command(&cdb, 1000, Some(&payload), None),
            Err(TapeError::OwnershipLost { .. })
        ));
        payload[15] = 0;
        assert!(
            drive
                .begin_command(&cdb, 1000, Some(&payload), None)
                .is_ok()
        );
    }

    #[test]
    fn positioning_progress_is_bounded_by_command_and_permit() {
        let start = Instant::now();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, start + Duration::from_secs(2)));
        let drive = GuardedTransport::new(Box::new(RecheckedPath(None, false)), permit.clone(), 1);
        let command = drive
            .begin_command(&[0x92], 3000, None, None)
            .unwrap()
            .unwrap();
        assert!(permit.command_in_flight(1, Instant::now()));
        assert!(permit.renew(1, Phase::Serving, start + Duration::from_secs(6)));
        assert!(permit.command_in_flight(1, start + Duration::from_secs(2)));
        assert!(!permit.command_in_flight(1, command.deadline));
        drop(command);
        assert!(!permit.command_in_flight(1, Instant::now()));
        let _command = drive
            .begin_command(&[0x92], 3000, None, None)
            .unwrap()
            .unwrap();
        permit.close(1);
        assert!(!permit.command_in_flight(1, Instant::now()));
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn unconfirmed_command_on_a_second_handle_blocks_the_shared_stop_proof() {
        struct TransportLost;

        impl ScsiTransport for TransportLost {
            fn identity(&self) -> &str {
                "TEST"
            }

            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }

            fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
                Err(TapeError::ScsiHost(3))
            }

            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }

        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let owner = GuardedTransport::new(Box::new(TransportLost), permit, 1);
        assert!(owner.commands_confirmed());
        let loan = owner.for_same_device(Box::new(TransportLost));
        assert!(matches!(
            loan.execute_read(&[0x12], &mut [0; 8], 1_000),
            Err(TapeError::ScsiHost(3))
        ));
        drop(loan);
        assert!(!owner.commands_confirmed());
    }

    #[test]
    fn path_recheck_requires_fresh_tape_read_admission() {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let device = GuardedTransport::new(Box::new(RecheckedPath(None, true)), permit, 1);
        let cdb = crate::scsi::cdb::read_6(true, 1);
        assert!(matches!(
            device.execute_read(&cdb, &mut [0; 8], 1_000),
            Err(TapeError::OwnershipLost { .. })
        ));
    }

    #[test]
    fn path_recheck_revalidates_permission_before_dispatch() {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let device = GuardedTransport::new(
            Box::new(RecheckedPath(Some(permit.clone()), true)),
            permit,
            1,
        );
        assert!(matches!(
            device.execute_write_with_dispatch(&[0x0a], &[0], 1_000),
            ScsiWriteDispatch::NotDispatched(TapeError::OwnershipLost { .. })
        ));
    }
}

#[cfg(all(test, feature = "fdb"))]
mod authority_tests;
