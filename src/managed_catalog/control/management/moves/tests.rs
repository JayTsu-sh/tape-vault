//! SDK-only mechanical journal tests. No SCSI commands or hardware access.
use super::*;
use crate::changer::element::ElementAddressMap;
fn request(ns: Uuid, serial: &str, destination: &str) -> ManagementRequest {
    ManagementRequest::parse(json!({"version":1,"library":serial,"namespace":ns.to_string(),"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-move","pool":null,"volume":null,"revision":null,"barcode":"TEST01L8","destination":destination}})).unwrap()
}
fn plan() -> MovePlan {
    MovePlan {
        version: 1,
        barcode: "TEST01L8".into(),
        captured_at: crate::ltfs::label::ltfs_time_now(),
        map: ElementAddressMap {
            transport_start: 0,
            transport_count: 1,
            storage_start: 1001,
            storage_count: 3,
            ie_start: 101,
            ie_count: 1,
            dt_start: 1,
            dt_count: 1,
        },
        source: MoveLocation {
            address: 1001,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        destination: MoveLocation {
            address: 101,
            kind: MoveLocationKind::ImportExport,
            drive_serial: None,
        },
        home_address: Some(1001),
    }
}
#[test]
fn only_pending_drive_home_can_wait_without_inventory() {
    let request = request(Uuid::new_v4(), "SIMLIB0001", "homeslot");
    let mut home = plan();
    home.destination = home.source.clone();
    home.source = MoveLocation {
        address: 1,
        kind: MoveLocationKind::Drive,
        drive_serial: Some("SIMDRV0000".into()),
    };
    let mut job = ChangerMove {
        request,
        waiting_for_home: false,
        adopting: false,
        recall_mount: None,
        drive_return: None,
        execution: None,
        home: None,
        onboard_home: None,
        resources: None,
        shared_ie_addresses: vec![],
    };
    assert!(
        !job.drive_preflight()
            .is_some_and(|check| check.nominated.is_none()),
        "initial plan needs inventory"
    );
    let mut execution = json!({"version":1,"plan":home,"phase":"prepared","error":null});
    job.execution = Some(MoveExecution::parse(execution.clone(), &job.request).unwrap());
    job.adopting = true;
    assert!(
        !job.drive_preflight()
            .is_some_and(|check| check.nominated.is_none()),
        "a successor must sample before adopting"
    );
    job.adopting = false;
    let mut wait = |value: &Value| {
        job.execution = Some(MoveExecution::parse(value.clone(), &job.request).unwrap());
        let expected = job
            .drive_preflight()
            .is_some_and(|check| check.nominated.is_none());
        let mut task = json!({"status":"running","request":job.request.value(),"owner_epoch":41,
            "execution":value});
        assert_eq!(waiting_for_drive(&task, 41).unwrap().is_some(), expected);
        assert!(!waiting_for_drive(&task, 42).unwrap().is_some());
        task["status"] = json!("succeeded");
        assert!(!waiting_for_drive(&task, 41).unwrap().is_some());
        expected
    };
    assert!(wait(&execution), "drive is closing its indexes");
    execution["cancel_requested"] = json!(true);
    assert!(!wait(&execution), "cancellation must follow preflight exit");
    execution
        .as_object_mut()
        .unwrap()
        .remove("cancel_requested");
    execution["error"] = json!("source_unavailable");
    assert!(
        !wait(&execution),
        "a prior conflict needs a physical observation"
    );
    execution["error"] = Value::Null;
    let id = Uuid::new_v4();
    execution["unload_check"] = json!({"command":id,"verified_by":null});
    assert!(
        !wait(&execution),
        "nominated preflight needs a fresh sample"
    );
    execution.as_object_mut().unwrap().remove("unload_check");
    execution["phase"] = json!("unloading");
    execution["unload"] = json!({"claim":{"node":2,"round":17},"command":id,
        "volume":null,"writer_epoch":null,"settled":false});
    assert!(wait(&execution), "the drive has not confirmed UNLOAD");
    execution["unload"]["settled"] = json!(true);
    assert!(!wait(&execution), "never use pre-UNLOAD inventory for MOVE");
    execution["phase"] = json!("moving");
    execution["command"] = json!(Uuid::new_v4());
    assert!(!wait(&execution), "reconciliation needs inventory");
}

#[test]
fn interrupted_home_requires_matching_move_and_completed_unload() {
    let request = request(Uuid::new_v4(), "SIMLIB0001", "homeslot");
    let mut home = plan();
    home.destination = home.source.clone();
    home.source = MoveLocation {
        address: 1,
        kind: MoveLocationKind::Drive,
        drive_serial: Some("SIMDRV0000".into()),
    };
    let prior = DeviceClaim { node: 1, round: 41 };
    let command = Uuid::new_v4();
    let intent = crate::managed_catalog::ChangerMoveIntent {
        operation: request.operation(),
        command: Some(command),
        source: 1,
        destination: home.destination.address,
    };
    let task = json!({"status":"running","request":request.value(),"owner_epoch":41,
        "execution":{"version":1,"plan":home,"phase":"moving","error":null,"command":command,
        "unload":{"claim":{"node":2,"round":17},"command":Uuid::new_v4(),"volume":null,"writer_epoch":null,"settled":true}}});
    assert!(matching_checkpoint(&task, prior, intent, command).unwrap());
    for (field, value) in [
        ("/status", json!("succeeded")),
        ("/owner_epoch", json!(42)),
        ("/execution/command", json!(Uuid::new_v4())),
        ("/execution/unload/settled", json!(false)),
        ("/execution/error", json!("unknown")),
    ] {
        let mut bad = task.clone();
        *bad.pointer_mut(field).unwrap() = value;
        assert!(
            !matches!(matching_checkpoint(&bad, prior, intent, command), Ok(true)),
            "{field}"
        );
    }
    for wrong in [
        crate::managed_catalog::ChangerMoveIntent {
            operation: Uuid::new_v4(),
            ..intent
        },
        crate::managed_catalog::ChangerMoveIntent {
            source: 2,
            ..intent
        },
        crate::managed_catalog::ChangerMoveIntent {
            destination: 1002,
            ..intent
        },
    ] {
        assert!(!matching_checkpoint(&task, prior, wrong, command).unwrap());
    }
}

#[test]
fn terminal_drive_receipts_require_preflight_exit() {
    let request = request(Uuid::new_v4(), "SIMLIB0001", "homeslot");
    let mut home = plan();
    home.destination = home.source.clone();
    home.source = MoveLocation {
        address: home.map.dt_start,
        kind: MoveLocationKind::Drive,
        drive_serial: Some("SIMDRV0000".into()),
    };
    let command = Uuid::new_v4();
    for (status, result, stop) in [
        (
            "cancelled",
            json!({"cancelled":true}),
            json!({"cancel_requested":true}),
        ),
        (
            "failed",
            json!({"effects":"not_started"}),
            json!({"preflight_rejection":"授权拒绝"}),
        ),
        (
            "failed",
            json!({"effects":"not_started","unload_not_issued":command}),
            json!({"phase":"unloading","unload":{"claim":{"node":1,"round":2},"command":command,"volume":null,"writer_epoch":null,"settled":false,"unissued":true}}),
        ),
    ] {
        let mut execution = json!({"version":1,"plan":home,"phase":"prepared","error":null,
            "unload_check":{"command":command,"verified_by":null}});
        execution
            .as_object_mut()
            .unwrap()
            .extend(stop.as_object().unwrap().clone());
        let mut task = json!({"status":"running","execution":execution});
        validate_execution(&task, &request).unwrap();
        task["status"] = json!(status);
        task["result"] = result;
        assert!(
            matches!(
                validate_execution(&task, &request),
                Err(CatalogError::Corrupt(_))
            ),
            "{task}"
        );
        task["execution"]
            .as_object_mut()
            .unwrap()
            .remove("unload_check");
        validate_execution(&task, &request).unwrap();
    }
}

#[test]
fn unload_rejection_requires_current_sense_and_the_same_command() {
    let request = request(Uuid::new_v4(), "SIMLIB0001", "homeslot");
    let mut home = plan();
    home.destination = home.source.clone();
    home.source = MoveLocation {
        address: home.map.dt_start,
        kind: MoveLocationKind::Drive,
        drive_serial: Some("SIMDRV0000".into()),
    };
    let command = Uuid::new_v4();
    let proof = json!({"issuer":{"node":1,"round":2},"command":command,"status":2,
        "sense":[0x72,5,0x24,0,0,0,0,0]});
    let mut task = json!({"status":"running","execution":{"version":1,"plan":home,"phase":"unloading",
        "error":"device_rejected","unload_rejection":proof,
        "unload":{"claim":{"node":1,"round":2},"command":command,"volume":null,"writer_epoch":null,"settled":false}}});
    validate_execution(&task, &request).unwrap();
    // A successor owns the recovery, never the original response.
    task["execution"]["unload"]["claim"] = json!({"node":2,"round":3});
    task["status"] = json!("failed");
    task["result"] = json!({"effects":"device_rejected","unload_device_rejected":command});
    validate_execution(&task, &request).unwrap();
    for (path, value) in [
        ("/execution/unload_rejection/command", json!(Uuid::new_v4())),
        (
            "/execution/unload_rejection/sense",
            json!([0x73, 5, 0x24, 0, 0, 0, 0, 0]),
        ),
        (
            "/execution/unload_rejection/sense",
            json!([0x72, 5, 0x24, 0]),
        ),
        (
            "/execution/unload_rejection/sense",
            json!([0x72, 4, 0x24, 0, 0, 0, 0, 0]),
        ),
        ("/execution/unload_rejection/status", json!(0x18)),
        ("/execution/unload/settled", json!(true)),
        ("/result/effects", json!("not_started")),
        ("/result/unload_device_rejected", json!(Uuid::new_v4())),
    ] {
        let mut invalid = task.clone();
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(validate_execution(&invalid, &request).is_err(), "{invalid}");
    }
}

async fn observe(
    c: &ManagedCatalog,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: u64,
    address: u16,
    element_type: u8,
) -> String {
    let at = crate::ltfs::label::ltfs_time_now();
    let value = json!({"num_of_slots":8,"num_of_ieslots":1,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,"owner":2,"round":owner,"observed_at":at,"volumes":[{"barcode":"TEST01L8","address":address,"element_type":element_type,"medium_type":1,"source_address":null,"home_slot":if element_type==2{Some(1)}else{None}}],"drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]});
    c.record_active_library_inventory(serial, route, owner, &value)
        .await
        .unwrap();
    c.record_library_monitor(serial, route, owner, &at, None)
        .await
        .unwrap();
    at
}
#[tokio::test]
#[ignore = "隔离 FDB，库存槽直接出库的准入和发令均不得绕过待结清计划"]
async fn storage_export_rechecks_ip_before_move() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = format!("MOVE-{ns}");
    let route = c.init_test_whole_library_route(&serial, ns).await.unwrap();
    let owner = route.initial_owner_epoch;
    let pool = Uuid::new_v4();
    let volume = Uuid::new_v4();
    let plan = plan();
    let tr = c.db.create_trx().unwrap();
    c.offline_export_fixture(&tr, &serial, ns, pool, volume, &plan.barcode)
        .await;
    tr.commit().await.unwrap();
    let request = ManagementRequest::parse(json!({"version":1,"library":serial,
        "namespace":ns,"epoch":1,"operation":Uuid::new_v4(),"change":{"kind":"media-move",
        "pool":pool,"volume":volume,"revision":1,"barcode":plan.barcode,"destination":"ieslot"}}))
    .unwrap();
    c.admit_management(&serial, route, owner, &request)
        .await
        .unwrap();
    c.prepare_media_move(&serial, route, owner, &request, &plan)
        .await
        .unwrap();
    // A prior unload must not mask later work on this same cartridge.
    let prior = unload::fixture_confirmed(&c.db.create_trx().unwrap(), volume)
        .await
        .unwrap();
    let pending = active_volume::deferred_maintenance_key(volume);
    let tr = c.db.create_trx().unwrap();
    tr.set(&pending, b"unconfirmed checkpoint");
    tr.commit().await.unwrap();
    let issued = c
        .stage_media_move(&serial, route, owner, &request, MovePhase::Moving)
        .await;
    assert!(
        matches!(&issued, Err(e) if matches!(e.domain(),CatalogError::PoolBusy)),
        "storage export crossed an open IP checkpoint: {issued:?}"
    );
    let tr = c.db.create_trx().unwrap();
    assert_eq!(unload::fixture_confirmed(&tr, volume).await, Some(prior));
    tr.clear(&pending);
    tr.commit().await.unwrap();
    let invalidated = c.db.create_trx().unwrap();
    unload::invalidate(&invalidated, volume);
    assert!(matches!(
        unload::require_export_at(&invalidated, ns, &serial, volume).await,
        Err(CatalogError::Incomplete)
    ));
    drop(invalidated);
    let moved = c
        .stage_media_move(&serial, route, owner, &request, MovePhase::Moving)
        .await
        .unwrap();
    assert_eq!(moved["execution"]["phase"], "moving");
}

#[tokio::test]
#[ignore = "需要显式隔离FDB_TEST_CLUSTER；验证机械意图/检查点/gate/home/原回执，不访问设备"]
async fn media_move_journal_keeps_original_plan_and_gate_until_confirmed() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = format!("MOVE-{ns}");
    let route = c.init_test_whole_library_route(&serial, ns).await.unwrap();
    let owner = route.initial_owner_epoch;
    let r = request(ns, &serial, "ieslot");
    let p = plan();
    let queued = c.admit_management(&serial, route, owner, &r).await.unwrap();
    assert!(queued.as_object().unwrap().contains_key("execution") && queued["execution"].is_null());
    assert!(
        c.stage_media_move(&serial, route, owner, &r, MovePhase::Moving)
            .await
            .is_err()
    );
    let before_gate = c.db.create_trx().unwrap();
    require_readable_at(&before_gate, ns, &serial)
        .await
        .unwrap();
    let running = c
        .prepare_media_move(&serial, route, owner, &r, &p)
        .await
        .unwrap();
    // Force a commit so FoundationDB checks that admission read the gate
    // non-snapshot. A concurrent mechanical intent must invalidate it.
    let mut marker = prefix(ns, b'Z');
    marker.extend_from_slice(Uuid::new_v4().as_bytes());
    before_gate.set(&marker, b"probe");
    assert_eq!(before_gate.commit().await.unwrap_err().code(), 1020);
    assert_eq!(running["status"], "running");
    assert_eq!(running["execution"]["plan"], p.value());
    assert_eq!(running["execution"]["phase"], "prepared");
    let witness = ManagedCatalog::open(Some(&cluster)).unwrap();
    assert!(matches!(
        c.require_active_library_readable(&serial, route, owner)
            .await
            .unwrap_err()
            .domain(),
        CatalogError::PoolBusy
    ));

    assert_eq!(
        witness
            .active_library_mechanical_task(&serial, route, owner)
            .await
            .unwrap(),
        Some(running.clone())
    );
    assert_eq!(
        witness
            .active_tape_home_plan(&serial, route, owner, "TEST01L8")
            .await
            .unwrap(),
        Some(p.clone())
    );
    let other = request(ns, &serial, "ieslot");
    c.admit_management(&serial, route, owner, &other)
        .await
        .unwrap();
    assert!(
        c.prepare_media_move(&serial, route, owner, &other, &p)
            .await
            .is_err()
    );
    assert!(
        c.cancel_management(&serial, route, owner, r.epoch(), r.operation())
            .await
            .is_err()
    );
    assert!(
        c.fail_unprepared_media_move(&serial, route, owner, &r, "不能将已准备操作当作没执行")
            .await
            .is_err()
    );
    assert!(
        c.stage_media_move(&serial, route, owner, &r, MovePhase::Unloading)
            .await
            .is_err()
    );
    let next = owner + 1;
    c.claim_active_owner_epoch(&serial, next).await.unwrap();
    assert!(
        c.stage_media_move(&serial, route, owner, &r, MovePhase::Moving)
            .await
            .is_err()
    );
    let adopted = witness
        .prepare_media_move(&serial, route, next, &r, &p)
        .await
        .unwrap();
    assert_eq!(adopted["owner_epoch"], next);
    assert_eq!(adopted["request"], *r.value());
    let mut drift = p.clone();
    drift.captured_at = "2026-11-06T00:00:01.000000000Z".into();
    assert!(
        c.prepare_media_move(&serial, route, next, &r, &drift)
            .await
            .is_err()
    );
    let moving = c
        .stage_media_move(&serial, route, next, &r, MovePhase::Moving)
        .await
        .unwrap();
    assert_eq!(moving["execution"]["phase"], "moving");
    let unknown = c
        .defer_media_move(&serial, route, next, &r, "MOVE回执超时，原结果未知")
        .await
        .unwrap();
    assert_eq!(unknown["status"], "running");
    assert_eq!(unknown["execution"]["error"], "MOVE回执超时，原结果未知");
    assert!(
        c.active_library_mechanical_task(&serial, route, next)
            .await
            .unwrap()
            .is_some()
    );
    let at = observe(&c, &serial, route, next, 1001, 2).await;
    assert!(
        c.complete_media_move(&serial, route, next, &r, &at)
            .await
            .is_err(),
        "仍在源位置不能成功"
    );
    c.stage_media_move(&serial, route, next, &r, MovePhase::Moving)
        .await
        .unwrap();
    let at = observe(&c, &serial, route, next, 101, 3).await;
    assert!(
        c.complete_media_move(&serial, route, next, &r, "2026-11-06T00:00:00.000000000Z")
            .await
            .is_err()
    );
    let done = c
        .complete_media_move(&serial, route, next, &r, &at)
        .await
        .unwrap();
    assert_eq!(done["status"], "succeeded");
    c.require_active_library_readable(&serial, route, next)
        .await
        .unwrap();
    assert_eq!(done["execution"]["phase"], "confirmed");
    assert_eq!(done["result"]["from"], 1001);
    assert_eq!(done["result"]["to"], 101);
    assert!(
        c.active_library_mechanical_task(&serial, route, next)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        witness
            .complete_media_move(&serial, route, next, &r, &at)
            .await
            .unwrap(),
        done
    );
    assert_eq!(
        witness
            .prepare_media_move(&serial, route, next, &r, &p)
            .await
            .unwrap(),
        done
    );
    assert_eq!(
        witness
            .admit_management(&serial, route, next, &r)
            .await
            .unwrap(),
        done
    );
    let home = c
        .active_tape_home_plan(&serial, route, next, "TEST01L8")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(home, p);
    // Resolve the opposite direction from the same original home proof.
    let back = request(ns, &serial, "homeslot");
    c.admit_management(&serial, route, next, &back)
        .await
        .unwrap();
    let mut reverse = p.clone();
    reverse.source = p.destination.clone();
    reverse.destination = p.source.clone();
    reverse.captured_at = crate::ltfs::label::ltfs_time_now();
    c.prepare_media_move(&serial, route, next, &back, &reverse)
        .await
        .unwrap();
    c.stage_media_move(&serial, route, next, &back, MovePhase::Moving)
        .await
        .unwrap();
    let at = observe(&c, &serial, route, next, 1001, 2).await;
    let returned = c
        .complete_media_move(&serial, route, next, &back, &at)
        .await
        .unwrap();
    assert_eq!(returned["status"], "succeeded");
    assert_eq!(returned["result"]["to"], 1001);
    let canceled = request(ns, &serial, "homeslot");
    c.admit_management(&serial, route, next, &canceled)
        .await
        .unwrap();
    let canceled = c
        .cancel_management(&serial, route, next, canceled.epoch(), canceled.operation())
        .await
        .unwrap();
    assert_eq!(canceled["status"], "cancelled");
    assert!(canceled["execution"].is_null());
    // A pre-plan failure is honest not_started and cannot release another job.
    let failure = c
        .fail_unprepared_media_move(&serial, route, next, &other, "没有可确认的目标槽")
        .await
        .unwrap();
    assert_eq!(failure["status"], "failed");
    assert_eq!(failure["result"]["effects"], "not_started");
    assert!(
        c.active_library_mechanical_task(&serial, route, next)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；验证旧版直出检查点升级，无硬件操作"]
async fn legacy_drive_export_closes_only_without_a_command_intent() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = format!("OLD-MOVE-{ns}");
    let drive = format!("DRV-{ns}");
    let route = c
        .init_test_physical_drive_route(&serial, ns, &drive)
        .await
        .unwrap();
    let claim = DeviceClaim {
        node: 2,
        round: 100,
    };
    c.fence_test_changer(&serial, route, claim).await.unwrap();

    let mut original_plan = plan();
    original_plan.source = MoveLocation {
        address: 1,
        kind: MoveLocationKind::Drive,
        drive_serial: Some(drive.clone()),
    };
    use super::legacy_reconciliation::LegacyMoveOutcome;
    use crate::managed_catalog::drive_ownership::{Phase, Record, owner_key, store};
    let domain = Uuid::from_u128(0xcf3129de_60df_439e_a6ff_17cbe603e741);
    c.bind_shared_ie_management_domain(domain).await.unwrap();
    let principal = Uuid::new_v4();
    let drive_claim = DeviceClaim { node: 3, round: 99 };
    for (phase, exported) in [
        (MovePhase::Prepared, false),
        (MovePhase::Unloading, false),
        (MovePhase::Moving, false),
        (MovePhase::Moving, true),
    ] {
        let original_request = request(ns, &serial, "ieslot");
        let mut task = c
            .admit_changer_move(&serial, route, &original_request)
            .await
            .unwrap();
        assert_eq!(task["status"], "queued");
        // Restore the v1 checkpoint a previous daemon could have written.
        let tr = c.db.create_trx().unwrap();
        task["status"] = json!("running");
        task["owner_epoch"] = json!(claim.round);
        let execution = MoveExecution {
            version: 1,
            plan: original_plan.clone(),
            phase,
            error: None,
            unissued_move: None,
            unload_rejection: None,
            unload_check: None,
            cancel_requested: false,
            preflight_rejection: None,
            command: (phase == MovePhase::Moving).then(Uuid::new_v4),
            unload: (phase != MovePhase::Prepared).then(|| super::plan::DriveUnload {
                unissued: false,
                claim: drive_claim,
                command: Uuid::new_v4(),
                volume: None,
                writer_epoch: None,
                settled: true,
                recheck_required: false,
                generation: None,
            }),
        };
        save(&tr, &original_request, &mut task, &execution)
            .await
            .unwrap();
        tr.set(
            &native_device::library_gate(ns, &serial),
            &encode(&json!({"version":1,
            "epoch":original_request.epoch(),"operation":original_request.operation(),
            "fingerprint":original_request.fingerprint()})),
        );
        if phase == MovePhase::Prepared {
            tr.set(&home_key(ns, &serial, &original_plan.barcode), &encode(&json!({"version":1,
                "epoch":original_request.epoch(),"operation":original_request.operation(),"address":1001})));
        }
        store(
            &tr,
            &owner_key(ns, &serial, &drive),
            Record {
                claim: drive_claim,
                phase: Phase::Idle,
                densities: 1,
                write_densities: 1,
                write_after_unix_ms: None,
                identity_wait: false,
                recall_mount: None,
            },
        )
        .unwrap();
        tr.commit().await.unwrap();

        let rejected = c
            .reject_obsolete_prepared_move(&serial, route, claim, &original_request)
            .await
            .unwrap();
        assert_eq!(rejected, phase == MovePhase::Prepared);
        let replay = c
            .admit_changer_move(&serial, route, &original_request)
            .await
            .unwrap();
        let tr = c.db.create_trx().unwrap();
        if phase == MovePhase::Prepared {
            assert_eq!(replay["status"], "failed");
            assert_eq!(replay["result"]["effects"], "not_started");
            assert!(pending_at(&tr, ns, &serial).await.unwrap().is_none());
            assert_eq!(
                home_at(&tr, ns, &serial, &original_plan.barcode)
                    .await
                    .unwrap(),
                Some(original_plan.clone())
            );
        } else {
            assert_eq!(replay, task);
            assert_eq!(pending_at(&tr, ns, &serial).await.unwrap(), Some(task));
            assert!(
                c.require_changer_move_command(
                    &serial,
                    route,
                    claim,
                    &original_request,
                    execution.command.unwrap_or_else(Uuid::new_v4),
                )
                .await
                .is_err()
            );
            let operation = original_request.operation();
            let input = LegacyMoveReconciliation {
                request_id: Uuid::new_v4(),
                epoch: 1,
                evidence_id: Uuid::new_v4(),
                outcome: if exported {
                    LegacyMoveOutcome::Exported
                } else {
                    LegacyMoveOutcome::UnloadedNotExported
                },
            };
            let publish = |at: String, on_target: bool| {
                let value = json!({"num_of_slots":3,"num_of_ieslots":1,"scsi_vendor_id":"SIM",
                    "scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,
                    "owner":claim.node,"round":claim.round,"observed_at":at,
                    "slot_layout":{"storage_start":1001,"ie_start":101},"move_map":original_plan.map,
                    "volumes":[{"barcode":"TEST01L8","address":if on_target {101} else {1},
                        "element_type":if on_target {3} else {4},"medium_type":1,
                        "source_address":1001,"home_slot":null}],
                    "drives":[{"serial":drive,"address":1,"barcode":if on_target {None} else {Some("TEST01L8")}}]});
                let c = &c;
                let serial = &serial;
                async move {
                    c.record_changer_inventory_sample(serial, route, claim, &value, None)
                        .await
                        .unwrap();
                }
            };
            publish(crate::ltfs::label::ltfs_time_now(), !exported).await;
            assert!(
                c.inspect_legacy_move_reconciliation(
                    domain, principal, &serial, route, operation, &input
                )
                .await
                .is_err()
            );
            publish(crate::ltfs::label::ltfs_time_now(), exported).await;
            let stale = c
                .inspect_legacy_move_reconciliation(
                    domain, principal, &serial, route, operation, &input,
                )
                .await
                .unwrap();
            publish(crate::ltfs::label::ltfs_time_now(), exported).await;
            assert!(
                c.settle_attested_legacy_move(domain, principal, &serial, route, &input, &stale)
                    .await
                    .is_err()
            );
            let evidence = c
                .inspect_legacy_move_reconciliation(
                    domain, principal, &serial, route, operation, &input,
                )
                .await
                .unwrap();
            let receipt = c
                .settle_attested_legacy_move(domain, principal, &serial, route, &input, &evidence)
                .await
                .unwrap();
            assert_eq!(receipt["operation"], json!(operation));
            assert_eq!(receipt["outcome"], json!(input.outcome));
            assert_eq!(
                c.settle_attested_legacy_move(domain, principal, &serial, route, &input, &evidence)
                    .await
                    .unwrap(),
                receipt
            );
            let tr = c.db.create_trx().unwrap();
            assert!(pending_at(&tr, ns, &serial).await.unwrap().is_none());
            let terminal = read_task_at(&tr, ns, &serial, input.epoch, operation)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                terminal["status"],
                if exported { "succeeded" } else { "failed" }
            );
        }
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，检查读写准入的机械任务证据，无设备访问"]
async fn mechanical_gate_rechecks_transaction_writes_and_rejects_invalid_evidence() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = "GATE-IO";
    let tr = catalog.db.create_trx().unwrap();
    let key = native_device::library_gate(ns, serial);
    assert!(pending_at(&tr, ns, serial).await.unwrap().is_none());
    for raw in [
        r#"{"version":1}"#,
        r#"{"version":2}"#,
        r#"{"version":3}"#,
        r#"{"version":4}"#,
        r#"{"version":5}"#,
        r#"{"version":2,"version":1}"#,
        "maintenance",
    ] {
        tr.set(&key, raw.as_bytes());
        assert!(
            matches!(
                pending_at(&tr, ns, serial).await,
                Err(CatalogError::Corrupt(_))
            ),
            "{raw}"
        );
        tr.clear(&key);
        assert!(pending_at(&tr, ns, serial).await.unwrap().is_none());
    }
}
