use super::*;
use crate::scsi::cdb::opcode;
use crate::scsi::onboarding_test_fixture::{SimLibrary, SimTransport};

// Acknowledge the exact busy updates as the coordinator would. Production
// keeps the activity guard live across the port timeout and MOVE reply.
pub(in crate::daemon::changer) fn track_activity(permit: &Arc<Permission>) {
    let (tx, rx) = mpsc::channel();
    permit.enable_activity(1, 11);
    permit.set_activity_waker(tx);
    let weak = Arc::downgrade(permit);
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            let Some(permit) = weak.upgrade() else { break };
            while let Some(update) = permit.next_activity() {
                permit.observe_activity(Some(&crate::daemon::permission::DeviceActivityState {
                    node: 1,
                    instance: 11,
                    round: update.round,
                    sequence: update.sequence,
                    busy: update.busy,
                }));
            }
        }
    });
}

struct DuringMove {
    control: DeviceCatalog,
    io: SimTransport,
    permit: Arc<Permission>,
    state: Arc<Mutex<Recheck>>,
}

impl ScsiTransport for DuringMove {
    crate::scsi::transport::forward_fc_path!(io);
    fn identity(&self) -> &str {
        self.io.identity()
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        if cdb[0] == opcode::MOVE_MEDIUM {
            assert!(self.permit.device_busy(1));
            let standby = Permission::default();
            let set_owner = |round, until| {
                *standby.busy_changer_peer.lock().unwrap() = Some((
                    DeviceActivityState {
                        node: 1,
                        instance: 11,
                        round,
                        sequence: 2,
                        busy: true,
                    },
                    until,
                ));
            };
            let fresh = Instant::now() + Duration::from_secs(5);
            set_owner(1, fresh);
            let open = |probe: &PortProbe| -> Result<Box<dyn ScsiTransport + Send>> {
                probe.matches_port(
                    &tests::TestPath {
                        issue: None,
                        fail: (0x88, 3),
                    },
                    "0x5000e1117018605c",
                )?;
                unreachable!()
            };
            let mut check = Recheck::default();
            let event = check.observe(&open, Some(&standby), 2, &self.control);
            assert!(matches!(event, ExecEvent::ChangerPeerDeferred { .. }));
            set_owner(2, fresh);
            assert_eq!(
                check.observe(&open, Some(&standby), 2, &self.control),
                ExecEvent::Capability {
                    drives: 0,
                    eligible: false
                }
            );
            set_owner(1, Instant::now());
            assert_eq!(
                check.observe(&open, Some(&standby), 2, &self.control),
                ExecEvent::Capability {
                    drives: 0,
                    eligible: false
                }
            );
            set_owner(1, fresh);
            check.window.as_mut().unwrap().2 = Instant::now();
            assert_eq!(
                check.observe(&open, Some(&standby), 2, &self.control),
                ExecEvent::Capability {
                    drives: 0,
                    eligible: false
                }
            );
            // A port query that escaped the scheduling window still revokes.
            let observation = self.state.lock().unwrap().sample(
                &|probe| {
                    probe.nexus(&tests::TestPath {
                        issue: None,
                        fail: (0x88, 3),
                    })?;
                    unreachable!()
                },
                Some(&self.permit),
                1,
                "sim",
                |_| unreachable!(),
            );
            assert_eq!(
                observation,
                ExecEvent::Capability {
                    drives: 0,
                    eligible: false
                }
            );
            assert!(!self.permit.allows(1, Phase::Serving));
        }
        self.io.execute_no_data(cdb, timeout)
    }
    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.io.execute_read(cdb, data, timeout)
    }
    fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.io.execute_write(cdb, data, timeout)
    }
}

pub(in crate::daemon::changer) async fn recheck_recall(
    worker: &Worker,
    mut original: Active,
    permit: Arc<Permission>,
    devices: SimLibrary,
) {
    let control = &worker.control;
    let prior = original.claim;
    let state = Arc::new(Mutex::new(Recheck::default()));
    original.device = original.device.for_same_device(Box::new(DuringMove {
        control: control.clone(),
        io: devices.changer_as(1),
        permit: permit.clone(),
        state: state.clone(),
    }));
    let path = original.device.fence_nexus.unwrap();
    let error = worker.tick(&mut original, &permit).await.unwrap_err();
    assert!(
        !permit.device_busy(1),
        "MOVE returned with a stale activity count"
    );
    assert!(reservation::ownership_lost(&error), "{error}");
    assert_eq!(devices.move_commands(), 1);
    assert!(!permit.verify_move_stop(1, Some(path)));
    drop(original);
    assert!(!permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(6)));

    let mut probe = Arc::into_inner(state).unwrap().into_inner().unwrap();
    let open = {
        let devices = devices.clone();
        move |probe: &PortProbe| -> Result<Box<dyn ScsiTransport + Send>> {
            let io = devices.changer_as(1);
            probe.nexus(&io)?;
            Ok(Box::new(io))
        }
    };
    for first in [true, false] {
        assert_eq!(
            probe.observe(&open, Some(&permit), 1, control),
            ExecEvent::Capability {
                drives: 1,
                eligible: true
            }
        );
        assert_eq!(probe.confirm_now, first);
    }
    let (_, _, nexus, intent) = permit.stopped_move().unwrap();
    assert_eq!(nexus, path);
    let serial = &control.serial;
    let route = control.route;
    let catalog = &control.catalog;
    let moving = catalog
        .pending_drive_recall(serial, route)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moving.id, intent.operation);
    let observed = reservation::read_handoff_status(&devices.changer_as(1)).unwrap();
    let claim = DeviceClaim { node: 1, round: 2 };
    for invalid in [
        ChangerMoveIntent {
            operation: uuid::Uuid::new_v4(),
            ..intent
        },
        ChangerMoveIntent {
            source: intent.destination,
            ..intent
        },
        ChangerMoveIntent {
            destination: intent.source,
            ..intent
        },
        ChangerMoveIntent {
            command: Some(uuid::Uuid::new_v4()),
            ..intent
        },
    ] {
        assert!(
            catalog
                .changer_reentry_after_move(serial, route, prior, Some(invalid))
                .await
                .is_err()
        );
        assert!(
            catalog
                .begin_changer_fence(
                    serial,
                    route,
                    claim,
                    &observed,
                    Some(path),
                    Some((prior, invalid))
                )
                .await
                .is_err()
        );
        assert!(
            catalog
                .changer_reentry_blocked(serial, route, prior)
                .await
                .unwrap()
        );
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    assert!(permit.renew(2, Phase::Fencing, deadline));
    let reopen = move || open(&PortProbe::default());
    // The baseline visible PR and an old successful probe are insufficient
    // if the new fencing open resolves to a different FC initiator.
    let wrong = devices.clone();
    let alternate = move || Ok(Box::new(wrong.changer_as(2)) as Box<dyn ScsiTransport + Send>);
    assert!(worker.fence(2, &permit, &alternate).await.is_err());
    assert!(
        catalog
            .changer_reentry_blocked(serial, route, prior)
            .await
            .unwrap()
    );
    assert_eq!(
        reservation::read_handoff_status(&devices.changer_as(1)).unwrap(),
        observed
    );
    let mut next = worker.fence(2, &permit, &reopen).await.unwrap();
    assert_eq!(next.claim, claim);
    assert!(permit.renew(2, Phase::Execution, deadline));
    worker.recover(&mut next, &permit).await.unwrap();
    assert!(permit.renew(2, Phase::Serving, deadline));
    worker.tick(&mut next, &permit).await.unwrap();
    assert_eq!(devices.move_commands(), 1);
    let settled = catalog
        .pending_drive_recall(serial, route)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.id, intent.operation);
    assert!(matches!(settled.phase, RecallPhase::Moved { changer, .. } if changer == prior));
    let status = reservation::read_handoff_status(&devices.changer_as(1)).unwrap();
    assert_eq!(status.keys, [claim.reservation().0]);
    assert_eq!(
        status.holder,
        Some((claim.reservation().0, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
    );
}
