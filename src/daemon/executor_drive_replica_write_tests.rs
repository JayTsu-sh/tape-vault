//! Simulated drives and real S3, archive queries, and FoundationDB.
use super::*;
use crate::daemon::{
    drive_read::spawn_loaded_drive_reader, multilib::LibraryRuntime, net::NodeInput, s3,
};
use crate::replicated_pool::{CreateReplicatedPool, ReplicatedPoolMember};
use crate::scsi::device::ScsiResult;
use http_body_util::BodyExt;
use std::sync::Condvar;

const PAYLOAD: &[u8] = b"each member has the whole object";
const REPLACEMENT: &[u8] = b"replacement is complete on each member";
const SINGLE_DRIVE: &[u8] = b"same body on the sole available drive";
const IMPORTED: &[u8] = b"body imported from the original LTFS index";

struct NativeDevices {
    library: SimLibrary,
    serial: String,
}

impl DeviceProvider for NativeDevices {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        let mut devices = vec![ManagedDevice {
            name: "模拟机械手".into(),
            serial: self.serial.clone(),
            kind: DeviceKind::Changer,
            dev: Box::new(self.library.changer_as(2)),
        }];
        for drive in 0..2 {
            devices.push(ManagedDevice {
                name: format!("模拟驱动器 {drive}"),
                serial: format!("SIMDRV{drive:04}"),
                kind: DeviceKind::Drive,
                dev: Box::new(self.library.drive_as(drive, 2)),
            });
        }
        Ok(devices)
    }
}

#[derive(Default)]
struct Writes {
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

impl TapeTransport for Observed {
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn execute_no_data(&self, cdb: &[u8], ms: u32) -> Result<ScsiResult> {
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
        fdb_observations_fixture::make_status(owner, round, route.frozen_index)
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
    run_replica_writes(false);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用模拟带库的一台驱动器"]
fn s3_replica_members_rotate_a_single_drive() {
    run_replica_writes(true);
}

fn run_replica_writes(single: bool) {
    let _ = env_logger::builder().is_test(true).try_init();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()
        .unwrap();
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("REPD-{ns}");
    let challenge = Uuid::new_v4();
    let barriers: Vec<_> = (1..=3)
        .map(|id| {
            json!({
                "version":1,"library_serial":serial,"challenge":challenge,"node_id":id,"term":7,
                "leader":2,"role":if id==2 {"Leader"} else {"Follower"},
                "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
                "applied_index":92,"executor_absent":true,"catalog_pending":false,
                "shutting_down":false,"catalog_empty":true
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
    let round = route.initial_owner_epoch;
    let owner = start_owner(&rt, &root, &catalog, &serial, route, round, |_| {
        NativeDevices {
            library: sim.clone(),
            serial: serial.clone(),
        }
    });
    owner.take_over(round);
    run_management(
        &owner.client,
        &serial,
        ManagementIntent::LibraryRescan,
        &root.join("rescan.json"),
    );
    let pool = Uuid::new_v4();
    let members = [Uuid::new_v4(), Uuid::new_v4()];
    owner
        .client
        .create_replicated_pool(&CreateReplicatedPool {
            version: 1,
            id: pool,
            name: "drive-replicas".into(),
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
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let job = owner.client.replicated_pool_status(pool).unwrap();
        if job["status"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "建池未结清 {job}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let gateway = owner.http.clone();
    owner.stop();
    // Use the changer to attach native home addresses to both loaded cartridges.
    let changer = sim.changer_as(2);
    let mut changer = MediumChanger::new(&changer);
    let map = changer.load_address_map().unwrap().clone();
    for (index, tape) in tapes.into_iter().enumerate() {
        let inventory = changer.read_all_status().unwrap();
        let row = inventory
            .iter()
            .find(|row| row.volume_tag.as_deref() == Some(tape))
            .unwrap();
        let destination = if single && index == 1 {
            map.storage_start + index as u16
        } else {
            map.dt_start + index as u16
        };
        if row.address != destination {
            if row.element_type == crate::changer::element::ElementType::DataTransfer {
                TapeDrive::new(&sim.drive_as(usize::from(row.address - map.dt_start), 2))
                    .unload()
                    .unwrap();
            }
            changer.move_medium(row.address, destination).unwrap();
        }
        if !single || index == 0 {
            TapeDrive::new(&sim.drive_as(index, 2)).load().unwrap();
        }
    }
    let writes = Arc::new(Writes::default());
    let mut runtimes = Vec::new();
    let mut handles = Vec::new();
    let start_writer = |index, node, round| {
        let (events, received) = mpsc::channel();
        let library = sim.clone();
        let observed = writes.clone();
        let (runtime, handle) = spawn_loaded_drive_reader(
            FdbOwnerControl {
                catalog: catalog.clone(),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            format!("SIMDRV{index:04}"),
            node,
            FileService::new(root.join(format!("drive-{index}-{node}"))).unwrap(),
            events,
            move || {
                Ok(Box::new(Observed {
                    inner: library.drive_as(index, u32::from(node)),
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
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let admin_router = fdb_http::owner_router(
        catalog.clone(),
        routes.clone(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let admin_address = listener.local_addr().unwrap();
    let admin_server = rt.spawn(async move { axum::serve(listener, admin_router).await.unwrap() });
    let client = FdbClient::new([admin_address.to_string()]).unwrap();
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
    type Drives = Vec<crate::daemon::drive_read::LoadedDriveReader>;
    let router = |handles: Drives, recalls: bool, peers: std::collections::HashMap<u64, String>| {
        s3::fdb_drive_write_router(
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
        views[1].context = Arc::new(HttpContext {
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
    let stop = |runtime: LibraryRuntime| {
        let (done, stopped) = mpsc::channel();
        runtime
            .exec
            .send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    };
    if single {
        let (events, received) = mpsc::channel();
        let library = sim.clone();
        let changer_runtime = crate::daemon::drive_recall::spawn_drive_recall_changer(
            FdbOwnerControl {
                catalog: catalog.clone(),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            vec!["SIMDRV0000".into()],
            13,
            FileService::new(root.join("replica-changer")).unwrap(),
            events,
            move || Ok(Box::new(library.changer_as(13))),
        )
        .unwrap();
        start_drive(&changer_runtime, &received, 13, route, 700);
        runtimes.push((changer_runtime, received));
        let (address, server) = start_http(router(handles.clone(), true, Default::default()));
        let imported = rt
            .block_on(catalog.replica_file(pool, "/imported", &routes))
            .unwrap()
            .unwrap();
        assert_eq!(imported.copies.len(), 1);
        let selection = &imported.copies[0];
        let drive_owner = crate::managed_catalog::DriveReadOwner {
            drive: "SIMDRV0000".into(),
            claim: crate::managed_catalog::DriveReadClaim {
                node: 10,
                round: 700,
            },
            volume: rt
                .block_on(catalog.replica_read_volume(selection, route))
                .unwrap(),
        };
        let assert_no_layout = || {
            let source = rt
                .block_on(catalog.resolve_replica_read_on_drive(selection, route, &drive_owner))
                .unwrap();
            assert!(source.layout_binding().is_none());
        };
        assert_no_layout();
        let (status, _, body) = rt.block_on(s3_request(
            address,
            "GET",
            &format!("/replica-{pool}/imported"),
            None,
            b"",
        ));
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert_eq!(body, IMPORTED);
        assert_no_layout();
        let serial_op = Uuid::new_v4();
        let result = rt.block_on(s3_request(
            address,
            "PUT",
            &format!("/replica-{pool}/single"),
            Some(serial_op),
            SINGLE_DRIVE,
        ));
        assert_eq!(result.0, 200, "{}", String::from_utf8_lossy(&result.2));
        assert_eq!(writes.serial.lock().unwrap().as_slice(), &[0, 0]);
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
        let (status, _, body) = rt.block_on(s3_request(address, "GET", &path, None, b""));
        assert_eq!(status, 200);
        assert_eq!(body, PAYLOAD);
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
