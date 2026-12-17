use super::*;
use crate::client::fdb::management::ManagementIntent;
use crate::daemon::{changer, drive};
use crate::managed_catalog::{
    ChangerRescanSample, DeviceClaim, LibraryHandoffPhase, ManagementRequest,
};
use crate::scsi::{device::ScsiResult, sim::SimTransport};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Devices {
    serial: String,
    library: SimLibrary,
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟逐设备离线交还核验"]
async fn offline_release_verifies_the_original_device_scope() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("SPLIT-OFFLINE-{ns}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, ns, &["SIMDRV0000", "SIMDRV0001"])
        .await
        .unwrap();
    let library = SimLibrary::new(2, 4, 1);
    library.enable_changer_pr();
    let devices = Devices {
        serial: serial.clone(),
        library: library.clone(),
    };
    let drive = library.drive_as(0, 1);
    let key = ReservationKey::new(1, 1);
    reservation::fence(&drive, key).unwrap();
    let operation = Uuid::new_v4();
    let release = catalog
        .begin_drive_ha_release(&serial, route, operation)
        .await
        .unwrap();
    assert!(
        verify_library_release_offline(&catalog, &serial, ns, operation, &devices)
            .await
            .is_err()
    );
    assert_eq!(
        catalog.library_handoff(&serial, route, None).await.unwrap(),
        Some(release)
    );
    assert_eq!(
        reservation::read_handoff_status(&drive).unwrap().keys,
        [key.0]
    );

    reservation::release_and_unregister(&drive, key).unwrap();
    let completed = verify_library_release_offline(&catalog, &serial, ns, operation, &devices)
        .await
        .unwrap();
    assert_eq!(completed.phase, LibraryHandoffPhase::Released);
    assert_eq!(
        verify_library_release_offline(&catalog, &serial, ns, operation, &devices)
            .await
            .unwrap(),
        completed,
    );
    let reload = Uuid::new_v4();
    catalog
        .begin_library_acquire(&serial, route, reload, operation)
        .await
        .unwrap();
    let configured = completed.devices;
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let original = DeviceClaim { node: 1, round: 10 };
    let calls = Arc::new(AtomicUsize::new(0));
    let uncertain = LostReserveReply {
        inner: library.drive_as(0, 1),
        calls: calls.clone(),
        apply: false,
    };
    assert!(
        crate::daemon::device_handoff::fence_acquire(&control, "SIMDRV0000", &uncertain, original)
            .await
            .is_err()
    );
    let blocked = catalog
        .library_handoff(&serial, route, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blocked.phase, LibraryHandoffPhase::Blocked);
    assert!(blocked.detail.unwrap().contains("SIMDRV0000"));
    let status = reservation::read_handoff_status(&drive).unwrap();
    assert_eq!(status.keys, [original.reservation().0]);
    assert_eq!(status.holder, None);
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(
        verify_library_acquire_offline(&catalog, &serial, ns, reload, &configured, &devices)
            .await
            .is_err()
    );
    reservation::clear_reload_registration(&drive, original.reservation()).unwrap();
    assert!(
        verify_library_acquire_offline(
            &catalog,
            &serial,
            ns,
            Uuid::new_v4(),
            &configured,
            &devices
        )
        .await
        .is_err()
    );
    let reopened =
        verify_library_acquire_offline(&catalog, &serial, ns, reload, &configured, &devices)
            .await
            .unwrap();
    assert_eq!(reopened.phase, LibraryHandoffPhase::Acquiring);
    assert_eq!(reopened.release, Some(operation));
    assert_eq!(reopened.operation, reload);
    assert_eq!(reopened.detail, None);
    let successor = DeviceClaim { node: 2, round: 11 };
    let other = library.drive_as(0, 2);
    assert_eq!(
        crate::daemon::device_handoff::fence_acquire(&control, "SIMDRV0000", &other, successor)
            .await
            .unwrap(),
        Some(reload)
    );
    reservation::verify_holder(&other, successor.reservation()).unwrap();

    // A registered predecessor alone cannot prove the latest issued actor
    // has finished its PR OUT. Preserve that actor's claim after another loss.
    let stalled = DeviceClaim { node: 3, round: 12 };
    assert!(
        catalog
            .issue_device_acquire(
                &serial,
                route,
                "SIMDRV0000",
                reload,
                stalled,
                Some(successor)
            )
            .await
            .unwrap()
    );
    let next = DeviceClaim { node: 1, round: 13 };
    assert!(
        crate::daemon::device_handoff::fence_acquire(&control, "SIMDRV0000", &drive, next)
            .await
            .is_err()
    );
    assert_eq!(
        reservation::read_handoff_status(&drive).unwrap().keys,
        [successor.reservation().0]
    );
    let refused = catalog
        .library_handoff(&serial, route, None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        refused
            .detail
            .unwrap()
            .contains(&format!("{:016x}", stalled.reservation().0))
    );

    struct NeverOpen;
    impl DeviceProvider for NeverOpen {
        fn open_all(&self) -> Result<Vec<ManagedDevice>> {
            panic!("设备范围不符时不得尝试打开设备")
        }
    }
    let mut wrong_scope = configured.clone();
    wrong_scope.push("EXTRA".into());
    assert!(
        verify_library_acquire_offline(&catalog, &serial, ns, reload, &wrong_scope, &NeverOpen)
            .await
            .is_err()
    );
}

impl DeviceProvider for Devices {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        let mut devices = vec![ManagedDevice {
            name: self.serial.clone(),
            serial: self.serial.clone(),
            kind: DeviceKind::Changer,
            dev: Box::new(self.library.changer_as(1)),
        }];
        for index in 0..2 {
            let serial = format!("SIMDRV{index:04}");
            devices.push(ManagedDevice {
                name: serial.clone(),
                serial,
                kind: DeviceKind::Drive,
                dev: Box::new(self.library.drive_as(index, 1)),
            });
        }
        Ok(devices)
    }
}

#[derive(Default)]
struct ReleaseFault {
    count: AtomicUsize,
    armed: AtomicBool,
    applied: AtomicBool,
    return_reply: AtomicBool,
    unloads: AtomicUsize,
}

struct LostReleaseReply {
    inner: SimTransport,
    fault: Arc<ReleaseFault>,
    index: usize,
}

struct FaultyInventory {
    inner: SimTransport,
    fail_scan: Arc<AtomicBool>,
    hold_scan: Arc<AtomicBool>,
    scan_entered: mpsc::Sender<()>,
    moves: Arc<AtomicUsize>,
}

impl ScsiTransport for FaultyInventory {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        if cdb[0] == crate::scsi::cdb::opcode::MOVE_MEDIUM
            && self.moves.fetch_add(1, Ordering::AcqRel) == 0
        {
            self.inner.execute_no_data(cdb, timeout)?;
            return Err(TapeError::ScsiHost(3));
        }
        self.inner.execute_no_data(cdb, timeout)
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        if cdb[0] == crate::scsi::cdb::opcode::READ_ELEMENT_STATUS {
            if self.fail_scan.load(Ordering::Acquire) {
                let _ = self.scan_entered.send(());
                return Err(TapeError::ScsiHost(3));
            }
            if self.hold_scan.load(Ordering::Acquire) {
                let _ = self.scan_entered.send(());
                let deadline = Instant::now() + Duration::from_secs(15);
                while self.hold_scan.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "模拟重扫未解除暂停");
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
        self.inner.execute_read(cdb, buf, timeout)
    }
    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_write(cdb, buf, timeout)
    }
}

impl ScsiTransport for LostReleaseReply {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        let reply = self.inner.execute_no_data(cdb, timeout)?;
        if cdb[0] == crate::scsi::cdb::opcode::LOAD_UNLOAD && cdb[4] & 1 == 0 {
            assert_eq!(self.index, 0, "卸带必须发给原源驱");
            self.fault.unloads.fetch_add(1, Ordering::AcqRel);
            return Err(TapeError::ScsiHost(3));
        }
        Ok(reply)
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_read(cdb, buf, timeout)
    }
    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout: u32) -> Result<ScsiResult> {
        let answer = self.inner.execute_write(cdb, buf, timeout)?;
        if self.index == 1
            && self.fault.armed.load(Ordering::Acquire)
            && cdb[0] == crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT
        {
            self.fault.count.fetch_add(1, Ordering::AcqRel);
            if cdb[1] & 0x1f == 0 && buf[8..16] == [0; 8] {
                self.fault.applied.store(true, Ordering::Release);
                let end = Instant::now() + Duration::from_secs(15);
                while !self.fault.return_reply.load(Ordering::Acquire) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(20));
                }
                return Err(TapeError::ScsiHost(3));
            }
        }
        Ok(answer)
    }
}

struct LostReserveReply {
    inner: SimTransport,
    calls: Arc<AtomicUsize>,
    apply: bool,
}

impl ScsiTransport for LostReserveReply {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_no_data(cdb, timeout)
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.inner.execute_read(cdb, buf, timeout)
    }
    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout: u32) -> Result<ScsiResult> {
        if cdb[0] == crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT
            && cdb[1] & 0x1f == 1
            && self.calls.fetch_add(1, Ordering::AcqRel) == 0
        {
            if self.apply {
                self.inner.execute_write(cdb, buf, timeout)?;
            }
            return Err(TapeError::ScsiHost(3));
        }
        self.inner.execute_write(cdb, buf, timeout)
    }
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；设备均为 SimLibrary"]
fn drive_ha_cutover_and_releases_every_device_with_the_original_receipt() {
    use super::drive_replica_write::start_drive;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("SPLIT-{ns}");
    let sim = SimLibrary::new(2, 4, 1);
    sim.set_quirks(crate::scsi::sim::SimQuirks {
        dvcid_vendor_model: true,
        ..Default::default()
    });
    sim.enable_changer_pr();
    sim.insert_cartridge(SimCartridge::blank("CUT001L8", 1 << 20), 0)
        .unwrap();
    let devices = Devices {
        serial: serial.clone(),
        library: sim.clone(),
    };
    let route = rt
        .block_on(catalog.onboard_test_library_with_drives(
            &serial,
            ns,
            &["SIMDRV0000", "SIMDRV0001"],
        ))
        .unwrap();
    assert!(
        rt.block_on(catalog.claim_active_owner_epoch(&serial, route.initial_owner_epoch + 1))
            .is_err()
    );
    assert!(
        rt.block_on(catalog.begin_handoff_fence(
            &serial,
            route,
            route.initial_owner_epoch + 1,
            Uuid::new_v4(),
        ))
        .is_err()
    );

    let root = std::env::temp_dir().join(format!("tapers-drive-ha-release-{ns}"));
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let fault = Arc::new(ReleaseFault::default());
    let mut actors = Vec::new();
    for index in 0..2 {
        let node = 11 + index as u8;
        let (events, received) = mpsc::channel();
        let library = sim.clone();
        let injected = fault.clone();
        let (actor, _) = drive::spawn_drive_actor(
            control.clone(),
            format!("SIMDRV{index:04}"),
            node,
            FileService::new(root.join(format!("drive-{index}"))).unwrap(),
            events,
            true,
            move || {
                let inner = library.drive_as(index, u32::from(node));
                Ok(Box::new(LostReleaseReply {
                    inner,
                    index,
                    fault: injected.clone(),
                }))
            },
        )
        .unwrap();
        start_drive(&actor, &received, node, route, 700);
        actors.push((actor, received));
    }
    let (events, received) = mpsc::channel();
    let library = sim.clone();
    let (standby, _) = drive::spawn_drive_actor(
        control.clone(),
        "SIMDRV0001".into(),
        14,
        FileService::new(root.join("standby")).unwrap(),
        events,
        true,
        move || Ok(Box::new(library.drive_as(1, 14))),
    )
    .unwrap();
    actors.push((standby, received));

    let (events, received) = mpsc::channel();
    let library = sim.clone();
    let drive_serials = vec!["SIMDRV0000".into(), "SIMDRV0001".into()];
    let changer = changer::spawn_changer_actor(
        control.clone(),
        drive_serials.clone(),
        13,
        events,
        true,
        move || Ok(Box::new(library.changer_as(13))),
    )
    .unwrap();
    let observed_changer = changer.status.clone();

    let router = catalog_http::drive_ha_writer_router(
        catalog.clone(),
        [(serial.clone(), route)].into(),
        Default::default(),
        Default::default(),
        Vec::new(),
        [(serial.clone(), observed_changer.clone())].into(),
    )
    .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let client = FdbClient::new([listener.local_addr().unwrap().to_string()])
        .unwrap()
        .with_timeouts(Duration::from_secs(3), Duration::from_secs(10));
    let server = rt.spawn(async move { axum::serve(listener, router).await.unwrap() });
    // Atomic pool metadata remains available before the changer has fenced.
    let empty_pool = Uuid::new_v4();
    let create = || client.create_pool(&serial, ns, empty_pool, "empty-split", 100, 1);
    assert_eq!(create().unwrap()["pool"]["id"], empty_pool.to_string());
    assert_eq!(create().unwrap()["pool"]["revision"], 1);
    let policy = root.join("split-pool-rename.json");
    client
        .prepare_management(
            &serial,
            ManagementIntent::Set {
                selector: "empty-split".into(),
                attribute: "name".into(),
                value: "renamed-split".into(),
            },
        )
        .unwrap()
        .save_new(&policy)
        .unwrap();
    let renamed = client.submit_management(&policy).unwrap();
    assert_eq!(renamed["status"], "succeeded");
    assert_eq!(renamed["result"]["pool"]["name"], "renamed-split");
    assert_eq!(renamed["result"]["pool"]["revision"], 2);
    assert_eq!(client.submit_management(&policy).unwrap(), renamed);
    let delete = root.join("split-pool-delete.json");
    client
        .prepare_management(
            &serial,
            ManagementIntent::Delete {
                selector: "renamed-split".into(),
            },
        )
        .unwrap()
        .save_new(&delete)
        .unwrap();
    let deleted = client.submit_management(&delete).unwrap();
    assert_eq!(deleted["status"], "succeeded");
    assert_eq!(deleted["result"]["deleted"], true);
    assert_eq!(client.submit_management(&delete).unwrap(), deleted);
    assert_eq!(
        client.management_request_status(&delete, true).unwrap(),
        deleted
    );
    let patch_drive = |file: &str, enabled: bool, revision: u64| {
        let path = root.join(file);
        client.prepare_control(&serial, ns, json!({
            "kind":"drive","serial":"SIMDRV0001","patch":{"enabled":enabled},"revision":revision,
        })).unwrap().save_new(&path).unwrap();
        let task = client.submit_management(&path).unwrap();
        assert_eq!(task["status"], "succeeded");
        assert_eq!(task["result"]["policy"]["enabled"], enabled);
        assert_eq!(client.submit_management(&path).unwrap(), task);
        assert_eq!(client.management_request_status(&path, true).unwrap(), task);
        task["result"]["policy"]["revision"].as_u64().unwrap()
    };
    let revision = client
        .management_policy(&serial, "drive", "SIMDRV0001")
        .unwrap()["policy"]["revision"]
        .as_u64()
        .unwrap();
    let disabled = patch_drive("idle-drive-disable.json", false, revision);
    assert_eq!(disabled, revision + 1);
    assert_eq!(
        patch_drive("idle-drive-enable.json", true, disabled),
        disabled + 1
    );
    start_drive(&changer, &received, 13, route, 710);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let view = client.library_inventory(&serial).unwrap();
        let inventory = &view["library"]["inventory"];
        if inventory["round"] == 710 {
            assert_eq!(inventory["owner"], 13);
            assert!(inventory["slot_layout"].is_object());
            assert_eq!(inventory["drives"].as_array().unwrap().len(), 2);
            assert_eq!(inventory["volumes"][0]["barcode"], "CUT001L8");
            assert_eq!(view["library"]["inventory_owner_current"], true);
            break;
        }
        assert!(Instant::now() < deadline, "机械手未发布完整库存：{view}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let rescan = root.join("explicit-rescan.json");
    client
        .prepare_management(&serial, ManagementIntent::LibraryRescan)
        .unwrap()
        .save_new(&rescan)
        .unwrap();
    client.submit_management(&rescan).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let receipt = loop {
        let task = client.management_request_status(&rescan, false).unwrap();
        if task["status"] == "succeeded" {
            assert_eq!(task["result"]["node"], 13);
            assert_eq!(task["result"]["round"], 710);
            break task;
        }
        assert!(Instant::now() < deadline, "机械手重扫未完成：{task}");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(client.submit_management(&rescan).unwrap(), receipt);
    let first = client.library_inventory(&serial).unwrap()["library"]["inventory"].clone();
    assert_eq!(receipt["result"]["captured_at"], first["observed_at"]);
    let prior = DeviceClaim {
        node: 13,
        round: 710,
    };
    let request = ManagementRequest::parse(receipt["request"].clone()).unwrap();
    let replay = ChangerRescanSample::Failed {
        captured_at: crate::ltfs::label::ltfs_time_now(),
        error: "迟到的非原采样".into(),
    };
    assert_eq!(
        rt.block_on(catalog.complete_changer_rescan(&serial, route, prior, &request, &replay))
            .unwrap(),
        receipt
    );
    let (done, disposed) = mpsc::channel();
    changer
        .exec
        .send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    disposed.recv_timeout(Duration::from_secs(5)).unwrap();
    let prepare = |name: &str| {
        let path = root.join(name);
        client
            .prepare_management(&serial, ManagementIntent::LibraryRescan)
            .unwrap()
            .save_new(&path)
            .unwrap();
        assert_eq!(client.submit_management(&path).unwrap()["status"], "queued");
        path
    };
    let cancelled = prepare("rescan-cancelled.json");
    let cancelled_receipt = client.management_request_status(&cancelled, true).unwrap();
    assert_eq!(cancelled_receipt["status"], "cancelled");
    assert_eq!(
        client.submit_management(&cancelled).unwrap(),
        cancelled_receipt
    );
    let recovered = prepare("rescan-recovered.json");
    let running = rt
        .block_on(catalog.begin_next_changer_rescan(&serial, route, prior))
        .unwrap()
        .unwrap();
    let before_takeover = client.management_request_status(&recovered, false).unwrap();
    assert_eq!(before_takeover["status"], "running");
    assert_eq!(
        before_takeover["operation"],
        running.operation().to_string()
    );
    assert!(client.management_request_status(&recovered, true).is_err());
    sim.insert_cartridge(SimCartridge::blank("CUT002L8", 1 << 20), 1)
        .unwrap();
    let assigned_barcode = "CUT003L8";
    sim.insert_cartridge(SimCartridge::blank(assigned_barcode, 64 << 20), 2)
        .unwrap();
    let fail_scan = Arc::new(AtomicBool::new(true));
    let gate = fail_scan.clone();
    let hold_scan = Arc::new(AtomicBool::new(false));
    let hold = hold_scan.clone();
    let (scan_event, scan_entered) = mpsc::channel();
    let (events, received) = mpsc::channel();
    let library = sim.clone();
    let move_count = Arc::new(AtomicUsize::new(0));
    let moves = move_count.clone();
    let next = changer::spawn_changer_actor(control, drive_serials, 15, events, true, move || {
        Ok(Box::new(FaultyInventory {
            inner: library.changer_as(15),
            fail_scan: gate.clone(),
            hold_scan: hold.clone(),
            scan_entered: scan_event.clone(),
            moves: moves.clone(),
        }))
    })
    .unwrap();
    start_drive(&next, &received, 15, route, 711);
    *observed_changer.lock().unwrap() = next.status.lock().unwrap().clone();
    scan_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let failed_receipt = loop {
        let task = client.management_request_status(&recovered, false).unwrap();
        if task["status"] == "failed" {
            assert_eq!(task["owner_epoch"], 711);
            assert_eq!(task["operation"], before_takeover["operation"]);
            assert!(
                task["result"]["error"]
                    .as_str()
                    .is_some_and(|error| !error.is_empty())
            );
            break task;
        }
        assert!(
            Instant::now() < deadline,
            "接管后的重扫未记录原错误：{task}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        client.submit_management(&recovered).unwrap(),
        failed_receipt
    );
    let stale = client.library_inventory(&serial).unwrap();
    assert_eq!(stale["library"]["inventory"], first);
    assert_eq!(stale["library"]["inventory_owner_current"], false);
    assert_eq!(
        stale["library"]["inventory_observation"]["owner_matches_current"],
        false
    );
    let tape = client
        .tape_inventory_entry(&serial, None, "CUT001L8")
        .unwrap();
    assert_eq!(tape["tape"]["observation"]["owner_current"], false);
    assert!(matches!(
        rt.block_on(catalog.record_changer_inventory(&serial, route, prior, &first)),
        Err(crate::managed_catalog::CatalogError::OwnerFenced),
    ));
    fail_scan.store(false, Ordering::Release);
    let native_rescan = root.join("native-rescan.json");
    client
        .prepare_control(&serial, ns, json!({"kind":"library-rescan"}))
        .unwrap()
        .save_new(&native_rescan)
        .unwrap();
    client.submit_management(&native_rescan).unwrap();
    let deadline = Instant::now() + Duration::from_secs(9);
    loop {
        let view = client.library_inventory(&serial).unwrap();
        let inventory = &view["library"]["inventory"];
        if inventory["round"] == 711 {
            assert_eq!(inventory["owner"], 15);
            assert_eq!(view["library"]["inventory_owner_current"], true);
            assert_eq!(inventory["volumes"][1]["barcode"], "CUT002L8");
            break;
        }
        assert!(Instant::now() < deadline, "接管后未恢复库存发布：{view}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let recovered_inventory = client
        .management_request_status(&native_rescan, false)
        .unwrap();
    assert_eq!(recovered_inventory["status"], "succeeded");
    assert_eq!(recovered_inventory["result"]["round"], 711);
    let tape = client
        .tape_inventory_entry(&serial, None, "CUT002L8")
        .unwrap();
    assert_eq!(tape["tape"]["observation"]["owner_current"], true);
    assert_eq!(tape["tape"]["address"], 1002);
    let move_tape = |name: &str, barcode: &str, destination: &str, expected: &str| {
        let path = root.join(name);
        client
            .prepare_management(
                &serial,
                ManagementIntent::TapeMove {
                    barcode: barcode.into(),
                    destination: destination.into(),
                    pool_selector: None,
                },
            )
            .unwrap()
            .save_new(&path)
            .unwrap();
        client.submit_management(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(7);
        loop {
            let task = client.management_request_status(&path, false).unwrap();
            if task["status"] == expected {
                assert_eq!(client.submit_management(&path).unwrap(), task);
                return task;
            }
            assert!(
                Instant::now() < deadline,
                "原搬带任务未到达期望状态 {expected}：{task}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let ie = crate::scsi::sim::IE_START;
    let outbound = move_tape("move-to-ie.json", "CUT001L8", "ieslot", "succeeded");
    assert_eq!(outbound["owner_epoch"], 711);
    assert_eq!(outbound["result"]["from"], 1001);
    assert_eq!(outbound["result"]["to"], ie);
    assert_eq!(outbound["result"]["home_address"], 1001);
    assert_eq!(move_count.load(Ordering::Acquire), 1);
    let moved = client
        .tape_inventory_entry(&serial, None, "CUT001L8")
        .unwrap();
    assert_eq!(moved["tape"]["address"], ie);
    assert_eq!(moved["tape"]["observation"]["owner_current"], true);

    let busy = move_tape("move-ie-occupied.json", "CUT002L8", "ieslot", "failed");
    assert_eq!(busy["result"]["effects"], "not_started");
    assert_eq!(move_count.load(Ordering::Acquire), 1);

    let inbound = move_tape("move-to-home.json", "CUT001L8", "homeslot", "succeeded");
    assert_eq!(inbound["result"]["from"], ie);
    assert_eq!(inbound["result"]["to"], 1001);
    assert_eq!(move_count.load(Ordering::Acquire), 2);

    let changer_device = sim.changer_as(15);
    let mut robot = MediumChanger::new(&changer_device);
    let map = robot.load_address_map().unwrap().clone();
    // Place an unassigned cartridge in an idle drive using the simulator fixture.
    robot
        .move_medium(map.storage_start + 1, map.dt_start)
        .unwrap();
    let loaded = move_tape(
        "move-loaded-to-home.json",
        "CUT002L8",
        "homeslot",
        "succeeded",
    );
    assert_eq!(loaded["result"]["from"], map.dt_start);
    assert_eq!(loaded["result"]["to"], map.storage_start + 1);
    assert_eq!(move_count.load(Ordering::Acquire), 3);
    assert_eq!(fault.unloads.load(Ordering::Acquire), 1);

    let assign = root.join("assign-empty-split.json");
    client
        .create_pool(&serial, ns, Uuid::new_v4(), "original", 100, 1)
        .unwrap();
    client
        .prepare_management(
            &serial,
            ManagementIntent::TapeAssign {
                barcode: assigned_barcode.into(),
                pool_selector: "original".into(),
                confirm_format: true,
                force_format: false,
            },
        )
        .unwrap()
        .save_new(&assign)
        .unwrap();
    client.submit_management(&assign).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let task = client.management_request_status(&assign, false).unwrap();
        if task["status"] == "succeeded" {
            assert_eq!(task["result"]["barcode"], assigned_barcode);
            assert_eq!(task["result"]["source"]["files"], 0);
            assert_eq!(task["result"]["source"]["paths"], 0);
            assert_eq!(client.submit_management(&assign).unwrap(), task);
            break;
        }
        assert!(Instant::now() < deadline, "逐驱动器分配未结清：{task}");
        std::thread::sleep(Duration::from_millis(25));
    }

    let maintain = |filename: &str, kind: &str, patch: Option<serde_json::Value>| {
        let assignment = rt
            .block_on(catalog.tape_assignment(&serial, assigned_barcode))
            .unwrap()
            .unwrap();
        let mut change = json!({
            "kind":kind,"barcode":assigned_barcode,"pool":assignment.pool_id,
            "volume":assignment.volume_id,"revision":assignment.revision,
        });
        if let Some(patch) = patch {
            change["patch"] = patch;
        }
        let path = root.join(filename);
        client
            .prepare_control(&serial, ns, change)
            .unwrap()
            .save_new(&path)
            .unwrap();
        client.submit_management(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let task = client.management_request_status(&path, false).unwrap();
            if task["status"] == "succeeded" {
                return task;
            }
            assert!(Instant::now() < deadline, "设备维护未结清：{task}");
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let validated = maintain("split-validate.json", "media-validate", None);
    assert_eq!(
        validated["result"]["result"]["validation"]["scope"],
        "label_and_index"
    );
    maintain("split-offline.json", "tape", Some(json!({"online":false})));
    let online = maintain("split-online.json", "media-online", None);
    assert_eq!(online["result"]["result"]["validation"]["generation"], 1);
    assert!(
        rt.block_on(catalog.tape_assignment(&serial, assigned_barcode))
            .unwrap()
            .unwrap()
            .online
    );
    maintain("split-unassign.json", "media-unassign", None);
    assert!(
        rt.block_on(catalog.tape_assignment(&serial, assigned_barcode))
            .unwrap()
            .is_none()
    );
    assert_eq!(fault.unloads.load(Ordering::Acquire), 2);

    actors.push((next, received));
    hold_scan.store(true, Ordering::Release);
    let draining_rescan = prepare("rescan-before-release.json");
    scan_entered.recv_timeout(Duration::from_secs(5)).unwrap();
    let release = Uuid::new_v4();
    fault.armed.store(true, Ordering::Release);
    let initial = client.release_library(&serial, ns, release).unwrap();
    assert_eq!(initial["phase"], "releasing");
    assert_eq!(initial["devices"].as_array().unwrap().len(), 3);
    assert_eq!(
        client
            .management_request_status(&draining_rescan, false)
            .unwrap()["status"],
        "running"
    );
    assert!(!fault.applied.load(Ordering::Acquire));
    assert_eq!(
        client.submit_management(&native_rescan).unwrap(),
        recovered_inventory
    );
    let draining = client.library_inventory(&serial).unwrap();
    assert_eq!(draining["library"]["inventory"]["round"], 711);
    assert_eq!(draining["library"]["inventory_owner_current"], false);
    assert!(
        rt.block_on(catalog.drive_ha_admitting(&serial, route))
            .is_err()
    );
    hold_scan.store(false, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let task = client
            .management_request_status(&draining_rescan, false)
            .unwrap();
        if task["status"] == "succeeded" {
            assert_eq!(task["owner_epoch"], 711);
            break;
        }
        assert!(Instant::now() < deadline, "交还前重扫未结清：{task}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fault.applied.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "release did not reach drive 1");
        std::thread::sleep(Duration::from_millis(25));
    }
    // Another node sees the drive's PR disappear before the original ioctl
    // returns. That observation cannot prove the old actor has settled.
    assert!(
        reservation::read_handoff_status(&sim.drive_as(1, 14))
            .unwrap()
            .keys
            .is_empty()
    );
    std::thread::sleep(Duration::from_millis(1800));
    assert_eq!(
        client
            .library_handoff_status(&serial, ns, release)
            .unwrap()
            .unwrap()["phase"],
        "releasing"
    );
    fault.return_reply.store(true, Ordering::Release);
    let result = wait_phase(&client, &serial, ns, release, "released");
    assert_eq!(
        client.release_library(&serial, ns, release).unwrap(),
        result
    );
    assert_eq!(fault.count.load(Ordering::Acquire), 2);
    for device in devices.open_all().unwrap() {
        require_handoff_released(device.dev.as_ref()).unwrap();
    }
    let (done, disposed) = mpsc::channel();
    for (actor, _) in &actors {
        actor
            .exec
            .send(ExecRequest::Shutdown {
                done: Some(done.clone()),
            })
            .unwrap();
    }
    for _ in 0..actors.len() {
        disposed.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let logical = Uuid::new_v4();
    let preview = rt
        .block_on(activate_logical_library_offline(
            &catalog, &serial, ns, logical, release, None, &devices,
        ))
        .unwrap();
    assert_eq!(preview["status"], "preview", "{preview}");
    assert_eq!(preview["blocking_reasons"], json!([]));
    let fingerprint = preview["plan_sha256"].as_str().unwrap();
    let activated = rt
        .block_on(activate_logical_library_offline(
            &catalog,
            &serial,
            ns,
            logical,
            release,
            Some(fingerprint),
            &devices,
        ))
        .unwrap();
    assert_eq!(activated["status"], "enabled", "{activated}");
    assert_eq!(activated["logical_library"]["id"], logical.to_string());
    assert_eq!(
        rt.block_on(catalog.drive_ha_devices(&serial, route))
            .unwrap()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        rt.block_on(activate_logical_library_offline(
            &catalog,
            &serial,
            ns,
            logical,
            release,
            Some(fingerprint),
            &devices,
        ))
        .unwrap(),
        activated
    );
    let external = sim.drive_as(1, 30);
    let external_key = ReservationKey(0x1234);
    reservation::reserve_for_reload(&external, external_key).unwrap();
    let reload = Uuid::new_v4();
    assert_eq!(
        client
            .acquire_library(&serial, ns, reload, release)
            .unwrap()["phase"],
        "loading"
    );
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let (events, events_in) = mpsc::channel();
    let sim_drive = sim.clone();
    let (blocked, _) = drive::spawn_drive_actor(
        control.clone(),
        "SIMDRV0001".into(),
        22,
        FileService::new(root.join("reload-blocked")).unwrap(),
        events,
        true,
        move || Ok(Box::new(sim_drive.drive_as(1, 22))),
    )
    .unwrap();
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        1600,
        Phase::Fencing,
        Instant::now() + Duration::from_secs(30)
    ));
    blocked
        .exec
        .send(ExecRequest::AttachPermission { permission: permit })
        .unwrap();
    blocked
        .exec
        .send(ExecRequest::Takeover { round: 1600 })
        .unwrap();
    wait_phase(&client, &serial, ns, reload, "blocked");
    assert_eq!(
        reservation::read_handoff_status(&external)
            .unwrap()
            .holder
            .unwrap()
            .0,
        external_key.0
    );
    let (stopped, stop_ack) = mpsc::channel();
    blocked
        .exec
        .send(ExecRequest::Shutdown {
            done: Some(stopped),
        })
        .unwrap();
    stop_ack.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(events_in);
    reservation::clear_reload_registration(&external, external_key).unwrap();
    assert_eq!(
        client
            .acquire_library(&serial, ns, reload, release)
            .unwrap()["phase"],
        "loading"
    );

    // The next owner replaces a verified device before the other devices
    // finish acquiring the library.
    let (events, previous_events) = mpsc::channel();
    let prior_medium = sim.clone();
    let (prior, _) = drive::spawn_drive_actor(
        control.clone(),
        "SIMDRV0001".into(),
        24,
        FileService::new(root.join("reload-prior-drive")).unwrap(),
        events,
        true,
        move || Ok(Box::new(prior_medium.drive_as(1, 24))),
    )
    .unwrap();
    let prior_round = 1650;
    start_drive(&prior, &previous_events, 24, route, prior_round);
    let prior_key = ReservationKey::new(24, prior_round);
    reservation::verify_holder(&sim.drive_as(1, 24), prior_key).unwrap();
    assert_eq!(
        client
            .library_handoff_status(&serial, ns, reload)
            .unwrap()
            .unwrap()["phase"],
        "loading"
    );
    let (done, ack) = mpsc::channel();
    prior
        .exec
        .send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    ack.recv_timeout(Duration::from_secs(5)).unwrap();

    let mut reloaded = Vec::new();
    let lost_reserve = Arc::new(AtomicUsize::new(0));
    for index in 0..2 {
        let node = 21 + index as u8;
        let sim = sim.clone();
        let calls = lost_reserve.clone();
        let (events, received) = mpsc::channel();
        let (actor, _) = drive::spawn_drive_actor(
            control.clone(),
            format!("SIMDRV{index:04}"),
            node,
            FileService::new(root.join(format!("reload-drive-{index}"))).unwrap(),
            events,
            false,
            move || {
                let inner = sim.drive_as(index, u32::from(node));
                if index == 0 {
                    Ok(Box::new(LostReserveReply {
                        inner,
                        calls: calls.clone(),
                        apply: true,
                    }))
                } else {
                    Ok(Box::new(inner))
                }
            },
        )
        .unwrap();
        start_drive(&actor, &received, node, route, 1700 + index as u64);
        reloaded.push((actor, received));
    }
    assert_eq!(
        client
            .library_handoff_status(&serial, ns, reload)
            .unwrap()
            .unwrap()["phase"],
        "loading"
    );
    let (events, received) = mpsc::channel();
    let sim_changer = sim.clone();
    let changer = changer::spawn_changer_actor(
        control,
        vec!["SIMDRV0000".into(), "SIMDRV0001".into()],
        23,
        events,
        false,
        move || Ok(Box::new(sim_changer.changer_as(23))),
    )
    .unwrap();
    start_drive(&changer, &received, 23, route, 1702);
    reloaded.push((changer, received));
    let online = wait_phase(&client, &serial, ns, reload, "online");
    assert_eq!(
        client
            .acquire_library(&serial, ns, reload, release)
            .unwrap(),
        online
    );
    assert_eq!(
        client
            .library_handoff_status(&serial, ns, release)
            .unwrap()
            .unwrap(),
        result
    );
    assert_eq!(lost_reserve.load(Ordering::Acquire), 1);
    for device in devices.open_all().unwrap() {
        let expected = match device.serial.as_str() {
            "SIMDRV0000" => ReservationKey::new(21, 1700),
            "SIMDRV0001" => ReservationKey::new(22, 1701),
            _ => ReservationKey::new(23, 1702),
        };
        reservation::verify_holder(device.dev.as_ref(), expected).unwrap();
    }
    use crate::logical_library::{
        ChangeLogicalLibrary, CreateLogicalLibrary, LogicalLibraryResources, ReplaceLogicalLibrary,
    };
    let mut resources: LogicalLibraryResources =
        serde_json::from_value(activated["logical_library"]["resources"].clone()).unwrap();
    let empty = resources.storage_slots.pop().unwrap();
    let change = ChangeLogicalLibrary {
        version: 1,
        operation: Uuid::new_v4(),
        revision: 1,
        replacement: Some(ReplaceLogicalLibrary {
            name: "default".into(),
            resources,
        }),
    };
    let changed = client
        .change_logical_library(&serial, ns, logical, change.clone())
        .unwrap();
    assert_eq!(changed["logical_library"]["revision"], 2);
    assert_eq!(
        client
            .change_logical_library(&serial, ns, logical, change)
            .unwrap(),
        changed
    );
    let request = CreateLogicalLibrary {
        version: 1,
        id: Uuid::new_v4(),
        name: "aux".into(),
        resources: LogicalLibraryResources {
            drives: vec![],
            storage_slots: vec![empty],
            ie_slots: vec![],
        },
    };
    let created = client
        .create_logical_library(&serial, ns, &request)
        .unwrap();
    assert_eq!(created["logical_library"]["id"], request.id.to_string());
    let (done, disposed) = mpsc::channel();
    for (actor, _) in &reloaded {
        actor
            .exec
            .send(ExecRequest::Shutdown {
                done: Some(done.clone()),
            })
            .unwrap();
    }
    for _ in &reloaded {
        disposed.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟控制快照停止后的同节点接管"]
async fn snapshot_stop_preserves_same_node_quiescence_for_both_actors() {
    use super::drive_replica_write::start_drive;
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
        start_drive(&original, &receive, node, route, 700);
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

        let (successor, receive) = open_scope(changer_scope);
        start_drive(&successor, &receive, node, route, 701);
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
    struct PreRecoveryPrInFailure {
        inner: SimTransport,
        fail_next: Arc<AtomicBool>,
    }

    impl ScsiTransport for PreRecoveryPrInFailure {
        fn identity(&self) -> &str {
            self.inner.identity()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.inner.execute_no_data(cdb, timeout)
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            if cdb[0] == cdb::opcode::PERSISTENT_RESERVE_IN
                && self.fail_next.swap(false, Ordering::AcqRel)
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
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[&drive_serial])
        .await
        .unwrap();
    let library = SimLibrary::with_serials(serial.clone(), vec![drive_serial.clone()], 2, 1);
    let control = DeviceCatalog {
        catalog,
        serial,
        route,
        storage: Default::default(),
    };
    let (events, received) = mpsc::channel();
    let failure = Arc::new(AtomicBool::new(false));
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
        failure.store(round == 700, Ordering::Release);
        actor.exec.send(ExecRequest::Recover { round }).unwrap();
        let event = next();
        if round == 700 {
            assert!(
                matches!(event, ExecEvent::Lost { round: 700, .. }),
                "{event:?}"
            );
            assert!(!failure.load(Ordering::Acquire));
        } else {
            assert!(
                matches!(event, ExecEvent::Serving { round: 701, .. }),
                "{event:?}"
            );
        }
    }

    let status = reservation::read_handoff_status(&library.drive_as(0, u32::from(node))).unwrap();
    let key = ReservationKey::new(node, 701).0;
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
