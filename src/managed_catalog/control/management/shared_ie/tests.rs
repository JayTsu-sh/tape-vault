use super::*;
use std::time::Duration;

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
async fn mounted_home_requires_matching_pool_even_for_the_same_volume() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, _, ns, _, _) = new_physical_library(&catalog).await;
    let volume = Uuid::new_v4();
    let pool = Uuid::new_v4();
    let barcode = "T001L8";
    let map = catalog
        .mounted_home_fixture(ns, &serial, &format!("DRV-{serial}"), barcode, volume, true)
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
#[ignore = "需要独立 FDB_TEST_CLUSTER"]
async fn recall_eviction_requires_original_home_through_admission() {
    use crate::managed_catalog::{RecallCandidate, RecallCandidateKind, RecallPhase};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, _, ns, route, claim) = new_physical_library(&catalog).await;
    let old = Uuid::new_v4();
    let pool = Uuid::new_v4();
    let drive = &format!("DRV-{serial}");
    let map = catalog
        .mounted_home_fixture(ns, &serial, drive, "T001L8", old, true)
        .await;
    catalog
        .pooled_drive_fixture(ns, &serial, None, pool, old, true)
        .await;
    let (recall, waiter) = catalog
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
    assert_eq!(
        catalog
            .pending_drive_recall(&serial, route)
            .await
            .unwrap()
            .unwrap()
            .id,
        recall.id
    );
    catalog
        .release_read_recall_waiter(&serial, route, recall.id, waiter)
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

#[tokio::test]
#[ignore = "需要独立 FDB_TEST_CLUSTER"]
async fn recall_turn_yields_to_another_volume_and_a_queued_move() {
    use crate::managed_catalog::RecallRequest;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, _, ns, route, claim) = new_physical_library(&catalog).await;
    let (old, a, b, pool) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let drive = format!("DRV-{serial}");
    catalog
        .mounted_home_fixture(ns, &serial, &drive, "T001L8", old, true)
        .await;
    catalog
        .pooled_drive_fixture(ns, &serial, None, pool, old, true)
        .await;
    let (original, first) = catalog
        .request_recall_fixture(&serial, route, pool, a)
        .await;
    let tr = catalog.db.create_trx().unwrap();
    ManagedCatalog::install_recall_target(&tr, &serial, ns, pool, b, "T003L8");
    tr.commit().await.unwrap();

    let request = |volume| RecallRequest {
        id: Uuid::new_v4(),
        volume,
        pool,
        timeout: Duration::from_secs(120),
        yield_after: None,
        write: None,
    };
    let a_follower = request(a);
    let b_reader = request(b);
    let poll = async |r: &RecallRequest| {
        catalog
            .request_drive_recall(&serial, route, r, &[drive.as_str()])
            .await
            .unwrap()
    };
    assert_eq!(poll(&a_follower).await.as_ref(), Some(&original));
    catalog
        .release_read_recall_waiter(&serial, route, original.id, first)
        .await
        .unwrap();
    assert_eq!(poll(&b_reader).await.as_ref(), Some(&original));

    let update = async |recall: &crate::managed_catalog::DriveRecall, elapsed| {
        catalog
            .update_drive_recall_wait(&serial, route, claim, recall.clone(), elapsed)
            .await
            .unwrap()
    };
    assert_eq!(
        update(&original, Duration::from_secs(119)).await.as_ref(),
        Some(&original)
    );
    assert!(update(&original, Duration::from_secs(120)).await.is_none());
    assert!(
        poll(&a_follower).await.is_none(),
        "原卷不得在先到的异卷前取得下一轮"
    );
    let b_turn = poll(&b_reader).await.unwrap();
    assert_eq!(b_turn.volume, b);
    assert_ne!(b_turn.id, original.id);
    catalog
        .release_read_recall_waiter(&serial, route, b_turn.id, b_reader.id)
        .await
        .unwrap();

    let a_turn = poll(&a_follower).await.unwrap();
    assert_eq!(a_turn.volume, a);
    assert_ne!(a_turn.id, original.id);
    let move_request = ManagementRequest::parse(json!({
        "version":1,"library":serial,"namespace":ns,"epoch":1,"operation":Uuid::new_v4(),
        "change":{"kind":"media-move","pool":pool,"volume":old,"revision":1,
                  "barcode":"T001L8","destination":"homeslot"}
    }))
    .unwrap();
    let queued = catalog
        .admit_changer_move(&serial, route, &move_request)
        .await
        .unwrap();
    assert_eq!(queued["status"], "queued");
    assert!(
        catalog
            .next_changer_move(&serial, route, claim)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(poll(&a_follower).await.as_ref(), Some(&a_turn));
    assert!(update(&a_turn, Duration::from_secs(120)).await.is_none());
    assert!(
        poll(&a_follower).await.is_none(),
        "已排队的显式 MOVE 应先获得准入机会"
    );
    let next = catalog
        .next_changer_move(&serial, route, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.request.operation(), move_request.operation());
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

pub(super) async fn new_physical_library(
    catalog: &ManagedCatalog,
) -> (String, Uuid, Uuid, ActiveLibraryRoute, DeviceClaim) {
    physical_library_in(catalog, Uuid::new_v4()).await
}

pub(super) async fn physical_library_in(
    catalog: &ManagedCatalog,
    domain: Uuid,
) -> (String, Uuid, Uuid, ActiveLibraryRoute, DeviceClaim) {
    let serial = format!("DIRECT-{}", Uuid::new_v4());
    let ns = Uuid::new_v4();
    let drive = format!("DRV-{serial}");
    let route = catalog
        .init_test_physical_drive_route(&serial, ns, &drive)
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
        .fence_test_changer(&serial, route, claim)
        .await
        .unwrap();
    (serial, domain, ns, route, claim)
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
        let key = drive_ownership::owner_key(ns, serial, &format!("DRV-{serial}"));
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

    pub(in crate::managed_catalog::control::management) async fn offline_export_fixture(
        &self,
        tr: &foundationdb::Transaction,
        serial: &str,
        ns: Uuid,
        pool: Uuid,
        volume: Uuid,
        barcode: &str,
    ) {
        use crate::managed_catalog::control::*;
        self.fixture_release_index(
            serial,
            crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: volume,
                generation: 1,
                location: crate::ltfs::index::IndexLocation {
                    partition: 'b',
                    start_block: 5,
                },
                sha256: [7; 32],
                incremental: false,
            },
        )
        .await;
        let record = PoolRecord {
            id: pool,
            library_serial: serial.into(),
            name: "export-checkpoint".into(),
            file_limit: 1,
            created_at_millis: 1,
            policy: PoolPolicy::default(),
            revision: 1,
        };
        assert!(matches!(
            active_pools::create_pool_at(tr, ns, None, false, false, &record)
                .await
                .unwrap(),
            ActivePoolCreation::Created(_)
        ));
        Self::install_recall_target(tr, serial, ns, pool, volume, barcode);
        tr.set(
            &assignment_key(serial, barcode),
            &encode_assignment_state(ns, pool, Some(volume), 1, false, false),
        );
        // This import supplies a DP identity, not an IP proof.
        let operation = Uuid::new_v4();
        assert!(matches!(
            unload::prepare_at(tr, serial, volume, operation, None).await,
            Err(CatalogError::Incomplete)
        ));
        assert!(matches!(
            unload::require_export_at(tr, ns, serial, volume).await,
            Err(CatalogError::Incomplete)
        ));
        let (_, index) = active_volume::observed_at(tr, serial, volume)
            .await
            .unwrap();
        unload::prepare_at(tr, serial, volume, operation, Some(index))
            .await
            .unwrap();
        unload::confirm_at(tr, volume, Uuid::new_v4(), UnloadEvidence::CommandGood)
            .await
            .unwrap();
        assert_eq!(unload::fixture_confirmed(tr, volume).await, None);
        assert!(matches!(
            unload::require_export_at(tr, ns, serial, volume).await,
            Err(CatalogError::PoolBusy)
        ));
        unload::confirm_at(tr, volume, operation, UnloadEvidence::CommandGood)
            .await
            .unwrap();
        assert_eq!(unload::fixture_confirmed(tr, volume).await, Some(operation));
    }

    fn install_recall_target(
        tr: &foundationdb::Transaction,
        serial: &str,
        ns: Uuid,
        pool: Uuid,
        volume: Uuid,
        target: &str,
    ) {
        use crate::managed_catalog::{VolumePlacement, control::*};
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
    ) -> (crate::managed_catalog::DriveRecall, Uuid) {
        use crate::managed_catalog::{RecallRequest, drive_ownership};
        let catalog = self;
        let ns = route.route.namespace;
        let drive = &format!("DRV-{serial}");
        let tr = catalog.db.create_trx().unwrap();
        let key = drive_ownership::owner_key(ns, serial, drive);
        let mut owner = drive_ownership::current(&tr, &key).await.unwrap().unwrap();
        owner.densities = 1;
        drive_ownership::store(&tr, &key, owner).unwrap();
        Self::install_recall_target(&tr, serial, ns, pool, volume, "T002L8");
        tr.commit().await.unwrap();
        let waiter = Uuid::new_v4();
        let recall = catalog
            .request_drive_recall(
                serial,
                route,
                &RecallRequest {
                    id: waiter,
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
            .unwrap();
        (recall, waiter)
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
}

#[test]
fn robot_rejects_same_barcode_on_a_different_cartridge() {
    let device = crate::daemon::drive::offline_return::Response::medium(None);
    let capture = |identity| SharedIeObservation {
        device: &device,
        robot_only: true,
        inventory_revision: Some([1; 24]),
        map: ElementAddressMap {
            transport_start: 0,
            transport_count: 1,
            storage_start: 1001,
            storage_count: 1,
            ie_start: 101,
            ie_count: 1,
            dt_start: 1,
            dt_count: 1,
        },
        address: 101,
        continuity: Some([2; 24]),
        source_address: 1001,
        source_placement: Some([3; 24]),
        target_placement: None,
        source_identity: identity,
        target_identity: None,
        elements: vec![],
    };
    let id = Uuid::new_v4();
    let before = capture(Some(id));
    assert!(before.same_move_evidence(&capture(Some(id))));
    assert!(!before.same_move_evidence(&capture(Some(Uuid::new_v4()))));
    assert!(!before.same_move_evidence(&capture(None)));
}

impl ManagedCatalog {
    pub(crate) async fn seed_completed_shared_ie_receipts(
        &self,
        serial: &str,
        ns: Uuid,
        domain: Uuid,
        operator: Uuid,
    ) -> (Uuid, Uuid) {
        use crate::changer::element::ElementAddressMap;

        let door_id = Uuid::new_v4();
        let intake_id = Uuid::new_v4();
        let layout = Uuid::new_v4();
        let claim = DeviceClaim { node: 1, round: 10 };
        let door: door::DoorTask = serde_json::from_value(json!({
            "version":3, "request":{"request_id":door_id},
            "domain":domain, "namespace":ns, "principal":operator,
            "scope":{"library_serial":serial, "lock_domain":"test", "ie_slots":[101]},
            "claim":claim, "target":101, "layout":layout, "phase":"closed", "result":"closed"
        }))
        .unwrap();
        let map = ElementAddressMap {
            transport_start: 0,
            transport_count: 1,
            storage_start: 1001,
            storage_count: 4,
            ie_start: 101,
            ie_count: 1,
            dt_start: 1,
            dt_count: 1,
        };
        let intake: intake::IntakeTask = serde_json::from_value(json!({
            "version":4, "request":{"request_id":intake_id},
            "scope":{"library_serial":serial}, "principal":operator,
            "plan":{"version":1,"barcode":"T001L8","captured_at":chrono::Utc::now().to_rfc3339(),
                "map":map,"source":{"address":101,"kind":"import_export"},
                "destination":{"address":1001,"kind":"storage"},"home_address":1001},
            "placement":vec![0; 24], "phase":{"phase":"succeeded"}, "claim":claim,
            "domain":domain, "namespace":ns, "layout":layout, "deposit":door_id, "first_intake":true
        }))
        .unwrap();
        let tr = self.db.create_trx().unwrap();
        write(&tr, &physical_key(serial, b'D', door_id.as_bytes()), &door).unwrap();
        intake::save(&tr, &intake).unwrap();
        tr.commit().await.unwrap();
        (door_id, intake_id)
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用固定库存样本"]
async fn discovery_rejects_oversized_shared_ie_range_without_partial_layout() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, _, route, claim) = new_physical_library(&catalog).await;
    for count in [257, 256, 257] {
        let before = catalog
            .shared_ie_physical_view(&serial, route, domain)
            .await
            .unwrap();
        let previous = catalog
            .active_library_inventory(&serial, route)
            .await
            .unwrap();
        let map = ElementAddressMap {
            transport_start: 0,
            transport_count: 1,
            storage_start: 1001,
            storage_count: 2,
            ie_start: 101,
            ie_count: count,
            dt_start: 1,
            dt_count: 1,
        };
        let sample = json!({"num_of_slots":2,"num_of_ieslots":count,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
            "library_serial":serial,"owner":claim.node,"round":claim.round,"observed_at":chrono::Utc::now().to_rfc3339(),
            "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
            "volumes":[],"drives":[{"serial":format!("DRV-{serial}"),"address":map.dt_start,"barcode":null}]});
        let result = catalog
            .publish_changer_inventory(
                &serial,
                route,
                claim,
                &sample,
                &[],
                None,
                Some((domain, true)),
            )
            .await;
        let view = catalog
            .shared_ie_physical_view(&serial, route, domain)
            .await
            .unwrap();
        if count == 257 {
            assert_eq!(view["layout_generation"], before["layout_generation"]);
            assert_eq!(view["slots"], before["slots"]);
            assert_eq!(
                catalog
                    .active_library_inventory(&serial, route)
                    .await
                    .unwrap(),
                previous
            );
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("共享 I/E") && error.contains("256"),
                "{error}"
            );
        } else {
            result.unwrap();
            assert_eq!(view["slots"].as_array().unwrap().len(), 256);
            assert_eq!(view["slots"][255]["address"], 356);
        }
    }

    let tr = catalog.db.create_trx().unwrap();
    let layout = layout_at(&tr, &serial).await.unwrap().unwrap();
    let mut deposits = BTreeMap::new();
    for &address in &layout.slots {
        let deposit = door::Deposit {
            generation: Uuid::new_v4(),
            layout: layout.generation,
            barcode: format!("T{address:03}L8"),
            placement: [1; 24],
            quarantined: false,
            media_identity: Some(Uuid::new_v4()),
        };
        write(&tr, &door::deposit_key(&serial, address), &deposit).unwrap();
        deposits.insert(address, deposit);
    }
    let case = door::isolate(&tr, &serial, 356, layout.generation)
        .await
        .unwrap();
    tr.commit().await.unwrap();

    let view = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap();
    let slots = view["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 256);
    for (slot, (address, deposit)) in slots.iter().zip(&deposits) {
        assert_eq!(slot["address"], *address);
        assert_eq!(slot["reservation"]["generation"], json!(deposit.generation));
        assert_eq!(slot["reservation"]["barcode"], deposit.barcode);
        if *address == 356 {
            assert_eq!(slot["case_id"], json!(case));
            assert_eq!(slot["reservation"]["state"], "needs_reconciliation");
        } else {
            assert_eq!(slot["case_id"], Value::Null);
            assert_eq!(slot["reservation"]["state"], "pending_claim");
        }
    }
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&door::deposit_key(&serial, 356), b"invalid");
    tr.commit().await.unwrap();
    let error = catalog
        .shared_ie_physical_view(&serial, route, domain)
        .await
        .unwrap_err();
    assert!(matches!(error.domain(), CatalogError::Corrupt(_)));
}
