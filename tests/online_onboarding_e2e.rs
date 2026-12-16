#![cfg(feature = "fdb")]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use tape_rs::daemon::discovery::SimTopology;
use tape_rs::daemon::file_service::{BatchPolicy, FileService};
use tape_rs::daemon::http::DynamicLibraryRegistry;
use tape_rs::daemon::http::catalog;
use tape_rs::daemon::http::control::dynamic_control_router;
use tape_rs::daemon::http::discover::{DiscoverConfig, discover_router};
use tape_rs::daemon::http::onboard::{
    LibraryAttachConfig, OnboardConfig, onboard_router, spawn_library_attacher,
};
use tape_rs::daemon::media_read::ReadStorageBudget;
use tape_rs::daemon::multilib::{
    self, GATEWAY, GatewayProvider, LibrariesConfig, LibraryRuntime, fdb_cluster_group, run_gateway,
};
use tape_rs::daemon::net::{Network, NodeInput};
use tape_rs::daemon::node::{CoordinationConfig, NodeConfig, RaftNodeStatus, SharedStatus};
use tape_rs::daemon::raft_store::{RaftStore, SnapshotPolicy};
use tape_rs::managed_catalog::ManagedCatalog;
use tape_rs::scsi::reservation;
use tape_rs::scsi::sim::SimLibrary;

struct MemNet(HashMap<u64, mpsc::Sender<NodeInput>>);

impl Network for MemNet {
    fn send(&self, msg: raft::eraftpb::Message) {
        if let Some(tx) = self.0.get(&msg.to) {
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
    tx: mpsc::Sender<NodeInput>,
    http_task: tokio::task::JoinHandle<()>,
    raft_thread: Option<thread::JoinHandle<tape_rs::error::Result<()>>>,
    attach_thread: Option<thread::JoinHandle<()>>,
}

struct ClusterHarness {
    root: PathBuf,
    nodes: Vec<NodeHarness>,
}

impl ClusterHarness {
    async fn start_zero_library(catalog: Arc<ManagedCatalog>, topology: SimTopology) -> Self {
        let root = std::env::temp_dir().join(format!("onboard-e2e-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let ids = vec![1u64, 2, 3];
        let group = fdb_cluster_group(&ids);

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
        for &id in &ids {
            let dir = root.join(format!("node-{id}"));
            std::fs::create_dir_all(&dir).unwrap();
            let store = RaftStore::open(&dir.join("raft.db"), &ids).unwrap();
            let tx = txs[&id].clone();
            let rx = rxs.remove(&id).unwrap();
            let gw_status = Arc::new(Mutex::new(RaftNodeStatus::default()));
            let (exec_tx, exec_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            let gw_files = FileService::control_only(None);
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
            let (attach_tx, attach_thread) = spawn_library_attacher(LibraryAttachConfig {
                node_id: id as u8,
                data_dir: dir.clone(),
                policy: BatchPolicy::default(),
                writable: true,
                storage: ReadStorageBudget::default(),
                catalog: catalog.clone(),
                registry: registry.clone(),
                node_tx: tx.clone(),
                provider_factory: Arc::new(topology.provider_factory_for(id)),
                lock_devices: Arc::new(|_| Ok(Vec::new())),
            })
            .unwrap();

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
            );
            let app = catalog::drive_ha_router_with_registry(
                catalog.clone(),
                registry.clone(),
                peers.clone(),
                Some(ReadStorageBudget::default()),
            )
            .unwrap()
            .merge(dynamic_control_router(registry.clone(), gw_status.clone()))
            .merge(discover_router(discover_cfg.clone()))
            .merge(onboard_router(OnboardConfig::new(
                catalog.clone(),
                discover_cfg,
                tx.clone(),
            )));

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
                cooldown: Duration::from_millis(50),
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
            let net = Box::new(MemNet(txs.clone()));
            let tx_clone = tx.clone();
            let raft_thread = thread::spawn(move || {
                multilib::run_with_library_hook(
                    cfg,
                    LibrariesConfig::empty(),
                    store,
                    net,
                    None,
                    tx_clone,
                    rx,
                    vec![gw_runtime],
                    Some(attach_tx),
                )
            });

            nodes.push(NodeHarness {
                id,
                addr,
                gateway_status: gw_status,
                tx,
                http_task,
                raft_thread: Some(raft_thread),
                attach_thread: Some(attach_thread),
            });
        }

        // Wait until the 0-library cluster elects a Raft leader and @gateway is ready.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !nodes
            .iter()
            .any(|n| n.gateway_status.lock().unwrap().executor_ready)
        {
            assert!(
                Instant::now() < deadline,
                "0-library cluster @gateway did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        Self { root, nodes }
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

    fn shutdown(mut self) {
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
        let _ = std::fs::remove_dir_all(&self.root);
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
        for port in fc_ports {
            topology.attach_changer(node_id, format!("/dev/sg{sg}"), lib, node_id as u32, *port);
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

async fn wait_onboard_online(addr: SocketAddr, op: Uuid) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (st, body) = http_request(
            addr,
            "GET",
            &format!("/admin/libraries/onboard/{op}"),
            &[],
            None,
        )
        .await;
        assert_eq!(st, 200, "GET onboard status failed: {body}");
        if body["phase"] == "online" {
            return body;
        }
        assert_ne!(
            body["phase"], "blocked",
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
    attach_sim_library(&topology, &sim_lib, 10, &[None]);

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology).await;
    let addr = cluster.follower_addr();

    // 1. 0-library startup: /cluster & /admin/libraries show 0 libraries.
    let (st, cluster_json) = http_request(addr, "GET", "/cluster", &[], None).await;
    assert_eq!(st, 200);
    assert_eq!(cluster_json["libraries"].as_array().unwrap().len(), 0);

    let (st, libs_json) = http_request(addr, "GET", "/admin/libraries", &[], None).await;
    assert_eq!(st, 200);
    assert_eq!(libs_json["items"].as_array().unwrap().len(), 0);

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

    // 3. Preflight rejection when external PR is occupied -> 412 & ZERO FDB writes.
    let ext_drive = sim_lib.drive_as(0, 99);
    let ext_key = reservation::ReservationKey(0xDEAD_BEEF_0000_0099u64);
    reservation::fence(&ext_drive, ext_key).unwrap();

    let blocked_op = Uuid::new_v4();
    let ns = Uuid::new_v4();
    let (st, reject_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{blocked_op}"),
        &[],
        Some(&json!({
            "changer_serial": lib_serial,
            "namespace": ns,
            "name": "primary"
        })),
    )
    .await;
    assert_eq!(st, 412, "expected 412 on PR occupied: {reject_body}");
    assert!(
        catalog
            .get_library_onboard(blocked_op)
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

    // 4. Submit PUT /admin/libraries/onboard/{op} to a follower node -> 202 Accepted.
    let op = Uuid::new_v4();
    let req_body = json!({
        "changer_serial": lib_serial,
        "namespace": ns,
        "name": "primary"
    });
    let (st, admit_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{op}"),
        &[],
        Some(&req_body),
    )
    .await;
    assert_eq!(st, 202, "expected 202 Accepted: {admit_body}");
    assert_eq!(admit_body["phase"], "onboarding");
    assert_eq!(admit_body["changer_serial"], lib_serial);

    // 5. Wait for changer actor to fence & observe initial complete inventory -> online.
    let online_body = wait_onboard_online(addr, op).await;
    assert_eq!(online_body["phase"], "online");
    assert_eq!(online_body["drive_serials"], json!(expected_drives));

    // 6. Idempotent replay -> 200 OK; mismatched payload -> 409; new op for same serial -> 409.
    let (st, replay_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{op}"),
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
        &format!("/admin/libraries/onboard/{op}"),
        &[],
        Some(&json!({
            "changer_serial": lib_serial,
            "namespace": ns,
            "name": "mutated-name"
        })),
    )
    .await;
    assert_eq!(
        st, 409,
        "mismatched replay must return 409: {conflict_body}"
    );

    let dup_op = Uuid::new_v4();
    let (st, dup_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{dup_op}"),
        &[],
        Some(&json!({
            "changer_serial": lib_serial,
            "namespace": Uuid::new_v4()
        })),
    )
    .await;
    assert_eq!(
        st, 409,
        "duplicate serial under new op must return 409: {dup_body}"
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

    // 8. `library show` (`GET /libraries/{serial}/admin/library`) succeeds with initial inventory.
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

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn hot_onboard_second_library_with_fc_multipath_without_disrupting_first() {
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

    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();

    // Onboard Library A and wait for online.
    let op_a = Uuid::new_v4();
    let ns_a = Uuid::new_v4();
    let (st, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{op_a}"),
        &[],
        Some(&json!({
            "changer_serial": lib_a_serial,
            "namespace": ns_a,
            "name": "lib-a"
        })),
    )
    .await;
    assert_eq!(st, 202, "{body}");
    wait_onboard_online(addr, op_a).await;

    // Hot-plug Library B with 2 FC multipath target ports into the live cluster!
    let lib_b_serial = format!("LIBB-{suffix}");
    let lib_b = SimLibrary::with_serials(
        lib_b_serial.clone(),
        vec![format!("DRVB1-{suffix}"), format!("DRVB2-{suffix}")],
        3,
        1,
    );
    lib_b.enable_changer_pr();
    let port1 = "0x500507630f001111";
    let port2 = "0x500507630f002222";
    attach_sim_library(&topology, &lib_b, 30, &[Some(port1), Some(port2)]);

    // Discovery sees Library B as multipath-ambiguous and excludes Library A.
    let (st, disc) = http_request(addr, "GET", "/admin/libraries/discover", &[], None).await;
    assert_eq!(st, 200);
    let cand_b = disc["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["changer_serial"] == lib_b_serial)
        .expect("Library B discovered");
    assert_eq!(cand_b["eligible"], false);
    assert!(
        cand_b["blocking_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "changer_multipath_ambiguous")
    );

    // Onboard Library B WITHOUT changer_target_port -> 412, zero FDB writes.
    let op_b_fail = Uuid::new_v4();
    let ns_b = Uuid::new_v4();
    let (st, fail_body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{op_b_fail}"),
        &[],
        Some(&json!({
            "changer_serial": lib_b_serial,
            "namespace": ns_b
        })),
    )
    .await;
    assert_eq!(
        st, 412,
        "expected 412 without changer_target_port: {fail_body}"
    );
    assert!(
        catalog
            .get_managed_library(&lib_b_serial)
            .await
            .unwrap()
            .is_none()
    );

    // Onboard Library B WITH changer_target_port -> 202 -> online!
    let op_b = Uuid::new_v4();
    let (st, admit_b) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/onboard/{op_b}"),
        &[],
        Some(&json!({
            "changer_serial": lib_b_serial,
            "namespace": ns_b,
            "changer_target_port": port1
        })),
    )
    .await;
    assert_eq!(st, 202, "{admit_b}");
    let online_b = wait_onboard_online(addr, op_b).await;
    assert_eq!(online_b["changer_target_port"], port1);

    // Verify BOTH Library A and Library B are online & routable on every node,
    // and Library A was never disrupted!
    for node in &cluster.nodes {
        let (st, cluster_json) = http_request(node.addr, "GET", "/cluster", &[], None).await;
        assert_eq!(st, 200);
        let libs = cluster_json["libraries"].as_array().unwrap();
        assert_eq!(
            libs.len(),
            2,
            "node {} missing libraries: {cluster_json}",
            node.id
        );
    }

    let ns_a_str = ns_a.to_string();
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

    let req_dir = std::env::temp_dir().join(format!("ltfsctl-onboard-e2e-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&req_dir).unwrap();
    let req_path = req_dir.join("onboard.json");

    // 1. Run `ltfsctl library discover --json`
    let disc_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args(["-e", &endpoint, "library", "discover", "--json"])
                .output()
                .unwrap()
        }
    })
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

    // 2. Run `ltfsctl library onboard <serial> --name ... --request <path> --json`
    let onboard_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        let lib_serial = lib_serial.clone();
        let req_path = req_path.clone();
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
                    "--request",
                    req_path.to_str().unwrap(),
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
    let saved = tape_rs::client::fdb::PreparedLibraryOnboard::load(&req_path).unwrap();
    assert_eq!(onboard_json["operation"], saved.operation().to_string());
    assert_eq!(onboard_json["namespace"], saved.namespace().to_string());
    assert_eq!(onboard_json["changer_serial"], lib_serial);
    assert_eq!(onboard_json["name"], "CLI Vault");
    assert!(
        matches!(
            onboard_json["phase"].as_str(),
            Some("onboarding" | "online")
        ),
        "unexpected phase: {onboard_json}"
    );

    // 3. Idempotent retry via `--request <path>` alone
    let retry_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        let req_path = req_path.clone();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args([
                    "-e",
                    &endpoint,
                    "library",
                    "onboard",
                    "--request",
                    req_path.to_str().unwrap(),
                    "--json",
                ])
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
    assert_eq!(retry_json["operation"], saved.operation().to_string());

    // 4. Poll `ltfsctl library onboard-status --request <path> --json` until online
    let deadline = Instant::now() + Duration::from_secs(20);
    let final_json = loop {
        let st_out = tokio::task::spawn_blocking({
            let endpoint = endpoint.clone();
            let req_path = req_path.clone();
            move || {
                std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                    .args([
                        "-e",
                        &endpoint,
                        "library",
                        "onboard-status",
                        "--request",
                        req_path.to_str().unwrap(),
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

    // 5. Readable `ltfsctl library onboard-status <operation_uuid>`
    let readable_out = tokio::task::spawn_blocking({
        let endpoint = endpoint.clone();
        let op = saved.operation().to_string();
        move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
                .args(["-e", &endpoint, "library", "onboard-status", &op])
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

    std::fs::remove_dir_all(&req_dir).unwrap();
    cluster.shutdown();
}
