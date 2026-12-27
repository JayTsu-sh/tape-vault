#![cfg(feature = "onboarding-test-fixtures")]

//! 端到端模拟多节点 HTTP 候选物理带库发现测试（无需 FDB 或真实 /dev/sg*）。

use std::collections::{BTreeSet, HashMap};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tape_rs::client::Client;
use tape_rs::daemon::discovery::{
    DiscoveryFilter, NodeDeviceDiscovery, NodeDiscoveryReport, SimTopology,
};
use tape_rs::daemon::http::discover::{
    ClusterDiscoveryResponse, DiscoverConfig, aggregate_cluster_discovery, discover_router,
};
use tape_rs::error::Result;
use tape_rs::scsi::cdb::opcode;
use tape_rs::scsi::onboarding_test_fixture::{Fault, FaultAction, SimLibrary};
use tape_rs::scsi::reservation::{self, ReservationKey};

fn bind_peer() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

// Hand the bound socket directly to the router. Rebinding a saved port races
// other test servers and outbound connections in the same ephemeral range.
fn serve_discover(listener: TcpListener, config: DiscoverConfig) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new().spawn(move || {
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, discover_router(config))
                .await
                .unwrap();
        });
    })?;
    Ok(())
}

struct SlowDiscovery {
    delay: Duration,
}

impl NodeDeviceDiscovery for SlowDiscovery {
    fn discover(&self, _filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
        std::thread::sleep(self.delay);
        Ok(NodeDiscoveryReport::default())
    }
}

fn fetch_discover(addr: &str) -> ClusterDiscoveryResponse {
    let mut client = Client::new([addr]);
    client.retry_for = Duration::from_secs(3);
    client.io_timeout = Duration::from_secs(5);
    let value = client
        .admin_get("/admin/libraries/discover")
        .expect("GET /admin/libraries/discover 应返回 200 OK");
    serde_json::from_value(value).expect("响应应符合 ClusterDiscoveryResponse 结构")
}

fn attach_blocked_path(
    topology: &SimTopology,
    serial: Option<String>,
    port: Option<&str>,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    topology.attach_custom(1, "/dev/sg0", serial, port, move || {
        started_tx.send(()).unwrap();
        let _ = release_rx.lock().unwrap().recv();
        Err(tape_rs::error::TapeError::NotReady("模拟路径不可用".into()))
    });
    (started_rx, release_tx)
}

fn discover_with_blocked_path(
    topology: &SimTopology,
    started_rx: mpsc::Receiver<()>,
    release_tx: mpsc::Sender<()>,
) -> NodeDiscoveryReport {
    let (report_tx, report_rx) = mpsc::channel();
    let discovery = topology.discovery_for(1);
    let budget = Duration::from_secs(1);
    let worker = std::thread::spawn(move || {
        let report = discovery.discover_until(&DiscoveryFilter::default(), Instant::now() + budget);
        report_tx.send(report).unwrap();
    });
    let started = started_rx.recv_timeout(Duration::from_secs(2));
    let report = report_rx.recv_timeout(Duration::from_secs(2));
    let _ = release_tx.send(());
    worker.join().unwrap();

    started.expect("先开始探测故障路径");
    report.expect("故障路径仍阻塞时应返回健康设备").unwrap()
}

#[test]
fn node_discovery_reports_healthy_devices_while_an_earlier_path_is_blocked() {
    let library = SimLibrary::with_serials("CH-HEALTHY", vec!["DR-HEALTHY".into()], 4, 1);
    library.enable_changer_pr();
    let topology = SimTopology::new();
    let (started, release) = attach_blocked_path(&topology, None, None);
    topology.attach_changer(1, "/dev/sg1", &library, 1, None);
    topology.attach_drive(1, "/dev/sg2", &library, 0, 1, None);

    let report = discover_with_blocked_path(&topology, started, release);
    assert_eq!(report.changers.len(), 1);
    assert_eq!(report.changers[0].serial, "CH-HEALTHY");
    assert_eq!(report.changers[0].dvcid_drive_serials, ["DR-HEALTHY"]);
    assert!(report.changers[0].pr.is_clear());
    assert_eq!(report.drives.len(), 1);
    assert_eq!(report.drives[0].serial, "DR-HEALTHY");
    assert!(report.drives[0].pr.is_clear());
    assert_eq!(report.unresolved_devices.len(), 1);
    assert_eq!(report.unresolved_devices[0].device_path, "/dev/sg0");
}

#[test]
fn timed_out_confirmed_fc_alias_remains_visible_and_blocks_onboarding() {
    const PRIMARY_PORT: &str = "0x500507630f001111";
    const ALTERNATE_PORT: &str = "0x500507630f002222";
    let library = SimLibrary::with_serials("CH-FC", vec!["DR-FC".into()], 4, 1);
    library.enable_changer_pr();
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg1", &library, 1, Some(PRIMARY_PORT));
    let (started, release) =
        attach_blocked_path(&topology, Some("CH-FC".into()), Some(ALTERNATE_PORT));
    topology.attach_drive(1, "/dev/sg2", &library, 0, 1, None);

    let report = discover_with_blocked_path(&topology, started, release);
    let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
    let candidate = &result.candidates[0];
    assert_eq!(candidate.changer_serial, "CH-FC");
    assert_eq!(candidate.drive_serials, ["DR-FC"]);
    let alternate = candidate.nodes[0]
        .changer_path_details
        .iter()
        .find(|path| path.fc_target_port.as_deref() == Some(ALTERNATE_PORT))
        .expect("已核实归属的备用路径应保留在候选库报告中");
    assert!(alternate.dvcid_error.is_some());
    assert!(!alternate.dvcid_unavailable);
    assert!(alternate.pr.as_ref().unwrap().error.is_some());
    assert!(!alternate.pr_unavailable);
    assert!(!candidate.eligible);
    #[cfg(feature = "fdb")]
    assert!(tape_rs::daemon::http::onboard::validate_preflight(&result, "CH-FC", None).is_err());
}

use tape_rs::scsi::device::ScsiResult;
use tape_rs::scsi::onboarding_test_fixture::SimTransport;
use tape_rs::scsi::transport::ScsiTransport;

struct BlockedDiscoveryRead {
    inner: SimTransport,
    opcode: u8,
    service_action: Option<u8>,
    started: mpsc::Sender<()>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl ScsiTransport for BlockedDiscoveryRead {
    fn identity(&self) -> &str {
        self.inner.identity()
    }

    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        if cdb[0] == self.opcode
            && self
                .service_action
                .is_none_or(|action| cdb[1] & 0x1f == action)
        {
            self.started.send(()).unwrap();
            let _ = self.release.lock().unwrap().recv();
        }
        self.inner.execute_read(cdb, data, timeout_ms)
    }

    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
        panic!("发现只允许读取")
    }

    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        panic!("发现只允许读取")
    }
}

#[test]
fn alternate_fc_path_confirmed_during_scan_blocks_onboarding_after_pr_timeout() {
    const PRIMARY_PORT: &str = "0x500507630f001111";
    const ALTERNATE_PORT: &str = "0x500507630f002222";
    let library = SimLibrary::with_serials("CH-COLD-FC", vec!["DR-COLD-FC".into()], 4, 1);
    library.enable_changer_pr();
    library.set_changer_pr_nexus(1, 0x5000000000000001, 1);
    library.set_drive_pr_nexus(0, 1, 0x5000000000000001, 2);
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg1", &library, 1, Some(PRIMARY_PORT));
    topology.attach_drive(1, "/dev/sg2", &library, 0, 1, Some(PRIMARY_PORT));
    #[cfg(feature = "fdb")]
    {
        let report = topology
            .discovery_for(1)
            .discover(&DiscoveryFilter::default())
            .unwrap();
        let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
        tape_rs::daemon::http::onboard::validate_preflight(&result, "CH-COLD-FC", None).unwrap();
    }

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    topology.attach_custom(1, "/dev/sg0", None, Some(ALTERNATE_PORT), move || {
        Ok(Box::new(BlockedDiscoveryRead {
            inner: library.changer_as(2),
            opcode: opcode::PERSISTENT_RESERVE_IN,
            service_action: None,
            started: started_tx.clone(),
            release: Arc::clone(&release_rx),
        }))
    });

    let report = discover_with_blocked_path(&topology, started_rx, release_tx);
    let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
    let candidate = &result.candidates[0];
    assert_eq!(candidate.changer_serial, "CH-COLD-FC");
    let alternate = candidate.nodes[0]
        .changer_path_details
        .iter()
        .find(|path| path.fc_target_port.as_deref() == Some(ALTERNATE_PORT))
        .expect("PR 探测超时应保留本轮实时确认的 FC 备用路径");
    assert!(alternate.dvcid_error.is_some());
    assert!(!alternate.dvcid_unavailable);
    assert!(alternate.pr.as_ref().unwrap().error.is_some());
    assert!(!alternate.pr_unavailable);
    #[cfg(feature = "fdb")]
    assert!(
        tape_rs::daemon::http::onboard::validate_preflight(&result, "CH-COLD-FC", None).is_err()
    );
}

#[cfg(feature = "fdb")]
#[test]
fn out_of_range_dvcid_does_not_attribute_external_pr_to_the_library() {
    use tape_rs::daemon::http::onboard::validate_preflight;
    use tape_rs::scsi::device::ScsiResult;
    use tape_rs::scsi::onboarding_test_fixture::{DT_START, SimTransport};
    use tape_rs::scsi::transport::ScsiTransport;

    struct InconsistentAddressMap(SimTransport);

    impl ScsiTransport for InconsistentAddressMap {
        fn identity(&self) -> &str {
            self.0.identity()
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
            let result = self.0.execute_read(cdb, data, timeout_ms)?;
            if cdb[0] == opcode::MODE_SENSE_10 && cdb[2] & 0x3f == 0x1d {
                // The raw element report still contains both descriptors. The
                // declared DTE range now covers only the second one.
                assert_eq!(&data[22..24], &DT_START.to_be_bytes());
                data[22..24].copy_from_slice(&(DT_START + 1).to_be_bytes());
            }
            Ok(result)
        }

        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("发现只允许读取")
        }

        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("发现只允许读取")
        }
    }

    let library = SimLibrary::with_serials(
        "CH-DTE-MAP",
        vec!["DR-OUT-OF-RANGE".into(), "DR-IN-RANGE".into()],
        4,
        1,
    );
    library.enable_changer_pr();
    reservation::fence(&library.drive_as(0, 99), ReservationKey::new(99, 1)).unwrap();
    let topology = SimTopology::new();
    topology.attach_drive(1, "/dev/sg1", &library, 0, 1, None);
    topology.attach_drive(1, "/dev/sg2", &library, 1, 1, None);
    topology.attach_custom(1, "/dev/sg3", None, None, move || {
        Ok(Box::new(InconsistentAddressMap(library.changer_as(1))))
    });
    let report = topology
        .discovery_for(1)
        .discover(&DiscoveryFilter::default())
        .unwrap();
    let reserved = report
        .drives
        .iter()
        .find(|d| d.serial == "DR-OUT-OF-RANGE")
        .unwrap();
    assert!(reserved.pr.pr_occupied);

    let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
    let candidate = &result.candidates[0];
    assert_eq!(candidate.drive_serials, ["DR-IN-RANGE"]);
    assert!(
        candidate.nodes[0].changer_path_details[0]
            .dvcid_error
            .is_some()
    );
    let failure = validate_preflight(&result, "CH-DTE-MAP", None).unwrap_err();
    assert_eq!(failure.status.as_u16(), 412);
    assert_eq!(failure.error, "preflight_failed");
}

#[test]
fn multi_node_full_discovery_excludes_managed_library_and_stays_readonly() {
    let managed_lib = SimLibrary::with_serials("CH-MGD", vec!["DR-M1".into()], 4, 1);
    let candidate_lib =
        SimLibrary::with_serials("CH-NEW", vec!["DR-N1".into(), "DR-N2".into()], 4, 1);
    candidate_lib.enable_changer_pr();

    let topo = SimTopology::new();
    for (node_id, initiator) in [(1u64, 1u32), (2u64, 2u32)] {
        topo.attach_changer(node_id, "/dev/sg0", &managed_lib, initiator, None);
        topo.attach_drive(node_id, "/dev/sg1", &managed_lib, 0, initiator, None);
        topo.attach_changer(
            node_id,
            "/dev/sg2",
            &candidate_lib,
            initiator,
            Some("0x500507630f001111"),
        );
        topo.attach_drive(node_id, "/dev/sg3", &candidate_lib, 0, initiator, None);
        topo.attach_drive(node_id, "/dev/sg4", &candidate_lib, 1, initiator, None);
    }

    let (addr1_listener, addr1) = bind_peer();
    let (addr2_listener, addr2) = bind_peer();
    let peers: HashMap<u64, String> = [(1, addr1.clone()), (2, addr2.clone())]
        .into_iter()
        .collect();
    let managed: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync> = Arc::new(|| {
        ["CH-MGD".to_owned(), "DR-M1".to_owned()]
            .into_iter()
            .collect()
    });

    serve_discover(
        addr1_listener,
        DiscoverConfig::new(
            1,
            peers.clone(),
            Arc::new(topo.discovery_for(1)),
            Arc::clone(&managed),
        ),
    )
    .unwrap();
    serve_discover(
        addr2_listener,
        DiscoverConfig::new(2, peers, Arc::new(topo.discovery_for(2)), managed),
    )
    .unwrap();

    let res = fetch_discover(&addr1);
    assert_eq!(res.scanned_nodes, vec![1, 2]);
    assert!(res.node_errors.is_empty());
    assert_eq!(res.candidates.len(), 1);

    let cand = &res.candidates[0];
    assert_eq!(cand.changer_serial, "CH-NEW");
    assert_eq!(cand.drive_serials, vec!["DR-N1", "DR-N2"]);
    assert_eq!(cand.changer_target_ports, vec!["0x500507630f001111"]);
    assert!(cand.eligible, "blocking: {:?}", cand.blocking_reasons);
    assert_eq!(cand.nodes.len(), 2);
    assert!(cand.nodes.iter().all(|n| n.changer_visible));
    assert!(cand.pr_status.iter().all(|p| p.visible && !p.pr_occupied));

    // 只读不变量：禁止出现 PERSISTENT RESERVE OUT (0x5F) 或 MOVE MEDIUM (0xA5)
    for (_, path, opcode) in topo.command_log() {
        assert_ne!(opcode, 0x5F, "发现路径禁止发出 PR OUT");
        assert_ne!(opcode, 0xA5, "发现路径禁止发出 MOVE MEDIUM");
        assert_ne!(path, "/dev/sg0", "已纳管机械手不得被探测");
        assert_ne!(path, "/dev/sg1", "已纳管驱动器不得被探测");
    }
}

#[test]
fn partial_visibility_across_nodes_aggregates_matrix_and_remains_eligible() {
    let lib = SimLibrary::with_serials("CH-PART", vec!["DR-P1".into(), "DR-P2".into()], 4, 1);
    lib.enable_changer_pr();
    let topo = SimTopology::new();
    topo.attach_changer(1, "/dev/sg1", &lib, 1, Some("0x500507630f002222"));
    topo.attach_drive(1, "/dev/sg2", &lib, 0, 1, None);
    topo.attach_drive(2, "/dev/sg5", &lib, 1, 2, None);

    let (addr1_listener, addr1) = bind_peer();
    let (addr2_listener, addr2) = bind_peer();
    let peers: HashMap<u64, String> = [(1, addr1.clone()), (2, addr2.clone())]
        .into_iter()
        .collect();
    let empty_managed: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync> = Arc::new(BTreeSet::new);

    serve_discover(
        addr1_listener,
        DiscoverConfig::new(
            1,
            peers.clone(),
            Arc::new(topo.discovery_for(1)),
            Arc::clone(&empty_managed),
        ),
    )
    .unwrap();
    serve_discover(
        addr2_listener,
        DiscoverConfig::new(2, peers, Arc::new(topo.discovery_for(2)), empty_managed),
    )
    .unwrap();

    let res = fetch_discover(&addr1);
    assert_eq!(res.candidates.len(), 1);
    let cand = &res.candidates[0];
    assert!(cand.eligible, "blocking: {:?}", cand.blocking_reasons);
    assert_eq!(cand.nodes.len(), 2);
    assert!(cand.nodes[0].changer_visible);
    assert_eq!(cand.nodes[0].visible_drives, vec!["DR-P1"]);
    assert_eq!(cand.nodes[0].missing_drives, vec!["DR-P2"]);
    assert!(!cand.nodes[1].changer_visible);
    assert_eq!(cand.nodes[1].visible_drives, vec!["DR-P2"]);
    assert_eq!(cand.nodes[1].missing_drives, vec!["DR-P1"]);
}

#[test]
fn degrades_to_200_with_node_errors_when_peers_are_down_busy_or_time_out() {
    let lib = SimLibrary::with_serials("CH-DEG", vec!["DR-D1".into()], 2, 1);
    lib.enable_changer_pr();
    let topo = SimTopology::new();
    topo.attach_changer(1, "/dev/sg1", &lib, 1, None);
    topo.attach_drive(1, "/dev/sg2", &lib, 0, 1, None);

    let (addr1_listener, addr1) = bind_peer();
    // Reserve a port without listening so connections are refused.
    let dead = tokio::net::TcpSocket::new_v4().unwrap();
    dead.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let dead_addr = dead.local_addr().unwrap().to_string();
    let (slow_addr_listener, slow_addr) = bind_peer();
    let (busy_addr_listener, busy_addr) = bind_peer();
    let peers: HashMap<u64, String> = [
        (1, addr1.clone()),
        (2, dead_addr.clone()),
        (3, slow_addr.clone()),
        (4, busy_addr.clone()),
    ]
    .into_iter()
    .collect();
    let empty_managed: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync> = Arc::new(BTreeSet::new);

    let mut cfg1 = DiscoverConfig::new(
        1,
        peers.clone(),
        Arc::new(topo.discovery_for(1)),
        Arc::clone(&empty_managed),
    );
    cfg1.node_timeout = Duration::from_millis(200);
    serve_discover(addr1_listener, cfg1).unwrap();

    let mut cfg3 = DiscoverConfig::new(
        3,
        peers.clone(),
        Arc::new(SlowDiscovery {
            delay: Duration::from_secs(2),
        }),
        Arc::clone(&empty_managed),
    );
    cfg3.node_timeout = Duration::from_secs(5);
    serve_discover(slow_addr_listener, cfg3).unwrap();

    let busy = DiscoverConfig::new(4, peers, Arc::new(topo.discovery_for(4)), empty_managed);
    let _occupied = busy
        .local_scans
        .clone()
        .try_acquire_many_owned(busy.local_scans.available_permits().try_into().unwrap())
        .unwrap();
    serve_discover(busy_addr_listener, busy).unwrap();

    let res = fetch_discover(&addr1);
    assert_eq!(res.scanned_nodes, vec![1]);
    assert_eq!(res.candidates.len(), 1);
    assert_eq!(res.candidates[0].changer_serial, "CH-DEG");
    assert!(res.candidates[0].eligible);

    assert_eq!(res.node_errors.len(), 3);
    assert_eq!(res.node_errors[0].node_id, 2);
    assert_eq!(res.node_errors[0].code, "connect_failed");
    assert_eq!(res.node_errors[1].node_id, 3);
    assert_eq!(res.node_errors[1].code, "timeout");
    assert_eq!(res.node_errors[2].node_id, 4);
    assert_eq!(res.node_errors[2].code, "busy");
}

#[test]
fn local_catalog_failure_disables_admission_but_keeps_peer_and_sysfs_results() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tape_rs::daemon::discovery::VisibleChangerPath;

    struct LocalVisibility;
    impl NodeDeviceDiscovery for LocalVisibility {
        fn discover(&self, _: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
            Ok(NodeDiscoveryReport::default())
        }

        fn visible_changers(&self, _: std::time::Instant) -> Result<Vec<VisibleChangerPath>> {
            Ok(vec![VisibleChangerPath {
                device_path: "/dev/sg1".into(),
                serial: Some("CH-MANAGED-LOCAL".into()),
                serial_conflict: false,
                serial_invalidated: false,
                identity: None,
                vendor: "IBM".into(),
                product: "3573-TL".into(),
                fc_target_port: None,
                lun: Some(1),
            }])
        }
    }

    let (local_listener, local_addr) = bind_peer();
    let (peer_listener, peer_addr) = bind_peer();
    let peers = HashMap::from([(1, local_addr.clone()), (2, peer_addr)]);
    let topology = SimTopology::new();
    let lib = SimLibrary::with_serials("CH-PEER", vec!["DR-PEER".into()], 2, 1);
    lib.enable_changer_pr();
    topology.attach_changer(2, "/dev/sg1", &lib, 1, None);
    topology.attach_drive(2, "/dev/sg2", &lib, 0, 1, None);
    serve_discover(
        peer_listener,
        DiscoverConfig::new(
            2,
            peers.clone(),
            Arc::new(topology.discovery_for(2)),
            Arc::new(BTreeSet::new),
        ),
    )
    .unwrap();

    let inventory_calls = Arc::new(AtomicUsize::new(0));
    let catalog_available = Arc::new(AtomicBool::new(true));
    let local = DiscoverConfig::new(1, peers, Arc::new(LocalVisibility), Arc::new(BTreeSet::new))
        .with_authoritative_managed_serials({
            let inventory_calls = Arc::clone(&inventory_calls);
            let catalog_available = Arc::clone(&catalog_available);
            Arc::new(move || {
                inventory_calls.fetch_add(1, Ordering::Relaxed);
                let available = catalog_available.load(Ordering::Relaxed);
                Box::pin(async move {
                    if available {
                        Ok(BTreeSet::from(["CH-MANAGED-LOCAL".into()]))
                    } else {
                        Err("模拟 FDB 清单不可用".into())
                    }
                })
            })
        });
    let occupied = local
        .local_scans
        .clone()
        .try_acquire_many_owned(local.local_scans.available_permits().try_into().unwrap())
        .unwrap();
    serve_discover(local_listener, local).unwrap();

    let overloaded = fetch_discover(&local_addr);
    assert_eq!(inventory_calls.load(Ordering::Relaxed), 0);
    assert_eq!(overloaded.scanned_nodes, [2]);
    assert_eq!(overloaded.node_errors.len(), 1);
    assert_eq!(overloaded.node_errors[0].node_id, 1);
    assert_eq!(overloaded.node_errors[0].code, "busy");
    assert_eq!(overloaded.visible_changers.len(), 1);
    let visible = &overloaded.visible_changers[0];
    assert_eq!(visible.changer_serial.as_deref(), Some("CH-MANAGED-LOCAL"));
    assert_eq!(visible.managed, None);
    assert_eq!(visible.paths[&1][0].device_path, "/dev/sg1");
    assert_eq!(overloaded.candidates.len(), 1);
    assert_eq!(overloaded.candidates[0].changer_serial, "CH-PEER");
    assert!(!overloaded.candidates[0].eligible);
    assert!(overloaded.onboard_targets.is_empty());

    drop(occupied);
    let resumed = fetch_discover(&local_addr);
    assert_eq!(inventory_calls.load(Ordering::Relaxed), 1);
    assert!(resumed.node_errors.is_empty());
    assert_eq!(resumed.visible_changers[0].managed, Some(true));
    assert!(resumed.candidates[0].eligible);

    catalog_available.store(false, Ordering::Relaxed);
    let failed = fetch_discover(&local_addr);
    assert_eq!(failed.scanned_nodes, [2]);
    assert_eq!(failed.node_errors[0].code, "catalog_unavailable");
    assert_eq!(failed.visible_changers[0].managed, None);
    assert!(!failed.candidates[0].eligible);
    assert!(
        failed.candidates[0]
            .blocking_reasons
            .iter()
            .any(|reason| reason.code == "catalog_unavailable")
    );
    assert!(failed.onboard_targets.is_empty());
}

#[test]
fn discovery_requires_equivalent_fc_evidence_before_disregarding_peer_read_failures() {
    let port = "0x500507630f001111";
    for (other_port, pr_commands_before_failure, extra_drive, eligible, expected_blocker) in [
        (port, 0, false, true, None),
        ("0x500507630f003333", 0, false, false, Some("dvcid_failed")),
        (port, 1, false, false, Some("pr_probe_error")),
        (port, 0, true, false, Some("dvcid_failed")),
    ] {
        let library = SimLibrary::with_serials("CH-READ-FAIL", vec!["DR-READ-FAIL".into()], 2, 1);
        library.enable_changer_pr();
        let topology = SimTopology::new();
        topology.attach_changer(1, "/dev/sg1", &library, 1, Some(port));
        topology.attach_drive(1, "/dev/sg2", &library, 0, 1, None);
        library.set_changer_pr_nexus(101, 0x5000000000000001, 2);
        topology.attach_changer(1, "/dev/sg4", &library, 101, Some("0x500507630f002222"));
        let peer_library = if extra_drive {
            let peer = SimLibrary::with_serials(
                "CH-READ-FAIL",
                vec!["DR-READ-FAIL".into(), "DR-EXTRA".into()],
                2,
                1,
            );
            peer.enable_changer_pr();
            peer
        } else {
            library
        };
        if other_port != port {
            peer_library.set_changer_pr_nexus(2, 0x5000000000000002, 3);
        }
        topology.attach_custom(2, "/dev/sg3", None, Some(other_port), move || {
            let changer = peer_library.changer_as(2);
            for (opcode, after) in [
                (opcode::READ_ELEMENT_STATUS, 0),
                (opcode::PERSISTENT_RESERVE_IN, pr_commands_before_failure),
            ] {
                changer.inject(Fault {
                    opcode,
                    action: FaultAction::HostError(3),
                    after,
                    remaining: 0,
                });
            }
            Ok(Box::new(changer))
        });
        let (one, first) = bind_peer();
        let (two, second) = bind_peer();
        let peers = HashMap::from([(1, first), (2, second)]);
        for (node, listener) in [(1, one), (2, two)] {
            serve_discover(
                listener,
                DiscoverConfig::new(
                    node,
                    peers.clone(),
                    Arc::new(topology.discovery_for(node)),
                    Arc::new(BTreeSet::new),
                ),
            )
            .unwrap();
        }

        let result = fetch_discover(&peers[&1]);
        let candidate = &result.candidates[0];
        assert_eq!(candidate.changer_serial, "CH-READ-FAIL");
        assert_eq!(candidate.drive_serials, ["DR-READ-FAIL"]);
        assert_eq!(
            candidate.eligible, eligible,
            "{:?}",
            candidate.blocking_reasons
        );
        let failed_path = &candidate.nodes[1].changer_path_details[0];
        assert!(failed_path.dvcid_error.is_some());
        assert_eq!(
            failed_path.observed_drive_count,
            Some(if extra_drive { 2 } else { 1 })
        );
        assert!(failed_path.pr.as_ref().unwrap().error.is_some());
        if let Some(code) = expected_blocker {
            assert!(
                candidate
                    .blocking_reasons
                    .iter()
                    .any(|reason| reason.code == code)
            );
        }

        #[cfg(feature = "fdb")]
        {
            use tape_rs::daemon::http::onboard::validate_preflight;
            let preflight = validate_preflight(&result, &candidate.changer_serial, None);
            if eligible {
                assert_eq!(
                    preflight.unwrap().changer_target_port.as_deref(),
                    Some(port)
                );
            } else {
                assert!(preflight.is_err());
            }
        }
    }
}

#[test]
fn detects_external_pr_occupancy_with_distinct_fc_ports_over_http() {
    let lib = SimLibrary::with_serials("CH-PR", vec!["DR-PR1".into()], 2, 1);
    lib.enable_changer_pr();
    // 外部应用（initiator 99）在驱动器上持有 PR 预留
    let ext_drive = lib.drive_as(0, 99);
    let ext_key = ReservationKey::new(9, 1);
    reservation::fence(&ext_drive, ext_key).unwrap();

    let topo = SimTopology::new();
    topo.attach_changer(1, "/dev/sg1", &lib, 1, Some("0x500507630f00aaaa"));
    lib.set_changer_pr_nexus(101, 0x5000000000000001, 2);
    topo.attach_changer(1, "/dev/sg2", &lib, 101, Some("0x500507630f00bbbb"));
    topo.attach_drive(1, "/dev/sg3", &lib, 0, 1, None);

    let (addr1_listener, addr1) = bind_peer();
    let peers: HashMap<u64, String> = [(1, addr1.clone())].into_iter().collect();
    let empty_managed: Arc<dyn Fn() -> BTreeSet<String> + Send + Sync> = Arc::new(BTreeSet::new);

    serve_discover(
        addr1_listener,
        DiscoverConfig::new(1, peers, Arc::new(topo.discovery_for(1)), empty_managed),
    )
    .unwrap();

    let res = fetch_discover(&addr1);
    assert_eq!(res.candidates.len(), 1);
    let cand = &res.candidates[0];
    assert!(!cand.eligible);
    assert_eq!(
        cand.changer_target_ports,
        vec!["0x500507630f00aaaa", "0x500507630f00bbbb"]
    );
    let drive_pr = cand
        .pr_status
        .iter()
        .find(|p| p.serial == "DR-PR1")
        .expect("应包含 DR-PR1 的 PR 状态");
    assert!(drive_pr.pr_occupied);
    assert!(drive_pr.holder_key.is_some());

    let codes: Vec<&str> = cand
        .blocking_reasons
        .iter()
        .map(|r| r.code.as_str())
        .collect();
    assert!(codes.contains(&"pr_occupied"), "codes: {codes:?}");
    assert!(
        !codes.contains(&"changer_multipath_ambiguous"),
        "codes: {codes:?}"
    );
}

#[test]
fn discovery_address_stays_reserved_until_server_start() {
    let (_listener, addr) = bind_peer();
    assert_eq!(
        TcpListener::bind(&addr).unwrap_err().kind(),
        std::io::ErrorKind::AddrInUse
    );
}

#[test]
fn visible_changers_are_reported_without_becoming_onboard_candidates() {
    use std::{
        collections::BTreeMap,
        sync::{Mutex, mpsc},
    };
    use tape_rs::daemon::discovery::{ChangerSerialHints, SgPathIdentity, VisibleChangerPath};

    struct SysfsOnlyDiscovery {
        paths: Vec<VisibleChangerPath>,
        active_hints: ChangerSerialHints,
        probe_fails: bool,
        visibility_started: mpsc::Sender<()>,
        wait_visibility: Mutex<mpsc::Receiver<()>>,
    }

    impl NodeDeviceDiscovery for SysfsOnlyDiscovery {
        fn discover(&self, _: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
            if self.probe_fails {
                return Err(tape_rs::error::TapeError::NotReady("主动探测不可用".into()));
            }
            self.wait_visibility
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| tape_rs::error::TapeError::NotReady("sysfs 未并行启动".into()))?;
            Ok(NodeDiscoveryReport::default())
        }

        fn changer_serial_hints(&self) -> ChangerSerialHints {
            self.active_hints.clone()
        }

        fn visible_changers(&self, _: std::time::Instant) -> Result<Vec<VisibleChangerPath>> {
            self.visibility_started.send(()).unwrap();
            Ok(self.paths.clone())
        }
    }

    let (listener1, addr1) = bind_peer();
    let (listener2, addr2) = bind_peer();
    let peers = [(1, addr1.clone()), (2, addr2)]
        .into_iter()
        .collect::<HashMap<_, _>>();
    for (node, listener, quantum_path) in [(1, listener1, "/dev/sg7"), (2, listener2, "/dev/sg3")] {
        let managed_port = "0x5000e1117018605d";
        let managed_identity: SgPathIdentity = serde_json::from_value(serde_json::json!({
            "device": "/sys/devices/host15/rport-15:0-1/15:0:1:1",
            "sysfs_inode": node,
            "wwpn": {"Ok": managed_port},
            "peripheral_type": 8
        }))
        .unwrap();
        let report = vec![
            VisibleChangerPath {
                device_path: "/dev/sg5".into(),
                serial: None,
                serial_conflict: false,
                serial_invalidated: false,
                identity: Some(managed_identity.clone()),
                vendor: "IBM".into(),
                product: "3573-TL".into(),
                fc_target_port: Some(managed_port.into()),
                lun: Some(1),
            },
            VisibleChangerPath {
                device_path: "/dev/sg9".into(),
                serial: Some("IBM-NEW".into()),
                serial_conflict: false,
                serial_invalidated: false,
                identity: None,
                vendor: "IBM".into(),
                product: "3573-TL".into(),
                fc_target_port: None,
                lun: Some(1),
            },
            VisibleChangerPath {
                device_path: quantum_path.into(),
                serial: None,
                serial_conflict: false,
                serial_invalidated: false,
                identity: None,
                vendor: "QUANTUM".into(),
                product: "Scalar i3-i6".into(),
                fc_target_port: Some("0x500308c4431f5001".into()),
                lun: Some(1),
            },
        ];
        let (visibility_started, wait_visibility) = mpsc::channel();
        serve_discover(
            listener,
            DiscoverConfig::new(
                node,
                peers.clone(),
                Arc::new(SysfsOnlyDiscovery {
                    paths: report,
                    active_hints: BTreeMap::from([(
                        "/dev/sg5".to_owned(),
                        (managed_identity, Some("IBM-MANAGED".into())),
                    )]),
                    probe_fails: node == 2,
                    visibility_started,
                    wait_visibility: Mutex::new(wait_visibility),
                }),
                Arc::new(|| ["IBM-MANAGED".to_owned()].into_iter().collect()),
            ),
        )
        .unwrap();
    }

    let response = fetch_discover(&addr1);
    assert_eq!(response.scanned_nodes, vec![1]);
    assert!(response.candidates.is_empty());
    assert_eq!(response.node_errors.len(), 1);
    assert_eq!(response.node_errors[0].node_id, 2);
    assert_eq!(response.visible_changers.len(), 3);
    let known = &response.visible_changers[0];
    assert_eq!(known.changer_serial.as_deref(), Some("IBM-MANAGED"));
    assert_eq!(known.managed, Some(true));
    assert_eq!(known.paths.len(), 2);
    assert_eq!(response.visible_changers[1].managed, Some(false));
    #[cfg(feature = "fdb")]
    {
        use tape_rs::daemon::http::onboard::validate_preflight;

        let failure = validate_preflight(&response, "IBM-NEW", None).unwrap_err();
        assert_eq!(failure.blocking_reasons[0].code, "changer_not_found");
        let failure = validate_preflight(&response, "0x500308c4431f5001", None).unwrap_err();
        assert_eq!(failure.blocking_reasons[0].code, "changer_not_found");
    }
    let quantum = &response.visible_changers[2];
    assert_eq!(quantum.product, "Scalar i3-i6");
    assert_eq!(quantum.changer_serial, None);
    assert_eq!(quantum.managed, None);
    assert_eq!(quantum.paths[&1][0].device_path, "/dev/sg7");
    assert_eq!(quantum.paths[&2][0].device_path, "/dev/sg3");

    let table = std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args(["-e", &addr1, "library", "discover"])
        .output()
        .unwrap();
    assert!(table.status.success(), "{:?}", table);
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(
        table
            .lines()
            .any(|row| row.contains("IBM-MANAGED") && row.contains("已纳管"))
    );
    assert!(
        table
            .lines()
            .any(|row| row.contains("IBM-NEW") && row.contains("待验证"))
    );
    let quantum_rows: Vec<_> = table
        .lines()
        .filter(|row| row.contains("Scalar i3-i6"))
        .collect();
    assert_eq!(quantum_rows.len(), 1, "{table}");
    for cell in [
        "未知",
        "待验证",
        "1:/dev/sg7",
        "2:/dev/sg3",
        "0x500308c4431f5001/1",
    ] {
        assert!(quantum_rows[0].contains(cell), "{table}");
    }
}

#[cfg(feature = "fdb")]
#[test]
fn discover_hands_quantum_identity_and_port_to_onboard_until_externally_reserved() {
    use tape_rs::daemon::http::onboard::validate_preflight;
    use tape_rs::scsi::onboarding_test_fixture::{Fault, FaultAction, SimCartridge};

    const SERIAL: &str = "QUANTUMFQR2533001_LLA";
    const PORT: &str = "0x500308c4431f5001";
    const PORT_WITHOUT_NEXUS: &str = "0x500308c4431f5000";
    struct QuantumDiscovery(Arc<dyn NodeDeviceDiscovery>);
    impl NodeDeviceDiscovery for QuantumDiscovery {
        fn discover(&self, filter: &DiscoveryFilter) -> Result<NodeDiscoveryReport> {
            let mut report = self.0.discover(filter)?;
            for changer in &mut report.changers {
                changer.vendor = "QUANTUM".into();
                changer.product = "Scalar i3-i6".into();
                changer.revision = "351G".into();
                for path in &mut changer.paths {
                    if path.fc_target_port.as_deref() == Some(PORT_WITHOUT_NEXUS) {
                        path.fc_nexus = None;
                    }
                }
            }
            Ok(report)
        }
    }

    let lib = SimLibrary::with_serials(SERIAL, vec!["C4431F5000".into()], 4, 1);
    lib.enable_changer_pr();
    lib.insert_cartridge(SimCartridge::blank("CART01L8", 1 << 20), 0)
        .unwrap();
    lib.load_into_drive("CART01L8", 0).unwrap();
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg7", &lib, 1, Some(PORT));
    topology.attach_custom(
        1,
        "/dev/sg8",
        Some(SERIAL.into()),
        Some(PORT_WITHOUT_NEXUS),
        {
            let lib = lib.clone();
            move || {
                let changer = lib.changer_as(2);
                changer.inject(Fault {
                    opcode: opcode::MODE_SENSE_10,
                    action: FaultAction::HostError(3),
                    after: 0,
                    remaining: 0,
                });
                Ok(Box::new(changer))
            }
        },
    );
    topology.attach_drive(1, "/dev/sg6", &lib, 0, 1, None);
    let (listener, address) = bind_peer();
    serve_discover(
        listener,
        DiscoverConfig::new(
            1,
            HashMap::new(),
            Arc::new(QuantumDiscovery(Arc::new(topology.discovery_for(1)))),
            Arc::new(BTreeSet::new),
        ),
    )
    .unwrap();

    let mut client = Client::new([address.as_str()]);
    let json = client.admin_get("/admin/libraries/discover").unwrap();
    assert!(
        json["candidates"][0]["nodes"][0]["changer_path_details"][0]
            .get("loaded_drive_serials")
            .is_none()
    );
    let ready: ClusterDiscoveryResponse = serde_json::from_value(json).unwrap();
    assert!(ready.candidates[0].eligible);
    assert!(ready.candidates[0].blocking_reasons.is_empty());
    assert!(
        ready.candidates[0].nodes[0]
            .changer_path_details
            .iter()
            .any(|path| {
                path.fc_target_port.as_deref() == Some(PORT_WITHOUT_NEXUS)
                    && path.dvcid_unavailable
                    && path.dvcid_error.is_some()
            })
    );
    assert_eq!(
        ready.candidates[0].changer_target_ports,
        [PORT_WITHOUT_NEXUS, PORT]
    );
    assert_eq!(ready.onboard_targets.len(), 1, "{:?}", ready.candidates);
    let target = &ready.onboard_targets[0];
    assert_eq!(target.changer_serial, SERIAL);
    assert_eq!(target.changer_target_port.as_deref(), Some(PORT));
    let preflight = validate_preflight(&ready, &target.changer_serial, None).unwrap();
    assert_eq!(preflight.changer_target_port.as_deref(), Some(PORT));
    assert_eq!(preflight.drive_serials, ["C4431F5000"]);
    assert_eq!(lib.loaded_barcode(0).as_deref(), Some("CART01L8"));

    let external_changer = lib.changer_as(99);
    reservation::fence(&external_changer, ReservationKey::new(99, 1)).unwrap();
    let blocked = fetch_discover(&address);
    assert!(blocked.onboard_targets.is_empty());
    let rejection = validate_preflight(&blocked, SERIAL, None).unwrap_err();
    assert_eq!(rejection.status.as_u16(), 409);
    assert_eq!(rejection.error, "pr_occupied");
    let candidate = &blocked.candidates[0];
    assert_eq!(candidate.changer_serial, SERIAL);
    assert!(
        candidate
            .blocking_reasons
            .iter()
            .any(|reason| reason.code == "pr_occupied")
    );
    assert!(
        candidate
            .pr_status
            .iter()
            .any(|pr| pr.serial == SERIAL && pr.holder_key.is_some() && pr.holder_type == Some(3))
    );
    assert!(topology.command_log().iter().all(|(_, _, opcode)| {
        !matches!(
            *opcode,
            opcode::PERSISTENT_RESERVE_OUT | opcode::MOVE_MEDIUM
        )
    }));
}

#[cfg(feature = "fdb")]
#[test]
fn locked_library_identity_and_pr_do_not_block_unrelated_onboarding() {
    use tape_rs::daemon::discovery::lock_local_device;
    use tape_rs::daemon::http::onboard::validate_preflight;

    let external = SimLibrary::with_serials("EXT-CH", vec!["EXT-DRV".into()], 4, 1);
    external.enable_changer_pr();
    reservation::fence(&external.changer_as(99), ReservationKey::new(99, 1)).unwrap();
    reservation::fence(&external.drive_as(0, 99), ReservationKey::new(99, 2)).unwrap();
    let free = SimLibrary::with_serials("FREE-CH", vec!["FREE-DRV".into()], 4, 1);
    free.enable_changer_pr();

    let lock_dir = std::env::temp_dir().join(format!("discover-locked-{}", uuid::Uuid::new_v4()));
    let _changer_lock = lock_local_device(
        &lock_dir,
        "EXT-CH",
        nix::fcntl::FlockArg::LockExclusiveNonblock,
    )
    .unwrap();
    let _drive_lock = lock_local_device(
        &lock_dir,
        "EXT-DRV",
        nix::fcntl::FlockArg::LockExclusiveNonblock,
    )
    .unwrap();
    let topology = SimTopology::new();
    topology.attach_custom_with_sysfs_serial(1, "/dev/sg2", "EXT-DRV".into(), None, {
        let external = external.clone();
        move || Ok(Box::new(external.drive_as(0, 1)))
    });
    topology.attach_custom_with_sysfs_serial(1, "/dev/sg3", "EXT-CH".into(), None, move || {
        Ok(Box::new(external.changer_as(1)))
    });
    topology.attach_drive(1, "/dev/sg8", &free, 0, 1, None);
    topology.attach_changer(1, "/dev/sg9", &free, 1, None);

    let node = Arc::new(topology.discovery_for(1).with_lock_dir(&lock_dir));
    let (listener, address) = bind_peer();
    serve_discover(
        listener,
        DiscoverConfig::new(1, HashMap::new(), node.clone(), Arc::new(BTreeSet::new)),
    )
    .unwrap();

    let report = fetch_discover(&address);
    let local = node.discover(&DiscoveryFilter::default()).unwrap();
    let external_drive = local.drives.iter().find(|d| d.serial == "EXT-DRV").unwrap();
    assert!(external_drive.pr.pr_occupied);
    assert_eq!(external_drive.pr.holder_type, Some(3));
    let _ = std::fs::remove_dir_all(lock_dir);
    assert!(
        report
            .unresolved_devices
            .values()
            .flatten()
            .all(|path| path.device_path != "/dev/sg2"),
        "{:?}",
        report.unresolved_devices
    );
    let free_target = validate_preflight(&report, "FREE-CH", None).unwrap();
    assert_eq!(free_target.drive_serials, ["FREE-DRV"]);
    let external_rejection = validate_preflight(&report, "EXT-CH", None).unwrap_err();
    assert_eq!(external_rejection.status.as_u16(), 409);
    assert_eq!(external_rejection.error, "pr_occupied");
    for (_, path, opcode) in topology.command_log() {
        if path == "/dev/sg2" || path == "/dev/sg3" {
            assert!(matches!(
                opcode,
                opcode::INQUIRY | opcode::PERSISTENT_RESERVE_IN
            ));
        }
    }
}

#[test]
fn cluster_keeps_peer_evidence_when_inventory_consumes_part_of_the_scan_budget() {
    let library = SimLibrary::with_serials("CH-REMOTE", vec!["DR-REMOTE".into()], 4, 1);
    library.enable_changer_pr();
    let topology = SimTopology::new();
    let (started, release) = attach_blocked_path(&topology, None, None);
    topology.attach_changer(1, "/dev/sg1", &library, 1, None);
    topology.attach_drive(1, "/dev/sg2", &library, 0, 1, None);

    let (peer_listener, peer_address) = bind_peer();
    let (local_listener, local_address) = bind_peer();
    let peers = HashMap::from([(1, peer_address), (2, local_address.clone())]);
    let mut peer = DiscoverConfig::new(
        1,
        peers.clone(),
        Arc::new(topology.discovery_for(1)),
        Arc::new(BTreeSet::new),
    )
    .with_authoritative_managed_serials(Arc::new(|| {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(450)).await;
            Ok(BTreeSet::new())
        })
    }));
    let mut local = DiscoverConfig::new(
        2,
        peers,
        Arc::new(topology.discovery_for(2)),
        Arc::new(BTreeSet::new),
    );
    peer.node_timeout = Duration::from_secs(1);
    local.node_timeout = peer.node_timeout;
    serve_discover(peer_listener, peer).unwrap();
    serve_discover(local_listener, local).unwrap();

    let report = fetch_discover(&local_address);
    let opened_slow_path = started.try_recv();
    let _ = release.send(());

    opened_slow_path.expect("远端应开始探测慢路径");
    assert!(report.node_errors.is_empty(), "{:?}", report.node_errors);
    assert_eq!(report.scanned_nodes, [1, 2]);
    assert_eq!(report.candidates[0].changer_serial, "CH-REMOTE");
    assert_eq!(report.candidates[0].drive_serials, ["DR-REMOTE"]);
    assert_eq!(report.unresolved_devices[&1][0].device_path, "/dev/sg0");
}

#[test]
fn occupied_changer_pr_survives_later_read_timeout() {
    for (blocked_opcode, service_action, holder_known) in [
        (opcode::PERSISTENT_RESERVE_IN, Some(1), false),
        (opcode::MODE_SENSE_10, None, true),
    ] {
        const SERIAL: &str = "CH-SLOW-INVENTORY-RESERVED";
        let library = SimLibrary::with_serials(SERIAL, vec!["DR-SLOW-INVENTORY".into()], 4, 1);
        library.enable_changer_pr();
        reservation::fence(&library.changer_as(99), ReservationKey::new(99, 1)).unwrap();
        let topology = SimTopology::new();
        let (started, entered) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Arc::new(Mutex::new(resume));
        topology.attach_custom(1, "/dev/sg0", None, None, move || {
            Ok(Box::new(BlockedDiscoveryRead {
                inner: library.changer_as(1),
                opcode: blocked_opcode,
                service_action,
                started: started.clone(),
                release: Arc::clone(&resume),
            }))
        });
        let report = discover_with_blocked_path(&topology, entered, release);
        let result = aggregate_cluster_discovery(vec![(1, None, report)], vec![], &BTreeSet::new());
        let candidate = &result.candidates[0];
        assert_eq!(candidate.changer_serial, SERIAL);
        assert!(!candidate.eligible);
        let pr = candidate
            .pr_status
            .iter()
            .find(|pr| pr.serial == SERIAL)
            .unwrap();
        assert!(pr.pr_occupied && !pr.keys.is_empty());
        assert_eq!(pr.holder_key.is_some(), holder_known);
        #[cfg(feature = "fdb")]
        assert_eq!(
            tape_rs::daemon::http::onboard::validate_preflight(&result, SERIAL, None)
                .unwrap_err()
                .error,
            "pr_occupied",
        );
    }
}
