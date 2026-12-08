use super::*;
use crate::daemon::{drive_read, drive_recall};
use crate::managed_catalog::{LibraryHandoffPhase, PoolPolicy, PoolRecord};
use crate::scsi::{device::ScsiResult, sim::SimTransport};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Devices {
    serial: String,
    library: SimLibrary,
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
}

struct LostReleaseReply {
    inner: SimTransport,
    fault: Arc<ReleaseFault>,
}

impl TapeTransport for LostReleaseReply {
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
        let answer = self.inner.execute_write(cdb, buf, timeout)?;
        if self.fault.armed.load(Ordering::Acquire)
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

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；设备均为 SimLibrary"]
fn drive_ha_cutover_and_releases_every_device_with_the_original_receipt() {
    use super::pool_migration::drive_replica_write::start_drive;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("SPLIT-{ns}");
    let challenge = Uuid::new_v4();
    let barriers: Vec<_> = (1..=3).map(|id| json!({"version":1,"library_serial":serial,
        "challenge":challenge,"node_id":id,"term":7,"leader":2,"role":if id==2 {"Leader"} else {"Follower"},
        "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
        "applied_index":92,"executor_absent":true,"catalog_pending":false,"shutting_down":false,"catalog_empty":true})).collect();
    let proof = verify_native_barriers(&serial, challenge, &barriers).unwrap();
    let sim = SimLibrary::new(2, 4, 1);
    sim.enable_changer_pr();
    sim.insert_cartridge(SimCartridge::blank("CUT001L8", 1 << 20), 0)
        .unwrap();
    let devices = Devices {
        serial: serial.clone(),
        library: sim.clone(),
    };
    let pool = PoolRecord {
        id: Uuid::new_v4(),
        library_serial: serial.clone(),
        name: "original".into(),
        file_limit: 100,
        created_at_millis: 1,
        revision: 1,
        policy: PoolPolicy::default(),
    };
    let route = rt.block_on(async {
        let route = catalog.initialize_native_library(ns, &proof).await.unwrap();
        catalog
            .enable_library_handoff_offline(&serial, ns)
            .await
            .unwrap();
        let epoch = route.initial_owner_epoch;
        let _ = catalog
            .create_admin_pool(&serial, route, epoch, None, &pool)
            .await
            .unwrap();
        let opened = devices.open_all().unwrap();
        let saved = management::observe_devices(&opened, 1, epoch).unwrap();
        catalog
            .record_active_library_inventory(&serial, route, epoch, &saved)
            .await
            .unwrap();
        let operation = Uuid::new_v4();
        let original = LibraryHandoff {
            library_serial: serial.clone(),
            namespace: ns,
            operation,
            release: None,
            phase: LibraryHandoffPhase::Releasing,
            release_key: ReservationKey::new(1, epoch).0,
            release_retry_used: false,
            attempt_key: None,
            owner_epoch: epoch,
            devices: scope(&opened, &serial).unwrap(),
            detail: None,
        };
        catalog
            .begin_library_handoff(&original, route)
            .await
            .unwrap();
        assert!(
            activate_drive_ha_offline(&catalog, &serial, ns, operation, &devices)
                .await
                .is_err()
        );
        let released = verify_library_release_offline(&catalog, &serial, ns, operation, &devices)
            .await
            .unwrap();
        assert_eq!(released.phase, LibraryHandoffPhase::Released);
        let changer = sim.changer_as(1);
        let external = ReservationKey(0x1234);
        reservation::reserve_for_reload(&changer, external).unwrap();
        assert!(
            activate_drive_ha_offline(&catalog, &serial, ns, operation, &devices)
                .await
                .is_err()
        );
        reservation::clear_reload_registration(&changer, external).unwrap();
        let mut movement = MediumChanger::new(&changer);
        let map = movement.load_address_map().unwrap().clone();
        movement
            .move_medium(map.storage_start, map.storage_start + 1)
            .unwrap();
        assert!(
            activate_drive_ha_offline(&catalog, &serial, ns, operation, &devices)
                .await
                .is_err()
        );
        assert!(
            catalog
                .drive_ha_devices(&serial, route)
                .await
                .unwrap()
                .is_none()
        );
        // Restore the observed inventory without rewriting its FDB facts.
        movement
            .move_medium(map.storage_start + 1, map.storage_start)
            .unwrap();
        activate_drive_ha_offline(&catalog, &serial, ns, operation, &devices)
            .await
            .unwrap();
        assert_eq!(
            catalog.active_library_route(&serial).await.unwrap(),
            Some(route)
        );
        assert_eq!(
            catalog
                .active_pool_for_route(&serial, route, pool.id)
                .await
                .unwrap(),
            Some(pool.clone())
        );
        assert_eq!(
            catalog
                .library_handoff(&serial, route, Some(operation))
                .await
                .unwrap(),
            Some(released)
        );
        assert!(
            catalog
                .claim_active_owner_epoch(&serial, epoch + 1)
                .await
                .is_err()
        );
        assert!(
            catalog
                .begin_handoff_fence(&serial, route, epoch + 1, Uuid::new_v4())
                .await
                .is_err()
        );
        route
    });

    let root = std::env::temp_dir().join(format!("tapers-drive-ha-release-{ns}"));
    let control = FdbOwnerControl {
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
        let (actor, _) = drive_read::spawn_loaded_drive_reader(
            control.clone(),
            format!("SIMDRV{index:04}"),
            node,
            FileService::new(root.join(format!("drive-{index}"))).unwrap(),
            events,
            move || {
                let inner = library.drive_as(index, u32::from(node));
                if index == 1 {
                    Ok(Box::new(LostReleaseReply {
                        inner,
                        fault: injected.clone(),
                    }))
                } else {
                    Ok(Box::new(inner))
                }
            },
        )
        .unwrap();
        start_drive(&actor, &received, node, route, 700);
        actors.push((actor, received));
    }
    let (events, received) = mpsc::channel();
    let library = sim.clone();
    let (standby, _) = drive_read::spawn_loaded_drive_reader(
        control.clone(),
        "SIMDRV0001".into(),
        14,
        FileService::new(root.join("standby")).unwrap(),
        events,
        move || Ok(Box::new(library.drive_as(1, 14))),
    )
    .unwrap();
    actors.push((standby, received));

    let (events, received) = mpsc::channel();
    let library = sim.clone();
    let changer = drive_recall::spawn_drive_recall_changer(
        control,
        vec!["SIMDRV0000".into(), "SIMDRV0001".into()],
        13,
        FileService::new(root.join("changer")).unwrap(),
        events,
        move || Ok(Box::new(library.changer_as(13))),
    )
    .unwrap();
    start_drive(&changer, &received, 13, route, 710);
    actors.push((changer, received));

    let router = fdb_http::writer_router(
        catalog.clone(),
        [(serial.clone(), route)].into(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let client = FdbClient::new([listener.local_addr().unwrap().to_string()]).unwrap();
    let server = rt.spawn(async move { axum::serve(listener, router).await.unwrap() });
    let release = Uuid::new_v4();
    fault.armed.store(true, Ordering::Release);
    let initial = client.release_library(&serial, ns, release).unwrap();
    assert_eq!(initial["phase"], "releasing");
    assert_eq!(initial["devices"].as_array().unwrap().len(), 3);
    assert!(
        rt.block_on(catalog.drive_ha_admitting(&serial, route))
            .is_err()
    );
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
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}
