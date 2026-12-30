//! Local evidence of a stopped changer worker, never an I/O permit.
//! Only the exact, already dispatched MOVE may finish. The new owner
//! still has to prove the old registration under a new fencing permit.
use super::*;
use crate::managed_catalog::ChangerMoveIntent;
use crate::scsi::reservation::FcPrNexus;
use std::sync::Weak;

#[derive(Debug)]
pub(super) struct Stop {
    round: u64,
    deadline: Instant,
    inquiry_started: Instant,
    completion: Option<(Weak<AtomicBool>, FcPrNexus, ChangerMoveIntent)>,
    verified: bool,
}

impl Permission {
    /// Atomically revoke while the same MOVE is the sole command. A
    /// timeout delivered after the command or a lease loss cannot qualify.
    pub(in crate::daemon) fn interrupt_move(
        &self,
        round: u64,
        deadline: Instant,
        started: Instant,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let Some(g) = state
            .as_mut()
            .filter(|g| g.round == round && g.sole_move(now) == Some(deadline))
        else {
            return;
        };
        g.closed = true;
        *self.move_stop.lock().unwrap_or_else(|e| e.into_inner()) = Some(Stop {
            round,
            deadline,
            inquiry_started: started,
            completion: None,
            verified: false,
        });
        drop(state);
        self.activity.close(round);
    }

    pub(in crate::daemon) fn forget_move_stop(&self, round: u64) {
        let mut slot = self.move_stop.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|s| s.round == round) {
            *slot = None;
        }
    }

    /// The weak reference covers every alternate handle of the old
    /// transport. A dropped handle by itself is never proof of completion.
    pub(in crate::daemon) fn verify_move_stop(&self, round: u64, path: Option<FcPrNexus>) -> bool {
        if self.device_busy(round) {
            return false;
        }
        let mut slot = self.move_stop.lock().unwrap_or_else(|e| e.into_inner());
        let Some(stop) = slot.as_mut().filter(|s| s.round == round) else {
            return false;
        };
        let Some((handles, original, _)) = &stop.completion else {
            return false;
        };
        if path != Some(*original) {
            *slot = None;
            return false;
        }
        stop.verified = handles.upgrade().is_none();
        stop.verified
    }

    pub(in crate::daemon) fn stopped_move(
        &self,
    ) -> Option<(u64, Instant, FcPrNexus, ChangerMoveIntent)> {
        let slot = self.move_stop.lock().unwrap_or_else(|e| e.into_inner());
        let stop = slot.as_ref().filter(|s| s.verified)?;
        Some((
            stop.round,
            stop.inquiry_started,
            stop.completion.as_ref()?.1,
            stop.completion.as_ref()?.2,
        ))
    }
}

impl GuardedTransport {
    pub(super) fn matches_move(cdb: &[u8], intent: ChangerMoveIntent) -> bool {
        let [_, _, hi, lo, ..] = cdb else {
            return false;
        };
        let transport = u16::from_be_bytes([*hi, *lo]);
        cdb == crate::scsi::cdb::move_medium(transport, intent.source, intent.destination)
    }

    pub(in crate::daemon) fn with_move_intent(
        &self,
        intent: ChangerMoveIntent,
        issue: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.move_intent.set(Some(intent));
        let result = issue();
        self.move_intent.set(None);
        result
    }

    pub(super) fn complete_interrupted_move(
        &self,
        deadline: Instant,
        cdb: &[u8],
        result: &Result<ScsiResult>,
    ) {
        let Some(intent) = self.move_intent.take() else {
            return;
        };
        if !Self::matches_move(cdb, intent) {
            return;
        }
        let mut slot = self
            .permission
            .move_stop
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(stop) = slot
            .as_mut()
            .filter(|s| s.round == self.round && s.deadline == deadline)
        else {
            return;
        };
        let Some(path) = self.fence_nexus.filter(|p| p.valid()) else {
            return;
        };
        if Instant::now() < deadline
            && self.commands_confirmed()
            && Arc::strong_count(&self.command_unconfirmed) == 1
            && matches!(result,Ok(s) if s.status==0 && s.transferred==0 && s.sense.raw_bytes().is_empty())
        {
            stop.completion = Some((Arc::downgrade(&self.command_unconfirmed), path, intent));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::{cdb, onboarding_test_fixture::SimLibrary, sense::SenseInfo};

    #[test]
    fn no_stop_credit_without_exclusive_confirmed_move_on_the_original_path() {
        for fault in [
            "none",
            "lost",
            "other-command",
            "unknown",
            "sense",
            "status",
            "bytes",
            "wrong-address",
            "alternate",
            "old-error",
            "changed-port",
            "wrong-round",
            "late",
        ] {
            let permit = Arc::new(Permission::default());
            let now = Instant::now();
            assert!(permit.renew(5, Phase::Serving, now + Duration::from_secs(6)));
            let lib = SimLibrary::new(1, 2, 1);
            let mut io = GuardedTransport::new(Box::new(lib.changer_as(1)), permit.clone(), 5);
            let path = FcPrNexus::read(&lib.changer_as(1)).unwrap();
            io.fence_nexus = Some(path);
            let cdb = cdb::move_medium(0, 1004, 1);
            let pre = io
                .begin_command(&cdb, 300_000, None, None)
                .unwrap()
                .unwrap();
            let more = (fault == "other-command")
                .then(|| io.begin_command(&[0x12; 6], 10_000, None, None).unwrap());
            let alias =
                (fault == "alternate").then(|| io.for_same_device(Box::new(lib.changer_as(1))));
            if fault == "lost" {
                permit.close(5);
            }
            if fault == "old-error" {
                io.command_unconfirmed.store(true, Ordering::Release);
            }
            permit.interrupt_move(
                if fault == "wrong-round" { 4 } else { 5 },
                pre.deadline,
                now,
            );
            if fault == "late" {
                permit.forget_move_stop(5);
            }
            let reply = if fault == "unknown" {
                Err(TapeError::ScsiHost(3))
            } else {
                Ok(ScsiResult {
                    status: if fault == "status" { 2 } else { 0 },
                    transferred: usize::from(fault == "bytes"),
                    duration_ms: 0,
                    sense: SenseInfo::from_bytes(if fault == "sense" { &[0x70] } else { &[] }),
                })
            };
            io.move_intent.set(Some(ChangerMoveIntent {
                operation: uuid::Uuid::new_v4(),
                command: None,
                source: if fault == "wrong-address" { 1005 } else { 1004 },
                destination: 1,
            }));
            io.complete_interrupted_move(pre.deadline, &cdb, &reply);
            assert!(!permit.verify_move_stop(5, Some(path)));
            drop((pre, more, alias));
            drop(io);
            if fault == "changed-port" {
                assert!(!permit.verify_move_stop(
                    5,
                    Some(FcPrNexus {
                        relative_target: path.relative_target + 1,
                        ..path
                    })
                ));
            }
            assert_eq!(
                permit.verify_move_stop(5, Some(path)),
                fault == "none",
                "{fault}"
            );
            if fault == "none" {
                assert!(!permit.renew(5, Phase::Serving, now + Duration::from_secs(10)));
                assert!(permit.renew(6, Phase::Fencing, now + Duration::from_secs(10)));
                assert!(!permit.allows(6, Phase::Serving));
            }
        }
    }
}
