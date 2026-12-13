//! Three HTTP nodes, the real CLI and a new FDB authority, without a SQLite export.
use super::*;
use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use tape_rs::daemon::{
    changer::spawn_changer_actor, drive::spawn_drive_actor, http::control,
    multilib::LibraryRuntime, runtime::RuntimeContext, state::Executor,
};
use tape_rs::scsi::{cdb, device::ScsiResult, sim::SimTransport};

const RECLAIM_WAIT: Duration = Duration::from_secs(600);

struct MechanicalReplyFault {
    transport: SimTransport,
    unload: Arc<AtomicUsize>,
    load: Arc<AtomicUsize>,
    movement: Arc<AtomicUsize>,
    read_fault: Arc<AtomicBool>,
    parked: Option<(SimLibrary, usize)>,
}

impl ScsiTransport for MechanicalReplyFault {
    fn identity(&self) -> &str {
        self.transport.identity()
    }
    fn session_epoch(&self) -> Option<u64> {
        self.transport.session_epoch()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.transport.medium_change_token()
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> tape_rs::error::Result<ScsiResult> {
        use tape_rs::error::TapeError;

        let result = self.transport.execute_no_data(cdb, timeout);
        if cdb[0] == cdb::opcode::TEST_UNIT_READY
            && (1..usize::MAX).contains(&self.unload.load(Ordering::Acquire))
            && self
                .parked
                .as_ref()
                .is_some_and(|(library, drive)| library.loaded_barcode(*drive).is_some())
            && matches!(
                result,
                Err(TapeError::ScsiCommand {
                    sense_key: 2,
                    asc: 0x3a,
                    ascq: 0,
                    ..
                })
            )
        {
            return Err(TapeError::ScsiCommand {
                status: 2,
                sense_key: 2,
                asc: 4,
                ascq: 2,
                sense: Some(Box::new(tape_rs::scsi::sense::SenseInfo::from_bytes(&[
                    0x72, 2, 4, 2, 0, 0, 0, 0,
                ]))),
            });
        }
        let commands = match cdb[0] {
            cdb::opcode::LOAD_UNLOAD if cdb[4] & 1 == 0 => &self.unload,
            cdb::opcode::LOAD_UNLOAD => &self.load,
            cdb::opcode::MOVE_MEDIUM => &self.movement,
            _ => return result,
        };
        if commands.load(Ordering::Acquire) != usize::MAX
            && commands.fetch_add(1, Ordering::AcqRel) == 0
        {
            result?;
            return Err(TapeError::ScsiHost(3));
        }
        result
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        buf: &mut [u8],
        timeout: u32,
    ) -> tape_rs::error::Result<ScsiResult> {
        if cdb[0] == cdb::opcode::READ_6 && self.read_fault.swap(false, Ordering::AcqRel) {
            return Err(tape_rs::error::TapeError::ScsiCommand {
                status: 2,
                sense_key: 3,
                asc: 0x11,
                ascq: 0,
                sense: Some(Box::new(tape_rs::scsi::sense::SenseInfo::from_bytes(&[
                    0x72, 3, 0x11, 0, 0, 0, 0, 0,
                ]))),
            });
        }
        self.transport.execute_read(cdb, buf, timeout)
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout: u32,
    ) -> tape_rs::error::Result<ScsiResult> {
        self.transport.execute_write(cdb, buf, timeout)
    }
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；三节点 HTTP、原生 CLI 和模拟空带库，不访问真实设备"]
fn native_cli_initializes_without_exports_and_independent_drives_serve() {
    native_cli_and_drives(None, false, true);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER、TAPE_RS_FDB_FUSE_BIN 和本机内核 FUSE"]
fn native_fuse_writes_and_renames_through_independent_drives() {
    native_cli_and_drives(None, true, false);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和模拟双驱，不访问真实设备"]
fn native_colocated_reclaim_preserves_the_original_format_plan() {
    native_cli_and_drives(Some(false), false, false);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和模拟双驱，不访问真实设备"]
fn native_colocated_reclaim_preserves_managed_group_contents() {
    native_cli_and_drives(Some(true), false, false);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和模拟双驱，不访问真实设备"]
fn native_group_reclaim_homes_parked_cartridge_after_lost_unload() {
    native_cli_and_drives(Some(true), false, true);
}

fn native_cli_and_drives(reclaim_group: Option<bool>, fuse: bool, park_after_unload: bool) {
    const MANAGEMENT_WAIT: Duration = Duration::from_secs(75);
    let reclaim = reclaim_group.is_some();
    let _ = env_logger::builder().is_test(true).try_init();
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let namespace = Uuid::new_v4();
    let serial = format!("SIM-NATIVE-{namespace}");
    let root = std::env::temp_dir().join(format!("tape-rs-native-{namespace}"));
    fs::create_dir(&root).unwrap();
    let config = LibrariesConfig::parse(&json!({"default_library":serial,"libraries":[{
        "changer_serial":serial,"drive_serials":["SIMDRV0000","SIMDRV0001"]
    }]}))
    .unwrap();
    let listeners = (0..3)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect::<Vec<_>>();
    let members = listeners
        .iter()
        .enumerate()
        .map(|(i, listener)| ((i + 1) as u64, listener.local_addr().unwrap().to_string()))
        .collect::<HashMap<_, _>>();
    let mut contexts = Vec::new();
    let mut servers = Vec::new();
    for (i, listener) in listeners.into_iter().enumerate() {
        let directory_path = root.join(format!("node-{i}.db"));
        let mut directory = tape_rs::daemon::directory::Directory::open(&directory_path).unwrap();
        let mut control = ControlState::default();
        for (index, command) in [
            (89, tape_rs::daemon::state::Command::CatalogQuiesce),
            (
                90,
                tape_rs::daemon::state::Command::CatalogFreeze { quiesce_index: 89 },
            ),
        ] {
            let outcome = control.apply(index, &command);
            directory.apply(index, &command, &outcome).unwrap();
        }
        let ctx = Arc::new(RuntimeContext {
            files: FileService::with_options(
                root.join(format!("node-{i}")),
                Default::default(),
                Some(directory_path),
            )
            .unwrap(),
            status: Arc::new(Mutex::new(RaftNodeStatus {
                id: (i + 1) as u64,
                role: if i == 1 { "Leader" } else { "Follower" }.into(),
                term: 7,
                leader: 2,
                catalog_quiesce_index: Some(89),
                catalog_frozen_index: Some(90),
                applied_index: 92,
                ..Default::default()
            })),
            exec: Mutex::new(channel().0),
            node: Mutex::new(channel().0),
            client_addrs: members.clone(),
            wait_timeout: Duration::from_secs(1),
        });
        let router = control::catalog_bootstrap_router(
            config.clone(),
            BTreeMap::from([(serial.clone(), ctx.clone())]),
            ctx.clone(),
            members.clone(),
        );
        servers.push(TestHttpServer::start_on(listener, router));
        contexts.push(ctx);
    }
    let invoke = |namespace: Uuid| {
        let mut command = std::process::Command::new(
            std::env::var_os("TAPE_RS_FDB_INIT_BIN")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_ltfsctl").into()),
        );
        for id in 1..=3 {
            command.arg("-e").arg(&members[&id]);
        }
        command.args([
            "--library",
            &serial,
            "fdb",
            "init",
            "--cluster-file",
            &cluster,
            "--namespace",
            &namespace.to_string(),
        ]);
        command.output().unwrap()
    };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    // No redirect can turn three direct reads into three copies of the leader.
    contexts[0].status.lock().unwrap().catalog_frozen_index = None;
    let failed = invoke(namespace);
    assert!(!failed.status.success());
    assert_eq!(
        rt.block_on(catalog.active_library_route(&serial)).unwrap(),
        None
    );
    contexts[0].status.lock().unwrap().catalog_frozen_index = Some(90);
    let result = invoke(namespace);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result["namespace"], namespace.to_string());
    assert_eq!(result["initial_owner_epoch"], 91);
    let route = rt
        .block_on(catalog.active_library_route(&serial))
        .unwrap()
        .unwrap();
    assert!(
        rt.block_on(catalog.list_active_pools_for_route(&serial, route, None, 10))
            .unwrap()
            .items
            .is_empty()
    );
    let mut devices = vec![
        serial.clone(),
        "SIMDRV0000".to_owned(),
        "SIMDRV0001".to_owned(),
    ];
    devices.sort();
    assert_eq!(
        rt.block_on(catalog.drive_ha_devices(&serial, route))
            .unwrap(),
        Some(devices)
    );
    assert!(
        rt.block_on(catalog.library_handoff(&serial, route, None))
            .unwrap()
            .is_none()
    );
    assert!(
        rt.block_on(catalog.claim_active_owner_epoch(&serial, 100))
            .is_err()
    );

    drop(servers);
    let library = SimLibrary::new(2, 8, 1);
    library.enable_changer_pr();
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let mut actors = Vec::new();
    let mut drives = Vec::new();
    let unload_commands = Arc::new(AtomicUsize::new(usize::MAX));
    let load_commands = Arc::new(AtomicUsize::new(usize::MAX));
    let move_commands = Arc::new(AtomicUsize::new(usize::MAX));
    let read_fault = Arc::new(AtomicBool::new(false));
    for index in 0..2 {
        let (events, received) = channel();
        let sim = library.clone();
        let (unload, load, movement) = (
            unload_commands.clone(),
            load_commands.clone(),
            move_commands.clone(),
        );
        let node = if reclaim { 71 } else { 71 + index as u8 };
        let read_fault = read_fault.clone();
        let parked = park_after_unload.then(|| (sim.clone(), index));
        let (actor, reader) = spawn_drive_actor(
            control.clone(),
            format!("SIMDRV{index:04}"),
            node,
            FileService::new(root.join(format!("drive-{index}"))).unwrap(),
            events,
            true,
            move || {
                Ok(Box::new(MechanicalReplyFault {
                    transport: sim.drive_as(index, u32::from(node)),
                    unload: unload.clone(),
                    load: load.clone(),
                    movement: movement.clone(),
                    read_fault: read_fault.clone(),
                    parked: parked.clone(),
                }))
            },
        )
        .unwrap();
        start_native_actor(
            &actor,
            &received,
            node,
            route.frozen_index,
            100 + index as u64,
        );
        actors.push(actor);
        drives.push(reader);
    }
    let (events, received) = channel();
    let sim_changer = library.clone();
    let changer_read_fault = read_fault.clone();
    let (unload, load, movement) = (
        unload_commands.clone(),
        load_commands.clone(),
        move_commands.clone(),
    );
    let changer = spawn_changer_actor(
        control.clone(),
        vec!["SIMDRV0000".into(), "SIMDRV0001".into()],
        73,
        events,
        true,
        move || {
            Ok(Box::new(MechanicalReplyFault {
                transport: sim_changer.changer_as(73),
                unload: unload.clone(),
                load: load.clone(),
                movement: movement.clone(),
                read_fault: changer_read_fault.clone(),
                parked: None,
            }))
        },
    )
    .unwrap();
    start_native_actor(&changer, &received, 73, route.frozen_index, 102);
    let changers = BTreeMap::from([(serial.clone(), changer.status.clone())]);
    actors.push(changer);

    if reclaim {
        tape_rs::daemon::drive::spawn_local_reclaim(control, 71, drives.clone()).unwrap();
    }
    let http = TestHttpServer::start(
        tape_rs::daemon::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            BTreeMap::from([(serial.clone(), route)]),
            HashMap::new(),
            Default::default(),
            drives.clone(),
            changers,
        )
        .unwrap(),
    );
    assert_eq!(
        http.request("GET", &format!("/readyz?library={serial}"), None)
            .0,
        200
    );

    let client = tape_rs::client::fdb::FdbClient::new([http.address.clone()]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let view = client.library_inventory(&serial).unwrap();
        let inventory = &view["library"]["inventory"];
        if view["library"]["inventory_owner_current"] == true {
            assert_eq!(inventory["owner"], 73);
            assert_eq!(inventory["drives"].as_array().unwrap().len(), 2);
            assert!(inventory["volumes"].as_array().unwrap().is_empty());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "原生空库未发布第一份库存：{view}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let seed = SimLibrary::new(1, 1, 0);
    let barcode = "FIRST0L8";
    seed.insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
        .unwrap();
    seed.load_into_drive(barcode, 0).unwrap();
    let device = seed.drive(0);
    let volume = mkltfs(&device, &MkltfsOptions::default()).unwrap();
    let payload = b"first native intake";
    if reclaim_group != Some(true) {
        let mut ltfs = LtfsVolume::mount(&device).unwrap();
        ltfs.append_file("/hello", &mut payload.as_slice()).unwrap();
        ltfs.commit().unwrap();
    }
    TapeDrive::new(&device).unload().unwrap();
    library
        .insert_cartridge(seed.cartridge(barcode).unwrap(), 0)
        .unwrap();

    let pool = Uuid::new_v4();
    client
        .create_pool(&serial, namespace, pool, "first-native", 100, 1)
        .unwrap();
    let path = root.join("first-import.json");
    client.prepare_control(&serial, namespace, json!({
        "kind":"media-import","barcode":barcode,"volume":volume,"pool":pool,"path":"/","merge_tapes":true,
    })).unwrap().save_new(&path).unwrap();
    client.submit_management(&path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut receipt = loop {
        let task = client.management_request_status(&path, false).unwrap();
        if task["status"] == "succeeded" {
            assert_eq!(task["result"]["barcode"], barcode);
            break task;
        }
        assert!(Instant::now() < deadline, "首个原生介质导入未完成：{task}");
        std::thread::sleep(Duration::from_millis(25));
    };
    receipt.as_object_mut().unwrap().remove("progress");
    assert_eq!(client.submit_management(&path).unwrap(), receipt);
    if reclaim_group == Some(true) {
        let parent = client.stat(&serial, pool, "/").unwrap().unwrap();
        let condition = tape_rs::client::fdb::UploadCondition::Create {
            namespace,
            parent: parent["id"].as_str().unwrap().parse().unwrap(),
        };
        let body = root.join("first-reclaim-body");
        let journal = root.join("first-reclaim-upload");
        fs::write(&body, payload).unwrap();
        client
            .prepare_file(
                &serial,
                pool,
                "/hello",
                &body,
                condition,
                Some(barcode),
                &journal,
            )
            .unwrap();
        client.upload_saved(&journal).unwrap();
    }
    let received = root.join("first-read");
    let mut output = fs::File::create(&received).unwrap();
    client
        .download_to_scoped(&serial, namespace, pool, "/hello", &mut output)
        .unwrap();
    assert_eq!(fs::read(received).unwrap(), payload);

    if let Some(group) = reclaim_group {
        let destination = "RECLM1L8";
        let seed = SimLibrary::new(1, 1, 0);
        seed.insert_cartridge(SimCartridge::blank(destination, 64 << 20), 0)
            .unwrap();
        seed.load_into_drive(destination, 0).unwrap();
        let device = seed.drive(0);
        let target = mkltfs(&device, &MkltfsOptions::default()).unwrap();
        TapeDrive::new(&device).unload().unwrap();
        library
            .insert_cartridge(seed.cartridge(destination).unwrap(), 1)
            .unwrap();
        let path = root.join("reclaim-destination-import.json");
        client.prepare_control(&serial, namespace, json!({
            "kind":"media-import","barcode":destination,"volume":target,"pool":pool,"path":"/","merge_tapes":true,
        })).unwrap().save_new(&path).unwrap();
        client.submit_management(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        loop {
            let status = client.management_request_status(&path, false).unwrap();
            if status["status"] == "succeeded" {
                break;
            }
            assert!(Instant::now() < deadline, "回收目标导入逾时：{status}");
            std::thread::sleep(Duration::from_millis(100));
        }
        if group {
            use tape_rs::client::fdb::management::ManagementIntent;
            for tape in [barcode, destination] {
                let home_path = root.join(format!("reclaim-preparation-{tape}.json"));
                client
                    .prepare_management(
                        &serial,
                        ManagementIntent::TapeMove {
                            barcode: tape.into(),
                            destination: "homeslot".into(),
                            pool_selector: Some("first-native".into()),
                        },
                    )
                    .unwrap()
                    .save_new(&home_path)
                    .unwrap();
                client.submit_management(&home_path).unwrap();
                let deadline = Instant::now() + Duration::from_secs(25);
                loop {
                    let status = client.management_request_status(&home_path, false).unwrap();
                    if status["status"] == "succeeded" {
                        break;
                    }
                    assert!(Instant::now() < deadline, "回收前归槽逾时：{status}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            library.set_quirks(tape_rs::scsi::sim::SimQuirks {
                changer_leaves_drive_unthreaded: true,
                ..Default::default()
            });
            move_commands.store(0, Ordering::Release);
            load_commands.store(0, Ordering::Release);
        }
        let unassign = !group || park_after_unload;
        if unassign {
            unload_commands.store(0, Ordering::Release);
        }
        let assignment = rt
            .block_on(catalog.tape_assignment(&serial, barcode))
            .unwrap()
            .unwrap();
        let mut change = json!({
            "kind":"media-reclaim","barcode":barcode,"volume":volume,"pool":pool,
            "revision":assignment.revision,"confirm_format":true,"unassign":unassign,
        });
        if group {
            change["mode"] = json!("group-only");
        }
        let prepared = client.prepare_control(&serial, namespace, change).unwrap();
        let path = root.join("reclaim.json");
        prepared.save_new(&path).unwrap();
        let queued = client.submit_management(&path).unwrap();
        assert_eq!(queued["status"], "queued");
        // The debug-build fixture revalidates the guarded index history for each copied node.
        let deadline = Instant::now() + RECLAIM_WAIT;
        let mut unload_seen = None;
        let receipt = loop {
            let status = client.management_request_status(&path, false).unwrap();
            if status["status"] == "succeeded" {
                assert!(status["owner_epoch"].as_u64().unwrap() > (1 << 63));
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "逐驱回收原检查点未完成：{status}"
            );
            if park_after_unload && unload_commands.load(Ordering::Acquire) != 0 {
                let started = unload_seen.get_or_insert_with(Instant::now);
                assert!(
                    started.elapsed() < Duration::from_secs(15),
                    "逐驱回收原卸载检查点未完成：{status}"
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        assert_eq!(receipt["result"]["source_volume"], volume.to_string());
        assert_eq!(receipt["result"]["unassigned"], unassign);
        assert_ne!(receipt["result"]["volume"], volume.to_string());
        assert_eq!(receipt["result"]["initialization_attempts"], 1);
        if group {
            assert_eq!(
                move_commands.swap(usize::MAX, Ordering::AcqRel),
                if unassign { 3 } else { 2 }
            );
            assert_eq!(load_commands.swap(usize::MAX, Ordering::AcqRel), 2);
        }
        if unassign {
            assert_eq!(unload_commands.swap(usize::MAX, Ordering::AcqRel), 1);
            assert!(
                rt.block_on(catalog.tape_assignment(&serial, barcode))
                    .unwrap()
                    .is_none()
            );
        }
        let replay = client.submit_management(&path).unwrap();
        assert_eq!(replay["result"], receipt["result"]);
        assert_eq!(replay["operation"], receipt["operation"]);
        let reread = root.join("reclaim-reread");
        client
            .download_new(&serial, pool, "/hello", &reread)
            .unwrap();
        assert_eq!(fs::read(reread).unwrap(), payload);
        drop(http);
        stop_native_actors(actors);
        drop(contexts);
        fs::remove_dir_all(root).unwrap();
        return;
    }

    let selected_barcode = "FIRST1L8";
    library
        .insert_cartridge(SimCartridge::blank(selected_barcode, 64 << 20), 1)
        .unwrap();
    use tape_rs::client::fdb::management::ManagementIntent;
    let rescan = root.join("first-format-rescan.json");
    client
        .prepare_management(&serial, ManagementIntent::LibraryRescan)
        .unwrap()
        .save_new(&rescan)
        .unwrap();
    client.submit_management(&rescan).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = client.management_request_status(&rescan, false).unwrap();
        if status["status"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "选带前重扫未完成：{status}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let selected = root.join("first-selected-pool.json");
    client
        .prepare_management(
            &serial,
            ManagementIntent::CreateSelected {
                name: "first-selected".into(),
                file_limit: 100,
                tapes: vec![selected_barcode.into()],
                confirm_format: true,
            },
        )
        .unwrap()
        .save_new(&selected)
        .unwrap();
    client.submit_management(&selected).unwrap();
    let deadline = Instant::now() + MANAGEMENT_WAIT;
    loop {
        let status = client.management_request_status(&selected, false).unwrap();
        if status["status"] == "succeeded" {
            assert_eq!(status["pool"]["name"], "first-selected");
            break;
        }
        assert!(Instant::now() < deadline, "空白带选带建池未完成：{status}");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        client
            .tape_inventory_entry(&serial, None, selected_barcode)
            .unwrap()["tape"]["volume_uuid"]
            .is_string()
    );

    let node_client = tape_rs::client::fdb::FdbClient::new([http.address.clone()])
        .unwrap()
        .with_timeouts(Duration::from_secs(60), Duration::from_secs(10));
    use tape_rs::client::{FileVersion, fdb::NodeCondition};
    let version = |path: &str| {
        let value = node_client.stat(&serial, pool, path).unwrap().unwrap();
        FileVersion::Fdb {
            namespace,
            inode: Uuid::parse_str(value["id"].as_str().unwrap()).unwrap(),
            version: value["version"].as_u64().unwrap(),
        }
    };
    let mkdir = root.join("native-mkdir");
    node_client
        .prepare_node_mutation(
            &serial,
            pool,
            "/native-directory",
            NodeCondition {
                parent: version("/"),
                node: None,
            },
            json!({"kind":"create-directory"}),
            &mkdir,
        )
        .unwrap();
    let created = node_client.run_node_mutation_saved(&mkdir).unwrap();
    assert_eq!(created["accepted_owner_epoch"], route.initial_owner_epoch);
    assert!(created["completed_owner_epoch"].as_u64().unwrap() > (1 << 63));
    assert_eq!(
        node_client.run_node_mutation_saved(&mkdir).unwrap(),
        created
    );
    assert_eq!(
        node_client
            .stat(&serial, pool, "/native-directory")
            .unwrap()
            .unwrap()["kind"],
        "directory"
    );

    let return_home = root.join("native-node-cold.json");
    client
        .prepare_management(
            &serial,
            ManagementIntent::TapeMove {
                barcode: barcode.into(),
                destination: "homeslot".into(),
                pool_selector: Some("first-native".into()),
            },
        )
        .unwrap()
        .save_new(&return_home)
        .unwrap();
    client.submit_management(&return_home).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = client
            .management_request_status(&return_home, false)
            .unwrap();
        if status["status"] == "succeeded" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "节点冷带回归的归槽未完成：{status}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let xattr = root.join("native-cold-xattr");
    node_client.prepare_node_mutation(&serial, pool, "/hello", NodeCondition {
        parent: version("/"),
        node: Some(version("/hello")),
    }, json!({"kind":"set-xattr","attribute":{"key":"user.native","value":"cold","base64":false},"mode":"create"}), &xattr).unwrap();
    let changed = node_client.run_node_mutation_saved(&xattr).unwrap();
    assert!(
        changed["completed_owner_epoch"].as_u64().unwrap()
            > created["completed_owner_epoch"].as_u64().unwrap()
    );
    let path = root.join("native-node-reread");
    let mut reread = fs::File::create(&path).unwrap();
    node_client
        .download_to_scoped(&serial, namespace, pool, "/hello", &mut reread)
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), payload);

    let wait_for_task = |path: &std::path::Path| {
        client.submit_management(path).unwrap();
        let deadline = Instant::now() + MANAGEMENT_WAIT;
        loop {
            let status = client.management_request_status(path, false).unwrap();
            if status["status"] == "succeeded" {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "双卷改名前的介质操作未完成：{status}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let target_barcode = "FIRST2L8";
    let seed = SimLibrary::new(1, 1, 0);
    seed.insert_cartridge(SimCartridge::blank(target_barcode, 64 << 20), 0)
        .unwrap();
    seed.load_into_drive(target_barcode, 0).unwrap();
    let device = seed.drive(0);
    let target_volume = mkltfs(&device, &MkltfsOptions::default()).unwrap();
    let mut target_ltfs = LtfsVolume::mount(&device).unwrap();
    target_ltfs
        .append_file("/rename-target", &mut b"old target".as_slice())
        .unwrap();
    target_ltfs.commit().unwrap();
    TapeDrive::new(&device).unload().unwrap();
    library
        .insert_cartridge(seed.cartridge(target_barcode).unwrap(), 2)
        .unwrap();
    let intake = root.join("native-rename-second-volume.json");
    client.prepare_control(&serial, namespace, json!({
        "kind":"media-import","barcode":target_barcode,"volume":target_volume,"pool":pool,"path":"/","merge_tapes":true,
    })).unwrap().save_new(&intake).unwrap();
    unload_commands.store(0, Ordering::Release);
    wait_for_task(&intake);
    assert_eq!(unload_commands.swap(usize::MAX, Ordering::AcqRel), 1);

    let refresh = root.join("native-in-place-refresh.json");
    client.prepare_control(&serial, namespace, json!({
        "kind":"media-import","barcode":target_barcode,"volume":target_volume,"pool":pool,"path":"/","merge_tapes":true,
    })).unwrap().save_new(&refresh).unwrap();
    unload_commands.store(0, Ordering::Release);
    wait_for_task(&refresh);
    assert_eq!(unload_commands.swap(usize::MAX, Ordering::AcqRel), 0);

    use tape_rs::client::fdb::{RenameCondition, RenameSpec};
    let rename = root.join("native-two-volume-rename");
    node_client
        .prepare_rename(
            &serial,
            &RenameSpec {
                pool,
                from: "/hello".into(),
                to: "/rename-target".into(),
                condition: RenameCondition {
                    source: version("/hello"),
                    source_parent: version("/"),
                    destination_parent: version("/"),
                    target: Some(version("/rename-target")),
                },
                no_replace: false,
            },
            &rename,
        )
        .unwrap();
    let renamed = node_client.run_rename_saved(&rename).unwrap();
    assert_eq!(node_client.run_rename_saved(&rename).unwrap(), renamed);
    assert!(node_client.stat(&serial, pool, "/hello").unwrap().is_none());
    let path = root.join("native-rename-reread");
    let mut reread = fs::File::create(&path).unwrap();
    node_client
        .download_to_scoped(&serial, namespace, pool, "/rename-target", &mut reread)
        .unwrap();
    assert_eq!(fs::read(path).unwrap(), payload);

    let (exec, _) = channel();
    let (node, _) = channel();
    let s3 = TestHttpServer::start(tape_rs::daemon::http::s3::drive_write_router(
        catalog.clone(),
        [(serial.clone(), route)].into(),
        Arc::new(RuntimeContext {
            files: FileService::new(root.join("s3-gateway")).unwrap(),
            status: Arc::new(Mutex::new(RaftNodeStatus::default())),
            exec: Mutex::new(exec),
            node: Mutex::new(node),
            client_addrs: Default::default(),
            wait_timeout: Duration::from_secs(15),
        }),
        Default::default(),
        drives,
        [serial.clone()].into(),
    ));
    let bucket = tape_rs::daemon::http::s3::bucket_name(&serial, &pool.to_string());
    let created = format!("/{bucket}/s3-before");
    let renamed = format!("/{bucket}/s3-after");
    let put = s3.request_body("PUT", &created, Some("Content-Length: 3\r\n"), b"s3!");
    assert_eq!(put.0, 200, "{}", String::from_utf8_lossy(&put.2));
    let rename_query = format!("{renamed}?renameObject");
    let rename_headers = "x-amz-rename-source: s3-before\r\nx-amz-client-token: s3-native-rename\r\nContent-Length: 0\r\n";
    for _ in 0..2 {
        let response = s3.request("PUT", &rename_query, Some(rename_headers));
        assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
    }
    assert_eq!(s3.request("GET", &created, None).0, 404);
    assert_eq!(s3.request("GET", &renamed, None).2, b"s3!");
    let response = s3.request("DELETE", &renamed, Some("Content-Length: 0\r\n"));
    assert_eq!(response.0, 204, "{}", String::from_utf8_lossy(&response.2));
    assert_eq!(s3.request("GET", &renamed, None).0, 404);
    drop(s3);
    if fuse {
        check_fuse(&root, &http.address, &serial, namespace, pool);
        let verification = root.join("fuse-unrelated-file-readback");
        client
            .download_new(&serial, pool, "/rename-target", &verification)
            .unwrap();
        assert_eq!(fs::read(verification).unwrap(), payload);
        drop(http);
        stop_native_actors(actors);
        drop(contexts);
        fs::remove_dir_all(root).unwrap();
        return;
    }

    // Repeating the same request needs no frozen HTTP nodes or legacy executor.
    let retry = invoke(namespace);
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert!(!invoke(Uuid::new_v4()).status.success());

    let monitor = |barcode| {
        rt.block_on(catalog.active_tape_monitor(&serial, route, barcode))
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(35);
    let drive = loop {
        if let Some(sample) = monitor(barcode).and_then(|record| record.sample) {
            assert_eq!(sample.write_protected, Some(false));
            assert!(sample.data.is_some() && sample.index.is_some());
            break sample.drive_serial;
        }
        assert!(Instant::now() < deadline, "逐驱 TapeAlert 周期监控未发布");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(drive.starts_with("SIMDRV"));
    let owner = (0..library.drive_count())
        .find(|index| library.loaded_barcode(*index).as_deref() == Some(barcode))
        .expect("改名后源正文仍在已装卷");
    read_fault.store(true, Ordering::Release);
    let (reply, response) = channel();
    actors[owner]
        .exec
        .send(ExecRequest::ReadLoadedDrive {
            round: 100 + owner as u64,
            volume,
            target: tape_rs::daemon::executor::LoadedRead::File {
                path: String::from_utf8(
                    tape_rs::managed_catalog::pool_catalog_path(pool, b"/rename-target").unwrap(),
                )
                .unwrap(),
                pool,
                object: None,
            },
            reply,
        })
        .unwrap();
    let result = response.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(matches!(result, Err(ReadError::Lost(_))), "{result:?}");
    assert!(!read_fault.load(Ordering::Acquire), "{result:?}");
    let monitor = monitor(barcode).unwrap();
    assert_eq!(monitor.state(), "need_replace");
    assert_eq!(monitor.last_error.unwrap().cdb[0], cdb::opcode::READ_6);

    drop(http);
    stop_native_actors(actors);
    drop(contexts);
    fs::remove_dir_all(root).unwrap();
}

fn check_fuse(root: &std::path::Path, endpoint: &str, serial: &str, namespace: Uuid, pool: Uuid) {
    use std::process::{Child, Command, Stdio};

    struct Mount {
        child: Child,
        path: std::path::PathBuf,
    }
    impl Drop for Mount {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let _ = Command::new("fusermount3")
                    .args(["-u", "-z"])
                    .arg(&self.path)
                    .status();
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    let binary = std::env::var_os("TAPE_RS_FDB_FUSE_BIN").expect("需要实际 tape-fuse 可执行文件");
    let path = root.join("fuse");
    fs::create_dir(&path).unwrap();
    let log_path = root.join("fuse.log");
    let log = fs::File::create(&log_path).unwrap();
    let child = Command::new(binary)
        .args([
            "-e",
            endpoint,
            "--library",
            serial,
            "--pool",
            &pool.to_string(),
            "--fdb-namespace",
            &namespace.to_string(),
            "--fdb-journal-dir",
        ])
        .arg(root.join("fuse-journal"))
        .arg("--cache-dir")
        .arg(root.join("fuse-cache"))
        .arg(&path)
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    let mut mount = Mount { child, path };
    let deadline = Instant::now() + Duration::from_secs(15);
    while !fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .any(|line| line.split_whitespace().nth(4) == mount.path.to_str())
    {
        assert!(
            mount.child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "{}",
            fs::read_to_string(&log_path).unwrap()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let source = mount.path.join("fuse-source");
    let destination = mount.path.join("fuse-dest");
    use std::io::Write;
    let mut file = fs::File::create_new(&source).unwrap();
    file.write_all(b"fuse data").unwrap();
    file.sync_all()
        .unwrap_or_else(|error| panic!("{error}\n{}", fs::read_to_string(&log_path).unwrap()));
    drop(file);
    assert_eq!(fs::read(&source).unwrap(), b"fuse data");
    let mut file = fs::File::options()
        .write(true)
        .truncate(true)
        .open(&source)
        .unwrap();
    file.write_all(b"fuse overwrite").unwrap();
    file.sync_all()
        .unwrap_or_else(|error| panic!("{error}\n{}", fs::read_to_string(&log_path).unwrap()));
    drop(file);
    fs::rename(&source, &destination).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), b"fuse overwrite");
    fs::remove_file(&destination).unwrap();
    assert_eq!(
        fs::metadata(&destination).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(
        Command::new("fusermount3")
            .arg("-u")
            .arg(&mount.path)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        mount.child.wait().unwrap().success(),
        "{}",
        fs::read_to_string(log_path).unwrap()
    );
}

pub(super) fn stop_native_actors(actors: Vec<LibraryRuntime>) {
    let (done, stopped) = channel();
    for actor in &actors {
        actor.status.lock().unwrap().shutting_down = true;
        actor
            .exec
            .send(ExecRequest::Shutdown {
                done: Some(done.clone()),
            })
            .unwrap();
    }
    for _ in actors {
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

pub(super) fn start_native_actor(
    actor: &LibraryRuntime,
    received: &std::sync::mpsc::Receiver<NodeInput>,
    node: u8,
    frozen: u64,
    round: u64,
) {
    let permit = Arc::new(Permission::default());
    let renew = |phase| {
        // This fixture grants permission once, without the production renewal loop.
        let deadline = Instant::now() + RECLAIM_WAIT + Duration::from_secs(120);
        assert!(permit.renew(round, phase, deadline));
    };
    let next = || {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            let event = received
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap();
            if let NodeInput::Library { event, .. } = event
                && let NodeInput::Exec(event) = *event
                && !matches!(event, ExecEvent::Capability { .. })
            {
                return event;
            }
        }
    };
    actor
        .exec
        .send(ExecRequest::AttachPermission {
            permission: permit.clone(),
        })
        .unwrap();
    renew(Phase::Fencing);
    actor.exec.send(ExecRequest::Takeover { round }).unwrap();
    let event = next();
    assert!(matches!(event, ExecEvent::Fenced { .. }), "{event:?}");
    renew(Phase::Execution);
    actor.exec.send(ExecRequest::Recover { round }).unwrap();
    let event = next();
    assert!(matches!(event, ExecEvent::Serving { .. }), "{event:?}");
    renew(Phase::Serving);
    let mut status = actor.status.lock().unwrap();
    status.id = u64::from(node);
    status.catalog_frozen_index = Some(frozen);
    status.executor = Some(Executor {
        node: u64::from(node),
        round,
        term: 7,
        fenced: true,
    });
    status.executor_ready = true;
}
