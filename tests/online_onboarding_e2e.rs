#![cfg(all(feature = "fdb", feature = "onboarding-test-fixtures"))]

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use tape_rs::daemon::discovery::{
    DeviceProviderFactory, DiscoveryFilter, NodeDeviceDiscovery, NodeDiscoveryReport, SimTopology,
};
use tape_rs::daemon::file_service::BatchPolicy;
use tape_rs::daemon::http::DynamicLibraryRegistry;
use tape_rs::daemon::http::catalog;
use tape_rs::daemon::http::control::dynamic_control_router;
use tape_rs::daemon::http::discover::{DiscoverConfig, discover_router};
use tape_rs::daemon::http::onboard::{
    LibraryAttachConfig, OnboardConfig, attach_startup_libraries, onboard_router,
    spawn_library_attacher_with_retries,
};
use tape_rs::daemon::media_read::ReadStorageBudget;
use tape_rs::daemon::multilib::{
    self, GATEWAY, GatewayProvider, LibrariesConfig, LibraryRuntime, fdb_cluster_group, run_gateway,
};
use tape_rs::daemon::net::{Network, NodeInput};
use tape_rs::daemon::node::{CoordinationConfig, NodeConfig, RaftNodeStatus, SharedStatus};
use tape_rs::daemon::raft_store::{RaftStore, SnapshotPolicy};
use tape_rs::managed_catalog::{LibraryOnboardInput, ManagedCatalog};
use tape_rs::scsi::onboarding_test_fixture::SimLibrary;
use tape_rs::scsi::reservation;

#[path = "online_onboarding_e2e/sas_restart.rs"]
mod sas_restart;

struct MemNet {
    peers: HashMap<u64, mpsc::Sender<NodeInput>>,
    offline: Arc<AtomicU64>,
    snapshots: Arc<AtomicU64>,
}

impl Network for MemNet {
    fn send(&self, msg: raft::eraftpb::Message) {
        let offline = self.offline.load(Ordering::Acquire);
        if msg.from == offline || msg.to == offline {
            return;
        }
        if msg.get_msg_type() == raft::eraftpb::MessageType::MsgSnapshot {
            self.snapshots.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(tx) = self.peers.get(&msg.to) {
            let _ = tx.send(NodeInput::Raft(Box::new(msg)));
        }
    }
}

fn boot_fdb() {
    static BOOT: OnceLock<()> = OnceLock::new();
    BOOT.get_or_init(|| {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .is_test(true)
            .try_init();
        let net = unsafe { foundationdb::boot() };
        std::mem::forget(net);
    });
}

struct NodeHarness {
    id: u64,
    addr: SocketAddr,
    gateway_status: SharedStatus,
    attached_statuses: Arc<Mutex<HashMap<String, SharedStatus>>>,
    registry: DynamicLibraryRegistry,
    tx: mpsc::Sender<NodeInput>,
    http_task: tokio::task::JoinHandle<()>,
    raft_thread: Option<thread::JoinHandle<tape_rs::error::Result<()>>>,
    attach_thread: Option<thread::JoinHandle<()>>,
    _startup_locks: Vec<Box<dyn Any + Send>>,
}

struct ClusterHarness {
    root: PathBuf,
    nodes: Vec<NodeHarness>,
    offline: Arc<AtomicU64>,
    snapshots: Arc<AtomicU64>,
}

type LockDevicesHook = Arc<
    dyn Fn(&multilib::LibraryConfig) -> tape_rs::error::Result<Vec<Box<dyn Any + Send>>>
        + Send
        + Sync,
>;

type NodeLockDevicesHook = Arc<
    dyn Fn(u64, &multilib::LibraryConfig) -> tape_rs::error::Result<Vec<Box<dyn Any + Send>>>
        + Send
        + Sync,
>;

impl ClusterHarness {
    async fn start_zero_library(catalog: Arc<ManagedCatalog>, topology: SimTopology) -> Self {
        Self::start_zero_library_with_lock(catalog, topology, Arc::new(|_| Ok(Vec::new()))).await
    }

    async fn start_zero_library_with_lock(
        catalog: Arc<ManagedCatalog>,
        topology: SimTopology,
        lock_devices: LockDevicesHook,
    ) -> Self {
        let root = std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        Self::start_from_fdb_in_dir(root, catalog, topology, lock_devices, None).await
    }

    async fn start_from_fdb_in_dir(
        root: PathBuf,
        catalog: Arc<ManagedCatalog>,
        topology: SimTopology,
        lock_devices: LockDevicesHook,
        load_suffix_from_fdb: Option<&str>,
    ) -> Self {
        Self::start_with_node_locks(
            root,
            catalog,
            topology,
            Arc::new(move |_, cfg| lock_devices(cfg)),
            load_suffix_from_fdb,
        )
        .await
    }

    async fn start_with_node_locks(
        root: PathBuf,
        catalog: Arc<ManagedCatalog>,
        topology: SimTopology,
        lock_devices: NodeLockDevicesHook,
        load_suffix_from_fdb: Option<&str>,
    ) -> Self {
        Self::start_with_cooldown(
            root,
            catalog,
            topology,
            lock_devices,
            load_suffix_from_fdb,
            Duration::from_millis(50),
        )
        .await
    }

    async fn start_with_cooldown(
        root: PathBuf,
        catalog: Arc<ManagedCatalog>,
        topology: SimTopology,
        lock_devices: NodeLockDevicesHook,
        load_suffix_from_fdb: Option<&str>,
        cooldown: Duration,
    ) -> Self {
        Self::start_configured(
            root,
            catalog,
            topology,
            lock_devices,
            load_suffix_from_fdb,
            cooldown,
            false,
        )
        .await
    }

    async fn start_configured(
        root: PathBuf,
        catalog: Arc<ManagedCatalog>,
        topology: SimTopology,
        lock_devices: NodeLockDevicesHook,
        load_suffix_from_fdb: Option<&str>,
        cooldown: Duration,
        shared: bool,
    ) -> Self {
        let ids = vec![1u64, 2, 3];
        let group = fdb_cluster_group(&ids);
        let loaded_entries = if let Some(suffix) = load_suffix_from_fdb {
            catalog
                .list_active_managed_libraries()
                .await
                .unwrap()
                .into_iter()
                .filter(|(lib, _)| lib.changer_serial.ends_with(suffix))
                .collect()
        } else {
            Vec::new()
        };

        // Bind HTTP listeners upfront so all nodes know every peer's address.
        let mut listeners = BTreeMap::new();
        let mut peers = HashMap::new();
        for &id in &ids {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            peers.insert(id, addr.to_string());
            listeners.insert(id, (listener, addr));
        }

        let mut txs = HashMap::new();
        let mut rxs = HashMap::new();
        for &id in &ids {
            let (tx, rx) = mpsc::channel();
            txs.insert(id, tx);
            rxs.insert(id, rx);
        }

        let mut nodes = Vec::new();
        let offline = Arc::new(AtomicU64::new(0));
        let snapshots = Arc::new(AtomicU64::new(0));
        for &id in &ids {
            let dir = root.join(format!("node-{id}"));
            std::fs::create_dir_all(&dir).unwrap();
            let store = RaftStore::open(&dir.join("raft.db"), &ids).unwrap();
            let tx = txs[&id].clone();
            let rx = rxs.remove(&id).unwrap();
            let gw_status = Arc::new(Mutex::new(RaftNodeStatus::default()));
            let (exec_tx, exec_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let gw_files = tape_rs::daemon::file_service::FileService::control_only(None);
            thread::spawn(move || run_gateway(Box::new(GatewayProvider), exec_rx, ev_tx, gw_files));
            let fwd = tx.clone();
            thread::spawn(move || {
                for ev in ev_rx {
                    if fwd.send(NodeInput::Exec(ev)).is_err() {
                        break;
                    }
                }
            });
            let gw_runtime = LibraryRuntime {
                id: GATEWAY.into(),
                group: format!("{group}:gateway"),
                drives: 0,
                directory_file: None,
                exec: exec_tx,
                status: gw_status.clone(),
            };

            let registry = DynamicLibraryRegistry::new_empty();
            let attached_statuses = Arc::new(Mutex::new(HashMap::new()));
            let (device_events, received) = mpsc::channel();
            let observed = attached_statuses.clone();
            let fwd = tx.clone();
            thread::spawn(move || {
                for event in received {
                    if let NodeInput::AttachRuntimes { runtimes, .. } = &event {
                        observed.lock().unwrap().extend(
                            runtimes
                                .iter()
                                .map(|runtime| (runtime.id.clone(), runtime.status.clone())),
                        );
                    }
                    if fwd.send(event).is_err() {
                        break;
                    }
                }
            });
            let provider_factory: Arc<dyn DeviceProviderFactory> =
                Arc::new(topology.provider_factory_for(id));
            let discover_registry = registry.clone();
            let discover_cfg = DiscoverConfig::new(
                id,
                peers.clone(),
                Arc::new(topology.discovery_for(id)),
                Arc::new(move || {
                    let (_, libs, _) = discover_registry.control_snapshot();
                    libs.into_iter()
                        .flat_map(|lib| {
                            std::iter::once(lib.changer_serial).chain(lib.drive_serials.into_iter())
                        })
                        .collect()
                }),
            )
            .with_catalog(catalog.clone())
            .with_shared_ie(shared);
            let attach_cfg = LibraryAttachConfig {
                discovery: Some(discover_cfg.clone()),
                shared_ie: shared.then(||serde_json::from_value(json!({"listen":"/tmp/test.sock","gateway_uid":0,"authorizer":"/tmp/test.auth","authorizer_uid":0,"management_domain":"0b701a01-1a9b-4dcb-8f38-b46cf60f239a"})).unwrap()),
                node_id: id as u8,
                data_dir: dir.clone(),
                policy: BatchPolicy::default(),
                writable: true,
                storage: ReadStorageBudget::default(),
                catalog: catalog.clone(),
                registry: registry.clone(),
                node_tx: device_events,
                provider_factory: provider_factory.clone(),
                lock_devices: {
                    let lock_devices = lock_devices.clone();
                    Arc::new(move |cfg| lock_devices(id, cfg))
                },
            };
            let startup = std::thread::scope(|s| {
                s.spawn(|| {
                    let startup_rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    attach_startup_libraries(&startup_rt, &attach_cfg, &loaded_entries)
                })
                .join()
                .unwrap()
            });
            let mut initial_runtimes = startup.runtimes;
            attached_statuses.lock().unwrap().extend(
                initial_runtimes
                    .iter()
                    .map(|runtime| (runtime.id.clone(), runtime.status.clone())),
            );
            let startup_locks = startup.locks;
            initial_runtimes.push(gw_runtime);
            let initial_libs_cfg = if startup.attached_configs.is_empty() {
                LibrariesConfig::empty()
            } else {
                LibrariesConfig::from_managed(startup.attached_configs).unwrap()
            };

            let (attach_tx, attach_thread) =
                spawn_library_attacher_with_retries(attach_cfg, startup.skipped_libraries).unwrap();

            let app = catalog::drive_ha_router_with_registry(
                catalog.clone(),
                registry.clone(),
                peers.clone(),
                Some(ReadStorageBudget::default()),
            )
            .unwrap()
            .merge(dynamic_control_router(registry.clone(), gw_status.clone()))
            .merge(discover_router(discover_cfg.clone()))
            .merge(onboard_router(
                OnboardConfig::new(catalog.clone(), discover_cfg, tx.clone())
                    .with_acquire_writer(registry.clone())
                    .with_fc_switch_probe(registry.clone(), provider_factory),
            ));

            let (listener, addr) = listeners.remove(&id).unwrap();
            let http_task = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let cfg = NodeConfig {
                id,
                peers: ids.clone(),
                tick: Duration::from_millis(20),
                election_ticks: 5,
                heartbeat_ticks: 1,
                status_file: None,
                directory_file: None,
                cooldown,
                snapshot: SnapshotPolicy {
                    entries: 1000,
                    bytes: 16 << 20,
                },
                shutdown_grace: Duration::from_secs(2),
                drives: 0,
                coordination: Some(CoordinationConfig {
                    group: group.clone(),
                    validity: Duration::from_secs(3),
                }),
            };
            let net = Box::new(MemNet {
                peers: txs.clone(),
                offline: offline.clone(),
                snapshots: snapshots.clone(),
            });
            let tx_clone = tx.clone();
            let raft_thread = thread::spawn(move || {
                multilib::run_with_library_hook(
                    cfg,
                    initial_libs_cfg,
                    store,
                    net,
                    None,
                    tx_clone,
                    rx,
                    initial_runtimes,
                    Some(attach_tx),
                )
            });

            nodes.push(NodeHarness {
                id,
                addr,
                gateway_status: gw_status,
                attached_statuses,
                registry,
                tx,
                http_task,
                raft_thread: Some(raft_thread),
                attach_thread: Some(attach_thread),
                _startup_locks: startup_locks,
            });
        }

        // Wait until the cluster elects a Raft leader and @gateway is ready.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !nodes
            .iter()
            .any(|n| n.gateway_status.lock().unwrap().executor_ready)
        {
            assert!(
                Instant::now() < deadline,
                "cluster @gateway did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        Self {
            root,
            nodes,
            offline,
            snapshots,
        }
    }

    fn follower_addr(&self) -> SocketAddr {
        let leader = self
            .nodes
            .iter()
            .find_map(|n| {
                let st = n.gateway_status.lock().unwrap();
                (st.leader != 0).then_some(st.leader)
            })
            .unwrap_or(1);
        self.nodes
            .iter()
            .find(|n| n.id != leader)
            .unwrap_or(&self.nodes[0])
            .addr
    }

    fn stop_node(&mut self, node_id: u64) {
        if let Some(n) = self.nodes.iter_mut().find(|n| n.id == node_id) {
            let _ = n.tx.send(NodeInput::Shutdown);
            n.http_task.abort();
            if let Some(h) = n.raft_thread.take() {
                let _ = h.join();
            }
            if let Some(h) = n.attach_thread.take() {
                let _ = h.join();
            }
            n._startup_locks.clear();
        }
    }

    fn shutdown_keep_data(mut self) -> PathBuf {
        for n in &self.nodes {
            let _ = n.tx.send(NodeInput::Shutdown);
            n.http_task.abort();
        }
        for n in &mut self.nodes {
            if let Some(h) = n.raft_thread.take() {
                let _ = h.join();
            }
            if let Some(h) = n.attach_thread.take() {
                let _ = h.join();
            }
        }
        self.root
    }

    fn shutdown(self) {
        let root = self.shutdown_keep_data();
        let _ = std::fs::remove_dir_all(&root);
    }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, Value) {
    let payload = body
        .map(|v| serde_json::to_vec(v).unwrap())
        .unwrap_or_default();
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        payload.len()
    );
    if body.is_some() {
        raw.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str("\r\n");

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    if !payload.is_empty() {
        stream.write_all(&payload).await.unwrap();
    }
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let at = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header");
    let header = String::from_utf8_lossy(&buf[..at]);
    let status: u16 = header.split_whitespace().nth(1).unwrap().parse().unwrap();
    let json_body: Value = serde_json::from_slice(&buf[at + 4..])
        .unwrap_or_else(|_| json!({"raw": String::from_utf8_lossy(&buf[at + 4..]).to_string()}));
    (status, json_body)
}

fn attach_sim_library(
    topology: &SimTopology,
    lib: &SimLibrary,
    base_sg: usize,
    fc_ports: &[Option<&str>],
) {
    for node_id in 1..=3u64 {
        let mut sg = base_sg;
        for (index, port) in fc_ports.iter().enumerate() {
            let issuer = node_id as u32 + 100 * index as u32;
            if index > 0 {
                lib.set_changer_pr_nexus(issuer, 0x5000_0000_0000_0000 | node_id, 1 + index as u16);
            }
            topology.attach_changer(node_id, format!("/dev/sg{sg}"), lib, issuer, *port);
            sg += 1;
        }
        for drive_idx in 0..lib.drive_serials().len() {
            topology.attach_drive(
                node_id,
                format!("/dev/sg{sg}"),
                lib,
                drive_idx,
                node_id as u32,
                None,
            );
            sg += 1;
        }
    }
}

async fn wait_onboard_blocked(addr: SocketAddr, serial: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (st, body) = http_request(
            addr,
            "GET",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            None,
        )
        .await;
        assert_eq!(st, 200, "GET onboard status failed: {body}");
        if body["phase"] == "blocked" {
            return body;
        }
        assert_ne!(
            body["phase"], "online",
            "expected onboarding to block, but reached online: {body}"
        );
        if Instant::now() >= deadline {
            panic!("timed out waiting for onboarding to reach blocked; last: {body}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_onboard_online(addr: SocketAddr, serial: &str) -> Value {
    wait_onboard_phase_online(addr, serial, false).await
}

async fn wait_onboard_phase_online(addr: SocketAddr, serial: &str, allow_blocked: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (st, body) = http_request(
            addr,
            "GET",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            None,
        )
        .await;
        assert_eq!(st, 200, "GET onboard status failed: {body}");
        if body["phase"] == "online" {
            return body;
        }
        assert!(
            allow_blocked || body["phase"] != "blocked",
            "onboarding unexpectedly blocked: {body}"
        );
        if Instant::now() >= deadline {
            let (_, cluster_json) = http_request(addr, "GET", "/cluster", &[], None).await;
            panic!(
                "timed out waiting for onboarding to reach online; last: {body}; cluster: {cluster_json}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn zero_library_discover_onboard_online_logical_library_and_pool_e2e() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("E2E1-{suffix}");
    let drv1 = format!("DRV1A-{suffix}");
    let drv2 = format!("DRV1B-{suffix}");
    let sim_lib =
        SimLibrary::with_serials(lib_serial.clone(), vec![drv1.clone(), drv2.clone()], 4, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();

    // 1. No local runtime or FDB registration for this library at startup.
    let (st, cluster_json) = http_request(addr, "GET", "/cluster", &[], None).await;
    assert_eq!(st, 200);
    assert!(
        cluster_json["libraries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|library| library["changer_serial"] != lib_serial)
    );

    let (st, libs_json) = http_request(addr, "GET", "/admin/libraries", &[], None).await;
    assert_eq!(st, 200);
    assert!(
        libs_json["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["library_serial"] != lib_serial)
    );

    attach_sim_library(&topology, &sim_lib, 10, &[None]);

    // 2. Discover candidate library with full DVCID drive list.
    let (st, disc) = http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(st, 200, "{disc}");
    let cand = disc["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["changer_serial"] == lib_serial)
        .expect("candidate discovered");
    assert_eq!(cand["eligible"], true);
    let mut expected_drives = vec![drv1.clone(), drv2.clone()];
    expected_drives.sort();
    assert_eq!(cand["drive_serials"], json!(expected_drives));

    let (status, _) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({"namespace": Uuid::new_v4()})),
    )
    .await;
    assert_eq!(status, 400);

    // 3b. Preflight rejection when external PR is occupied -> 409 Conflict & ZERO FDB writes.
    let ext_drive = sim_lib.drive_as(0, 99);
    let ext_key = reservation::ReservationKey(0xDEAD_BEEF_0000_0099u64);
    reservation::fence(&ext_drive, ext_key).unwrap();

    let (st, reject_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "primary"
        })),
    )
    .await;
    assert_eq!(st, 409, "expected 409 on PR occupied: {reject_body}");
    assert_eq!(reject_body["error"], "pr_occupied");
    assert!(
        catalog
            .get_library_onboard_by_serial(&lib_serial)
            .await
            .unwrap()
            .is_none(),
        "preflight failure must not write FDB"
    );
    assert!(
        catalog
            .get_managed_library(&lib_serial)
            .await
            .unwrap()
            .is_none(),
        "preflight failure must not register library in FDB"
    );

    // Clear external PR.
    reservation::release_and_unregister(&ext_drive, ext_key).unwrap();

    // 4. Prepare at a follower and retain the same intent across submissions.
    let acquire_path = format!("/admin/libraries/{lib_serial}/acquisition");
    let (st, target) = http_request(addr, "GET", &acquire_path, &[], None).await;
    assert_eq!(st, 200, "{target}");
    assert_eq!(target["kind"], "initial");
    let operation = Uuid::new_v4();
    let req_body = json!({"name":"primary"});
    let acquire =
        json!({"serial":lib_serial,"operation":operation,"name":"primary","target":target});
    let (st, admit_body) = http_request(addr, "PUT", &acquire_path, &[], Some(&acquire)).await;
    assert!(matches!(st, 200 | 202), "{admit_body}");
    assert_eq!(
        admit_body["task_id"],
        format!("onboard:{lib_serial}:{operation}")
    );
    let task_path = format!(
        "/admin/library-tasks/{}",
        admit_body["task_id"].as_str().unwrap()
    );
    assert_eq!(
        http_request(addr, "GET", &task_path, &[], None).await.0,
        200
    );
    let (st, replay) = http_request(addr, "PUT", &acquire_path, &[], Some(&acquire)).await;
    assert!(matches!(st, 200 | 202), "{replay}");
    assert_eq!(replay["task_id"], admit_body["task_id"]);
    let mut stale = acquire;
    stale["operation"] = json!(Uuid::new_v4());
    let (st, _) = http_request(addr, "PUT", &acquire_path, &[], Some(&stale)).await;
    assert_eq!(st, 409);

    // 5. Wait for changer actor to fence & observe initial complete inventory -> online.
    let online_body = wait_onboard_online(addr, &lib_serial).await;
    assert_eq!(online_body["phase"], "online");
    let ns = Uuid::parse_str(online_body["namespace"].as_str().unwrap()).unwrap();
    assert_eq!(online_body["drive_serials"], json!(expected_drives));

    // 6. Idempotent replay -> 200 OK; mismatched payload -> 409; new op for same serial -> 409.
    let (st, replay_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(
        st, 200,
        "replay of online op should return 200: {replay_body}"
    );
    assert_eq!(replay_body["phase"], "online");

    let (st, conflict_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "mutated-name"
        })),
    )
    .await;
    assert_eq!(
        st, 409,
        "mismatched replay must return 409: {conflict_body}"
    );

    let (st, dup_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(
        st, 200,
        "omitting original options must return the saved state: {dup_body}"
    );

    // 7. Discovery now excludes the onboarded library on all nodes.
    let (st, disc_after) = http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(st, 200);
    assert!(
        !disc_after["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["changer_serial"] == lib_serial),
        "onboarded library must be excluded from discovery: {disc_after}"
    );

    // 8. Operational views (`/cluster`, `/admin/libraries`, `/libraries/{serial}/admin/library`)
    //    surface the human-readable `--name` ("primary") alongside `changer_serial`.
    let (st, cluster_after) = http_request(addr, "GET", "/cluster", &[], None).await;
    assert_eq!(st, 200);
    let cluster_library = cluster_after["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|library| library["changer_serial"] == lib_serial)
        .expect("新物理库应出现在控制面");
    assert_eq!(cluster_library["name"], "primary");

    let (st, libs_after) = http_request(addr, "GET", "/admin/libraries", &[], None).await;
    assert_eq!(st, 200);
    let item = libs_after["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["library_serial"] == lib_serial)
        .expect("已纳管的带库应出现在列表中");
    assert!(
        item["active_node"].as_u64().is_some_and(|node| node > 0),
        "{item}"
    );
    assert_eq!(item["name"], "primary");

    let ns_str = ns.to_string();
    let (st, show_body) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "library show failed: {show_body}");
    assert_eq!(show_body["library_serial"], lib_serial);
    assert_eq!(show_body["library"]["name"], "primary");

    // 9. `logical-library list`: natively enabled, 0 logical libraries, all resources unallocated.
    let (st, ll_list) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/logical-libraries"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "logical-library list failed: {ll_list}");
    assert_eq!(ll_list["items"].as_array().unwrap().len(), 0);
    let unallocated = &ll_list["unallocated_resources"];
    assert_eq!(unallocated["drives"].as_array().unwrap().len(), 2);
    assert_eq!(unallocated["storage_slots"].as_array().unwrap().len(), 4);
    assert_eq!(unallocated["ie_slots"].as_array().unwrap().len(), 1);

    // 10. `logical-library create`: allocate 1 drive + 2 storage slots + 1 IE slot.
    let ll_id = Uuid::new_v4();
    let slot_addrs: Vec<u16> = unallocated["storage_slots"]
        .as_array()
        .unwrap()
        .iter()
        .take(2)
        .map(|v| v.as_u64().unwrap() as u16)
        .collect();
    let ie_addrs: Vec<u16> = unallocated["ie_slots"]
        .as_array()
        .unwrap()
        .iter()
        .take(1)
        .map(|v| v.as_u64().unwrap() as u16)
        .collect();
    let (st, ll_created) = http_request(
        addr,
        "POST",
        &format!("/libraries/{lib_serial}/admin/logical-libraries"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        Some(&json!({
            "version": 1,
            "id": ll_id,
            "name": "tenant-a",
            "resources": {
                "drives": [expected_drives[0]],
                "storage_slots": slot_addrs,
                "ie_slots": ie_addrs
            }
        })),
    )
    .await;
    assert_eq!(st, 201, "logical-library create failed: {ll_created}");

    // 11. Pool creation inside the newly created logical library.
    let pool_id = Uuid::new_v4();
    let ll_id_str = ll_id.to_string();
    let (st, pool_created) = http_request(
        addr,
        "POST",
        &format!("/libraries/{lib_serial}/admin/pools"),
        &[
            ("x-tapers-catalog-namespace", &ns_str),
            ("x-tapers-logical-library", &ll_id_str),
        ],
        Some(&json!({
            "version": 1,
            "id": pool_id,
            "name": "archive-pool",
            "file_limit": 1000,
            "created_at_millis": 1_700_000_000_000u64,
            "policy": {
                "media_restriction": "none",
                "mount_limit": 0,
                "low_space_warning_enabled": false,
                "low_space_warning_threshold": 0,
                "no_space_warning_enabled": false
            }
        })),
    )
    .await;
    assert_eq!(st, 201, "pool create failed: {pool_created}");

    cluster.shutdown();
}

async fn submit_and_wait_rescan(
    addr: SocketAddr,
    prefix: &str,
    headers: &[(&str, &str)],
    rescan: &Value,
) -> String {
    let epoch = rescan["epoch"].as_u64().unwrap();
    let operation = rescan["operation"].as_str().unwrap();
    let (status, body) = http_request(
        addr,
        "POST",
        &format!("{prefix}/library/rescan"),
        headers,
        Some(rescan),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let task = format!("tasks/{epoch}/{operation}");
    wait_for_admin_task(
        addr,
        &format!("{prefix}/{task}"),
        headers,
        Duration::from_secs(20),
    )
    .await;
    task
}

async fn wait_for_admin_task(
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) {
    tokio::time::timeout(timeout, async {
        loop {
            let (status, body) = http_request(addr, "GET", path, headers, None).await;
            assert_eq!(status, 200, "{body}");
            match body["status"].as_str() {
                Some("succeeded") => break,
                Some("queued" | "running") => tokio::time::sleep(Duration::from_millis(50)).await,
                _ => panic!("管理任务 {path} 失败： {body}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn hot_onboard_second_library_with_fc_multipath_without_disrupting_first() {
    use tape_rs::scsi::onboarding_test_fixture::SimCartridge;

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_a_serial = format!("LIBA-{suffix}");
    let lib_a =
        SimLibrary::with_serials(lib_a_serial.clone(), vec![format!("DRVA1-{suffix}")], 2, 1);
    lib_a.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib_a, 10, &[None]);

    // B 已准入后，暂缓每个节点挂载 B，直到 A 的真实读写完成。停在取得
    // 设备锁之前，避免阻塞已经取得执行权的 actor 或在 CDB 内等待。
    let lib_b_serial = format!("LIBB-{suffix}");
    let (entered, mut attaching) = tokio::sync::mpsc::channel(3);
    let (resume, paused) = mpsc::channel::<()>();
    let paused = Mutex::new(paused);
    let target = lib_b_serial.clone();
    let hook: LockDevicesHook = Arc::new(move |cfg| {
        if cfg.changer_serial == target {
            entered.try_send(()).unwrap();
            let result = paused
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(180));
            assert!(
                matches!(result, Err(mpsc::RecvTimeoutError::Disconnected)),
                "A 读写超时"
            );
        }
        Ok(Vec::new())
    });
    let cluster =
        ClusterHarness::start_zero_library_with_lock(catalog.clone(), topology.clone(), hook).await;
    let addr = cluster.follower_addr();

    // Onboard Library A and wait for online.

    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_a_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "lib-a"
        })),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    let ns_a = Uuid::parse_str(body["namespace"].as_str().unwrap()).unwrap();
    wait_onboard_online(addr, &lib_a_serial).await;

    let ns_a_str = ns_a.to_string();
    let headers = [("x-tapers-catalog-namespace", ns_a_str.as_str())];
    let admin = format!("/libraries/{lib_a_serial}/admin");
    let logical = format!("{admin}/logical-libraries");
    let (status, list) = http_request(addr, "GET", &logical, &headers, None).await;
    assert_eq!(status, 200, "{list}");
    let ll = Uuid::new_v4();
    let (status, created) = http_request(
        addr,
        "POST",
        &logical,
        &headers,
        Some(&json!({
            "version":1, "id":ll, "name":"tenant-a", "resources":list["unallocated_resources"]
        })),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    lib_a
        .insert_cartridge(SimCartridge::blank("R15AL8", 1 << 30), 0)
        .unwrap();

    let (status, context) = http_request(addr, "GET", &format!("{admin}/context"), &[], None).await;
    assert_eq!(status, 200, "{context}");
    submit_and_wait_rescan(
        addr,
        &admin,
        &headers,
        &json!({
            "version": 1, "library": lib_a_serial, "namespace": ns_a,
            "epoch":context["window"]["accepting"], "operation":Uuid::new_v4(),
            "change":{"kind":"library-rescan"}
        }),
    )
    .await;
    let pool = Uuid::new_v4();
    let ll_str = ll.to_string();
    let scoped = [headers[0], ("x-tapers-logical-library", ll_str.as_str())];
    let (status, created) = http_request(
        addr,
        "POST",
        &format!("{admin}/pools"),
        &scoped,
        Some(&json!({
            "version":1, "id":pool, "name":"pool-a", "file_limit":1000,
            "created_at_millis":1_700_000_000_000u64, "confirm_format":true,"tapes":["R15AL8"],
            "policy":{"media_restriction":"none","mount_limit":0,"low_space_warning_enabled":false,
                "low_space_warning_threshold":0,"no_space_warning_enabled":false}
        })),
    )
    .await;
    assert_eq!(status, 202, "{created}");
    wait_for_admin_task(
        addr,
        &format!("{admin}/pool-create/{pool}"),
        &scoped,
        Duration::from_secs(120),
    )
    .await;

    // Hot-plug Library B with 2 FC multipath target ports into the live cluster!

    let lib_b = SimLibrary::with_serials(
        lib_b_serial.clone(),
        vec![format!("DRVB1-{suffix}"), format!("DRVB2-{suffix}")],
        3,
        1,
    );
    lib_b.enable_changer_pr();
    lib_b
        .insert_cartridge(SimCartridge::blank("R15BL8", 1024), 0)
        .unwrap();
    let port1 = "0x500507630f001111";
    let port2 = "0x500507630f002222";
    attach_sim_library(&topology, &lib_b, 30, &[Some(port1), Some(port2)]);

    // Discovery finds both verified FC ports for Library B.
    let (st, disc) = http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(st, 200);
    let cand_b = disc["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["changer_serial"] == lib_b_serial)
        .expect("Library B discovered");
    assert_eq!(cand_b["eligible"], true, "{cand_b}");
    assert_eq!(cand_b["changer_target_ports"], json!([port1, port2]));

    // Onboard Library B with automatic port selection.

    let (st, admit_b) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    let ns_b = Uuid::parse_str(admit_b["namespace"].as_str().unwrap()).unwrap();
    assert_eq!(st, 202, "{admit_b}");
    tokio::time::timeout(Duration::from_secs(10), attaching.recv())
        .await
        .unwrap()
        .unwrap();
    let (status, view) =
        http_request(addr, "GET", &format!("{admin}/library"), &headers, None).await;
    assert_eq!(status, 200, "{view}");
    assert_eq!(view["library_serial"], lib_a_serial);
    let serial = lib_a_serial.clone();
    let root = cluster.root.join("workload-a");
    let verify = tokio::task::spawn_blocking(move || {
        use sha2::{Digest, Sha256};
        use tape_rs::client::fdb::{FdbClient, UploadCondition};
        let sdk = FdbClient::new([addr.to_string()])
            .unwrap()
            .with_logical_library(ll)
            .unwrap();
        let stat = sdk.stat(&serial, pool, "/").unwrap().unwrap();
        let parent = Uuid::parse_str(stat["id"].as_str().unwrap()).unwrap();
        std::fs::create_dir(&root).unwrap();
        let body = root.join("body");
        let data = b"library A during library B attachment";
        std::fs::write(&body, data).unwrap();
        let journal = root.join("upload");
        sdk.prepare_file(
            &serial,
            pool,
            "/file",
            &body,
            UploadCondition::Create {
                namespace: ns_a,
                parent,
            },
            None,
            &journal,
        )
        .unwrap();
        let original = sdk.upload_saved(&journal).unwrap();
        assert_eq!(
            original.details()["sha256"],
            format!("{:x}", Sha256::digest(data))
        );
        std::fs::remove_file(journal.join("receipt.json")).unwrap();
        let verify = move |name: &str| {
            assert_eq!(sdk.saved_receipt(&journal).unwrap().unwrap(), original);
            let stat = sdk.stat(&serial, pool, "/file").unwrap().unwrap();
            for field in ["namespace", "id", "version"] {
                assert_eq!(stat[field], original.details()[field]);
            }
            let output = root.join(name);
            sdk.download_new(&serial, pool, "/file", &output).unwrap();
            assert_eq!(std::fs::read(output).unwrap(), data);
        };
        verify("during");
        verify
    })
    .await
    .unwrap();
    let (status, pending) = http_request(
        addr,
        "GET",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, 200, "{pending}");
    assert_eq!(pending["phase"], "onboarding", "{pending}");
    // 恢复 B 的挂载时继续通过 A 的 SDK 读取，同步轮询 B 的上线状态。
    let reading = tokio::task::spawn_blocking(move || {
        drop(resume);
        verify("attaching");
        verify
    });
    let online_b = wait_onboard_online(addr, &lib_b_serial).await;
    assert_eq!(online_b["changer_target_port"], port1);
    let verify = reading.await.unwrap();
    tokio::task::spawn_blocking(move || verify("after"))
        .await
        .unwrap();

    // Strict replay check: specifying a port after automatic selection returns 409 Conflict.
    let (st, explicit_port_replay) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&json!({
            "changer_target_port": port1
        })),
    )
    .await;
    assert_eq!(
        st, 409,
        "specifying a port after automatic selection must return 409: {explicit_port_replay}"
    );

    // Verify BOTH Library A and Library B are online & routable on every node,
    // and Library A was never disrupted!
    for node in &cluster.nodes {
        let (st, cluster_json) = http_request(node.addr, "GET", "/cluster", &[], None).await;
        assert_eq!(st, 200);
        let libs = cluster_json["libraries"].as_array().unwrap();
        for serial in [&lib_a_serial, &lib_b_serial] {
            assert!(
                libs.iter()
                    .any(|library| library["changer_serial"] == *serial),
                "node {} missing {serial}: {cluster_json}",
                node.id
            );
        }
    }

    let ns_b_str = ns_b.to_string();
    let (st, show_a) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_a_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_a_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "Library A disrupted: {show_a}");
    let (st, show_b) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_b_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_b_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "Library B show failed: {show_b}");

    // Resume globally scoped tape pages on an owner without local device routes.
    let partial = catalog::drive_ha_router_with_registry(
        catalog.clone(),
        DynamicLibraryRegistry::new_empty(),
        HashMap::new(),
        Some(ReadStorageBudget::default()),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let partial_addr = listener.local_addr().unwrap();
    let partial_task = tokio::spawn(async move {
        axum::serve(listener, partial).await.unwrap();
    });
    let mut path = "/admin/tapes?limit=1".to_string();
    let mut locations = Vec::new();
    for page in 0..100 {
        let endpoint = if page == 0 { addr } else { partial_addr };
        let (status, list) = http_request(endpoint, "GET", &path, &[], None).await;
        assert_eq!(status, 200, "{list}");
        for row in list["items"].as_array().unwrap() {
            if row["library_serial"] == lib_a_serial || row["library_serial"] == lib_b_serial {
                locations.push((
                    row["barcode"].as_str().unwrap().to_owned(),
                    row["location_kind"].clone(),
                ));
            }
        }
        let Some(next) = list["next"].as_str() else {
            break;
        };
        path = format!("/admin/tapes?limit=1&after={next}");
    }
    assert_eq!(
        locations,
        vec![
            ("R15AL8".into(), json!("drive")),
            ("R15BL8".into(), json!("homeslot"))
        ]
    );

    // An accepted Range session counts as queued I/O even before its first part.
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest as _, Sha256};
    let (holder, _) = reservation::read_status(&lib_a.drive_as(0, 1))
        .unwrap()
        .holder
        .unwrap();
    let writer_node = u64::from(reservation::ReservationKey(holder).node());
    let writer = cluster
        .nodes
        .iter()
        .find(|node| node.id == writer_node)
        .unwrap()
        .addr;
    let path = URL_SAFE_NO_PAD.encode("/queued-range");
    let size = 512 << 10;
    let checksum = format!("{:x}", Sha256::digest(vec![0; size]));
    let (status, prepared) = http_request(
        writer,
        "POST",
        &format!("/v1/fdb/uploads/{lib_a_serial}/prepare?pool={pool}&path={path}"),
        &scoped,
        Some(&json!({"operation":Uuid::new_v4(),"size":size,"sha256":checksum,"previous":null,"barcode":null})),
    )
    .await;
    assert_eq!(status, 200, "{prepared}");
    let endpoint = format!("/v1/fdb/range-uploads/{lib_a_serial}?pool={pool}&path={path}");
    let plan =
        URL_SAFE_NO_PAD.encode(json!([{"start":0,"end":size,"sha256":checksum}]).to_string());
    let range_headers = [
        scoped[0],
        scoped[1],
        ("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap()),
        ("x-tapers-range-mode", "concurrent-v1"),
    ];
    let (status, session) = tokio::time::timeout(
        Duration::from_secs(15),
        http_request(
            writer,
            "POST",
            &endpoint,
            &[
                range_headers[0],
                range_headers[1],
                range_headers[2],
                range_headers[3],
                ("x-tapers-range-plan", &plan),
            ],
            None,
        ),
    )
    .await
    .expect("协商区间会话无需等待首段");
    assert_eq!(status, 202, "{session}");
    let (status, preview) = http_request(
        addr,
        "GET",
        &format!("{admin}/library/release-preview"),
        &headers,
        None,
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    let release = format!("{admin}/library/handoffs/{}", Uuid::new_v4());
    let request = json!({"action":"release","preview":preview["basis"]});
    let (status, response) = http_request(addr, "PUT", &release, &headers, Some(&request)).await;
    assert_eq!(status, 409, "{response}");
    assert_eq!(response["error"], "busy");
    let (status, _) = http_request(addr, "GET", &release, &headers, None).await;
    assert_eq!(status, 404);
    let (status, cancelled) = http_request(
        writer,
        "DELETE",
        &endpoint,
        &[
            range_headers[0],
            range_headers[1],
            range_headers[2],
            range_headers[3],
            (
                "x-tapers-range-session",
                session["session"].as_str().unwrap(),
            ),
        ],
        None,
    )
    .await;
    assert_eq!(status, 202, "{cancelled}");
    let release_commands = topology.command_log().len();
    let mut last_busy = Value::Null;
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let (status, response) =
                http_request(addr, "PUT", &release, &headers, Some(&request)).await;
            if matches!(status, 200 | 202) {
                break;
            }
            assert_eq!(status, 409, "{response}");
            assert_eq!(response["error"], "busy");
            last_busy = response;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("取消区间会话并结清原写入后应允许交还，原响应：{last_busy}"));
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let (status, receipt) = http_request(addr, "GET", &release, &headers, None).await;
            assert_eq!(status, 200, "{receipt}");
            if receipt["phase"] == "released" {
                assert_eq!(receipt["media_proof_required"], true);
                break;
            }
            assert_eq!(receipt["phase"], "releasing", "{receipt}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("当前延迟 PUT 的原索引欠账应在保留装载范围内完成并交还");
    assert_eq!(lib_a.loaded_barcode(0).as_deref(), Some("R15AL8"));
    use tape_rs::scsi::cdb::opcode;
    assert!(
        topology.command_log()[release_commands..]
            .iter()
            .all(|(_, _, opcode)| !matches!(*opcode, opcode::LOAD_UNLOAD | opcode::MOVE_MEDIUM))
    );

    partial_task.abort();
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn post_admission_device_lock_fault_blocks_preserves_fdb_and_recovers_in_place() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("LCK-{suffix}");
    let drv1 = format!("DRVL1-{suffix}");
    let sim_lib = SimLibrary::with_serials(lib_serial.clone(), vec![drv1], 2, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();
    attach_sim_library(&topology, &sim_lib, 10, &[None]);

    let fail_lock = Arc::new(AtomicBool::new(true));
    let fail_lock_hook = fail_lock.clone();
    let lock_hook: LockDevicesHook = Arc::new(move |lib| {
        if fail_lock_hook.load(Ordering::SeqCst) {
            return Err(tape_rs::error::TapeError::Ltfs(format!(
                "simulated flock conflict on {}",
                lib.changer_serial
            )));
        }
        Ok(Vec::new())
    });

    let cluster =
        ClusterHarness::start_zero_library_with_lock(catalog.clone(), topology, lock_hook).await;
    let addr = cluster.follower_addr();

    let req_body = json!({
        "name": "lock-recovery-lib"
    });
    let (st, admit_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(st, 202, "expected 202 Accepted: {admit_body}");
    let ns = Uuid::parse_str(admit_body["namespace"].as_str().unwrap()).unwrap();
    assert_eq!(admit_body["phase"], "onboarding");

    // Post-admission device lock failure transitions to blocked with structured reason.
    let blocked_body = wait_onboard_blocked(addr, &lib_serial).await;
    assert_eq!(blocked_body["phase"], "blocked");
    let reason = blocked_body["reason"].as_str().expect("structured reason");
    assert!(
        reason.contains("device_lock_failed"),
        "expected device_lock_failed in reason, got: {reason}"
    );

    // ZERO silent rollback or deletion of the FDB library record.
    assert!(
        catalog
            .get_managed_library(&lib_serial)
            .await
            .unwrap()
            .is_some(),
        "FDB library record must NOT be deleted on blocked"
    );

    // Replaying original operation with mismatched payload -> 409 Conflict.
    let (st, conflict_mismatch) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "different-name"
        })),
    )
    .await;
    assert_eq!(
        st, 409,
        "mismatched payload on blocked op must return 409: {conflict_mismatch}"
    );

    // Clear the underlying lock fault and retry with the ORIGINAL operation UUID.
    fail_lock.store(false, Ordering::SeqCst);
    let (st, resumed_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(st, 202, "resumed PUT should return 202: {resumed_body}");
    assert_eq!(resumed_body["phase"], "onboarding");
    assert!(resumed_body.get("reason").is_none() || resumed_body["reason"].is_null());

    // In-place recovery completes to online.
    let online_body = wait_onboard_online(addr, &lib_serial).await;
    assert_eq!(online_body["phase"], "online");

    // Idempotent replay once online returns 200 OK.
    let (st, replay_online) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(
        st, 200,
        "replay once online must return 200: {replay_online}"
    );

    let ns_str = ns.to_string();
    let (st, show_body) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "library show after recovery failed: {show_body}");

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn post_admission_changer_fence_fault_blocks_and_recovers_in_place() {
    exercise_manual_resume_with_cooldown(false, false, false).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn post_admission_changer_fence_fault_switches_port_with_one_retry() {
    exercise_manual_resume_with_cooldown(true, false, false).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn follower_attaches_alternate_port_after_log_replay_without_snapshot() {
    exercise_manual_resume_with_cooldown(true, true, false).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn repeated_put_preserves_fc_absence_until_switch() {
    exercise_manual_resume_with_cooldown(true, false, true).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，机械手和驱动器分别只在不同模拟节点可见"]
async fn fc_onboard_switch_with_drive_only_peer() {
    exercise_resume_topology(true, false, false, &[3]).await;
}

async fn exercise_manual_resume_with_cooldown(
    switch_port: bool,
    replay_follower: bool,
    repeat_onboarding: bool,
) {
    let drive_nodes = if replay_follower {
        &[1, 2, 3][..]
    } else if switch_port {
        &[1, 2][..]
    } else {
        &[1][..]
    };
    exercise_resume_topology(switch_port, replay_follower, repeat_onboarding, drive_nodes).await;
}

async fn exercise_resume_topology(
    switch_port: bool,
    replay_follower: bool,
    repeat_onboarding: bool,
    drive_nodes: &[u64],
) {
    use tape_rs::scsi::cdb::opcode;
    use tape_rs::scsi::onboarding_test_fixture::{Fault, FaultAction};

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("FNC-{suffix}");
    let drive = format!("DRVF1-{suffix}");
    let sim_lib = SimLibrary::with_serials(lib_serial.clone(), vec![drive.clone()], 2, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();
    let original = "0x5000a00000000001";
    let alternate = "0x5000a00000000002";
    let original_inventory_failed = Arc::new(AtomicBool::new(false));
    for node in if replay_follower { 1..=3 } else { 1..=1 } {
        topology.attach_custom(
            node,
            "/dev/sg10",
            Some(lib_serial.clone()),
            Some(original),
            {
                let sim_lib = sim_lib.clone();
                let original_inventory_failed = original_inventory_failed.clone();
                move || {
                    let changer = sim_lib.changer_as(node as u32);
                    if original_inventory_failed.load(Ordering::Acquire) {
                        // Keep INQUIRY and PR IN available on the original nexus.
                        for opcode in [opcode::READ_ELEMENT_STATUS, opcode::PERSISTENT_RESERVE_OUT]
                        {
                            changer.inject(Fault {
                                opcode,
                                action: FaultAction::HostError(3),
                                after: 0,
                                remaining: 0,
                            });
                        }
                    }
                    Ok(Box::new(changer))
                }
            },
        );
    }
    let drive_offline = Arc::new(AtomicBool::new(false));
    for &node in drive_nodes {
        topology.attach_custom(node, "/dev/sg11", Some(drive.clone()), None, {
            let sim_lib = sim_lib.clone();
            let drive_offline = drive_offline.clone();
            move || {
                if drive_offline.load(Ordering::Acquire) {
                    return Err(tape_rs::error::TapeError::ScsiHost(3));
                }
                Ok(Box::new(sim_lib.drive_as(0, node as u32)))
            }
        });
    }
    if switch_port {
        // The replacement changer can serve before the drives' pre-switch
        // cooldown ends because this node never owned the original changer.
        if replay_follower {
            for node in 1..=3 {
                let initiator = 100 + node as u32;
                sim_lib.set_changer_pr_nexus(initiator, 0x5000000000000000 + node, 2);
                topology.attach_changer(node, "/dev/sg12", &sim_lib, initiator, Some(alternate));
            }
        } else {
            // Issuer 2 is an original-port path in the replay topology.
            sim_lib.set_changer_pr_nexus(2, 0x5000000000000001, 2);
            topology.attach_changer(2, "/dev/sg12", &sim_lib, 2, Some(alternate));
        }
    }

    // Install an external PR on the changer right after preflight & FDB admission,
    // inside lock_devices (before changer actor spawns), so changer fencing deterministically fails.
    let injected = Arc::new(AtomicBool::new(false));
    let injected_hook = injected.clone();
    let sim_for_hook = sim_lib.clone();
    let drive_offline_hook = drive_offline.clone();
    let ext_key = reservation::ReservationKey(0xDEAD_BEEF_0000_0077u64);
    let lock_hook: LockDevicesHook = Arc::new(move |_| {
        if !injected_hook.swap(true, Ordering::SeqCst) {
            drive_offline_hook.store(true, Ordering::Release);
            let ext_changer = sim_for_hook.changer_as(99);
            reservation::fence(&ext_changer, ext_key).unwrap();
        }
        Ok(Vec::new())
    });

    let failing_follower = Arc::new(AtomicU64::new(0));
    let follower_lock_failures = Arc::new(AtomicU64::new(0));
    let node_locks = {
        let failing_follower = failing_follower.clone();
        let follower_lock_failures = follower_lock_failures.clone();
        let catalog = catalog.clone();
        Arc::new(move |node, config: &multilib::LibraryConfig| {
            if node == failing_follower.load(Ordering::Acquire)
                && config.changer_target_port.as_deref() == Some(alternate)
                && follower_lock_failures.fetch_add(1, Ordering::AcqRel) == 0
            {
                let record = futures_executor::block_on(
                    catalog.get_library_onboard_by_serial(&config.changer_serial),
                )
                .unwrap()
                .unwrap();
                assert_eq!(
                    record.phase,
                    tape_rs::managed_catalog::LibraryOnboardPhase::Onboarding
                );
                return Err(tape_rs::error::TapeError::NotReady(
                    "模拟从节点设备锁繁忙".into(),
                ));
            }
            lock_hook(config)
        })
    };
    let cluster = ClusterHarness::start_with_cooldown(
        std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4())),
        catalog.clone(),
        topology.clone(),
        node_locks,
        None,
        // Preserve the production ordering: cooldown lasts longer than the
        // coordinator's two-lease missing-candidate window.
        Duration::from_secs(if switch_port { 16 } else { 12 }),
    )
    .await;
    let mut addr = cluster.follower_addr();
    let lagging = if replay_follower {
        let leader = cluster
            .nodes
            .iter()
            .find_map(|node| {
                let leader = node.gateway_status.lock().unwrap().leader;
                (leader != 0).then_some(leader)
            })
            .unwrap();
        let lagging = cluster.nodes.iter().find(|node| node.id != leader).unwrap();
        addr = cluster
            .nodes
            .iter()
            .find(|node| node.id == leader)
            .unwrap()
            .addr;
        cluster.offline.store(lagging.id, Ordering::Release);
        Some(lagging)
    } else {
        None
    };

    let req_body = json!({
        "name": "fence-recovery-lib",
        "changer_target_port": original,
    });
    let (st, admit_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(st, 202, "expected 202 Accepted: {admit_body}");
    let ns = Uuid::parse_str(admit_body["namespace"].as_str().unwrap()).unwrap();

    // Changer PR fence fails -> onboarding transitions to blocked with structured reason.
    let blocked_body = wait_onboard_blocked(addr, &lib_serial).await;
    assert_eq!(blocked_body["phase"], "blocked");
    let reason = blocked_body["reason"].as_str().expect("structured reason");
    assert!(
        reason.contains("changer_fence_failed"),
        "expected changer_fence_failed in reason, got: {reason}"
    );
    assert!(
        catalog
            .get_managed_library(&lib_serial)
            .await
            .unwrap()
            .is_some(),
        "FDB library record must NOT be deleted on changer fence blocked"
    );

    let pr_out_count = || {
        topology
            .command_log()
            .iter()
            .filter(|(_, _, op)| *op == tape_rs::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT)
            .count()
    };
    let before_pause = pr_out_count();
    let before_original_pr_out = topology
        .command_log()
        .iter()
        .filter(|(_, path, op)| {
            path == "/dev/sg10" && *op == tape_rs::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT
        })
        .count();
    drive_offline.store(false, Ordering::Release);
    let drive_scope = format!("@drive/{lib_serial}/{drive}");
    let deadline = Instant::now() + Duration::from_secs(6);
    while !drive_nodes
        .iter()
        .filter(|&&node| lagging.is_none_or(|lagging| lagging.id != node))
        .all(|&node| {
            cluster.nodes[(node - 1) as usize]
                .attached_statuses
                .lock()
                .unwrap()
                .get(&drive_scope)
                .is_some_and(|status| {
                    let status = status.lock().unwrap();
                    status.executor.is_none() && status.local.contains("带库纳管正在等待续跑")
                })
        })
    {
        assert!(Instant::now() < deadline, "磁带机没有进入暂停后的冷却");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        pr_out_count(),
        before_pause,
        "default pause dispatched PR OUT"
    );

    // Clear the external reservation and submit the same serial once.
    let ext_changer = sim_lib.changer_as(99);
    reservation::release_and_unregister(&ext_changer, ext_key).unwrap();
    original_inventory_failed.store(switch_port, Ordering::Release);

    let (st, resumed_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(st, 202, "resumed PUT should return 202: {resumed_body}");
    assert_eq!(resumed_body["phase"], "onboarding");

    let replay = if let Some(lagging) = lagging {
        let deadline = Instant::now() + Duration::from_secs(18);
        loop {
            let (_, current) = http_request(
                addr,
                "GET",
                &format!("/admin/libraries/{lib_serial}/onboarding"),
                &[],
                None,
            )
            .await;
            assert_eq!(current["phase"], "onboarding", "{current}");
            if current["changer_target_port"] == alternate {
                break;
            }
            assert!(Instant::now() < deadline, "换绑未完成：{current}");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(lagging.registry.changer(&lib_serial).is_none());
        let leader = cluster.nodes.iter().find(|node| node.addr == addr).unwrap();
        let through = leader.gateway_status.lock().unwrap().applied_index;
        let command_count = topology.command_log().len();
        failing_follower.store(lagging.id, Ordering::Release);
        cluster.offline.store(0, Ordering::Release);
        Some((lagging, through, command_count))
    } else {
        None
    };
    let online_body = if repeat_onboarding {
        let path = format!("/admin/libraries/{lib_serial}/onboarding");
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut repeated = 0;
        loop {
            let (status, receipt) = http_request(addr, "PUT", &path, &[], Some(&req_body)).await;
            assert!(matches!(status, 200 | 202), "{status}: {receipt}");
            assert_eq!(receipt["namespace"], blocked_body["namespace"]);
            repeated += 1;
            if receipt["phase"] == "online" {
                assert!(repeated >= 3);
                break receipt;
            }
            assert_eq!(receipt["phase"], "onboarding", "{receipt}");
            assert!(
                Instant::now() < deadline,
                "重复 PUT {repeated} 次期间未完成 FC 切换：{receipt}"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    } else {
        wait_onboard_online(addr, &lib_serial).await
    };
    assert_eq!(online_body["phase"], "online");
    assert_eq!(online_body["namespace"], blocked_body["namespace"]);
    assert_eq!(
        online_body["changer_target_port"],
        if switch_port { alternate } else { original }
    );
    if switch_port {
        assert_eq!(
            topology
                .command_log()
                .iter()
                .filter(|(_, path, op)| {
                    path == "/dev/sg10" && *op == tape_rs::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT
                })
                .count(),
            before_original_pr_out,
            "旧路径在切换后不得发出 PR OUT"
        );
    }
    assert!(
        reservation::read_status(&sim_lib.changer_as(1))
            .unwrap()
            .holder
            .is_some()
    );
    assert!(
        reservation::read_status(&sim_lib.drive_as(0, 1))
            .unwrap()
            .holder
            .is_some()
    );

    let ns_str = ns.to_string();
    let (st, show_body) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(
        st, 200,
        "library show after fence recovery failed: {show_body}"
    );

    if let Some((lagging, through, command_count)) = replay {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let caught_up = lagging.gateway_status.lock().unwrap().applied_index >= through;
            let (_, attached, changers) = lagging.registry.control_snapshot();
            let attached = changers.contains_key(&lib_serial)
                && lagging.registry.drives_for_library(&lib_serial).len() == 1
                && attached.iter().any(|library| {
                    library.changer_serial == lib_serial
                        && library.changer_target_port.as_deref() == Some(alternate)
                });
            if caught_up && attached {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "从节点必须通过日志补挂 FC 备用端口，caught_up={caught_up} attached={attached}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(follower_lock_failures.load(Ordering::Acquire) >= 2);
        assert_eq!(cluster.snapshots.load(Ordering::Acquire), 0);
        assert!(
            topology
                .command_log()
                .iter()
                .skip(command_count)
                .any(|(node, path, _)| *node == lagging.id && path == "/dev/sg12")
        );
    }
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn node_restart_reloads_online_and_resumes_interrupted_onboarding_from_fdb() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_a_serial = format!("RSTA-{suffix}");
    let drv_a = format!("DRVA-{suffix}");
    let lib_a = SimLibrary::with_serials(lib_a_serial.clone(), vec![drv_a], 2, 1);
    lib_a.enable_changer_pr();

    let lib_b_serial = format!("RSTB-{suffix}");
    let drv_b = format!("DRVB-{suffix}");
    let lib_b = SimLibrary::with_serials(lib_b_serial.clone(), vec![drv_b.clone()], 3, 1);
    lib_b.enable_changer_pr();

    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib_a, 10, &[None]);

    // 1. Start at 0 libraries and dynamically onboard Library A -> online.
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();

    let (st, admit_a) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_a_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "restart-online"
        })),
    )
    .await;
    let ns_a = Uuid::parse_str(admit_a["namespace"].as_str().unwrap()).unwrap();
    assert_eq!(st, 202, "{admit_a}");
    wait_onboard_online(addr, &lib_a_serial).await;

    // 2. Admit Library B in FDB in `onboarding` phase while its hardware is not yet attached,
    //    and verify idempotent `202` replay, mismatched-payload `409`, and new-op `409`.

    let ns_b = Uuid::new_v4();
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: lib_b_serial.clone(),
            namespace: ns_b,
            name: Some("restart-pending".into()),
            changer_target_port: None,
            auto_resume: Some(true),
            requested_changer_target_port: None,
            drive_serials: vec![drv_b],
        })
        .await
        .unwrap();

    let (st, replay_onboarding) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "restart-pending"
        })),
    )
    .await;
    assert_eq!(
        st, 202,
        "replay while onboarding must return 202: {replay_onboarding}"
    );
    assert_eq!(replay_onboarding["phase"], "onboarding");

    let (st, conflict_mismatch) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "wrong-name"
        })),
    )
    .await;
    assert_eq!(
        st, 409,
        "mismatched replay while onboarding must return 409: {conflict_mismatch}"
    );

    let (st, conflict_other) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(
        st, 202,
        "omitting original options must keep the original intent: {conflict_other}"
    );
    assert_eq!(conflict_other["namespace"], replay_onboarding["namespace"]);

    // 3. Shut down all nodes (preserving raft.db data dirs), attach Library B hardware,
    //    and restart all nodes from FDB checkpoints!
    let data_root = cluster.shutdown_keep_data();
    attach_sim_library(&topology, &lib_b, 30, &[None]);

    let restarted = ClusterHarness::start_from_fdb_in_dir(
        data_root,
        catalog.clone(),
        topology,
        Arc::new(|_| Ok(Vec::new())),
        Some(suffix),
    )
    .await;
    let restarted_addr = restarted.follower_addr();

    // 5. Interrupted `onboarding` Library B automatically resumes from FDB checkpoints to `online`!
    let online_b = wait_onboard_phase_online(restarted_addr, &lib_b_serial, true).await;
    assert_eq!(online_b["phase"], "online");

    // 6. Both already-online Library A and resumed Library B are loaded and routable on every node.
    for node in &restarted.nodes {
        let (st, cluster_json) = http_request(node.addr, "GET", "/cluster", &[], None).await;
        assert_eq!(st, 200);
        let libs = cluster_json["libraries"].as_array().unwrap();
        assert!(
            libs.iter().any(|l| l["id"] == lib_a_serial),
            "restarted node {} missing Library A: {cluster_json}",
            node.id
        );
        assert!(
            libs.iter().any(|l| l["id"] == lib_b_serial),
            "restarted node {} missing Library B: {cluster_json}",
            node.id
        );
    }

    let ns_a_str = ns_a.to_string();
    let (st, show_a) = http_request(
        restarted_addr,
        "GET",
        &format!("/libraries/{lib_a_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_a_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "reloaded Library A show failed: {show_a}");

    let ns_b_str = ns_b.to_string();
    let (st, show_b) = http_request(
        restarted_addr,
        "GET",
        &format!("/libraries/{lib_b_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_b_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "resumed Library B show failed: {show_b}");

    restarted.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn asymmetric_partial_node_visibility_onboarding_and_drive_ha() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("ASYM-{suffix}");
    let drv1 = format!("DRVA1-{suffix}");
    let drv2 = format!("DRVA2-{suffix}");
    let sim_lib =
        SimLibrary::with_serials(lib_serial.clone(), vec![drv1.clone(), drv2.clone()], 4, 1);
    sim_lib.enable_changer_pr();

    // Asymmetric 3-node topology where NO single node sees all devices:
    // - Changer visible ONLY on nodes 1 & 2 (NOT on node 3)
    // - Drive 1 visible ONLY on nodes 1 & 3 (NOT on node 2)
    // - Drive 2 visible ONLY on nodes 2 & 3 (NOT on node 1)
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg10", &sim_lib, 1, None);
    topology.attach_drive(1, "/dev/sg11", &sim_lib, 0, 1, None);

    topology.attach_changer(2, "/dev/sg20", &sim_lib, 2, None);
    topology.attach_drive(2, "/dev/sg21", &sim_lib, 1, 2, None);

    topology.attach_drive(3, "/dev/sg30", &sim_lib, 0, 3, None);
    topology.attach_drive(3, "/dev/sg31", &sim_lib, 1, 3, None);

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    // Submit discovery and onboarding to node 3, which CANNOT see the changer at all!
    let node3_addr = cluster.nodes.iter().find(|n| n.id == 3).unwrap().addr;

    let (st, disc) = http_request(node3_addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(st, 200, "discover on node 3 failed: {disc}");
    let cand = disc["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["changer_serial"] == lib_serial)
        .expect("asymmetric library discovered from node 3");
    assert_eq!(
        cand["eligible"], true,
        "asymmetric library with >=1 node per device must be eligible: {cand}"
    );
    let mut expected_drives = vec![drv1.clone(), drv2.clone()];
    expected_drives.sort();
    assert_eq!(cand["drive_serials"], json!(expected_drives));

    let nodes_vis = cand["nodes"].as_array().unwrap();
    let n3_vis = nodes_vis
        .iter()
        .find(|n| n["node_id"] == 3)
        .expect("node 3 visibility");
    assert_eq!(n3_vis["changer_visible"], false);

    let (st, admit_body) = http_request(
        node3_addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "asymmetric-lib"
        })),
    )
    .await;
    let ns = Uuid::parse_str(admit_body["namespace"].as_str().unwrap()).unwrap();
    assert_eq!(
        st, 202,
        "expected 202 Accepted on asymmetric onboard: {admit_body}"
    );

    // Onboarding reaches online: changer fenced on node 1 or 2, drives HA across visible nodes.
    let online_body = wait_onboard_online(node3_addr, &lib_serial).await;
    assert_eq!(online_body["phase"], "online");
    assert_eq!(online_body["drive_serials"], json!(expected_drives));

    let status_node = cluster.nodes.iter().find(|n| n.id == 3).unwrap();
    let scopes = [
        format!("@drive/{lib_serial}/{drv1}"),
        format!("@drive/{lib_serial}/{drv2}"),
    ];
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let owners = {
            let statuses = status_node.attached_statuses.lock().unwrap();
            scopes.each_ref().map(|scope| {
                let status = statuses.get(scope)?.lock().unwrap();
                let owner = status.executor.as_ref()?;
                (status.executor_ready && owner.fenced).then_some(owner.node)
            })
        };
        if let [Some(first), Some(second)] = owners
            && first != second
        {
            assert!([1, 3].contains(&first), "drive 1 owner has no path");
            assert!([2, 3].contains(&second), "drive 2 owner has no path");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "drive owners did not spread: {owners:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Verify library show and logical-libraries work even when queried via node 3!
    let ns_str = ns.to_string();
    let (st, show_body) = http_request(
        node3_addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "library show on node 3 failed: {show_body}");

    let (st, ll_list) = http_request(
        node3_addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/logical-libraries"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(st, 200, "logical-libraries on node 3 failed: {ll_list}");
    assert_eq!(
        ll_list["unallocated_resources"]["drives"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn ltfsctl_onboard_and_onboard_status_cli_e2e() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("CLIE2E-{suffix}");
    let drv1 = format!("CLIDRV1-{suffix}");
    let drv2 = format!("CLIDRV2-{suffix}");
    let sim_lib =
        SimLibrary::with_serials(lib_serial.clone(), vec![drv1.clone(), drv2.clone()], 4, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();
    attach_sim_library(&topology, &sim_lib, 50, &[None]);

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let endpoint = cluster.follower_addr().to_string();
    let metadata = catalog::metadata_only_router(catalog.clone(), Default::default());
    let metadata_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let metadata_endpoint = metadata_listener.local_addr().unwrap().to_string();
    let metadata_server = tokio::spawn(async move {
        let _ = axum::serve(metadata_listener, metadata).await;
    });
    let discover = |owner: String, metadata: String| {
        tokio::task::spawn_blocking(move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args([
                    "-e", &metadata, "-e", &owner, "library", "discover", "--json",
                ])
                .output()
                .unwrap()
        })
    };

    // 1. Run `ltfsctl library discover --json`
    let disc_out = discover(endpoint.clone(), metadata_endpoint.clone())
        .await
        .unwrap();
    assert!(
        disc_out.status.success(),
        "discover stderr: {}",
        String::from_utf8_lossy(&disc_out.stderr)
    );
    let disc_json: Value = serde_json::from_slice(&disc_out.stdout).unwrap();
    assert!(
        disc_json["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["changer_serial"] == lib_serial && c["eligible"] == true),
        "candidate missing: {disc_json}"
    );

    // 2. Run `ltfsctl library onboard <serial> --name ... SERIAL --json`
    let onboard_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        let lib_serial = lib_serial.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args([
                    "-e",
                    &endpoint,
                    "library",
                    "onboard",
                    &lib_serial,
                    "--name",
                    "CLI Vault",
                    "--json",
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        onboard_out.status.success(),
        "onboard stderr: {}",
        String::from_utf8_lossy(&onboard_out.stderr)
    );
    let onboard_json: Value = serde_json::from_slice(&onboard_out.stdout).unwrap();
    assert!(onboard_json["namespace"].as_str().is_some());
    assert_eq!(onboard_json["changer_serial"], lib_serial);
    assert_eq!(onboard_json["name"], "CLI Vault");
    assert!(
        matches!(
            onboard_json["phase"].as_str(),
            Some("onboarding" | "online")
        ),
        "unexpected phase: {onboard_json}"
    );

    // 3. Idempotent retry via `SERIAL` alone
    let retry_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        let lib_serial = lib_serial.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args(["-e", &endpoint, "library", "onboard", &lib_serial, "--json"])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        retry_out.status.success(),
        "retry stderr: {}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let retry_json: Value = serde_json::from_slice(&retry_out.stdout).unwrap();
    assert_eq!(retry_json["namespace"], onboard_json["namespace"]);

    // 4. Poll `ltfsctl library onboard-status SERIAL --json` until online
    let deadline = Instant::now() + Duration::from_secs(20);
    let final_json = loop {
        let st_out = tokio::task::spawn_blocking({
            let endpoint = endpoint.clone();
            let lib_serial = lib_serial.clone();
            move || {
                std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                    .args([
                        "-e",
                        &endpoint,
                        "library",
                        "onboard-status",
                        &lib_serial,
                        "--json",
                    ])
                    .output()
                    .unwrap()
            }
        })
        .await
        .unwrap();
        assert!(
            st_out.status.success(),
            "status stderr: {}",
            String::from_utf8_lossy(&st_out.stderr)
        );
        let st_json: Value = serde_json::from_slice(&st_out.stdout).unwrap();
        if st_json["phase"] == "online" {
            break st_json;
        }
        assert_ne!(
            st_json["phase"], "blocked",
            "unexpectedly blocked: {st_json}"
        );
        assert!(
            Instant::now() < deadline,
            "timed out waiting for online: {st_json}"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    assert_eq!(final_json["changer_serial"], lib_serial);
    assert_eq!(final_json["name"], "CLI Vault");
    let drives: Vec<&str> = final_json["drive_serials"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(drives.contains(&drv1.as_str()) && drives.contains(&drv2.as_str()));
    let empty_discover = discover(endpoint.clone(), metadata_endpoint).await.unwrap();
    assert!(
        empty_discover.status.success(),
        "{}",
        String::from_utf8_lossy(&empty_discover.stderr)
    );
    let empty_result: Value = serde_json::from_slice(&empty_discover.stdout).unwrap();
    assert_eq!(empty_result["candidates"], json!([]));
    metadata_server.abort();

    // 5. Readable `ltfsctl library onboard-status SERIAL`
    let readable_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        let serial = lib_serial.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args(["-e", &endpoint, "library", "onboard-status", &serial])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        readable_out.status.success(),
        "readable status stderr: {}",
        String::from_utf8_lossy(&readable_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&readable_out.stdout);
    assert!(stdout.contains(&lib_serial), "{stdout}");
    assert!(stdout.contains("online"), "{stdout}");
    assert!(stdout.contains("CLI Vault"), "{stdout}");

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn node_restart_auto_resumes_blocked_onboarding_to_online_without_manual_put() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("BLKRST-{suffix}");
    let drv1 = format!("DRVBR1-{suffix}");
    let sim_lib = SimLibrary::with_serials(lib_serial.clone(), vec![drv1], 2, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();
    attach_sim_library(&topology, &sim_lib, 10, &[None]);

    let fail_lock: LockDevicesHook = Arc::new(|lib| {
        Err(tape_rs::error::TapeError::Ltfs(format!(
            "simulated flock conflict before restart on {}",
            lib.changer_serial
        )))
    });

    let cluster =
        ClusterHarness::start_zero_library_with_lock(catalog.clone(), topology.clone(), fail_lock)
            .await;
    let addr = cluster.follower_addr();

    let (st, admit_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "Auto-Resumed Vault", "auto_resume": true})),
    )
    .await;
    assert_eq!(st, 202, "expected 202 Accepted: {admit_body}");
    let ns = Uuid::parse_str(admit_body["namespace"].as_str().unwrap()).unwrap();

    // Wait until post-admission device lock fault puts the onboarding record into `blocked`.
    let blocked = wait_onboard_blocked(addr, &lib_serial).await;
    assert_eq!(blocked["phase"], "blocked");
    assert!(
        blocked["reason"]
            .as_str()
            .unwrap_or("")
            .contains("device_lock_failed")
    );

    // Shut down all nodes (preserving raft.db) and restart WITHOUT the lock fault,
    // and WITHOUT issuing any manual PUT {lib_serial}/onboarding.
    let data_root = cluster.shutdown_keep_data();
    let restarted = ClusterHarness::start_from_fdb_in_dir(
        data_root,
        catalog.clone(),
        topology,
        Arc::new(|_| Ok(Vec::new())),
        Some(suffix),
    )
    .await;
    let restarted_addr = restarted.follower_addr();

    // Poll GET {lib_serial}/onboarding directly until it auto-converges to `online`!
    let deadline = Instant::now() + Duration::from_secs(20);
    let online_body = loop {
        let (st, body) = http_request(
            restarted_addr,
            "GET",
            &format!("/admin/libraries/{lib_serial}/onboarding"),
            &[],
            None,
        )
        .await;
        assert_eq!(st, 200, "GET onboard status failed: {body}");
        if body["phase"] == "online" {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for blocked onboarding to auto-resume to online: {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(online_body["phase"], "online");
    assert!(online_body.get("reason").is_none() || online_body["reason"].is_null());

    // Verify custom `--name` also survived restart across all operational views.
    let (st, cluster_json) = http_request(restarted_addr, "GET", "/cluster", &[], None).await;
    assert_eq!(st, 200);
    let lib_entry = cluster_json["libraries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["changer_serial"] == lib_serial)
        .expect("library in /cluster");
    assert_eq!(lib_entry["name"], "Auto-Resumed Vault");

    let (st, libs_json) = http_request(restarted_addr, "GET", "/admin/libraries", &[], None).await;
    assert_eq!(st, 200);
    let item = libs_json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["library_serial"] == lib_serial)
        .expect("library in /admin/libraries");
    assert_eq!(item["name"], "Auto-Resumed Vault");

    let ns_str = ns.to_string();
    let (st, show_json) = http_request(
        restarted_addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_str)],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(show_json["library"]["name"], "Auto-Resumed Vault");

    restarted.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn preflight_rejects_pr_unsupported_and_truncated_read_keys_with_412_zero_fdb_writes() {
    use tape_rs::scsi::cdb::opcode;
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::sense::SenseInfo;
    use tape_rs::scsi::transport::ScsiTransport;

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    // (a) 机械手未开启 PR -> pr_unsupported == true -> 412 且零 FDB 写入
    let nopr_serial = format!("NOPR-{suffix}");
    let nopr_drv = format!("DRVNOPR-{suffix}");
    let nopr_lib = SimLibrary::with_serials(nopr_serial.clone(), vec![nopr_drv], 2, 1);

    // (b) 驱动器返回完整 8 字节 READ KEYS 头（声称 additional length = 8）但截断为 0 字节 key
    let trunc_serial = format!("TRPR-{suffix}");
    let trunc_drv = format!("DRVTRPR-{suffix}");
    let trunc_lib = SimLibrary::with_serials(trunc_serial.clone(), vec![trunc_drv.clone()], 2, 1);
    trunc_lib.enable_changer_pr();

    struct TruncatedKeysDrive {
        serial: String,
    }
    impl ScsiTransport for TruncatedKeysDrive {
        fn identity(&self) -> &str {
            &self.serial
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> tape_rs::error::Result<ScsiResult> {
            unreachable!()
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> tape_rs::error::Result<ScsiResult> {
            unreachable!()
        }
        fn execute_read(
            &self,
            cdb: &[u8],
            out: &mut [u8],
            _: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            match cdb[0] {
                opcode::INQUIRY if cdb[1] & 0x01 == 0 => {
                    out.fill(0);
                    out[0] = 0x01;
                    out[4] = 91;
                    out[8..16].copy_from_slice(b"IBM     ");
                    out[16..32].copy_from_slice(b"ULT3580-TD8     ");
                    out[32..36].copy_from_slice(b"0001");
                    Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 96,
                        duration_ms: 0,
                    })
                }
                opcode::INQUIRY => {
                    out.fill(0);
                    out[0] = 0x01;
                    out[1] = 0x80;
                    let s = self.serial.as_bytes();
                    out[2..4].copy_from_slice(&(s.len() as u16).to_be_bytes());
                    out[4..4 + s.len()].copy_from_slice(s);
                    Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 4 + s.len(),
                        duration_ms: 0,
                    })
                }
                opcode::PERSISTENT_RESERVE_IN => {
                    out.fill(0);
                    out[0..4].copy_from_slice(&1u32.to_be_bytes());
                    out[4..8].copy_from_slice(&8u32.to_be_bytes());
                    Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 8,
                        duration_ms: 0,
                    })
                }
                other => panic!("unexpected opcode 0x{other:02x}"),
            }
        }
    }

    let topology = SimTopology::new();
    attach_sim_library(&topology, &nopr_lib, 10, &[None]);
    for node in [1u64, 2, 3] {
        topology.attach_changer(node, "/dev/sg30", &trunc_lib, node as u32, None);
        let drv_serial = trunc_drv.clone();
        topology.attach_custom(
            node,
            "/dev/sg31",
            Some(trunc_drv.clone()),
            None,
            move || {
                Ok(Box::new(TruncatedKeysDrive {
                    serial: drv_serial.clone(),
                }))
            },
        );
    }

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();

    let (st1, body1) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{nopr_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st1, 412, "pr_unsupported 必须返回 412: {body1}");
    assert!(
        body1["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "pr_unsupported"),
        "{body1}"
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(&nopr_serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .get_managed_library(&nopr_serial)
            .await
            .unwrap()
            .is_none()
    );

    let (st2, body2) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{trunc_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st2, 412, "截断 READ KEYS 描述符必须返回 412: {body2}");
    assert!(
        body2["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "pr_probe_error"),
        "{body2}"
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(&trunc_serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .get_managed_library(&trunc_serial)
            .await
            .unwrap()
            .is_none()
    );

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn preflight_rejects_cross_node_dvcid_conflict_and_duplicate_dte_with_412_zero_fdb_writes() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    // 跨节点 DVCID 冲突：节点 1 报告 [A, B]，节点 2 报告 [A, C]
    let conflict_serial = format!("DVCX-{suffix}");
    let drv_a = format!("DRVA-{suffix}");
    let drv_b = format!("DRVB-{suffix}");
    let drv_c = format!("DRVC-{suffix}");
    let lib_n1 = SimLibrary::with_serials(
        conflict_serial.clone(),
        vec![drv_a.clone(), drv_b.clone()],
        2,
        1,
    );
    lib_n1.enable_changer_pr();
    let lib_n2 = SimLibrary::with_serials(
        conflict_serial.clone(),
        vec![drv_a.clone(), drv_c.clone()],
        2,
        1,
    );
    lib_n2.enable_changer_pr();

    // 单节点重复 DTE 序列号：同一机械手两个 DTE 报告相同驱动器序列号
    let dup_serial = format!("DVCD-{suffix}");
    let drv_dup = format!("DRVDUP-{suffix}");
    let lib_dup = SimLibrary::with_serials(
        dup_serial.clone(),
        vec![drv_dup.clone(), drv_dup.clone()],
        2,
        1,
    );
    lib_dup.enable_changer_pr();

    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg1", &lib_n1, 1, None);
    topology.attach_drive(1, "/dev/sg2", &lib_n1, 0, 1, None);
    topology.attach_drive(1, "/dev/sg3", &lib_n1, 1, 1, None);
    topology.attach_changer(2, "/dev/sg1", &lib_n2, 2, None);
    topology.attach_drive(2, "/dev/sg2", &lib_n2, 0, 2, None);
    topology.attach_drive(2, "/dev/sg3", &lib_n2, 1, 2, None);

    topology.attach_changer(1, "/dev/sg10", &lib_dup, 1, None);
    topology.attach_drive(1, "/dev/sg11", &lib_dup, 0, 1, None);

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();

    let (st1, body1) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{conflict_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st1, 412, "跨节点 DVCID 冲突必须返回 412: {body1}");
    assert!(
        body1["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "dvcid_mismatch"),
        "{body1}"
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(&conflict_serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .get_managed_library(&conflict_serial)
            .await
            .unwrap()
            .is_none()
    );

    let (st2, body2) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{dup_serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st2, 412, "单节点重复 DTE 序列号必须返回 412: {body2}");
    assert!(
        body2["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "dvcid_failed"),
        "{body2}"
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(&dup_serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .get_managed_library(&dup_serial)
            .await
            .unwrap()
            .is_none()
    );

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn preflight_rejects_dual_hba_same_wwpn_with_412_even_with_explicit_port_zero_fdb_writes() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let lib_serial = format!("DHBA-{suffix}");
    let drv_serial = format!("DRVDHBA-{suffix}");
    let sim_lib = SimLibrary::with_serials(lib_serial.clone(), vec![drv_serial], 2, 1);
    sim_lib.enable_changer_pr();

    let wwpn = "0x5000e11170186099";
    let topology = SimTopology::new();
    // 所有在线节点均通过双 HBA 看到同一 WWPN 的两条机械手路径 -> 没有任何节点可唯一绑定
    for node in [1u64, 2, 3] {
        topology.attach_changer(node, "/dev/sg10", &sim_lib, node as u32, Some(wwpn));
        topology.attach_changer(node, "/dev/sg11", &sim_lib, node as u32, Some(wwpn));
        topology.attach_drive(node, "/dev/sg12", &sim_lib, 0, node as u32, None);
    }

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();

    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "changer_target_port": wwpn,
        })),
    )
    .await;
    assert_eq!(
        st, 412,
        "双 HBA 同 WWPN 即使显式指定端口也必须返回 412: {body}"
    );
    assert!(
        body["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "changer_target_port_ambiguous"),
        "{body}"
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(&lib_serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .get_managed_library(&lib_serial)
            .await
            .unwrap()
            .is_none()
    );

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn discovery_skips_fdb_registered_devices_even_when_local_registry_is_empty() {
    use tape_rs::managed_catalog::LibraryOnboardInput;
    use tape_rs::scsi::cdb::opcode;

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    let fdb_serial = format!("FDBREG-{suffix}");
    let fdb_drv = format!("DRVFDB-{suffix}");
    let fdb_lib = SimLibrary::with_serials(fdb_serial.clone(), vec![fdb_drv.clone()], 2, 1);
    fdb_lib.enable_changer_pr();

    // 先在 FDB 写入纳管意图，而集群各节点的本地 DynamicLibraryRegistry 为空
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: fdb_serial.clone(),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![fdb_drv.clone()],
        })
        .await
        .unwrap();

    let topology = SimTopology::new();
    attach_sim_library(&topology, &fdb_lib, 10, &[None]);

    // Keep the runtime absent while the Leader reconciles the durable intent.
    let cluster = ClusterHarness::start_zero_library_with_lock(
        catalog.clone(),
        topology.clone(),
        Arc::new(|_| {
            Err(tape_rs::error::TapeError::NotReady(
                "模拟设备锁被占用".into(),
            ))
        }),
    )
    .await;
    let addr = cluster.follower_addr();

    let (st, disc_body) = http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(st, 200, "discover 应成功返回: {disc_body}");
    assert!(
        disc_body["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["changer_serial"] != fdb_serial),
        "FDB 已登记的带库不应再作为候选出现: {disc_body}"
    );

    // 核对 SimTopology 命令日志：不得向 FDB 已登记设备发出任何 PR IN 或 READ ELEMENT STATUS
    for (node, path, op) in topology.command_log() {
        assert_ne!(
            op,
            opcode::PERSISTENT_RESERVE_IN,
            "FDB 已登记设备不得收到 PERSISTENT RESERVE IN: node={node} path={path}"
        );
        assert_ne!(
            op,
            opcode::READ_ELEMENT_STATUS,
            "FDB 已登记设备不得收到 READ ELEMENT STATUS: node={node} path={path}"
        );
    }

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn drive_pr_fence_failure_blocks_onboarding_until_all_drives_ready() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("DPRF-{suffix}");
    let drv_a = format!("DRVA-{suffix}");
    let drv_b = format!("DRVB-{suffix}");
    let sim_lib =
        SimLibrary::with_serials(lib_serial.clone(), vec![drv_a.clone(), drv_b.clone()], 4, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();
    // Changer and Drive B are visible on all 3 nodes; Drive A is ONLY visible on Node 1!
    for node_id in [1u64, 2, 3] {
        let init = node_id as u32;
        topology.attach_changer(node_id, "/dev/sg10", &sim_lib, init, None);
        if node_id == 1 {
            topology.attach_drive(node_id, "/dev/sg11", &sim_lib, 0, init, None);
        }
        topology.attach_drive(node_id, "/dev/sg12", &sim_lib, 1, init, None);
    }

    // Inject an external PR reservation on Drive B right after FDB admission/Raft replication
    // when the first node attaches the library (after preflight passed).
    let ext_key = reservation::ReservationKey(0xDEAD_BEEF_0000_00B2u64);
    let inject_once = Arc::new(AtomicBool::new(true));
    let sim_for_lock = sim_lib.clone();
    let inject_for_lock = inject_once.clone();
    let lock_hook: LockDevicesHook = Arc::new(move |_| {
        if inject_for_lock.swap(false, Ordering::AcqRel) {
            let ext_drive_b = sim_for_lock.drive_as(1, 99);
            reservation::fence(&ext_drive_b, ext_key).unwrap();
        }
        Ok(Vec::new())
    });

    let mut cluster =
        ClusterHarness::start_zero_library_with_lock(catalog.clone(), topology.clone(), lock_hook)
            .await;
    let addr = cluster.nodes.iter().find(|n| n.id == 2).unwrap().addr;

    let req_body = json!({
        "name": "drive-pr-blocked",
        "auto_resume": true
    });
    let (st, admit_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(st, 202, "expected 202 Accepted: {admit_body}");
    let ns = Uuid::parse_str(admit_body["namespace"].as_str().unwrap()).unwrap();

    // Wait until changer has recorded inventory AND Drive B fence failure has blocked onboarding.
    let (_, route) = catalog
        .get_active_managed_library(&lib_serial)
        .await
        .unwrap()
        .expect("managed library exists in FDB");
    let inv_deadline = Instant::now() + Duration::from_secs(15);
    while catalog
        .active_library_inventory(&lib_serial, route)
        .await
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < inv_deadline,
            "changer did not record initial inventory"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let blocked = wait_onboard_blocked(addr, &lib_serial).await;
    assert_eq!(blocked["phase"], "blocked");
    let reason = blocked["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains(&format!("drive_fence_failed({drv_b})")),
        "expected drive_fence_failed({drv_b}) reason, got: {blocked}"
    );

    // Serving readiness of the empty Drive A requires confirming Idle in FDB first.
    let node_one = cluster.nodes.iter().find(|n| n.id == 1).unwrap();
    let drive_scope = format!("@drive/{lib_serial}/{drv_a}");
    let deadline = Instant::now() + Duration::from_secs(8);
    while !node_one
        .attached_statuses
        .lock()
        .unwrap()
        .get(&drive_scope)
        .is_some_and(|status| {
            let status = status.lock().unwrap();
            status.executor_ready
                && status
                    .executor
                    .as_ref()
                    .is_some_and(|owner| owner.fenced && owner.node == 1)
        })
    {
        assert!(
            Instant::now() < deadline,
            "驱动器 {drv_a} 没有完成空驱动器恢复"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let node_one = node_one.addr;
    let ready_path = format!("/readyz?library={lib_serial}");
    let (st, pending_ready) = http_request(node_one, "GET", &ready_path, &[], None).await;
    assert_eq!(st, 503, "{pending_ready}");
    assert_eq!(pending_ready["ready"], false);
    assert_eq!(pending_ready["error"], "library_onboard_pending");
    assert_eq!(pending_ready["library"], lib_serial);
    assert_eq!(pending_ready["phase"], "blocked");
    let (st, global_ready) = http_request(node_one, "GET", "/readyz", &[], None).await;
    assert_eq!(st, 503, "{global_ready}");

    let ns_str = ns.to_string();
    let logical_path = format!("/libraries/{lib_serial}/admin/logical-libraries");
    let logical_scope = [("x-tapers-catalog-namespace", ns_str.as_str())];
    let logical = Uuid::new_v4();
    let allocation = json!({
        "version": 1,
        "id": logical,
        "name": "blocked-drive-owner",
        "resources": {"drives": [drv_b], "storage_slots": [], "ie_slots": []},
    });
    let (st, rejected) = http_request(
        addr,
        "POST",
        &logical_path,
        &logical_scope,
        Some(&allocation),
    )
    .await;
    assert_eq!(st, 409, "{rejected}");
    assert!(
        rejected["detail"]
            .as_str()
            .is_some_and(|s| s.contains("首次在线纳管")),
        "{rejected}"
    );
    let (st, logical_list) = http_request(addr, "GET", &logical_path, &logical_scope, None).await;
    assert_eq!(st, 200, "{logical_list}");
    assert_eq!(logical_list["items"], json!([]), "{logical_list}");
    assert!(
        logical_list["unallocated_resources"]["drives"]
            .as_array()
            .unwrap()
            .contains(&json!(drv_b)),
        "{logical_list}"
    );
    cluster.stop_node(1);

    // Release Drive B's external PR while Node 1 (sole node seeing Drive A) is down!
    let ext_drive_b = sim_lib.drive_as(1, 99);
    reservation::release_and_unregister(&ext_drive_b, ext_key).unwrap();

    // Wait past the execution permit window: Drive B becomes ready on Node 2/3,
    // but Drive A's owner (Node 1) is down and its live lease has cleared/expired.
    // The library MUST NOT transition to online while Drive A has no live owner!
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let (st, still_not_online) = http_request(
        addr,
        "GET",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_ne!(
        still_not_online["phase"], "online",
        "library MUST NOT transition to online while sole owner of Drive A (Node 1) is down: {still_not_online}"
    );

    // Restore Drive A visibility on live Node 2 so Drive A can be fenced by a live owner
    // and regain an active execution permit & live onboarding lease!
    topology.attach_drive(2, "/dev/sg21", &sim_lib, 0, 2, None);

    // Poll until the cluster transitions blocked -> online once all drives + changer
    // hold live execution permits again (no manual PUT needed).
    let deadline = Instant::now() + Duration::from_secs(20);
    let online = loop {
        let (st, body) = http_request(
            addr,
            "GET",
            &format!("/admin/libraries/{lib_serial}/onboarding"),
            &[],
            None,
        )
        .await;
        assert_eq!(st, 200, "GET onboard status failed: {body}");
        if body["phase"] == "online" {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "library did not converge to online after Drive A regained a live owner: {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(online["phase"], "online");
    assert_eq!(online["namespace"], ns.to_string());

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (st, ready) = http_request(addr, "GET", &ready_path, &[], None).await;
        if st == 200 {
            assert_eq!(ready["ready"], true);
            break;
        }
        assert!(Instant::now() < ready_deadline, "{st} {ready}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (st, created) = http_request(
        addr,
        "POST",
        &logical_path,
        &logical_scope,
        Some(&allocation),
    )
    .await;
    assert_eq!(st, 201, "{created}");

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn partial_owner_uses_shared_catalog_for_notify_scope_and_tape_listing() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let libraries = [format!("AUTH-A-{suffix}"), format!("AUTH-B-{suffix}")];
    let mut servers = Vec::new();
    for serial in &libraries {
        catalog
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.clone(),
                namespace: Uuid::new_v4(),
                name: None,
                changer_target_port: None,
                auto_resume: None,
                requested_changer_target_port: None,
                drive_serials: vec![format!("D-{serial}")],
            })
            .await
            .unwrap();
        let (_, route) = catalog
            .get_active_managed_library(serial)
            .await
            .unwrap()
            .unwrap();
        let registry =
            DynamicLibraryRegistry::from_routes(BTreeMap::from([(serial.clone(), route)]));
        let app = catalog::drive_ha_router_with_registry(
            catalog.clone(),
            registry,
            HashMap::new(),
            Some(ReadStorageBudget::default()),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        servers.push((address, route, server));
    }

    let consumer = "/admin/notify/consumers/routed-by-library";
    let body = json!({"filter": {}, "from_start": true});
    for (serial, (address, route, _)) in libraries.iter().zip(&servers) {
        let (status, response) = http_request(*address, "PUT", consumer, &[], Some(&body)).await;
        assert_eq!(status, 400, "{response}");
        let (status, response) = http_request(
            *address,
            "POST",
            "/admin/notify/events/inject",
            &[],
            Some(&json!({"operation": Uuid::new_v4(), "event_type": "custom.test", "data": {}})),
        )
        .await;
        assert_eq!(status, 400, "{response}");
        assert!(response["error"].as_str().unwrap().contains("library"));
        let value = catalog
            .list_notify_consumers(serial, *route, None, 10)
            .await
            .unwrap();
        assert_eq!(value["consumers"], json!([]), "{value}");

        let (status, response) = http_request(*address, "GET", "/admin/tapes", &[], None).await;
        assert_eq!(status, 200, "{response}");
        for library in &libraries {
            assert!(
                response["inventory_available"].get(library).is_some(),
                "{response}"
            );
        }

        let path = format!("{consumer}?library={serial}");
        let (status, response) = http_request(*address, "PUT", &path, &[], Some(&body)).await;
        assert_eq!(status, 200, "{response}");
    }
    let cross_consumer = format!(
        "/admin/notify/consumers/cross-owner?library={}",
        libraries[1]
    );
    let (status, response) =
        http_request(servers[0].0, "PUT", &cross_consumer, &[], Some(&body)).await;
    assert_eq!(status, 200, "{response}");
    let (status, observed) = http_request(servers[1].0, "GET", &cross_consumer, &[], None).await;
    assert_eq!(status, 200, "{observed}");
    for field in ["id", "library", "namespace", "generation"] {
        assert_eq!(observed[field], response[field], "{observed}");
    }
    let unknown = format!("/admin/notify/consumers?library=UNKNOWN-{suffix}");
    let (status, response) = http_request(servers[0].0, "GET", &unknown, &[], None).await;
    assert_eq!(status, 404, "{response}");

    for (_, _, server) in servers {
        server.abort();
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn partial_owner_reads_remote_library_inventory_from_fdb() {
    partial_owner_scenario(false).await;
}

#[tokio::test]
#[ignore = "隔离 FDB 和模拟介质"]
async fn partial_owner_committed_sdk_receipts() {
    partial_owner_scenario(true).await;
}

async fn partial_owner_scenario(committed: bool) {
    use tape_rs::scsi::onboarding_test_fixture::SimCartridge;

    boot_fdb();
    let file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial_a = format!("READ-A-{suffix}");
    let serial_b = format!("READ-B-{suffix}");
    let drive_b = format!("READ-DRIVE-B-{suffix}");
    let barcode = "RO0001L8";
    let library_a = SimLibrary::with_serials(
        serial_a.clone(),
        vec![format!("READ-DRIVE-A-{suffix}")],
        2,
        1,
    );
    let library_b = SimLibrary::with_serials(serial_b.clone(), vec![drive_b.clone()], 2, 1);
    library_a.enable_changer_pr();
    library_b.enable_changer_pr();
    library_b
        .insert_cartridge(SimCartridge::blank(barcode, 1024), 0)
        .unwrap();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &library_a, 10, &[None]);
    attach_sim_library(&topology, &library_b, 30, &[None]);
    let blocked_serial = serial_b.clone();
    let locks: NodeLockDevicesHook = Arc::new(move |node, library| {
        if node == 1 && library.changer_serial == blocked_serial {
            return Err(tape_rs::error::TapeError::NotReady(
                "模拟 B 库本地锁冲突".into(),
            ));
        }
        Ok(Vec::new())
    });
    let root = std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4()));
    let cluster = ClusterHarness::start_with_node_locks(root, catalog, topology, locks, None).await;
    let partial = cluster.nodes.iter().find(|node| node.id == 1).unwrap();
    let peer = cluster.nodes.iter().find(|node| node.id == 2).unwrap();
    for serial in [&serial_a, &serial_b] {
        let path = format!("/admin/libraries/{serial}/onboarding");
        let (status, body) = http_request(
            peer.addr,
            "PUT",
            &path,
            &[],
            Some(&json!({"auto_resume": true})),
        )
        .await;
        assert_eq!(status, 202, "{body}");
        wait_onboard_phase_online(peer.addr, serial, true).await;
    }

    assert!(partial.registry.changer(&serial_a).is_some());
    assert!(partial.registry.changer(&serial_b).is_none());
    assert!(partial.registry.drives_for_library(&serial_b).is_empty());
    let prefix = format!("/libraries/{serial_b}/admin");
    let (status, context) =
        http_request(partial.addr, "GET", &format!("{prefix}/context"), &[], None).await;
    assert_eq!(status, 200, "{context}");
    let namespace = context["namespace"].as_str().unwrap();
    let correct = [("x-tapers-catalog-namespace", namespace)];
    let wrong_namespace = Uuid::new_v4().to_string();
    let wrong = [("x-tapers-catalog-namespace", wrong_namespace.as_str())];
    let (status, detail) = http_request(
        partial.addr,
        "GET",
        &format!("{prefix}/library"),
        &correct,
        None,
    )
    .await;
    assert_eq!(status, 200, "{detail}");
    assert_eq!(detail["library"]["local_attached"], false);

    for resource in [
        "drives".to_owned(),
        format!("drives/{drive_b}"),
        "nodes".to_owned(),
        "nodes/2".to_owned(),
        "tapes?limit=1".to_owned(),
        format!("tapes/{barcode}"),
    ] {
        let path = format!("{prefix}/{resource}");
        let (status, body) = http_request(partial.addr, "GET", &path, &correct, None).await;
        assert_eq!(status, 200, "{resource}: {body}");
        assert_eq!(body["library_serial"], serial_b, "{resource}: {body}");
        assert_eq!(body["namespace"], namespace, "{resource}: {body}");
        match resource.as_str() {
            "drives" => assert_eq!(body["items"][0]["serial"], drive_b),
            "nodes/2" => assert_eq!(body["item"]["id"], 2),
            "tapes?limit=1" => assert_eq!(body["items"][0]["barcode"], barcode),
            name if name.starts_with("tapes/") => assert_eq!(body["tape"]["barcode"], barcode),
            _ => {}
        }
        let (status, body) = http_request(partial.addr, "GET", &path, &wrong, None).await;
        assert_eq!(status, 409, "{resource}: {body}");
        assert_eq!(body["error"], "namespace_changed");
        let absent = format!("/libraries/ABSENT-{suffix}/admin/{resource}");
        let (status, body) = http_request(partial.addr, "GET", &absent, &correct, None).await;
        assert_eq!(status, 404, "{resource}: {body}");
        assert_eq!(body["error"], "library_not_found");
    }
    let (status, body) = http_request(
        partial.addr,
        "GET",
        &format!("{prefix}/tapes?unexpected=1"),
        &correct,
        None,
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let addr = partial.addr;
    {
        let namespace = namespace.to_owned();
        let serial_b = serial_b.clone();
        tokio::task::spawn_blocking(move || {
            let sdk = tape_rs::client::fdb::FdbClient::new([addr.to_string()]).unwrap();
            let page = sdk.tape_page(&serial_b, &namespace, None, None).unwrap();
            assert_eq!(page["items"][0]["barcode"], barcode);
            let tape = sdk.tape(&serial_b, &namespace, None, barcode).unwrap();
            assert_eq!(tape["tape"]["barcode"], barcode);
        })
        .await
        .unwrap();
    }
    if !committed {
        let endpoints = [partial.addr.to_string(), peer.addr.to_string()];
        let library = serial_b.clone();
        let ns = Uuid::parse_str(namespace).unwrap();
        tokio::task::spawn_blocking(move || {
            use tape_rs::client::fdb::{FdbClient, management::ManagementIntent};
            let peer = FdbClient::new([endpoints[1].clone()]).unwrap();
            let reader = FdbClient::new(endpoints).unwrap();
            let prepare = reader.prepare_control(&library, ns, json!({"kind":"library-rescan"}));
            let file = std::env::temp_dir().join(format!("rescan-{}", Uuid::new_v4()));
            peer.prepare_management(&library, ManagementIntent::LibraryRescan)
                .unwrap()
                .save_new(&file)
                .unwrap();
            let first = reader.submit_management(&file).unwrap();
            let replay = reader.submit_management(&file);
            std::fs::remove_file(file).unwrap();
            assert!(
                prepare.is_ok() && replay.is_ok(),
                "prepare {:?}, replay {replay:?}",
                prepare.err()
            );
            assert!(first["operation"].is_string(), "{first}");
            assert_eq!(first["operation"], replay.unwrap()["operation"]);
        })
        .await
        .unwrap();
    }
    // Submit on the mounted peer and read back the same identities on the partial owner.
    let logical_path = format!("{prefix}/logical-libraries");
    let (status, list) = http_request(peer.addr, "GET", &logical_path, &correct, None).await;
    assert_eq!(status, 200, "{list}");
    let resources = &list["unallocated_resources"];
    let ll_id = Uuid::new_v4();
    let (status, body) = http_request(
        partial.addr,
        "POST",
        &logical_path,
        &correct,
        Some(&json!({
            "version": 1, "id": ll_id, "name": "tenant-a",
            "resources": {
                "drives": [drive_b],
                "storage_slots": [resources["storage_slots"][1]],
                "ie_slots": resources["ie_slots"]
            }
        })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let change = Uuid::new_v4();
    let (status, receipt)=http_request(partial.addr,"PATCH",&format!("{logical_path}/{ll_id}"),&correct,Some(&json!({
        "version":1,"operation":change,"revision":1,
        "replacement":{"name":"tenant-b","resources":{"drives":[drive_b],"storage_slots":[resources["storage_slots"][1]],"ie_slots":resources["ie_slots"]}}
    }))).await;
    assert_eq!(status, 200, "{receipt}");
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let policy = format!(
        "policy?kind=drive&target={}",
        URL_SAFE_NO_PAD.encode(&drive_b)
    );
    for resource in [
        "logical-libraries".to_owned(),
        format!("logical-libraries/{ll_id}"),
        format!("logical-libraries/{ll_id}/changes/{change}"),
        policy.clone(),
    ] {
        let path = format!("{prefix}/{resource}");
        let (status, body) = http_request(partial.addr, "GET", &path, &correct, None).await;
        assert_eq!(status, 200, "{resource}: {body}");
        if resource.ends_with(&change.to_string()) {
            assert_eq!(body, receipt);
        }
        let (status, body) = http_request(partial.addr, "GET", &path, &wrong, None).await;
        assert_eq!(status, 409, "{resource}: {body}");
        let (status, body) = http_request(
            partial.addr,
            "GET",
            &format!("/libraries/ABSENT-{suffix}/admin/{resource}"),
            &correct,
            None,
        )
        .await;
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["error"], "library_not_found");
    }
    assert_eq!(
        http_request(
            partial.addr,
            "GET",
            &format!("{prefix}/{policy}"),
            &[],
            None
        )
        .await
        .0,
        200
    );
    assert_eq!(
        http_request(
            partial.addr,
            "GET",
            &format!("{logical_path}?unknown=1"),
            &correct,
            None
        )
        .await
        .0,
        400
    );
    let absent = Uuid::new_v4();
    for (resource, error) in [
        (
            format!("logical-libraries/activation/{absent}"),
            "logical_library_activation_not_found",
        ),
        (
            format!("logical-libraries/{ll_id}/changes/{absent}"),
            "logical_library_change_not_found",
        ),
        (
            format!("library/handoffs/{absent}"),
            "带库交还或加载请求不存在",
        ),
    ] {
        let path = format!("{prefix}/{resource}");
        let (status, body) = http_request(partial.addr, "GET", &path, &correct, None).await;
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["error"], error);
        assert_eq!(
            http_request(partial.addr, "GET", &path, &wrong, None)
                .await
                .0,
            409
        );
    }
    let pool_id = Uuid::new_v4();
    let ll_id_str = ll_id.to_string();
    let scoped = [
        ("x-tapers-catalog-namespace", namespace),
        ("x-tapers-logical-library", ll_id_str.as_str()),
    ];
    let mut pool = json!({
        "version": 1,
        "id": pool_id,
        "name": "archive-pool",
        "file_limit": 1000,
        "created_at_millis": 1_700_000_000_000u64,
        "policy": {
            "media_restriction": "none",
            "mount_limit": 0,
            "low_space_warning_enabled": false,
            "low_space_warning_threshold": 0,
            "no_space_warning_enabled": false
        }
    });
    let (status, body) = http_request(
        if committed { partial.addr } else { peer.addr },
        "POST",
        &format!("{prefix}/pools"),
        &scoped,
        Some(&pool),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    for action in [
        "import", "assign", "unassign", "online", "offline", "set", "validate", "reclaim", "move",
    ] {
        let suffix_path = format!("pools/{pool_id}/tapes/{barcode}/{action}");
        let (status, detail) = http_request(
            partial.addr,
            "POST",
            &format!("{prefix}/{suffix_path}"),
            &scoped,
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, 503, "{action}: {detail}");
        assert_eq!(detail["error"], "writer_route_unavailable");
        assert_eq!(detail["dispatched"], false);
        let (status, _) = http_request(
            partial.addr,
            "POST",
            &format!("/libraries/ABSENT-{suffix}/admin/{suffix_path}"),
            &scoped,
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, 404, "{action}");
    }
    if !committed {
        let (status, replayed) = http_request(
            partial.addr,
            "POST",
            &format!("{prefix}/pools"),
            &scoped,
            Some(&pool),
        )
        .await;
        assert_eq!(status, 200, "{replayed}");
        assert_eq!(replayed["created"], false);
        assert_eq!(replayed["pool"], body["pool"]);
    }
    for resource in ["stat", "children"] {
        let path = format!("/v1/fdb/{resource}/{serial_b}?pool={pool_id}&path=Lw");
        let expected = http_request(peer.addr, "GET", &path, &scoped, None).await;
        assert_eq!(expected.0, 200, "{resource}: {expected:?}");
        let actual = http_request(partial.addr, "GET", &path, &scoped, None).await;
        assert_eq!(actual, expected, "{resource}");
    }
    if !committed {
        let serial = serial_b.clone();
        let endpoints = [partial.addr.to_string(), peer.addr.to_string()];
        tokio::task::spawn_blocking(move || {
            use tape_rs::client::fdb::{
                FdbClient, ListObjectsOptions, UploadCondition, UploadStatus,
            };
            let mounted = FdbClient::new([endpoints[1].clone()])
                .unwrap()
                .with_logical_library(ll_id)
                .unwrap();
            let reader = FdbClient::new(endpoints)
                .unwrap()
                .with_logical_library(ll_id)
                .unwrap();
            let attributes = mounted
                .node_attributes(&serial, pool_id, "/")
                .unwrap()
                .unwrap();
            let actual = reader.node_attributes(&serial, pool_id, "/").unwrap();
            let stat = mounted.stat(&serial, pool_id, "/").unwrap().unwrap();
            let state = std::env::temp_dir().join(format!("partial-upload-{}", Uuid::new_v4()));
            std::fs::create_dir(&state).unwrap();
            let body = state.join("source");
            std::fs::write(&body, b"partial-owner").unwrap();
            let journal = state.join("upload");
            let prepared = mounted
                .prepare_file(
                    &serial,
                    pool_id,
                    "/file",
                    &body,
                    UploadCondition::Create {
                        namespace: Uuid::parse_str(stat["namespace"].as_str().unwrap()).unwrap(),
                        parent: Uuid::parse_str(stat["id"].as_str().unwrap()).unwrap(),
                    },
                    None,
                    &journal,
                )
                .unwrap();
            assert!(mounted.saved_receipt(&journal).unwrap().is_none());
            let receipt = reader.saved_receipt(&journal);
            let status = reader.status(&prepared);
            let listing = reader.list_objects_v2(&serial, pool_id, &ListObjectsOptions::default());
            std::fs::remove_dir_all(state).unwrap();
            assert_eq!(actual, Some(attributes));
            assert!(receipt.unwrap().is_none());
            assert!(matches!(status.unwrap(), UploadStatus::Unconfirmed));
            assert_eq!(listing.unwrap()["key_count"], 0);
        })
        .await
        .unwrap();
    }
    let selected_barcode = "RO0002L8";
    library_b
        .insert_cartridge(SimCartridge::blank(selected_barcode, 1 << 30), 1)
        .unwrap();
    let operation = Uuid::new_v4();
    let epoch = context["window"]["accepting"].as_u64().unwrap();
    let rescan = json!({
        "version": 1, "library": serial_b, "namespace": namespace,
        "epoch": epoch, "operation": operation, "change": {"kind": "library-rescan"}
    });
    let task = submit_and_wait_rescan(peer.addr, &prefix, &correct, &rescan).await;
    let preview =
        json!({"version":1,"name":"selected","file_limit":1000,"tapes":[selected_barcode]});
    let (status, body) = http_request(
        partial.addr,
        "POST",
        &format!("{prefix}/pool-create/preview"),
        &scoped,
        Some(&preview),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "eligible");
    let (status, body) = http_request(
        partial.addr,
        "POST",
        &format!("{prefix}/library/rescan"),
        &correct,
        Some(&rescan),
    )
    .await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "writer_route_unavailable");
    assert_eq!(body["dispatched"], false);
    let selection = Uuid::new_v4();
    pool["id"] = json!(selection);
    pool["name"] = json!("selected");
    if committed {
        pool["confirm_format"] = json!(true);
    }
    pool["tapes"] = json!([selected_barcode]);
    let (status, body) = http_request(
        peer.addr,
        "POST",
        &format!("{prefix}/pools"),
        &scoped,
        Some(&pool),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let receipt = format!("pool-create/{selection}");
    let show = format!("pools/{pool_id}");
    for resource in [
        receipt.as_str(),
        task.as_str(),
        "tasks",
        "pools",
        show.as_str(),
    ] {
        let headers = if resource.starts_with("pool") {
            &scoped[..]
        } else {
            &correct[..]
        };
        let path = format!("{prefix}/{resource}");
        let (status, body) = http_request(partial.addr, "GET", &path, headers, None).await;
        assert_eq!(status, 200, "{resource}: {body}");
        if resource == receipt {
            assert_eq!(body["id"], selection.to_string());
        } else if resource == task {
            assert_eq!(body["operation"], operation.to_string());
        } else if resource == show {
            assert_eq!(body["pool"]["id"], pool_id.to_string());
        } else {
            assert!(!body["items"].as_array().unwrap().is_empty());
        }
        let (status, body) = http_request(partial.addr, "GET", &path, &wrong, None).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["error"], "namespace_changed");
        let (status, body) = http_request(
            partial.addr,
            "GET",
            &format!("/libraries/ABSENT-{suffix}/admin/{resource}"),
            headers,
            None,
        )
        .await;
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["error"], "library_not_found");
    }
    let (status, body) = http_request(
        partial.addr,
        "GET",
        &format!("{prefix}/{receipt}"),
        &correct,
        None,
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], "pool_creation_not_found");
    if committed {
        wait_for_admin_task(
            peer.addr,
            &format!("{prefix}/{receipt}"),
            &scoped,
            Duration::from_secs(40),
        )
        .await;
        let serial = serial_b.clone();
        let catalog_namespace = Uuid::parse_str(namespace).unwrap();
        let endpoints = [partial.addr.to_string(), peer.addr.to_string()];
        tokio::task::spawn_blocking(move || {
            use tape_rs::client::{
                FileVersion,
                fdb::{
                    FdbClient, ListObjectsOptions, NodeCondition, RenameCondition, RenameSpec,
                    UploadCondition, UploadStatus,
                },
            };
            let mounted = FdbClient::new([endpoints[1].clone()])
                .unwrap()
                .with_logical_library(ll_id)
                .unwrap()
                .with_timeouts(Duration::from_secs(35), Duration::from_secs(20));
            let reader = FdbClient::new(endpoints)
                .unwrap()
                .with_logical_library(ll_id)
                .unwrap();
            let empty = Uuid::new_v4();
            let created = reader
                .create_pool(
                    &serial,
                    catalog_namespace,
                    empty,
                    "sdk-empty",
                    100,
                    1700000000000,
                )
                .unwrap();
            let fetched = reader.pool_by_id(&serial, empty).unwrap().unwrap();
            assert_eq!(created["pool"], fetched["pool"]);
            let pool = selection;
            let root = std::env::temp_dir().join(format!("partial-sdk-{}", Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let version = |path| {
                let stat = mounted.stat(&serial, pool, path).unwrap().unwrap();
                FileVersion::Fdb {
                    namespace: Uuid::parse_str(stat["namespace"].as_str().unwrap()).unwrap(),
                    inode: Uuid::parse_str(stat["id"].as_str().unwrap()).unwrap(),
                    version: stat["version"].as_u64().unwrap(),
                }
            };
            let request = root.join("mkdir");
            let node = reader
                .prepare_node_mutation(
                    &serial,
                    pool,
                    "/dir",
                    NodeCondition {
                        parent: version("/"),
                        node: None,
                    },
                    json!({"kind":"create-directory"}),
                    &request,
                )
                .unwrap();
            assert!(reader.node_mutation_status(&node).unwrap().is_none());
            let result = reader.run_node_mutation_saved(&request).unwrap();
            let actual = reader.node_mutation_status(&node).unwrap();
            let rename = root.join("rename");
            let spec = RenameSpec {
                pool,
                from: "/dir".into(),
                to: "/new".into(),
                condition: RenameCondition {
                    source: version("/dir"),
                    source_parent: version("/"),
                    destination_parent: version("/"),
                    target: None,
                },
                no_replace: true,
            };
            let prepared = reader.prepare_rename(&serial, &spec, &rename).unwrap();
            assert!(reader.rename_status(&prepared).unwrap().is_none());
            let renamed = reader.run_rename_saved(&rename).unwrap();
            let actual_rename = reader.rename_status(&prepared).unwrap();
            let FileVersion::Fdb {
                namespace,
                inode: parent,
                ..
            } = version("/")
            else {
                unreachable!()
            };
            let body = root.join("body");
            std::fs::write(&body, b"original upload").unwrap();
            let journal = root.join("upload");
            let upload = reader
                .prepare_file(
                    &serial,
                    pool,
                    "/file",
                    &body,
                    UploadCondition::Create { namespace, parent },
                    None,
                    &journal,
                )
                .unwrap();
            let committed = reader.upload_saved(&journal).unwrap();
            // Lose only the local acknowledgement. The query must use the original FDB receipt.
            std::fs::remove_file(journal.join("receipt.json")).unwrap();
            let receipt = reader.saved_receipt(&journal);
            let status = reader.status(&upload);
            let list = reader.list_objects_v2(&serial, pool, &ListObjectsOptions::default());
            let attr = reader.node_attributes(&serial, pool, "/file").unwrap();
            let output = root.join("download");
            assert_eq!(
                reader
                    .download_new(&serial, pool, "/file", &output)
                    .unwrap(),
                15
            );
            assert_eq!(std::fs::read(&output).unwrap(), b"original upload");
            assert!(matches!(
                reader.download_new(&serial, pool, "/absent", &root.join("missing")),
                Err(tape_rs::client::ClientError::NotFound)
            ));
            assert_eq!(actual.as_ref(), Some(&result));
            assert_eq!(actual_rename.as_ref(), Some(&renamed));
            assert_eq!(
                attr.unwrap(),
                mounted
                    .node_attributes(&serial, pool, "/file")
                    .unwrap()
                    .unwrap()
            );
            let recovered = receipt.unwrap().unwrap();
            assert_eq!(recovered.operation(), committed.operation());
            assert_eq!(recovered.version(), committed.version());
            assert_eq!(recovered.details(), committed.details());
            assert!(matches!(status.unwrap(), UploadStatus::Committed(1)));
            assert!(
                list.unwrap()["contents"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| o["key"] == "file")
            );
            std::fs::remove_dir_all(root).unwrap();
        })
        .await
        .unwrap();
    }
    let release = Uuid::new_v4();
    let path = format!("{prefix}/library/handoffs/{release}");
    let action = json!({"action":"release"});
    let (status, body) = http_request(partial.addr, "PUT", &path, &correct, Some(&action)).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "writer_route_unavailable");
    assert_eq!(body["dispatched"], false);
    let lib = serial_b.clone();
    let ns = Uuid::parse_str(namespace).unwrap();
    let endpoints = [partial.addr.to_string(), peer.addr.to_string()];
    let receipt = tokio::task::spawn_blocking(move || {
        let client = tape_rs::client::fdb::FdbClient::new(endpoints).unwrap();
        let preview = client.preview_library_release(&lib)?;
        assert_eq!(preview.basis.namespace, ns);
        client.submit_library_release(&tape_rs::library_release::PreparedLibraryRelease {
            operation: release,
            preview,
        })
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(receipt["operation"], release.to_string());
    let (status, body) = http_request(peer.addr, "PUT", &path, &correct, Some(&action)).await;
    assert!(matches!(status, 200 | 202), "{body}");
    let (status, body) = http_request(partial.addr, "GET", &path, &correct, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["operation"], release.to_string());
    assert_eq!(body["namespace"], namespace);
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn readyz_returns_503_when_fdb_has_managed_library_but_local_registry_is_empty() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("RDYZ-{suffix}");
    let namespace = Uuid::new_v4();
    let drv = format!("DRVR-{suffix}");
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: lib_serial.clone(),
            namespace,
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![drv],
        })
        .await
        .unwrap();

    let registry = DynamicLibraryRegistry::new_empty();
    let app = catalog::drive_ha_router_with_registry(
        catalog.clone(),
        registry,
        HashMap::new(),
        Some(ReadStorageBudget::default()),
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (st, body) = http_request(addr, "GET", "/readyz", &[], None).await;
    assert_eq!(
        st, 503,
        "expected 503 when FDB has managed libraries but local registry is empty: {body}"
    );
    assert_eq!(body["ready"], false);
    assert!(
        body["missing_libraries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(lib_serial.as_str())),
        "missing_libraries should list {lib_serial}: {body}"
    );

    for path in [
        "/admin/libraries".into(),
        format!("/admin/libraries?library={lib_serial}"),
    ] {
        let (status, body) = http_request(addr, "GET", &path, &[], None).await;
        assert_eq!(status, 200, "{body}");
        let listed = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["library_serial"] == lib_serial)
            .expect("FDB 中已登记但尚未挂载的带库应可查询");
        assert_eq!(listed["local_attached"], false);
        assert_eq!(listed["execution_readiness"], "unattached");
    }

    let detail = format!("/libraries/{lib_serial}/admin/library");
    let namespace = namespace.to_string();
    let headers = [("x-tapers-catalog-namespace", namespace.as_str())];
    let (status, body) = http_request(addr, "GET", &detail, &headers, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["library"]["local_attached"], false);
    let wrong = Uuid::new_v4().to_string();
    let wrong_headers = [("x-tapers-catalog-namespace", wrong.as_str())];
    let (status, body) = http_request(addr, "GET", &detail, &wrong_headers, None).await;
    assert_eq!(status, 409, "{body}");
    let absent_serial = format!("absent-{suffix}");
    let absent = format!("/libraries/{absent_serial}/admin/library");
    let (status, body) = http_request(addr, "GET", &absent, &headers, None).await;
    assert_eq!(status, 404, "{body}");

    let (found, missing) = tokio::task::spawn_blocking(move || {
        let endpoint = addr.to_string();
        let show = |serial: &str| {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args(["-e", &endpoint, "library", "show", serial, "--json"])
                .output()
                .unwrap()
        };
        (show(&lib_serial), show(&absent_serial))
    })
    .await
    .unwrap();
    assert!(
        found.status.success(),
        "{}",
        String::from_utf8_lossy(&found.stderr)
    );
    let shown: Value = serde_json::from_slice(&found.stdout).unwrap();
    assert_eq!(shown["local_attached"], false);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("404"));

    server.abort();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn restart_isolates_blocked_library_lock_conflict_while_online_library_recovers() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_a_serial = format!("ISOA-{suffix}");
    let lib_b_serial = format!("ISOB-{suffix}");
    let lib_a =
        SimLibrary::with_serials(lib_a_serial.clone(), vec![format!("DRVA-{suffix}")], 2, 1);
    let lib_b =
        SimLibrary::with_serials(lib_b_serial.clone(), vec![format!("DRVB-{suffix}")], 2, 1);
    lib_a.enable_changer_pr();
    lib_b.enable_changer_pr();

    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib_a, 10, &[None]);
    attach_sim_library(&topology, &lib_b, 30, &[None]);

    let fail_lock_b = Arc::new(AtomicBool::new(true));
    let fail_for_hook = fail_lock_b.clone();
    let serial_b_for_hook = lib_b_serial.clone();
    let lock_hook: LockDevicesHook = Arc::new(move |cfg| {
        if cfg.changer_serial == serial_b_for_hook && fail_for_hook.load(Ordering::Acquire) {
            return Err(tape_rs::error::TapeError::Ltfs(format!(
                "simulated lock held on {}",
                cfg.changer_serial
            )));
        }
        Ok(Vec::new())
    });

    let cluster = ClusterHarness::start_zero_library_with_lock(
        catalog.clone(),
        topology.clone(),
        lock_hook.clone(),
    )
    .await;
    let addr = cluster.follower_addr();

    // 1. Onboard Library A -> online.

    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_a_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "healthy-a"
        })),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    let ns_a = Uuid::parse_str(body["namespace"].as_str().unwrap()).unwrap();
    wait_onboard_online(addr, &lib_a_serial).await;

    // 2. Onboard Library B while its lock is held -> blocked (`device_lock_failed`).

    let req_b = json!({
        "name": "blocked-b"
    });
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&req_b),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    let blocked_b = wait_onboard_blocked(addr, &lib_b_serial).await;
    assert!(
        blocked_b["reason"]
            .as_str()
            .unwrap_or("")
            .starts_with("device_lock_failed:"),
        "expected device_lock_failed for Library B: {blocked_b}"
    );

    // 3. Restart the entire 3-node cluster from FDB while Library B's lock conflict is STILL active!
    let data_root = cluster.shutdown_keep_data();
    let restarted = ClusterHarness::start_from_fdb_in_dir(
        data_root,
        catalog.clone(),
        topology.clone(),
        lock_hook,
        Some(suffix),
    )
    .await;
    let r_addr = restarted.follower_addr();

    // 4. Verify healthy Library A and HTTP control plane recover cleanly,
    //    while Library B remains safely isolated without unlocked actors.
    let (st, cluster_json) = http_request(r_addr, "GET", "/cluster", &[], None).await;
    assert_eq!(st, 200, "{cluster_json}");
    let libs = cluster_json["libraries"].as_array().unwrap();
    assert!(
        libs.iter()
            .any(|library| library["changer_serial"] == lib_a_serial),
        "{cluster_json}"
    );
    assert!(
        libs.iter()
            .all(|library| library["changer_serial"] != lib_b_serial),
        "{cluster_json}"
    );

    let ns_a_str = ns_a.to_string();
    let (st, show_a) = http_request(
        r_addr,
        "GET",
        &format!("/libraries/{lib_a_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", &ns_a_str)],
        None,
    )
    .await;
    assert_eq!(
        st, 200,
        "healthy Library A must serve after restart: {show_a}"
    );

    // Wait for Library A to be ready on /readyz?library=<A>
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (st, body) = http_request(
            r_addr,
            "GET",
            &format!("/readyz?library={lib_a_serial}"),
            &[],
            None,
        )
        .await;
        if st == 200 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Library A did not become ready after restart: {st} {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let (status, global) = http_request(r_addr, "GET", "/readyz", &[], None).await;
    assert_eq!(status, 503, "{global}");
    assert!(
        global["missing_libraries"]
            .as_array()
            .unwrap()
            .contains(&json!(lib_b_serial))
    );
    let (status, scoped) = http_request(
        r_addr,
        "GET",
        &format!("/readyz?library={lib_b_serial}"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, 503, "{scoped}");
    let (status, _) = http_request(r_addr, "GET", "/readyz?library=UNKNOWN-TEST", &[], None).await;
    assert_eq!(status, 404);

    // Library B's FDB records remain intact and blocked.
    assert!(
        catalog
            .get_managed_library(&lib_b_serial)
            .await
            .unwrap()
            .is_some()
    );
    let (st, status_b) = http_request(
        r_addr,
        "GET",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(status_b["phase"], "blocked");

    // 5. Release Library B's lock conflict and retry original op -> converges cleanly to online!
    fail_lock_b.store(false, Ordering::Release);
    let (st, resume_b) = http_request(
        r_addr,
        "PUT",
        &format!("/admin/libraries/{lib_b_serial}/onboarding"),
        &[],
        Some(&req_b),
    )
    .await;
    assert_eq!(st, 202, "{resume_b}");
    wait_onboard_online(r_addr, &lib_b_serial).await;

    restarted.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn concurrent_serial_put_is_idempotent_and_payload_mismatch_conflicts() {
    struct BarrierDiscovery {
        inner: Arc<dyn NodeDeviceDiscovery>,
        barrier: Arc<std::sync::Barrier>,
    }

    impl NodeDeviceDiscovery for BarrierDiscovery {
        fn discover(
            &self,
            filter: &DiscoveryFilter,
        ) -> tape_rs::error::Result<NodeDiscoveryReport> {
            self.barrier.wait();
            self.inner.discover(filter)
        }
    }

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];

    // Helper to spin up a standalone onboard HTTP server with a 2-party discovery barrier
    // and an instant-ack Raft Admin mock so both concurrent PUTs race directly through
    // lookup by serial -> discovery -> admit_library_onboard!
    async fn start_barrier_onboard_server(
        catalog: Arc<ManagedCatalog>,
        topology: &SimTopology,
        node_id: u64,
        barrier: Arc<std::sync::Barrier>,
    ) -> (
        SocketAddr,
        tokio::task::JoinHandle<()>,
        mpsc::Sender<NodeInput>,
    ) {
        let (node_tx, node_rx) = mpsc::channel::<NodeInput>();
        thread::spawn(move || {
            for input in node_rx {
                if let NodeInput::Admin { reply, .. } = input {
                    let _ = reply.send(tape_rs::daemon::net::AdminReply::Ok("ok".into()));
                }
            }
        });
        let barrier_disc: Arc<dyn NodeDeviceDiscovery> = Arc::new(BarrierDiscovery {
            inner: Arc::new(topology.discovery_for(node_id)),
            barrier,
        });
        let discover_cfg = DiscoverConfig::new(
            node_id,
            HashMap::new(),
            barrier_disc,
            Arc::new(std::collections::BTreeSet::new),
        )
        .with_catalog(catalog.clone());
        let app = onboard_router(OnboardConfig::new(catalog, discover_cfg, node_tx.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, task, node_tx)
    }

    // Case 1: Two concurrent IDENTICAL PUTs with the same changer serial -> BOTH return 200/202!
    let lib1_serial = format!("CONC1-{suffix}");
    let lib1 = SimLibrary::with_serials(lib1_serial.clone(), vec![format!("DRVC1-{suffix}")], 2, 1);
    lib1.enable_changer_pr();
    let topo1 = SimTopology::new();
    attach_sim_library(&topo1, &lib1, 10, &[None]);

    let discovery_barrier = Arc::new(std::sync::Barrier::new(2));
    let (addr1, task1, _tx1) =
        start_barrier_onboard_server(catalog.clone(), &topo1, 1, discovery_barrier.clone()).await;
    let (peer, peer_task, _peer_tx) =
        start_barrier_onboard_server(catalog.clone(), &topo1, 2, discovery_barrier).await;
    use tape_rs::client::{
        ClientError,
        fdb::{FdbClient, LibraryOnboardOptions},
    };
    let submit = |addr: SocketAddr, serial: String| {
        tokio::task::spawn_blocking(move || {
            FdbClient::new([addr.to_string()])
                .unwrap()
                .onboard_library(
                    &serial,
                    LibraryOnboardOptions {
                        name: Some("same-payload".into()),
                        auto_resume: Some(true),
                        ..Default::default()
                    },
                )
                .unwrap()
        })
    };
    let (r1, r2) = tokio::join!(
        submit(addr1, lib1_serial.clone()),
        submit(peer, lib1_serial.clone())
    );
    let r1 = r1.unwrap();
    let r2 = r2.unwrap();
    assert_eq!(r1["namespace"], r2["namespace"]);
    assert!(r1["namespace"].as_str().is_some());
    assert_eq!(r1["auto_resume"], true);
    let reads_before_query = topo1.command_log().len();
    let path1 = format!("/admin/libraries/{lib1_serial}/onboarding");
    let (status, receipt) = http_request(peer, "GET", &path1, &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["namespace"], r1["namespace"]);
    assert_eq!(topo1.command_log().len(), reads_before_query);
    tokio::task::spawn_blocking(move || {
        let client = FdbClient::new([peer.to_string()]).unwrap();
        let replay = client.onboard_library(&lib1_serial, LibraryOnboardOptions::default()).unwrap();
        assert_eq!(replay["namespace"], receipt["namespace"]);
        assert_eq!(replay["name"], "same-payload");
        assert!(matches!(
            client.onboard_library(&lib1_serial, LibraryOnboardOptions { auto_resume: Some(false), ..Default::default() }),
            Err(ClientError::Rejected { status: 409, body }) if body.contains("onboard_conflict")
        ));
    }).await.unwrap();
    task1.abort();
    peer_task.abort();

    // Case 2: Two concurrent PUTs with the same changer serial and DIFFERING payloads ->
    //         one succeeds (200/202) and the conflicting one returns 409!
    let lib2_serial = format!("CONC2-{suffix}");
    let lib2 = SimLibrary::with_serials(lib2_serial.clone(), vec![format!("DRVC2-{suffix}")], 2, 1);
    lib2.enable_changer_pr();
    let topo2 = SimTopology::new();
    attach_sim_library(&topo2, &lib2, 20, &[None]);

    let (addr2, task2, _tx2) = start_barrier_onboard_server(
        catalog.clone(),
        &topo2,
        1,
        Arc::new(std::sync::Barrier::new(2)),
    )
    .await;

    let body2_a = json!({
        "name": "payload-a"
    });
    let body2_b = json!({
        "name": "payload-b"
    });
    let start_barrier2 = Arc::new(tokio::sync::Barrier::new(2));
    let b3 = start_barrier2.clone();
    let b4 = start_barrier2.clone();
    let path2 = format!("/admin/libraries/{lib2_serial}/onboarding");
    let (m1, m2) = tokio::join!(
        async {
            b3.wait().await;
            http_request(addr2, "PUT", &path2, &[], Some(&body2_a)).await
        },
        async {
            b4.wait().await;
            http_request(addr2, "PUT", &path2, &[], Some(&body2_b)).await
        }
    );
    let mut statuses = [m1.0, m2.0];
    statuses.sort_unstable();
    assert!(
        (statuses[0] == 200 || statuses[0] == 202) && statuses[1] == 409,
        "expected one 200/202 and one 409 for conflicting concurrent serial PUTs; got {m1:?} and {m2:?}"
    );
    task2.abort();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn explicit_wwpn_dvcid_failure_returns_412_with_zero_fdb_writes() {
    use tape_rs::error::TapeError;
    use tape_rs::scsi::cdb::opcode;
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::sense::SenseInfo;
    use tape_rs::scsi::transport::ScsiTransport;

    struct FailingDvcidChanger {
        serial: String,
    }
    impl ScsiTransport for FailingDvcidChanger {
        fn pr_initiator_port(&self) -> Option<u64> {
            Some(1)
        }
        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            Some(tape_rs::scsi::transport::FcTargetPort {
                wwpn: 0x5000e1117018600b,
                relative_id: Some(2),
            })
        }
        fn identity(&self) -> &str {
            &self.serial
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> tape_rs::error::Result<ScsiResult> {
            unreachable!()
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> tape_rs::error::Result<ScsiResult> {
            unreachable!()
        }
        fn execute_read(
            &self,
            cdb: &[u8],
            out: &mut [u8],
            _: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            match cdb[0] {
                opcode::INQUIRY if cdb[1] & 0x01 == 0 => {
                    out.fill(0);
                    out[0] = 0x08;
                    out[4] = 91;
                    out[8..16].copy_from_slice(b"SIM     ");
                    out[16..32].copy_from_slice(b"TAPE-RS CHANGER ");
                    out[32..36].copy_from_slice(b"0001");
                    Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 96,
                        duration_ms: 0,
                    })
                }
                opcode::INQUIRY => {
                    out.fill(0);
                    out[0] = 0x08;
                    out[1] = 0x80;
                    let s = self.serial.as_bytes();
                    out[2..4].copy_from_slice(&(s.len() as u16).to_be_bytes());
                    out[4..4 + s.len()].copy_from_slice(s);
                    Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 4 + s.len(),
                        duration_ms: 0,
                    })
                }
                opcode::PERSISTENT_RESERVE_IN => {
                    out.fill(0);
                    Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 8,
                        duration_ms: 0,
                    })
                }
                opcode::MODE_SENSE_10 => Err(TapeError::ScsiCommand {
                    status: 0x02,
                    sense_key: 0x02,
                    asc: 0x04,
                    ascq: 0x01,
                    sense: None,
                }),
                other => panic!("unexpected opcode 0x{other:02x}"),
            }
        }
    }

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("WWPNFAIL-{suffix}");
    let drv_serial = format!("DRVWWPN-{suffix}");
    let sim_lib = SimLibrary::with_serials(lib_serial.clone(), vec![drv_serial], 2, 1);
    sim_lib.enable_changer_pr();

    let wwpn_a = "0x5000e1117018600a";
    let wwpn_b = "0x5000e1117018600b";
    let topology = SimTopology::new();
    // 节点 1 同时看到双 WWPN：WWPN A 成功返回 DVCID，WWPN B 读取 DVCID 失败
    topology.attach_changer(1, "/dev/sg10", &sim_lib, 1, Some(wwpn_a));
    let failing_serial = lib_serial.clone();
    topology.attach_custom(
        1,
        "/dev/sg11",
        Some(lib_serial.clone()),
        Some(wwpn_b),
        move || {
            Ok(Box::new(FailingDvcidChanger {
                serial: failing_serial.clone(),
            }))
        },
    );
    topology.attach_drive(1, "/dev/sg12", &sim_lib, 0, 1, None);

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();

    let (st, fail_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "changer_target_port": wwpn_b
        })),
    )
    .await;
    assert_eq!(
        st, 412,
        "显式选择 DVCID 失败的 WWPN B 必须返回 412，实际 {st}: {fail_body}"
    );
    assert!(
        fail_body["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "dvcid_failed"),
        "应报告 dvcid_failed：{fail_body}"
    );
    // 确认零 FDB 写入
    assert!(
        catalog
            .get_library_onboard_by_serial(&lib_serial)
            .await
            .unwrap()
            .is_none(),
        "412 失败不得写入 onboard 操作记录"
    );
    assert!(
        catalog
            .get_managed_library(&lib_serial)
            .await
            .unwrap()
            .is_none(),
        "412 失败不得写入受管带库记录"
    );

    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn metadata_only_router_refreshes_routes_after_online_onboarding() {
    use tape_rs::managed_catalog::LibraryOnboardInput;

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    // Start a metadata-only router at 0 libraries (simulating --fdb-metadata-readonly).
    let router = tape_rs::daemon::http::catalog::metadata_only_router(
        catalog.clone(),
        std::collections::BTreeMap::new(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("META-{suffix}");
    let drv_serial = format!("DRVMETA-{suffix}");

    // Initially unknown -> 404 on per-library route.
    let (st, _) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 404);

    let scoped_serial = format!("SCOPE-{suffix}");

    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: scoped_serial.clone(),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![format!("DRVSC-{suffix}")],
        })
        .await
        .unwrap();
    let (_, scoped_route) = catalog
        .get_active_managed_library(&scoped_serial)
        .await
        .unwrap()
        .unwrap();
    let scoped_router = catalog::metadata_only_scoped_router(
        catalog.clone(),
        BTreeMap::from([(scoped_serial.clone(), scoped_route)]),
        Some(scoped_serial.clone()),
    );
    let scoped_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let scoped_addr = scoped_listener.local_addr().unwrap();
    let scoped_task = tokio::spawn(async move {
        axum::serve(scoped_listener, scoped_router).await.unwrap();
    });

    // Onboard a new library in FDB without restarting the metadata-only router.

    let ns = Uuid::new_v4();
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: lib_serial.clone(),
            namespace: ns,
            name: Some("meta-refreshed".into()),
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![drv_serial],
        })
        .await
        .unwrap();

    let notify_path = format!("/admin/notify/consumers?library={lib_serial}");
    let (status, consumers) = http_request(addr, "GET", &notify_path, &[], None).await;
    assert_eq!(status, 200, "{consumers}");
    let (status, body) = http_request(addr, "GET", "/admin/tapes", &[], None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["inventory_available"].get(&scoped_serial).is_some());
    let (status, body) = http_request(addr, "GET", "/admin/notify/consumers", &[], None).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = http_request(scoped_addr, "GET", &notify_path, &[], None).await;
    assert_eq!(status, 404, "{body}");

    // Direct per-library query must succeed immediately via route-miss refresh!
    let ns_header = ns.to_string();
    let (st, lib_body) = http_request(
        addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", ns_header.as_str())],
        None,
    )
    .await;
    assert_eq!(
        st, 200,
        "metadata-only router should refresh route on miss: {lib_body}"
    );
    assert_eq!(lib_body["library_serial"], lib_serial);

    // GET /admin/libraries must also include the newly onboarded library without restart!
    let (st, list_body) = http_request(addr, "GET", "/admin/libraries", &[], None).await;
    assert_eq!(st, 200, "GET /admin/libraries failed: {list_body}");
    let items = list_body["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["library_serial"] == lib_serial),
        "newly onboarded library missing from /admin/libraries: {list_body}"
    );

    let (status, scoped) = http_request(scoped_addr, "GET", "/admin/libraries", &[], None).await;
    assert_eq!(status, 200, "{scoped}");
    let scoped_items = scoped["items"].as_array().unwrap();
    assert_eq!(scoped_items.len(), 1);
    assert_eq!(scoped_items[0]["library_serial"], scoped_serial);
    let (status, _) = http_request(
        scoped_addr,
        "GET",
        &format!("/libraries/{lib_serial}/admin/library"),
        &[("x-tapers-catalog-namespace", ns_header.as_str())],
        None,
    )
    .await;
    assert_eq!(status, 404);
    for resource in [
        "drives",
        "nodes",
        "tapes",
        "tasks",
        "pools",
        "logical-libraries",
        "logical-libraries/activation/unknown",
        "logical-libraries/unknown/changes/unknown",
        "library/handoffs/00000000-0000-0000-0000-000000000001",
        "policy",
        "pool-create/unknown",
        "tasks/1/unknown",
        "pools/example",
    ] {
        let (status, body) = http_request(
            scoped_addr,
            "GET",
            &format!("/libraries/{lib_serial}/admin/{resource}"),
            &[("x-tapers-catalog-namespace", ns_header.as_str())],
            None,
        )
        .await;
        assert_eq!(status, 404, "{resource}: {body}");
        assert_eq!(body["error"], "library_not_found");
    }
    let (status, body) = http_request(
        scoped_addr,
        "POST",
        &format!("/libraries/{lib_serial}/admin/pool-create/preview"),
        &[("x-tapers-catalog-namespace", ns_header.as_str())],
        None,
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"], "library_not_found");
    scoped_task.abort();
    task.abort();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn lost_raft_replication_ack_when_already_online_returns_200_ok() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let lib_serial = format!("LOSTACK-{suffix}");
    let drv_serial = format!("DRVLOST-{suffix}");
    let sim_lib = SimLibrary::with_serials(lib_serial.clone(), vec![drv_serial], 2, 1);
    sim_lib.enable_changer_pr();

    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg10", &sim_lib, 1, None);
    topology.attach_drive(1, "/dev/sg11", &sim_lib, 0, 1, None);

    let (node_tx, node_rx) = mpsc::channel::<NodeInput>();
    let fixture_serial = lib_serial.clone();

    // Simulate Leader applying RegisterLibrary and the library reaching `online`,
    // while the Raft replication response is lost (reply channel dropped)!
    let fixture_cluster = cluster_file.clone();
    let node_thread = thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        if let Ok(NodeInput::Admin { reply, .. }) = node_rx.recv() {
            // Seed the committed receipt only for the lost-ack simulation.
            rt.block_on(async {
                let db = foundationdb::Database::new(Some(&fixture_cluster)).unwrap();
                let tx = db.create_trx().unwrap();
                let mut key = b"tape-rs/catalog/22/\x85/A/".to_vec();
                key.extend_from_slice(fixture_serial.as_bytes());
                key.extend_from_slice(&[0, 0]);
                let row = tx.get(&key, false).await.unwrap().unwrap();
                let mut receipt: Value = serde_json::from_slice(&row).unwrap();
                receipt["phase"] = json!("online");
                tx.set(&key, &serde_json::to_vec(&receipt).unwrap());
                tx.commit().await.unwrap();
            });
            drop(reply);
        }
    });

    let discover_cfg = DiscoverConfig::new(
        1,
        HashMap::new(),
        Arc::new(topology.discovery_for(1)),
        Arc::new(std::collections::BTreeSet::new),
    );
    let mut onboard_cfg = OnboardConfig::new(catalog.clone(), discover_cfg, node_tx);
    onboard_cfg.replicate_timeout = Duration::from_millis(150);
    let router = onboard_router(onboard_cfg);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{lib_serial}/onboarding"),
        &[],
        Some(&json!({
            "name": "lost-ack"
        })),
    )
    .await;
    assert_eq!(
        st, 200,
        "lost Raft ack after library already reached online must return 200 OK, got {st}: {body}"
    );
    assert_eq!(body["phase"], "online");
    assert_eq!(body["changer_serial"], lib_serial);

    task.abort();
    let _ = node_thread.join();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn leader_without_local_device_lock_still_assigns_follower() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let serial = format!("LEAD-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![format!("DRVL-{suffix}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib, 10, &[None]);
    let failed_node = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let lock_failures = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let lock_hook: NodeLockDevicesHook = {
        let failed_node = failed_node.clone();
        let lock_failures = lock_failures.clone();
        Arc::new(move |id, _| {
            if failed_node.load(Ordering::Acquire) == id {
                lock_failures.fetch_add(1, Ordering::Relaxed);
                return Err(tape_rs::error::TapeError::NotReady(
                    "Leader 本机锁冲突".into(),
                ));
            }
            Ok(Vec::new())
        })
    };
    let root = std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4()));
    let cluster =
        ClusterHarness::start_with_node_locks(root, catalog, topology, lock_hook, None).await;
    let addr = cluster.follower_addr();
    let follower = cluster.nodes.iter().find(|node| node.addr == addr).unwrap();
    let leader = follower.gateway_status.lock().unwrap().leader;
    assert_ne!(leader, 0);
    failed_node.store(leader, Ordering::Release);

    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume": true})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    wait_onboard_phase_online(addr, &serial, true).await;
    assert_eq!(follower.gateway_status.lock().unwrap().leader, leader);
    assert_ne!(lock_failures.load(Ordering::Acquire), 0);
    let scopes = [serial.clone(), format!("@drive/{serial}/DRVL-{suffix}")];
    let owners = |node: &NodeHarness| {
        scopes.each_ref().map(|scope| {
            let statuses = node.attached_statuses.lock().unwrap();
            let s = statuses.get(scope)?.lock().unwrap();
            let owner = s.executor.as_ref()?;
            (s.executor_ready && owner.fenced).then_some((owner.node, owner.round))
        })
    };
    let original = owners(follower);
    assert!(original.iter().all(Option::is_some));
    failed_node.store(0, Ordering::Release);
    let local = cluster.nodes.iter().find(|n| n.id == leader).unwrap();
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(owners(follower), original);
        if owners(local) == original {
            break;
        }
        assert!(Instant::now() < until, "Leader 补挂后未发布原执行者和轮次");
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(owners(follower), original);
    assert_eq!(owners(local), original);
    assert_eq!(local.gateway_status.lock().unwrap().leader, leader);
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn sole_visible_drive_recovers_after_external_pr_blocks_initial_register() {
    exercise_fixed_port_resume(true).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn manual_resume_after_restart_waits_for_sdk_put_without_new_pr_out() {
    exercise_fixed_port_resume(false).await;
}

async fn exercise_fixed_port_resume(auto_resume: bool) {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("FIRST-{suffix}");
    let drive = format!("DRVF-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    let wwpn = "0x500507630f004321";
    topology.attach_changer(1, "/dev/sg10", &lib, 1, Some(wwpn));
    topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
    let foreign_key = reservation::ReservationKey(999);
    let inject = Arc::new(AtomicBool::new(true));
    let lock_hook: LockDevicesHook = {
        let lib = lib.clone();
        Arc::new(move |_| {
            if inject.swap(false, Ordering::AcqRel) {
                reservation::fence(&lib.drive_as(0, 99), foreign_key).unwrap();
            }
            Ok(Vec::new())
        })
    };
    let cluster =
        ClusterHarness::start_zero_library_with_lock(catalog.clone(), topology.clone(), lock_hook)
            .await;
    let addr = cluster.follower_addr();

    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume": auto_resume})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let blocked = wait_onboard_blocked(addr, &serial).await;
    assert!(
        blocked["reason"]
            .as_str()
            .unwrap()
            .contains(&format!("drive_fence_failed({drive})")),
        "{blocked}"
    );
    let foreign = lib.drive_as(0, 99);
    assert_eq!(
        reservation::read_status(&foreign).unwrap().keys,
        [foreign_key.0]
    );
    reservation::release_and_unregister(&foreign, foreign_key).unwrap();
    if auto_resume {
        let online = wait_onboard_phase_online(addr, &serial, true).await;
        assert_eq!(online["changer_target_port"], wwpn);
        cluster.shutdown();
        return;
    }

    use tape_rs::client::fdb::{FdbClient, LibraryOnboardOptions};
    let write_count = || {
        topology
            .command_log()
            .into_iter()
            .filter(|(_, _, opcode)| *opcode == tape_rs::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT)
            .count()
    };
    let before = write_count();
    let data_root = cluster.shutdown_keep_data();
    let restarted = ClusterHarness::start_from_fdb_in_dir(
        data_root,
        catalog,
        topology.clone(),
        Arc::new(|_| Ok(Vec::new())),
        Some(&suffix),
    )
    .await;
    let reader = restarted.nodes[0].addr;
    let submitter = restarted.nodes[1].addr;
    let serial_for_sdk = serial.clone();
    let namespace = blocked["namespace"].clone();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let receipt = tokio::task::spawn_blocking(move || {
        FdbClient::new([reader.to_string()])
            .unwrap()
            .onboard_library_status(&serial_for_sdk)
            .unwrap()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(receipt["phase"], "blocked", "{receipt}");
    assert_eq!(receipt["namespace"], namespace);
    assert_eq!(write_count(), before, "默认阻塞期间和重启后不得发出 PR OUT");
    let serial_for_sdk = serial.clone();
    let accepted = tokio::task::spawn_blocking(move || {
        FdbClient::new([submitter.to_string()])
            .unwrap()
            .onboard_library(&serial_for_sdk, LibraryOnboardOptions::default())
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(accepted["namespace"], namespace);
    let online = wait_onboard_online(reader, &serial).await;
    assert_eq!(online["namespace"], namespace);
    assert_eq!(online["changer_target_port"], wwpn);
    restarted.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn third_node_resumes_after_register_ack_loss_and_pr_reads_fail() {
    use tape_rs::scsi::cdb::opcode;
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::transport::ScsiTransport;

    struct RegisterThenFailRead {
        drive: Box<dyn ScsiTransport + Send>,
        registered: Arc<AtomicBool>,
        lose_ack: bool,
        failed: Arc<AtomicBool>,
    }
    impl ScsiTransport for RegisterThenFailRead {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.drive.pr_initiator_port()
        }
        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            self.drive.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.drive.identity()
        }
        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> tape_rs::error::Result<ScsiResult> {
            self.drive.execute_no_data(cdb, timeout)
        }
        fn execute_read(
            &self,
            cdb: &[u8],
            data: &mut [u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            if cdb[0] == opcode::PERSISTENT_RESERVE_IN && self.registered.load(Ordering::Acquire) {
                self.failed.store(true, Ordering::Release);
                return Err(tape_rs::error::TapeError::ScsiHost(3));
            }
            self.drive.execute_read(cdb, data, timeout)
        }
        fn execute_write(
            &self,
            cdb: &[u8],
            data: &[u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            let result = self.drive.execute_write(cdb, data, timeout)?;
            if cdb[0] == opcode::PERSISTENT_RESERVE_OUT && cdb[1] & 0x1f == 0 {
                self.registered.store(true, Ordering::Release);
                if self.lose_ack {
                    self.failed.store(true, Ordering::Release);
                    return Err(tape_rs::error::TapeError::ScsiHost(3));
                }
            }
            Ok(result)
        }
    }

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("REG-{suffix}");
    let drive = format!("DRVR-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    topology.attach_changer(2, "/dev/sg10", &lib, 2, None);
    let interrupt_after_register = |node, path, lose_ack| {
        let lib = lib.clone();
        let failed = Arc::new(AtomicBool::new(false));
        let registered = Arc::new(AtomicBool::new(false));
        let failure_observed = failed.clone();
        topology.attach_custom(node, path, Some(drive.clone()), None, move || {
            if failed.load(Ordering::Acquire) {
                return Err(tape_rs::error::TapeError::NotReady(
                    "原节点路径已断开".into(),
                ));
            }
            Ok(Box::new(RegisterThenFailRead {
                drive: Box::new(lib.drive_as(0, node as u32)),
                registered: registered.clone(),
                failed: failed.clone(),
                lose_ack,
            }))
        });
        failure_observed
    };
    let failed = interrupt_after_register(1, "/dev/sg11", true);
    let cluster = ClusterHarness::start_zero_library(catalog, topology.clone()).await;
    let addr = cluster.nodes[1].addr;

    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume": true})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    wait_onboard_blocked(addr, &serial).await;
    assert!(failed.load(Ordering::Acquire));
    let old = reservation::read_status(&lib.drive_as(0, 1)).unwrap();
    assert_eq!(old.keys.len(), 1);
    assert_eq!(old.holder, None);
    let failed_again = interrupt_after_register(2, "/dev/sg12", false);
    tokio::time::timeout(Duration::from_secs(30), async {
        while !failed_again.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("第二个节点应成功注册并在随后的 PR IN 中失败");
    let interrupted = reservation::read_status(&lib.drive_as(0, 3)).unwrap();
    assert_eq!(interrupted.keys.len(), 2);
    assert!(interrupted.keys.contains(&old.keys[0]));
    assert_eq!(interrupted.holder, None);
    topology.attach_drive(3, "/dev/sg13", &lib, 0, 3, None);
    wait_onboard_phase_online(addr, &serial, true).await;
    let new = reservation::read_status(&lib.drive_as(0, 3)).unwrap();
    assert_eq!(new.keys, [new.holder.unwrap().0]);
    assert!(!interrupted.keys.contains(&new.keys[0]));
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn path_disappearing_after_preflight_blocks_then_recovers() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let serial = format!("MISSING-{suffix}");
    let drive = format!("DRVMISSING-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    let disconnected = Arc::new(AtomicBool::new(false));
    for id in 1..=3 {
        topology.attach_changer(id, "/dev/sg10", &lib, id as u32, None);
    }
    let drive_lib = lib.clone();
    let disconnected_path = disconnected.clone();
    topology.attach_custom(1, "/dev/sg11", Some(drive.clone()), None, move || {
        if disconnected_path.load(Ordering::Acquire) {
            Err(tape_rs::error::TapeError::NotReady(
                "模拟唯一设备路径断开".into(),
            ))
        } else {
            Ok(Box::new(drive_lib.drive_as(0, 1)))
        }
    });
    let trigger = Arc::new(AtomicBool::new(true));
    let lock_hook: LockDevicesHook = {
        let disconnected = disconnected.clone();
        let serial = serial.clone();
        Arc::new(move |library| {
            if library.changer_serial == serial && trigger.swap(false, Ordering::AcqRel) {
                disconnected.store(true, Ordering::Release);
            }
            Ok(Vec::new())
        })
    };
    let cluster = ClusterHarness::start_zero_library_with_lock(catalog, topology, lock_hook).await;
    let addr = cluster.follower_addr();

    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume": true})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let blocked = wait_onboard_blocked(addr, &serial).await;
    let expected = format!("device_not_visible({drive})");
    if !blocked["reason"].as_str().unwrap().contains(&expected) {
        assert!(
            blocked["reason"]
                .as_str()
                .unwrap()
                .starts_with("onboard_proof_timeout:"),
            "{blocked}"
        );
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (status, blocked) = http_request(
                    addr,
                    "GET",
                    &format!("/admin/libraries/{serial}/onboarding"),
                    &[],
                    None,
                )
                .await;
                assert_eq!(status, 200, "{blocked}");
                assert_eq!(blocked["phase"], "blocked", "{blocked}");
                if blocked["reason"].as_str().unwrap().contains(&expected) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("设备不可见的具体原因应有记录");
    }
    disconnected.store(false, Ordering::Release);
    wait_onboard_phase_online(addr, &serial, true).await;
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn only_visible_node_restarts_with_the_same_device_paths() {
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::transport::ScsiTransport;

    #[derive(Default)]
    enum DelayedRegister {
        #[default]
        Disarmed,
        Armed,
        Pending(Vec<u8>, Vec<u8>),
        Completed,
    }
    struct DriveWithDelayedRegister {
        drive: Box<dyn ScsiTransport + Send>,
        delay: Arc<Mutex<DelayedRegister>>,
    }
    impl ScsiTransport for DriveWithDelayedRegister {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.drive.pr_initiator_port()
        }
        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            self.drive.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.drive.identity()
        }

        fn execute_no_data(
            &self,
            cdb: &[u8],
            timeout_ms: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            self.drive.execute_no_data(cdb, timeout_ms)
        }

        fn execute_read(
            &self,
            cdb: &[u8],
            data: &mut [u8],
            timeout_ms: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            self.drive.execute_read(cdb, data, timeout_ms)
        }

        fn execute_write(
            &self,
            cdb: &[u8],
            data: &[u8],
            timeout_ms: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            if cdb[0] == tape_rs::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT && cdb[1] & 0x1f == 0 {
                let mut delay = self.delay.lock().unwrap();
                match &*delay {
                    DelayedRegister::Armed => {
                        *delay = DelayedRegister::Pending(cdb.to_vec(), data.to_vec());
                        return Err(tape_rs::error::TapeError::ScsiHost(3));
                    }
                    DelayedRegister::Pending(original, parameters) => {
                        self.drive.execute_write(original, parameters, timeout_ms)?;
                        *delay = DelayedRegister::Completed;
                    }
                    DelayedRegister::Disarmed | DelayedRegister::Completed => {}
                }
            }
            self.drive.execute_write(cdb, data, timeout_ms)
        }
    }

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let serial = format!("SOLO-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![format!("DRVS-{suffix}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg10", &lib, 1, None);
    let delayed = Arc::new(Mutex::new(DelayedRegister::default()));
    let drive_lib = lib.clone();
    let delay = delayed.clone();
    topology.attach_custom(
        1,
        "/dev/sg11",
        Some(lib.drive_serials()[0].clone()),
        None,
        move || {
            Ok(Box::new(DriveWithDelayedRegister {
                drive: Box::new(drive_lib.drive_as(0, 1)),
                delay: delay.clone(),
            }))
        },
    );
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;

    let addr = cluster.nodes[0].addr;
    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    wait_onboard_online(addr, &serial).await;
    let original_drive = reservation::read_status(&lib.drive_as(0, 1))
        .unwrap()
        .holder
        .unwrap()
        .0;
    let original_changer = reservation::read_status(&lib.changer_as(1))
        .unwrap()
        .holder
        .unwrap()
        .0;
    let root = cluster.shutdown_keep_data();
    // 延迟第一轮条件换键，直到下一轮选定了旧 PR 键并尝试发出自己的换键。
    *delayed.lock().unwrap() = DelayedRegister::Armed;

    let restarted = ClusterHarness::start_from_fdb_in_dir(
        root,
        catalog,
        topology,
        Arc::new(|_| Ok(Vec::new())),
        Some(suffix),
    )
    .await;
    let addr = restarted.nodes[0].addr;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, body) =
            http_request(addr, "GET", &format!("/readyz?library={serial}"), &[], None).await;
        let drive = reservation::read_status(&lib.drive_as(0, 1))
            .unwrap()
            .holder
            .unwrap()
            .0;
        let changer = reservation::read_status(&lib.changer_as(1))
            .unwrap()
            .holder
            .unwrap()
            .0;
        if status == 200 && drive != original_drive && changer != original_changer {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{status} {body}, drive={drive:x} changer={changer:x}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(matches!(
        *delayed.lock().unwrap(),
        DelayedRegister::Completed
    ));
    restarted.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn concurrent_admit_without_wwpn_reuses_first_commit_scope_idempotently() {
    use tape_rs::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome};

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());

    let op = Uuid::new_v4();
    let ns = Uuid::new_v4();
    let suffix = &op.simple().to_string()[..8];
    let lib_serial = format!("IDEMP-{suffix}");
    let drv_a = format!("DRVA-{suffix}");
    let drv_b = format!("DRVB-{suffix}");
    let wwpn_a = "0x5000e1117018600a";
    let wwpn_b = "0x5000e1117018600b";

    // Two concurrent identical PUTs omitting changer_target_port that auto-discovered
    // different FC ports (A vs B) due to partial node timeouts during discovery.
    let first = LibraryOnboardInput {
        changer_serial: lib_serial.clone(),
        namespace: ns,
        name: Some("concurrent-no-wwpn".into()),
        changer_target_port: Some(wwpn_a.into()),
        auto_resume: None,
        requested_changer_target_port: None,
        drive_serials: vec![drv_a.clone(), drv_b.clone()],
    };
    let second = LibraryOnboardInput {
        changer_serial: lib_serial.clone(),
        namespace: ns,
        name: Some("concurrent-no-wwpn".into()),
        changer_target_port: Some(wwpn_b.into()),
        auto_resume: None,
        requested_changer_target_port: None,
        drive_serials: vec![drv_a.clone()],
    };

    let first_out = catalog.admit_library_onboard(first).await.unwrap();
    let first_port = match &first_out {
        LibraryOnboardOutcome::Admitted { library, .. } => {
            assert_eq!(library.changer_target_port.as_deref(), Some(wwpn_a));
            library.changer_target_port.clone()
        }
        other => panic!("expected Admitted, got {other:?}"),
    };

    let second_out = catalog.admit_library_onboard(second).await.unwrap();
    match second_out {
        LibraryOnboardOutcome::Existing {
            library, record, ..
        } => {
            assert_eq!(
                library.changer_target_port, first_port,
                "idempotent replay must preserve first commit's auto-selected port"
            );
            assert_eq!(
                record.changer_target_port, first_port,
                "record must preserve first commit's port"
            );
            assert_eq!(
                library.drive_serials,
                vec![drv_a.clone(), drv_b.clone()],
                "idempotent replay must preserve first commit's drive list"
            );
        }
        other => panic!("expected idempotent Existing (not Conflict), got {other:?}"),
    }

    // Specifying an explicit requested_changer_target_port differs from canonical request -> Conflict!
    let conflicting = LibraryOnboardInput {
        changer_serial: lib_serial,
        namespace: ns,
        name: Some("concurrent-no-wwpn".into()),
        changer_target_port: Some(wwpn_b.into()),
        auto_resume: None,
        requested_changer_target_port: Some(wwpn_b.into()),
        drive_serials: vec![drv_a, drv_b],
    };
    assert!(matches!(
        catalog.admit_library_onboard(conflicting).await.unwrap(),
        LibraryOnboardOutcome::Conflict(_)
    ));
}
#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn concurrent_conflicting_options_win_while_preflight_is_running() {
    concurrent_preflight(false).await;
}
#[tokio::test]
#[ignore = "隔离 FDB"]
async fn concurrent_same_put_cannot_resume_new_pause() {
    concurrent_preflight(true).await;
}
async fn concurrent_preflight(same: bool) {
    struct HoldDiscovery {
        entered: tokio::sync::mpsc::UnboundedSender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl NodeDeviceDiscovery for HoldDiscovery {
        fn discover(&self, _: &DiscoveryFilter) -> tape_rs::error::Result<NodeDiscoveryReport> {
            self.entered.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(NodeDiscoveryReport {
                changers: vec![],
                drives: vec![],
                skipped_managed_serials: vec![],
                unresolved_devices: Vec::new(),
                warnings: vec![],
            })
        }
    }
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let serial = format!("CONFLICT-{}", Uuid::new_v4().simple());
    let (enter, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let (release, wait) = mpsc::channel();
    let discover = DiscoverConfig::new(
        1,
        HashMap::new(),
        Arc::new(HoldDiscovery {
            entered: enter,
            release: Mutex::new(wait),
        }),
        Arc::new(std::collections::BTreeSet::new),
    )
    .with_catalog(catalog.clone());
    let (node_tx, _node_rx) = mpsc::channel();
    let router = onboard_router(OnboardConfig::new(catalog.clone(), discover, node_tx));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let body = if same {
        json!({})
    } else {
        json!({"name": "losing-choice"})
    };
    let request_serial = serial.clone();
    let losing_request = tokio::spawn(async move {
        http_request(
            addr,
            "PUT",
            &format!("/admin/libraries/{request_serial}/onboarding"),
            &[],
            Some(&body),
        )
        .await
    });
    assert!(
        tokio::time::timeout(Duration::from_secs(5), entered.recv())
            .await
            .unwrap()
            .is_some()
    );
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![format!("DRV-{serial}")],
        })
        .await
        .unwrap();
    if same {
        catalog
            .mark_library_onboard_blocked_by_serial(&serial, "initial_inventory_failed")
            .await
            .unwrap();
    }
    release.send(()).unwrap();
    let (status, body) = losing_request.await.unwrap();
    if same {
        assert!(_node_rx.try_recv().is_err(), "{status} {body}");
        assert_eq!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap()
                .reason
                .as_deref(),
            Some("initial_inventory_failed")
        );
        server.abort();
        return;
    }
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "onboard_conflict");
    assert!(
        catalog
            .get_library_onboard_by_serial(&serial)
            .await
            .unwrap()
            .is_some()
    );
    server.abort();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn invalid_inventory_is_recaptured_after_barcode_is_corrected() {
    inventory_recovery(true).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn manual_pause_blocks_inventory_publication() {
    inventory_recovery(false).await;
}
async fn inventory_recovery(auto: bool) {
    use tape_rs::scsi::cdb::opcode;
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::transport::ScsiTransport;

    struct InventoryBarcode {
        changer: tape_rs::scsi::onboarding_test_fixture::SimTransport,
        invalid: Arc<AtomicBool>,
        registered: Arc<AtomicBool>,
    }
    impl ScsiTransport for InventoryBarcode {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.changer.pr_initiator_port()
        }
        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            self.changer.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.changer.identity()
        }
        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> tape_rs::error::Result<ScsiResult> {
            self.changer.execute_no_data(cdb, timeout)
        }
        fn execute_write(
            &self,
            cdb: &[u8],
            data: &[u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            let result = self.changer.execute_write(cdb, data, timeout)?;
            if cdb[0] == opcode::PERSISTENT_RESERVE_OUT && cdb[1] & 0x1f == 0 {
                self.registered.store(true, Ordering::Release);
            }
            Ok(result)
        }
        fn execute_read(
            &self,
            cdb: &[u8],
            data: &mut [u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            let result = self.changer.execute_read(cdb, data, timeout)?;
            if cdb[0] == opcode::READ_ELEMENT_STATUS
                && self.invalid.load(Ordering::Acquire)
                && self.registered.load(Ordering::Acquire)
                && let Some(at) = data[..result.transferred]
                    .windows(6)
                    .position(|v| v == b"GOOD01")
            {
                data[at..at + 6].copy_from_slice(b"BAD/01");
            }
            Ok(result)
        }
    }
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("INV-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![format!("DRV-{suffix}")], 2, 1);
    lib.enable_changer_pr();
    lib.insert_cartridge(
        tape_rs::scsi::onboarding_test_fixture::SimCartridge::blank("GOOD01", 1 << 20),
        0,
    )
    .unwrap();
    let invalid = Arc::new(AtomicBool::new(true));
    let registered = Arc::new(AtomicBool::new(false));
    let topology = SimTopology::new();
    topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
    let changer = lib.clone();
    let corrupt = invalid.clone();
    topology.attach_custom(1, "/dev/sg10", Some(serial.clone()), None, move || {
        Ok(Box::new(InventoryBarcode {
            changer: changer.changer_as(1),
            invalid: corrupt.clone(),
            registered: registered.clone(),
        }))
    });
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();

    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume": auto})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let blocked = wait_onboard_blocked(addr, &serial).await;
    assert!(
        blocked["reason"]
            .as_str()
            .unwrap()
            .contains("initial_inventory_failed"),
        "{blocked}"
    );
    let holder = reservation::read_status(&lib.changer_as(1))
        .unwrap()
        .holder
        .unwrap();
    invalid.store(false, Ordering::Release);
    if !auto {
        let (_, route) = catalog
            .get_active_managed_library(&serial)
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(
            catalog
                .active_library_inventory(&serial, route)
                .await
                .unwrap()
                .is_none()
        );
        let (st, _) = http_request(
            addr,
            "PUT",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            Some(&json!({})),
        )
        .await;
        assert_eq!(st, 202);
    }
    wait_onboard_phase_online(addr, &serial, true).await;
    assert_eq!(
        reservation::read_status(&lib.changer_as(1)).unwrap().holder,
        Some(holder)
    );
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn raft_leader_reconciles_intent_without_a_put_replay_or_follower_restart() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("RAFT-{suffix}");
    let drive = format!("DRIVE-{suffix}");
    let library = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    library.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &library, 10, &[None]);
    let mut cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let leader = cluster
        .nodes
        .iter()
        .find_map(|node| {
            let leader = node.gateway_status.lock().unwrap().leader;
            (leader != 0).then_some(leader)
        })
        .unwrap();
    cluster.stop_node(leader);

    // This is the durable state left by an HTTP process that exits immediately
    // after the FDB commit, without proposing RegisterLibrary.

    let namespace = Uuid::new_v4();
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace,
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![drive],
        })
        .await
        .unwrap();

    let surviving: Vec<_> = cluster
        .nodes
        .iter()
        .filter(|node| node.id != leader)
        .map(|node| node.addr)
        .collect();
    wait_onboard_phase_online(surviving[0], &serial, true).await;
    let path = format!("/libraries/{serial}/admin/library");
    let namespace = namespace.to_string();
    let headers = [("x-tapers-catalog-namespace", namespace.as_str())];
    for addr in surviving {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = http_request(addr, "GET", &path, &headers, None).await;
            assert_eq!(status, 200, "{body}");
            if body["library"]["local_attached"] == true {
                break;
            }
            assert!(Instant::now() < deadline, "{body}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboard_refreshes_leader_hint_after_forward_connection_failure() {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("REDIRECT-{suffix}");
    let drive = format!("DRIVE-{suffix}");
    let library = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    library.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &library, 10, &[None]);

    let dead_address = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = dead_address.local_addr().unwrap().to_string();
    drop(dead_address);
    let (tx, rx) = mpsc::channel::<NodeInput>();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sent = calls.clone();
    let mock = thread::spawn(move || {
        for input in rx.into_iter().take(7) {
            if let NodeInput::Admin { reply, .. } = input {
                let attempt = sent.fetch_add(1, Ordering::Relaxed);
                let _ = reply.send(if attempt == 0 {
                    tape_rs::daemon::net::AdminReply::NotLeader(2)
                } else if attempt < 6 {
                    tape_rs::daemon::net::AdminReply::NotLeader(0)
                } else {
                    tape_rs::daemon::net::AdminReply::Ok("ok".into())
                });
            }
        }
    });
    // Replays of an already admitted scope go directly through replication, so
    // peer discovery cannot mask the stale-leader retry being tested.
    let discover = DiscoverConfig::new(
        1,
        HashMap::from([(2, endpoint)]),
        Arc::new(topology.discovery_for(1)),
        Arc::new(std::collections::BTreeSet::new),
    );

    let namespace = Uuid::new_v4();
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace,
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![drive],
        })
        .await
        .unwrap();
    let router = onboard_router(OnboardConfig::new(catalog.clone(), discover, tx));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["phase"], "onboarding", "{body}");
    assert_eq!(calls.load(Ordering::Relaxed), 7);
    server.abort();
    let _ = server.await;
    mock.join().unwrap();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preserves_tapes_in_drives_and_storage_slots() {
    use tape_rs::scsi::onboarding_test_fixture::SimCartridge;
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    for loaded in [true, false] {
        let suffix = Uuid::new_v4().simple().to_string();
        let serial = format!("PRELOAD-{suffix}");
        let drive = format!("DRIVE-{suffix}");
        let library = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
        library.enable_changer_pr();
        library
            .insert_cartridge(SimCartridge::blank("CART01L8", 1 << 20), 0)
            .unwrap();
        if loaded {
            library.load_into_drive("CART01L8", 0).unwrap();
        }
        let topology = SimTopology::new();
        attach_sim_library(&topology, &library, 10, &[None]);
        let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;

        let (status, body) = http_request(
            cluster.follower_addr(),
            "PUT",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, 202, "{body}");
        wait_onboard_online(cluster.follower_addr(), &serial).await;
        let (_, route) = catalog
            .get_active_managed_library(&serial)
            .await
            .unwrap()
            .unwrap();
        let inventory = catalog
            .active_library_inventory(&serial, route)
            .await
            .unwrap()
            .unwrap();
        let expected_type = if loaded { 4 } else { 2 };
        assert!(
            inventory["volumes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|volume| {
                    volume["barcode"] == "CART01L8" && volume["element_type"] == expected_type
                }),
            "{inventory}"
        );
        assert_eq!(
            inventory["drives"][0]["barcode"].as_str(),
            loaded.then_some("CART01L8")
        );
        assert_eq!(
            library.loaded_barcode(0).as_deref(),
            loaded.then_some("CART01L8")
        );
        if loaded {
            let drive_transport = library.drive_as(0, 1);
            let original_holder = reservation::read_status(&drive_transport)
                .unwrap()
                .holder
                .unwrap();
            let root = cluster.shutdown_keep_data();
            let restarted = ClusterHarness::start_from_fdb_in_dir(
                root,
                catalog.clone(),
                topology.clone(),
                Arc::new(|_| Ok(Vec::new())),
                Some(&suffix),
            )
            .await;
            let drive_scope = format!("@drive/{serial}/{drive}");
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let holder = reservation::read_status(&drive_transport).unwrap().holder;
                let recovered = restarted.nodes.iter().any(|node| {
                    node.attached_statuses
                        .lock()
                        .unwrap()
                        .get(&drive_scope)
                        .is_some_and(|status| {
                            let status = status.lock().unwrap();
                            status.executor_ready
                                && status.executor.as_ref().is_some_and(|owner| {
                                    owner.fenced
                                        && holder
                                            == Some((
                                                reservation::ReservationKey::new(
                                                    owner.node as u8,
                                                    owner.round,
                                                )
                                                .0,
                                                reservation::PR_TYPE_EXCLUSIVE_ACCESS,
                                            ))
                                })
                        })
                });
                if recovered && holder != Some(original_holder) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "已装带驱动器恢复超时，当前 PR：{holder:?}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let (status, body) = http_request(
                restarted.follower_addr(),
                "GET",
                &format!("/readyz?library={serial}"),
                &[],
                None,
            )
            .await;
            assert_eq!(status, 503, "{body}");
            assert_eq!(body["error"], "带库当前没有可服务驱动器");
            assert_eq!(library.loaded_barcode(0).as_deref(), Some("CART01L8"));

            // Direct fixture placement has no drive SVALID source. The
            // slot selected at onboarding must survive a restart.
            let addr = restarted.follower_addr();
            let admin = format!("/libraries/{serial}/admin");
            let (status, context) =
                http_request(addr, "GET", &format!("{admin}/context"), &[], None).await;
            assert_eq!(status, 200, "{context}");
            let namespace = context["namespace"].as_str().unwrap();
            let headers = [("x-tapers-catalog-namespace", namespace)];
            let epoch = context["window"]["accepting"].as_u64().unwrap();
            submit_and_wait_rescan(addr, &admin, &headers, &json!({
                "version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":Uuid::new_v4(),
                "change":{"kind":"library-rescan"}
            })).await;
            let before = topology.command_log().len();
            let operation = Uuid::new_v4();
            let (status, queued) = http_request(
                addr,
                "POST",
                &format!("{admin}/tapes/CART01L8/move"),
                &headers,
                Some(&json!({
                    "version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":operation,
                    "change":{"kind":"media-move","barcode":"CART01L8","pool":null,"volume":null,
                        "revision":null,"destination":"homeslot"}
                })),
            )
            .await;
            assert_eq!(status, 202, "{queued}");
            let task_path = format!("{admin}/tasks/{epoch}/{operation}");
            wait_for_admin_task(addr, &task_path, &headers, Duration::from_secs(25)).await;
            let (_, task) = http_request(addr, "GET", &task_path, &headers, None).await;
            assert_eq!(task["result"]["to"], 1001, "{task}");
            let commands = topology.command_log();
            let moves: Vec<_> = commands[before..]
                .iter()
                .map(|(_, _, op)| *op)
                .filter(|op| {
                    matches!(
                        *op,
                        tape_rs::scsi::cdb::opcode::LOAD_UNLOAD
                            | tape_rs::scsi::cdb::opcode::MOVE_MEDIUM
                    )
                })
                .collect();
            assert_eq!(
                moves,
                [
                    tape_rs::scsi::cdb::opcode::LOAD_UNLOAD,
                    tape_rs::scsi::cdb::opcode::MOVE_MEDIUM
                ]
            );
            assert_eq!(library.loaded_barcode(0), None);
            restarted.shutdown();
        } else {
            cluster.shutdown();
        }
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_assigns_distinct_empty_slots() {
    use tape_rs::changer::commands::MediumChanger;
    use tape_rs::scsi::{cdb::opcode, onboarding_test_fixture::SimCartridge};

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("ONBOARD-HOME-{suffix}");
    let library = SimLibrary::with_serials(
        serial.clone(),
        vec![format!("DRIVE-A-{suffix}"), format!("DRIVE-B-{suffix}")],
        4,
        1,
    );
    library.enable_changer_pr();
    let barcodes = ["CART01L8", "CART02L8"];
    library
        .insert_cartridge(SimCartridge::blank(barcodes[0], 1 << 20), 0)
        .unwrap();
    let changer_path = library.changer();
    let mut changer = MediumChanger::new(&changer_path);
    let map = changer.load_address_map().unwrap().clone();
    changer
        .move_medium(map.storage_start, map.dt_start)
        .unwrap();
    library
        .insert_cartridge(SimCartridge::blank("STOREDL8", 1 << 20), 0)
        .unwrap();
    library
        .insert_cartridge(SimCartridge::blank(barcodes[1], 1 << 20), 1)
        .unwrap();
    library.load_into_drive(barcodes[1], 1).unwrap();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &library, 10, &[None]);
    let cluster = ClusterHarness::start_zero_library(catalog, topology.clone()).await;
    let addr = cluster.follower_addr();
    let (status, receipt) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{receipt}");
    wait_onboard_online(addr, &serial).await;
    assert!(
        topology
            .command_log()
            .iter()
            .all(|(_, _, op)| !matches!(*op, opcode::LOAD_UNLOAD | opcode::MOVE_MEDIUM))
    );
    for (drive, barcode) in barcodes.iter().enumerate() {
        assert_eq!(library.loaded_barcode(drive).as_deref(), Some(*barcode));
    }

    let admin = format!("/libraries/{serial}/admin");
    let namespace = receipt["namespace"].as_str().unwrap();
    let headers = [("x-tapers-catalog-namespace", namespace)];
    let (status, context) = http_request(addr, "GET", &format!("{admin}/context"), &[], None).await;
    assert_eq!(status, 200, "{context}");
    let epoch = context["window"]["accepting"].as_u64().unwrap();
    let handoff = format!("{admin}/library/handoffs/{}", Uuid::new_v4());
    let (status, preview) = http_request(
        addr,
        "GET",
        &format!("{admin}/library/release-preview"),
        &[],
        None,
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    let release = json!({"action":"release","preview":preview["basis"]});
    let (status, body) = http_request(addr, "PUT", &handoff, &headers, Some(&release)).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.to_string().contains("须先归槽，再交还带库"), "{body}");
    for slot in [1002, 1003] {
        let (status, body) = http_request(
            addr,
            "POST",
            &format!("{admin}/logical-libraries"),
            &headers,
            Some(
                &json!({"version":1,"id":Uuid::new_v4(),"name":format!("taken-{slot}"),
                "resources":{"drives":[],"storage_slots":[slot],"ie_slots":[]}}),
            ),
        )
        .await;
        assert_eq!(status, 409, "{body}");
    }

    let mut destinations = Vec::new();
    for barcode in barcodes {
        let operation = Uuid::new_v4();
        let (status, body) = http_request(addr, "POST", &format!("{admin}/tapes/{barcode}/move"), &headers,
            Some(&json!({"version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":operation,
              "change":{"kind":"media-move","barcode":barcode,"pool":null,"volume":null,"revision":null,"destination":"homeslot"}}))).await;
        assert_eq!(status, 202, "{body}");
        let path = format!("{admin}/tasks/{epoch}/{operation}");
        wait_for_admin_task(addr, &path, &headers, Duration::from_secs(25)).await;
        let (_, task) = http_request(addr, "GET", &path, &headers, None).await;
        destinations.push(task["result"]["to"].as_u64().unwrap());
    }
    destinations.sort_unstable();
    assert_eq!(destinations, [1002, 1003]);
    assert_eq!(library.loaded_barcode(0), None);
    assert_eq!(library.loaded_barcode(1), None);
    let (status, body) = http_request(
        addr,
        "POST",
        &format!("{admin}/logical-libraries"),
        &headers,
        Some(
            &json!({"version":1,"id":Uuid::new_v4(),"name":"returned-tapes",
            "resources":{"drives":[],"storage_slots":destinations,"ie_slots":[]}}),
        ),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let (status, body) = http_request(addr, "PUT", &handoff, &headers, Some(&release)).await;
    assert!(matches!(status, 200 | 202), "{body}");
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_stays_loaded_without_a_safe_slot() {
    use tape_rs::changer::commands::MediumChanger;
    use tape_rs::scsi::{cdb::opcode, onboarding_test_fixture::SimCartridge};

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("ONBOARD-NO-HOME-{suffix}");
    let library = SimLibrary::with_serials(serial.clone(), vec![format!("DRIVE-{suffix}")], 1, 1);
    library.enable_changer_pr();
    library
        .insert_cartridge(SimCartridge::blank("CART01L8", 1 << 20), 0)
        .unwrap();
    let changer_path = library.changer();
    let mut changer = MediumChanger::new(&changer_path);
    let map = changer.load_address_map().unwrap().clone();
    changer
        .move_medium(map.storage_start, map.dt_start)
        .unwrap();
    library
        .insert_cartridge(SimCartridge::blank("STOREDL8", 1 << 20), 0)
        .unwrap();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &library, 10, &[None]);
    let cluster = ClusterHarness::start_zero_library(catalog, topology.clone()).await;
    let addr = cluster.follower_addr();
    let (status, receipt) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{receipt}");
    wait_onboard_online(addr, &serial).await;

    let admin = format!("/libraries/{serial}/admin");
    let namespace = receipt["namespace"].as_str().unwrap();
    let headers = [("x-tapers-catalog-namespace", namespace)];
    let (status, context) = http_request(addr, "GET", &format!("{admin}/context"), &[], None).await;
    assert_eq!(status, 200, "{context}");
    let epoch = context["window"]["accepting"].as_u64().unwrap();
    let operation = Uuid::new_v4();
    let (status, body) = http_request(addr, "POST", &format!("{admin}/tapes/CART01L8/move"), &headers,
        Some(&json!({"version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":operation,
          "change":{"kind":"media-move","barcode":"CART01L8","pool":null,"volume":null,"revision":null,"destination":"homeslot"}}))).await;
    assert_eq!(status, 202, "{body}");
    let path = format!("{admin}/tasks/{epoch}/{operation}");
    let task = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let (status, task) = http_request(addr, "GET", &path, &headers, None).await;
            assert_eq!(status, 200, "{task}");
            match task["status"].as_str() {
                Some("queued") => tokio::time::sleep(Duration::from_millis(50)).await,
                Some("failed") => break task,
                _ => panic!("缺少安全空槽的归槽意图进入机械执行：{task}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(task["result"]["effects"], "not_started");
    assert!(
        task["result"]["error"]
            .as_str()
            .unwrap()
            .contains("纳管时没有匹配到安全空槽"),
        "{task}"
    );
    assert!(
        topology
            .command_log()
            .iter()
            .all(|(_, _, op)| !matches!(*op, opcode::LOAD_UNLOAD | opcode::MOVE_MEDIUM))
    );
    assert_eq!(library.loaded_barcode(0).as_deref(), Some("CART01L8"));
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_can_return_to_home_and_be_assigned_and_validated() {
    exercise_preloaded_home_return(PreloadedHome::Free).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_unknown_unload_survives_restart_without_reissue() {
    exercise_preloaded_home_return(PreloadedHome::UnknownUnload).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_rechecks_home_before_unload() {
    exercise_preloaded_home_return(PreloadedHome::OccupiedAfterPrepare).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_rejects_expired_home_sample_after_pr() {
    exercise_preloaded_home_return(PreloadedHome::OccupiedWhileCheckingPr).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_preloaded_tape_spends_only_remaining_home_sample_time() {
    exercise_preloaded_home_return(PreloadedHome::OccupiedBeforeDispatch).await;
}

#[derive(Clone, Copy)]
enum PreloadedHome {
    Free,
    UnknownUnload,
    OccupiedAfterPrepare,
    OccupiedWhileCheckingPr,
    OccupiedBeforeDispatch,
}

async fn exercise_preloaded_home_return(scenario: PreloadedHome) {
    use tape_rs::changer::commands::MediumChanger;
    use tape_rs::error::Result;
    use tape_rs::scsi::{
        cdb::opcode,
        device::ScsiResult,
        onboarding_test_fixture::{Fault, FaultAction, SimCartridge, SimTransport},
        transport::ScsiTransport,
    };

    struct SlowUnloadPreflight {
        transport: SimTransport,
        library: SimLibrary,
        delay: Arc<AtomicBool>,
        inventory_sampled: AtomicBool,
        drive_delay: Arc<AtomicBool>,
        task_in_stage: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
        expire_at_dispatch: bool,
    }

    impl SlowUnloadPreflight {
        fn occupy_home(&self) {
            self.library
                .insert_cartridge(SimCartridge::blank("OTHER1L8", 1 << 30), 0)
                .unwrap();
        }
    }

    impl ScsiTransport for SlowUnloadPreflight {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.transport.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            self.transport.pr_target_port()
        }

        fn identity(&self) -> &str {
            self.transport.identity()
        }

        fn medium_change_token(&self) -> Option<[u8; 32]> {
            self.transport.medium_change_token()
        }

        fn session_epoch(&self) -> Option<u64> {
            self.transport.session_epoch()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.transport.execute_no_data(cdb, timeout)
        }

        fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.transport.execute_write(cdb, buf, timeout)
        }

        fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            let reply = self.transport.execute_read(cdb, buf, timeout)?;
            if cdb[0] == opcode::READ_ELEMENT_STATUS {
                let nominated = self
                    .task_in_stage
                    .as_ref()
                    .is_none_or(|check| check("prepared"));
                self.inventory_sampled.store(
                    nominated && self.delay.load(Ordering::Acquire),
                    Ordering::Release,
                );
            }
            if cdb[0] == opcode::PERSISTENT_RESERVE_IN {
                if self.inventory_sampled.swap(false, Ordering::AcqRel)
                    && self.delay.load(Ordering::Acquire)
                {
                    if self.expire_at_dispatch {
                        // The two PR delays individually fit the one-second
                        // window and exhaust it when charged to one sample.
                        thread::sleep(Duration::from_millis(350));
                        self.drive_delay.store(true, Ordering::Release);
                    } else if self.delay.swap(false, Ordering::AcqRel) {
                        thread::sleep(Duration::from_millis(1300));
                        self.occupy_home();
                    }
                }
                // Periodic drive health checks also read PR. Delay only the
                // drive's check after its original unload intent has committed.
                if self.drive_delay.load(Ordering::Acquire)
                    && self
                        .task_in_stage
                        .as_ref()
                        .is_some_and(|check| check("unloading"))
                    && self.drive_delay.swap(false, Ordering::AcqRel)
                {
                    self.delay.store(false, Ordering::Release);
                    thread::sleep(Duration::from_millis(780));
                    self.occupy_home();
                }
            }
            Ok(reply)
        }
    }

    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("PRELOAD-RETURN-{suffix}");
    let drive = format!("DRIVE-{suffix}");
    let barcode = "CART01L8";
    let library = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    library
        .insert_cartridge(SimCartridge::blank(barcode, 1 << 30), 0)
        .unwrap();
    let transport = library.changer();
    let mut changer = MediumChanger::new(&transport);
    let map = changer.load_address_map().unwrap().clone();
    changer
        .move_medium(map.storage_start, map.dt_start)
        .unwrap();
    library.enable_changer_pr();
    let topology = SimTopology::new();
    let expire_at_dispatch = matches!(scenario, PreloadedHome::OccupiedBeforeDispatch);
    let delay_pr = expire_at_dispatch || matches!(scenario, PreloadedHome::OccupiedWhileCheckingPr);
    let delay = Arc::new(AtomicBool::new(false));
    let drive_delay = Arc::new(AtomicBool::new(false));
    let task_identity = Arc::new(OnceLock::new());
    let task_in_stage: Arc<dyn Fn(&str) -> bool + Send + Sync> = {
        let catalog = catalog.clone();
        let serial = serial.clone();
        let task_identity = task_identity.clone();
        Arc::new(move |phase| {
            let Some(&(route, epoch, operation)) = task_identity.get() else {
                return false;
            };
            let task = futures_executor::block_on(
                catalog.management_task(&serial, route, epoch, operation),
            )
            .unwrap();
            task.is_some_and(|task| {
                let execution = &task["execution"];
                execution["phase"] == phase
                    && if phase == "prepared" {
                        execution["unload_check"]["command"].is_string()
                    } else {
                        execution["unload"]["settled"] == false
                    }
            })
        })
    };
    for node in 1..=3 {
        let wrap = {
            let library = library.clone();
            let delay = delay.clone();
            let drive_delay = drive_delay.clone();
            move |transport, task_in_stage| -> Box<dyn ScsiTransport + Send> {
                Box::new(SlowUnloadPreflight {
                    transport,
                    library: library.clone(),
                    delay: delay.clone(),
                    inventory_sampled: AtomicBool::new(false),
                    drive_delay: drive_delay.clone(),
                    task_in_stage,
                    expire_at_dispatch,
                })
            }
        };
        if delay_pr {
            let library = library.clone();
            let wrap = wrap.clone();
            let task_in_stage = expire_at_dispatch.then(|| task_in_stage.clone());
            topology.attach_custom(node, "/dev/sg10", Some(serial.clone()), None, move || {
                Ok(wrap(library.changer_as(node as u32), task_in_stage.clone()))
            });
        } else {
            topology.attach_changer(node, "/dev/sg10", &library, node as u32, None);
        }
        let fixture = library.clone();
        let task_in_stage = task_in_stage.clone();
        topology.attach_custom(node, "/dev/sg11", Some(drive.clone()), None, move || {
            let transport = fixture.drive_as(0, node as u32);
            if expire_at_dispatch {
                return Ok(wrap(transport, Some(task_in_stage.clone())));
            }
            if matches!(scenario, PreloadedHome::UnknownUnload) {
                transport.inject(Fault {
                    opcode: opcode::LOAD_UNLOAD,
                    action: FaultAction::HostError(3),
                    after: 0,
                    remaining: 0,
                });
            }
            Ok(Box::new(transport))
        });
    }
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();
    let (status, admitted) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{admitted}");
    wait_onboard_online(addr, &serial).await;
    let admin = format!("/libraries/{serial}/admin");
    let namespace = admitted["namespace"].as_str().unwrap();
    let headers = [("x-tapers-catalog-namespace", namespace)];
    let (status, context) = http_request(addr, "GET", &format!("{admin}/context"), &[], None).await;
    assert_eq!(status, 200, "{context}");
    let epoch = context["window"]["accepting"].as_u64().unwrap();
    let assert_task = |operation: Uuid| format!("{admin}/tasks/{epoch}/{operation}");

    let (status, body) =
        http_request(addr, "GET", &format!("/readyz?library={serial}"), &[], None).await;
    assert_eq!(status, 503, "{body}");
    assert_eq!(library.loaded_barcode(0).as_deref(), Some(barcode));
    let before = topology.command_log().len();
    let move_opcodes = || {
        topology.command_log()[before..]
            .iter()
            .map(|(_, _, op)| *op)
            .filter(|op| matches!(*op, opcode::LOAD_UNLOAD | opcode::MOVE_MEDIUM))
            .collect::<Vec<_>>()
    };
    let operation = Uuid::new_v4();
    if expire_at_dispatch {
        let route = catalog
            .active_library_route(&serial)
            .await
            .unwrap()
            .unwrap();
        task_identity.set((route, epoch, operation)).unwrap();
        delay.store(true, Ordering::Release);
    }
    let (status, queued) = http_request(
        addr,
        "POST",
        &format!("{admin}/tapes/{barcode}/move"),
        &headers,
        Some(&json!({
            "version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":operation,
            "change":{"kind":"media-move","barcode":barcode,"pool":null,"volume":null,
                "revision":null,"destination":"homeslot"}
        })),
    )
    .await;
    assert_eq!(status, 202, "{queued}");
    let task_path = assert_task(operation);
    if delay_pr || matches!(scenario, PreloadedHome::OccupiedAfterPrepare) {
        let nominated = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let (status, task) = http_request(addr, "GET", &task_path, &headers, None).await;
                assert_eq!(status, 200, "{task}");
                if task["execution"]["phase"] == "prepared"
                    && (!delay_pr || task["execution"]["unload_check"]["command"].is_string())
                {
                    break task["execution"]["unload_check"]["command"].clone();
                }
                assert!(
                    matches!(task["status"].as_str(), Some("queued" | "running")),
                    "{task}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        if delay_pr {
            if !expire_at_dispatch {
                delay.store(true, Ordering::Release);
            }
        } else {
            library
                .insert_cartridge(SimCartridge::blank("OTHER1L8", 1 << 30), 0)
                .unwrap();
        }
        let mut saw_unloading = false;
        let mut last_task = Value::Null;
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let (status, task) = http_request(addr, "GET", &task_path, &headers, None).await;
                assert_eq!(status, 200, "{task}");
                last_task = task.clone();
                if expire_at_dispatch && task["execution"]["phase"] == "unloading" {
                    saw_unloading = true;
                    assert_eq!(task["execution"]["unload"]["command"], nominated);
                    assert_eq!(task["execution"]["unload"]["settled"], false, "{task}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    continue;
                }
                assert_eq!(task["execution"]["phase"], "prepared", "{task}");
                if task["execution"]["error"] == "source_or_home_unavailable" {
                    if delay_pr {
                        assert_eq!(task["execution"]["unload_check"]["command"], nominated);
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("归槽期限测试未到预期阶段，原任务 {last_task}"));
        assert!(!expire_at_dispatch || saw_unloading, "未观察到原卸带意图");
        assert_eq!(library.loaded_barcode(0).as_deref(), Some(barcode));
        cluster.shutdown();
        assert!(move_opcodes().is_empty());
        return;
    }
    if matches!(scenario, PreloadedHome::UnknownUnload) {
        let mut last_task = Value::Null;
        let original_unload = tokio::time::timeout(Duration::from_secs(35), async {
            loop {
                let (status, task) = http_request(addr, "GET", &task_path, &headers, None).await;
                assert_eq!(status, 200, "{task}");
                last_task = task;
                assert!(
                    matches!(last_task["status"].as_str(), Some("queued" | "running")),
                    "{last_task}"
                );
                let execution = &last_task["execution"];
                if execution["phase"] == "unloading" && execution["error"].is_string() {
                    break execution["unload"].clone();
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "没有取得原卸带诊断，任务 {last_task}，已发送命令 {:?}",
                move_opcodes()
            )
        });
        let (status, preview) = http_request(
            addr,
            "GET",
            &format!("{admin}/library/release-preview"),
            &headers,
            None,
        )
        .await;
        assert_eq!(status, 200, "{preview}");
        let release = Uuid::new_v4();
        let (status, busy) = http_request(
            addr,
            "PUT",
            &format!("{admin}/library/handoffs/{release}"),
            &headers,
            Some(&json!({"action":"release","preview":preview["basis"]})),
        )
        .await;
        assert_eq!(status, 409, "{busy}");
        assert_eq!(busy["error"], "busy", "{busy}");
        assert!(
            busy["operations"]
                .as_array()
                .is_some_and(|operations| operations.contains(&json!(operation))),
            "{busy}"
        );
        let root = cluster.shutdown_keep_data();
        let restarted = ClusterHarness::start_from_fdb_in_dir(
            root,
            catalog,
            topology.clone(),
            Arc::new(|_| Ok(Vec::new())),
            Some(&suffix),
        )
        .await;
        let addr = restarted.follower_addr();
        let mut last_task = Value::Null;
        tokio::time::timeout(Duration::from_secs(35), async {
            loop {
                let (status, task) = http_request(addr, "GET", &task_path, &headers, None).await;
                last_task = task;
                if status == 200 {
                    assert_eq!(last_task["status"], "running", "{last_task}");
                    let unload = &last_task["execution"]["unload"];
                    assert_eq!(unload["command"], original_unload["command"]);
                    assert_eq!(unload["settled"], false);
                    if unload["claim"] != original_unload["claim"] {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "新驱动器执行轮次尚未接续原卸带，任务 {last_task}，已发送命令 {:?}",
                move_opcodes()
            )
        });
        let (status, ready) =
            http_request(addr, "GET", &format!("/readyz?library={serial}"), &[], None).await;
        assert_eq!(status, 503, "{ready}");
        assert_eq!(library.loaded_barcode(0).as_deref(), Some(barcode));
        restarted.shutdown();
        assert_eq!(move_opcodes(), [opcode::LOAD_UNLOAD]);
        return;
    }
    wait_for_admin_task(addr, &task_path, &headers, Duration::from_secs(20)).await;
    let (_, moved) = http_request(addr, "GET", &task_path, &headers, None).await;
    assert_eq!(moved["result"]["from"], map.dt_start);
    assert_eq!(moved["result"]["to"], map.storage_start);
    assert_eq!(library.loaded_barcode(0), None);
    assert_eq!(move_opcodes(), [opcode::LOAD_UNLOAD, opcode::MOVE_MEDIUM]);

    let logical = Uuid::new_v4();
    let logical_path = format!("{admin}/logical-libraries");
    let (status, scopes) = http_request(addr, "GET", &logical_path, &headers, None).await;
    assert_eq!(status, 200, "{scopes}");
    let (status, created) = http_request(
        addr,
        "POST",
        &logical_path,
        &headers,
        Some(&json!({
            "version":1,"id":logical,"name":"preloaded","resources":scopes["unallocated_resources"]
        })),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    // The CLI resolves this logical UUID to its physical library.
    let request_path = cluster.root.join("logical-homeslot-request.json");
    let logical_selector = logical.to_string();
    let output = tokio::task::spawn_blocking({
        let request_path = request_path.clone();
        let logical_selector = logical_selector.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args(["-e", &addr.to_string(), "-l", &logical_selector])
                .args(["tape", "move", barcode, "-L", "homeslot", "--request"])
                .arg(request_path)
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let saved_move: Value =
        serde_json::from_reader(std::fs::File::open(&request_path).unwrap()).unwrap();
    assert_eq!(saved_move["library"], serial);
    assert_eq!(
        saved_move["request"]["change"]["logical_library"],
        logical_selector
    );
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args(["-e", &addr.to_string(), "-l", &logical_selector])
            .args(["tape", "move", "--request"])
            .arg(request_path)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let pool = Uuid::new_v4();
    let logical_header = logical.to_string();
    let scoped = [
        headers[0],
        ("x-tapers-logical-library", logical_header.as_str()),
    ];
    let (status, created) = http_request(addr, "POST", &format!("{admin}/pools"), &scoped, Some(&json!({
        "version":1,"id":pool,"name":"preloaded-pool","file_limit":1000,"created_at_millis":1_700_000_000_000u64,
        "policy":{"media_restriction":"none","mount_limit":0,"low_space_warning_enabled":false,
            "low_space_warning_threshold":0,"no_space_warning_enabled":false}
    }))).await;
    assert_eq!(status, 201, "{created}");

    let volume = Uuid::new_v4();
    let operation = Uuid::new_v4();
    let (status, queued) = http_request(
        addr,
        "POST",
        &format!("{admin}/tapes/{barcode}/assign"),
        &scoped,
        Some(&json!({
            "version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":operation,
            "change":{"kind":"media-assign","barcode":barcode,"logical_library":logical,"pool":pool,
                "volume":volume,"confirm_format":true,"force_format":false}
        })),
    )
    .await;
    assert_eq!(status, 202, "{queued}");
    wait_for_admin_task(
        addr,
        &assert_task(operation),
        &headers,
        Duration::from_secs(40),
    )
    .await;

    let (status, entry) = http_request(
        addr,
        "GET",
        &format!("{admin}/tapes/{barcode}"),
        &headers,
        None,
    )
    .await;
    assert_eq!(status, 200, "{entry}");
    let assignment = &entry["tape"]["assignment"];
    assert_eq!(assignment["volume"], volume.to_string());
    let operation = Uuid::new_v4();
    let (status, queued) = http_request(addr, "POST", &format!("{admin}/pools/{pool}/tapes/{barcode}/validate"), &scoped, Some(&json!({
        "version":1,"library":serial,"namespace":namespace,"epoch":epoch,"operation":operation,
        "change":{"kind":"media-validate","barcode":barcode,"logical_library":logical,"pool":pool,
            "volume":volume,"revision":assignment["revision"]}
    }))).await;
    assert_eq!(status, 202, "{queued}");
    wait_for_admin_task(
        addr,
        &assert_task(operation),
        &headers,
        Duration::from_secs(20),
    )
    .await;
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn onboarding_rejects_blank_changer_inquiry_identity_before_fdb_admission() {
    use tape_rs::scsi::{
        cdb::opcode, device::ScsiResult, onboarding_test_fixture::SimTransport,
        transport::ScsiTransport,
    };

    struct BlankDescriptor {
        inner: SimTransport,
        field: std::ops::Range<usize>,
    }
    impl ScsiTransport for BlankDescriptor {
        fn identity(&self) -> &str {
            self.inner.identity()
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> tape_rs::error::Result<ScsiResult> {
            panic!("描述符无效时不得执行设备命令");
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> tape_rs::error::Result<ScsiResult> {
            panic!("描述符无效时不得写入设备");
        }
        fn execute_read(
            &self,
            cdb: &[u8],
            out: &mut [u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            assert_eq!(cdb[0], opcode::INQUIRY);
            let result = self.inner.execute_read(cdb, out, timeout)?;
            if cdb[1] & 1 == 0 {
                out[self.field.clone()].fill(b' ');
            }
            Ok(result)
        }
    }

    boot_fdb();
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    for field in [8..16, 16..32] {
        let serial = format!("BLANK-{}", Uuid::new_v4().simple());
        let drive = format!("DRV-{serial}");
        let library = SimLibrary::with_serials(serial.clone(), vec![drive], 1, 1);
        library.enable_changer_pr();
        let topology = SimTopology::new();
        topology.attach_drive(1, "/dev/sg12", &library, 0, 1, None);
        topology.attach_custom(1, "/dev/sg11", Some(serial.clone()), None, {
            let library = library.clone();
            move || {
                Ok(Box::new(BlankDescriptor {
                    inner: library.changer_as(1),
                    field: field.clone(),
                }))
            }
        });
        let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;

        let (status, body) = http_request(
            cluster.follower_addr(),
            "PUT",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, 412, "{body}");
        assert!(body.to_string().contains("厂商及型号"), "{body}");
        assert!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            catalog
                .get_managed_library(&serial)
                .await
                .unwrap()
                .is_none()
        );
        cluster.shutdown();
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn preflight_rejects_wrong_dvcid_suffix_and_unpersistable_inventory() {
    use tape_rs::scsi::{cdb::opcode, onboarding_test_fixture::SimCartridge};

    boot_fdb();
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    for (kind, drive, slots, filled, reason) in [
        ("SERIAL", "RACK 001", 2, 0, "未返回有效 DVCID"),
        ("RESOURCES", "LIBDRIVE", 4096, 0, "库存资源总数"),
        ("SIZE", "LIBDRIVE", 1000, 1000, "超过单条FDB记录上限"),
    ] {
        let serial = format!("{kind}-{}", Uuid::new_v4().simple());
        let lib = SimLibrary::with_serials(serial.clone(), vec![drive.into()], slots, 0);
        lib.enable_changer_pr();
        for slot in 0..filled {
            lib.insert_cartridge(SimCartridge::blank(&format!("T{slot:05}L8"), 1 << 20), slot)
                .unwrap();
        }
        let topology = SimTopology::new();
        topology.attach_changer(1, "/dev/sg10", &lib, 1, None);
        topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
        if kind == "SERIAL" {
            let unrelated = SimLibrary::with_serials("OTHER-CH", vec!["001".into()], 2, 0);
            topology.attach_drive(1, "/dev/sg12", &unrelated, 0, 1, None);
        }
        let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;

        let (status, response) = http_request(
            cluster.follower_addr(),
            "PUT",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            Some(&json!({})),
        )
        .await;
        assert_eq!(status, 412, "{kind}: {response}");
        assert!(response.to_string().contains(reason), "{kind}: {response}");
        assert!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            catalog
                .get_managed_library(&serial)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            topology
                .command_log()
                .iter()
                .all(|(_, _, command)| *command != opcode::PERSISTENT_RESERVE_OUT),
            "{kind}: 拒绝纳管时不得对任何设备发出 PR OUT",
        );
        cluster.shutdown();
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn stale_serial_hint_blocks_unique_binding_until_another_node_can_bind() {
    use tape_rs::daemon::discovery::DynamicDeviceSpec;
    use tape_rs::scsi::{
        cdb::opcode, device::ScsiResult, onboarding_test_fixture::SimTransport,
        transport::ScsiTransport,
    };

    struct ShortVpd(SimTransport);
    impl ScsiTransport for ShortVpd {
        fn identity(&self) -> &str {
            self.0.identity()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> tape_rs::error::Result<ScsiResult> {
            self.0.execute_no_data(cdb, timeout)
        }

        fn execute_read(
            &self,
            cdb: &[u8],
            out: &mut [u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            let mut reply = self.0.execute_read(cdb, out, timeout)?;
            if cdb[0] == opcode::INQUIRY && cdb[1] & 1 != 0 && cdb[2] == 0x80 {
                reply.transferred = 2;
            }
            Ok(reply)
        }

        fn execute_write(
            &self,
            cdb: &[u8],
            data: &[u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            self.0.execute_write(cdb, data, timeout)
        }
    }

    boot_fdb();
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("UNRESOLVED-{suffix}");
    let drive = format!("DRV-{suffix}");
    let devices = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 4, 1);
    devices.enable_changer_pr();
    let topology = SimTopology::new();
    let port = "0x500507630f001111";
    topology.attach_changer(1, "/dev/sg10", &devices, 1, Some(port));
    topology.attach_drive(1, "/dev/sg11", &devices, 0, 1, None);
    // Fresh process: Linux identifies the second path as X, but its live VPD
    // cannot exclude D and must not let discovery promise unique binding.
    topology.attach_custom_with_sysfs_serial(1, "/dev/sg12", format!("STALE-{suffix}"), None, {
        let devices = devices.clone();
        move || Ok(Box::new(ShortVpd(devices.drive_as(0, 1))))
    });
    let scope = DynamicDeviceSpec::drive(&drive);
    assert!(
        topology
            .provider_factory_for(1)
            .open_scoped(&scope)
            .is_err()
    );
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();
    let (status, response) =
        http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(status, 200, "{response}");
    let candidate = response["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["changer_serial"] == serial)
        .unwrap();
    assert_eq!(candidate["eligible"], false, "{candidate}");
    assert!(
        candidate["blocking_reasons"]
            .to_string()
            .contains("drive_identity_unresolved")
    );

    let path = format!("/admin/libraries/{serial}/onboarding");
    let body = json!({
        "changer_target_port": port, "auto_resume": true});
    let (status, response) = http_request(addr, "PUT", &path, &[], Some(&body)).await;
    assert_eq!(status, 412, "{response}");
    assert!(
        response.to_string().contains("drive_identity_unresolved"),
        "{response}"
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(&serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .get_managed_library(&serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        topology
            .command_log()
            .iter()
            .all(|(_, _, op)| *op != opcode::PERSISTENT_RESERVE_OUT)
    );

    topology.attach_drive(2, "/dev/sg11", &devices, 0, 2, None);
    assert!(topology.provider_factory_for(2).open_scoped(&scope).is_ok());
    let (status, response) = http_request(addr, "PUT", &path, &[], Some(&body)).await;
    assert_eq!(status, 202, "{response}");
    wait_onboard_phase_online(addr, &serial, true).await;
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn fc_onboard_switch_preserves_requested_port_and_reconciles_lost_register_reply() {
    use std::sync::atomic::AtomicU64;
    use tape_rs::client::fdb::{FdbClient, LibraryOnboardOptions};
    use tape_rs::scsi::cdb::opcode;
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::transport::ScsiTransport;

    struct DisconnectAfterRegister {
        inner: Box<dyn ScsiTransport + Send>,
        disconnected: Arc<AtomicBool>,
        lose_preempt_ack: Option<Arc<AtomicBool>>,
    }

    impl ScsiTransport for DisconnectAfterRegister {
        fn identity(&self) -> &str {
            self.inner.identity()
        }

        fn pr_initiator_port(&self) -> Option<u64> {
            self.inner.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            self.inner.pr_target_port()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> tape_rs::error::Result<ScsiResult> {
            self.inner.execute_no_data(cdb, timeout)
        }

        fn execute_read(
            &self,
            cdb: &[u8],
            data: &mut [u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            if self.disconnected.load(Ordering::Acquire)
                && !matches!(cdb[0], opcode::INQUIRY | opcode::PERSISTENT_RESERVE_IN)
            {
                return Err(tape_rs::error::TapeError::ScsiHost(3));
            }
            self.inner.execute_read(cdb, data, timeout)
        }

        fn execute_write(
            &self,
            cdb: &[u8],
            data: &[u8],
            timeout: u32,
        ) -> tape_rs::error::Result<ScsiResult> {
            assert!(
                !self.disconnected.load(Ordering::Acquire),
                "旧控制路径继续发令"
            );
            let result = self.inner.execute_write(cdb, data, timeout)?;
            if cdb[0] == opcode::PERSISTENT_RESERVE_OUT {
                let action = cdb[1] & 0x1f;
                if let Some(lose_ack) = &self.lose_preempt_ack {
                    if action == 5 && lose_ack.swap(false, Ordering::AcqRel) {
                        return Err(tape_rs::error::TapeError::ScsiHost(3));
                    }
                } else if action == 0 {
                    self.disconnected.store(true, Ordering::Release);
                    return Err(tape_rs::error::TapeError::ScsiHost(3));
                }
            }
            Ok(result)
        }
    }

    boot_fdb();
    let file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("SWITCH-{suffix}");
    let drive = format!("DRVS-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    lib.enable_changer_pr();
    let other_domain = SimLibrary::with_serials(serial.clone(), vec![drive], 2, 1);
    other_domain.enable_changer_pr();
    let disconnected = Arc::new(AtomicBool::new(false));
    let alternate_node = Arc::new(AtomicU64::new(0));
    let same_pr_domain = Arc::new(AtomicBool::new(false));
    let original_readable = Arc::new(AtomicBool::new(false));
    let lose_preempt_ack = Arc::new(AtomicBool::new(true));
    let topology = SimTopology::new();
    let original = "0x5000a00000000001";
    let alternate = "0x5000a00000000002";
    for node in 1..=3 {
        lib.set_changer_pr_nexus(node as u32 + 100, 0x5000_0000_0000_0000 | node, 2);
        other_domain.set_changer_pr_nexus(node as u32 + 100, 0x5000_0000_0000_0000 | node, 2);
        let fixture = lib.clone();
        let disconnected = disconnected.clone();
        let original_readable = original_readable.clone();
        topology.attach_custom(
            node,
            "/dev/sg10",
            Some(serial.clone()),
            Some(original),
            move || {
                if disconnected.load(Ordering::Acquire)
                    && !original_readable.load(Ordering::Acquire)
                {
                    return Err(tape_rs::error::TapeError::ScsiHost(3));
                }
                Ok(Box::new(DisconnectAfterRegister {
                    inner: Box::new(fixture.changer_as(node as u32)),
                    disconnected: disconnected.clone(),
                    lose_preempt_ack: None,
                }))
            },
        );
        topology.attach_drive(node, "/dev/sg11", &lib, 0, node as u32, None);
        let fixture = lib.clone();
        let alternate_node = alternate_node.clone();
        let same_pr_domain = same_pr_domain.clone();
        let other_domain = other_domain.clone();
        let lose_preempt_ack = lose_preempt_ack.clone();
        topology.attach_custom(
            node,
            "/dev/sg12",
            Some(serial.clone()),
            Some(alternate),
            move || {
                if node != alternate_node.load(Ordering::Acquire) {
                    return Err(tape_rs::error::TapeError::ScsiHost(3));
                }
                let observed = if same_pr_domain.load(Ordering::Acquire) {
                    &fixture
                } else {
                    &other_domain
                };
                Ok(Box::new(DisconnectAfterRegister {
                    inner: Box::new(observed.changer_as(node as u32 + 100)),
                    disconnected: Arc::new(AtomicBool::new(false)),
                    lose_preempt_ack: Some(lose_preempt_ack.clone()),
                }))
            },
        );
    }
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();
    let options = LibraryOnboardOptions {
        name: Some("FC 切换测试".into()),
        changer_target_port: Some(original.into()),
        auto_resume: Some(false),
    };
    let submit = |addr: SocketAddr, serial: String, options: LibraryOnboardOptions| {
        tokio::task::spawn_blocking(move || {
            FdbClient::new([addr.to_string()])
                .unwrap()
                .onboard_library(&serial, options)
                .unwrap()
        })
    };
    let admitted = submit(addr, serial.clone(), options.clone()).await.unwrap();
    let blocked = wait_onboard_blocked(addr, &serial).await;
    assert!(disconnected.load(Ordering::Acquire));
    assert_eq!(blocked["changer_target_port"], original);
    assert_eq!(blocked["namespace"], admitted["namespace"]);

    // Only a follower can see the alternate. Its first response presents the
    // same device identity and DVCID but a different, empty PR domain.
    alternate_node.store(
        cluster
            .nodes
            .iter()
            .find(|node| node.addr == addr)
            .unwrap()
            .id,
        Ordering::Release,
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        catalog
            .get_library_onboard_by_serial(&serial)
            .await
            .unwrap()
            .unwrap()
            .changer_target_port
            .as_deref(),
        Some(original)
    );
    let alternate_writes = || {
        topology
            .command_log()
            .iter()
            .filter(|(_, path, cdb)| path == "/dev/sg12" && *cdb == opcode::PERSISTENT_RESERVE_OUT)
            .count()
    };
    assert_eq!(alternate_writes(), 0);

    let peer = cluster
        .nodes
        .iter()
        .find(|node| node.addr != addr)
        .unwrap()
        .addr;
    let replay = submit(peer, serial.clone(), options.clone()).await.unwrap();
    assert_eq!(replay["namespace"], admitted["namespace"]);
    let still_blocked = wait_onboard_blocked(peer, &serial).await;
    assert_eq!(still_blocked["changer_target_port"], original);
    assert_eq!(alternate_writes(), 0);

    same_pr_domain.store(true, Ordering::Release);
    original_readable.store(true, Ordering::Release);
    let replay = submit(peer, serial.clone(), options.clone()).await.unwrap();
    assert_eq!(replay["namespace"], admitted["namespace"]);
    let preempt_blocked = wait_onboard_blocked(peer, &serial).await;
    assert_eq!(
        preempt_blocked["changer_target_port"], alternate,
        "{preempt_blocked}"
    );
    assert!(!lose_preempt_ack.load(Ordering::Acquire));
    let replay = submit(peer, serial.clone(), options.clone()).await.unwrap();
    assert_eq!(replay["namespace"], admitted["namespace"]);
    let online = wait_onboard_phase_online(peer, &serial, true).await;
    assert_eq!(online["changer_target_port"], alternate, "{online}");
    assert_eq!(online["namespace"], admitted["namespace"]);
    assert_eq!(online["name"], "FC 切换测试");
    assert!(alternate_writes() > 0);
    assert_eq!(
        topology
            .command_log()
            .iter()
            .filter(|(_, path, cdb)| {
                path == "/dev/sg10" && *cdb == opcode::PERSISTENT_RESERVE_OUT
            })
            .count(),
        1
    );
    let duplicate = submit(addr, serial.clone(), options).await.unwrap();
    assert_eq!(duplicate["changer_target_port"], alternate);
    let cli = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
            .args([
                "-e",
                &addr.to_string(),
                "library",
                "onboard-status",
                &serial,
                "--json",
            ])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(cli["changer_target_port"], alternate);
    assert_eq!(cli["namespace"], admitted["namespace"]);
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "三节点模拟 FC 和隔离 FDB"]
async fn fc_onboard_switch_with_unusable_changer_alias() {
    short_cooldown(FcFailure::ChangerAlias).await;
}
#[tokio::test]
#[ignore = "三节点模拟 FC 和隔离 FDB"]
async fn fc_onboard_switch_with_unusable_drive_alias() {
    short_cooldown(FcFailure::DriveAlias).await;
}
#[tokio::test]
#[ignore = "三节点模拟 FC 和隔离 FDB"]
async fn fc_onboard_switch_survives_short_fence_cooldown() {
    short_cooldown(FcFailure::Pr).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn fc_onboard_switch_delayed_fence_result() {
    short_cooldown(FcFailure::Delayed).await;
}
#[derive(Clone, Copy, PartialEq)]
enum FcFailure {
    ChangerAlias,
    DriveAlias,
    Busy,
    SlowReceipt,
    Exclusive,
    Rtpi,
    Inventory,
    Pr,
    Delayed,
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn fc_onboard_switch_inventory_io_failure() {
    short_cooldown(FcFailure::Inventory).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn fc_onboard_switch_missing_rtpi() {
    short_cooldown(FcFailure::Rtpi).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn fc_onboard_inventory_busy() {
    short_cooldown(FcFailure::Busy).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn fc_onboard_inventory_late_receipt() {
    short_cooldown(FcFailure::SlowReceipt).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟机械手"]
async fn fc_onboard_inventory_exclusive() {
    short_cooldown(FcFailure::Exclusive).await;
}
async fn short_cooldown(fault: FcFailure) {
    use tape_rs::scsi::{
        cdb::opcode,
        onboarding_test_fixture::{Fault, FaultAction},
    };
    boot_fdb();
    let file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let catalog = Arc::new(ManagedCatalog::open(Some(&file)).unwrap());
    let serial = format!("SHORT-{}", Uuid::new_v4());
    let inventory = matches!(
        fault,
        FcFailure::Inventory | FcFailure::Busy | FcFailure::SlowReceipt | FcFailure::Exclusive
    );
    if fault == FcFailure::SlowReceipt {
        tape_rs::scsi::onboarding_test_fixture::DELAY_INVENTORY_RECEIPT
            .set(serial.clone())
            .unwrap();
    }
    if fault == FcFailure::Delayed {
        tape_rs::scsi::onboarding_test_fixture::DELAY_FENCE_RESULT
            .set(serial.clone())
            .unwrap();
    }
    let lib = SimLibrary::with_serials(serial.clone(), vec![format!("D-{serial}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    let failed = Arc::new(AtomicBool::new(false));
    let original = "0x5000a00000000001";
    let alternate = "0x5000a00000000002";
    for node in [1u64, 3] {
        lib.set_changer_pr_nexus(node as u32, 0x5000000000000000 + node, 1);
        topology.attach_custom(node, "/dev/sg10", Some(serial.clone()), Some(original), {
            let lib = lib.clone();
            let failed = failed.clone();
            move || {
                if fault == FcFailure::Rtpi && failed.load(Ordering::Acquire) {
                    lib.set_changer_pr_nexus(node as u32, 0x5000000000000000 + node, 0);
                }
                let changer = lib.changer_as(node as u32);
                if fault != FcFailure::Rtpi && failed.load(Ordering::Acquire) {
                    changer.inject(Fault {
                        opcode: if inventory {
                            opcode::READ_ELEMENT_STATUS
                        } else {
                            opcode::PERSISTENT_RESERVE_IN
                        },
                        action: if fault == FcFailure::Busy {
                            FaultAction::Busy
                        } else {
                            FaultAction::HostError(3)
                        },
                        after: 0,
                        remaining: 0,
                    });
                }
                Ok(Box::new(changer))
            }
        });
    }
    if inventory && fault != FcFailure::Exclusive {
        lib.allow_changer_inventory_reader(2);
    }
    lib.set_changer_pr_nexus(2, 0x5000000000000002, 2);
    topology.attach_changer(2, "/dev/sg12", &lib, 2, Some(alternate));
    topology.attach_drive(
        2,
        "/dev/sg11",
        &lib,
        0,
        2,
        (fault == FcFailure::DriveAlias).then_some(original),
    );
    if fault == FcFailure::ChangerAlias {
        lib.set_changer_pr_nexus(4, 0x5000000000000004, 0);
        lib.allow_changer_inventory_reader(4);
        lib.allow_changer_inventory_reader(2);
        topology.attach_changer(1, "/dev/sg12", &lib, 4, Some(alternate));
    }
    if fault == FcFailure::DriveAlias {
        lib.set_drive_pr_nexus(0, 1, 111, 0);
        topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, Some(original));
    }
    let cluster = ClusterHarness::start_with_cooldown(
        std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4())),
        catalog,
        topology.clone(),
        Arc::new(move |_, _| {
            failed.store(true, Ordering::Release);
            Ok(Vec::new())
        }),
        None,
        Duration::from_secs(4),
    )
    .await;
    let addr = cluster.follower_addr();
    let (status, admission) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"changer_target_port":original,"auto_resume":true})),
    )
    .await;
    assert_eq!(status, 202, "{admission}");
    if fault == FcFailure::Exclusive {
        wait_onboard_blocked(addr, &serial).await;
        tokio::time::sleep(Duration::from_secs(12)).await;
        let blocked = wait_onboard_blocked(addr, &serial).await;
        assert_eq!(blocked["changer_target_port"], original);
        assert!(
            !topology
                .command_log()
                .iter()
                .any(|(_, path, op)| path == "/dev/sg12" && *op == opcode::PERSISTENT_RESERVE_OUT)
        );
        cluster.shutdown();
        return;
    }
    let online = wait_onboard_phase_online(addr, &serial, true).await;
    assert_eq!(online["namespace"], admission["namespace"]);
    assert_eq!(online["changer_target_port"], alternate);
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn automatic_fc_onboarding_prioritizes_pr_on_a_partially_linked_drive() {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let changer = "CH-PARTIAL-DRIVE-PR";
    let drive = "DR-PARTIAL-PR";
    let lib = SimLibrary::with_serials(changer, vec![drive.into(), String::new()], 2, 1);
    lib.enable_changer_pr();
    let other = SimLibrary::with_serials("CH-UNRELATED", vec!["DR-UNRELATED-PR".into()], 2, 1);
    reservation::fence(
        &other.drive_as(0, 99),
        reservation::ReservationKey::new(99, 1),
    )
    .unwrap();
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg10", &lib, 1, Some("0x5000a00000000001"));
    topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
    topology.attach_drive(1, "/dev/sg12", &other, 0, 1, None);
    let discover = DiscoverConfig::new(
        1,
        HashMap::new(),
        Arc::new(topology.discovery_for(1)),
        Arc::new(std::collections::BTreeSet::new),
    )
    .with_catalog(catalog.clone());
    let (tx, _rx) = mpsc::channel();
    let router = discover_router(discover.clone())
        .merge(onboard_router(OnboardConfig::new(catalog, discover, tx)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let path = format!("/admin/libraries/{changer}/onboarding");

    let (status, body) = http_request(addr, "PUT", &path, &[], Some(&json!({}))).await;
    assert_eq!(status, 412, "{body}");
    assert_eq!(body["error"], "preflight_failed");

    reservation::fence(
        &lib.drive_as(0, 99),
        reservation::ReservationKey::new(99, 2),
    )
    .unwrap();
    let (status, discovery) =
        http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(status, 200, "{discovery}");
    let candidate = &discovery["candidates"][0];
    assert_eq!(candidate["changer_serial"], changer);
    assert_eq!(candidate["drive_serials"], json!([drive]));
    assert!(candidate["pr_status"].as_array().unwrap().iter().any(|pr| {
        pr["serial"] == drive && pr["holder_key"].is_string() && pr["pr_occupied"] == true
    }));
    assert!(
        discovery["onboard_targets"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );

    let (status, body) = http_request(addr, "PUT", &path, &[], Some(&json!({}))).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "pr_occupied");
    let reasons = body["blocking_reasons"].as_array().unwrap();
    assert_eq!(reasons.len(), 1, "{body}");
    assert_eq!(reasons[0]["device_serial"], drive);
    assert_eq!(http_request(addr, "GET", &path, &[], None).await.0, 404);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn partial_pr_and_duplicate_drive_claims_reject_put_before_registration() {
    use tape_rs::scsi::{
        cdb::opcode,
        onboarding_test_fixture::{Fault, FaultAction},
    };
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let topology = SimTopology::new();
    let a = "0x5000a00000000001";
    let b = "0x5000a00000000002";
    let serial = "CH-PARTIAL";
    let good = SimLibrary::with_serials(serial, vec!["DR-P".into()], 2, 1);
    good.enable_changer_pr();
    topology.attach_changer(1, "/dev/sg10", &good, 1, Some(a));
    topology.attach_drive(1, "/dev/sg11", &good, 0, 1, None);
    let busy = SimLibrary::with_serials(serial, vec!["DR-P".into()], 2, 1);
    busy.enable_changer_pr();
    reservation::fence(&busy.changer_as(2), reservation::ReservationKey::new(2, 42)).unwrap();
    topology.attach_custom(2, "/dev/sg12", Some(serial.into()), Some(b), move || {
        let changer = busy.changer_as(2);
        changer.inject(Fault {
            opcode: opcode::PERSISTENT_RESERVE_IN,
            action: FaultAction::HostError(3),
            after: 1,
            remaining: 1,
        });
        Ok(Box::new(changer))
    });
    for (node, other) in [(1, "CH-A"), (3, "CH-B")] {
        let lib = SimLibrary::with_serials(other, vec!["DR-SHARED".into()], 2, 1);
        lib.enable_changer_pr();
        topology.attach_changer(node, "/dev/sg20", &lib, 1, Some(a));
        if node == 3 {
            topology.attach_drive(node, "/dev/sg21", &lib, 0, 1, None);
        }
    }
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    for id in [serial, "CH-A", "CH-B"] {
        for input in [json!({"changer_target_port":a}), json!({})] {
            let (status, body) = http_request(
                cluster.follower_addr(),
                "PUT",
                &format!("/admin/libraries/{id}/onboarding"),
                &[],
                Some(&input),
            )
            .await;
            assert!(matches!(status, 409 | 412), "{id} {status} {body}");
            assert!(
                catalog
                    .get_library_onboard_by_serial(id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(catalog.get_managed_library(id).await.unwrap().is_none());
        }
    }
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn conflicting_dte_identity_rejects_foreign_drive() {
    reject_identity_conflict(None).await;
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn conflicting_vpd_type_rejects_drive() {
    reject_identity_conflict(Some(8)).await;
}

async fn reject_identity_conflict(vpd: Option<u8>) {
    use tape_rs::scsi::{cdb::opcode, onboarding_test_fixture::SimQuirks};
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = &format!("IDENTITY-{}", Uuid::new_v4());
    let drive = format!("D-{serial}");
    let a = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    let b = SimLibrary::with_serials("IDENTITY-B", vec![drive], 2, 1);
    a.enable_changer_pr();
    a.set_quirks(SimQuirks {
        dvcid_vendor_model: vpd.is_none(),
        ..Default::default()
    });
    b.set_quirks(SimQuirks {
        drive_vpd_type: vpd,
        ..Default::default()
    });
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg10", &a, 1, None);
    topology.attach_drive(2, "/dev/sg11", &b, 0, 2, None);
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let (status, body) = http_request(
        cluster.follower_addr(),
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    if status == 202 {
        wait_onboard_phase_online(cluster.follower_addr(), serial, true).await;
    }
    assert!(
        matches!(status, 409 | 412),
        "{status} {body} {:?}",
        topology
            .command_log()
            .iter()
            .filter(|(_, _, op)| *op == opcode::PERSISTENT_RESERVE_OUT)
            .collect::<Vec<_>>()
    );
    assert!(
        catalog
            .get_library_onboard_by_serial(serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !topology
            .command_log()
            .iter()
            .any(|(_, _, op)| *op == opcode::PERSISTENT_RESERVE_OUT)
    );
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn reopen_rejects_wrong_drive_model_before_pr() {
    use tape_rs::scsi::onboarding_test_fixture::SimQuirks;
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = "REOPEN-TEST";
    let lib = SimLibrary::with_serials(serial, vec!["117018605B".into()], 2, 1);
    lib.enable_changer_pr();
    lib.set_quirks(SimQuirks {
        sim_drive_identity: true,
        ..Default::default()
    });
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg10", &lib, 1, None);
    topology.attach_drive(1, "/dev/sg11", &lib, 0, 1, None);
    let hook: LockDevicesHook = {
        let l = lib.clone();
        Arc::new(move |_| {
            l.set_quirks(SimQuirks {
                sim_drive_identity: true,
                wrong_drive_model: true,
                ..Default::default()
            });
            Ok(Vec::new())
        })
    };
    let cluster =
        ClusterHarness::start_zero_library_with_lock(catalog, topology.clone(), hook).await;
    let addr = cluster.follower_addr();
    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    for _ in 0..100 {
        let (_, b) = http_request(
            addr,
            "GET",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            None,
        )
        .await;
        assert!(
            reservation::read_status(&lib.drive_as(0, 1))
                .unwrap()
                .keys
                .is_empty(),
            "{b}"
        );
        if b["phase"] == "blocked" {
            cluster.shutdown();
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("未阻塞");
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn abnormal_dte_is_not_empty() {
    check_unsafe_dte(false, false).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn alternate_full_without_dvcid_blocks() {
    check_unsafe_dte(true, true).await;
}
async fn check_unsafe_dte(other_port: bool, missing: bool) {
    use tape_rs::scsi::onboarding_test_fixture::SimQuirks;
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = "BAD-DTE";
    let topology = SimTopology::new();
    let a = "0x5000a00000000001";
    let b = "0x5000a00000000002";
    for node in 1..=if other_port { 2 } else { 1 } {
        let lib = SimLibrary::with_serials(
            serial,
            vec![if missing && node == 2 {
                String::new()
            } else {
                "DRIVE-X".into()
            }],
            2,
            1,
        );
        lib.enable_changer_pr();
        lib.set_quirks(SimQuirks {
            dte_extra_flags: if !other_port {
                4
            } else if node == 2 {
                1
            } else {
                0
            },
            ..Default::default()
        });
        topology.attach_changer(
            node,
            "/dev/sg10",
            &lib,
            1,
            Some(if node == 1 { a } else { b }),
        );
        if node == 1 {
            topology.attach_drive(node, "/dev/sg11", &lib, 0, 1, None);
        }
    }
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let (status, body) = http_request(
        cluster.follower_addr(),
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"changer_target_port":a})),
    )
    .await;
    assert!(matches!(status, 409 | 412), "{status} {body}");
    assert!(
        catalog
            .get_library_onboard_by_serial(serial)
            .await
            .unwrap()
            .is_none()
    );
    assert!(catalog.get_managed_library(serial).await.unwrap().is_none());
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn alternate_unreadable_loaded_dte_blocks() {
    check_unsafe_dte(true, false).await;
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn auto_select_requires_valid_rtpi() {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = "AUTO-RTPI";
    let lib = SimLibrary::with_serials(serial, vec!["RTPI-DRIVE".into()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    let a = "0x5000a00000000001";
    let b = "0x5000a00000000002";
    for node in 1..=2 {
        lib.set_changer_pr_nexus(
            node as u32,
            0x5000000000000000 + node,
            if node == 1 { 0 } else { 2 },
        );
        topology.attach_changer(
            node,
            "/dev/sg10",
            &lib,
            node as u32,
            Some(if node == 1 { a } else { b }),
        );
        topology.attach_drive(node, "/dev/sg11", &lib, 0, node as u32, None);
    }
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let (bad, _) = http_request(
        cluster.follower_addr(),
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"changer_target_port":a})),
    )
    .await;
    assert_eq!(bad, 412);
    assert!(catalog.get_managed_library(serial).await.unwrap().is_none());
    let (status, body) = http_request(
        cluster.follower_addr(),
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    assert_eq!(body["changer_target_port"], b);
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn follower_shutdown_during_attachment_does_not_pause_cluster() {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = "FOLLOWER-EXIT";
    let lib = SimLibrary::with_serials(serial, vec!["EXIT-DRIVE".into()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib, 10, &[None]);
    let target = Arc::new(Mutex::new(None::<(u64, mpsc::Sender<NodeInput>)>));
    let hook: NodeLockDevicesHook = {
        let target = target.clone();
        Arc::new(move |node, _| {
            let mut guard = target.lock().unwrap();
            if guard.as_ref().is_some_and(|(id, _)| *id == node) {
                guard.take().unwrap().1.send(NodeInput::Shutdown).unwrap();
                drop(guard);
                thread::sleep(Duration::from_millis(100));
            } else {
                drop(guard);
                thread::sleep(Duration::from_millis(700));
            }
            Ok(Vec::new())
        })
    };
    let root = std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4()));
    let cluster = ClusterHarness::start_with_node_locks(root, catalog, topology, hook, None).await;
    let peer = cluster
        .nodes
        .iter()
        .find(|n| n.addr == cluster.follower_addr())
        .unwrap();
    *target.lock().unwrap() = Some((peer.id, peer.tx.clone()));
    let addr = cluster.nodes.iter().find(|n| n.id != peer.id).unwrap().addr;
    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    wait_onboard_phase_online(addr, serial, false).await;
    assert!(target.lock().unwrap().is_none());
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用模拟 FC 设备"]
async fn fc_acquire_retains_path_for_next_takeover() {
    use tape_rs::client::fdb::FdbClient;
    use tape_rs::scsi::reservation;
    let file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&file)).unwrap());
    let serial = format!("ACQ-{}", Uuid::new_v4().simple());
    let lib = SimLibrary::with_serials(serial.clone(), vec![format!("D-{serial}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib, 10, &[Some("0x5000a00000000001")]);
    let mut cluster = ClusterHarness::start_zero_library(catalog, topology).await;
    let addr = cluster.follower_addr();
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    let online = wait_onboard_phase_online(addr, &serial, false).await;
    let headers = [(
        "x-tapers-catalog-namespace",
        online["namespace"].as_str().unwrap(),
    )];
    let release = Uuid::new_v4();
    let release_path = format!("/libraries/{serial}/admin/library/handoffs/{release}");
    let (st, missing) = http_request(
        addr,
        "PUT",
        &release_path,
        &headers,
        Some(&json!({"action":"release"})),
    )
    .await;
    assert_eq!(st, 409, "{missing}");
    assert_eq!(missing["error"], "release_preview_required");
    let preview_path = format!("/libraries/{serial}/admin/library/release-preview");
    let (st, preview) = http_request(addr, "GET", &preview_path, &[], None).await;
    assert_eq!(st, 200, "{preview}");
    assert_eq!(preview["basis"]["namespace"], online["namespace"]);
    let mut stale = preview["basis"].clone();
    stale["replica_scope"] = json!("00".repeat(32));
    let (st, rejected) = http_request(
        addr,
        "PUT",
        &release_path,
        &headers,
        Some(&json!({"action":"release","preview":stale})),
    )
    .await;
    assert_eq!(st, 409, "{rejected}");
    assert_eq!(rejected["error"], "release_preview_changed");
    let (st, _) = http_request(addr, "GET", &release_path, &headers, None).await;
    assert_eq!(st, 404);
    let mut prepared = tape_rs::library_release::PreparedLibraryRelease {
        operation: release,
        preview: serde_json::from_value(preview).unwrap(),
    };
    let (body, replay) = tokio::task::spawn_blocking(move || {
        let client = FdbClient::new([addr.to_string()]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let first = loop {
            match client.submit_library_release(&prepared) {
                Ok(receipt) => break receipt,
                Err(tape_rs::client::ClientError::Rejected { status: 409, body })
                    if serde_json::from_str::<Value>(&body).is_ok_and(|v| v["error"] == "busy")
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("交还确认失败：{error}"),
            }
        };
        let replay = client.submit_library_release(&prepared).unwrap();
        prepared.preview.basis.replica_scope = "00".repeat(32);
        let mismatch = client.submit_library_release(&prepared).unwrap_err();
        assert!(
            mismatch.to_string().contains("release_operation_mismatch"),
            "{mismatch}"
        );
        (first, replay)
    })
    .await
    .unwrap();
    assert_eq!(body["kind"], "library-release");
    assert_eq!(body["task_id"], replay["task_id"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (st, body) = http_request(addr, "GET", &release_path, &headers, None).await;
        assert_eq!(st, 200, "{body}");
        if body["phase"] == "released" {
            break;
        }
        assert!(Instant::now() < deadline, "{body}");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let (st, libraries) = http_request(
        addr,
        "GET",
        &format!("/admin/libraries?library={serial}"),
        &[],
        None,
    )
    .await;
    assert_eq!(st, 200, "{libraries}");
    assert_eq!(libraries["items"].as_array().unwrap().len(), 1);
    assert_eq!(libraries["items"][0]["lifecycle_state"], "released");
    let release_task_path = format!("/admin/library-tasks/{}", body["task_id"].as_str().unwrap());
    let (st, receipt) = http_request(addr, "GET", &release_task_path, &[], None).await;
    assert_eq!(st, 200, "{receipt}");
    assert_eq!(receipt["phase"], "released");
    let acquire_path = format!("/admin/libraries/{serial}/acquisition");
    let (st, target) = http_request(addr, "GET", &acquire_path, &[], None).await;
    assert_eq!(st, 200, "{target}");
    assert_eq!(target["kind"], "released");
    assert_eq!(target["release"], release.to_string());
    assert_eq!(target["namespace"], online["namespace"]);
    let request = json!({"serial":serial,"operation":Uuid::new_v4(),"target":target});
    let (st, body) = http_request(addr, "PUT", &acquire_path, &[], Some(&request)).await;
    assert!(matches!(st, 200 | 202), "{body}");
    let task_path = format!("/admin/library-tasks/{}", body["task_id"].as_str().unwrap());
    assert_eq!(body["release"], release.to_string());
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (st, body) = http_request(addr, "GET", &task_path, &[], None).await;
        assert_eq!(st, 200, "{body}");
        if body["phase"] == "online" {
            break;
        }
        assert!(Instant::now() < deadline, "{body}");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let (st, replay) = http_request(addr, "PUT", &acquire_path, &[], Some(&request)).await;
    assert_eq!(st, 200, "{replay}");
    assert_eq!(replay["task_id"], body["task_id"]);
    let mut stale = request;
    stale["operation"] = json!(Uuid::new_v4());
    let (st, _) = http_request(addr, "PUT", &acquire_path, &[], Some(&stale)).await;
    assert_eq!(st, 409, "已用过的交还回执不能创建另一笔接回任务");
    let (st, current) = http_request(addr, "GET", &acquire_path, &[], None).await;
    assert_eq!(st, 200, "{current}");
    let (st, result) = http_request(
        addr,
        "PUT",
        &acquire_path,
        &[],
        Some(&json!({
            "serial":serial, "operation":Uuid::new_v4(), "target":current
        })),
    )
    .await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(result["status"], "already_online");
    let changer = lib.changer_as(1);
    let previous = reservation::read_status(&changer)
        .unwrap()
        .holder
        .unwrap()
        .0;
    cluster.stop_node(u64::from(reservation::ReservationKey(previous).node()));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = reservation::read_status(&changer).unwrap();
        if status
            .holder
            .is_some_and(|(key, _)| key != previous && status.keys == [key])
        {
            break;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    cluster.shutdown();
}

async fn reject_unsafe_admission(configure: impl FnOnce(&SimTopology, &SimLibrary)) {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let lib = SimLibrary::with_serials("IDENTITY-A", vec!["D1".into()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg1", &lib, 1, Some("0x5000a00000000001"));
    topology.attach_drive(1, "/dev/sg2", &lib, 0, 1, Some("0x5000a00000000003"));
    configure(&topology, &lib);
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();
    let (_, report) = http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    for input in [
        json!({"changer_target_port":"0x5000a00000000001"}),
        json!({}),
    ] {
        let (status, body) = http_request(
            addr,
            "PUT",
            "/admin/libraries/IDENTITY-A/onboarding",
            &[],
            Some(&input),
        )
        .await;
        assert!(matches!(status, 409 | 412), "{status} {body} {report}");
        assert!(
            catalog
                .get_managed_library("IDENTITY-A")
                .await
                .unwrap()
                .is_none()
        );
    }
    let candidate = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["changer_serial"] == "IDENTITY-A")
        .unwrap();
    assert_eq!(candidate["eligible"], false, "{report}");
    for status in [
        reservation::read_status(&lib.changer_as(1)).unwrap(),
        reservation::read_status(&lib.drive_as(0, 1)).unwrap(),
    ] {
        assert_eq!(status.generation, 0);
        assert!(status.keys.is_empty());
    }
    cluster.shutdown();
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn partial_dvcid_retains_foreign_claim() {
    reject_unsafe_admission(|topology, _| {
        let peer = SimLibrary::with_serials("B", vec!["D1".into(), String::new()], 2, 1);
        peer.enable_changer_pr();
        topology.attach_changer(2, "/dev/sg3", &peer, 2, None);
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn unreadable_slot_retains_port_scope() {
    reject_unsafe_admission(|topology, _| {
        let peer = SimLibrary::with_serials("IDENTITY-A", vec!["FOREIGN".into()], 2, 1);
        peer.enable_changer_pr();
        peer.insert_cartridge(
            tape_rs::scsi::onboarding_test_fixture::SimCartridge::blank("", 1024),
            0,
        )
        .unwrap();
        topology.attach_changer(2, "/dev/sg3", &peer, 2, Some("0x5000a00000000002"));
    })
    .await;
}

async fn reject_changed_inventory(quirks: tape_rs::scsi::onboarding_test_fixture::SimQuirks) {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = format!("F{}", &Uuid::new_v4().simple().to_string()[..12]);
    let lib = SimLibrary::with_serials(&serial, vec![format!("D{serial}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    attach_sim_library(&topology, &lib, 10, &[None]);
    let hook: LockDevicesHook = Arc::new(move |_| {
        lib.set_quirks(quirks.clone());
        Ok(Vec::new())
    });
    let cluster = ClusterHarness::start_zero_library_with_lock(catalog, topology, hook).await;
    let addr = cluster.follower_addr();
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    let blocked = wait_onboard_blocked(addr, &serial).await;
    assert!(
        blocked.to_string().contains("initial_inventory_failed"),
        "{blocked}"
    );
    assert_eq!(blocked["phase"], "blocked", "{blocked}");
    cluster.shutdown();
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn first_inventory_model_changed() {
    reject_changed_inventory(tape_rs::scsi::onboarding_test_fixture::SimQuirks {
        dvcid_vendor_model: true,
        ..Default::default()
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn first_inventory_dte_changed() {
    reject_changed_inventory(tape_rs::scsi::onboarding_test_fixture::SimQuirks {
        dte_extra_flags: 4,
        ..Default::default()
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn blank_inquiry_not_masked_by_dvcid() {
    reject_unsafe_admission(|_, lib| {
        lib.set_quirks(tape_rs::scsi::onboarding_test_fixture::SimQuirks {
            dvcid_vendor_model: true,
            blank_drive_product: true,
            ..Default::default()
        })
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn unsupported_full_status_blocks_before_registration() {
    reject_unsafe_admission(|_, lib| {
        lib.set_quirks(tape_rs::scsi::onboarding_test_fixture::SimQuirks {
            reject_changer_full_status: true,
            ..Default::default()
        })
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn drive_missing_rtpi_blocks_before_registration() {
    reject_unsafe_admission(|_, lib| lib.set_drive_pr_nexus(0, 1, 123, 0)).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn same_wwpn_conflicting_rtpi_blocks() {
    reject_unsafe_admission(|topology, lib| {
        lib.set_changer_pr_nexus(1, 111, 1);
        lib.set_changer_pr_nexus(2, 222, 2);
        topology.attach_changer(2, "/dev/sg1", lib, 2, Some("0x5000a00000000001"));
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn short_inventory_retains_foreign_claim() {
    reject_unsafe_admission(|topology, _| {
        let peer = SimLibrary::with_serials("B", vec!["D1".into()], 2, 1);
        peer.enable_changer_pr();
        peer.set_quirks(tape_rs::scsi::onboarding_test_fixture::SimQuirks {
            extra_declared_drive: true,
            ..Default::default()
        });
        topology.attach_changer(2, "/dev/sg3", &peer, 2, None);
    })
    .await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn drive_inconsistent_rtpi_blocks() {
    reject_unsafe_admission(|topology, lib| {
        lib.set_drive_pr_nexus(0, 1, 111, 1);
        lib.set_drive_pr_nexus(0, 2, 222, 2);
        topology.attach_drive(2, "/dev/sg4", lib, 0, 2, Some("0x5000a00000000003"));
    })
    .await;
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn inventory_rechecks_changer_after_status() {
    use tape_rs::error::Result;
    use tape_rs::scsi::{
        cdb::opcode, device::ScsiResult, onboarding_test_fixture::SimTransport,
        transport::ScsiTransport,
    };
    struct Changed(SimTransport, AtomicBool);
    impl ScsiTransport for Changed {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.0.pr_initiator_port()
        }
        fn pr_target_port(&self) -> Option<tape_rs::scsi::transport::FcTargetPort> {
            self.0.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.0.identity()
        }
        fn execute_no_data(&self, c: &[u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_no_data(c, t)
        }
        fn execute_write(&self, c: &[u8], b: &[u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_write(c, b, t)
        }
        fn execute_read(&self, c: &[u8], b: &mut [u8], t: u32) -> Result<ScsiResult> {
            let r = self.0.execute_read(c, b, t)?;
            if c[0] == opcode::READ_ELEMENT_STATUS {
                self.1.store(true, Ordering::Release);
            }
            if matches!(c, [opcode::INQUIRY, 0, ..]) && self.1.load(Ordering::Acquire) {
                b[16..32].copy_from_slice(b"NEW-MODEL       ");
            }
            Ok(r)
        }
    }
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = format!("I-{}", Uuid::new_v4());
    let lib = SimLibrary::with_serials(&serial, vec![format!("D-{serial}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    topology.attach_drive(1, "/dev/sg2", &lib, 0, 1, None);
    topology.attach_custom(1, "/dev/sg1", Some(serial.clone()), None, move || {
        Ok(Box::new(Changed(lib.changer_as(1), AtomicBool::new(false))))
    });
    let cluster = ClusterHarness::start_zero_library(catalog, topology).await;
    let addr = cluster.follower_addr();
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    let blocked = wait_onboard_blocked(addr, &serial).await;
    assert!(
        blocked.to_string().contains("initial_inventory_failed"),
        "{blocked}"
    );
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟 FC"]
async fn invalid_rtpi_cannot_win_before_healthy_changer() {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = format!("EL-{}", Uuid::new_v4());
    let lib = SimLibrary::with_serials(&serial, vec![format!("D-{serial}")], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    for node in [1, 2] {
        lib.set_changer_pr_nexus(node as u32, 100 + node, (node - 1) as u16);
        topology.attach_changer(
            node,
            "/dev/sg1",
            &lib,
            node as u32,
            Some("0x5000a00000000001"),
        );
    }
    topology.attach_drive(1, "/dev/sg2", &lib, 0, 1, None);
    let locks: NodeLockDevicesHook = Arc::new(move |node, _| {
        if node == 2 {
            thread::sleep(Duration::from_millis(1200));
        }
        Ok(Vec::new())
    });
    let cluster = ClusterHarness::start_with_node_locks(
        std::env::temp_dir().join(format!("onboard-{serial}")),
        catalog,
        topology,
        locks,
        None,
    )
    .await;
    let addr = cluster.follower_addr();
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({})),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    wait_onboard_phase_online(addr, &serial, false).await;
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟 FC"]
async fn drive_rtpi_cannot_alias_two_wwpns() {
    reject_unsafe_admission(|topology, lib| {
        lib.set_drive_pr_nexus(0, 1, 111, 1);
        lib.set_drive_pr_nexus(0, 2, 222, 1);
        topology.attach_drive(2, "/dev/sg4", lib, 0, 2, Some("0x5000a00000000004"));
    })
    .await;
}

#[tokio::test]
#[ignore = "隔离 FDB 与混合传输"]
async fn mixed_changer_requires_provable_drive_registration() {
    use tape_rs::error::Result;
    use tape_rs::scsi::{
        device::ScsiResult, onboarding_test_fixture::SimTransport, transport::ScsiTransport,
    };
    struct NonFc(SimTransport);
    impl ScsiTransport for NonFc {
        fn identity(&self) -> &str {
            self.0.identity()
        }
        fn execute_read(&self, c: &[u8], b: &mut [u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_read(c, b, t)
        }
        fn execute_no_data(&self, c: &[u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_no_data(c, t)
        }
        fn execute_write(&self, c: &[u8], b: &[u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_write(c, b, t)
        }
    }
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let serial = format!("M-{}", Uuid::new_v4());
    let drive = format!("D-{serial}");
    let lib = SimLibrary::with_serials(&serial, vec![drive.clone()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg1", &lib, 1, Some("0x5000a00000000001"));
    lib.set_changer_pr_nexus(2, 222, 2);
    topology.attach_changer(2, "/dev/sg1", &lib, 2, Some("0x5000a00000000002"));
    let data = lib.clone();
    topology.attach_custom(2, "/dev/sg2", Some(drive), None, move || {
        Ok(Box::new(NonFc(data.drive_as(0, 2))))
    });
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume":true})),
    )
    .await;
    assert_eq!(st, 412, "{body}");
    assert!(
        body.to_string().contains("drive_fc_nexus_missing"),
        "{body}"
    );
    assert!(
        catalog
            .get_managed_library(&serial)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reservation::read_status(&lib.drive_as(0, 2))
            .unwrap()
            .generation,
        0
    );
    cluster.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟 I/E"]
async fn shared_ie_limit_before_registration() {
    boot_fdb();
    let catalog =
        Arc::new(ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap());
    let directory = std::env::temp_dir().join(Uuid::new_v4().to_string());
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("gateway.json");
    std::fs::write(&path,json!({"listen":directory.join("ie"),"gateway_uid":0,"authorizer":directory.join("auth"),"authorizer_uid":0,"management_domain":"0b701a01-1a9b-4dcb-8f38-b46cf60f239a"}).to_string()).unwrap();
    let db = catalog.clone();
    let gateway = tokio::task::spawn_blocking(move || {
        tape_rs::daemon::http::shared_ie_gateway::Gateway::prepare(&path, &db).unwrap()
    })
    .await
    .unwrap();
    for (shared, count) in [(true, 256), (true, 257), (false, 257)] {
        let serial = format!("IE-{}", Uuid::new_v4());
        let lib = SimLibrary::with_serials(&serial, vec![format!("D-{serial}")], 1, count);
        lib.enable_changer_pr();
        let topology = SimTopology::new();
        attach_sim_library(&topology, &lib, 10, &[None]);
        let cluster = ClusterHarness::start_configured(
            std::env::temp_dir().join(format!("onboard-{serial}")),
            catalog.clone(),
            topology,
            Arc::new(|_, _| Ok(Vec::new())),
            None,
            Duration::from_millis(50),
            shared,
        )
        .await;
        let addr = cluster.follower_addr();
        let (st, body) = http_request(
            addr,
            "PUT",
            &format!("/admin/libraries/{serial}/onboarding"),
            &[],
            Some(&json!({})),
        )
        .await;
        if shared && count > 256 {
            assert_eq!(st, 412, "{body}");
            assert!(body.to_string().contains("256"), "{body}");
            assert!(
                catalog
                    .get_managed_library(&serial)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                reservation::read_status(&lib.changer_as(1))
                    .unwrap()
                    .generation,
                0
            );
        } else {
            assert_eq!(st, 202, "{body}");
            wait_onboard_phase_online(addr, &serial, false).await;
        }
        cluster.shutdown();
    }
    drop(gateway);
    std::fs::remove_dir_all(directory).unwrap();
}
