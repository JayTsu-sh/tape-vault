use super::*;
use crate::daemon::{
    changer, drive,
    executor::{ExecEvent, ExecRequest},
    file_service::FileService,
    multilib::LibraryRuntime,
    net::NodeInput,
    permission::{Permission, Phase},
};
use crate::managed_catalog::ManagedCatalog;
use crate::scsi::{
    cdb,
    device::ScsiResult,
    onboarding_test_fixture::{SimLibrary, SimTransport},
    reservation::ReservationKey,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc::{self, Receiver},
};
use std::time::{Duration, Instant};
use uuid::Uuid;

fn start_drive(runtime: &LibraryRuntime, received: &Receiver<NodeInput>, round: u64) {
    let permit = Arc::new(Permission::default());
    let grant =
        |phase| assert!(permit.renew(round, phase, Instant::now() + Duration::from_secs(120)));
    let next = || {
        let end = Instant::now() + Duration::from_secs(12);
        loop {
            let event = received
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap();
            if let NodeInput::Library { event, .. } = event
                && let NodeInput::Exec(event) = *event
                && !matches!(event, ExecEvent::Capability { .. })
            {
                break event;
            }
        }
    };
    runtime
        .exec
        .send(ExecRequest::AttachPermission {
            permission: permit.clone(),
        })
        .unwrap();
    grant(Phase::Fencing);
    runtime.exec.send(ExecRequest::Takeover { round }).unwrap();
    let event = next();
    assert!(matches!(event, ExecEvent::Fenced { .. }), "{event:?}");
    grant(Phase::Execution);
    runtime.exec.send(ExecRequest::Recover { round }).unwrap();
    let event = next();
    assert!(matches!(event, ExecEvent::Serving { .. }), "{event:?}");
    grant(Phase::Serving);
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟控制快照停止后的同节点接管"]
async fn snapshot_stop_preserves_same_node_quiescence_for_both_actors() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("SNAP-STOP-{ns}");
    let drive_serial = format!("SNAP-DRIVE-{ns}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, ns, &[&drive_serial])
        .await
        .unwrap();
    let lib = SimLibrary::with_serials(serial.clone(), vec![drive_serial.clone()], 2, 1);
    lib.enable_changer_pr();
    let control = DeviceCatalog {
        catalog,
        serial,
        route,
        storage: Default::default(),
    };
    let node = 2;
    let open_scope = |changer_scope| {
        let (events, receive) = mpsc::channel();
        let library = lib.clone();
        let runtime = if changer_scope {
            changer::spawn_changer_actor(
                control.clone(),
                vec![drive_serial.clone()],
                node,
                events,
                true,
                move || Ok(Box::new(library.changer_as(u32::from(node)))),
            )
            .unwrap()
        } else {
            drive::spawn_drive_actor(
                control.clone(),
                drive_serial.clone(),
                node,
                FileService::control_only(None),
                events,
                true,
                move || Ok(Box::new(library.drive_as(0, u32::from(node)))),
            )
            .unwrap()
            .0
        };
        (runtime, receive)
    };
    for changer_scope in [false, true] {
        let (original, receive) = open_scope(changer_scope);
        start_drive(&original, &receive, 700);
        let prior = DeviceClaim { node, round: 700 };
        if changer_scope {
            assert!(
                control
                    .catalog
                    .changer_reentry_blocked(&control.serial, route, prior)
                    .await
                    .unwrap()
            );
        }
        original
            .exec
            .send(ExecRequest::Stop {
                round: None,
                reason: "控制快照已更新".into(),
            })
            .unwrap();
        let (done, stopped) = mpsc::channel();
        original
            .exec
            .send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(3)).unwrap();

        if changer_scope {
            assert!(
                !control
                    .catalog
                    .changer_reentry_blocked(&control.serial, route, prior)
                    .await
                    .unwrap()
            );
        }
        let (successor, receive) = open_scope(changer_scope);
        start_drive(&successor, &receive, 701);
        let status = if changer_scope {
            reservation::read_handoff_status(&lib.changer_as(u32::from(node))).unwrap()
        } else {
            reservation::read_handoff_status(&lib.drive_as(0, u32::from(node))).unwrap()
        };
        let key = ReservationKey::new(node, 701).0;
        assert_eq!(status.keys, [key]);
        assert_eq!(
            status.holder,
            Some((key, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
        );
        let (done, stopped) = mpsc::channel();
        successor
            .exec
            .send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(3)).unwrap();
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟唯一可见驱动器恢复前的 PR IN 失败"]
async fn first_drive_recovery_retries_on_same_node_after_pr_in_failure() {
    drive_recovery_fault(false).await;
}

#[tokio::test]
#[ignore = "隔离 FDB 和模拟驱动器，恢复准入后失败"]
async fn admitted_drive_recovery_pr_error_blocks_current_claim() {
    drive_recovery_fault(true).await;
}

async fn drive_recovery_fault(after_admission: bool) {
    use crate::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome, LibraryOnboardPhase};
    struct PreRecoveryPrInFailure {
        inner: SimTransport,
        fail_next: Arc<AtomicUsize>,
    }

    impl ScsiTransport for PreRecoveryPrInFailure {
        // Fail only the requested PR IN. Keep the simulated initiator and port
        // visible so the next round can attribute the original registration.
        fn pr_initiator_port(&self) -> Option<u64> {
            self.inner.pr_initiator_port()
        }
        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            self.inner.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.inner.identity()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.inner.execute_no_data(cdb, timeout)
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            if cdb[0] == cdb::opcode::PERSISTENT_RESERVE_IN
                && self
                    .fail_next
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                        value.checked_sub(1)
                    })
                    == Ok(1)
            {
                return Err(TapeError::ScsiHost(3));
            }
            self.inner.execute_read(cdb, data, timeout)
        }

        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.inner.execute_write(cdb, data, timeout)
        }
    }

    use crate::daemon::{net::NodeInput, permission::Permission};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = Uuid::new_v4();
    let serial = format!("RECOVER-PR-{namespace}");
    let drive_serial = format!("DRV-{namespace}");
    let route = if after_admission {
        let LibraryOnboardOutcome::Admitted { library, route, .. } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.clone(),
                namespace,
                drive_serials: vec![drive_serial.clone()],
                name: None,
                changer_target_port: None,
                requested_changer_target_port: None,
                auto_resume: Some(false),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        catalog
            .confirm_onboard_raft_registration(&library.to_library_config())
            .await
            .unwrap();
        route
    } else {
        catalog
            .onboard_test_library_with_drives(&serial, namespace, &[&drive_serial])
            .await
            .unwrap()
    };
    let library = SimLibrary::with_serials(serial.clone(), vec![drive_serial.clone()], 2, 1);
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let (events, received) = mpsc::channel();
    let failure = Arc::new(AtomicUsize::new(0));
    let node = 2;
    let (actor, _) = drive::spawn_drive_actor(
        control,
        drive_serial,
        node,
        FileService::control_only(None),
        events,
        true,
        {
            let library = library.clone();
            let failure = failure.clone();
            move || {
                Ok(Box::new(PreRecoveryPrInFailure {
                    inner: library.drive_as(0, u32::from(node)),
                    fail_next: failure.clone(),
                }))
            }
        },
    )
    .unwrap();

    let permit = Arc::new(Permission::default());
    actor
        .exec
        .send(ExecRequest::AttachPermission {
            permission: permit.clone(),
        })
        .unwrap();
    let next = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = received
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if let NodeInput::Library { event, .. } = event
                && let NodeInput::Exec(event) = *event
                && !matches!(event, ExecEvent::Capability { .. })
            {
                break event;
            }
        }
    };
    for round in [700, 701] {
        let grant = |phase| {
            assert!(permit.renew(round, phase, Instant::now() + Duration::from_secs(10)));
        };
        grant(Phase::Fencing);
        actor.exec.send(ExecRequest::Takeover { round }).unwrap();
        let event = next();
        assert!(
            matches!(event, ExecEvent::Fenced { round: r } if r == round),
            "{event:?}"
        );

        grant(Phase::Execution);
        failure.store(
            if round != 700 {
                0
            } else if after_admission {
                2
            } else {
                1
            },
            Ordering::Release,
        );
        actor.exec.send(ExecRequest::Recover { round }).unwrap();
        let event = next();
        if round == 700 {
            assert!(
                matches!(event, ExecEvent::Lost { round: 700, .. }),
                "{event:?}"
            );
            assert_eq!(failure.load(Ordering::Acquire), 0);
            if after_admission {
                let record = catalog
                    .get_library_onboard_by_serial(&serial)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(record.namespace, namespace);
                assert_eq!(record.phase, LibraryOnboardPhase::Blocked, "{record:?}");
                assert!(record.reason.unwrap().starts_with("drive_recover_failed"));
                break;
            }
        } else {
            assert!(
                matches!(event, ExecEvent::Serving { round: 701, .. }),
                "{event:?}"
            );
        }
    }

    let status = reservation::read_handoff_status(&library.drive_as(0, u32::from(node))).unwrap();
    let key = ReservationKey::new(node, if after_admission { 700 } else { 701 }).0;
    assert_eq!(status.keys, [key]);
    assert_eq!(
        status.holder,
        Some((key, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
    );
    let (done, stopped) = mpsc::channel();
    actor
        .exec
        .send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(3)).unwrap();
}
