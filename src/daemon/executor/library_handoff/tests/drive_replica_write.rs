//! Simulated drives exercised through native HTTP, S3 and FoundationDB.
use super::*;
use crate::daemon::{drive::spawn_drive_actor, http::s3, multilib::LibraryRuntime, net::NodeInput};
use crate::managed_catalog::{ActiveLibraryRoute, DeviceClaim};
use crate::replicated_pool::{CreateReplicatedPool, ReplicatedPoolMember};
use crate::scsi::device::ScsiResult;
use crate::scsi::reservation::FenceOutcome;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use std::sync::Condvar;

mod fuse_crash;

const PAYLOAD: &[u8] = b"each member has the whole object";
const REPLACEMENT: &[u8] = b"replacement is complete on each member";
const SINGLE_DRIVE: &[u8] = b"same body on the sole available drive";
const IMPORTED: &[u8] = b"body imported from the original LTFS index";

#[derive(Default)]
struct Writes {
    unloads: std::sync::atomic::AtomicUsize,
    drives: Mutex<Vec<usize>>,
    arrived: Condvar,
    replacement: Mutex<(Vec<usize>, bool)>,
    replacement_changed: Condvar,
    serial: Mutex<Vec<usize>>,
}

struct Observed {
    inner: crate::scsi::sim::SimTransport,
    writes: Arc<Writes>,
    drive: usize,
}

impl ScsiTransport for Observed {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn element_media_identity(&self, address: u16) -> Option<Uuid> {
        self.inner.element_media_identity(address)
    }
    fn execute_no_data(&self, cdb: &[u8], ms: u32) -> Result<ScsiResult> {
        if cdb[0] == cdb::opcode::LOAD_UNLOAD && cdb[4] & 1 == 0 {
            self.writes
                .unloads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.execute_no_data(cdb, ms)
    }
    fn execute_read(&self, cdb: &[u8], bytes: &mut [u8], ms: u32) -> Result<ScsiResult> {
        self.inner.execute_read(cdb, bytes, ms)
    }
    fn execute_write(&self, cdb: &[u8], bytes: &[u8], ms: u32) -> Result<ScsiResult> {
        let result = self.inner.execute_write(cdb, bytes, ms)?;
        if cdb[0] == cdb::opcode::WRITE_6 && bytes == PAYLOAD {
            let mut drives = self.writes.drives.lock().unwrap();
            drives.push(self.drive);
            self.writes.arrived.notify_all();
            let (_drives, deadline) = self
                .writes
                .arrived
                .wait_timeout_while(drives, Duration::from_secs(8), |seen| {
                    !seen.contains(&0) || !seen.contains(&1)
                })
                .unwrap();
            if deadline.timed_out() {
                return Err(TapeError::NotReady("两个成员的正文写入未重叠".into()));
            }
        }
        if cdb[0] == cdb::opcode::WRITE_6 && bytes == REPLACEMENT {
            let mut state = self.writes.replacement.lock().unwrap();
            state.0.push(self.drive);
            self.writes.replacement_changed.notify_all();
            if self.drive == 1 && state.0.iter().filter(|&&drive| drive == 1).count() == 1 {
                let (_state, timeout) = self
                    .writes
                    .replacement_changed
                    .wait_timeout_while(state, Duration::from_secs(18), |state| !state.1)
                    .unwrap();
                assert!(!timeout.timed_out(), "测试未释放故障成员");
                return Err(TapeError::NotReady(
                    "模拟正文已追加，索引提交前旧通路中断".into(),
                ));
            }
        }
        if cdb[0] == cdb::opcode::WRITE_6 && bytes == SINGLE_DRIVE {
            self.writes.serial.lock().unwrap().push(self.drive);
        }
        Ok(result)
    }
}

pub(in crate::daemon::executor::library_handoff::tests) fn start_drive(
    runtime: &LibraryRuntime,
    received: &Receiver<NodeInput>,
    owner: u8,
    route: ActiveLibraryRoute,
    round: u64,
) {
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
    *runtime.status.lock().unwrap() =
        observations_fixture::make_status(owner, round, route.frozen_index)
            .lock()
            .unwrap()
            .clone();
}

async fn s3_request(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    operation: Option<Uuid>,
    body: &[u8],
) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    s3_request_with_headers(address, method, path, operation, body, &[]).await
}

async fn s3_request_with_headers(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    operation: Option<Uuid>,
    body: &[u8],
    headers: &[(&str, &str)],
) -> (u16, axum::http::HeaderMap, Vec<u8>) {
    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", address.to_string());
    if let Some(operation) = operation {
        request = request.header("x-tapers-operation", operation.to_string());
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    if method == "PUT" {
        request = request.header("content-length", body.len());
    }
    let response = tokio::time::timeout(
        Duration::from_secs(35),
        sender.send_request(request.body(axum::body::Body::from(body.to_vec())).unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    let (parts, body) = response.into_parts();
    (
        parts.status.as_u16(),
        parts.headers,
        body.collect().await.unwrap().to_bytes().to_vec(),
    )
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用同一模拟带库的双驱"]
fn s3_replica_members_write_complete_bodies_in_parallel() {
    run_replica_writes(false, false);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用模拟带库的一台驱动器"]
fn s3_replica_members_rotate_a_single_drive() {
    run_replica_writes(true, false);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用模拟单驱与原生 HTTP"]
fn native_replica_resumes_from_committed_member_on_single_drive() {
    run_replica_writes(true, true);
}

fn assert_fuse_remount_recovers_archive(
    root: &std::path::Path,
    pool: Uuid,
    fault_address: std::net::SocketAddr,
    address: std::net::SocketAddr,
    writes: &Writes,
) {
    use crate::tapefs::{ROOT_INO, ReplicatedPoolBackend, TapeFs};

    const NAME: &str = "fuse-lost-reply";
    const PATH: &str = "/fuse-lost-reply";
    let journal = root.join("fuse-journal");
    let mount = |address: std::net::SocketAddr, cache| {
        let client = FdbClient::new([address.to_string()])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(30));
        let backend = ReplicatedPoolBackend::new(client, pool, Some(&journal)).unwrap();
        TapeFs::new(backend, root.join(cache)).unwrap()
    };
    let before = writes.serial.lock().unwrap().len();
    let fs = mount(fault_address, "fuse-cache-before");
    let (_, handle) = fs.create(ROOT_INO, NAME, true).unwrap();
    assert_eq!(
        fs.write(handle, 0, SINGLE_DRIVE).unwrap() as usize,
        SINGLE_DRIVE.len()
    );
    assert!(fs.flush(handle).is_err(), "FUSE 收到了应被拦截的提交回执");
    drop(fs);

    let entries = std::fs::read_dir(&journal)
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(entries.len(), 1);
    let saved = entries[0].path();
    let operation = Uuid::parse_str(entries[0].file_name().to_str().unwrap()).unwrap();
    let request = std::fs::read(saved.join("request.json")).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&request).unwrap();
    assert_eq!(record["pool"], json!(pool));
    assert_eq!(record["input"]["operation"], json!(operation));
    assert_eq!(record["input"]["path"], PATH);
    assert_eq!(std::fs::read(saved.join("payload")).unwrap(), SINGLE_DRIVE);
    assert!(!saved.join("committed").exists());

    let observer = FdbClient::new([address.to_string()]).unwrap();
    let receipt = observer.replicated_archive_status(pool, operation).unwrap();
    assert_eq!(receipt["status"], "committed");
    assert_eq!(receipt["path"], PATH);
    assert_eq!(receipt["file_version"], 1);
    assert_eq!(writes.serial.lock().unwrap().len(), before + 2);

    let fs = mount(address, "fuse-cache-after");
    assert_eq!(std::fs::read(saved.join("request.json")).unwrap(), request);
    assert!(saved.join("committed").is_file());
    assert!(!saved.join("payload").exists());
    assert_eq!(
        observer.replicated_archive_status(pool, operation).unwrap(),
        receipt
    );
    let file = fs.lookup(ROOT_INO, NAME).unwrap();
    let handle = fs.open(file.ino, nix::libc::O_RDONLY).unwrap();
    assert_eq!(fs.read(handle, 0, 4096).unwrap(), SINGLE_DRIVE);
    fs.release(handle);
    assert_eq!(writes.serial.lock().unwrap().len(), before + 2);
}

fn run_replica_writes(single: bool, native: bool) {
    run_native_sim(single, native, None);
}

fn run_native_sim(single: bool, native: bool, ordinary_fuse: Option<fuse_crash::Mode>) {
    exercise_native_sim(single, native, ordinary_fuse, false);
}

#[test]
#[ignore = "隔离 FDB 和 SimLibrary，原生 HTTP 归档重试"]
fn native_member_retry_preserves_rejected_unload() {
    exercise_native_sim(true, true, None, true);
}

fn exercise_native_sim(
    single: bool,
    native: bool,
    ordinary_fuse: Option<fuse_crash::Mode>,
    refuse: bool,
) {
    let _ = env_logger::builder().is_test(true).try_init();
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    if ordinary_fuse.is_some() {
        fuse_crash::assert_local_cluster(&cluster);
    }
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("REPD-{ns}");
    let challenge = Uuid::new_v4();
    let drive_serials = ["SIMDRV0000", "SIMDRV0001"];
    let barriers: Vec<_> = (1..=3)
        .map(|id| {
            json!({
                "version":1,"library_serial":serial,"challenge":challenge,"node_id":id,"term":7,
                "leader":2,"role":if id==2 {"Leader"} else {"Follower"},
                "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
                "applied_index":92,"executor_absent":true,"catalog_pending":false,
                "shutting_down":false,"catalog_empty":true,
                "devices":[serial, drive_serials[0], drive_serials[1]]
            })
        })
        .collect();
    let route = rt
        .block_on(catalog.initialize_native_library(
            ns,
            &verify_native_barriers(&serial, challenge, &barriers).unwrap(),
        ))
        .unwrap();
    let sim = SimLibrary::new(2, 4, 0);
    sim.enable_changer_pr();
    let tapes = ["REPD01L8", "REPD02L8"];
    for (index, tape) in tapes.into_iter().enumerate() {
        let seed = SimLibrary::new(1, 1, 0);
        seed.insert_cartridge(SimCartridge::blank(tape, 128 << 20), 0)
            .unwrap();
        seed.load_into_drive(tape, 0).unwrap();
        let drive = seed.drive(0);
        crate::ltfs::mkltfs::mkltfs(&drive, &Default::default()).unwrap();
        if single && index == 0 {
            let mut volume = crate::ltfs::volume::LtfsVolume::mount(&drive).unwrap();
            let mut input = IMPORTED;
            volume.append_file("/imported", &mut input).unwrap();
            volume.commit().unwrap();
        }
        TapeDrive::new(&drive).unload().unwrap();
        sim.insert_cartridge(seed.cartridge(tape).unwrap(), index)
            .unwrap();
    }
    let root = std::env::temp_dir().join(format!("tapers-drive-replica-{ns}"));
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let start_http = |router: axum::Router| {
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let address = listener.local_addr().unwrap();
        (
            address,
            rt.spawn(async move { axum::serve(listener, router).await.unwrap() }),
        )
    };
    let base_round = 100;
    let (events, received) = mpsc::channel();
    let changer = crate::daemon::changer::spawn_changer_actor(
        control.clone(),
        drive_serials.iter().map(ToString::to_string).collect(),
        2,
        events,
        true,
        {
            let sim = sim.clone();
            move || Ok(Box::new(sim.changer_as(2)))
        },
    )
    .unwrap();
    start_drive(&changer, &received, 2, route, base_round + 2);
    let mut setup = Vec::new();
    let mut readers = Vec::new();
    for (index, drive) in drive_serials.iter().enumerate() {
        let (events, received) = mpsc::channel();
        let (runtime, reader) = spawn_drive_actor(
            control.clone(),
            (*drive).into(),
            2,
            FileService::new(root.join(format!("setup-drive-{index}"))).unwrap(),
            events,
            true,
            {
                let sim = sim.clone();
                move || Ok(Box::new(sim.drive_as(index, 2)))
            },
        )
        .unwrap();
        setup.push((runtime, received));
        readers.push(reader);
    }
    let stop = |runtime: LibraryRuntime| {
        let (done, stopped) = mpsc::channel();
        runtime.status.lock().unwrap().shutting_down = true;
        runtime
            .exec
            .send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    };
    let gateway = readers[0].context.clone();
    let admin = catalog_http::drive_ha_writer_router(
        catalog.clone(),
        routes.clone(),
        Default::default(),
        Default::default(),
        readers,
        [(serial.clone(), changer.status.clone())].into(),
    )
    .unwrap();
    let (address, setup_server) = start_http(admin.clone());
    let setup_client = FdbClient::new([address.to_string()]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !rt
        .block_on(catalog.active_library_inventory(&serial, route))
        .unwrap()
        .is_some_and(|inventory| inventory["drives"].as_array().is_some())
    {
        assert!(Instant::now() < deadline, "机械手未发布原生库存");
        std::thread::sleep(Duration::from_millis(50));
    }
    if let Some(mode) = ordinary_fuse {
        for (index, (runtime, received)) in setup.iter().enumerate() {
            start_drive(runtime, received, 2, route, base_round + index as u64);
        }
        fuse_crash::run(
            mode, &root, &serial, ns, tapes[0], address, admin, start_http,
        );
        setup_server.abort();
        for (runtime, _) in setup {
            stop(runtime);
        }
        stop(changer);
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    let pool = Uuid::new_v4();
    let members = [Uuid::new_v4(), Uuid::new_v4()];
    setup_client
        .create_replicated_pool(&CreateReplicatedPool {
            version: 1,
            id: pool,
            name: format!("drive-replicas-{ns}"),
            created_at_millis: 1,
            members: tapes
                .into_iter()
                .enumerate()
                .map(|(index, tape)| ReplicatedPoolMember {
                    library_serial: serial.clone(),
                    namespace: ns,
                    logical_library: None,
                    pool_id: members[index],
                    name: format!("member-{index}"),
                    tapes: vec![tape.into()],
                    confirm_format: false,
                })
                .collect(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let job = setup_client.replicated_pool_status(pool).unwrap();
        if job["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|member| member["active_tape"]["progress"]["phase"] == "source_pending")
        {
            break;
        }
        assert!(Instant::now() < deadline, "原介质导入未开始：{job}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let (changer, setup_changer_node) = if native {
        stop(changer);
        let interrupted = DeviceClaim {
            node: 4,
            round: base_round + 3,
        };
        let device = sim.changer_as(u32::from(interrupted.node));
        let before = reservation::read_handoff_status(&device).unwrap();
        let previous = rt
            .block_on(catalog.begin_recall_changer(&serial, route, interrupted, &before))
            .unwrap()
            .unwrap();
        assert!(matches!(
            reservation::fence_expected(
                &device,
                interrupted.reservation(),
                Some(previous.reservation()),
            )
            .unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        let node = 3;
        let (events, received) = mpsc::channel();
        let library = sim.clone();
        let replacement = crate::daemon::changer::spawn_changer_actor(
            control.clone(),
            drive_serials.iter().map(ToString::to_string).collect(),
            node,
            events,
            true,
            move || Ok(Box::new(library.changer_as(u32::from(node)))),
        )
        .unwrap();
        start_drive(&replacement, &received, node, route, base_round + 4);
        (replacement, node)
    } else {
        (changer, 2)
    };
    // Both empty drives must be able to enter service while the already
    // admitted import is waiting for an eligible drive.
    if native {
        let interrupted = DeviceClaim {
            node: 1,
            round: base_round - 1,
        };
        let device = sim.drive_as(0, u32::from(interrupted.node));
        let before = reservation::read_handoff_status(&device).unwrap();
        let previous = rt
            .block_on(catalog.begin_drive_read_fence(
                &serial,
                route,
                drive_serials[0],
                interrupted,
                &before,
            ))
            .unwrap();
        assert!(previous.is_none());
        assert!(matches!(
            reservation::fence_expected(&device, interrupted.reservation(), None).unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        // The device completed fencing before the controller published the
        // idle drive in FDB.
    }
    for (index, (runtime, received)) in setup.iter().enumerate() {
        start_drive(runtime, received, 2, route, base_round + index as u64);
    }
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let job = setup_client.replicated_pool_status(pool).unwrap();
        if job["status"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "建池未结清 {job}");
        std::thread::sleep(Duration::from_millis(50));
    }
    setup_server.abort();
    for (drive, _) in setup {
        stop(drive);
    }
    stop(changer);
    // Use the changer to attach native home addresses to both loaded cartridges.
    let changer = sim.changer_as(u32::from(setup_changer_node));
    let mut changer = MediumChanger::new(&changer);
    let map = changer.load_address_map().unwrap().clone();
    let inventory = changer.read_all_status().unwrap();
    for (index, tape) in tapes.into_iter().enumerate() {
        let row = inventory
            .iter()
            .find(|row| row.volume_tag.as_deref() == Some(tape))
            .unwrap();
        if row.element_type == crate::changer::element::ElementType::DataTransfer {
            TapeDrive::new(&sim.drive_as(usize::from(row.address - map.dt_start), 2))
                .unload()
                .unwrap();
            changer
                .move_medium(row.address, map.storage_start + index as u16)
                .unwrap();
        }
    }
    // Setup moved media outside the drive actors. Confirm both storage
    // placements before constructing a different simulated drive layout.
    let snapshot = changer.read_all_status().unwrap();
    for (index, tape) in tapes.iter().enumerate() {
        assert!(
            snapshot
                .iter()
                .any(|r| r.address == map.storage_start + index as u16
                    && r.volume_tag.as_deref() == Some(*tape))
        );
        assert!(
            snapshot
                .iter()
                .any(|r| r.address == map.dt_start + index as u16 && !r.full)
        );
        rt.block_on(catalog.fixture_drive_returned(ns, &serial, drive_serials[index]));
    }
    for index in 0..tapes.len() {
        if !single || index == usize::from(native) {
            let destination = map.dt_start + if single { 0 } else { index as u16 };
            changer
                .move_medium(map.storage_start + index as u16, destination)
                .unwrap();
        }
    }
    for index in 0..if single { 1 } else { 2 } {
        TapeDrive::new(&sim.drive_as(index, 2)).load().unwrap();
    }
    if single {
        // Setup moved both tapes outside the actors. Reconcile the second
        // drive too, without advertising it as a destination for this test.
        let parked = DeviceClaim {
            node: 4,
            round: 600,
        };
        let second = sim.drive_as(1, u32::from(parked.node));
        let observed = reservation::read_handoff_status(&second).unwrap();
        let prior = rt
            .block_on(catalog.begin_drive_read_fence(
                &serial,
                route,
                drive_serials[1],
                parked,
                &observed,
            ))
            .unwrap();
        assert!(matches!(
            reservation::fence_expected(
                &second,
                parked.reservation(),
                prior.map(|p| p.reservation())
            )
            .unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        assert!(
            changer
                .read_all_status()
                .unwrap()
                .iter()
                .any(|r| r.address == map.dt_start + 1 && !r.full)
        );
        reservation::verify_holder(&second, parked.reservation()).unwrap();
        rt.block_on(catalog.confirm_idle_read_drive(
            &serial,
            route,
            drive_serials[1],
            parked,
            (0, 0),
        ))
        .unwrap();
    }
    let writes = Arc::new(Writes::default());
    let mut runtimes = Vec::new();
    let mut handles = Vec::new();
    let start_writer = |index, node, round| {
        let (events, received) = mpsc::channel();
        let library = sim.clone();
        let observed = writes.clone();
        let (runtime, handle) = spawn_drive_actor(
            DeviceCatalog {
                catalog: catalog.clone(),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            format!("SIMDRV{index:04}"),
            node,
            FileService::new(root.join(format!("drive-{index}-{node}"))).unwrap(),
            events,
            true,
            move || {
                Ok(Box::new(Observed {
                    inner: {
                        let device = library.drive_as(index, u32::from(node));
                        if refuse {
                            use crate::scsi::sim::{Fault, FaultAction};
                            device.inject(Fault {
                                opcode: cdb::opcode::LOAD_UNLOAD,
                                action: FaultAction::CheckCondition {
                                    sense_key: 5,
                                    asc: 0x24,
                                    ascq: 0,
                                },
                                after: 0,
                                remaining: 0,
                            });
                        }
                        device
                    },
                    writes: observed.clone(),
                    drive: index,
                }))
            },
        )
        .unwrap();
        start_drive(&runtime, &received, node, route, round);
        (runtime, received, handle)
    };
    for index in 0..if single { 1 } else { 2 } {
        let (runtime, received, handle) = start_writer(index, 10 + index as u8, 700);
        handles.push(handle);
        runtimes.push((runtime, received));
    }
    let admin_router = catalog_http::drive_ha_router(
        catalog.clone(),
        routes.clone(),
        Default::default(),
        None,
        Vec::new(),
        Default::default(),
    )
    .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let admin_address = listener.local_addr().unwrap();
    let admin_server = rt.spawn(async move { axum::serve(listener, admin_router).await.unwrap() });
    let client = FdbClient::new([admin_address.to_string()]).unwrap();
    type Drives = Vec<crate::daemon::drive::DriveHandle>;
    let router = |handles: Drives, recalls: bool, peers: std::collections::HashMap<u64, String>| {
        s3::drive_write_router(
            catalog.clone(),
            routes.clone(),
            gateway.clone(),
            peers,
            handles,
            if recalls {
                [serial.clone()].into()
            } else {
                Default::default()
            },
        )
    };
    let two_servers = |handles: &Drives, remote_node: u64, drop_ack: Arc<AtomicBool>| {
        use axum::response::IntoResponse;
        let peer =
            router(handles.clone(), false, Default::default()).layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let flag = drop_ack.clone();
                    async move {
                        let member =
                            req.method() == "PUT" && req.uri().path().contains("/archives/");
                        let response = next.run(req).await;
                        if member
                            && response.status() == 200
                            && flag.swap(false, std::sync::atomic::Ordering::SeqCst)
                        {
                            axum::http::StatusCode::GATEWAY_TIMEOUT.into_response()
                        } else {
                            response
                        }
                    }
                },
            ));
        let (peer_address, peer_server) = start_http(peer);
        let mut views = handles.clone();
        let context = views[1].context.clone();
        let mut status = context.status.lock().unwrap().clone();
        // The ingress sees the Raft claim but its node ID differs from the peer.
        status.id = 10;
        views[1].context = Arc::new(RuntimeContext {
            files: context.files.clone(),
            status: Arc::new(Mutex::new(status)),
            exec: Mutex::new(context.exec.lock().unwrap().clone()),
            node: Mutex::new(context.node.lock().unwrap().clone()),
            client_addrs: Default::default(),
            wait_timeout: context.wait_timeout,
        });
        let (ingress, server) = start_http(router(
            views,
            false,
            [(remote_node, peer_address.to_string())].into(),
        ));
        ((ingress, server), (peer_address, peer_server))
    };
    if single {
        let (events, received) = mpsc::channel();
        let library = sim.clone();
        let changer_runtime = crate::daemon::changer::spawn_changer_actor(
            DeviceCatalog {
                catalog: catalog.clone(),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            vec!["SIMDRV0000".into(), "SIMDRV0001".into()],
            13,
            events,
            true,
            move || Ok(Box::new(library.changer_as(13))),
        )
        .unwrap();
        start_drive(&changer_runtime, &received, 13, route, 700);
        runtimes.push((changer_runtime, received));
        let native_router = |drives: Drives, peers| {
            catalog_http::drive_ha_writer_router(
                catalog.clone(),
                routes.clone(),
                peers,
                Default::default(),
                drives,
                Default::default(),
            )
            .unwrap()
        };
        let lost_ack = Arc::new(AtomicBool::new(true));
        let (app, peer) = if native {
            let flag = lost_ack.clone();
            let peer = native_router(handles.clone(), Default::default()).layer(
                axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let flag = flag.clone();
                        async move {
                            let member =
                                req.method() == "PUT" && req.uri().path().contains("/members/");
                            if member {
                                assert!(req.headers().contains_key("x-tapers-forwarded"));
                            }
                            let response = next.run(req).await;
                            if member
                                && response.status() == 202
                                && flag.swap(false, std::sync::atomic::Ordering::SeqCst)
                            {
                                use axum::response::IntoResponse;
                                axum::http::StatusCode::GATEWAY_TIMEOUT.into_response()
                            } else {
                                response
                            }
                        }
                    },
                ),
            );
            let (address, peer) = start_http(peer);
            let mut views = handles.clone();
            let context = views[0].context.clone();
            let mut status = context.status.lock().unwrap().clone();
            status.id = 14;
            views[0].context = Arc::new(RuntimeContext {
                files: context.files.clone(),
                status: Arc::new(Mutex::new(status)),
                exec: Mutex::new(context.exec.lock().unwrap().clone()),
                node: Mutex::new(context.node.lock().unwrap().clone()),
                client_addrs: Default::default(),
                wait_timeout: context.wait_timeout,
            });
            (
                native_router(views, [(10, address.to_string())].into()),
                Some((address, peer)),
            )
        } else {
            (router(handles.clone(), true, Default::default()), None)
        };
        let fault_app = native.then(|| {
            app.clone().layer(axum::middleware::from_fn(
                |req: axum::extract::Request, next: axum::middleware::Next| async move {
                    use axum::response::IntoResponse;

                    let archive = req.uri().path().contains("/archives/");
                    let read_status = req.method() == "GET";
                    let upload = req.method() == "PUT";
                    let response = next.run(req).await;
                    // The final member has committed. Withhold both its
                    // successful reply and the client's status fallback.
                    if archive && (read_status || upload && response.status() == 200) {
                        axum::http::StatusCode::GATEWAY_TIMEOUT.into_response()
                    } else {
                        response
                    }
                },
            ))
        });
        let (address, server) = start_http(app);
        let imported = rt
            .block_on(catalog.replica_file(pool, "/imported", &routes))
            .unwrap()
            .unwrap();
        assert_eq!(imported.copies.len(), 1);
        let selection = &imported.copies[0];
        let drive_owner = crate::managed_catalog::DriveReadOwner {
            drive: "SIMDRV0000".into(),
            claim: crate::managed_catalog::DeviceClaim {
                node: 10,
                round: 700,
            },
            volume: rt
                .block_on(catalog.replica_read_volume(selection, route))
                .unwrap(),
        };
        let imported_layout = || {
            let source = rt
                .block_on(catalog.resolve_replica_read_on_drive(selection, route, &drive_owner))
                .unwrap();
            source
                .layout_binding()
                .expect("导入发布必须绑定正文布局")
                .fingerprint()
                .unwrap()
        };
        // Native starts with the other member mounted. Only the mounted
        // member may be resolved against the drive owner.
        let published_layout = (!native).then(imported_layout);
        let serial_op = Uuid::new_v4();
        if native {
            use crate::replicated_pool::ReplicatedArchive;
            use sha2::{Digest, Sha256};

            let native = FdbClient::new([address.to_string()])
                .unwrap()
                .with_timeouts(Duration::ZERO, Duration::from_secs(30));
            if refuse {
                let input = ReplicatedArchive {
                    operation: serial_op,
                    path: "/refused".into(),
                    previous: None,
                    size: SINGLE_DRIVE.len() as u64,
                    sha256: Sha256::digest(SINGLE_DRIVE).into(),
                };
                native.admit_replicated_archive(pool, &input).unwrap();
                let url = format!(
                    "/v1/fdb/replicated-pools/{pool}/archives/{serial_op}/members/{}",
                    members[0]
                );
                for _ in 0..2 {
                    let (status, _, bytes) =
                        rt.block_on(s3_request(address, "PUT", &url, None, SINGLE_DRIVE));
                    let detail = String::from_utf8_lossy(&bytes);
                    assert_eq!(status, 409, "{detail}");
                    assert!(detail.contains("UNLOAD 已被设备拒绝"), "{detail}");
                    assert_eq!(writes.unloads.load(std::sync::atomic::Ordering::SeqCst), 1);
                    assert_eq!(sim.loaded_barcode(0).as_deref(), Some(tapes[1]));
                    assert!(writes.serial.lock().unwrap().is_empty());
                }
                // The recall is settled. A paused mount must also be visible
                // on another HTTP node, without relying on a pending recall.
                let name = drive_serials[0];
                let owner = rt
                    .block_on(catalog.active_drive_read_owner(&serial, route, name))
                    .unwrap()
                    .unwrap();
                let expected = rt
                    .block_on(catalog.current_recall_mount(&serial, route, &owner))
                    .unwrap();
                for paused in [true, false] {
                    rt.block_on(
                        catalog.set_drive_identity_wait(&serial, route, &owner, expected, paused),
                    )
                    .unwrap();
                    let (code, _, bytes) = rt.block_on(s3_request_with_headers(
                        address,
                        "GET",
                        &format!("/libraries/{serial}/admin/drives/{name}"),
                        None,
                        b"",
                        &[("x-tapers-catalog-namespace", &ns.to_string())],
                    ));
                    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&bytes));
                    let view: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    assert!(view["item"]["recall"].is_null(), "{view}");
                    assert_eq!(
                        view["item"]["state"],
                        if paused { "recovering" } else { "ready" },
                        "{view}"
                    );
                    if paused {
                        assert_eq!(view["item"]["reason"], "identity_unverified");
                    }
                    assert_eq!(
                        rt.block_on(
                            catalog.write_recall_drive(&serial, route, name, members[1], true)
                        )
                        .unwrap()
                        .is_none(),
                        paused
                    );
                }
                server.abort();
                peer.unwrap().1.abort();
                admin_server.abort();
                for (runtime, _) in runtimes {
                    stop(runtime);
                }
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            let path = root.join("native-imported");
            assert_eq!(sim.loaded_barcode(0).as_deref(), Some(tapes[1]));
            native
                .download_replicated_new(pool, "/imported", Some(members[0]), &path)
                .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), IMPORTED);
            assert_eq!(sim.loaded_barcode(0).as_deref(), Some(tapes[0]));
            let _verified_layout = imported_layout();

            let source = root.join("native-archive");
            std::fs::write(&source, SINGLE_DRIVE).unwrap();
            let input = ReplicatedArchive {
                operation: serial_op,
                path: "/single".into(),
                previous: None,
                size: SINGLE_DRIVE.len() as u64,
                sha256: Sha256::digest(SINGLE_DRIVE).into(),
            };
            native.admit_replicated_archive(pool, &input).unwrap();
            let member_path = format!(
                "/v1/fdb/replicated-pools/{pool}/archives/{serial_op}/members/{}",
                members[0]
            );
            let corrupt = vec![b'x'; SINGLE_DRIVE.len()];
            let rejected = rt.block_on(s3_request(address, "PUT", &member_path, None, &corrupt));
            assert_eq!(rejected.0, 422, "{}", String::from_utf8_lossy(&rejected.2));
            assert!(writes.serial.lock().unwrap().is_empty());
            let body = std::fs::File::open(&source).unwrap();
            let first = native
                .upload_replicated_member(pool, &input, members[0], &body)
                .unwrap();
            assert_eq!(first["status"], "waiting");
            assert!(!lost_ack.load(std::sync::atomic::Ordering::SeqCst));
            assert!(
                native
                    .replicated_file_stat(pool, "/single")
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                native
                    .upload_replicated_member(pool, &input, members[0], &body)
                    .unwrap(),
                first
            );
            drop(body);
            std::fs::remove_file(source).unwrap();
            let done = native.archive_replicated(pool, &input, None).unwrap();
            assert_eq!(done["status"], "committed");
            assert_eq!(done["members"][0]["commit"], first["members"][0]["commit"]);
            let download = root.join("native-download");
            native
                .download_replicated_new(pool, "/single", None, &download)
                .unwrap();
            assert_eq!(std::fs::read(download).unwrap(), SINGLE_DRIVE);
            let version = done["file_version"].as_u64().unwrap();
            let path = format!(
                "/v1/fdb/replicated-pools/{pool}/file?path=L3NpbmdsZQ&member={}&version={version}",
                members[1]
            );
            let (status, headers, bytes) = rt.block_on(s3_request_with_headers(
                address,
                "GET",
                &path,
                None,
                b"",
                &[("range", "bytes=1-3")],
            ));
            assert_eq!(status, 206, "{}", String::from_utf8_lossy(&bytes));
            assert_eq!(headers["x-tapers-file-version"], version.to_string());
            assert_eq!(bytes, SINGLE_DRIVE[1..4]);
            let (peer_address, peer_server) = peer.unwrap();
            let rejected = rt.block_on(s3_request_with_headers(
                peer_address,
                "GET",
                &path,
                None,
                b"",
                &[
                    ("x-tapers-forwarded", "1"),
                    ("x-tapers-native-replica-drive", "stale-target"),
                ],
            ));
            assert_eq!(rejected.0, 503, "{}", String::from_utf8_lossy(&rejected.2));
            let barcode = sim.loaded_barcode(0).expect("第二份副本已装载");
            assert_eq!(barcode, tapes[1]);
            let assignment = rt
                .block_on(catalog.tape_assignment(&serial, &barcode))
                .unwrap()
                .unwrap();
            let window = rt
                .block_on(catalog.active_management_window(&serial, route))
                .unwrap();
            let operation = Uuid::new_v4();
            let request = crate::managed_catalog::ManagementRequest::parse(json!({
                "version":1,"library":serial,"namespace":ns,"operation":operation,
                "epoch":window.accepting,"change":{
                    "kind":"media-move","barcode":barcode,"destination":"homeslot",
                    "volume":assignment.volume_id,"pool":assignment.pool_id,"revision":assignment.revision,
                }
            })).unwrap();
            rt.block_on(catalog.admit_changer_move(&serial, route, &request))
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
            loop {
                let task = rt
                    .block_on(catalog.management_task(&serial, route, window.accepting, operation))
                    .unwrap()
                    .unwrap();
                if task["status"] == "succeeded" {
                    assert_eq!(task["result"]["barcode"], barcode);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "写驱原搬带任务未结清：{task}"
                );
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert_eq!(sim.loaded_barcode(0), None);
            let reread = rt.block_on(s3_request(address, "GET", &path, None, b""));
            assert_eq!(reread.0, 200);
            assert_eq!(reread.2, SINGLE_DRIVE);
            let (fault_address, fault_server) = start_http(fault_app.unwrap());
            assert_fuse_remount_recovers_archive(&root, pool, fault_address, address, &writes);
            fault_server.abort();
            let policy = crate::managed_catalog::ManagementRequest::parse(json!({
                "version":1,"library":serial,"namespace":ns,"operation":Uuid::new_v4(),
                "epoch":window.accepting,"change":{
                    "kind":"tape","barcode":barcode,"patch":{"online":false},
                    "volume":assignment.volume_id,"pool":assignment.pool_id,"revision":assignment.revision,
                }
            })).unwrap();
            let offline = rt
                .block_on(catalog.admit_drive_policy(&serial, route, &policy))
                .unwrap();
            assert_eq!(offline["status"], "succeeded");
            assert_eq!(offline["result"]["tape"]["online"], false);
            assert_eq!(
                rt.block_on(catalog.admit_drive_policy(&serial, route, &policy))
                    .unwrap(),
                offline
            );
            peer_server.abort();
        } else {
            let (status, _, body) = rt.block_on(s3_request(
                address,
                "GET",
                &format!("/replica-{pool}/imported"),
                None,
                b"",
            ));
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            assert_eq!(body, IMPORTED);
            assert_eq!(Some(imported_layout()), published_layout);
            let result = rt.block_on(s3_request(
                address,
                "PUT",
                &format!("/replica-{pool}/single"),
                Some(serial_op),
                SINGLE_DRIVE,
            ));
            assert_eq!(result.0, 200, "{}", String::from_utf8_lossy(&result.2));
        }
        assert_eq!(
            writes.serial.lock().unwrap().as_slice(),
            if native {
                &[0, 0, 0, 0][..]
            } else {
                &[0, 0][..]
            }
        );
        let receipt = client.replicated_archive_status(pool, serial_op).unwrap();
        assert_eq!(receipt["status"], "committed");
        for (index, member) in receipt["members"].as_array().unwrap().iter().enumerate() {
            assert_eq!(member["commit"]["barcode"], tapes[index]);
        }
        server.abort();
    } else {
        let lost_ack = Arc::new(AtomicBool::new(true));
        let ((address, server), (peer_address, peer_server)) =
            two_servers(&handles, 11, lost_ack.clone());
        let path = format!("/replica-{pool}/parallel");
        let operation = Uuid::new_v4();
        let (status, headers, body) =
            rt.block_on(s3_request(address, "PUT", &path, Some(operation), PAYLOAD));
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert_eq!(headers["x-tapers-operation"], operation.to_string());
        assert!(
            !lost_ack.load(std::sync::atomic::Ordering::SeqCst),
            "第二成员的 HTTP 回执未被拦截"
        );
        let mut seen = writes.drives.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen, vec![0, 1]);
        let (status, headers, body) = rt.block_on(s3_request(address, "GET", &path, None, b""));
        assert_eq!(status, 200);
        assert_eq!(body, PAYLOAD);
        let resumed = rt.block_on(s3_request_with_headers(
            peer_address,
            "GET",
            &path,
            None,
            b"",
            &[
                ("if-match", headers["etag"].to_str().unwrap()),
                ("range", "bytes=1-3"),
            ],
        ));
        assert_eq!(resumed.0, 206);
        assert_eq!(resumed.2, PAYLOAD[1..4]);
        let archived = client.replicated_archive_status(pool, operation).unwrap();
        assert_eq!(archived["status"], "committed");
        assert_eq!(archived["file_version"], 1);
        for (index, member) in archived["members"].as_array().unwrap().iter().enumerate() {
            assert_eq!(member["pool_id"], json!(members[index]));
            assert_eq!(member["commit"]["barcode"], tapes[index]);
        }

        for (node, member) in [address, peer_address].into_iter().zip(members) {
            let member = member.to_string();
            let result = rt.block_on(s3_request_with_headers(
                node,
                "GET",
                &path,
                None,
                b"",
                &[
                    ("x-tapers-forwarded", "1"),
                    ("x-tapers-loaded-replica", member.as_str()),
                    ("x-tapers-loaded-replica-version", "1"),
                    ("x-tapers-loaded-drive-round", "700"),
                ],
            ));
            assert_eq!(result.0, 200, "{}", String::from_utf8_lossy(&result.2));
            assert_eq!(Sha256::digest(result.2), Sha256::digest(PAYLOAD));
        }

        let replacement = Uuid::new_v4();
        let key = path.clone();
        let in_progress = rt.spawn(async move {
            s3_request(address, "PUT", &key, Some(replacement), REPLACEMENT).await
        });
        let (_state, deadline) = writes
            .replacement_changed
            .wait_timeout_while(
                writes.replacement.lock().unwrap(),
                Duration::from_secs(10),
                |state| !state.0.contains(&1),
            )
            .unwrap();
        assert!(!deadline.timed_out(), "覆盖写失败注入点未到达");
        drop(_state);
        let deadline = Instant::now() + Duration::from_secs(10);
        let partial = loop {
            let receipt = client.replicated_archive_status(pool, replacement).unwrap();
            if !receipt["members"][0]["commit"].is_null() {
                break receipt;
            }
            assert!(Instant::now() < deadline, "健康成员等待提交 {receipt}");
            std::thread::sleep(Duration::from_millis(30));
        };
        assert_eq!(partial["status"], "waiting");
        assert_eq!(partial["file_version"], 2);
        assert!(partial["members"][1]["commit"].is_null());
        assert_eq!(
            rt.block_on(s3_request(address, "GET", &path, None, b"")).2,
            PAYLOAD
        );
        writes.replacement.lock().unwrap().1 = true;
        writes.replacement_changed.notify_all();
        let failed = rt.block_on(in_progress).unwrap();
        assert!(matches!(failed.0, 503 | 504), "{failed:?}");
        let pending = client.replicated_archive_status(pool, replacement).unwrap();
        assert_eq!(
            pending["members"][0]["commit"],
            partial["members"][0]["commit"]
        );
        assert_eq!(pending["active_attempt"], true);
        assert_eq!(pending["status"], "waiting");

        server.abort();
        peer_server.abort();
        let (failed_runtime, _events) = runtimes.pop().unwrap();
        stop(failed_runtime);
        handles.pop();
        let (runtime, events, handle) = start_writer(1, 12, 701);
        handles.push(handle);
        runtimes.push((runtime, events));
        let ((address, server), (_, peer_server)) =
            two_servers(&handles, 12, Arc::new(AtomicBool::new(false)));
        let replay = rt.block_on(s3_request(
            address,
            "PUT",
            &path,
            Some(replacement),
            REPLACEMENT,
        ));
        assert_eq!(replay.0, 200, "{}", String::from_utf8_lossy(&replay.2));
        let receipt = client.replicated_archive_status(pool, replacement).unwrap();
        assert_eq!(receipt["status"], "committed");
        assert_eq!(receipt["file_version"], 2);
        assert_eq!(
            receipt["members"][0]["commit"],
            partial["members"][0]["commit"]
        );
        let repeated = rt.block_on(s3_request(
            address,
            "PUT",
            &path,
            Some(replacement),
            REPLACEMENT,
        ));
        assert_eq!(repeated.0, 200);
        assert_eq!(repeated.1["etag"], replay.1["etag"]);
        assert_eq!(
            client.replicated_archive_status(pool, replacement).unwrap(),
            receipt
        );
        assert_eq!(
            rt.block_on(s3_request(address, "GET", &path, None, b"")).2,
            REPLACEMENT
        );
        let mut attempts = writes.replacement.lock().unwrap().0.clone();
        attempts.sort();
        assert_eq!(attempts, [0, 1, 1]);

        server.abort();
        peer_server.abort();
    }
    admin_server.abort();
    for (runtime, _events) in runtimes {
        stop(runtime);
    }
    std::fs::remove_dir_all(root).unwrap();
}
