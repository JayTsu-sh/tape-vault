use super::*;
use crate::client::fdb::FdbClient;
use crate::daemon::{catalog_http, http::HttpContext, permission::Phase};
use crate::managed_catalog::{ManagedCatalog, verify_native_barriers};
use crate::scsi::sim::{Fault, FaultAction, SimCartridge, SimLibrary};
use serde_json::{Value, json};
use std::sync::{Mutex, atomic::AtomicBool, mpsc};
use uuid::Uuid;

#[path = "executor_drive_handoff_tests.rs"]
mod drive_handoff;
#[path = "executor_drive_replica_write_tests.rs"]
mod drive_replica_write;

#[test]
fn reload_transport_error_cannot_authorize_registration_cleanup() {
    let sim = SimLibrary::new(1, 3, 0);
    let drive = sim.drive_as(0, 2);
    drive.inject(Fault {
        opcode: cdb::opcode::PERSISTENT_RESERVE_OUT,
        action: FaultAction::HostError(3),
        after: 1,
        remaining: 1,
    });
    let key = ReservationKey::new(2, 10);
    let error = reservation::reserve_for_reload(&drive, key).unwrap_err();
    assert!(matches!(error, TapeError::ScsiHost(3)));
    assert!(
        reservation::read_handoff_status(&drive)
            .unwrap()
            .keys
            .contains(&key.0)
    );
}

fn wait_phase(client: &FdbClient, serial: &str, ns: Uuid, id: Uuid, phase: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let value = client
            .library_handoff_status(serial, ns, id)
            .unwrap()
            .unwrap();
        if value["phase"] == phase {
            return value;
        }
        assert!(Instant::now() < deadline, "等待 {phase}，最后回执 {value}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；设备均为 SimLibrary"]
async fn logical_activation_requires_original_release_and_stable_inventory() {
    use crate::logical_library::{CreateLogicalLibrary, LogicalLibraryResources};
    use crate::managed_catalog::{
        ActivePoolCreation, LibraryHandoffPhase, LogicalLibraryCreation, PoolPolicy, PoolRecord,
    };
    struct Devices<'a>(&'a str, SimLibrary);
    impl DeviceProvider for Devices<'_> {
        fn open_all(&self) -> Result<Vec<ManagedDevice>> {
            Ok(vec![
                ManagedDevice {
                    name: "changer".into(),
                    serial: self.0.into(),
                    kind: DeviceKind::Changer,
                    dev: Box::new(self.1.changer_as(1)),
                },
                ManagedDevice {
                    name: "drive".into(),
                    serial: "SIMDRV0000".into(),
                    kind: DeviceKind::Drive,
                    dev: Box::new(self.1.drive_as(0, 1)),
                },
            ])
        }
    }

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = format!("ACTIVATE-{ns}");
    let challenge = Uuid::new_v4();
    let barriers: Vec<_> = (1..=3).map(|id| json!({"version":1,"library_serial":serial,
        "challenge":challenge,"node_id":id,"term":7,"leader":2,"role":if id==2 {"Leader"} else {"Follower"},
        "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
        "applied_index":92,"executor_absent":true,"catalog_pending":false,"shutting_down":false,"catalog_empty":true})).collect();
    let route = catalog
        .initialize_native_library(
            ns,
            &verify_native_barriers(&serial, challenge, &barriers).unwrap(),
        )
        .await
        .unwrap();
    catalog
        .enable_library_handoff_offline(&serial, ns)
        .await
        .unwrap();
    let epoch = route.initial_owner_epoch;
    let pool = PoolRecord {
        id: Uuid::new_v4(),
        library_serial: serial.clone(),
        name: "original".into(),
        file_limit: 100,
        created_at_millis: 1,
        revision: 1,
        policy: PoolPolicy::default(),
    };
    assert_eq!(
        catalog
            .create_admin_pool(&serial, route, epoch, None, &pool)
            .await
            .unwrap(),
        ActivePoolCreation::Created(pool.clone())
    );
    let sim = SimLibrary::new(1, 4, 1);
    sim.enable_changer_pr();
    sim.insert_cartridge(SimCartridge::blank("ORIGN0L8", 1 << 20), 0)
        .unwrap();
    let provider = Devices(&serial, sim);
    let devices = provider.open_all().unwrap();
    let saved_inventory = management::observe_devices(&devices, 2, epoch).unwrap();
    let storage_start = saved_inventory["slot_layout"]["storage_start"]
        .as_u64()
        .unwrap() as u16;
    catalog
        .record_active_library_inventory(&serial, route, epoch, &saved_inventory)
        .await
        .unwrap();
    drop(devices);
    let before_activation = catalog
        .create_logical_library(
            &serial,
            route,
            Some(epoch),
            CreateLogicalLibrary {
                version: 1,
                id: Uuid::new_v4(),
                name: "premature".into(),
                resources: LogicalLibraryResources {
                    drives: vec![],
                    storage_slots: vec![storage_start + 1],
                    ie_slots: vec![],
                },
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(before_activation, LogicalLibraryCreation::Conflict(detail) if detail.contains("离线启用")),
        "{before_activation:?}"
    );
    let operation = Uuid::new_v4();
    let release = LibraryHandoff {
        library_serial: serial.clone(),
        namespace: ns,
        operation: Uuid::new_v4(),
        release: None,
        phase: LibraryHandoffPhase::Releasing,
        release_key: ReservationKey::new(2, epoch).0,
        release_retry_used: false,
        attempt_key: None,
        owner_epoch: epoch,
        devices: vec![serial.clone(), "SIMDRV0000".into()],
        detail: None,
    };
    let activate = |expected| {
        activate_logical_library_offline(
            &catalog,
            &serial,
            ns,
            operation,
            release.operation,
            expected,
            &provider,
        )
    };
    let blocked = activate(None).await.unwrap();
    assert_eq!(blocked["pools"][0]["id"], json!(pool.id));
    assert_eq!(blocked["inventory_provenance"], "persisted_observation");
    assert_eq!(blocked["resources"]["drives"], json!(["SIMDRV0000"]));
    assert!(!blocked["blocking_reasons"].as_array().unwrap().is_empty());
    assert!(blocked["plan_sha256"].is_null());
    catalog
        .begin_library_handoff(&release, route)
        .await
        .unwrap();
    let mut released = release.clone();
    released.phase = LibraryHandoffPhase::Released;
    catalog
        .update_library_handoff(route, &release, &released)
        .await
        .unwrap();
    let external = provider.1.drive_as(0, 3);
    let external_key = ReservationKey(0x1234);
    reservation::reserve_for_reload(&external, external_key).unwrap();
    let blocked = activate(None).await.unwrap();
    assert_eq!(blocked["pools"][0]["id"], json!(pool.id));
    assert!(blocked["plan_sha256"].is_null());
    reservation::clear_reload_registration(&external, external_key).unwrap();

    let preview = activate(None).await.unwrap();
    assert_eq!(preview["status"], "preview");
    assert_eq!(preview["pools"][0]["id"], json!(pool.id));
    assert_eq!(
        preview["logical_library"]["resources"]["drives"],
        json!(["SIMDRV0000"])
    );
    assert!(
        catalog
            .logical_library_activation_receipt(&serial, route, operation)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .require_logical_pool_scope(&serial, route, pool.id, Some(operation))
            .await
            .is_err()
    );
    let plan = preview["plan_sha256"].as_str().unwrap();
    provider
        .1
        .insert_cartridge(SimCartridge::blank("NEW000L8", 1 << 20), 2)
        .unwrap();
    assert!(activate(Some(plan)).await.is_err());
    assert!(
        catalog
            .logical_library_activation_receipt(&serial, route, operation)
            .await
            .unwrap()
            .is_none()
    );
    let preview = activate(None).await.unwrap();
    let plan = preview["plan_sha256"].as_str().unwrap();
    let enabled = activate(Some(plan)).await.unwrap();
    assert_eq!(enabled["status"], "enabled");
    assert_eq!(activate(Some(plan)).await.unwrap(), enabled);
    assert_eq!(
        catalog
            .logical_library_activation_receipt(&serial, route, operation)
            .await
            .unwrap(),
        Some(enabled)
    );
    assert!(
        catalog
            .require_logical_pool_scope(&serial, route, pool.id, None)
            .await
            .is_err()
    );
    catalog
        .require_logical_pool_scope(&serial, route, pool.id, Some(operation))
        .await
        .unwrap();
    assert_eq!(
        catalog
            .admin_pool(&serial, route, Some(operation), "original")
            .await
            .unwrap(),
        Some(pool.clone())
    );
    assert_eq!(
        catalog
            .library_handoff(&serial, route, Some(release.operation))
            .await
            .unwrap(),
        Some(released)
    );
    assert_eq!(
        catalog.active_library_route(&serial).await.unwrap(),
        Some(route)
    );
}
