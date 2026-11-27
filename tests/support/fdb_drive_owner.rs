//! Drive ownership acceptance through the S3 TCP entry point and SimLibrary.
use super::*;
use std::collections::BTreeMap;
use std::sync::Condvar;

use tape_rs::daemon::{drive_read::spawn_loaded_drive_reader, fdb_http, http::HttpContext, s3};
use tape_rs::error::{Result, TapeError};
use tape_rs::scsi::{device::ScsiResult, reservation};

struct RestartableNetwork(Arc<Mutex<HashMap<u64, mpsc::Sender<NodeInput>>>>);

impl Network for RestartableNetwork {
    fn send(&self, message: Message) {
        if let Some(tx) = self.0.lock().unwrap().get(&message.to) {
            let _ = tx.send(NodeInput::Raft(Box::new(message)));
        }
    }
}

#[derive(Default)]
struct Reads {
    arrived: Mutex<u8>,
    both: Condvar,
}

struct ObservedDrive {
    inner: Box<dyn TapeTransport + Send>,
    reads: Arc<Reads>,
    enabled: Arc<AtomicBool>,
    body: &'static [u8],
    bit: u8,
}

impl TapeTransport for ObservedDrive {
    fn execute_no_data(&self, cdb: &[u8], ms: u32) -> Result<ScsiResult> {
        self.check_path()?;
        self.inner.execute_no_data(cdb, ms)
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], ms: u32) -> Result<ScsiResult> {
        self.check_path()?;
        let result = self.inner.execute_read(cdb, buf, ms)?;
        if cdb.first() == Some(&0x08) && buf[..result.transferred].starts_with(self.body) {
            let mut arrived = self.reads.arrived.lock().unwrap();
            *arrived |= self.bit;
            self.reads.both.notify_all();
            let (_arrived, timeout) = self
                .reads
                .both
                .wait_timeout_while(arrived, Duration::from_secs(3), |bits| *bits != 3)
                .unwrap();
            if timeout.timed_out() {
                return Err(TapeError::NotReady("两台驱动器的正文读取没有重叠".into()));
            }
        }
        Ok(result)
    }

    fn execute_write(&self, cdb: &[u8], buf: &[u8], ms: u32) -> Result<ScsiResult> {
        self.check_path()?;
        assert_eq!(cdb[0], 0x5f, "已装卷读取驱动器只可更改预留");
        self.inner.execute_write(cdb, buf, ms)
    }

    fn identity(&self) -> &str {
        self.inner.identity()
    }
}

impl ObservedDrive {
    fn check_path(&self) -> Result<()> {
        if self.enabled.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(TapeError::NotReady("模拟驱动器 FC 通路失效".into()))
        }
    }
}

fn assert_fdb_unavailable_keeps_reservation(f: &Fixture) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cluster = f.root.join("unreachable.cluster");
    fs::write(
        &cluster,
        format!("unreachable:test@{}\n", listener.local_addr().unwrap()),
    )
    .unwrap();
    let (events, replies) = mpsc::channel();
    let library = f.library.clone();
    let (drive, _) = spawn_loaded_drive_reader(
        FdbOwnerControl {
            catalog: Arc::new(ManagedCatalog::open(cluster.to_str()).unwrap()),
            serial: f.serial.clone(),
            route: f.route,
            storage: Default::default(),
        },
        "SIMDRV0000".into(),
        71,
        FileService::new(f.root.join("unreachable-spool")).unwrap(),
        events,
        move || Ok(Box::new(library.drive_as(0, 71))),
    )
    .unwrap();
    let before = reservation::read_status(&f.library.drive(0)).unwrap();
    let permission = Arc::new(Permission::default());
    assert!(permission.renew(91, Phase::Fencing, Instant::now() + Duration::from_secs(15)));
    drive
        .exec
        .send(ExecRequest::AttachPermission { permission })
        .unwrap();
    drive
        .exec
        .send(ExecRequest::Takeover { round: 91 })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let message = replies
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let NodeInput::Library { event, .. } = message {
            match *event {
                NodeInput::Exec(ExecEvent::Capability { .. }) => continue,
                NodeInput::Exec(ExecEvent::FenceFailed { round: 91, .. }) => break,
                _ => panic!("FDB 不可达时不能报告驱动器隔离成功"),
            }
        }
    }
    assert_eq!(
        reservation::read_status(&f.library.drive(0)).unwrap(),
        before
    );
    let (done, stopped) = mpsc::channel();
    drive
        .exec
        .send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(2)).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；三节点 Raft、真实 S3 TCP 和已装载的 SimLibrary 磁带"]
fn s3_loaded_get_survives_unrelated_drive_loss() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").expect("需要隔离 FDB");
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = rt.block_on(fixture(&cluster));
    for (drive, barcode) in BARCODES[..2].iter().enumerate() {
        f.library.load_into_drive(barcode, drive).unwrap();
    }
    assert_fdb_unavailable_keeps_reservation(&f);

    let serials = ["SIMDRV0000", "SIMDRV0001"];
    let config = LibrariesConfig::parse(&json!({
        "default_library": f.serial,
        "libraries": [{"changer_serial": f.serial, "drive_serials": serials}],
    }))
    .unwrap()
    .with_loaded_drive_readers(&f.serial)
    .unwrap();
    let voters = [71, 72, 73];
    let mut listeners = HashMap::new();
    let mut addresses = HashMap::new();
    for id in voters {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        addresses.insert(id, listener.local_addr().unwrap().to_string());
        listeners.insert(id, listener);
    }
    let peers = Arc::new(Mutex::new(HashMap::new()));
    let routes = BTreeMap::from([(f.serial.clone(), f.route)]);
    let reads = Arc::new(Reads::default());
    let mut paths = HashMap::new();
    for id in voters {
        for index in 0..serials.len() {
            paths.insert(
                (id, index),
                Arc::new(AtomicBool::new(id == 71 + index as u64)),
            );
        }
    }
    let mut servers = HashMap::new();
    let mut joins = HashMap::new();
    let mut management = HashMap::new();
    let start = |id: u64, listener: Option<std::net::TcpListener>| {
        let (sender, inbox) = mpsc::channel();
        peers.lock().unwrap().insert(id, sender.clone());
        let dir = f.root.join(format!("drive-node-{id}"));
        fs::create_dir_all(&dir).unwrap();
        let mut workers = Vec::new();
        let mut runtimes = Vec::new();
        for (index, serial) in serials.into_iter().enumerate() {
            let enabled = paths[&(id, index)].clone();
            let library = f.library.clone();
            let reads = reads.clone();
            let (runtime, handle) = spawn_loaded_drive_reader(
                FdbOwnerControl {
                    catalog: f.catalog.clone(),
                    serial: f.serial.clone(),
                    route: f.route,
                    storage: Default::default(),
                },
                serial.into(),
                id as u8,
                FileService::new(dir.join(serial)).unwrap(),
                sender.clone(),
                move || {
                    let drive = ObservedDrive {
                        inner: Box::new(library.drive_as(index, id as u32)),
                        reads: reads.clone(),
                        enabled: enabled.clone(),
                        body: [b"content-0", b"content-1"][index],
                        bit: 1 << index,
                    };
                    drive.check_path()?;
                    Ok(Box::new(drive))
                },
            )
            .unwrap();
            runtimes.push(runtime);
            workers.push(handle);
        }
        let files = FileService::new(dir.join("gateway")).unwrap();
        let status = Arc::new(Mutex::new(NodeStatus::default()));
        let (exec, requests) = mpsc::channel();
        let (events, event_rx) = mpsc::channel();
        std::thread::spawn({
            let files = files.clone();
            move || {
                multilib::run_gateway(Box::new(multilib::GatewayProvider), requests, events, files)
            }
        });
        std::thread::spawn({
            let tx = sender.clone();
            move || {
                for event in event_rx {
                    if tx.send(NodeInput::Exec(event)).is_err() {
                        break;
                    }
                }
            }
        });
        let gateway = Arc::new(HttpContext {
            files: files.clone(),
            status: status.clone(),
            exec: Mutex::new(exec.clone()),
            node: Mutex::new(sender.clone()),
            client_addrs: addresses.clone(),
            wait_timeout: Duration::from_secs(10),
        });
        runtimes.push(LibraryRuntime {
            id: GATEWAY.into(),
            group: "drive-owner-gateway".into(),
            drives: 0,
            directory_file: None,
            exec,
            status,
            files,
        });
        let monitor = listener.is_some().then(|| {
            ReadHttpServer::start(fdb_http::loaded_drive_status_router(
                f.catalog.clone(),
                routes.clone(),
                workers.clone(),
            ))
        });
        let server = listener.map(|listener| {
            ReadHttpServer::start_on(
                listener,
                s3::fdb_loaded_drive_router(
                    f.catalog.clone(),
                    routes.clone(),
                    gateway,
                    addresses.clone(),
                    workers,
                ),
            )
        });

        let cfg = NodeConfig {
            id,
            peers: voters.to_vec(),
            tick: Duration::from_millis(25),
            election_ticks: 30,
            heartbeat_ticks: 3,
            status_file: None,
            directory_file: None,
            cooldown: Duration::from_millis(200),
            snapshot: SnapshotPolicy {
                entries: 1000,
                bytes: 8 << 20,
            },
            shutdown_grace: Duration::from_secs(3),
            drives: 0,
            coordination: Some(CoordinationConfig {
                group: "drive-owner".into(),
                validity: Duration::from_secs(4),
            }),
        };
        let store = RaftStore::open(&dir.join("raft.db"), &voters).unwrap();
        let config = config.clone();
        let net = Box::new(RestartableNetwork(peers.clone()));
        let join = std::thread::spawn(move || {
            multilib::run(cfg, config, store, net, None, sender, inbox, runtimes)
        });
        (join, server, monitor)
    };
    for id in voters {
        let (join, server, monitor) = start(id, listeners.remove(&id));
        joins.insert(id, join);
        servers.insert(id, server.unwrap());
        management.insert(id, monitor.unwrap());
    }
    let drive_status = |node: u64, index: usize| {
        let path = format!("/libraries/{}/admin/drives/{}", f.serial, serials[index]);
        let namespace = format!(
            "x-tapers-catalog-namespace: {}\r\n",
            f.route.route.namespace
        );
        let response = management[&node].request("GET", &path, Some(&namespace));
        assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
        let payload: serde_json::Value = serde_json::from_slice(&response.2).unwrap();
        payload["item"].clone()
    };
    let wait_status = |node, index, predicate: &dyn Fn(&serde_json::Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = drive_status(node, index);
            if predicate(&state) {
                break state;
            }
            assert!(
                Instant::now() < deadline,
                "驱动器 {index} 未取得所需状态: {state}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let left = wait_status(71, 0, &|s| s["state"] == "ready" && s["owner"] == 71);
    let right = wait_status(72, 1, &|s| s["state"] == "ready" && s["owner"] == 72);
    wait_status(73, 0, &|s| s == &left);
    wait_status(73, 1, &|s| s == &right);
    let old_round = left["owner_epoch"].as_u64().unwrap();
    let right_round = right["owner_epoch"].as_u64().unwrap();
    let bucket = s3::bucket_name(&f.serial, &f.pools[0].to_string());
    let get = |index: usize, headers: Option<&str>| {
        servers[&73].request("GET", &format!("/{bucket}/file-{index}"), headers)
    };
    let expect_body = |index| {
        let response = get(index, None);
        assert_eq!(response.0, 200, "{}", String::from_utf8_lossy(&response.2));
        assert_eq!(response.2, format!("content-{index}").as_bytes());
    };
    std::thread::scope(|scope| {
        scope.spawn(|| expect_body(0));
        scope.spawn(|| expect_body(1));
    });
    assert_eq!(*reads.arrived.lock().unwrap(), 3);

    paths[&(71, 0)].store(false, Ordering::SeqCst);
    wait_status(73, 0, &|s| s["state"] != "ready");
    expect_body(1);
    assert_eq!(get(0, None).0, 503);

    // Restart on the same persistent Raft store and initiator, with no durable
    // proof that its earlier device commands were drained.
    peers.lock().unwrap()[&71]
        .send(NodeInput::Shutdown)
        .unwrap();
    joins.remove(&71).unwrap().join().unwrap().unwrap();
    paths[&(71, 0)].store(true, Ordering::SeqCst);
    let (join, _, _) = start(71, None);
    joins.insert(71, join);
    wait_status(73, 0, &|s| {
        s["owner"] == 71 && s["owner_epoch"].as_u64().is_some_and(|e| e > old_round)
    });
    assert_eq!(get(0, None).0, 503);
    reservation::verify_holder(&f.library.drive(0), ReservationKey::new(71, old_round)).unwrap();

    paths[&(71, 0)].store(false, Ordering::SeqCst);
    paths[&(73, 0)].store(true, Ordering::SeqCst);
    let next = wait_status(73, 0, &|s| s["state"] == "ready" && s["owner"] == 73);
    let new_round = next["owner_epoch"].as_u64().unwrap();
    assert!(new_round > old_round);
    reservation::verify_holder(&f.library.drive(0), ReservationKey::new(73, new_round)).unwrap();
    reservation::verify_holder(&f.library.drive(1), ReservationKey::new(72, right_round)).unwrap();
    assert_eq!(drive_status(73, 1), right);
    let stale =
        format!("x-tapers-forwarded: s3-fdb\r\nx-tapers-loaded-drive-round: {old_round}\r\n");
    assert_eq!(get(0, Some(&stale)).0, 503);
    expect_body(0);
    expect_body(1);

    drop(servers);
    drop(management);
    for sender in peers.lock().unwrap().values() {
        sender.send(NodeInput::Shutdown).unwrap();
    }
    for join in joins.into_values() {
        join.join().unwrap().unwrap();
    }
    fs::remove_dir_all(f.root).unwrap();
}
