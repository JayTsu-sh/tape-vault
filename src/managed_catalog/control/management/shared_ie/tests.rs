use super::*;
use crate::changer::commands::MediumChanger;
use crate::daemon::permission::{GuardedTransport, Permission, Phase};
use crate::managed_catalog::MoveLocation;
use crate::scsi::sim::{IE_START, STORAGE_START, SimCartridge, SimLibrary};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
async fn mounted_home_requires_matching_pool_even_for_the_same_volume() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, _, ns, _, _) = new_physical_library(&catalog).await;
    let volume = Uuid::new_v4();
    let pool = Uuid::new_v4();
    let barcode = "T001L8";
    let map = catalog
        .mounted_home_fixture(ns, &serial, barcode, volume, true)
        .await;
    catalog
        .pooled_drive_fixture(ns, &serial, None, pool, volume, true)
        .await;
    let assignment = catalog
        .tape_assignment(&serial, barcode)
        .await
        .unwrap()
        .unwrap();
    for saved_pool in [Uuid::new_v4(), pool] {
        let tr = catalog.db.create_trx().unwrap();
        let home = json!({"version":1,"namespace":ns,"library":serial,"barcode":barcode,
            "pool":saved_pool,"volume":volume,"home":map.storage_start,
            "epoch":1,"operation":Uuid::new_v4(),"fingerprint":"0".repeat(64)});
        write(&tr, &native_device::home_key(ns, &serial, barcode), &home).unwrap();
        let checked = history::checked_home_address(
            &tr,
            ns,
            &serial,
            barcode,
            None,
            history::HomeLocation::Drive {
                map: &map,
                expected: None,
            },
            Some(&assignment),
        )
        .await;
        if saved_pool == pool {
            assert_eq!(checked.unwrap(), Some(map.storage_start));
            history::remove_home_reservation_fixture(&tr, &serial, map.storage_start);
            let pinned = history::HomeLocation::Drive {
                map: &map,
                expected: Some(map.storage_start + 1),
            };
            assert!(matches!(
                history::checked_home_address(
                    &tr,
                    ns,
                    &serial,
                    barcode,
                    None,
                    pinned,
                    Some(&assignment)
                )
                .await,
                Err(CatalogError::HomeConflict)
            ));
            for robot_only in [true, false] {
                // An observed address conflict takes priority over a missing reverse key.
                let location = history::HomeLocation::Storage {
                    map: Some(&map),
                    address: map.storage_start + 1,
                    robot_only,
                };
                assert!(matches!(
                    history::checked_home_address(
                        &tr,
                        ns,
                        &serial,
                        barcode,
                        None,
                        location,
                        Some(&assignment)
                    )
                    .await,
                    Err(CatalogError::HomeConflict)
                ));
            }
        } else {
            assert!(matches!(checked, Err(CatalogError::HomeConflict)));
        }
    }
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER 和 SimLibrary"]
async fn recall_eviction_requires_original_home_through_admission() {
    use crate::managed_catalog::{RecallCandidate, RecallCandidateKind, RecallPhase};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, _, ns, route, claim) = new_physical_library(&catalog).await;
    let old = Uuid::new_v4();
    let pool = Uuid::new_v4();
    let drive = "SIMDRV0000";
    let map = catalog
        .mounted_home_fixture(ns, &serial, "T001L8", old, true)
        .await;
    catalog
        .pooled_drive_fixture(ns, &serial, None, pool, old, true)
        .await;
    let recall = catalog
        .request_recall_fixture(&serial, route, pool, Uuid::new_v4())
        .await;
    let select = async |home, map: &crate::changer::element::ElementAddressMap| {
        catalog
            .select_recall_plan(
                &serial,
                route,
                &recall,
                RecallCandidate {
                    map,
                    drive,
                    density: 1,
                    source: map.storage_start + 2,
                    destination: map.dt_start,
                    loaded: Some(("T001L8", home, None)),
                    mounted: &["T001L8"],
                    other_drives: &[],
                    allow_writer: false,
                    kind: RecallCandidateKind::Load,
                },
            )
            .await
            .unwrap()
    };
    catalog.drive_policy_fixture(&serial, false, false).await;
    assert!(
        select(map.storage_start, &map).await.is_none(),
        "离线卷不得自动让驱"
    );
    catalog.drive_policy_fixture(&serial, true, true).await;
    assert!(select(map.storage_start, &map).await.is_none());
    catalog.drive_policy_fixture(&serial, true, false).await;
    let (plan, _) = select(map.storage_start, &map).await.unwrap();
    assert!(select(map.storage_start + 1, &map).await.is_none());
    let mut changed = map.clone();
    changed.storage_count += 1;
    assert!(select(map.storage_start, &changed).await.is_none());
    let next = RecallPhase::Offered { plan };
    for reason in ["home_unverified", "home_conflict"] {
        catalog
            .drive_home_fault_fixture(&serial, Some(reason))
            .await;
        assert!(select(map.storage_start, &map).await.is_none());
        assert!(
            catalog
                .advance_drive_recall(&serial, route, claim, &recall, &next)
                .await
                .is_err()
        );
        assert_eq!(
            catalog.pending_drive_recall(&serial, route).await.unwrap(),
            Some(recall.clone())
        );
    }
    catalog.drive_home_fault_fixture(&serial, None).await;
    assert!(
        catalog
            .advance_drive_recall(&serial, route, claim, &recall, &next)
            .await
            .unwrap()
    );
    catalog
        .cancel_unstarted_recall(&serial, route, recall.id)
        .await
        .unwrap();
    assert!(
        catalog
            .pending_drive_recall(&serial, route)
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn robot_rejects_same_barcode_on_a_different_cartridge() {
    let library = SimLibrary::new(1, 2, 1);
    library
        .insert_cartridge(SimCartridge::blank("TEST01L8", 1 << 20), 0)
        .unwrap();
    let device = library.changer_as(1);
    let capture =
        || SharedIeObservation::capture_move(&device, IE_START, STORAGE_START, true).unwrap();
    let before = capture();
    assert!(library.with_cartridge_mut("TEST01L8", |t| *t =
        SimCartridge::blank("TEST01L8", 1 << 20)));
    let after = capture();
    assert_ne!(before.source_identity, after.source_identity);
    assert!(!before.same_move_evidence(&after));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，机械手及 I/E 站均为 SimLibrary"]
async fn physical_slot_keeps_original_reservation_across_conflict_and_lost_continuity() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let serial = format!("SHARED-{}", Uuid::new_v4());
    let domain = Uuid::from_u128(0xcf3129de_60df_439e_a6ff_17cbe603e741);
    let challenge = Uuid::new_v4();
    let barriers: Vec<_> = (1..=3)
        .map(|node| json!({"version":1,"library_serial":serial,
            "challenge":challenge,"node_id":node,"term":7,"leader":2,"role":if node==2 {"Leader"} else {"Follower"},
            "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
            "applied_index":92,"executor_absent":true,"catalog_pending":false,"shutting_down":false,
            "catalog_empty":true,"devices":[serial,"SIMDRV0000"]}))
        .collect();
    let proof =
        crate::managed_catalog::verify_native_barriers(&serial, challenge, &barriers).unwrap();
    let active_ns = Uuid::new_v4();
    let route = catalog
        .initialize_native_drive_library(active_ns, &proof)
        .await
        .unwrap();
    catalog
        .bind_shared_ie_management_domain(domain)
        .await
        .unwrap();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let layout = SharedIeLayout {
        robot_only: false,
        generation: Uuid::new_v4(),
        slots: BTreeSet::from([IE_START, IE_START + 1]),
    };
    let setup = catalog.db.create_trx().unwrap();
    install_layout_at(&setup, &serial, &layout).await.unwrap();
    setup.commit().await.unwrap();

    let library = SimLibrary::new(1, 2, 2);
    for (slot, barcode) in ["TEST01L8", "TEST02L8"].into_iter().enumerate() {
        library
            .insert_cartridge(SimCartridge::blank(barcode, 1 << 20), slot)
            .unwrap();
    }
    let device = library.changer_as(1);
    let successor_permit = Arc::new(Permission::default());
    let successor =
        GuardedTransport::new(Box::new(library.changer_as(2)), successor_permit.clone(), 2);
    let interlock = library.lock_ie_station().unwrap();
    assert!(SharedIeObservation::capture(&successor, IE_START, STORAGE_START).is_err());
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    let binding = |storage, ie, barcode: &str, logical_library| SharedExport {
        namespace: Uuid::new_v4(),
        operation: Uuid::new_v4(),
        principal: Uuid::new_v4(),
        logical_library: Some(logical_library),
        layout: layout.generation,
        plan: MovePlan {
            version: 1,
            barcode: barcode.into(),
            captured_at: crate::ltfs::label::ltfs_time_now(),
            map: map.clone(),
            source: MoveLocation {
                address: storage,
                kind: MoveLocationKind::Storage,
                drive_serial: None,
            },
            destination: MoveLocation {
                address: ie,
                kind: MoveLocationKind::ImportExport,
                drive_serial: None,
            },
            home_address: Some(storage),
        },
    };
    let first = SharedExport {
        namespace: active_ns,
        ..binding(STORAGE_START, IE_START, "TEST01L8", a)
    };
    let rival = binding(STORAGE_START + 1, IE_START, "TEST02L8", b);
    let same_source = binding(STORAGE_START, IE_START + 1, "TEST01L8", b);
    let own = catalog.db.create_trx().unwrap();
    let racing = catalog.db.create_trx().unwrap();
    let racing_source = catalog.db.create_trx().unwrap();
    let empty = SharedIeObservation::capture(&device, IE_START, STORAGE_START).unwrap();
    let mut mechanical =
        SharedIeObservation::capture_move(&device, IE_START, STORAGE_START, true).unwrap();
    assert!(mechanical.confirms(&first, false));
    let mut changed =
        SharedIeObservation::capture_move(&device, IE_START, STORAGE_START, true).unwrap();
    assert!(mechanical.same_move_evidence(&changed));
    changed.source_identity = None;
    assert!(!mechanical.same_move_evidence(&changed));
    changed.source_identity = mechanical.source_identity;
    changed.source_placement = Some([0x55; 24]);
    assert!(!mechanical.same_move_evidence(&changed));
    mechanical
        .elements
        .iter_mut()
        .find(|row| row.address == IE_START)
        .unwrap()
        .import_enabled = Some(false);
    assert!(!mechanical.confirms(&first, false));

    let identities = catalog.db.create_trx().unwrap();
    let identity = Uuid::new_v4();
    history::check_robot_identity(&identities, &serial, "TEST01L8", Some(identity), true)
        .await
        .unwrap();
    for wrong in [None, Some(Uuid::new_v4())] {
        assert!(
            history::check_robot_identity(&identities, &serial, "TEST01L8", wrong, false)
                .await
                .is_err()
        );
    }
    let bound = Uuid::new_v4();
    drop(identities);
    let tr = catalog.db.create_trx().unwrap();
    history::check_identity(&tr, &serial, "BOUND1L8", bound, true)
        .await
        .unwrap();
    tr.commit().await.unwrap();
    let other = Uuid::new_v4();
    let mut expected = Value::Null;
    for action in ["dispute", "confirm"] {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":other,"barcode":"BOUND1L8","action":action,"expected_revision":expected})).unwrap();
        expected = catalog
            .review_ie_history(&serial, route, domain, a, &input)
            .await
            .unwrap()["revision"]
            .clone();
        let tr = catalog.db.create_trx().unwrap();
        assert!(
            history::check_identity(&tr, &serial, "BOUND1L8", other, false)
                .await
                .is_err()
        );
        assert_eq!(
            history::check_identity(&tr, &serial, "BOUND1L8", bound, false)
                .await
                .is_ok(),
            action == "confirm"
        );
    }
    let tr = catalog.db.create_trx().unwrap();
    let dismissed = serde_json::from_value(expected.clone()).unwrap();
    assert!(
        history::confirmed_label_identity(&tr, &serial, "BOUND1L8", dismissed)
            .await
            .is_err()
    );
    let mut alias_revision = Value::Null;
    for action in ["dispute", "confirm"] {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":bound,"barcode":"ALIAS1L8","action":action,"expected_revision":alias_revision})).unwrap();
        alias_revision = catalog
            .review_ie_history(&serial, route, domain, a, &input)
            .await
            .unwrap()["revision"]
            .clone();
    }
    let confirm=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":bound,"barcode":"BOUND1L8","action":"confirm","expected_revision":expected})).unwrap();
    let witnessed = catalog
        .review_ie_history(&serial, route, domain, a, &confirm)
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        history::confirmed_label_identity(
            &tr,
            &serial,
            "BOUND1L8",
            serde_json::from_value(witnessed["revision"].clone()).unwrap()
        )
        .await
        .unwrap(),
        bound
    );
    let mut revision = witnessed["revision"].clone();
    for action in ["dispute", "confirm"] {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":other,"barcode":"BOUND1L8","action":action,"expected_revision":revision})).unwrap();
        revision = catalog
            .review_ie_history(&serial, route, domain, a, &input)
            .await
            .unwrap()["revision"]
            .clone();
        let tr = catalog.db.create_trx().unwrap();
        assert_eq!(
            history::check_identity(&tr, &serial, "BOUND1L8", bound, false)
                .await
                .is_ok(),
            action == "confirm"
        );
    }
    let review = async |action: &str, expected: Option<Uuid>| {
        let id = Uuid::new_v4();
        let input=serde_json::from_value(json!({"request_id":id,"evidence_id":Uuid::new_v4(),"media_identity":identity,"barcode":"LABEL01L8","action":action,"expected_revision":expected})).unwrap();
        let saved = catalog
            .review_ie_history(&serial, route, domain, a, &input)
            .await
            .unwrap();
        assert_eq!(
            catalog
                .review_ie_history(&serial, route, domain, a, &input)
                .await
                .unwrap(),
            saved
        );
        let revision = serde_json::from_value::<Uuid>(saved["revision"].clone()).unwrap();
        assert_ne!(revision, id);
        revision
    };
    let dispute = review("dispute", None).await;
    let confirmed = review("confirm", Some(dispute)).await;
    let tr = catalog.db.create_trx().unwrap();
    assert!(
        history::confirmed_label_identity(&tr, &serial, "LABEL01L8", dispute)
            .await
            .is_err()
    );
    assert!(
        history::confirmed_label_identity(&tr, &serial, "OTHER01L8", confirmed)
            .await
            .is_err()
    );
    assert_eq!(
        history::confirmed_label_identity(&tr, &serial, "LABEL01L8", confirmed)
            .await
            .unwrap(),
        identity
    );
    assert!(
        history::check_robot_identity(&tr, &serial, "LABEL01L8", None, false)
            .await
            .is_err()
    );
    let rival_empty = SharedIeObservation::capture(&device, IE_START, STORAGE_START + 1).unwrap();
    let second_target = SharedIeObservation::capture(&device, IE_START + 1, STORAGE_START).unwrap();
    assert!(matches!(
        reserve_export_at(&own, &serial, &first, &empty)
            .await
            .unwrap(),
        SharedExportPhase::Reserved
    ));
    reserve_export_at(&racing, &serial, &rival, &rival_empty)
        .await
        .unwrap();
    reserve_export_at(&racing_source, &serial, &same_source, &second_target)
        .await
        .unwrap();
    own.commit().await.unwrap();
    assert_eq!(racing.commit().await.unwrap_err().code(), 1020);
    assert_eq!(racing_source.commit().await.unwrap_err().code(), 1020);
    let retry = catalog.db.create_trx().unwrap();
    assert!(matches!(
        reserve_export_at(&retry, &serial, &rival, &empty).await,
        Err(CatalogError::PoolBusy)
    ));
    assert!(
        require_exclusive_ie_at(&retry, &serial, IE_START)
            .await
            .is_err()
    );
    assert!(matches!(
        require_unreserved_storage_at(&retry, &serial, STORAGE_START).await,
        Err(CatalogError::PoolBusy)
    ));
    assert!(matches!(
        require_unreserved_barcode_at(&retry, &serial, "TEST01L8").await,
        Err(CatalogError::PoolBusy)
    ));

    let command = Uuid::new_v4();
    let stage = catalog.db.create_trx().unwrap();
    assert!(
        begin_export_at(&stage, &serial, &first, command, &empty)
            .await
            .unwrap()
    );
    stage.commit().await.unwrap();
    let takeover = catalog.db.create_trx().unwrap();
    assert!(
        !begin_export_at(&takeover, &serial, &first, command, &empty)
            .await
            .unwrap()
    );
    assert!(
        cancel_export_at(&takeover, &serial, &first, &empty)
            .await
            .is_err()
    );

    changer.move_medium_once(STORAGE_START, IE_START).unwrap();
    assert!(successor_permit.renew(
        2,
        Phase::Execution,
        Instant::now() + Duration::from_secs(30)
    ));
    let arrived = SharedIeObservation::capture(&successor, IE_START, STORAGE_START).unwrap();
    // A previously barcode-only reservation now observes a UUID different
    // from the independently attested one. No receipt or resource may change.
    let conflict = catalog.db.create_trx().unwrap();
    let mut original = require_reservation(&conflict, &serial, &first)
        .await
        .unwrap();
    original.media_identity = None;
    save_export(&conflict, &serial, &original).unwrap();
    let verified = Some(Uuid::new_v4());
    assert!(original.matches_identity(verified, None));
    assert!(original.matches_identity(verified, verified));
    assert!(arrived.target_identity.is_some());
    assert!(matches!(
        confirm_export_at(&conflict, &serial, &first, command, verified, &arrived).await,
        Err(CatalogError::Incomplete)
    ));
    assert_eq!(
        require_reservation(&conflict, &serial, &first)
            .await
            .unwrap()
            .phase,
        SharedExportPhase::Moving { command }
    );
    drop(conflict);
    // First readable UUID is disputed under a different label. The original
    // reservation has no UUID and no prior independent verification.
    let review = async |action: &str, expected: Option<Value>| {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":arrived.target_identity,"barcode":"OTHER02L8","action":action,"expected_revision":expected})).unwrap();
        catalog
            .review_ie_history(&serial, route, domain, a, &input)
            .await
            .unwrap()["revision"]
            .clone()
    };
    let dispute = review("dispute", None).await;
    let blocked = catalog.db.create_trx().unwrap();
    save_export(&blocked, &serial, &original).unwrap();
    assert!(
        confirm_export_at(&blocked, &serial, &first, command, None, &arrived)
            .await
            .is_err()
    );
    assert_eq!(
        require_reservation(&blocked, &serial, &first)
            .await
            .unwrap()
            .phase,
        SharedExportPhase::Moving { command }
    );
    drop(blocked);
    review("confirm", Some(dispute)).await;
    let finish = catalog.db.create_trx().unwrap();
    assert!(matches!(
        confirm_export_at(&finish, &serial, &first, Uuid::new_v4(), None, &arrived).await,
        Err(CatalogError::Incomplete)
    ));
    confirm_export_at(&finish, &serial, &first, command, None, &arrived)
        .await
        .unwrap();
    require_unreserved_storage_at(&finish, &serial, STORAGE_START)
        .await
        .unwrap();
    require_reservation(&finish, &serial, &first).await.unwrap();
    finish.commit().await.unwrap();
    // The waiting index on one candidate must not abort the batch before authorization.
    let waiting = physical_key(&serial, 0x04, &IE_START.to_be_bytes());
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&waiting, Uuid::new_v4().as_bytes());
    tr.commit().await.unwrap();
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: vec!["TEST01L8".into()],
        location: "homeslot".into(),
        library: None,
        pool: None,
    };
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let preview = catalog
        .preview_move_batch(&routes, first.principal, &request)
        .await
        .unwrap();
    let denied = preview.scopes();
    assert_eq!(denied.len(), 1);
    let receipt = catalog
        .prepare_move_batch(&routes, first.principal, &request, &preview, &denied)
        .await
        .unwrap();
    assert_eq!(receipt["items"][0]["reason"], "shared_ie_forbidden");
    assert!(receipt["items"][0].get("pool").is_none());
    let tr = catalog.db.create_trx().unwrap();
    tr.clear(&waiting);
    tr.commit().await.unwrap();
    let inspect = catalog.db.create_trx().unwrap();
    assert!(matches!(
        export_phase_at(&inspect, &serial, &first).await.unwrap(),
        SharedExportPhase::AwaitingPickup { .. }
    ));
    assert!(
        cancel_export_at(&inspect, &serial, &first, &arrived)
            .await
            .is_err()
    );
    assert!(matches!(
        reserve_export_at(&inspect, &serial, &rival, &arrived).await,
        Err(CatalogError::PoolBusy)
    ));

    let second = binding(STORAGE_START + 1, IE_START + 1, "TEST02L8", b);
    let vacant = SharedIeObservation::capture(&device, IE_START + 1, STORAGE_START + 1).unwrap();
    let cancelled = binding(STORAGE_START + 1, IE_START + 1, "TEST02L8", a);
    let cancel = catalog.db.create_trx().unwrap();
    reserve_export_at(&cancel, &serial, &cancelled, &vacant)
        .await
        .unwrap();
    cancel_export_at(&cancel, &serial, &cancelled, &vacant)
        .await
        .unwrap();
    cancel.commit().await.unwrap();
    let prepare = catalog.db.create_trx().unwrap();
    assert_eq!(
        reserve_export_at(&prepare, &serial, &cancelled, &vacant)
            .await
            .unwrap(),
        SharedExportPhase::Cancelled
    );
    reserve_export_at(&prepare, &serial, &second, &vacant)
        .await
        .unwrap();
    let second_command = Uuid::new_v4();
    begin_export_at(&prepare, &serial, &second, second_command, &vacant)
        .await
        .unwrap();
    prepare.commit().await.unwrap();
    changer
        .move_medium_once(STORAGE_START + 1, IE_START + 1)
        .unwrap();
    let stale = SharedIeObservation::capture(&successor, IE_START + 1, STORAGE_START + 1).unwrap();
    assert!(library.set_ie_station_open(true).is_err());
    assert!(library.remove_from_ie(1).is_err());
    drop(interlock);
    library.set_ie_station_open(true).unwrap();
    let original = library.remove_from_ie(1).unwrap();
    library.insert_into_ie(original, 1).unwrap();
    library.set_ie_station_open(false).unwrap();
    let _successor_interlock = library.lock_ie_station().unwrap();
    let same_barcode =
        SharedIeObservation::capture(&successor, IE_START + 1, STORAGE_START + 1).unwrap();
    assert!(same_barcode.elements.iter().any(|element| {
        element.address == IE_START + 1 && element.operator_inserted == Some(true)
    }));
    let reconcile = catalog.db.create_trx().unwrap();
    assert!(matches!(
        confirm_export_at(
            &reconcile,
            &serial,
            &second,
            second_command,
            None,
            &same_barcode
        )
        .await,
        Err(CatalogError::Incomplete)
    ));
    assert!(matches!(
        confirm_export_at(&reconcile, &serial, &second, second_command, None, &stale).await,
        Err(CatalogError::Incomplete)
    ));
    assert!(matches!(
        export_phase_at(&reconcile, &serial, &second).await.unwrap(),
        SharedExportPhase::Moving { .. }
    ));
    let blocking = blocking_exports_at(&reconcile, &serial).await.unwrap();
    assert_eq!(blocking, [first.operation, second.operation]);
    assert!(
        matches!(super::super::handoff::require_drained_at(&reconcile, active_ns, &serial).await,
        Err(CatalogError::LibraryHandoffBusy(operations)) if operations == blocking)
    );
    let view = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    assert_eq!(view["namespace"], json!(active_ns));
    assert_eq!(
        view["slots"][0]["reservation"]["namespace"],
        json!(first.namespace)
    );
    assert_eq!(view["slots"][0]["reservation"]["state"], "awaiting_pickup");
    assert_eq!(
        view["slots"][1]["reservation"]["state"],
        "outcome_unconfirmed"
    );
    assert_eq!(
        device
            .command_log()
            .into_iter()
            .filter(|&op| op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
            .count(),
        2
    );
    drop(_successor_interlock);
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .begin_recall_changer(
            &serial,
            route,
            claim,
            &crate::scsi::reservation::PrStatus {
                generation: 0,
                keys: Vec::new(),
                holder: None,
            },
        )
        .await
        .unwrap();
    catalog
        .confirm_recall_changer(&serial, route, claim)
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let case = door::isolate(&tr, &serial, IE_START, layout.generation)
        .await
        .unwrap();
    let first_record = read_export(&tr, &serial, first.operation)
        .await
        .unwrap()
        .unwrap();
    door::isolate_door_export(&tr, &serial, IE_START, case, true, first_record)
        .await
        .unwrap();
    tr.commit().await.unwrap();
    {
        let tr = catalog.db.create_trx().unwrap();
        let state = async || {
            json!(
                door::quarantine_at(&tr, &serial, IE_START)
                    .await
                    .unwrap()
                    .unwrap()
            )
        };
        assert_eq!(state().await["pickup_command"], json!(command));
        door::isolate_after_handoff(&tr, &serial, IE_START, layout.generation)
            .await
            .unwrap();
        assert!(state().await["pickup_command"].is_null());
        // Drop this transaction to test normal restoration below.
    }
    let restored = RestorePickupReconciliation {
        request_id: Uuid::new_v4(),
        original_generation: first.operation,
    };
    let sample = || {
        let rows = changer.read_all_status().unwrap();
        let volumes: Vec<_> = rows.iter().filter(|row| row.full).map(|row| json!({
            "barcode":row.volume_tag,"address":row.address,"element_type":row.element_type as u8,"media_identity":device.element_media_identity(row.address),
            "medium_type":row.medium_type,"source_address":row.source_address,"home_slot":null,
        })).collect();
        json!({"num_of_slots":2,"num_of_ieslots":2,"scsi_vendor_id":"SIM",
            "scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,
            "owner":claim.node,"round":claim.round,"observed_at":crate::ltfs::label::ltfs_time_now(),
            "slot_layout":{"storage_start":STORAGE_START,"ie_start":IE_START},"move_map":map,
            "volumes":volumes,"drives":[{"serial":"SIMDRV0000","address":map.dt_start,"barcode":null}]})
    };
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &sample(), None)
        .await
        .unwrap();
    assert!(
        catalog
            .restore_ie_pickup(domain, &serial, route, first.principal, case, &restored)
            .await
            .is_err()
    );
    let placements = BTreeMap::from([(IE_START, device.ie_slot_generation(IE_START).unwrap())]);
    let mut changed = sample();
    changed["volumes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["address"] == IE_START)
        .unwrap()["media_identity"] = json!(Uuid::new_v4());
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &changed, Some(&placements))
        .await
        .unwrap();
    assert!(
        catalog
            .restore_ie_pickup(domain, &serial, route, first.principal, case, &restored)
            .await
            .is_err()
    );
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &sample(), Some(&placements))
        .await
        .unwrap();
    let receipt = catalog
        .restore_ie_pickup(domain, &serial, route, first.principal, case, &restored)
        .await
        .unwrap();
    assert_eq!(receipt["status"], "awaiting_pickup");
    assert_eq!(
        catalog
            .restore_ie_pickup(domain, &serial, route, first.principal, case, &restored)
            .await
            .unwrap(),
        receipt
    );
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        export_phase_at(&tr, &serial, &first).await.unwrap(),
        SharedExportPhase::AwaitingPickup { command }
    );
    assert!(
        door::quarantine_case_at(&tr, &serial, IE_START)
            .await
            .unwrap()
            .is_none()
    );

    // A good pickup and a malformed neighbor share one station cycle.
    let pickup = catalog
        .door_request_preview(
            domain,
            &serial,
            route,
            first.principal,
            &DoorRequest {
                request_id: Uuid::new_v4(),
                case: None,
                export: Some(first.operation),
                handoff_generation: Some(first.operation),
            },
        )
        .await
        .unwrap();
    catalog.request_ie_door(route, &pickup).await.unwrap();
    assert!(
        catalog
            .issue_ie_door(route, claim, &pickup, DoorDecision::Approved, Some([2; 24]))
            .await
            .unwrap()
    );
    let issued = catalog
        .ie_door_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    let identity = device.element_media_identity(IE_START).unwrap();
    library.set_ie_station_open(true).unwrap();
    let tape = library.remove_from_ie(0).unwrap();
    library.set_ie_station_open(false).unwrap();
    let empty = device.ie_slot_generation(IE_START).unwrap();
    let cycle = crate::scsi::transport::IeDoorCycle {
        operation: issued.request.request_id,
        open: false,
        empty_generations: BTreeMap::from([(IE_START, empty)]),
        evidence_complete: true,
        changes: vec![crate::scsi::transport::IeDoorChange {
            address: IE_START,
            inserted: false,
            barcode: tape.barcode,
            media_identity: Some(identity),
        }],
    };
    // All variants start from the very same issued pickup and are rolled
    // back. Only the exact, complete event sequence is committed below.
    for fault in [
        "identity",
        "barcode",
        "incomplete",
        "multiple",
        "missing_identity",
        "missing_generation",
        "missing_cycle_generation",
        "changed_generation",
    ] {
        let mut changed = cycle.clone();
        let mut task = issued.clone();
        match fault {
            "missing_identity" => changed.changes[0].media_identity = None,
            "missing_generation" | "changed_generation" => (),
            "missing_cycle_generation" => changed.empty_generations.clear(),
            "identity" => changed.changes[0].media_identity = Some(Uuid::new_v4()),
            "barcode" => changed.changes[0].barcode = "OTHER1L8".into(),
            "incomplete" => changed.evidence_complete = false,
            _ => changed.changes.push(changed.changes[0].clone()),
        }
        let tr = catalog.db.create_trx().unwrap();
        let result = door::isolate_cycle(
            &tr,
            &mut task,
            &changed,
            &[IE_START + 1],
            (fault != "missing_generation").then_some((
                if fault == "changed_generation" {
                    [0xff; 24]
                } else {
                    empty
                },
                None,
                None,
            )),
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            match fault {
                "identity" => "pickup_identity_mismatch",
                "missing_generation" | "changed_generation" | "missing_cycle_generation" =>
                    "removed_pending_verification",
                _ => "door_inventory_conflict",
            }
        );
        let saved = json!(
            door::quarantine_at(&tr, &serial, IE_START)
                .await
                .unwrap()
                .unwrap()
        );
        if result == "removed_pending_verification" {
            assert_eq!(saved["removal"], json!(task.request.request_id));
            assert_eq!(saved["removal_proof"]["media_identity"], json!(identity));
            assert_eq!(
                saved["removal_proof"]["placement"],
                json!((fault != "missing_cycle_generation").then_some(empty))
            );
        } else {
            assert!(saved["removal"].is_null());
        }
        require_reservation(&tr, &serial, &first).await.unwrap();
    }
    catalog
        .isolate_closed_door(
            route,
            claim,
            &issued,
            &cycle,
            &[IE_START + 1],
            Some((empty, None, None)),
        )
        .await
        .unwrap();
    let view = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    let case = serde_json::from_value(view["slots"][0]["case_id"].clone()).unwrap();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &sample(),
            Some(&BTreeMap::from([(IE_START, empty)])),
        )
        .await
        .unwrap();
    let removal = door::RemovalReconciliation {
        request_id: Uuid::new_v4(),
        case_id: case,
        address: IE_START,
        original_generation: first.operation,
        removal_id: issued.request.request_id,
    };
    assert_eq!(
        catalog
            .reconcile_ie_removal(domain, &serial, route, first.principal, &removal)
            .await
            .unwrap()["status"],
        "picked_up"
    );
    let view = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    assert!(view["slots"][0]["reservation"].is_null());
    assert!(view["slots"][1]["case_id"].is_string());
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER，仅使用 SimLibrary"]
async fn physical_only_ie_binds_intake_to_its_serial_and_preserves_history() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let principal = Uuid::new_v4();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let library = SimLibrary::new(1, 1, 1);
    let device = library.changer_as(1);
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    let layout = SharedIeLayout {
        robot_only: false,
        generation: Uuid::new_v4(),
        slots: BTreeSet::from([IE_START]),
    };
    let tr = catalog.db.create_trx().unwrap();
    install_layout_at(&tr, &serial, &layout).await.unwrap();
    let mut history_plan = MovePlan {
        version: 1,
        barcode: "OLD001L8".into(),
        captured_at: crate::ltfs::label::ltfs_time_now(),
        map: map.clone(),
        source: MoveLocation {
            address: IE_START,
            kind: MoveLocationKind::ImportExport,
            drive_serial: None,
        },
        destination: MoveLocation {
            address: STORAGE_START,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        home_address: Some(STORAGE_START),
    };
    history::record_first_intake(&tr, ns, &serial, None, Uuid::new_v4(), &history_plan)
        .await
        .unwrap();
    assert!(
        history::require_no_direct_history(&tr, &serial)
            .await
            .is_err()
    );
    let mut departure = history_plan.clone();
    std::mem::swap(&mut departure.source, &mut departure.destination);
    let export = SharedExport {
        namespace: ns,
        operation: Uuid::new_v4(),
        principal,
        logical_library: None,
        layout: layout.generation,
        plan: departure,
    };
    history::record(&tr, &serial, &export).await.unwrap();
    assert!(
        !history::uses_storage_at(&tr, &serial, &[STORAGE_START])
            .await
            .unwrap()
    );
    assert!(matches!(
        history::intake_home(&tr, ns, &serial, "OLD001L8", Some(Uuid::new_v4())).await,
        Err(CatalogError::IntakeLibraryMismatch)
    ));
    assert!(
        history::intake_home(&tr, ns, &serial, "OLD001L8", None)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        history::stored_home_record(&tr, ns, &serial, "OLD001L8", None)
            .await
            .is_err()
    );
    library.set_ie_station_open(true).unwrap();
    library
        .insert_into_ie(SimCartridge::blank("DIRECTL8", 1 << 20), 0)
        .unwrap();
    library.set_ie_station_open(false).unwrap();
    let generation = Uuid::new_v4();
    let placement = device.ie_slot_generation(IE_START).unwrap();
    write(
        &tr,
        &door::deposit_key(&serial, IE_START),
        &door::Deposit {
            generation,
            layout: layout.generation,
            barcode: "DIRECTL8".into(),
            placement,
            quarantined: false,
            media_identity: device.element_media_identity(IE_START),
        },
    )
    .unwrap();
    tr.commit().await.unwrap();
    history_plan.captured_at = crate::ltfs::label::ltfs_time_now();
    let sample = json!({"num_of_slots":1,"num_of_ieslots":1,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,
            "owner":claim.node,"round":claim.round,"observed_at":history_plan.captured_at,
            "slot_layout":{"storage_start":STORAGE_START,"ie_start":IE_START},"move_map":map,
            "volumes":[{"barcode":"DIRECTL8","media_identity":device.element_media_identity(IE_START),"address":IE_START,"element_type":3,"medium_type":1,"source_address":null,"home_slot":null}],"drives":[{"serial":"SIMDRV0000","address":map.dt_start,"barcode":null}]});
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &sample,
            Some(&BTreeMap::from([(IE_START, placement)])),
        )
        .await
        .unwrap();
    let identity = device.element_media_identity(IE_START).unwrap();
    let tr = catalog.db.create_trx().unwrap();
    history::check_identity(&tr, &serial, "OLD001L8", identity, true)
        .await
        .unwrap();
    tr.commit().await.unwrap();
    let change:HistoryReview=serde_json::from_value(json!({"action":"relabel","request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":identity,"barcode":"OLD001L8","new_barcode":"DIRECTL8"})).unwrap();
    catalog
        .review_ie_history(&serial, route, domain, principal, &change)
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    assert!(
        history::check_identity(&tr, &serial, "OLD001L8", identity, false)
            .await
            .is_err()
    );
    assert!(
        history::stored_home_record(&tr, ns, &serial, "DIRECTL8", Some(Uuid::new_v4()))
            .await
            .is_err()
    );
    let mut request:IntakeRequest=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"physical_library":"WRONG","deposit_generation":generation})).unwrap();
    assert!(
        catalog
            .ie_intake_preview(&serial, route, domain, principal, "DIRECTL8", &request)
            .await
            .is_err()
    );
    request.physical_library = Some(serial.clone());
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let input:PrepareIntake=serde_json::from_value(json!({"management_domain":domain,"request_id":request.request_id,"library":serial,"barcode":"DIRECTL8"})).unwrap();
    let scope = catalog.intake_scope(&routes, &input).await.unwrap();
    let issued = catalog
        .prepare_intake(&routes, principal, &input, &scope)
        .await
        .unwrap();
    request.version = Some(2);
    request.management_domain = Some(domain);
    request.source_proofs = Some(serde_json::from_value(issued["source_proofs"].clone()).unwrap());
    let intake = catalog
        .ie_intake_preview(&serial, route, domain, principal, "DIRECTL8", &request)
        .await
        .unwrap();
    assert_eq!(intake.scope().logical_library, None);
    // A periodic observation between authorization and admission changes only its timestamp.
    let mut refresh = sample.clone();
    refresh["observed_at"] = json!(crate::ltfs::label::ltfs_time_now());
    assert_ne!(refresh["observed_at"], sample["observed_at"]);
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &refresh,
            Some(&BTreeMap::from([(IE_START, placement)])),
        )
        .await
        .unwrap();
    let receipt = catalog.request_ie_intake(route, &intake).await.unwrap();
    assert_eq!(receipt["target"], STORAGE_START);
    assert_eq!(receipt["physical_library"], serial);
    let _lock = library.lock_ie_station().unwrap();
    let task = catalog
        .ie_intake_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    let before = SharedIeObservation::capture(&device, IE_START, STORAGE_START).unwrap();
    let command = Uuid::new_v4();
    assert!(
        catalog
            .begin_ie_intake_move(route, claim, &task, &before, command)
            .await
            .unwrap()
    );
    let operation = task.request.request_id;
    assert!(
        catalog
            .ie_intake_move_allowed(route, claim, &serial, operation, command)
            .await
            .unwrap()
    );
    let dispute: HistoryReview=serde_json::from_value(json!({"action":"dispute","request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"media_identity":identity,"barcode":"OTHERL8"})).unwrap();
    catalog
        .review_ie_history(&serial, route, domain, principal, &dispute)
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    assert!(
        intake::plan(
            &tr,
            ns,
            &serial,
            domain,
            principal,
            "DIRECTL8",
            intake::SourceRequest::Direct(&request)
        )
        .await
        .is_err()
    );
    assert!(
        !catalog
            .ie_intake_move_allowed(route, claim, &serial, operation, command)
            .await
            .unwrap()
    );
    let mut stale = claim;
    stale.round += 1;
    assert!(
        catalog
            .ie_intake_move_allowed(route, stale, &serial, operation, command)
            .await
            .is_err()
    );
    let moving = catalog
        .ie_intake_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    catalog
        .update_ie_intake(route, claim, &moving, IntakeProof::NotIssued)
        .await
        .unwrap();
    let replay = catalog.request_ie_intake(route, &intake).await.unwrap();
    assert_eq!(replay["execution"]["phase"], "not_issued");
    assert_eq!(replay["execution"]["command"], json!(command));
}

#[tokio::test]
#[ignore = "需要全新隔离 FDB_TEST_CLUSTER"]
async fn local_and_external_gateway_cannot_both_claim_a_catalog() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let external = Uuid::new_v4();
    let (local, remote) = tokio::join!(
        catalog.local_ie_identity(true),
        catalog.bind_shared_ie_management_domain(external)
    );
    assert_ne!(local.is_ok(), remote.is_ok());
    if let Ok(pair) = local {
        assert_eq!(catalog.local_ie_identity(false).await.unwrap(), pair);
        assert!(catalog.check_external_ie_domain(pair.0).await.is_err());
    } else {
        catalog.check_external_ie_domain(external).await.unwrap();
        assert!(catalog.local_ie_identity(true).await.is_err());
    }
}

impl ManagedCatalog {
    // Exercise the real acquisition transaction, then discard it so the HTTP
    // scenario can also test cancellation of the same waiting return.
    pub(crate) async fn assert_return_handoff(
        &self,
        ns: Uuid,
        serial: &str,
        release: Uuid,
        address: u16,
    ) {
        let tr = self.db.create_trx().unwrap();
        let wait = intake::waiting::snapshot(&tr, ns, serial, address)
            .await
            .unwrap()
            .unwrap();
        reconcile_handoff_manifest_at(&tr, ns, serial, release, Uuid::new_v4())
            .await
            .unwrap();
        wait.assert_return_handoff_inner(&tr, serial).await;
        let export = export_at_address(&tr, serial, address)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            export.phase,
            SharedExportPhase::NeedsReconciliation { .. }
        ));
    }

    pub(crate) async fn pending_move_execution_fixture(&self, ns: Uuid, serial: &str) -> Value {
        let tr = self.db.create_trx().unwrap();
        moves::pending_at(&tr, ns, serial)
            .await
            .unwrap()
            .map_or(Value::Null, |task| task["execution"].clone())
    }

    pub(crate) async fn set_robot_only_fixture(&self, serial: &str, robot_only: bool) {
        let tr = self.db.create_trx().unwrap();
        assert!(blocking_exports_at(&tr, serial).await.unwrap().is_empty());
        let mut layout = layout_at(&tr, serial).await.unwrap().unwrap();
        layout.robot_only = robot_only;
        write(&tr, &physical_key(serial, b'l', &[]), &layout).unwrap();
        tr.commit().await.unwrap();
    }

    pub(crate) async fn assert_robot_return_capacity(&self, serial: &str) {
        let tr = self.db.create_trx().unwrap();
        let record = export_at_address(&tr, serial, IE_START)
            .await
            .unwrap()
            .unwrap();
        let ns = record.binding.namespace;
        let logical = record.binding.logical_library;
        let check = |slots| require_return_capacity(&tr, ns, serial, logical, slots);
        check(&[1003]).await.unwrap();
        assert!(matches!(
            check(&[1003, 1004]).await.unwrap_err().domain(),
            CatalogError::PoolBusy
        ));
        assert_eq!(
            history::intake_home(&tr, ns, serial, &record.binding.plan.barcode, logical)
                .await
                .unwrap()
                .unwrap()
                .0,
            1001
        );
    }
}

pub(super) async fn new_physical_library(
    catalog: &ManagedCatalog,
) -> (String, Uuid, Uuid, ActiveLibraryRoute, DeviceClaim) {
    let serial = format!("DIRECT-{}", Uuid::new_v4());
    let domain = Uuid::new_v4();
    let challenge = Uuid::new_v4();
    let barriers:Vec<_>=(1..=3).map(|node|json!({"version":1,"library_serial":serial,
            "challenge":challenge,"node_id":node,"term":7,"leader":2,"role":if node==2 {"Leader"} else {"Follower"},
            "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
            "applied_index":92,"executor_absent":true,"catalog_pending":false,"shutting_down":false,
            "catalog_empty":true,"devices":[serial,"SIMDRV0000"]})).collect();
    let proof =
        crate::managed_catalog::verify_native_barriers(&serial, challenge, &barriers).unwrap();
    let ns = Uuid::new_v4();
    let route = catalog
        .initialize_native_drive_library(ns, &proof)
        .await
        .unwrap();
    catalog
        .bind_shared_ie_management_domain(domain)
        .await
        .unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .begin_recall_changer(
            &serial,
            route,
            claim,
            &crate::scsi::reservation::PrStatus {
                generation: 0,
                keys: vec![],
                holder: None,
            },
        )
        .await
        .unwrap();
    catalog
        .confirm_recall_changer(&serial, route, claim)
        .await
        .unwrap();
    (serial, domain, ns, route, claim)
}

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER，仅使用 SimLibrary"]
async fn automatic_ie_discovery_is_atomic_and_skips_ineligible_deposit_slots() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let library = SimLibrary::new(1, 2, 2);
    let device = library.changer_as(1);
    let map = MediumChanger::new(&device)
        .load_address_map()
        .unwrap()
        .clone();
    let sample = json!({"num_of_slots":2,"num_of_ieslots":2,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER",
        "scsi_firmware_revision":"0001","library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":crate::ltfs::label::ltfs_time_now(),"deposit_slots":[IE_START+1],
        "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
        "volumes":[],"drives":[{"serial":"SIMDRV0000","address":map.dt_start,"barcode":null}]});
    let publish = |robot| {
        catalog.publish_changer_inventory(
            &serial,
            route,
            claim,
            &sample,
            None,
            Some((domain, robot)),
        )
    };
    // A damaged owner index causes an error after the index clear was staged.
    let key = logical_libraries::test_ie_index(ns, &serial, IE_START);
    let owner = Uuid::new_v4();
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&key, owner.as_bytes());
    tr.commit().await.unwrap();
    assert!(publish(false).await.is_err());
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        tr.get(&key, false).await.unwrap().as_deref(),
        Some(owner.as_bytes().as_slice())
    );
    assert!(layout_at(&tr, &serial).await.unwrap().is_none());
    tr.clear(&key);
    tr.commit().await.unwrap();
    publish(false).await.unwrap();
    let first = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    assert_eq!(first["slots"].as_array().unwrap().len(), 2);
    publish(true).await.unwrap();
    let second = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    assert_eq!(first["layout_generation"], second["layout_generation"]);
    assert_eq!(second["robot_only"], false);
    // Selecting the preferred home must not conflict with a concurrent reservation elsewhere.
    let preferred = STORAGE_START + 1;
    let reservation = |addr: u16| physical_key(&serial, b'h', &addr.to_be_bytes());
    let tr = catalog.db.create_trx().unwrap();
    let inventory = library_observations::current_ie_inventory_at(&tr, ns, &serial)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        intake::select_home(&tr, ns, &serial, None, &map, &inventory, Some(preferred))
            .await
            .unwrap(),
        Some(preferred)
    );
    let racing = catalog.db.create_trx().unwrap();
    assert_eq!(
        intake::select_home(
            &racing,
            ns,
            &serial,
            None,
            &map,
            &inventory,
            Some(preferred)
        )
        .await
        .unwrap(),
        Some(preferred)
    );
    let other = catalog.db.create_trx().unwrap();
    other.set(&reservation(STORAGE_START), owner.as_bytes());
    other.commit().await.unwrap();
    tr.set(&reservation(preferred), owner.as_bytes());
    tr.commit().await.unwrap();
    racing.set(&reservation(preferred), Uuid::new_v4().as_bytes());
    assert_eq!(racing.commit().await.unwrap_err().code(), 1020);
    let cleanup = catalog.db.create_trx().unwrap();
    assert_eq!(
        intake::select_home(
            &cleanup,
            ns,
            &serial,
            None,
            &map,
            &inventory,
            Some(preferred)
        )
        .await
        .unwrap(),
        None
    );
    cleanup.clear(&reservation(STORAGE_START));
    assert_eq!(
        intake::select_home(
            &cleanup,
            ns,
            &serial,
            None,
            &map,
            &inventory,
            Some(preferred)
        )
        .await
        .unwrap(),
        Some(STORAGE_START)
    );
    cleanup.clear(&reservation(preferred));
    cleanup.commit().await.unwrap();

    let task = catalog
        .door_request_preview(
            domain,
            &serial,
            route,
            Uuid::new_v4(),
            &DoorRequest {
                request_id: Uuid::new_v4(),
                export: None,
                handoff_generation: None,
                case: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(task.target, IE_START + 1);
    assert_eq!(task.scope.ie_slots, vec![IE_START, IE_START + 1]);
    catalog.request_ie_door(route, &task).await.unwrap();
    assert!(
        catalog
            .issue_ie_door(route, claim, &task, DoorDecision::Approved, Some([1; 24]))
            .await
            .unwrap()
    );
    let task = catalog
        .ie_door_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    let cycle = crate::scsi::transport::IeDoorCycle {
        operation: task.request.request_id,
        open: false,
        changes: vec![],
        empty_generations: Default::default(),
        evidence_complete: false,
    };
    catalog
        .isolate_closed_door(route, claim, &task, &cycle, &[task.target], None)
        .await
        .unwrap();
    assert!(
        catalog
            .ie_door_work(route, &serial, claim)
            .await
            .unwrap()
            .is_none()
    );
    let view = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    let case: Uuid = serde_json::from_value(view["slots"][1]["case_id"].clone()).unwrap();
    let inspect = catalog
        .door_request_preview(
            domain,
            &serial,
            route,
            owner,
            &DoorRequest {
                request_id: Uuid::new_v4(),
                case: Some(case),
                export: None,
                handoff_generation: None,
            },
        )
        .await
        .unwrap();
    assert!(inspect.inspect_anomaly);
    assert_eq!(inspect.target, task.target);
    catalog.request_ie_door(route, &inspect).await.unwrap();
    assert!(
        catalog
            .issue_ie_door(
                route,
                claim,
                &inspect,
                DoorDecision::Approved,
                Some([2; 24])
            )
            .await
            .unwrap()
    );
    let issued = catalog
        .ie_door_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    let media = Uuid::new_v4();
    let cycle = crate::scsi::transport::IeDoorCycle {
        operation: issued.request.request_id,
        open: false,
        changes: vec![
            crate::scsi::transport::IeDoorChange {
                address: IE_START,
                barcode: "DUP".into(),
                inserted: true,
                media_identity: Some(Uuid::new_v4()),
            },
            crate::scsi::transport::IeDoorChange {
                address: task.target,
                barcode: "DUP".into(),
                inserted: false,
                media_identity: Some(media),
            },
        ],
        empty_generations: BTreeMap::from([(task.target, [3; 24])]),
        evidence_complete: true,
    };
    catalog
        .isolate_closed_door(
            route,
            claim,
            &issued,
            &cycle,
            &[IE_START],
            Some(([3; 24], None, None)),
        )
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let saved = json!(
        door::quarantine_at(&tr, &serial, task.target)
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(saved["removal_proof"]["media_identity"], json!(media));
    assert_eq!(saved["removal"], json!(issued.request.request_id));
    // The unclaimed slot stayed empty across takeover, but the controller
    // reports a new generation. Only a fresh inspection can now settle it.
    let address = task.target;
    door::isolate_after_handoff(
        &tr,
        &serial,
        address,
        layout_at(&tr, &serial).await.unwrap().unwrap().generation,
    )
    .await
    .unwrap();
    tr.commit().await.unwrap();
    let mut fresh = sample.clone();
    fresh["observed_at"] = json!(crate::ltfs::label::ltfs_time_now());
    let placements = BTreeMap::from([(address, [4; 24])]);
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &fresh, Some(&placements))
        .await
        .unwrap();
    let mut reconcile = door::RemovalReconciliation {
        request_id: Uuid::new_v4(),
        case_id: case,
        original_generation: case,
        address,
        removal_id: issued.request.request_id,
    };
    assert!(
        catalog
            .reconcile_ie_removal(domain, &serial, route, owner, &reconcile)
            .await
            .is_err()
    );
    let retry = catalog
        .door_request_preview(
            domain,
            &serial,
            route,
            owner,
            &DoorRequest {
                request_id: Uuid::new_v4(),
                case: Some(case),
                export: None,
                handoff_generation: None,
            },
        )
        .await
        .unwrap();
    assert!(!retry.permits_inspection(None));
    assert!(!retry.permits_inspection(Some([3; 24])));
    assert!(retry.permits_inspection(Some([4; 24])));
    catalog.request_ie_door(route, &retry).await.unwrap();
    assert!(
        catalog
            .issue_ie_door(route, claim, &retry, DoorDecision::Approved, Some([5; 24]))
            .await
            .unwrap()
    );
    let current = catalog
        .ie_door_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    let cycle = crate::scsi::transport::IeDoorCycle {
        operation: current.request.request_id,
        open: false,
        changes: vec![],
        empty_generations: BTreeMap::from([(current.target, [4; 24])]),
        evidence_complete: true,
    };
    fresh["observed_at"] = json!(crate::ltfs::label::ltfs_time_now());
    catalog
        .settle_ie_door(
            route,
            claim,
            &current,
            &cycle,
            &fresh,
            Some([4; 24]),
            Some(&placements),
        )
        .await
        .unwrap();
    assert!(
        catalog
            .reconcile_ie_removal(domain, &serial, route, owner, &reconcile)
            .await
            .is_err()
    );
    reconcile.removal_id = current.request.request_id;
    assert_eq!(
        catalog
            .reconcile_ie_removal(domain, &serial, route, owner, &reconcile)
            .await
            .unwrap()["status"],
        "unclaimed_slot_empty"
    );
}

#[test]
fn maintenance_does_not_accept_manual_ie_assignments() {
    let intent = json!({"version":1,"operation":Uuid::new_v4(),"release":Uuid::new_v4(),"expected_generation":null});
    serde_json::from_value::<SharedIeLayoutIntent>(intent.clone())
        .unwrap()
        .normalize()
        .unwrap();
    for field in ["slots", "logical_libraries", "exclusive_restore"] {
        let mut manual = intent.clone();
        manual[field] = if field == "exclusive_restore" {
            json!({})
        } else {
            json!([])
        };
        assert!(serde_json::from_value::<SharedIeLayoutIntent>(manual).is_err());
    }
}

impl ManagedCatalog {
    // Simulate a tape physically present in a different logical library.
    pub(crate) async fn set_reading_fixture(&self, ns: Uuid, serial: &str, volume: Option<Uuid>) {
        use crate::managed_catalog::drive_ownership::{self, Phase};
        let tr = self.db.create_trx().unwrap();
        let key = drive_ownership::owner_key(ns, serial, "SIMDRV0000");
        let mut owner = drive_ownership::current(&tr, &key).await.unwrap().unwrap();
        owner.phase = match (owner.phase, volume) {
            (Phase::Reading { .. }, None) => Phase::Idle,
            (Phase::Idle, Some(volume)) => Phase::Reading { volume },
            _ => panic!("expected an idle/reading transition"),
        };
        drive_ownership::store(&tr, &key, owner).unwrap();
        tr.commit().await.unwrap();
    }

    pub(crate) async fn pooled_drive_fixture(
        &self,
        ns: Uuid,
        serial: &str,
        logical: impl Into<Option<Uuid>>,
        pool: Uuid,
        volume: Uuid,
        mounted: bool,
    ) {
        use crate::managed_catalog::{
            control::*,
            drive_ownership::{self, Phase},
        };
        let logical = logical.into();
        let barcode = "T001L8";
        let record = PoolRecord {
            id: pool,
            library_serial: serial.into(),
            name: "return-test".into(),
            file_limit: 1,
            created_at_millis: 1,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        let member = namespace_assignment_key(ns, pool, serial, barcode);
        let tr = self.db.create_trx().unwrap();
        let key = drive_ownership::owner_key(ns, serial, "SIMDRV0000");
        let mut owner = drive_ownership::current(&tr, &key).await.unwrap().unwrap();
        if mounted {
            assert!(matches!(
                active_pools::create_pool_at(&tr, ns, logical, false, false, &record)
                    .await
                    .unwrap(),
                ActivePoolCreation::Created(_)
            ));
            tr.set(&member, &encode_namespace_assignment(serial, barcode));
            tr.set(
                &assignment_key(serial, barcode),
                &encode_assignment(ns, pool, Some(volume)),
            );
            tr.set(&barcode_key(serial, barcode), volume.as_bytes());
            tr.set(
                &placement_key(volume),
                &encode_placement(&VolumePlacement {
                    namespace: ns,
                    pool_id: pool,
                    volume_id: volume,
                    library_serial: serial.into(),
                    barcode: barcode.into(),
                }),
            );
            owner.phase = Phase::Reading { volume };
        } else {
            tr.clear(&barcode_key(serial, barcode));
            tr.clear(&placement_key(volume));
            tr.clear(&assignment_key(serial, barcode));
            tr.clear(&member);
            active_pools::discard_empty_selection_at(&tr, ns, logical, &record)
                .await
                .unwrap();
            assert!(matches!(owner.phase, Phase::Idle));
        }
        drive_ownership::store(&tr, &key, owner).unwrap();
        tr.commit().await.unwrap();
    }

    pub(crate) async fn install_recall_target_fixture(
        &self,
        serial: &str,
        ns: Uuid,
        pool: Uuid,
        volume: Uuid,
    ) {
        let tr = self.db.create_trx().unwrap();
        Self::install_recall_target(&tr, serial, ns, pool, volume);
        tr.commit().await.unwrap();
    }

    fn install_recall_target(
        tr: &foundationdb::Transaction,
        serial: &str,
        ns: Uuid,
        pool: Uuid,
        volume: Uuid,
    ) {
        use crate::managed_catalog::{VolumePlacement, control::*};
        let target = "T002L8";
        tr.set(
            &namespace_assignment_key(ns, pool, serial, target),
            &encode_namespace_assignment(serial, target),
        );
        tr.set(
            &assignment_key(serial, target),
            &encode_assignment(ns, pool, Some(volume)),
        );
        tr.set(&barcode_key(serial, target), volume.as_bytes());
        tr.set(
            &placement_key(volume),
            &encode_placement(&VolumePlacement {
                namespace: ns,
                pool_id: pool,
                volume_id: volume,
                library_serial: serial.to_owned(),
                barcode: target.into(),
            }),
        );
    }

    pub(crate) async fn request_recall_fixture(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        pool: Uuid,
        volume: Uuid,
    ) -> crate::managed_catalog::DriveRecall {
        use crate::managed_catalog::{RecallRequest, drive_ownership};
        let catalog = self;
        let ns = route.route.namespace;
        let drive = "SIMDRV0000";
        let tr = catalog.db.create_trx().unwrap();
        let key = drive_ownership::owner_key(ns, serial, drive);
        let mut owner = drive_ownership::current(&tr, &key).await.unwrap().unwrap();
        owner.densities = 1;
        drive_ownership::store(&tr, &key, owner).unwrap();
        Self::install_recall_target(&tr, serial, ns, pool, volume);
        tr.commit().await.unwrap();
        catalog
            .request_drive_recall(
                serial,
                route,
                &RecallRequest {
                    id: Uuid::new_v4(),
                    volume,
                    pool,
                    timeout: Duration::from_secs(120),
                    yield_after: None,
                    write: None,
                },
                &[drive],
            )
            .await
            .unwrap()
            .unwrap()
    }

    pub(crate) async fn drive_policy_fixture(&self, serial: &str, online: bool, blacklisted: bool) {
        use crate::managed_catalog::control::*;
        let tr = self.db.create_trx().unwrap();
        let a = Self::verified_assignment(&tr, serial, "T001L8")
            .await
            .unwrap()
            .unwrap();
        tr.set(
            &assignment_key(serial, "T001L8"),
            &encode_assignment_state(
                a.namespace,
                a.pool_id,
                a.volume_id,
                a.revision + 1,
                online,
                blacklisted,
            ),
        );
        tr.commit().await.unwrap();
    }

    pub(crate) async fn offline_drive_fixture(
        &self,
        index: crate::ltfs::volume::CommittedIndexConstruct,
    ) -> (String, Uuid, ActiveLibraryRoute, DeviceClaim) {
        use crate::managed_catalog::control::*;
        let (serial, domain, ns, route, claim) = new_physical_library(self).await;
        let volume = index.volume_uuid;
        let pool = Uuid::new_v4();
        self.mounted_home_fixture(ns, &serial, "T001L8", volume, true)
            .await;
        self.pooled_drive_fixture(ns, &serial, None, pool, volume, true)
            .await;
        let tr = self.db.create_trx().unwrap();
        let scan = VolumeScan {
            generation: index.generation,
            id: Uuid::new_v4(),
        };
        let identity = crate::ltfs::recovery::IndexSourceIdentity::new(index, Vec::new()).unwrap();
        tr.set(
            &source_key(volume, scan.id),
            &index_evidence::encode_source(&identity, 0),
        );
        tr.set(
            &ready_volume_key(volume),
            &encode_ready_volume(scan, &serial),
        );
        tr.set(
            &assignment_key(&serial, "T001L8"),
            &encode_assignment_state(ns, pool, Some(volume), 1, false, false),
        );
        tr.commit().await.unwrap();
        (serial, domain, route, claim)
    }

    pub(crate) async fn foreign_pool_fixture(
        &self,
        ns: Uuid,
        serial: &str,
        barcode: &str,
        pool: Uuid,
        foreign: Uuid,
        install: bool,
    ) {
        use crate::managed_catalog::control::*;
        let tr = self.db.create_trx().unwrap();
        let record = PoolRecord {
            id: pool,
            library_serial: serial.into(),
            name: "foreign".into(),
            file_limit: 1,
            created_at_millis: 1,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        for (key, value) in [
            (pool_key(ns, pool), encode_pool(&record)),
            (
                logical_libraries::pool_binding_key(ns, serial, pool),
                foreign.as_bytes().to_vec(),
            ),
            (
                logical_libraries::pool_membership_key(ns, serial, foreign, pool),
                vec![],
            ),
            (
                assignment_key(serial, barcode),
                encode_assignment(ns, pool, None),
            ),
            (
                namespace_assignment_key(ns, pool, serial, barcode),
                encode_namespace_assignment(serial, barcode),
            ),
        ] {
            if install {
                assert!(tr.get(&key, false).await.unwrap().is_none());
                tr.set(&key, &value);
            } else {
                tr.clear(&key);
            }
        }
        tr.commit().await.unwrap();
    }
}

impl ManagedCatalog {
    // The gateway fixture pauses the actor while this competing MOVE owns
    // the library gate. Remove only the exact record installed by the test.
    pub(crate) async fn reserve_return_homes_fixture(&self, serial: &str, reserve: bool) {
        let tr = self.db.create_trx().unwrap();
        for address in [STORAGE_START + 2, STORAGE_START + 3] {
            let key = physical_key(serial, b'h', &address.to_be_bytes());
            let value = tr.get(&key, false).await.unwrap();
            if reserve {
                assert!(value.is_none());
                tr.set(&key, b"test reservation");
            } else {
                assert_eq!(&value.unwrap()[..], b"test reservation");
                tr.clear(&key);
            }
        }
        tr.commit().await.unwrap();
    }

    pub(crate) async fn ordinary_move_fixture(
        &self,
        ns: Uuid,
        serial: &str,
        operation: Uuid,
        install: bool,
    ) {
        let tr = self.db.create_trx().unwrap();
        let key = native_device::library_gate(ns, serial);
        let gate =
            json!({"version":1,"operation":operation,"request":{"change":{"kind":"media-move"}}});
        let current = read::<Value>(&tr, &key).await.unwrap();
        if install {
            assert!(current.is_none());
            write(&tr, &key, &gate).unwrap();
        } else {
            assert_eq!(current, Some(gate));
            tr.clear(&key);
        }
        tr.commit().await.unwrap();
    }
}

impl ManagedCatalog {
    pub(crate) async fn invalidate_shared_sample_fixture(&self, ns: Uuid, serial: &str) {
        let tr = self.db.create_trx().unwrap();
        library_observations::invalidate_element_placements(&tr, ns, serial);
        tr.commit().await.unwrap();
    }

    pub(crate) async fn arm_return_fixture(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        domain: Uuid,
    ) {
        let ExportWork::Waiting(jobs) = self
            .shared_export_work(serial, route, claim, domain)
            .await
            .unwrap()
        else {
            panic!("缺少收回队列")
        };
        match &jobs[0] {
            QueuedMove::Intake { order, operation } => {
                self.try_arm_queued_return(route, serial, claim, *order, *operation)
                    .await
                    .unwrap()
                    .unwrap();
            }
            QueuedMove::Export(job) => {
                let tr = self.db.create_trx().unwrap();
                let original = export_at_address(&tr, serial, IE_START)
                    .await
                    .unwrap()
                    .unwrap();
                self.arm_shared_export(route, claim, job, Ok(&original.binding.plan))
                    .await
                    .unwrap()
                    .unwrap();
            }
            _ => panic!("收回项必须位于队首"),
        }
    }

    pub(crate) async fn conflict_export_home_fixture(
        &self,
        serial: &str,
        address: u16,
        native: Option<Uuid>,
    ) {
        let tr = self.db.create_trx().unwrap();
        if let Some(ns) = native {
            let label = "NEXT01L8";
            let home = json!({"version":1,"namespace":ns,"library":serial,"barcode":label,"pool":null,
                "volume":null,"home":address-1,"epoch":1,"operation":Uuid::new_v4(),"fingerprint":"0".repeat(64)});
            write(&tr, &native_device::home_key(ns, serial, label), &home).unwrap();
        } else {
            write(
                &tr,
                &physical_key(serial, b'K', &address.to_be_bytes()),
                &"OTHER1L8",
            )
            .unwrap();
        }
        tr.commit().await.unwrap();
    }
    pub(crate) async fn two_slot_pickup_fixture(
        &self,
        sim: &SimLibrary,
        principal: Uuid,
        operation: Uuid,
        robot_only: bool,
    ) -> (String, Uuid, ActiveLibraryRoute, DeviceClaim) {
        let (serial, domain, ns, route, claim) = new_physical_library(self).await;
        sim.enable_changer_pr();
        sim.insert_cartridge(SimCartridge::blank("TAKE01L8", 1 << 20), 0)
            .unwrap();
        let device = sim.changer_as(u32::from(claim.node));
        crate::scsi::reservation::fence(&device, claim.reservation()).unwrap();
        let mut robot = MediumChanger::new(&device);
        let map = robot.load_address_map().unwrap().clone();
        let layout = SharedIeLayout {
            robot_only,
            generation: Uuid::new_v4(),
            slots: BTreeSet::from([IE_START, IE_START + 1]),
        };
        let tr = self.db.create_trx().unwrap();
        install_layout_at(&tr, &serial, &layout).await.unwrap();
        let export = SharedExport {
            namespace: ns,
            operation,
            principal,
            logical_library: None,
            layout: layout.generation,
            plan: MovePlan {
                version: 1,
                barcode: "TAKE01L8".into(),
                captured_at: crate::ltfs::label::ltfs_time_now(),
                map,
                source: MoveLocation {
                    address: STORAGE_START,
                    kind: MoveLocationKind::Storage,
                    drive_serial: None,
                },
                destination: MoveLocation {
                    address: IE_START,
                    kind: MoveLocationKind::ImportExport,
                    drive_serial: None,
                },
                home_address: Some(STORAGE_START),
            },
        };
        let _lock = sim.lock_ie_station().unwrap();
        let before = SharedIeObservation::capture(&device, IE_START, STORAGE_START).unwrap();
        reserve_export_at(&tr, &serial, &export, &before)
            .await
            .unwrap();
        let command = Uuid::new_v4();
        begin_export_at(&tr, &serial, &export, command, &before)
            .await
            .unwrap();
        robot.move_medium_once(STORAGE_START, IE_START).unwrap();
        let after = SharedIeObservation::capture(&device, IE_START, STORAGE_START).unwrap();
        confirm_export_at(
            &tr,
            &serial,
            &export,
            command,
            after.target_identity,
            &after,
        )
        .await
        .unwrap();
        if !robot_only {
            begin_pickup_wait(&tr, &serial, &export, 123456)
                .await
                .unwrap();
        }
        history::record(&tr, &serial, &export).await.unwrap();
        tr.commit().await.unwrap();
        (serial, domain, route, claim)
    }
}
