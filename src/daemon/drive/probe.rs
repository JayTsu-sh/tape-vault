//! Only delay the next independent open. No I/O result or scheduling hint
//! creates an ExecEvent::Capability, renews a lease or authorizes a CDB.
use super::*;
use crate::scsi::cdb::opcode::{READ_6, WRITE_6};
use crate::scsi::device::ScsiResult;

const FAST: Duration = Duration::from_millis(100);
const IDLE: Duration = Duration::from_millis(500);
const SLOW: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::daemon) enum Role {
    Standby(u64),
    Serving(u64),
}

#[derive(Default, Debug)]
pub(in crate::daemon) struct Schedule(Mutex<State>);

#[derive(Default, Debug)]
struct State {
    role: Option<Role>,
    busy: Option<bool>,
    last_tick: Option<Instant>,
    limit: Duration,
    last_data: Option<Instant>,
    urgent: bool,
}

impl Schedule {
    pub(in crate::daemon) fn update(
        &self,
        role: Option<Role>,
        busy: Option<bool>,
        validity: Duration,
        now: Instant,
    ) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.role != role {
            state.role = role;
            state.last_data = None;
            state.urgent = true;
        }
        // An activity change affects only the delay measured from the last
        // real probe. It cannot mark a probe successful or postpone the limit.
        state.busy = busy;
        state.limit = (validity / 4).clamp(FAST, SLOW);
        state.last_tick = Some(now);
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
        let good = result.as_ref().is_ok_and(|r| {
            r.status == 0 && r.sense.sense_key == 0 && (!data || r.transferred == bytes)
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

    fn interval(&self, now: Instant) -> Duration {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.urgent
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

    fn begin_probe(&self) {
        // Clear before open, so a racing error during the probe is retained.
        self.0.lock().unwrap_or_else(|e| e.into_inner()).urgent = false;
    }

    pub(super) fn run(
        &self,
        stop: &AtomicBool,
        open: &OpenDrive,
        events: &mpsc::Sender<NodeInput>,
    ) {
        let mut previous_ok = false;
        while !stop.load(Ordering::Acquire) {
            self.begin_probe();
            let eligible = open().is_ok();
            if events
                .send(NodeInput::Exec(ExecEvent::Capability {
                    drives: usize::from(eligible),
                    eligible,
                }))
                .is_err()
            {
                break;
            }
            let stable = eligible && previous_ok;
            previous_ok = eligible;
            let finished = Instant::now();
            while !stop.load(Ordering::Acquire) {
                let now = Instant::now();
                let interval = if stable { self.interval(now) } else { FAST };
                let remaining = interval.saturating_sub(now.duration_since(finished));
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
            &move || {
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
