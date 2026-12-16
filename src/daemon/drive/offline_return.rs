use super::*;
use crate::managed_catalog::{
    ExportWork, ManagedCatalog, MovePhase, PrepareMoveBatch, QueuedMove, RejectedUnload,
    UnloadAdmission,
};
use crate::scsi::{
    cdb::opcode,
    sim::{SimCartridge, SimLibrary},
};
use uuid::Uuid;

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn offline_drive_rejection_survives_takeover() {
    run(Scenario::Takeover);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn prepared_drive_identity_refusal_survives_preflight_exit() {
    run(Scenario::Preflight);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn blacklisted_drive_return_never_takes_the_gate() {
    run(Scenario::Blacklisted);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn drive_home_changes_block_each_unload_admission() {
    run(Scenario::HomeChanges);
}

enum Scenario {
    HomeChanges,
    Blacklisted,
    Takeover,
    Preflight,
}

fn run(scenario: Scenario) {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(exercise(catalog, scenario));
}

async fn exercise(catalog: Arc<ManagedCatalog>, scenario: Scenario) {
    let sim = SimLibrary::new(1, 4, 1);
    sim.insert_cartridge(SimCartridge::blank("T001L8", 64 << 20), 0)
        .unwrap();
    sim.load_into_drive("T001L8", 0).unwrap();
    if matches!(scenario, Scenario::HomeChanges | Scenario::Blacklisted) {
        sim.set_drive_source_address(0, Some(crate::scsi::sim::STORAGE_START));
    }
    let mut drive = sim.drive_as(0, 1);
    crate::ltfs::mkltfs::mkltfs(&drive, &Default::default()).unwrap();
    let key = reservation::ReservationKey::new(1, 100);
    reservation::fence(&drive, key).unwrap();
    let mut volume = crate::ltfs::volume::LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let index = volume.verified_committed_index_construct().unwrap();
    drop(volume);
    let (serial, domain, route, claim) = catalog.offline_drive_fixture(index).await;
    let ns = route.route.namespace;
    let name = "SIMDRV0000";
    assert_eq!(key, claim.reservation());
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut device = sim.changer_as(1);
    device.share_command_log(log.clone());
    drive.share_command_log(log.clone());
    let sample = crate::daemon::executor::management::capture_changer(
        &device,
        &serial,
        &[name.into()],
        claim.node,
        claim.round,
    )
    .unwrap();
    catalog
        .publish_changer_inventory(
            &serial,
            route,
            claim,
            &sample.observation,
            sample.element_placements.as_ref().map(|p| &p.slots),
            Some((domain, true)),
        )
        .await
        .unwrap();
    let operator = Uuid::new_v4();
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let request = || PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: vec!["T001L8".into()],
        location: "homeslot".into(),
        library: Some(serial.clone()),
        pool: None,
    };
    let ordinary_rejection = async |expected: &str| {
        let a = catalog
            .tape_assignment(&serial, "T001L8")
            .await
            .unwrap()
            .unwrap();
        let input=crate::managed_catalog::ManagementRequest::parse(serde_json::json!({
            "version":1,"library":serial,"namespace":ns,"epoch":catalog.active_management_window(&serial,route).await.unwrap().accepting,
            "operation":Uuid::new_v4(),"change":{"kind":"media-move","barcode":"T001L8","destination":"homeslot",
            "volume":a.volume_id,"pool":a.pool_id,"revision":a.revision}
        })).unwrap();
        catalog
            .admit_changer_move(&serial, route, &input)
            .await
            .unwrap();
        let plan = sample.plan(&input, None, None, &[]).unwrap();
        let error = catalog
            .prepare_changer_move(&serial, route, claim, &input, &plan)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(
            catalog
                .pending_move_execution_fixture(ns, &serial)
                .await
                .is_null()
        );
        let failed = catalog
            .note_changer_move_failure(&serial, route, claim, &input, false, &error.to_string())
            .await
            .unwrap();
        assert_eq!(failed["status"], "failed", "{failed}");
    };
    if matches!(scenario, Scenario::Blacklisted) {
        for online in [false, true] {
            catalog.drive_policy_fixture(&serial, online, true).await;
            ordinary_rejection("黑名单").await;
            let input = request();
            let preview = catalog
                .preview_move_batch(&routes, operator, &input)
                .await
                .unwrap();
            let prepared = catalog
                .prepare_move_batch(&routes, operator, &input, &preview, &Default::default())
                .await
                .unwrap();
            let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
            let (batch, _) = catalog
                .submit_move_batch(&routes, operator, &input, &preview, &proofs)
                .await
                .unwrap();
            for row in [prepared, batch] {
                assert_eq!(row["items"][0]["state"], "rejected", "{row}");
                assert_eq!(row["items"][0]["reason"], "tape_blacklisted", "{row}");
            }
            assert!(
                catalog
                    .pending_move_execution_fixture(ns, &serial)
                    .await
                    .is_null()
            );
            assert!(!catalog.queued_drive_fixture(ns, &serial).await);
        }
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|op| matches!(*op, opcode::MOVE_MEDIUM | opcode::LOAD_UNLOAD))
        );
        catalog.drive_policy_fixture(&serial, false, false).await;
    }
    let prepare = async || {
        let request = request();
        let preview = catalog
            .preview_move_batch(&routes, operator, &request)
            .await
            .unwrap();
        let prepared = catalog
            .prepare_move_batch(&routes, operator, &request, &preview, &Default::default())
            .await
            .unwrap();
        assert_eq!(prepared["items"][0]["state"], "prepared", "{prepared}");
        let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
        let (batch, _) = catalog
            .submit_move_batch(&routes, operator, &request, &preview, &proofs)
            .await
            .unwrap();
        let id = Uuid::parse_str(
            batch["batch_id"]
                .as_str()
                .unwrap()
                .strip_prefix("batch-")
                .unwrap(),
        )
        .unwrap();
        let ExportWork::Waiting(queued) = catalog
            .shared_export_work(&serial, route, claim, domain)
            .await
            .unwrap()
        else {
            panic!("{batch}")
        };
        let QueuedMove::Drive { order, operation } = queued[0] else {
            panic!("{batch}")
        };
        assert!(
            catalog
                .try_queue_drive_return(route, &serial, claim, order, operation)
                .await
                .unwrap()
        );
        let job = catalog
            .next_changer_move(&serial, route, claim)
            .await
            .unwrap()
            .unwrap();
        let binding = job.drive_return.as_ref().unwrap();
        if matches!(scenario, Scenario::HomeChanges) {
            for reason in ["home_unverified", "home_conflict"] {
                catalog
                    .drive_home_fault_fixture(&serial, Some(reason))
                    .await;
                assert!(
                    catalog
                        .prepare_changer_move(&serial, route, claim, &job.request, binding.plan())
                        .await
                        .is_err(),
                    "{reason}"
                );
                assert!(
                    catalog
                        .pending_move_execution_fixture(ns, &serial)
                        .await
                        .is_null()
                );
            }
            catalog.drive_home_fault_fixture(&serial, None).await;
        }
        catalog
            .prepare_changer_move(&serial, route, claim, &job.request, binding.plan())
            .await
            .unwrap();
        (id, operation, job)
    };
    let receipt = async |id| {
        catalog
            .get_move_batch(domain, operator, id, None)
            .await
            .unwrap()
            .unwrap()["items"][0]
            .clone()
    };
    let spool = std::env::temp_dir().join(format!("offline-return-{domain}"));
    let worker = Worker {
        control: DeviceCatalog {
            catalog: catalog.clone(),
            serial: serial.clone(),
            route,
            storage: Default::default(),
        },
        drive: name.into(),
        node: 2,
        files: FileService::new(spool.clone()).unwrap(),
        events: mpsc::channel().0,
        writable: false,
        shared_ie: None,
    };
    let permit = Arc::new(Permission::default());
    let round = claim.round + 1;
    let grant =
        |phase| assert!(permit.renew(round, phase, Instant::now() + Duration::from_secs(30)));
    let takeover = async || {
        let active = worker
            .fence(
                round,
                {
                    grant(Phase::Fencing);
                    &permit
                },
                &{
                    let library = sim.clone();
                    let log = log.clone();
                    move || {
                        let mut d = library.drive_as(0, 2);
                        d.share_command_log(log.clone());
                        Ok(Box::new(d))
                    }
                },
            )
            .await
            .unwrap();
        grant(Phase::Execution);
        active
    };
    let start = async |operation, command, address, admission| {
        catalog
            .start_drive_unload(
                &serial,
                route,
                (name, claim),
                (operation, command),
                admission,
                device.drive_mount_generation(address),
            )
            .await
            .unwrap()
    };
    if matches!(scenario, Scenario::HomeChanges) {
        for reason in ["home_unverified", "home_conflict"] {
            catalog
                .drive_home_fault_fixture(&serial, Some(reason))
                .await;
            ordinary_rejection(if reason == "home_conflict" {
                "冲突"
            } else {
                "缺少"
            })
            .await;
            catalog.drive_home_fault_fixture(&serial, None).await;
            let (id, operation, job) = prepare().await;
            let command = Uuid::new_v4();
            let address = job.drive_return.as_ref().unwrap().address();
            assert!(!start(operation, command, address, UnloadAdmission::Nominate).await);
            catalog
                .drive_home_fault_fixture(&serial, Some(reason))
                .await;
            let stop = async || {
                catalog
                    .reject_obsolete_prepared_move(&serial, route, claim, &job.request)
                    .await
                    .unwrap()
            };
            assert!(stop().await);
            assert_eq!(receipt(id).await["reason"], "preflight_stopping");
            catalog.drive_home_fault_fixture(&serial, None).await;
            assert!(
                !start(
                    operation,
                    command,
                    address,
                    UnloadAdmission::AcknowledgePreflightExit
                )
                .await
            );
            assert!(stop().await);
            let item = receipt(id).await;
            assert_eq!(item["state"], "rejected", "{item}");
            assert_eq!(item["reason"], reason, "{item}");
            assert!(
                catalog
                    .pending_move_execution_fixture(ns, &serial)
                    .await
                    .is_null()
            );
        }
    }
    if matches!(scenario, Scenario::Preflight) {
        let mut revision = None;
        for (nominated, reason) in [
            (false, "identity_unverified"),
            (true, "identity_revision_changed"),
            (true, "identity_unverified"),
        ] {
            let (id, operation, job) = prepare().await;
            let binding = job.drive_return.as_ref().unwrap();
            let command = Uuid::new_v4();
            let attempt =
                async |admission| start(operation, command, binding.address(), admission).await;
            let review = async |action: &str, expected: Option<serde_json::Value>| {
                let input = serde_json::from_value(serde_json::json!({
                    "request_id":Uuid::new_v4(), "evidence_id":Uuid::new_v4(),
                    "barcode":"T001L8", "media_identity":binding.media_identity(),
                    "action":action, "expected_revision":expected
                }))
                .unwrap();
                catalog
                    .review_ie_history(&serial, route, domain, operator, &input)
                    .await
                    .unwrap()["revision"]
                    .clone()
            };
            if nominated {
                assert!(!attempt(UnloadAdmission::Nominate).await);
            }
            let disputed = review("dispute", revision.take()).await;
            if reason == "identity_revision_changed" {
                revision = Some(review("confirm", Some(disputed.clone())).await);
            }
            let stop = async || {
                catalog
                    .reject_obsolete_prepared_move(&serial, route, claim, &job.request)
                    .await
                    .unwrap()
            };
            assert!(stop().await);
            if revision.is_none() {
                // A later confirmation cannot rewrite the original refusal.
                revision = Some(review("confirm", Some(disputed)).await);
            }
            if nominated {
                let item = receipt(id).await;
                assert_eq!(item["reason"], "preflight_stopping", "{item}");
                if reason == "identity_unverified" {
                    // An offline reader still cannot serve, but the fenced
                    // successor has already acknowledged preflight exit.
                    let mut active = takeover().await;
                    assert!(matches!(
                        worker.recover(&mut active, &permit).await,
                        Err(TapeError::MediaUnavailable { .. })
                    ));
                } else {
                    assert!(!attempt(UnloadAdmission::AcknowledgePreflightExit).await);
                }
                assert!(stop().await);
            }
            let item = receipt(id).await;
            assert_eq!(item["state"], "rejected", "{item}");
            assert_eq!(item["reason"], reason, "{item}");
            assert!(
                catalog
                    .pending_move_execution_fixture(ns, &serial)
                    .await
                    .is_null()
            );
        }
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|op| matches!(*op, opcode::LOAD_UNLOAD | opcode::MOVE_MEDIUM))
        );
        std::fs::remove_dir_all(spool).unwrap();
        return;
    }
    let (id, operation, job) = prepare().await;
    let binding = job.drive_return.as_ref().unwrap();
    let command = Uuid::new_v4();
    let start = async |admission| start(operation, command, binding.address(), admission).await;
    let check = async |phase| {
        catalog
            .record_unload_check(
                &serial,
                route,
                claim,
                &job.request,
                Some((phase, command)),
                None,
            )
            .await
            .unwrap()
    };
    let block = async |phase, admission| {
        if matches!(scenario, Scenario::HomeChanges) {
            for reason in ["home_unverified", "home_conflict"] {
                if let Some(phase) = phase {
                    check(phase).await;
                }
                catalog
                    .drive_home_fault_fixture(&serial, Some(reason))
                    .await;
                assert!(!start(admission).await);
                let item = receipt(id).await;
                assert_eq!(item["reason"], reason, "{item}");
                assert_eq!(item["target"], binding.plan().destination.address);
                let held = async || {
                    catalog
                        .pending_drive_unload(&serial, route, name, claim)
                        .await
                        .unwrap()
                        .unwrap()
                        .waiting_for_home
                };
                if let Some(phase) = phase {
                    check(phase).await;
                    assert_eq!(receipt(id).await["reason"], reason);
                } else if matches!(admission, UnloadAdmission::RequestDispatch) {
                    assert!(held().await);
                }
                catalog.drive_home_fault_fixture(&serial, None).await;
                assert!(!held().await);
                // Restoring evidence cannot resurrect the old grant.
                if phase.is_some() {
                    assert!(!start(admission).await);
                }
            }
        }
    };
    block(None, UnloadAdmission::Nominate).await;
    assert!(!start(UnloadAdmission::Nominate).await);
    block(Some(MovePhase::Prepared), UnloadAdmission::Checked(None)).await;
    check(MovePhase::Prepared).await;
    assert!(start(UnloadAdmission::Checked(None)).await);
    block(None, UnloadAdmission::RequestDispatch).await;
    assert!(!start(UnloadAdmission::RequestDispatch).await);
    block(Some(MovePhase::Unloading), UnloadAdmission::Dispatch).await;
    check(MovePhase::Unloading).await;
    assert!(start(UnloadAdmission::Dispatch).await);
    sim.reject_unloads_then_reset(true);
    let error = TapeDrive::new(&drive).set_threaded_once(false).unwrap_err();
    let sense = crate::daemon::executor::operation_guard::current_device_rejection(&error).unwrap();
    catalog
        .rejected_drive_unload(
            &serial,
            route,
            (name, claim),
            (operation, command),
            RejectedUnload::DeviceResponse(sense),
        )
        .await
        .unwrap();
    assert!(reservation::ownership_lost(&no_medium(&drive).unwrap_err()));
    sim.reject_unloads_then_reset(false);
    let mut active = takeover().await;
    let recovered = worker.recover(&mut active, &permit).await.unwrap();
    active.owner = recovered.serving().0;
    grant(Phase::Serving);
    let label = read_label_only(&active.device).unwrap();
    assert!(matches!(
        worker
            .reader(&active, &permit)
            .verify_loaded_drive(
                active.owner.as_ref().unwrap(),
                "T001L8",
                &label,
                worker.files.spool_dir(),
                DriveMoveRecovery::Normal
            )
            .await,
        Err(TapeError::MediaUnavailable { .. })
    ));
    assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
    let item = receipt(id).await;
    assert_eq!(item["state"], "rejected", "{item}");
    assert_eq!(item["reason"], "device_rejected");
    assert_eq!(item["execution"]["unload"]["command"], command.to_string());
    assert!(
        catalog
            .pending_move_execution_fixture(ns, &serial)
            .await
            .is_null()
    );
    assert!(
        !catalog
            .tape_assignment(&serial, "T001L8")
            .await
            .unwrap()
            .unwrap()
            .online
    );
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|op| matches!(*op, opcode::LOAD_UNLOAD | opcode::MOVE_MEDIUM))
            .collect::<Vec<_>>(),
        [opcode::LOAD_UNLOAD]
    );
    std::fs::remove_dir_all(spool).unwrap();
}
