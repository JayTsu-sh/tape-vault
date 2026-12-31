//! Only delay the next independent open. No I/O result or scheduling hint
//! creates an ExecEvent::Capability, renews a lease or authorizes a CDB.
use super::*;
use crate::daemon::discovery::DriveProbeKind;
use crate::daemon::executor::DeviceKind;
use crate::daemon::permission::DeviceActivityState;
use crate::managed_catalog::DeviceClaim;
use crate::scsi::cdb::opcode::{READ_6, READ_POSITION, WRITE_6, WRITE_ATTRIBUTE};
use crate::scsi::device::ScsiResult;

const FAST: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_millis(500);
const SLOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::daemon) enum Role {
    Standby(u64),
    Serving(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::daemon) enum Evidence {
    Full,
    Limited,
}

#[derive(Default, Debug)]
pub(in crate::daemon) struct Schedule(Mutex<State>);

// A fresh idle report and a full open are prerequisites for asking FDB.
// The reply applies to one interval only. Nothing is published to Raft.
#[derive(Debug, Default, PartialEq, Eq)]
enum DriveWait {
    #[default]
    Inactive,
    MayCheck,
    Confirmed,
}

#[derive(Default, Debug)]
struct State {
    role: Option<Role>,
    busy: Option<bool>,
    last_tick: Option<Instant>,
    limit: Duration,
    last_data: Option<Instant>,
    urgent: bool,
    // No synthetic capability report while waiting. A standby that actually
    // skipped a probe must complete a fresh open before it can start fencing.
    standby_wait: Option<u64>,
    last_check: Option<(Instant, u64)>,
    opening_epoch: u64,
    owner_limit: Duration,
    idle_changer: Option<DeviceActivityState>,
    drive_wait: DriveWait,
    next_lookup: Option<Instant>,
}

impl State {
    fn within_wait_window(&self, at: Instant, now: Instant) -> bool {
        !self.urgent
            && now.saturating_duration_since(at) < self.limit
            && self
                .last_tick
                .is_some_and(|t| now.saturating_duration_since(t) < self.limit)
    }

    fn maximum_delay(&self, device: DeviceKind) -> Duration {
        if device == DeviceKind::Changer {
            self.owner_limit.min(Duration::from_secs(2))
        } else {
            self.owner_limit
        }
    }
}

impl Schedule {
    #[cfg(test)]
    pub(in crate::daemon) fn update(
        &self,
        role: Option<Role>,
        busy: Option<bool>,
        validity: Duration,
        now: Instant,
    ) {
        self.update_scoped(role, busy, validity, now, None);
    }

    pub(in crate::daemon) fn update_scoped(
        &self,
        role: Option<Role>,
        busy: Option<bool>,
        validity: Duration,
        now: Instant,
        changer: Option<&DeviceActivityState>,
    ) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let idle = changer.filter(|a| {
            !a.busy
                && busy == Some(false)
                && matches!(role, Some(Role::Serving(r) | Role::Standby(r)) if r == a.round)
        });
        if state.idle_changer.as_ref() != idle
            || state.role != role
            || state
                .last_tick
                .is_none_or(|at| now.saturating_duration_since(at) >= state.limit)
        {
            state.drive_wait = DriveWait::Inactive;
            state.idle_changer = idle.cloned();
        }
        if state.role != role {
            state.role = role;
            state.last_data = None;
            state.urgent = true;
        }
        // An activity change affects only the delay measured from the last
        // real probe. It cannot mark a probe successful or postpone the limit.
        state.busy = busy;
        state.owner_limit = (validity / 2).min(Duration::from_secs(5));
        state.limit = (validity / 4).clamp(FAST, SLOW);
        state.last_tick = Some(now);
    }

    /// A new assignment invalidates even a check started after the old
    /// owner left, when the scheduling role was already unknown.
    pub(in crate::daemon) fn assignment_changed(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.drive_wait = DriveWait::Inactive;
        state.idle_changer = None;
        state.role = None;
        state.busy = None;
        state.last_data = None;
        state.urgent = true;
    }

    pub(in crate::daemon) fn expedite(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.last_data = None;
        state.urgent = true;
    }

    pub(in crate::daemon) fn completion(
        &self,
        round: u64,
        cdb: &[u8],
        bytes: usize,
        result: &Result<ScsiResult>,
    ) {
        let data = matches!(cdb.first(), Some(&READ_6 | &WRITE_6));
        // MAM writes and the short-form READ POSITION have fixed lengths.
        // Attribute reads and other variable-length replies may return less.
        let exact = data
            || matches!(cdb.first(), Some(&WRITE_ATTRIBUTE))
            || (cdb.first() == Some(&READ_POSITION) && cdb.get(1) == Some(&0));
        let good = result.as_ref().is_ok_and(|r| {
            r.status == 0 && r.sense.sense_key == 0 && (!exact || r.transferred == bytes)
        });
        if !good {
            self.expedite();
        } else if data && bytes != 0 {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.role == Some(Role::Serving(round)) {
                // A later successful transfer must not clear a pending fault.
                state.last_data = Some(Instant::now());
            }
        }
    }

    pub(in crate::daemon) fn waiting_for(&self, round: u64) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .standby_wait
            == Some(round)
    }

    pub(in crate::daemon) fn ready_to_fence(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .standby_wait
            .is_none()
    }

    // Never round the owner's deadline up to the next logical poll.
    pub(in crate::daemon) fn sleep_budget(
        &self,
        now: Instant,
        delay: Duration,
        device: DeviceKind,
    ) -> Duration {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some((at, _)) = state.last_check else {
            return delay;
        };
        let deadline = if Self::busy_is_current(&state) {
            if !matches!(state.role, Some(Role::Serving(_))) {
                return delay;
            }
            state.maximum_delay(device)
        } else if device == DeviceKind::Drive {
            // A quiet FDB-only poll must not restart the idle timer.
            Self::poll_interval(&state, now)
        } else if state.drive_wait == DriveWait::Confirmed && !state.urgent {
            state.limit
        } else {
            Duration::from_millis(250)
        };
        delay.min(deadline.saturating_sub(now.saturating_duration_since(at)))
    }

    // Silence can postpone a device open, never the FDB eligibility check.
    pub(in crate::daemon) fn defer(&self, now: Instant, device: DeviceKind) -> bool {
        let current = crate::daemon::discovery::sg_probe_epoch();
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.drive_wait == DriveWait::Inactive && !Self::busy_is_current(&state) {
            return false;
        }
        let Some((at, epoch)) = state.last_check else {
            return false;
        };
        if current != Some(epoch) || epoch != crate::daemon::discovery::sg_disruption() {
            state.urgent = true;
            return false;
        }
        // A pending idle delay uses the very same SG snapshot as a busy
        // delay. Invalidate it before either branch can skip an open.
        if !Self::busy_is_current(&state) {
            return false;
        }
        match state.role {
            Some(Role::Standby(round)) => {
                state.standby_wait = Some(round);
                true
            }
            Some(Role::Serving(_)) => {
                let limit = state.maximum_delay(device);
                now.saturating_duration_since(at) < limit
            }
            None => false,
        }
    }

    // Keep idle polling bounded by validity/4 and one second. Use the
    // timestamp of the actual full open, never the end of the FDB read.
    pub(in crate::daemon) fn defer_drive_wait(
        &self,
        now: Instant,
        lookup: impl FnOnce(DeviceClaim) -> bool,
    ) -> bool {
        let (activity, at, epoch) = {
            let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let (Some(idle), Some((at, epoch))) = (s.idle_changer.clone(), s.last_check) else {
                return false;
            };
            if !s.within_wait_window(at, now) {
                return false;
            }
            match s.drive_wait {
                DriveWait::Inactive => return false,
                DriveWait::Confirmed => return true,
                DriveWait::MayCheck => {}
            }
            if s.next_lookup.is_some_and(|t| now < t) {
                return false;
            }
            s.next_lookup = Some(now + SLOW);
            (idle, at, epoch)
        };
        let Ok(node) = u8::try_from(activity.node) else {
            return false;
        };
        if !lookup(DeviceClaim {
            node,
            round: activity.round,
        }) {
            return false;
        }
        let current = crate::daemon::discovery::sg_probe_epoch();
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now().max(now);
        if !s.within_wait_window(at, now)
            || s.drive_wait != DriveWait::MayCheck
            || s.idle_changer.as_ref() != Some(&activity)
            || s.last_check != Some((at, epoch))
            || current != Some(epoch)
            || epoch != crate::daemon::discovery::sg_disruption()
        {
            return false;
        }
        s.drive_wait = DriveWait::Confirmed;
        if let Some(Role::Standby(round)) = s.role {
            s.standby_wait = Some(round);
        }
        true
    }

    // Accept a positive report and clear the standby interlock in one
    // decision. A fault, role change or SG disruption while opening must
    // leave the candidate silent until an independent check succeeds.
    pub(in crate::daemon) fn checked(&self, evidence: Evidence) -> bool {
        // The last FC query may have blocked since the SG provider opened.
        // Refresh the kernel view even if every other worker is quiet.
        let current = match evidence {
            Evidence::Full => crate::daemon::discovery::full_probe_epoch(),
            Evidence::Limited => crate::daemon::discovery::sg_probe_epoch(),
        };
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.urgent
            || current != Some(state.opening_epoch)
            || state.opening_epoch != crate::daemon::discovery::sg_disruption()
        {
            state.urgent = true;
            return false;
        }
        if evidence == Evidence::Limited && !Self::busy_is_current(&state) {
            return false;
        }
        state.last_check = Some((Instant::now(), state.opening_epoch));
        if evidence == Evidence::Full {
            state.standby_wait = None;
            if state.idle_changer.is_some() {
                state.drive_wait = DriveWait::MayCheck;
            }
        }
        true
    }

    fn interval(&self, now: Instant) -> Duration {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        Self::poll_interval(&state, now)
    }

    fn poll_interval(state: &State, now: Instant) -> Duration {
        if state.urgent
            || (state.standby_wait.is_some() && !Self::busy_is_current(state))
            || state
                .last_tick
                .is_none_or(|t| now.saturating_duration_since(t) >= state.limit)
        {
            return FAST;
        }
        let target = match (state.role, state.busy) {
            (None, _) => FAST,
            (Some(Role::Standby(_)), Some(false)) => IDLE,
            (Some(_), Some(true)) | (Some(Role::Standby(_)), None) => SLOW,
            (Some(Role::Serving(_)), _)
                if state
                    .last_data
                    .is_some_and(|t| now.saturating_duration_since(t) < IDLE) =>
            {
                SLOW
            }
            (Some(Role::Serving(_)), _) => IDLE,
        };
        target.min(state.limit)
    }

    fn busy_is_current(state: &State) -> bool {
        !state.urgent
            && state.role.is_some()
            && state.busy == Some(true)
            && state
                .last_tick
                .is_some_and(|tick| tick.elapsed() < state.limit)
    }

    pub(in crate::daemon) fn begin_probe(&self) -> bool {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // Clear before open, so a racing error during the probe is retained.
        let busy = Self::busy_is_current(&state) && state.standby_wait.is_none();
        state.last_check = None;
        state.drive_wait = DriveWait::Inactive;
        state.opening_epoch = crate::daemon::discovery::sg_disruption();
        state.urgent = false;
        busy
    }

    fn check(
        &self,
        stable: bool,
        allowed: impl FnOnce() -> Result<()>,
        open: impl FnOnce(bool) -> Result<DriveProbeKind>,
    ) -> Option<bool> {
        let reduced = self.begin_probe() && stable;
        if allowed().is_err() {
            return Some(false);
        }
        let still_busy = {
            let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if state.urgent {
                return None;
            }
            Self::busy_is_current(&state)
        };
        let Ok(kind) = open(reduced && still_busy) else {
            return Some(false);
        };
        let evidence = match kind {
            DriveProbeKind::Full => Evidence::Full,
            DriveProbeKind::BoundVpd => Evidence::Limited,
        };
        self.checked(evidence).then_some(true)
    }

    pub(super) fn run(
        &self,
        stop: &AtomicBool,
        allowed: impl Fn() -> Result<()>,
        mut open: impl FnMut(bool) -> Result<DriveProbeKind>,
        events: &mpsc::Sender<NodeInput>,
    ) {
        let mut previous_ok = false;
        let mut stable = false;
        while !stop.load(Ordering::Acquire) {
            // Poll FDB isolation on the original cadence, even while SCSI
            // is quiet. Silence cannot renew a candidate, warm it up or fail it.
            let deferred = stable && self.defer(Instant::now(), DeviceKind::Drive);
            let observation = if deferred {
                // A failed isolation check is a real negative observation.
                allowed().err().map(|_| false)
            } else {
                self.check(stable, &allowed, &mut open)
            };
            if let Some(eligible) = observation {
                if events
                    .send(NodeInput::Exec(ExecEvent::Capability {
                        drives: usize::from(eligible),
                        eligible,
                    }))
                    .is_err()
                {
                    break;
                }
                stable = eligible && previous_ok;
                previous_ok = eligible;
            } else if !deferred {
                // An interrupted check is neither success nor failure.
                // Keep FAST backoff under persistent disruption.
                stable = false;
                previous_ok = false;
            }
            let finished = Instant::now();
            while !stop.load(Ordering::Acquire) {
                let now = Instant::now();
                let interval = if stable { self.interval(now) } else { FAST };
                let remaining = self.sleep_budget(
                    now,
                    interval.saturating_sub(now.duration_since(finished)),
                    DeviceKind::Drive,
                );
                if remaining.is_zero() {
                    break;
                }
                // Reconsider local faults and role changes every 100 ms even
                // during the longest sleep. Never sleep holding a shared lock.
                std::thread::park_timeout(remaining.min(FAST));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(n: usize) -> Result<ScsiResult> {
        Ok(ScsiResult {
            status: 0,
            transferred: n,
            sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
            duration_ms: 1,
        })
    }

    #[test]
    fn only_matching_recent_data_delays_serving_probes() {
        let schedule = Schedule::default();
        let now = Instant::now();
        assert_eq!(schedule.interval(now), FAST);
        schedule.update(Some(Role::Serving(8)), None, Duration::from_secs(6), now);
        assert_eq!(schedule.interval(now), FAST);
        schedule.begin_probe();
        for (round, op) in [(7, WRITE_6), (8, 0x5e), (8, 0x12)] {
            schedule.completion(round, &[op], 256, &reply(256));
            assert_eq!(schedule.interval(now), IDLE);
        }
        for op in [READ_6, WRITE_6] {
            schedule.completion(8, &[op], 512, &reply(512));
            let at = Instant::now();
            schedule.update(Some(Role::Serving(8)), None, Duration::from_secs(6), at);
            assert_eq!(schedule.interval(at), SLOW);
            assert_eq!(schedule.interval(at + IDLE), IDLE);
            assert_eq!(schedule.interval(at + SLOW), FAST);
        }
        schedule.update(Some(Role::Serving(9)), None, Duration::from_secs(6), now);
        assert_eq!(schedule.interval(now), FAST);
        schedule.begin_probe();
        assert_eq!(schedule.interval(now), IDLE);
    }

    #[test]
    fn failed_or_short_completion_cannot_be_masked_by_another_write() {
        let schedule = Schedule::default();
        let now = Instant::now();
        schedule.update(Some(Role::Serving(2)), None, Duration::from_secs(6), now);
        for failed in [reply(1), Err(TapeError::ScsiHost(3))] {
            schedule.begin_probe();
            schedule.completion(2, &[WRITE_6], 2, &failed);
            schedule.completion(2, &[WRITE_6], 2, &reply(2));
            assert_eq!(schedule.interval(now), FAST);
        }
    }

    #[test]
    fn real_deadline_respects_startup_and_standby_poll_intervals() {
        let s = Schedule::default();
        let device = DeviceKind::Drive;
        s.begin_probe();
        assert!(s.checked(Evidence::Full));
        let at = s.0.lock().unwrap().last_check.unwrap().0;
        assert_eq!(s.sleep_budget(at, FAST, device), FAST);
        for role in [Role::Standby(7), Role::Serving(7)] {
            s.update(Some(role), None, Duration::from_secs(6), Instant::now());
            s.begin_probe();
            assert!(s.checked(Evidence::Full));
            if matches!(role, Role::Serving(_)) {
                s.completion(7, &[WRITE_6], 2, &reply(2));
            }
            let at = s.0.lock().unwrap().last_check.unwrap().0;
            assert_eq!(s.sleep_budget(at + FAST, SLOW, device), SLOW - FAST);
        }
    }

    #[test]
    fn standby_interval_is_bounded_by_the_configured_validity() {
        let schedule = Schedule::default();
        let now = Instant::now();
        for (ms, expected) in [
            (6000, SLOW),
            (2000, IDLE),
            (1000, Duration::from_millis(250)),
            (100, FAST),
        ] {
            schedule.update(Some(Role::Standby(5)), None, Duration::from_millis(ms), now);
            schedule.begin_probe();
            assert_eq!(schedule.interval(now), expected);
        }
        schedule.update(None, None, Duration::from_secs(6), now);
        schedule.begin_probe();
        assert_eq!(schedule.interval(now), FAST);
    }

    #[test]
    fn current_owner_activity_moves_probes_into_idle_windows() {
        let schedule = Schedule::default();
        let now = Instant::now();
        let validity = Duration::from_secs(6);
        for role in [Role::Standby(5), Role::Serving(5)] {
            schedule.update(Some(role), Some(false), validity, now);
            schedule.begin_probe();
            assert_eq!(schedule.interval(now), IDLE);
            // A busy transition retains the deadline relative to the last real
            // probe and does not schedule a new immediate probe.
            schedule.update(Some(role), Some(true), validity, now + FAST);
            assert_eq!(schedule.interval(now + FAST), SLOW);
            schedule.update(Some(role), Some(false), validity, now + FAST);
            assert_eq!(schedule.interval(now + FAST), IDLE);
            schedule.update(Some(role), Some(true), Duration::from_secs(1), now);
            assert_eq!(schedule.interval(now), Duration::from_millis(250));
            assert_eq!(schedule.interval(now + Duration::from_millis(250)), FAST);
            schedule.update(Some(role), None, validity, now);
            assert_eq!(
                schedule.interval(now),
                if matches!(role, Role::Standby(_)) {
                    SLOW
                } else {
                    IDLE
                }
            );
            schedule.expedite();
            assert_eq!(schedule.interval(now), FAST);
        }
        schedule.update(None, Some(true), validity, now);
        schedule.begin_probe();
        assert_eq!(schedule.interval(now), FAST);
    }

    #[test]
    fn all_busy_activity_pauses_standby_without_granting_takeover() {
        for device in [DeviceKind::Drive, DeviceKind::Changer] {
            let s = Schedule::default();
            let role = Some(Role::Standby(21));
            let valid = Duration::from_secs(6);
            s.update(role, Some(true), valid, Instant::now());
            assert!(!s.defer(Instant::now(), device));
            s.begin_probe();
            s.checked(Evidence::Full);
            for delay in [1, 10, 90] {
                let now = Instant::now() + Duration::from_secs(delay);
                s.update(role, Some(true), valid, now);
                assert!(s.defer(now, device));
                assert!(s.waiting_for(21));
                assert!(!s.ready_to_fence());
            }
            s.update(None, None, valid, Instant::now());
            assert!(!s.defer(Instant::now(), device));
            assert!(!s.begin_probe());
            s.checked(Evidence::Limited);
            assert!(!s.ready_to_fence());
            s.begin_probe();
            s.expedite();
            s.checked(Evidence::Full);
            assert!(!s.ready_to_fence());
            s.begin_probe();
            s.checked(Evidence::Full);
            assert!(s.ready_to_fence());
        }
    }

    #[test]
    fn changer_wait_only_spaces_real_opens_with_fresh_idle_and_fdb() {
        use crate::daemon::permission::DeviceActivityState;
        for role in [Role::Standby(42), Role::Serving(42)] {
            let s = Schedule::default();
            let validity = Duration::from_secs(6);
            let activity = DeviceActivityState {
                node: 1,
                instance: 3,
                round: 42,
                sequence: 2,
                busy: false,
            };
            let update = |a: &DeviceActivityState| {
                s.update_scoped(Some(role), Some(a.busy), validity, Instant::now(), Some(a))
            };
            update(&activity);
            assert!(!s.defer_drive_wait(Instant::now(), |_| panic!("startup")));
            s.begin_probe();
            assert!(s.checked(Evidence::Full));
            let at = s.0.lock().unwrap().last_check.unwrap().0;
            let poll = Duration::from_millis(250);
            assert!(s.defer_drive_wait(at + poll, |owner| {
                assert_eq!(owner.node, 1);
                assert_eq!(owner.round, 42);
                true
            }));
            assert!(s.defer_drive_wait(at + 2 * poll, |_| panic!("no repeat FDB within a check")));
            assert_eq!(
                s.sleep_budget(at + 3 * poll, poll, DeviceKind::Changer),
                poll
            );
            assert!(!s.defer_drive_wait(at + SLOW, |_| panic!("deadline")));
            assert_eq!(s.ready_to_fence(), matches!(role, Role::Serving(_)));
            update(&DeviceActivityState {
                sequence: 4,
                ..activity
            });
            assert!(!s.defer_drive_wait(at + 3 * poll, |_| panic!("another idle interval")));
            s.begin_probe();
            assert!(s.checked(Evidence::Full));
            assert!(s.ready_to_fence());
        }
    }

    #[test]
    fn changer_wait_cannot_outlive_a_fault_or_an_interrupted_lookup() {
        use crate::daemon::permission::DeviceActivityState;
        let activity = DeviceActivityState {
            node: 1,
            instance: 3,
            round: 42,
            sequence: 2,
            busy: false,
        };
        for reason in 0..5 {
            let s = Schedule::default();
            let role = Some(Role::Standby(42));
            let set_idle = |a: &DeviceActivityState| {
                s.update_scoped(
                    role,
                    Some(false),
                    Duration::from_secs(6),
                    Instant::now(),
                    Some(a),
                )
            };
            set_idle(&activity);
            s.begin_probe();
            assert!(s.checked(Evidence::Full));
            assert!(!s.defer_drive_wait(Instant::now(), |_| {
                match reason {
                    0 => return false,
                    1 => s.expedite(),
                    2 => s.assignment_changed(),
                    3 => set_idle(&DeviceActivityState {
                        sequence: 4,
                        ..activity
                    }),
                    _ => s.update(role, None, Duration::from_secs(6), Instant::now()),
                }
                true
            }));
            assert!(!s.defer_drive_wait(Instant::now(), |_| panic!("retry during stale interval")));
            assert!(s.ready_to_fence());
        }
    }

    #[test]
    fn owner_activity_cannot_extend_the_independent_check_deadline() {
        for (device, seconds) in [(DeviceKind::Changer, 2), (DeviceKind::Drive, 3)] {
            let s = Schedule::default();
            let role = Some(Role::Serving(7));
            let valid = Duration::from_secs(6);
            s.update(role, Some(true), valid, Instant::now());
            s.begin_probe();
            s.checked(Evidence::Full);
            let at = s.0.lock().unwrap().last_check.unwrap().0;
            assert!(s.defer(at + SLOW, device));
            let due = at + Duration::from_secs(seconds);
            assert_eq!(s.sleep_budget(due - FAST, SLOW, device), FAST);
            s.update(role, Some(true), valid, due);
            assert!(!s.defer(due, device));
            s.update(role, Some(false), valid, at);
            assert!(!s.defer(at, device));
            assert!(s.sleep_budget(due, SLOW, device).is_zero());
            s.update(role, Some(true), valid, at);
            s.expedite();
            assert!(!s.defer(at, device));
        }
    }

    #[test]
    fn a_paused_standby_rechecks_on_idle_fault_and_stale_state() {
        for cause in 0..4 {
            let s = Schedule::default();
            let v = Duration::from_secs(6);
            let r = Some(Role::Standby(9));
            let now = Instant::now();
            s.update(r, Some(true), v, now);
            s.begin_probe();
            s.checked(Evidence::Full);
            assert!(s.defer(now, DeviceKind::Drive));
            match cause {
                0 => s.update(r, Some(false), v, now),
                1 => s.expedite(),
                2 => s.update(r, Some(true), v, now - v),
                _ => s.update(Some(Role::Standby(10)), Some(true), v, now),
            }
            assert!(!s.defer(now, DeviceKind::Drive));
            assert_eq!(s.interval(now), FAST);
            assert_eq!(
                s.check(
                    true,
                    || Ok(()),
                    |reduced| {
                        assert!(!reduced);
                        Ok(DriveProbeKind::Full)
                    }
                ),
                Some(true)
            );
            assert!(s.ready_to_fence());
        }
    }

    #[test]
    fn reduced_checks_require_current_busy_role_without_pending_fault() {
        for role in [Role::Serving(5), Role::Standby(5)] {
            let schedule = Schedule::default();
            let validity = Duration::from_secs(6);
            schedule.update(Some(role), Some(true), validity, Instant::now());
            assert!(!schedule.begin_probe());
            assert!(schedule.begin_probe());
            schedule.expedite();
            assert!(!schedule.begin_probe());
            schedule.update(Some(role), Some(true), validity, Instant::now() - validity);
            assert!(!schedule.begin_probe());
            for hint in [Some(false), None] {
                schedule.update(Some(role), hint, validity, Instant::now());
                assert!(!schedule.begin_probe());
            }
            schedule.update(Some(Role::Serving(6)), Some(true), validity, Instant::now());
            assert!(!schedule.begin_probe());
        }
    }

    #[test]
    fn fault_during_fdb_or_probe_cannot_validate_a_reduced_round() {
        let s = Schedule::default();
        s.update(
            Some(Role::Serving(1)),
            Some(true),
            Duration::from_secs(6),
            Instant::now(),
        );
        s.begin_probe();
        assert_eq!(
            s.check(
                true,
                || {
                    s.expedite();
                    Ok(())
                },
                |reduced| {
                    assert!(!reduced);
                    Ok(DriveProbeKind::Full)
                }
            ),
            None
        );
        // Complete a clean independent round before the next race.
        assert_eq!(
            s.check(true, || Ok(()), |_| Ok(DriveProbeKind::Full)),
            Some(true)
        );
        assert_eq!(
            s.check(
                true,
                || Ok(()),
                |reduced| {
                    assert!(reduced);
                    s.expedite();
                    Ok(DriveProbeKind::BoundVpd)
                }
            ),
            None
        );
        assert_eq!(
            s.check(
                true,
                || Err(TapeError::NotReady("isolated".into())),
                |_| panic!()
            ),
            Some(false)
        );
    }

    #[test]
    fn full_fallback_still_counts_when_activity_ends_during_open() {
        let s = Schedule::default();
        let update = |busy| {
            s.update(
                Some(Role::Standby(3)),
                Some(busy),
                Duration::from_secs(6),
                Instant::now(),
            )
        };
        update(true);
        s.begin_probe();
        let ok = s.check(
            true,
            || Ok(()),
            |allowed| {
                assert!(allowed);
                update(false);
                Ok(DriveProbeKind::Full)
            },
        );
        assert_eq!(ok, Some(true));
    }

    #[test]
    fn paused_standby_does_not_advertise_an_open_interrupted_by_a_fault() {
        let schedule = Schedule::default();
        let validity = Duration::from_secs(6);
        schedule.update(Some(Role::Standby(7)), Some(true), validity, Instant::now());
        schedule.begin_probe();
        schedule.checked(Evidence::Full);
        assert!(schedule.defer(Instant::now(), DeviceKind::Drive));
        schedule.update(None, None, validity, Instant::now());

        let (events, received) = mpsc::channel();
        let stop = AtomicBool::new(false);
        schedule.run(
            &stop,
            || Ok(()),
            |reduced| {
                assert!(!reduced);
                schedule.expedite();
                stop.store(true, Ordering::Release);
                Ok(DriveProbeKind::Full)
            },
            &events,
        );
        assert!(!schedule.ready_to_fence());
        assert!(
            received.try_recv().is_err(),
            "interrupted check renewed candidacy"
        );

        stop.store(false, Ordering::Release);
        schedule.run(
            &stop,
            || Ok(()),
            |reduced| {
                assert!(!reduced);
                stop.store(true, Ordering::Release);
                Ok(DriveProbeKind::Full)
            },
            &events,
        );
        assert!(schedule.ready_to_fence());
        assert!(matches!(
            received.try_recv(),
            Ok(NodeInput::Exec(ExecEvent::Capability {
                eligible: true,
                drives: 1
            }))
        ));
    }

    #[test]
    fn partial_fixed_responses_expedite_without_penalizing_variable_attributes() {
        use crate::scsi::cdb;
        let schedule = Schedule::default();
        let now = Instant::now();
        schedule.update(
            Some(Role::Serving(2)),
            Some(true),
            Duration::from_secs(6),
            now,
        );
        schedule.begin_probe();
        schedule.completion(2, &[cdb::opcode::READ_ATTRIBUTE], 512, &reply(20));
        assert_eq!(schedule.interval(now), SLOW);
        for cdb in [
            cdb::write_attribute(true, 0, 20).to_vec(),
            cdb::read_position().to_vec(),
        ] {
            schedule.begin_probe();
            schedule.completion(2, &cdb, 20, &reply(19));
            assert_eq!(schedule.interval(now), FAST);
        }
    }

    #[test]
    fn actual_probe_failure_is_reported_even_with_recent_successful_io() {
        let schedule = Schedule::default();
        let now = Instant::now();
        schedule.update(Some(Role::Serving(1)), None, Duration::from_secs(6), now);
        schedule.completion(1, &[WRITE_6], 512, &reply(512));
        let (events, received) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        schedule.run(
            &stop,
            || Ok(()),
            move |_| {
                done.store(true, Ordering::Release);
                Err(TapeError::NotReady("模拟驱动器离线".into()))
            },
            &events,
        );
        assert!(matches!(
            received.try_recv(),
            Ok(NodeInput::Exec(ExecEvent::Capability {
                eligible: false,
                drives: 0
            }))
        ));
        assert!(received.try_recv().is_err());
    }
}
