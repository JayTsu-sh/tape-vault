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
fn reclaim_mount_requires_original_identity_until_sealed_source_leaves() {
    use crate::changer::commands::MediumChanger;
    let sim = SimLibrary::new(1, 1, 0);
    let drive = sim.drive(0);
    let changer = sim.changer();
    let address = MediumChanger::new(&changer)
        .load_address_map()
        .unwrap()
        .dt_start;
    let mut mount = RecallMount {
        address,
        identity: Some(Uuid::new_v4()),
        volume: Uuid::new_v4(),
    };
    let verify = |mount, returning| reclaim::verify_reclaim_mount(&drive, Some(mount), returning);
    assert!(verify(mount, false).is_err());
    verify(mount, true).unwrap();
    sim.insert_cartridge(SimCartridge::blank("T001L8", 64 << 20), 0)
        .unwrap();
    sim.load_into_drive("T001L8", 0).unwrap();
    mount.identity = Some(drive.element_media_identity(address).unwrap());
    verify(mount, false).unwrap();
    sim.hide_identity(Some((address, false)));
    for returning in [false, true] {
        assert!(verify(mount, returning).is_err());
    }
    sim.hide_identity(None);
    sim.change_cartridge_identity("T001L8", Uuid::new_v4());
    for returning in [false, true] {
        assert!(verify(mount, returning).is_err());
    }
}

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

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_unload_requires_current_cartridge_and_settles_after_policy_change() {
    run(Scenario::Recall);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_identity_survives_drive_takeover() {
    run(Scenario::RecallTakeover);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_label_mismatch_suspends_io_with_backoff() {
    run(Scenario::RecallLabel);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_cancel_preserves_identity_on_single_return() {
    run(Scenario::RecallCancel);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_cancel_preserves_identity_on_read() {
    run(Scenario::RecallRead);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_takeover_checks_identity_after_label() {
    run(Scenario::RecallLate);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_rejection_survives_reset_and_releases_policy() {
    run(Scenario::RecallReject);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_unknown_unload_is_not_rolled_back() {
    run(Scenario::RecallUnknown);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn recall_label_parse_error_preserves_diagnostics_and_pauses_io() {
    run(Scenario::RecallBadLabel);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn suspended_preflight_releases_gate_without_restoring_io() {
    run(Scenario::Stopped);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn suspended_rejection_settles_on_original_drive_without_replay() {
    run(Scenario::Refused);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn unpublished_pause_preserves_prior_volume_across_takeover() {
    run(Scenario::Unpublished);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn paused_reclaim_takeover_rechecks_original_before_draining() {
    run(Scenario::PausedReclaim);
}

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
fn write_batch_stops_on_recall_reservation_loss() {
    run(Scenario::WriteLost);
}

enum Scenario {
    WriteLost,
    PausedReclaim,
    Unpublished,
    Stopped,
    Refused,
    RecallBadLabel,
    RecallLabel,
    RecallCancel,
    RecallRead,
    RecallLate,
    RecallReject,
    RecallUnknown,

    RecallTakeover,
    Recall,
    HomeChanges,
    Blacklisted,
    Takeover,
    Preflight,
}

fn run(scenario: Scenario) {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    // Match the gateway and station harnesses. Unoptimized builds keep
    // the complete worker and FDB futures on the scenario thread.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(exercise(catalog, scenario));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn exercise(catalog: Arc<ManagedCatalog>, scenario: Scenario) {
    let sim = SimLibrary::new(1, 4, 1);
    sim.insert_cartridge(SimCartridge::blank("T001L8", 64 << 20), 0)
        .unwrap();
    sim.load_into_drive("T001L8", 0).unwrap();
    if matches!(
        scenario,
        Scenario::HomeChanges | Scenario::Blacklisted | Scenario::RecallCancel
    ) {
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
        if matches!(scenario, Scenario::HomeChanges) {
            let owner = catalog
                .active_drive_read_owner(&serial, route, name)
                .await
                .unwrap()
                .unwrap();
            let expected = catalog
                .current_recall_mount(&serial, route, &owner)
                .await
                .unwrap();
            catalog
                .set_drive_identity_wait(&serial, route, &owner, expected, true)
                .await
                .unwrap();
            assert!(
                !catalog
                    .try_queue_drive_return(route, &serial, claim, order, operation)
                    .await
                    .unwrap()
            );
            assert!(
                catalog
                    .pending_move_execution_fixture(ns, &serial)
                    .await
                    .is_null()
            );
            catalog
                .set_drive_identity_wait(&serial, route, &owner, expected, false)
                .await
                .unwrap();
        }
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
    let unknown = matches!(scenario, Scenario::RecallUnknown);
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
                        if unknown {
                            use crate::scsi::sim::{Fault, FaultAction};
                            d.inject(Fault {
                                opcode: opcode::LOAD_UNLOAD,
                                action: FaultAction::HostError(1),
                                after: 0,
                                remaining: 1,
                            });
                        }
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
    if matches!(
        scenario,
        Scenario::Recall
            | Scenario::RecallTakeover
            | Scenario::RecallBadLabel
            | Scenario::WriteLost
            | Scenario::PausedReclaim
            | Scenario::RecallLabel
            | Scenario::RecallCancel
            | Scenario::RecallRead
            | Scenario::RecallLate
            | Scenario::RecallReject
            | Scenario::RecallUnknown
    ) {
        use crate::changer::commands::MediumChanger;
        use crate::managed_catalog::{
            ManagementRequest, RecallCandidate, RecallCandidateKind, RecallPhase,
        };
        catalog.drive_policy_fixture(&serial, true, false).await;
        let mut active = takeover().await;
        active.owner = worker
            .recover(&mut active, &permit)
            .await
            .unwrap()
            .serving()
            .0;
        grant(Phase::Serving);
        let old = catalog
            .tape_assignment(&serial, "T001L8")
            .await
            .unwrap()
            .unwrap();
        let target = SimLibrary::new(1, 4, 1);
        target
            .insert_cartridge(SimCartridge::blank("T002L8", 64 << 20), 2)
            .unwrap();
        target.load_into_drive("T002L8", 0).unwrap();
        let volume = crate::ltfs::mkltfs::mkltfs(&target.drive(0), &Default::default()).unwrap();
        sim.insert_cartridge(target.cartridge("T002L8").unwrap(), 2)
            .unwrap();
        let recall = catalog
            .request_recall_fixture(&serial, route, old.pool_id, volume)
            .await;
        let mut robot = MediumChanger::new(&device);
        let map = robot.load_address_map().unwrap().clone();
        let id = device.element_media_identity(map.dt_start).unwrap();
        let (plan, _) = catalog
            .select_recall_plan(
                &serial,
                route,
                &recall,
                RecallCandidate {
                    map: &map,
                    drive: name,
                    density: 1,
                    source: map.storage_start + 2,
                    destination: map.dt_start,
                    loaded: Some(("T001L8", map.storage_start, Some(id))),
                    mounted: &["T001L8"],
                    other_drives: &[],
                    allow_writer: false,
                    kind: RecallCandidateKind::Load,
                },
            )
            .await
            .unwrap()
            .unwrap();
        let pending = async || {
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .unwrap()
        };
        let advance = async |next| {
            let current = pending().await;
            assert_eq!(current.id, recall.id);
            assert!(
                catalog
                    .advance_drive_recall(&serial, route, claim, &current, &next)
                    .await
                    .unwrap()
            );
        };
        advance(RecallPhase::Offered { plan: plan.clone() }).await;
        let offered = pending().await;
        log.lock().unwrap().clear();
        let policy=ManagementRequest::parse(serde_json::json!({"version":1,"namespace":ns,"library":serial,
            "epoch":catalog.active_management_window(&serial,route).await.unwrap().accepting,"operation":Uuid::new_v4(),
            "change":{"kind":"tape","pool":old.pool_id,"barcode":"T001L8","volume":old.volume_id,
                "revision":old.revision,"patch":{"blacklisted":true}}})).unwrap();
        let upload_request = || crate::managed_catalog::ActiveFileRequest {
            namespace: ns,
            parent: Uuid::new_v4(),
            parent_path: b"/".to_vec(),
            name: b"file".to_vec(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            library_serial: serial.clone(),
            pool_id: Some(old.pool_id),
            barcode: None,
            expected_size: 1,
            expected_digest: crate::managed_catalog::ContentDigest::Sha256([0; 32]),
        };
        if matches!(scenario, Scenario::WriteLost) {
            use crate::daemon::{
                drive_upload_spool::DriveSpool, executor::write_queue::QueuedWrite,
            };
            let mut replies = Vec::new();
            let mut writes = Vec::new();
            let mut staged = Vec::new();
            for _ in 0..2 {
                let request = upload_request();
                let body =
                    DriveSpool::create(worker.files.spool_dir(), request.operation_id).unwrap();
                let file = std::fs::File::create(body.body()).unwrap();
                let (reply, rx) = mpsc::channel();
                replies.push(rx);
                writes.push(QueuedWrite {
                    request,
                    file,
                    reply,
                });
                staged.push(body);
            }
            active.writer = Some(1);
            sim.reset_drive(0);
            let stop = Box::pin(worker.write_loaded(&mut active, &permit, writes)).await;
            assert!(stop.is_some());
            for (body, rx) in staged.iter().zip(replies) {
                assert!(matches!(rx.try_recv(), Ok(Err(ReadError::Deferred))));
                assert_eq!(
                    std::fs::read(body.body().with_file_name("queued")).unwrap(),
                    old.volume_id.unwrap().as_bytes()
                );
            }
            assert_eq!(pending().await, offered);
            assert!(!log.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
            drop(staged);
            std::fs::remove_dir_all(spool).unwrap();
            return;
        }
        let replace = async || {
            let successor = Worker {
                node: 3,
                control: worker.control.clone(),
                drive: worker.drive.clone(),
                files: worker.files.clone(),
                events: worker.events.clone(),
                writable: false,
                shared_ie: None,
            };
            let next = round + 1;
            let lease = Arc::new(Permission::default());
            let grant =
                |phase| assert!(lease.renew(next, phase, Instant::now() + Duration::from_secs(30)));
            grant(Phase::Fencing);
            let replacement = successor
                .fence(next, &lease, &{
                    let sim = sim.clone();
                    move || Ok(Box::new(sim.drive_as(0, 3)))
                })
                .await
                .unwrap();
            grant(Phase::Execution);
            (successor, replacement, lease)
        };
        if matches!(
            scenario,
            Scenario::PausedReclaim | Scenario::RecallLabel | Scenario::RecallBadLabel
        ) {
            let prior_owner = active.owner.clone().unwrap();
            let original = sim.cartridge("T001L8").unwrap();
            let bad_label = matches!(scenario, Scenario::RecallBadLabel);
            sim.with_cartridge_mut("T001L8", |cart| {
                if bad_label {
                    cart.partitions[0].objects[crate::ltfs::volume::LABEL_BLOCK as usize] =
                        crate::scsi::sim::LogicalObject::Record(b"<truncated".to_vec());
                } else {
                    cart.partitions = target.cartridge("T002L8").unwrap().partitions
                }
            });
            let expected =
                bad_label.then(|| read_label_only(&active.device).unwrap_err().to_string());
            if bad_label {
                sim.miss_drive_identity_on(2);
            }
            let error = Box::pin(worker.recall(&mut active, &permit))
                .await
                .unwrap_err();
            if let Some(expected) = expected {
                assert_eq!(error.to_string(), expected);
            } else {
                assert!(error.to_string().contains("LTFS"), "{error}");
            }
            assert!(
                worker
                    .read_drive(Some(&mut active), round, old.volume_id.unwrap())
                    .await
                    .is_err()
            );
            assert!(
                catalog
                    .require_drive_read_owner(&serial, route, &prior_owner)
                    .await
                    .is_err()
            );
            assert_eq!(pending().await, offered);
            assert!(
                catalog
                    .active_drive_read_owner(&serial, route, name)
                    .await
                    .unwrap()
                    .is_none(),
                "suspended drive advertised a ready owner"
            );
            log.lock().unwrap().clear();
            for _ in 0..6 {
                let _ = Box::pin(worker.recall(&mut active, &permit)).await;
            }
            assert!(log.lock().unwrap().is_empty());
            sim.with_cartridge_mut("T001L8", |cart| *cart = original);
            catalog
                .cancel_unstarted_recall(&serial, route, recall.id)
                .await
                .unwrap();
            assert!(
                catalog
                    .drive_read_status(&serial, route, name)
                    .await
                    .unwrap()
                    .paused
            );
            let pool = catalog
                .active_pool_for_route(&serial, route, old.pool_id)
                .await
                .unwrap()
                .unwrap();
            let candidates = catalog
                .appendable_pool_volumes(&serial, route, &pool, None, None)
                .await
                .unwrap();
            assert!(
                !candidates
                    .items
                    .iter()
                    .any(|(id, _)| *id == prior_owner.volume)
            );
            assert_eq!(
                catalog.node_volume_fixture(ns, &serial, old.pool_id).await,
                [volume]
            );
            if matches!(scenario, Scenario::PausedReclaim) {
                catalog
                    .paused_reclaim_layout_fixture(ns, &serial, &prior_owner, volume, map.clone())
                    .await;
                assert_eq!(
                    catalog
                        .current_recall_mount(&serial, route, &prior_owner)
                        .await
                        .unwrap()
                        .unwrap()
                        .volume,
                    prior_owner.volume
                );
                let (successor, mut replacement, lease) = replace().await;
                sim.change_cartridge_identity("T001L8", Uuid::new_v4());
                assert!(
                    Box::pin(successor.recover(&mut replacement, &lease))
                        .await
                        .is_err()
                );
                assert!(
                    catalog
                        .drive_read_status(&serial, route, name)
                        .await
                        .unwrap()
                        .paused
                );
                sim.change_cartridge_identity("T001L8", id);
                assert!(matches!(
                    Box::pin(successor.recover(&mut replacement, &lease))
                        .await
                        .unwrap(),
                    DriveRecovery::Pending
                ));
                let status = catalog
                    .drive_read_status(&serial, route, name)
                    .await
                    .unwrap();
                assert!(!status.paused && status.owner.is_none() && status.idle.is_none());
                assert!(!log.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                std::fs::remove_dir_all(spool).unwrap();
                return;
            }
            // The worker may already have suspended locally while publication failed.
            let expected = catalog
                .current_recall_mount(&serial, route, &prior_owner)
                .await
                .unwrap();
            catalog
                .set_drive_identity_wait(&serial, route, &prior_owner, expected, false)
                .await
                .unwrap();
            assert_eq!(
                catalog.node_volume_fixture(ns, &serial, old.pool_id).await,
                [prior_owner.volume, volume]
            );
            let queued = crate::daemon::drive_upload_spool::DeferredUpload {
                request: upload_request(),
                volume,
                body: spool.join("deferred"),
            };
            assert!(matches!(
                Box::pin(worker.resume_deferred(&mut active, &permit, queued)).await,
                Err(ReadError::Deferred)
            ));
            assert!(
                catalog
                    .pending_drive_recall(&serial, route)
                    .await
                    .unwrap()
                    .is_none()
            );
            catalog
                .set_drive_identity_wait(&serial, route, &prior_owner, expected, true)
                .await
                .unwrap();
            if bad_label {
                // A maintenance rollback can commit the pause before the
                // serving worker has reconstructed its local wait state.
                active.suspended = None;
                assert!(
                    Box::pin(worker.import_media(&mut active, &permit))
                        .await
                        .unwrap()
                );
                assert!(active.suspended.is_some() && active.owner.is_none());
            }
            let deferred = crate::managed_catalog::RecallRequest {
                id: Uuid::new_v4(),
                pool: old.pool_id,
                volume,
                timeout: Duration::from_secs(30),
                yield_after: None,
                write: Some(crate::managed_catalog::WriteRecall {
                    resume: Some((name.into(), prior_owner.claim.node)),
                    avoid_node: None,
                    member: None,
                    upload: None,
                    node_epoch: None,
                    rotate_writer: false,
                }),
            };
            assert!(
                catalog
                    .request_drive_recall(&serial, route, &deferred, &[name])
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                catalog
                    .pending_drive_recall(&serial, route)
                    .await
                    .unwrap()
                    .is_none()
            );
            std::thread::sleep(Duration::from_millis(1600));
            Box::pin(worker.recall(&mut active, &permit)).await.unwrap();
            assert!(
                !catalog
                    .drive_read_status(&serial, route, name)
                    .await
                    .unwrap()
                    .paused
            );
            assert!(
                worker
                    .read_drive(Some(&mut active), round, old.volume_id.unwrap())
                    .await
                    .is_ok()
            );
            std::fs::remove_dir_all(spool).unwrap();
            return;
        }
        if matches!(scenario, Scenario::RecallRead | Scenario::RecallCancel) {
            catalog
                .cancel_unstarted_recall(&serial, route, recall.id)
                .await
                .unwrap();
            sim.change_cartridge_identity("T001L8", Uuid::new_v4());
            if matches!(scenario, Scenario::RecallCancel) {
                let input=ManagementRequest::parse(serde_json::json!({
                    "version":1,"library":serial,"namespace":ns,"epoch":catalog.active_management_window(&serial,route).await.unwrap().accepting,
                    "operation":Uuid::new_v4(),"change":{"kind":"media-move","barcode":"T001L8","destination":"homeslot",
                    "volume":old.volume_id,"pool":old.pool_id,"revision":old.revision}
                })).unwrap();
                catalog
                    .admit_changer_move(&serial, route, &input)
                    .await
                    .unwrap();
                let single = sample.plan(&input, None, None, &[]).unwrap();
                catalog
                    .prepare_changer_move(&serial, route, claim, &input, &single)
                    .await
                    .unwrap();
                let result = Box::pin(worker.unload_for_move(&mut active, &permit)).await;
                assert!(
                    !log.lock().unwrap().contains(&opcode::LOAD_UNLOAD),
                    "{result:?}"
                );
            }
            assert!(
                worker
                    .read_drive(Some(&mut active), round, old.volume_id.unwrap())
                    .await
                    .is_err()
            );
            sim.change_cartridge_identity("T001L8", id);
            std::thread::sleep(Duration::from_millis(1600));
            if matches!(scenario, Scenario::RecallCancel) {
                // Resume the suspended mount (2), then lose UUID only
                // after ordinary UNLOAD has committed its drain (4).
                sim.miss_drive_identity_on(6);
                assert!(Box::pin(worker.recall(&mut active, &permit)).await.is_err());
                assert!(active.move_command.is_some());
                assert!(!log.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                std::thread::sleep(Duration::from_millis(1600));
            }
            Box::pin(worker.recall(&mut active, &permit)).await.unwrap();
            assert_eq!(
                log.lock()
                    .unwrap()
                    .iter()
                    .filter(|&&op| op == opcode::LOAD_UNLOAD)
                    .count(),
                usize::from(matches!(scenario, Scenario::RecallCancel))
            );
            if matches!(scenario, Scenario::RecallCancel) {
                sim.enable_changer_pr();
                reservation::fence(&device, claim.reservation()).unwrap();
                crate::daemon::changer::check_single_return_identity(
                    &worker.control,
                    claim,
                    &sim,
                    id,
                )
                .await;
            }
            std::fs::remove_dir_all(spool).unwrap();
            return;
        }
        if matches!(scenario, Scenario::RecallLate) {
            let (successor, mut replacement, lease) = replace().await;
            sim.miss_drive_identity_on(3);
            assert!(
                Box::pin(successor.recover(&mut replacement, &lease))
                    .await
                    .is_err()
            );
            std::fs::remove_dir_all(spool).unwrap();
            return;
        }
        if matches!(scenario, Scenario::RecallReject | Scenario::RecallUnknown) {
            sim.reject_unloads_then_reset(true);
            let error = Box::pin(worker.recall(&mut active, &permit))
                .await
                .unwrap_err();
            let response =
                crate::daemon::executor::operation_guard::current_device_rejection(&error);
            let current = pending().await;
            let stored = serde_json::to_value(&current).unwrap();
            if matches!(scenario, Scenario::RecallUnknown) {
                assert!(response.is_none());
                assert!(stored["unload_rejection"].is_null());
                assert!(matches!(current.phase, RecallPhase::Unthreading { .. }));
                assert!(
                    catalog
                        .admit_drive_policy(&serial, route, &policy)
                        .await
                        .is_err()
                );
            } else {
                assert_eq!(
                    stored["unload_rejection"]["sense"],
                    serde_json::json!(response.unwrap())
                );
                assert_eq!(stored["unload_rejection"]["status"], 2);
                sim.reject_unloads_then_reset(false);
                sim.enable_changer_pr();
                reservation::fence(&device, claim.reservation()).unwrap();
                assert!(reservation::ownership_lost(
                    &no_medium(&active.device).unwrap_err()
                ));
                sim.insert_cartridge(SimCartridge::blank("T003L8", 1 << 20), 0)
                    .unwrap();
                assert!(
                    crate::daemon::changer::verify_rejected_inventory(
                        &worker.control,
                        claim,
                        &device,
                        &current
                    )
                    .await
                    .is_err()
                );
                assert_eq!(pending().await, current);
                sim.remove_test_storage(0, "T003L8");
                crate::daemon::changer::verify_rejected_inventory(
                    &worker.control,
                    claim,
                    &device,
                    &current,
                )
                .await
                .unwrap();
                let verify = async || {
                    let intent = pending().await;
                    crate::daemon::changer::verify_rejected_inventory(
                        &worker.control,
                        claim,
                        &device,
                        &intent,
                    )
                    .await
                };
                for fault in ["occupied", "source", "home_conflict", "home_unverified"] {
                    match fault {
                        "occupied" => sim
                            .insert_cartridge(SimCartridge::blank("T003L8", 1 << 20), 0)
                            .unwrap(),
                        "source" => sim.set_drive_source_address(0, Some(map.storage_start + 1)),
                        _ => catalog.drive_home_fault_fixture(&serial, Some(fault)).await,
                    }
                    assert!(verify().await.is_err(), "{fault}");
                    assert_eq!(pending().await, current, "stale proof after {fault}");
                    match fault {
                        "occupied" => {
                            sim.remove_test_storage(0, "T003L8");
                        }
                        "source" => sim.set_drive_source_address(0, Some(map.storage_start)),
                        _ => catalog.drive_home_fault_fixture(&serial, None).await,
                    }
                    verify().await.unwrap();
                }
                sim.insert_cartridge(SimCartridge::blank("T003L8", 1 << 20), 0)
                    .unwrap();
                let observed = reservation::read_status(&active.device).unwrap();
                let (successor, mut replacement, lease) = replace().await;
                assert_eq!(
                    catalog
                        .begin_drive_read_fence(&serial, route, name, replacement.claim, &observed)
                        .await
                        .unwrap(),
                    Some(active.claim)
                );
                assert!(
                    catalog
                        .confirm_drive_read_owner(
                            &serial,
                            route,
                            &DriveReadOwner {
                                claim: replacement.claim,
                                drive: name.into(),
                                volume: old.volume_id.unwrap()
                            },
                            (1, 0)
                        )
                        .await
                        .is_err()
                );
                assert!(
                    catalog
                        .active_drive_read_owner(&serial, route, name)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(verify().await.is_err());
                sim.remove_test_storage(0, "T003L8");
                sim.set_drive_source_address(0, Some(map.storage_start + 1));
                assert!(verify().await.is_err());
                sim.set_drive_source_address(0, Some(map.storage_start));
                verify().await.unwrap();
                let new_changer = DeviceClaim {
                    node: 3,
                    round: claim.round + 3,
                };
                catalog
                    .begin_recall_changer(
                        &serial,
                        route,
                        new_changer,
                        &reservation::read_status(&device).unwrap(),
                    )
                    .await
                    .unwrap();
                let (recovered, ()) = tokio::join!(
                    Box::pin(successor.recover(&mut replacement, &lease)),
                    async {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        assert!(
                            catalog
                                .active_drive_read_owner(&serial, route, name)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        catalog
                            .confirm_recall_changer(&serial, route, new_changer)
                            .await
                            .unwrap();
                        let new_device = sim.changer_as(3);
                        reservation::fence(&new_device, new_changer.reservation()).unwrap();
                        crate::daemon::changer::verify_rejected_inventory(
                            &worker.control,
                            new_changer,
                            &new_device,
                            &pending().await,
                        )
                        .await
                        .unwrap();
                    }
                );
                let recovered = recovered.unwrap();
                assert_eq!(
                    recovered.serving().0.unwrap().volume,
                    old.volume_id.unwrap()
                );
                assert!(
                    catalog
                        .pending_drive_recall(&serial, route)
                        .await
                        .unwrap()
                        .is_none()
                );
                let retry = crate::managed_catalog::RecallRequest {
                    id: recall.id,
                    volume,
                    pool: old.pool_id,
                    timeout: Duration::from_secs(30),
                    yield_after: None,
                    write: None,
                };
                assert!(
                    catalog
                        .request_drive_recall(&serial, route, &retry, &[name])
                        .await
                        .unwrap_err()
                        .recall_rejected()
                );
                assert_eq!(
                    catalog
                        .admit_drive_policy(&serial, route, &policy)
                        .await
                        .unwrap()["status"],
                    "succeeded"
                );
            }
            assert_eq!(
                log.lock()
                    .unwrap()
                    .iter()
                    .filter(|&&op| op == opcode::LOAD_UNLOAD)
                    .count(),
                1
            );
            std::fs::remove_dir_all(spool).unwrap();
            return;
        }
        for missing in [true, false] {
            sim.hide_identity(missing.then_some((map.dt_start, false)));
            if !missing {
                sim.change_cartridge_identity("T001L8", Uuid::new_v4());
            }
            let result = Box::pin(worker.recall(&mut active, &permit)).await;
            assert!(
                !log.lock().unwrap().contains(&opcode::LOAD_UNLOAD),
                "{missing} {result:?}"
            );
            assert_eq!(pending().await, offered);
            assert!(
                worker
                    .read_drive(Some(&mut active), round, old.volume_id.unwrap())
                    .await
                    .is_err()
            );
        }
        if matches!(scenario, Scenario::RecallTakeover) {
            let (successor, mut replacement, lease) = replace().await;
            assert!(matches!(pending().await.phase, RecallPhase::Waiting));
            catalog
                .cancel_unstarted_recall(&serial, route, recall.id)
                .await
                .unwrap();
            let blocked = crate::managed_catalog::RecallRequest {
                id: Uuid::new_v4(),
                pool: old.pool_id,
                volume: old.volume_id.unwrap(),
                timeout: Duration::from_secs(10),
                yield_after: None,
                write: None,
            };
            assert!(
                catalog
                    .request_drive_recall(&serial, route, &blocked, &["OTHER_DRIVE"])
                    .await
                    .unwrap()
                    .is_none()
            );
            let pool = catalog
                .active_pool_for_route(&serial, route, old.pool_id)
                .await
                .unwrap()
                .unwrap();
            assert!(
                !catalog
                    .appendable_pool_volumes(&serial, route, &pool, None, None)
                    .await
                    .unwrap()
                    .items
                    .iter()
                    .any(|(id, _)| *id == blocked.volume)
            );
            assert!(
                Box::pin(successor.recover(&mut replacement, &lease))
                    .await
                    .is_err()
            );
            sim.change_cartridge_identity("T001L8", id);
            let (owner, _) = Box::pin(successor.recover(&mut replacement, &lease))
                .await
                .unwrap()
                .serving();
            assert_eq!(owner.unwrap().volume, old.volume_id.unwrap());
            std::fs::remove_dir_all(spool).unwrap();
            return;
        }
        sim.change_cartridge_identity("T001L8", id);
        // Lose proof only after the durable drain, immediately before the CDB.
        // Two reads to restore the suspended mount, then three for the offer.
        std::thread::sleep(Duration::from_millis(1600));
        sim.miss_drive_identity_on(5);
        assert!(Box::pin(worker.recall(&mut active, &permit)).await.is_err());
        assert!(!log.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
        let before_retry = pending().await;
        assert_eq!(before_retry.phase, offered.phase);
        assert_ne!(before_retry, offered);
        let drive_claim = active.claim;
        let admit = async || {
            catalog
                .start_recall_unthreading(
                    &serial,
                    route,
                    drive_claim,
                    &before_retry,
                    &RecallPhase::Unthreading { plan: plan.clone() },
                    None,
                )
                .await
        };
        // Admission is blocked even if a caller skips the local pause.
        assert!(matches!(
            admit().await.unwrap_err().domain(),
            crate::managed_catalog::CatalogError::OwnerFenced
        ));
        assert_eq!(pending().await, before_retry);
        std::thread::sleep(Duration::from_millis(1600));
        Box::pin(worker.resume_mount(&mut active, &permit))
            .await
            .unwrap();
        let unsent = admit().await.unwrap().unwrap();
        active.unsent_recall = Some(unsent.clone());
        // Refuse the rollback transaction once while the reverse reservation
        // is missing. Only the original worker has proof of non-issue.
        catalog
            .drive_home_fault_fixture(&serial, Some("home_unverified"))
            .await;
        assert!(Box::pin(worker.recall(&mut active, &permit)).await.is_err());
        assert!(matches!(
            pending().await.phase,
            RecallPhase::Unthreading { .. }
        ));
        catalog.drive_home_fault_fixture(&serial, None).await;
        Box::pin(worker.recall(&mut active, &permit)).await.unwrap();
        assert!(!log.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
        let restored = pending().await;
        assert_ne!(
            restored, offered,
            "the unissued drain must rotate its admission token"
        );
        assert_eq!(restored.id, offered.id);
        assert_eq!(restored.phase, offered.phase);
        // A lost acknowledgement cannot revive or roll back a new admission.
        active.unsent_recall = Some(unsent);
        Box::pin(worker.recall(&mut active, &permit)).await.unwrap();
        assert_eq!(pending().await, restored);
        Box::pin(worker.recall(&mut active, &permit)).await.unwrap();
        assert!(matches!(
            pending().await.phase,
            RecallPhase::Unthreaded { .. }
        ));
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == opcode::LOAD_UNLOAD)
                .count(),
            1
        );
        assert!(matches!(
            catalog
                .admit_drive_policy(&serial, route, &policy)
                .await
                .unwrap_err()
                .domain(),
            crate::managed_catalog::CatalogError::PoolBusy
        ));
        advance(RecallPhase::Returning {
            plan: plan.clone(),
            changer: claim,
        })
        .await;
        robot
            .move_medium_once(plan.destination, map.storage_start)
            .unwrap();
        assert_eq!(device.element_media_identity(map.storage_start), Some(id));
        assert!(sim.loaded_barcode(0).is_none());
        let task = catalog
            .admit_drive_policy(&serial, route, &policy)
            .await
            .unwrap();
        assert_eq!(task["status"], "succeeded", "{task}");
        advance(RecallPhase::Accepted { plan: plan.clone() }).await;
        advance(RecallPhase::Moving {
            plan: plan.clone(),
            changer: claim,
        })
        .await;
        robot
            .move_medium_once(plan.source, plan.destination)
            .unwrap();
        assert_eq!(sim.loaded_barcode(0).as_deref(), Some("T002L8"));
        advance(RecallPhase::Moved {
            plan,
            changer: claim,
        })
        .await;
        let owner = DriveReadOwner {
            drive: name.into(),
            claim: active.claim,
            volume,
        };
        catalog
            .publish_recalled_drive(&serial, route, &owner)
            .await
            .unwrap();
        assert!(
            catalog
                .pending_drive_recall(&serial, route)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            catalog
                .tape_assignment(&serial, "T001L8")
                .await
                .unwrap()
                .unwrap()
                .blacklisted
        );
        std::fs::remove_dir_all(spool).unwrap();
        return;
    }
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
        for detected_by in ["renominate", "drive", "changer", "sweep"] {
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
                let check = async || {
                    catalog
                        .record_unload_check(
                            &serial,
                            route,
                            claim,
                            &job.request,
                            Some((MovePhase::Prepared, command)),
                            None,
                        )
                        .await
                        .unwrap()
                };
                if matches!(detected_by, "drive" | "renominate") {
                    assert!(check().await);
                }
                catalog
                    .drive_home_fault_fixture(&serial, Some(reason))
                    .await;
                let stop = async || {
                    catalog
                        .reject_obsolete_prepared_move(&serial, route, claim, &job.request)
                        .await
                        .unwrap()
                };
                match detected_by {
                    "renominate" => assert!(
                        !start(
                            operation,
                            Uuid::new_v4(),
                            address,
                            UnloadAdmission::Nominate
                        )
                        .await
                    ),
                    "drive" => assert!(
                        !start(operation, command, address, UnloadAdmission::Checked(None)).await
                    ),
                    "changer" => {
                        check().await;
                    }
                    _ => assert!(stop().await),
                }
                assert_eq!(
                    receipt(id).await["reason"],
                    "preflight_stopping",
                    "{detected_by}"
                );
                catalog.drive_home_fault_fixture(&serial, None).await;
                assert!(!check().await);
                assert!(!start(operation, command, address, UnloadAdmission::Checked(None)).await);
                assert!(stop().await);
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
    assert!(!start(UnloadAdmission::Nominate).await);
    check(MovePhase::Prepared).await;
    if matches!(
        scenario,
        Scenario::Stopped | Scenario::Unpublished | Scenario::Refused
    ) {
        let original = Arc::new(Permission::default());
        assert!(original.renew(
            claim.round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(30)
        ));
        let owner = DriveReadOwner {
            claim,
            drive: name.into(),
            volume: catalog
                .tape_assignment(&serial, "T001L8")
                .await
                .unwrap()
                .unwrap()
                .volume_id
                .unwrap(),
        };
        let mut active = Worker::fenced_drive(
            claim,
            None,
            GuardedTransport::new(Box::new(drive), original.clone(), claim.round),
        );
        active.owner = Some(owner.clone());
        active.move_command = Some((operation, command));
        let worker = Worker {
            shared_ie: Some(
                crate::daemon::http::shared_ie_gateway::SharedIeGatewayConfig::test_admin(
                    domain, operator,
                ),
            ),
            node: claim.node,
            ..worker
        };
        log.lock().unwrap().clear();
        if matches!(scenario, Scenario::Stopped | Scenario::Unpublished) {
            sim.with_cartridge_mut("T001L8", |cart| {
                cart.partitions[0].objects[crate::ltfs::volume::LABEL_BLOCK as usize] =
                    crate::scsi::sim::LogicalObject::Record(b"<truncated".to_vec());
            });
            assert!(
                Box::pin(worker.recall(&mut active, &original))
                    .await
                    .is_err()
            );
            assert!(active.owner.is_none());
            catalog
                .drive_home_fault_fixture(&serial, Some("home_conflict"))
                .await;
            let stop = async || {
                catalog
                    .reject_obsolete_prepared_move(&serial, route, claim, &job.request)
                    .await
                    .unwrap()
            };
            assert!(stop().await);
            assert_eq!(receipt(id).await["reason"], "preflight_stopping");
            let _ = Box::pin(worker.recall(&mut active, &original)).await;
            assert!(stop().await);
            assert_eq!(receipt(id).await["reason"], "home_conflict");
            assert!(active.owner.is_none());
            let published = !matches!(scenario, Scenario::Unpublished);
            if !published {
                catalog
                    .set_drive_identity_wait(&serial, route, &owner, None, false)
                    .await
                    .unwrap();
            }
            let next = DeviceClaim {
                node: 2,
                round: claim.round + 1,
            };
            catalog
                .begin_drive_read_fence(
                    &serial,
                    route,
                    name,
                    next,
                    &reservation::read_status(&active.device).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                catalog
                    .drive_read_status(&serial, route, name)
                    .await
                    .unwrap()
                    .paused,
                published
            );
            let fence = catalog
                .require_drive_read_fence(&serial, route, name, next)
                .await
                .unwrap();
            assert_eq!(fence.mount, None);
            assert_eq!(fence.prior_volume, Some(owner.volume));
            assert_eq!(fence.paused, published);
            assert!(!fence.reclaim);
            assert!(
                catalog
                    .confirm_idle_read_drive(&serial, route, name, next, (1, 0))
                    .await
                    .is_err()
            );
            let second = Uuid::new_v4();
            let pool = catalog
                .tape_assignment(&serial, "T001L8")
                .await
                .unwrap()
                .unwrap()
                .pool_id;
            catalog
                .install_recall_target_fixture(&serial, ns, pool, second)
                .await;
            let wrong = DriveReadOwner {
                drive: name.into(),
                claim: next,
                volume: second,
            };
            assert!(matches!(
                catalog
                    .confirm_drive_read_owner(&serial, route, &wrong, (1, 0))
                    .await
                    .unwrap_err()
                    .domain(),
                crate::managed_catalog::CatalogError::OwnerFenced
            ));
            let correct = DriveReadOwner {
                volume: owner.volume,
                ..wrong
            };
            catalog
                .confirm_drive_read_owner(&serial, route, &correct, (1, 0))
                .await
                .unwrap();
            assert!(
                !catalog
                    .drive_read_status(&serial, route, name)
                    .await
                    .unwrap()
                    .paused
            );
        } else {
            assert!(start(UnloadAdmission::Checked(None)).await);
            assert!(!start(UnloadAdmission::RequestDispatch).await);
            check(MovePhase::Unloading).await;
            assert!(start(UnloadAdmission::Dispatch).await);
            let mut source = sim.drive_as(0, u32::from(claim.node));
            source.share_command_log(log.clone());
            use crate::scsi::sim::{Fault, FaultAction};
            source.inject(Fault {
                opcode: opcode::LOAD_UNLOAD,
                action: FaultAction::CheckCondition {
                    sense_key: 5,
                    asc: 0x24,
                    ascq: 0,
                },
                after: 0,
                remaining: 1,
            });
            let err = TapeDrive::new(&source)
                .set_threaded_once(false)
                .unwrap_err();
            let sense =
                crate::daemon::executor::operation_guard::current_device_rejection(&err).unwrap();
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
            active.move_command = None;
            sim.hide_identity(Some((binding.address(), false)));
            let _ = Box::pin(worker.recall(&mut active, &original)).await;
            assert!(active.owner.is_none(), "unproven shared mount must pause");
            assert!(
                catalog
                    .drive_read_status(&serial, route, name)
                    .await
                    .unwrap()
                    .paused
            );
            assert_eq!(receipt(id).await["state"], "dispatching");
            sim.hide_identity(None);
            std::thread::sleep(Duration::from_millis(1500));
            Box::pin(worker.recall(&mut active, &original))
                .await
                .unwrap();
            assert_eq!(receipt(id).await["reason"], "device_rejected");
            assert_eq!(active.owner, Some(owner.clone()));
        }
        assert_eq!(receipt(id).await["state"], "rejected");
        assert!(
            catalog
                .pending_move_execution_fixture(ns, &serial)
                .await
                .is_null()
        );
        assert_eq!(
            log.lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == opcode::LOAD_UNLOAD)
                .count(),
            usize::from(matches!(scenario, Scenario::Refused))
        );
        std::fs::remove_dir_all(spool).unwrap();
        return;
    }
    assert!(start(UnloadAdmission::Checked(None)).await);
    if matches!(scenario, Scenario::HomeChanges) {
        let original_permit = Arc::new(Permission::default());
        assert!(original_permit.renew(
            claim.round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(30)
        ));
        let mut original = sim.drive_as(0, u32::from(claim.node));
        original.share_command_log(log.clone());
        let mut active = Worker::fenced_drive(
            claim,
            None,
            GuardedTransport::new(Box::new(original), original_permit.clone(), claim.round),
        );
        active.move_command = Some((operation, command));
        for detect in ["confirm", "consume", "alone"] {
            for admission in [UnloadAdmission::RequestDispatch, UnloadAdmission::Dispatch] {
                if detect != "alone" && matches!(admission, UnloadAdmission::RequestDispatch) {
                    continue;
                }
                for reason in ["home_unverified", "home_conflict"] {
                    if matches!(admission, UnloadAdmission::Dispatch) {
                        assert!(!start(UnloadAdmission::RequestDispatch).await);
                        if detect != "confirm" {
                            check(MovePhase::Unloading).await;
                        }
                    }
                    if detect != "alone" {
                        catalog
                            .drive_identity_fault_fixture(&serial, Uuid::new_v4())
                            .await;
                    }
                    catalog
                        .drive_home_fault_fixture(&serial, Some(reason))
                        .await;
                    if detect == "confirm" {
                        check(MovePhase::Unloading).await;
                    } else {
                        assert!(!start(admission).await);
                    }
                    let item = receipt(id).await;
                    assert_eq!(item["reason"], reason, "{item}");
                    assert_eq!(item["target"], binding.plan().destination.address);
                    let pending = async || {
                        catalog
                            .pending_drive_unload(&serial, route, name, claim)
                            .await
                            .unwrap()
                            .unwrap()
                    };
                    crate::daemon::changer::assert_home_wait_is_quiet(&worker.control, claim, &sim)
                        .await;
                    assert!(pending().await.waiting_for_home);
                    assert_eq!(pending().await.unissued, Some(command));
                    assert!(pending().await.nominated.is_none());
                    assert!(!check(MovePhase::Unloading).await);
                    catalog
                        .drive_identity_fault_fixture(&serial, Uuid::new_v4())
                        .await;
                    assert!(pending().await.waiting_for_home);
                    log.lock().unwrap().clear();
                    for _ in 0..3 {
                        assert!(
                            Box::pin(worker.unload_for_move(&mut active, &original_permit))
                                .await
                                .unwrap()
                        );
                    }
                    assert!(log.lock().unwrap().is_empty());
                    catalog
                        .drive_identity_fault_fixture(&serial, binding.media_identity())
                        .await;
                    catalog.drive_home_fault_fixture(&serial, None).await;
                    assert!(!pending().await.waiting_for_home);
                    assert!(!start(UnloadAdmission::Dispatch).await);
                }
            }
        }
    }
    assert!(!start(UnloadAdmission::RequestDispatch).await);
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
