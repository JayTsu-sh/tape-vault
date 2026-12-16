use super::*;
use crate::daemon::executor::{self, DeviceKind, DeviceProvider, ManagedDevice};
use crate::managed_catalog::{DeviceClaim, UnloadAdmission};
use crate::scsi::{
    reservation,
    sim::{InventoryFault, SimCartridge, SimLibrary},
};
use axum::routing::post;
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::AsyncReadExt;

#[test]
fn stale_revision_cannot_open_a_closed_station() {
    use crate::scsi::transport::ScsiTransport;
    let sim = SimLibrary::new(1, 2, 1);
    sim.enable_changer_pr();
    let device = sim.changer_as(1);
    let key = DeviceClaim { node: 1, round: 3 }.reservation();
    reservation::fence(&device, key).unwrap();
    sim.set_ie_station_open(true).unwrap();
    sim.insert_into_ie(SimCartridge::blank("TEST01L8", 1 << 20), 0)
        .unwrap();
    sim.set_ie_station_open(false).unwrap();
    let address = crate::scsi::sim::IE_START;
    let proof = crate::scsi::transport::IePickupProof {
        address,
        generation: device.ie_slot_generation(address).unwrap(),
        identity: device.element_media_identity(address).unwrap(),
    };
    let revision = device.ie_door_revision().unwrap();
    let pickup = Uuid::new_v4();
    assert!(sim.with_cartridge_mut("TEST01L8", |t| *t =
        SimCartridge::blank("TEST01L8", 1 << 20)));
    assert_eq!(device.ie_door_revision(), Some(revision));
    assert_eq!(device.ie_slot_generation(address), Some(proof.generation));
    assert!(
        device
            .open_ie_door(&[address], Some(proof), pickup, revision, key)
            .is_err()
    );
    assert!(device.ie_door_cycle(pickup).unwrap().is_none());
    assert!(device.revoke_unused_ie_door(pickup, revision, key).unwrap());
    sim.set_ie_station_open(true).unwrap();
    sim.set_ie_station_open(false).unwrap();
    let id = Uuid::new_v4();
    let scope = &[crate::scsi::sim::IE_START];
    assert!(device.open_ie_door(scope, None, id, revision, key).is_err());
    assert!(device.ie_door_cycle(id).unwrap().is_none());
    assert!(device.revoke_unused_ie_door(id, revision, key).unwrap());
    assert!(
        device
            .open_ie_door(scope, None, id, device.ie_door_revision().unwrap(), key)
            .is_err()
    );
    device
        .open_ie_door(
            scope,
            None,
            Uuid::new_v4(),
            device.ie_door_revision().unwrap(),
            key,
        )
        .unwrap();
}

struct ResumeMatrixFdb(nix::unistd::Pid);

impl Drop for ResumeMatrixFdb {
    fn drop(&mut self) {
        let _ = nix::sys::signal::kill(self.0, nix::sys::signal::Signal::SIGCONT);
    }
}

fn isolated_fdb_pid(cluster: &str) -> Option<nix::unistd::Pid> {
    let pid: i32 = std::env::var("TAPE_RS_ISOLATED_FDB_PID")
        .ok()?
        .parse()
        .unwrap();
    assert!(pid > 1 && std::path::Path::new(cluster).is_absolute());
    let args = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    let mut args = args.split(|byte| *byte == 0);
    assert!(args.next().unwrap().ends_with(b"/fdbserver"));
    assert!(
        args.collect::<Vec<_>>()
            .windows(2)
            .any(|arg| arg == [b"--cluster_file".as_slice(), cluster.as_bytes()])
    );
    assert!(
        std::fs::read_to_string(cluster)
            .unwrap()
            .split_once('@')
            .is_some_and(|(_, address)| address.starts_with("127.0.0.1:"))
    );
    Some(nix::unistd::Pid::from_raw(pid))
}

// Only the SCSI commands available on the ordinary changer transport.
struct BasicChanger(
    crate::scsi::sim::SimTransport,
    Arc<AtomicUsize>,
    Arc<AtomicBool>,
);
impl crate::scsi::transport::ScsiTransport for BasicChanger {
    fn identity(&self) -> &str {
        self.0.identity()
    }
    fn execute_no_data(
        &self,
        cdb: &[u8],
        ms: u32,
    ) -> crate::error::Result<crate::scsi::device::ScsiResult> {
        let result = self.0.execute_no_data(cdb, ms)?;
        if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM)
            && self.1.fetch_add(1, Ordering::SeqCst) == 1
        {
            // The first return took effect, but the controller reply was lost.
            return Err(crate::error::TapeError::NotReady("模拟归槽回执丢失".into()));
        }
        Ok(result)
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        buf: &mut [u8],
        ms: u32,
    ) -> crate::error::Result<crate::scsi::device::ScsiResult> {
        use crate::scsi::cdb::opcode;
        // The last pre-command map read follows a complete source observation,
        // unlike planning and periodic inventory, which finish with INQUIRY.
        if cdb.first() == Some(&opcode::MODE_SENSE_10)
            && self.2.load(Ordering::SeqCst)
            && self
                .0
                .command_log()
                .into_iter()
                .rev()
                .find(|op| matches!(*op, opcode::READ_ELEMENT_STATUS | opcode::INQUIRY))
                == Some(opcode::READ_ELEMENT_STATUS)
            && self.2.swap(false, Ordering::SeqCst)
        {
            if self.1.load(Ordering::SeqCst) == 4 {
                if let Some(pid) = isolated_fdb_pid(&std::env::var("FDB_TEST_CLUSTER").unwrap()) {
                    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP).unwrap();
                }
                use crate::scsi::sim::{Fault, FaultAction};
                // Confirmed MODE SENSE rejection followed by PR preemption.
                for (opcode, sense_key, asc, ascq) in [
                    (opcode::MODE_SENSE_10, 5, 0x24, 0),
                    (opcode::PERSISTENT_RESERVE_IN, 6, 0x2a, 3),
                ] {
                    self.0.inject(Fault {
                        opcode,
                        after: 0,
                        remaining: 1,
                        action: FaultAction::CheckCondition {
                            sense_key,
                            asc,
                            ascq,
                        },
                    });
                }
                return self.0.execute_read(cdb, buf, ms);
            }
            return Err(crate::error::TapeError::NotReady(
                "模拟发令前 MODE SENSE 失败".into(),
            ));
        }
        self.0.execute_read(cdb, buf, ms)
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        buf: &[u8],
        ms: u32,
    ) -> crate::error::Result<crate::scsi::device::ScsiResult> {
        self.0.execute_write(cdb, buf, ms)
    }
}

struct OfflineDevices<'a> {
    basic: bool,
    serial: &'a str,
    library: &'a SimLibrary,
    revoke_on_open: Option<&'a AtomicUsize>,
}

impl DeviceProvider for OfflineDevices<'_> {
    fn open_all(&self) -> crate::error::Result<Vec<ManagedDevice>> {
        if let Some(decision) = self.revoke_on_open {
            decision.store(1, Ordering::SeqCst);
        }
        Ok(vec![
            ManagedDevice {
                name: "sim:changer".into(),
                serial: self.serial.into(),
                kind: DeviceKind::Changer,
                dev: if self.basic {
                    Box::new(BasicChanger(
                        self.library.changer_as(2),
                        Default::default(),
                        Default::default(),
                    ))
                } else {
                    Box::new(self.library.changer_as(2))
                },
            },
            ManagedDevice {
                name: "sim:drive".into(),
                serial: "SIMDRV0000".into(),
                kind: DeviceKind::Drive,
                dev: Box::new(self.library.drive_as(0, 2)),
            },
        ])
    }
}

async fn query_gateway(
    socket: &FilePath,
    serial: &str,
    domain: Uuid,
    principals: &[Uuid],
) -> (StatusCode, Value) {
    let socket = UnixStream::connect(socket).await.unwrap();
    query(socket, serial, domain, principals).await
}

async fn query(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    serial: &str,
    domain: Uuid,
    principals: &[Uuid],
) -> (StatusCode, Value) {
    let mut request = hyper::Request::get(format!(
        "/libraries/{serial}/admin/shared-ie?management_domain={domain}"
    ))
    .header("host", "localhost");
    for principal in principals {
        request = request.header(PRINCIPAL, principal.to_string());
    }
    exchange(socket, request.body(Full::new(Bytes::new())).unwrap()).await
}

async fn exchange(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    request: hyper::Request<Full<Bytes>>,
) -> (StatusCode, Value) {
    let (mut sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .unwrap();
    let task = tokio::spawn(driver);
    let response = sender.send_request(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    task.abort();
    (status, value)
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，网关和授权服务仅使用本机 Unix socket"]
fn unix_gateway_requires_peer_identity_and_current_authorization() {
    run_gateway_scenario(false, None);
}

#[test]
#[ignore = "单独进程运行，需要全新隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn robot_only_roundtrip_without_controller_extensions() {
    run_gateway_scenario(true, None);
}

#[test]
#[ignore = "需要全新隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn pickup_identity_conflict_preserves_the_original_reservation() {
    run_gateway_scenario(false, Some(false));
}

#[test]
#[ignore = "需要全新隔离 FDB_TEST_CLUSTER 和 SimLibrary"]
fn pickup_identity_and_barcode_conflict_preserves_original_reservation() {
    run_gateway_scenario(false, Some(true));
}

fn run_gateway_scenario(robot_only: bool, identity_conflict: Option<bool>) {
    // All paths instantiate the same large debug-build future, even when
    // the scenario returns early. Construct it on the dedicated test thread.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(gateway_scenario(robot_only, identity_conflict));
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn gateway_scenario(robot_only: bool, identity_conflict: Option<bool>) {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let (serial, route, challenge, barriers) = native_route(&catalog).await;
    let other_serial = format!("GW-{}", Uuid::new_v4());
    let other_barriers = barriers
        .into_iter()
        .map(|mut barrier| {
            barrier["library_serial"] = json!(other_serial);
            barrier["devices"] = json!([other_serial, "SIMDRV0000"]);
            barrier
        })
        .collect::<Vec<_>>();
    let other_proof =
        crate::managed_catalog::verify_native_barriers(&other_serial, challenge, &other_barriers)
            .unwrap();
    let other_route = catalog
        .initialize_native_drive_library(Uuid::new_v4(), &other_proof)
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial.clone(), route), (other_serial.clone(), other_route)]);

    let root = std::env::temp_dir().join(format!("tapers-ie-gw-{}", Uuid::new_v4().simple()));
    std::fs::create_dir(&root).unwrap();
    let uid = std::fs::metadata(&root).unwrap().uid();
    let domain = Uuid::from_u128(0xcf3129de_60df_439e_a6ff_17cbe603e741);
    let operator = Uuid::new_v4();
    let revoked = Uuid::new_v4();
    let slow = Uuid::new_v4();
    let delayed = Arc::new(AtomicUsize::new(0));
    let delays = delayed.clone();
    let config = SharedIeGatewayConfig {
        local_root: None,
        listen: root.join("ingress"),
        gateway_uid: uid,
        authorizer: root.join("auth"),
        authorizer_uid: uid,
        management_domain: domain,
    };
    let logical = Uuid::new_v4();
    let wrong_logical = Uuid::new_v4();
    let expected_serial = serial.clone();
    let expected_other = other_serial.clone();
    let requests = Arc::new(AtomicUsize::new(0));
    let decision = Arc::new(AtomicUsize::new(0));
    const TIMEOUT_TRIGGER: usize = 10;
    const BEFORE_LOCK: usize = TIMEOUT_TRIGGER + 3;
    const AFTER_LOCK: usize = TIMEOUT_TRIGGER + 4;
    const DOOR_ADMIT: usize = 16;
    const DOOR_DOWN: usize = 17;
    const SLOW_DOOR: usize = 18;
    const DENY_UNLOAD: usize = 19;
    const DENY_STAGED_MOVE: usize = 20;
    const DISPUTE_LOCKED: usize = 21;
    const FAIL_PREFLIGHT: usize = 22;
    const CHANGE_DURING_ATTEST: usize = 23;
    const DISPUTE_UNLOAD: usize = 24;
    const SWAP_BEFORE_MOVE: usize = 25;
    const SWAP_QUEUED: usize = 26;
    const DENY_RECHECK: usize = 27;
    const DENY_SWAP: usize = 28;
    const OCCUPY_HOME: usize = 29;
    const DENY_DISPATCH: usize = 30;
    const DENY_AFTER_HOLD: usize = 31;
    const DENY_BEFORE_MOVE: usize = 32;
    const TAKEOVER_AFTER_HOLD: usize = 33;
    let frozen = Arc::new(Mutex::new(None));
    let freeze = frozen.clone();
    const QUERY_REVOKED: usize = 15;
    const ISSUANCE_DOWN: usize = 8;
    const INTAKE_AUTH_DOWN: usize = 9;
    let counter = requests.clone();
    let sim = SimLibrary::new(1, 4, 1);
    let door_on_check = Arc::new(AtomicUsize::new(0));
    let check_number = door_on_check.clone();
    let station = sim.clone();
    let behavior = decision.clone();
    let verified_pickup = Arc::new(Mutex::new(None::<Value>));
    let controller_attestation = verified_pickup.clone();
    let refresh_for_attestation = Arc::new(Mutex::new(None));
    let refresh_on_authorize = refresh_for_attestation.clone();
    let fdb_pid = isolated_fdb_pid(&cluster);
    let pause_for_reconciliation = Arc::new(AtomicBool::new(false));
    let pause_on_authorize = pause_for_reconciliation.clone();
    let attestation_catalog = catalog.clone();
    let allow = Router::new().route("/v1/authorize", post(move |request: Request| {
        let expected_serial = expected_serial.clone();
        let expected_other = expected_other.clone();
        let delays = delays.clone();
        let counter = counter.clone();
        let check_number = check_number.clone();
        let station=station.clone();
        let behavior = behavior.clone();
        let controller_attestation = controller_attestation.clone();
        let refresh_on_authorize = refresh_on_authorize.clone();
        let attestation_catalog = attestation_catalog.clone();
        let freeze=freeze.clone();
        let pause_on_authorize = pause_on_authorize.clone();
        async move {
            let bytes = axum::body::to_bytes(request.into_body(), 4096).await.unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            if request["action"]=="pickup" && behavior.compare_exchange(DOOR_ADMIT,DOOR_DOWN,Ordering::SeqCst,Ordering::SeqCst).is_err()
                && behavior.load(Ordering::SeqCst)==DOOR_DOWN {
                return crate::daemon::http::json_reply(StatusCode::SERVICE_UNAVAILABLE,json!({"error":"pickup unavailable"}));
            }
            if behavior.load(Ordering::SeqCst)==SLOW_DOOR && matches!(request["action"].as_str(),Some("inspect_remove"|"pickup")){
                tokio::time::sleep(Duration::from_millis(2600)).await;
            }
            if behavior.load(Ordering::SeqCst)==5 && matches!(request["action"].as_str(),Some("intake"|"attest_new_ie_medium")) {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            // Count prepare, submit and selection before the two lock checks.
            if request["action"]=="move" && (TIMEOUT_TRIGGER..=AFTER_LOCK).contains(&behavior.load(Ordering::SeqCst))
                && behavior.fetch_sub(1,Ordering::SeqCst)==TIMEOUT_TRIGGER {
                if station.managed_station_locked(){station.fail_next_lock_status();}
                tokio::time::sleep(Duration::from_secs(4)).await;
            }
            let mode=behavior.load(Ordering::SeqCst);
            if mode==DISPUTE_LOCKED && request["action"]=="move" && station.managed_station_locked() {
                let identity=station.changer_as(1).element_media_identity(1003).unwrap();
                let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),
                    "barcode":"OLD003L8","media_identity":identity,"action":"dispute"})).unwrap();
                let revision=attestation_catalog.review_ie_history(&expected_serial,route,domain,operator,&input).await.unwrap();
                *freeze.lock().unwrap()=Some((identity,revision["revision"].clone()));
                behavior.store(0,Ordering::SeqCst);
            }
            if mode==CHANGE_DURING_ATTEST && matches!(request["action"].as_str(),Some("attest_ie_inbound"|"attest_shared_ie_export_pickup")) {
                let scope=&request["scopes"][0];
                let (identity,label)=if request["action"]=="attest_ie_inbound" {(&scope["media_identity"],"CHK004L8")}else{(&scope["original_media_identity"],"CHK001L8")};
                let mut expected=Value::Null;
                for action in ["dispute","confirm"]{
                    let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":label,"media_identity":identity,"action":action,"expected_revision":expected})).unwrap();
                    expected=attestation_catalog.review_ie_history(&expected_serial,route,domain,operator,&input).await.unwrap()["revision"].clone();
                }
                behavior.store(0,Ordering::SeqCst);
            }
            if matches!(mode,DENY_DISPATCH|DENY_AFTER_HOLD|TAKEOVER_AFTER_HOLD) && request["action"]=="move" {
                let execution=attestation_catalog.pending_move_execution_fixture(route.route.namespace,&expected_serial).await;
                if execution["phase"]=="unloading" && execution["unload_check"]["command"].is_string(){
                    assert_eq!(execution["unload"]["unissued"],true);
                    if mode!=DENY_DISPATCH {
                        station.set_inventory_fault(Some(InventoryFault::DrivePrUnavailable));
                        attestation_catalog.hold_pending_unload_fixture(&expected_serial,route).await;
                    } else {
                        station.set_inventory_fault(Some(InventoryFault::ChangerPrUnavailable));
                    }
                    behavior.store(0,Ordering::SeqCst);
                    return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":mode==TAKEOVER_AFTER_HOLD}));
                }
            }
            if mode==OCCUPY_HOME && request["action"]=="move" {
                let execution=attestation_catalog.pending_move_execution_fixture(route.route.namespace,&expected_serial).await;
                if execution["unload_check"]["command"].is_string() && behavior.compare_exchange(mode,0,Ordering::SeqCst,Ordering::SeqCst).is_ok(){
                    station.insert_cartridge(SimCartridge::blank("BLOCKL8", 1<<20), 1).unwrap();
                }
            }
            if matches!(mode,SWAP_QUEUED|DENY_SWAP) && request["action"]=="move" && attestation_catalog.queued_drive_fixture(route.route.namespace,&expected_serial).await {
                station.change_cartridge_identity("T001L8", Uuid::new_v4());
                behavior.store(0, Ordering::SeqCst);
                if mode==DENY_SWAP {
                    return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":false}));
                }
            }
            if matches!(mode,DENY_RECHECK|SWAP_BEFORE_MOVE|FAIL_PREFLIGHT|DENY_UNLOAD|DENY_STAGED_MOVE|DENY_BEFORE_MOVE|DISPUTE_UNLOAD) && request["action"]=="move" {
                let execution=attestation_catalog.pending_move_execution_fixture(route.route.namespace,&expected_serial).await;
                if mode==DISPUTE_UNLOAD && execution["phase"]=="unloading" && execution["unload"]["settled"]==false && behavior.compare_exchange(mode,0,Ordering::SeqCst,Ordering::SeqCst).is_ok(){
                    let (identity,expected)=freeze.lock().unwrap().take().unwrap();
                    let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"DRV001L8","media_identity":identity,"action":"dispute","expected_revision":expected})).unwrap();
                    let result=attestation_catalog.review_ie_history(&expected_serial,route,domain,operator,&input).await.unwrap();
                    *freeze.lock().unwrap()=Some((identity,result["revision"].clone()));
                }
                if mode==SWAP_BEFORE_MOVE && execution["phase"]=="moving" {
                    station.change_cartridge_identity("T001L8", Uuid::new_v4());
                    behavior.store(0,Ordering::SeqCst);
                }
                if mode==FAIL_PREFLIGHT && execution["phase"]=="moving" {
                    station.fail_next_changer_mount_sample();
                    behavior.store(0,Ordering::SeqCst);
                }
                if mode==DENY_UNLOAD && execution["phase"]=="unloading" && execution["unload"]["settled"]==false {
                    attestation_catalog.assert_interrupted_unload(route.route.namespace,&expected_serial).await;
                    station.change_cartridge_identity("T001L8", Uuid::new_v4());
                }
                if mode==DENY_RECHECK && execution["phase"]=="unloading" && execution["unload"]["settled"]==false {
                    station.miss_drive_identity_on(2);
                }
                if (matches!(mode,DENY_UNLOAD|DENY_RECHECK) && execution["phase"]=="unloading" && execution["unload"]["settled"]==false)
                    || (mode==DENY_BEFORE_MOVE && execution["unload"]["settled"]==true)
                    || (mode==DENY_STAGED_MOVE && (execution["phase"]=="moving" || execution["unissued_move"].is_string())) {
                    return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":false}));
                }
            }
            if behavior.load(Ordering::SeqCst)==7 && request["action"]=="move" {
                tokio::time::sleep(Duration::from_millis(2600)).await;
            }
            let check=counter.fetch_add(1, Ordering::SeqCst)+1;
            if request["action"]=="configure_shared_ie" && check_number.load(Ordering::SeqCst)==check {
                station.set_ie_station_open(true).unwrap();
                station.set_ie_station_open(false).unwrap();
            }
            if request["principal"]==json!(slow) {
                assert_eq!(request["action"],"move");
                delays.fetch_add(1,Ordering::SeqCst);
                tokio::time::sleep(AUTH_TIMEOUT + Duration::from_secs(1)).await;
                return crate::daemon::http::json_reply(StatusCode::SERVICE_UNAVAILABLE,json!({"error":"test timeout"}));
            }
            if request["principal"]==json!(revoked) {
                assert_eq!(request["action"],"move");
                tokio::time::sleep(Duration::from_millis(2500)).await;
                return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":false}));
            }
            assert_eq!(request["principal"], json!(operator));
            assert_eq!(request["management_domain"], json!(domain));
            if request["action"] == "attest_ie_inbound" {
                let scope = &request["scopes"][0];
                let allow = (scope["library_serial"]==expected_serial && scope["plan"]["barcode"]=="T001L8"
                    && scope["request"]["outcome"]=="inbound_arrived" && scope["request"]["evidence_id"]==json!(domain))
                    || scope["library_serial"] == expected_serial
                    && scope["plan"]["barcode"] == "T004L8"
                    && scope["logical_library"] == json!(logical)
                    && scope["media_identity"].is_string()
                    && ((scope["request"]["outcome"]=="inbound_arrived" && scope["request"]["evidence_id"] == json!(operator))
                    || (scope["request"]["outcome"]=="inbound_not_executed" && scope["request"]["evidence_id"]==json!(logical)));
                return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":allow}));
            }
            if station.managed_station_locked() && matches!((behavior.load(Ordering::SeqCst),request["action"].as_str()),(ISSUANCE_DOWN,Some("attest_new_ie_medium"))|(INTAKE_AUTH_DOWN,Some("intake"))) {
                if behavior.load(Ordering::SeqCst)==ISSUANCE_DOWN {station.fail_next_lock_status();}
                return crate::daemon::http::json_reply(StatusCode::SERVICE_UNAVAILABLE,json!({"error":"test unavailable"}));
            }
            if request["action"] == "attest_new_ie_medium" {
                let scope = &request["scopes"][0];
                assert_eq!(scope["library_serial"], expected_serial);
                assert_eq!(scope["logical_library"], json!(logical));
                assert!(matches!(scope["barcode"].as_str(),Some("T003L8"|"T004L8")));
                assert!(scope["media_identity"].is_string() && scope["deposit_generation"].is_string());
                return crate::daemon::http::json_reply(StatusCode::OK,
                    json!({"version":1,"check_id":request["check_id"],"allow":behavior.load(Ordering::SeqCst)!=4}));
            }
            if request["action"]=="verify_export"{
                let scope=&request["scopes"][0];
                let allow=scope["library_serial"]==expected_serial && scope["request"]["barcode"]=="T001L8" && scope["request"]["command"].is_string();
                return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":allow}));
            }
            if request["action"]=="attest_ie_history_manifest" {
                let scope=&request["scopes"][0];
                let allow=scope["library_serial"]==expected_serial && scope["request"]["history_manifest"]==json!([]);
                return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":allow}));
            }
            if request["action"]=="attest_ie_history"{
                let scope=&request["scopes"][0];
                let allow=scope["library_serial"]==expected_serial && (scope["request"]["barcode"]=="OLD004L8" || (scope["request"]["barcode"]=="T001L8" && scope["request"]["drive_return_operation"].is_string())) && scope["request"]["media_identity"].is_string();
                return crate::daemon::http::json_reply(StatusCode::OK,json!({"version":1,"check_id":request["check_id"],"allow":allow}));
            }
            if request["action"] == "attest_shared_ie_export_pickup" {
                let scope = &request["scopes"][0];
                let allow = controller_attestation.lock().unwrap().as_ref().is_some_and(|facts| {
                    scope["library_serial"] == expected_serial
                        && scope["logical_library"] == json!(logical)
                        && scope["request"]["evidence_id"] == facts["evidence_id"]
                        && scope["request"]["command"] == facts["command"]
                        && scope["request"]["original_generation"] == facts["original_generation"]
                        && scope["original_media_identity"] == facts["original"]
                        && scope["inventory"]["medium"]["identity"] == facts["replacement"]
                        && scope["inventory"]["medium"]["barcode"] == "T004L8"
                });
                let refresh = refresh_on_authorize.lock().unwrap().take();
                if let Some((claim, observation, placements)) = refresh {
                    attestation_catalog.record_changer_inventory_sample(
                        &expected_serial, route, claim, &observation, Some(&placements),
                    ).await.unwrap();
                }
                if let Some(pid) = fdb_pid.filter(|_| pause_on_authorize.swap(false, Ordering::SeqCst)) {
                    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGSTOP).unwrap();
                }
                return crate::daemon::http::json_reply(StatusCode::OK,
                    json!({"version":1,"check_id":request["check_id"],"allow":allow}));
            }
            assert!(matches!(request["action"].as_str(), Some("review_ie_history" | "inspect_shared_ie" | "configure_shared_ie" | "move" | "query_move" | "cancel_move" | "pickup" | "deposit" | "intake" | "cancel_intake" | "handoff_shared_ie" | "inspect_remove" | "reconcile_shared_ie")));
            assert!(request["scopes"] == json!([{"library_serial":expected_serial}])
                || request["scopes"] == json!([{"library_serial":expected_other}])
                || request["scopes"] == json!([{"library_serial":expected_serial,"logical_library":logical}])
                || (request["action"] == "intake" && request["scopes"] == json!([{"library_serial":expected_serial,"logical_library":wrong_logical}]))
                || request["scopes"] == json!([{"library_serial":expected_serial,"lock_domain":"physical_station","ie_slots":[101]}]));
            let mode = behavior.load(Ordering::SeqCst);
            let allow = !(mode==QUERY_REVOKED && request["action"]=="query_move") && !(mode==6 && request["scopes"][0]["library_serial"] == expected_other) && mode != 1 && (mode != 3 || request["action"] == "inspect_shared_ie");
            crate::daemon::http::json_reply(StatusCode::OK, json!({"version":1,"check_id":if mode==2 {json!(Uuid::new_v4())} else {request["check_id"].clone()},"allow":allow}))
        }
    }));
    let auth = tokio::net::UnixListener::bind(&config.authorizer).unwrap();
    let authorizer = tokio::spawn(async move {
        axum::serve(auth, allow).await.unwrap();
    });

    let occupied = std::os::unix::net::UnixListener::bind(&config.listen).unwrap();
    let mut misconfigured = config.clone();
    misconfigured.management_domain = Uuid::new_v4();
    let failed_catalog = catalog.clone();
    let failed_routes = routes.clone();
    assert_eq!(
        tokio::task::spawn_blocking(move || serve(misconfigured, failed_catalog, failed_routes))
            .await
            .unwrap()
            .unwrap_err()
            .kind(),
        io::ErrorKind::AddrInUse
    );
    assert!(config.listen.exists());
    drop(occupied);
    std::fs::remove_file(&config.listen).unwrap();

    let listener = config.listen.clone();
    let trusted = config.clone();
    let trusted_routes = routes.clone();
    let trusted_catalog = catalog.clone();
    tokio::task::spawn_blocking(move || serve(trusted, trusted_catalog, trusted_routes))
        .await
        .unwrap()
        .unwrap();
    assert!(
        catalog
            .bind_shared_ie_management_domain(Uuid::new_v4())
            .await
            .is_err()
    );
    assert_eq!(
        query_gateway(&listener, &serial, domain, &[]).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        query_gateway(&listener, &serial, domain, &[operator, operator])
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        query_gateway(&listener, &serial, Uuid::new_v4(), &[operator])
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    decision.store(1, Ordering::SeqCst);
    assert_eq!(
        query_gateway(&listener, &serial, domain, &[operator])
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    decision.store(2, Ordering::SeqCst);
    assert_eq!(
        query_gateway(&listener, &serial, domain, &[operator])
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    decision.store(0, Ordering::SeqCst);
    let (status, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["management_domain"], json!(domain));
    assert_eq!(view["layout_generation"], Value::Null);
    assert_eq!(view["slots"], json!([]));

    let request_id = Uuid::new_v4();
    let prepare_batch = |barcodes: &[&str]| {
        hyper::Request::post("/admin/move-batches/prepare")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(PRINCIPAL, operator.to_string())
            .body(Full::new(Bytes::from(
                json!({"management_domain":domain,"request_id":request_id,
                    "library":serial,"location":"ieslot","barcodes":barcodes})
                .to_string(),
            )))
            .unwrap()
    };
    let (status, prepared) = exchange(
        UnixStream::connect(&listener).await.unwrap(),
        prepare_batch(&["T001", "T002"]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert_eq!(prepared["items"][0]["barcode"], "T001");
    assert_eq!(prepared["items"][1]["barcode"], "T002");
    assert_eq!(prepared["items"][0]["state"], "rejected");
    assert!(canonical_uuid(prepared["items"][0]["item_id"].as_str().unwrap()).is_some());
    assert!(canonical_uuid(prepared["source_proofs"]["T001"].as_str().unwrap()).is_some());
    assert_eq!(
        exchange(
            UnixStream::connect(&listener).await.unwrap(),
            prepare_batch(&["T001", "T002"])
        )
        .await,
        (StatusCode::OK, prepared.clone()),
    );
    assert_eq!(
        exchange(
            UnixStream::connect(&listener).await.unwrap(),
            prepare_batch(&["T002"])
        )
        .await
        .0,
        StatusCode::CONFLICT,
    );

    let submit_batch = |proofs: Value| {
        hyper::Request::post("/admin/move-batches")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(PRINCIPAL, operator.to_string())
            .body(Full::new(Bytes::from(
                json!({"management_domain":domain,"request_id":request_id,
                    "library":serial,"location":"ieslot","barcodes":["T001","T002"],
                    "source_proofs":proofs})
                .to_string(),
            )))
            .unwrap()
    };
    let proofs = json!({"T001":prepared["source_proofs"]["T001"], "T002":Uuid::new_v4()});
    let (status, submitted) = exchange(
        UnixStream::connect(&listener).await.unwrap(),
        submit_batch(proofs.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    assert_eq!(submitted["batch_id"], prepared["batch_id"]);
    assert_eq!(
        submitted["items"][0]["item_id"],
        prepared["items"][0]["item_id"]
    );
    assert_eq!(submitted["items"][0]["reason"], "source_unverified");
    assert_eq!(submitted["items"][1]["reason"], "source_proof_mismatch");
    assert_eq!(
        exchange(
            UnixStream::connect(&listener).await.unwrap(),
            submit_batch(proofs.clone())
        )
        .await,
        (StatusCode::ACCEPTED, submitted.clone()),
    );
    assert_eq!(
        exchange(
            UnixStream::connect(&listener).await.unwrap(),
            submit_batch(prepared["source_proofs"].clone())
        )
        .await
        .0,
        StatusCode::CONFLICT,
    );
    decision.store(1, Ordering::SeqCst);
    assert_eq!(
        exchange(
            UnixStream::connect(&listener).await.unwrap(),
            submit_batch(proofs)
        )
        .await
        .0,
        StatusCode::FORBIDDEN,
    );
    decision.store(0, Ordering::SeqCst);

    let operation = Uuid::new_v4();
    let release = Uuid::new_v4();
    if !robot_only {
        let submit = |target: &str, mechanical: bool| {
            let request = hyper::Request::post(format!(
                "/libraries/{target}/admin/shared-ie/layout-intents?management_domain={domain}"
            ))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(PRINCIPAL, operator.to_string())
            .body(Full::new(Bytes::from(
                json!({"version":1,"operation":operation,
                "release":release,"expected_generation":null,"robot_only":mechanical})
                .to_string(),
            )))
            .unwrap();
            let listener = &listener;
            async move { exchange(UnixStream::connect(listener).await.unwrap(), request).await }
        };
        decision.store(3, Ordering::SeqCst);
        assert_eq!(submit(&serial, true).await.0, StatusCode::FORBIDDEN);
        decision.store(0, Ordering::SeqCst);
        let (status, receipt) = submit(&serial, false).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(receipt["operation"], json!(operation));
        assert_eq!(receipt["release"], json!(release));
        assert_eq!(receipt["status"], "awaiting_offline_inventory");
        assert_eq!(
            submit(&serial, false).await,
            (StatusCode::ACCEPTED, receipt)
        );
        assert_eq!(submit(&serial, true).await.0, StatusCode::CONFLICT);
        assert_eq!(submit(&other_serial, false).await.0, StatusCode::CONFLICT);
        let (_, after_intent) = query_gateway(&listener, &serial, domain, &[operator]).await;
        assert_eq!(after_intent["layout_generation"], Value::Null);
        assert_eq!(after_intent["slots"], json!([]));
        assert_eq!(requests.load(Ordering::SeqCst), 17); // Replay also checks query_move.
    }
    sim.enable_changer_pr();
    let provider = OfflineDevices {
        basic: false,
        serial: &serial,
        library: &sim,
        revoke_on_open: None,
    };
    let namespace = route.route.namespace;
    if !robot_only {
        let apply = || {
            executor::apply_shared_ie_layout_offline(
                &catalog, &serial, namespace, operation, &config, &provider,
            )
        };
        assert!(apply().await.is_err());
    }
    let claim = DeviceClaim {
        node: 2,
        round: route.initial_owner_epoch + 1,
    };
    let changer = sim.changer_as(2);
    let before = reservation::read_handoff_status(&changer).unwrap();
    catalog
        .begin_recall_changer(&serial, route, claim, &before)
        .await
        .unwrap();
    reservation::fence(&changer, claim.reservation()).unwrap();
    catalog
        .confirm_recall_changer(&serial, route, claim)
        .await
        .unwrap();
    catalog
        .begin_drive_ha_release(&serial, route, release)
        .await
        .unwrap();
    reservation::release_and_unregister(&changer, claim.reservation()).unwrap();
    executor::verify_library_release_offline(&catalog, &serial, namespace, release, &provider)
        .await
        .unwrap();
    let preview = executor::activate_logical_library_offline(
        &catalog, &serial, namespace, logical, release, None, &provider,
    )
    .await
    .unwrap();
    let activated = executor::activate_logical_library_offline(
        &catalog,
        &serial,
        namespace,
        logical,
        release,
        preview["plan_sha256"].as_str(),
        &provider,
    )
    .await
    .unwrap();
    assert_eq!(activated["status"], "enabled", "{activated}");

    let reenable = Uuid::new_v4();
    if !robot_only {
        let apply = || {
            executor::apply_shared_ie_layout_offline(
                &catalog, &serial, namespace, operation, &config, &provider,
            )
        };
        sim.set_ie_station_open(true).unwrap();
        sim.insert_into_ie(SimCartridge::blank("T00001L8", 1 << 20), 0)
            .unwrap();
        sim.set_ie_station_open(false).unwrap();
        assert!(apply().await.unwrap_err().to_string().contains("空槽"));
        sim.set_ie_station_open(true).unwrap();
        sim.remove_from_ie(0).unwrap();
        sim.set_ie_station_open(false).unwrap();
        decision.store(1, Ordering::SeqCst);
        assert!(apply().await.is_err());
        decision.store(0, Ordering::SeqCst);
        let revoked = OfflineDevices {
            revoke_on_open: Some(&decision),
            ..provider
        };
        assert!(
            executor::apply_shared_ie_layout_offline(
                &catalog, &serial, namespace, operation, &config, &revoked,
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("授权")
        );
        decision.store(0, Ordering::SeqCst);
        let resized = SimLibrary::new(1, 4, 2);
        resized.enable_changer_pr();
        let wrong_layout = OfflineDevices {
            library: &resized,
            ..provider
        };
        assert!(
            executor::apply_shared_ie_layout_offline(
                &catalog,
                &serial,
                namespace,
                operation,
                &config,
                &wrong_layout,
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("原始布局")
        );
        sim.set_ie_station_open(true).unwrap();
        assert!(apply().await.unwrap_err().to_string().contains("可访问"));
        sim.set_ie_station_open(false).unwrap();
        let other_lock = sim.lock_ie_station().unwrap();
        assert!(apply().await.unwrap_err().to_string().contains("站锁"));
        drop(other_lock);
        // The same empty slots after authorization do not prove continuity.
        door_on_check.store(requests.load(Ordering::SeqCst) + 2, Ordering::SeqCst);
        assert!(
            apply()
                .await
                .unwrap_err()
                .to_string()
                .contains("站门范围或代次")
        );
        let (_, before_apply) = query_gateway(&listener, &serial, domain, &[operator]).await;
        assert_eq!(before_apply["layout_generation"], Value::Null);
        assert_eq!(
            catalog
                .logical_library_view(&serial, route, Some("default"))
                .await
                .unwrap()
                .unwrap()["logical_library"]["resources"]["ie_slots"],
            json!([101])
        );

        let applied = apply().await.unwrap();
        assert_eq!(applied["status"], "applied");
        assert_eq!(applied["layout_generation"], json!(operation));
        assert_eq!(apply().await.unwrap(), applied);
        let (_, active) = query_gateway(&listener, &serial, domain, &[operator]).await;
        assert_eq!(active["layout_generation"], json!(operation));
        assert_eq!(active["slots"][0]["shared"], true);
        let default = catalog
            .logical_library_view(&serial, route, Some("default"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            default["logical_library"]["resources"]["ie_slots"],
            json!([])
        );
        assert_eq!(default["logical_library"]["revision"], 2);
        catalog
            .empty_manifest_fixture(namespace, &serial, domain, operator, release, operation)
            .await;
        let layout_request = |operation: Uuid, expected: Uuid| {
            let intent = json!({"version":1,"operation":operation,"release":release,
        "expected_generation":expected,"history_manifest":[]});
            let request = hyper::Request::post(format!(
                "/libraries/{serial}/admin/shared-ie/layout-intents?management_domain={domain}"
            ))
            .header("host", "localhost")
            .header(PRINCIPAL, operator.to_string())
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(intent.to_string())))
            .unwrap();
            let listener = &listener;
            async move { exchange(UnixStream::connect(listener).await.unwrap(), request).await }
        };
        assert_eq!(
            layout_request(reenable, operation).await.0,
            StatusCode::ACCEPTED
        );
        executor::apply_shared_ie_layout_offline(
            &catalog,
            &serial,
            namespace,
            reenable,
            &config,
            &OfflineDevices {
                basic: robot_only,
                ..provider
            },
        )
        .await
        .unwrap();
    }
    let control = executor::DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let acquire = Uuid::new_v4();
    catalog
        .begin_library_acquire(&serial, route, acquire, release)
        .await
        .unwrap();
    let drive_claim = DeviceClaim {
        node: 2,
        round: claim.round + 1,
    };
    let drive = sim.drive_as(0, 2);
    assert_eq!(
        crate::daemon::device_handoff::fence_acquire(&control, "SIMDRV0000", &drive, drive_claim)
            .await
            .unwrap(),
        Some(acquire)
    );
    use crate::managed_catalog::DeviceAcquireEvidence;
    catalog
        .confirm_device_acquire(
            &serial,
            route,
            "SIMDRV0000",
            acquire,
            drive_claim,
            &DeviceAcquireEvidence::Drive {
                volume: None,
                densities: (0x5e, 0x5e),
            },
        )
        .await
        .unwrap();
    sim.insert_cartridge(SimCartridge::blank("T001L8", 1 << 20), 0)
        .unwrap();
    sim.insert_cartridge(SimCartridge::blank("T002L8", 1 << 20), 1)
        .unwrap();
    let changer_claim = DeviceClaim {
        node: 2,
        round: claim.round + 2,
    };
    let drives = vec!["SIMDRV0000".to_owned()];
    assert_eq!(
        crate::daemon::device_handoff::fence_acquire(&control, &serial, &changer, changer_claim)
            .await
            .unwrap(),
        Some(acquire)
    );
    let capture = || {
        executor::management::capture_changer(
            &changer,
            &serial,
            &drives,
            changer_claim.node,
            changer_claim.round,
        )
        .unwrap()
    };
    catalog
        .confirm_device_acquire(
            &serial,
            route,
            &serial,
            acquire,
            changer_claim,
            &DeviceAcquireEvidence::Changer(capture().observation),
        )
        .await
        .unwrap();
    let publish = || async {
        let sample = capture();
        catalog
            .publish_changer_inventory(
                &serial,
                route,
                changer_claim,
                &sample.observation,
                sample.element_placements.as_ref().map(|proof| &proof.slots),
                Some((domain, robot_only)),
            )
            .await
            .unwrap();
    };
    publish().await;
    let (_, evidence) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(evidence["slots"][0]["address"], 101);
    assert_eq!(evidence["robot_only"], robot_only);
    assert_eq!(capture().observation["deposit_slots"], json!([101]));
    assert_eq!(
        catalog
            .logical_library_view(&serial, route, Some("default"))
            .await
            .unwrap()
            .unwrap()["logical_library"]["resources"]["ie_slots"],
        json!([])
    );
    assert_eq!(evidence["evidence"]["inventory"], "current");
    assert_eq!(evidence["evidence"]["placement_sample"], true);
    assert_eq!(evidence["evidence"]["round"], changer_claim.round);
    assert_eq!(evidence["evidence"]["storage_media_identities"], 2);
    let send = |method: &'static str, path: &str, body: Value| {
        let request = hyper::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(PRINCIPAL, operator.to_string())
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap();
        let listener = &listener;
        async move { exchange(UnixStream::connect(listener).await.unwrap(), request).await }
    };
    decision.store(1, Ordering::SeqCst);
    for (id, barcode) in [
        (logical, "T001L8"),
        (logical, "ABSENTL8"),
        (Uuid::new_v4(), "ABSENTL8"),
    ] {
        let (status,value)=send("POST","/admin/move-batches/prepare",json!({"management_domain":domain,"request_id":Uuid::new_v4(),"library":id,"barcodes":[barcode],"location":"ieslot"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        assert_eq!(value["error"], "shared_ie_forbidden");
    }
    decision.store(0, Ordering::SeqCst);
    let check_foreign_pool = async |location: &str| {
        let pool = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        catalog
            .foreign_pool_fixture(namespace, &serial, "T001L8", pool, foreign, true)
            .await;
        let mut body = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":location,"pool":Uuid::new_v4()});
        let (_, prepared) = send("POST", "/admin/move-batches/prepare", body.clone()).await;
        assert_eq!(
            prepared["items"][0]["reason"], "logical_inventory_blocked",
            "{prepared}"
        );
        assert!(prepared["items"][0].get("pool").is_none());
        body["source_proofs"] = prepared["source_proofs"].clone();
        let (_, batch) = send("POST", "/admin/move-batches", body.clone()).await;
        assert_eq!(
            batch["items"][0]["reason"], "logical_inventory_blocked",
            "{batch}"
        );
        assert!(batch["items"][0].get("pool").is_none());
        catalog
            .foreign_pool_fixture(namespace, &serial, "T001L8", pool, foreign, false)
            .await;
        assert_eq!(send("POST", "/admin/move-batches", body).await.1, batch);
        let url = format!(
            "{}/items/{}?management_domain={domain}",
            batch["status_url"].as_str().unwrap(),
            batch["items"][0]["item_id"].as_str().unwrap()
        );
        let (status, item) = send("GET", &url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        assert_eq!(item, batch["items"][0]);
    };
    if !robot_only {
        catalog
            .assert_unverified_scope(&serial, route, logical, domain, operator)
            .await;
        check_foreign_pool("ieslot").await;
        // A second managed library contains the same barcode. Resolve only
        // after the peer has authorized every candidate.
        let other = SimLibrary::new(1, 4, 1);
        other
            .insert_cartridge(SimCartridge::blank("T001L8", 1 << 20), 0)
            .unwrap();
        let dev = other.changer_as(2);
        catalog
            .begin_recall_changer(
                &other_serial,
                other_route,
                changer_claim,
                &crate::scsi::reservation::PrStatus {
                    generation: 0,
                    keys: vec![],
                    holder: None,
                },
            )
            .await
            .unwrap();
        catalog
            .confirm_recall_changer(&other_serial, other_route, changer_claim)
            .await
            .unwrap();
        let sample = executor::management::capture_changer(
            &dev,
            &other_serial,
            &drives,
            changer_claim.node,
            changer_claim.round,
        )
        .unwrap();
        catalog
            .publish_changer_inventory(
                &other_serial,
                other_route,
                changer_claim,
                &sample.observation,
                sample.element_placements.as_ref().map(|p| &p.slots),
                Some((domain, false)),
            )
            .await
            .unwrap();
        let mut mismatch = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":"ieslot","pool":Uuid::new_v4()});
        let (_, rejected) = send("POST", "/admin/move-batches/prepare", mismatch.clone()).await;
        assert_eq!(
            rejected["items"][0]["reason"], "pool_scope_mismatch",
            "{rejected}"
        );
        assert_eq!(rejected["items"][0].get("pool"), Some(&Value::Null));
        mismatch["source_proofs"] = rejected["source_proofs"].clone();
        let (_, receipt) = send("POST", "/admin/move-batches", mismatch.clone()).await;
        assert_eq!(receipt["items"][0].get("pool"), Some(&Value::Null));
        assert_eq!(
            send("POST", "/admin/move-batches", mismatch).await.1,
            receipt
        );
        for mode in [6, 0, 2] {
            decision.store(mode, Ordering::SeqCst);
            let body = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"location":"ieslot"});
            let (status, reply) = send("POST", "/admin/move-batches/prepare", body).await;
            match mode {
                6 => assert_eq!(
                    reply["items"][0]["scope"]["library_serial"], serial,
                    "{reply}"
                ),
                0 => assert_eq!(reply["items"][0]["reason"], "source_ambiguous", "{reply}"),
                _ => assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}"),
            }
        }
        decision.store(0, Ordering::SeqCst);
        let mut body = json!({"management_domain":domain,"request_id":Uuid::new_v4(),
        "barcodes":["T001L8","T002L8"],"library":logical,"location":"ieslot"});
        let (status, preparation) = send("POST", "/admin/move-batches/prepare", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{preparation}");
        assert_eq!(
            preparation["items"][0]["state"], "prepared",
            "{preparation}"
        );
        assert_eq!(preparation["items"][0]["source"], 1001);
        let mut robot = crate::changer::commands::MediumChanger::new(&changer);
        robot.load_address_map().unwrap();
        robot.move_medium_once(1001, 1003).unwrap();
        robot.move_medium_once(1003, 1001).unwrap();
        publish().await;
        body["source_proofs"] = preparation["source_proofs"].clone();
        let (status, accepted) = send("POST", "/admin/move-batches", body.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        assert_eq!(
            accepted["items"][0]["reason"], "source_proof_stale",
            "{accepted}"
        );
        assert_eq!(
            accepted["items"][1]["state"], "waiting_resource",
            "{accepted}"
        );
        let status_url = accepted["status_url"].as_str().unwrap();
        let item_id = accepted["items"][1]["item_id"].as_str().unwrap();
        let cancel_url = format!("{status_url}/items/{item_id}/cancel?management_domain={domain}");
        decision.store(1, Ordering::SeqCst);
        assert_eq!(
            send("POST", &cancel_url, Value::Null).await.0,
            StatusCode::FORBIDDEN
        );
        decision.store(0, Ordering::SeqCst);
        let (status, cancelled) = send("POST", &cancel_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        assert_eq!(send("POST", &cancel_url, Value::Null).await.1, cancelled);
        let read_url = format!("{status_url}?management_domain={domain}");
        let (status, read) = send("GET", &read_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        assert_eq!(read["status"], "mixed");
        assert_eq!(read["items"][1]["state"], "cancelled");
        decision.store(QUERY_REVOKED, Ordering::SeqCst);
        assert_eq!(
            send("GET", &read_url, Value::Null).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send("POST", "/admin/move-batches", body.clone()).await.0,
            StatusCode::FORBIDDEN
        );
        decision.store(0, Ordering::SeqCst);
        assert_eq!(send("POST", "/admin/move-batches", body).await.1, read);
    }
    // Crash after the door intent commits but before controller submission.
    let lost_id = Uuid::new_v4();
    let path = format!("/libraries/{serial}/admin/ie-deposits?management_domain={domain}");
    let (status, lost) = send("POST", &path, json!({"request_id":lost_id})).await;
    if robot_only {
        assert!(status.is_client_error(), "{lost}");
    } else {
        assert_eq!(status, StatusCode::ACCEPTED, "{lost}");
        let door_task = catalog
            .ie_door_work(route, &serial, changer_claim)
            .await
            .unwrap()
            .unwrap();
        assert!(
            catalog
                .issue_ie_door(
                    route,
                    changer_claim,
                    &door_task,
                    crate::managed_catalog::DoorDecision::Approved,
                    None
                )
                .await
                .is_err()
        );
        assert!(
            catalog
                .issue_ie_door(
                    route,
                    changer_claim,
                    &door_task,
                    crate::managed_catalog::DoorDecision::Approved,
                    changer.ie_door_revision()
                )
                .await
                .unwrap()
        );
    }
    use crate::daemon::{
        executor::{ExecEvent, ExecRequest},
        net::NodeInput,
        permission::{Permission, Phase},
    };
    use std::sync::mpsc;
    use std::time::Instant;
    let (events, received) = mpsc::channel();
    let medium = sim.clone();
    let moves = Arc::new(AtomicUsize::new(0));
    let move_counter = moves.clone();
    let fail_map = Arc::new(AtomicBool::new(false));
    let inject_map = fail_map.clone();
    let actor = crate::daemon::changer::spawn_changer_actor_with_shared_ie(
        control.clone(),
        drives.clone(),
        3,
        events,
        true,
        Some(config.clone()),
        move || {
            if robot_only {
                Ok(Box::new(BasicChanger(
                    medium.changer_as(3),
                    move_counter.clone(),
                    inject_map.clone(),
                )))
            } else {
                Ok(Box::new(medium.changer_as(3)))
            }
        },
    )
    .unwrap();
    let round = changer_claim.round + 1;
    let permission = Arc::new(Permission::default());
    let grant =
        |phase| assert!(permission.renew(round, phase, Instant::now() + Duration::from_secs(60)));
    let next_event = || {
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
    actor
        .exec
        .send(ExecRequest::AttachPermission {
            permission: permission.clone(),
        })
        .unwrap();
    grant(Phase::Fencing);
    actor.exec.send(ExecRequest::Takeover { round }).unwrap();
    let event = next_event();
    assert!(matches!(event, ExecEvent::Fenced { .. }), "{event:?}");
    grant(Phase::Execution);
    actor.exec.send(ExecRequest::Recover { round }).unwrap();
    let event = next_event();
    assert!(matches!(event, ExecEvent::Serving { .. }), "{event:?}");
    grant(Phase::Serving);
    if robot_only {
        let mut stale = None;
        let mut observed_pending_return = false;
        for (location, target) in [
            ("ieslot", 0),
            ("ieslot", 101),
            ("homeslot", 1003),
            ("ieslot", 101),
            ("homeslot", 1003),
        ] {
            let deadline = Instant::now() + Duration::from_secs(if target == 0 { 40 } else { 12 });
            let body = loop {
                let mut request = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":location});
                let (_, response) =
                    send("POST", "/admin/move-batches/prepare", request.clone()).await;
                if response["items"][0]["state"] == "prepared" {
                    request["source_proofs"] = response["source_proofs"].clone();
                    break request;
                }
                assert!(Instant::now() < deadline, "{response}");
                tokio::time::sleep(Duration::from_millis(150)).await;
            };
            let mut denied = Vec::new();
            if target == 0 {
                // Six previously authorized jobs now each take 2.5s to deny,
                // exceeding the whole poll budget if retried from the head.
                for _ in 0..6 {
                    let request = crate::client::fdb::MoveBatchRequest {
                        management_domain: domain,
                        request_id: Uuid::new_v4(),
                        barcodes: vec!["T001L8".into()],
                        library: Some(logical.to_string()),
                        location: "ieslot".into(),
                        pool: None,
                    };
                    let preview = catalog
                        .preview_move_batch(&routes, revoked, &request)
                        .await
                        .unwrap();
                    let prepared = catalog
                        .prepare_move_batch(
                            &routes,
                            revoked,
                            &request,
                            &preview,
                            &Default::default(),
                        )
                        .await
                        .unwrap();
                    let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
                    let (queued, replay) = catalog
                        .submit_move_batch(&routes, revoked, &request, &preview, &proofs)
                        .await
                        .unwrap();
                    assert!(!replay);
                    assert_eq!(queued["items"][0]["state"], "waiting_resource", "{queued}");
                    denied.push(
                        Uuid::parse_str(
                            queued["batch_id"]
                                .as_str()
                                .unwrap()
                                .strip_prefix("batch-")
                                .unwrap(),
                        )
                        .unwrap(),
                    );
                }
                fail_map.store(true, Ordering::SeqCst);
            } else if location == "ieslot" {
                if let Some(old) = stale.take() {
                    let (_, rejected) = send("POST", "/admin/move-batches", old).await;
                    assert_eq!(
                        rejected["items"][0]["reason"], "source_proof_stale",
                        "{rejected}"
                    );
                }
                let mut other = body.clone();
                other.as_object_mut().unwrap().remove("source_proofs");
                other["request_id"] = json!(Uuid::new_v4());
                let (_, prepared) =
                    send("POST", "/admin/move-batches/prepare", other.clone()).await;
                other["source_proofs"] = prepared["source_proofs"].clone();
                stale = Some(other);
            }
            let (_, accepted) = send("POST", "/admin/move-batches", body.clone()).await;
            assert_eq!(
                accepted["items"][0]["state"], "waiting_resource",
                "{accepted}"
            );
            let url = format!(
                "{}?management_domain={domain}",
                accepted["status_url"].as_str().unwrap()
            );
            loop {
                let (_, batch) = send("GET", &url, Value::Null).await;
                if target == 0 && batch["items"][0]["state"] == "rejected" {
                    assert_eq!(batch["items"][0]["reason"], "move_not_issued");
                    for &id in &denied {
                        let item = catalog
                            .get_move_batch(domain, revoked, id, None)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(
                            item["items"][0]["reason"], "authorization_revoked",
                            "{item}"
                        );
                        catalog
                            .cancel_move_batch(domain, revoked, id, None)
                            .await
                            .unwrap()
                            .unwrap();
                    }
                    grant(Phase::Serving);
                    assert_eq!(moves.load(Ordering::SeqCst), 0);
                    break;
                }
                if location == "homeslot" && batch["items"][0]["state"] == "outcome_unconfirmed" {
                    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
                    observed_pending_return |=
                        view["slots"][0]["reservation"]["state"] == "outcome_unconfirmed";
                }
                if batch["status"] == "succeeded" {
                    assert_eq!(batch["items"][0]["target"], target, "{batch}");
                    assert_eq!(
                        send("POST", "/admin/move-batches", body.clone()).await.1,
                        batch
                    );
                    if location == "ieslot" {
                        assert_eq!(batch["items"][0]["handoff"], "at_ie");
                        let (_, view) =
                            query_gateway(&listener, &serial, domain, &[operator]).await;
                        assert!(
                            view["slots"][0]["reservation"]
                                .get("awaiting_pickup_since_millis")
                                .is_none()
                        );
                        if moves.load(Ordering::SeqCst) == 1 {
                            sim.insert_cartridge(SimCartridge::blank("REUSEL8", 1 << 20), 0)
                                .unwrap();
                            let basic = BasicChanger(
                                sim.changer_as(3),
                                Default::default(),
                                Default::default(),
                            );
                            let sample = executor::management::capture_changer(
                                &basic, &serial, &drives, 3, round,
                            )
                            .unwrap();
                            catalog
                                .record_changer_inventory_sample(
                                    &serial,
                                    route,
                                    DeviceClaim { node: 3, round },
                                    &sample.observation,
                                    None,
                                )
                                .await
                                .unwrap();
                            catalog.assert_robot_return_capacity(&serial).await;
                        }
                        assert!(
                            catalog
                                .begin_drive_ha_release(&serial, route, Uuid::new_v4())
                                .await
                                .is_err()
                        );
                    }
                    let mut noop = body.clone();
                    noop.as_object_mut().unwrap().remove("source_proofs");
                    noop["request_id"] = json!(Uuid::new_v4());
                    let (_, prepared) =
                        send("POST", "/admin/move-batches/prepare", noop.clone()).await;
                    noop["source_proofs"] = prepared["source_proofs"].clone();
                    let (_, done) = send("POST", "/admin/move-batches", noop).await;
                    assert_eq!(
                        done["items"][0]["reason"],
                        if location == "ieslot" {
                            "already_at_ie"
                        } else {
                            "already_home"
                        },
                        "{done}"
                    );
                    break;
                }
                assert!(Instant::now() < deadline, "{batch}");
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        assert!(observed_pending_return);
        assert_eq!(
            moves.load(Ordering::SeqCst),
            4,
            "丢失回执和重放不得重复发令"
        );
        // Loss of the reservation and loss of FDB happen together. The actor
        // must stop serving before it can wait for a catalog write.
        let mut request = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":"ieslot"});
        let (_, preparation) = send("POST", "/admin/move-batches/prepare", request.clone()).await;
        request["source_proofs"] = preparation["source_proofs"].clone();
        let resume = fdb_pid.map(ResumeMatrixFdb);
        fail_map.store(true, Ordering::SeqCst);
        let (_, pending) = send("POST", "/admin/move-batches", request).await;
        assert_eq!(
            pending["items"][0]["state"], "waiting_resource",
            "{pending}"
        );
        let event = next_event();
        assert!(
            matches!(event,ExecEvent::Lost{round:r,ref reason} if r==round && reason.contains("0x24") && reason.contains("0x2a")),
            "{event:?}"
        );
        assert!(!permission.allows(round, Phase::Serving));
        drop(resume);
        let url = format!(
            "{}?management_domain={domain}",
            pending["status_url"].as_str().unwrap()
        );
        let (_, uncertain) = send("GET", &url, Value::Null).await;
        assert_eq!(
            uncertain["items"][0]["state"], "outcome_unconfirmed",
            "{uncertain}"
        );
        assert_eq!(moves.load(Ordering::SeqCst), 4);
        let (done, ack) = mpsc::channel();
        actor
            .exec
            .send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        ack.recv_timeout(Duration::from_secs(5)).unwrap();
        authorizer.abort();
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    let lost_url = format!(
        "{}?management_domain={domain}",
        lost["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, outcome) = send("GET", &lost_url, Value::Null).await;
        if outcome["state"] == "refused" {
            assert_eq!(outcome["result"], "door_not_opened");
            break;
        }
        assert!(Instant::now() < deadline, "{outcome}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        sim.changer_as(3)
            .open_ie_door(
                &[101],
                None,
                lost_id,
                sim.changer_as(3).ie_door_revision().unwrap(),
                DeviceClaim { node: 3, round }.reservation()
            )
            .is_err()
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    while catalog
        .current_storage_placement(&serial, route, "T001L8")
        .await
        .unwrap()
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "actor did not publish its placement"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let mut request = json!({"management_domain":domain,"request_id":Uuid::new_v4(),
        "barcodes":["T001L8","T002L8"],"library":logical,"location":"ieslot"});
    let (status, preparation) = send("POST", "/admin/move-batches/prepare", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{preparation}");
    request["source_proofs"] = preparation["source_proofs"].clone();
    let (status, accepted) = send("POST", "/admin/move-batches", request).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let status_url = format!(
        "{}?management_domain={domain}",
        accepted["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, batch) = send("GET", &status_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{batch}");
        if batch["items"][0]["state"] == "succeeded" {
            assert_eq!(batch["items"][0]["target"], 101);
            assert_eq!(batch["items"][0]["handoff"], "awaiting_pickup");
            assert_eq!(batch["items"][0].get("pool"), Some(&Value::Null));
            assert_eq!(batch["items"][1]["state"], "waiting_resource", "{batch}");
            if batch["items"][1]["reason"].is_null() {
                assert!(Instant::now() < deadline, "{batch}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            assert_eq!(batch["items"][1]["reason"], "ie_reserved");
            break;
        }
        assert!(Instant::now() < deadline, "{batch}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, reservation) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(reservation["slots"][0]["reservation"]["barcode"], "T001L8");
    assert_eq!(
        reservation["slots"][0]["reservation"]["state"],
        "awaiting_pickup"
    );
    assert!(
        sim.set_ie_station_open(true).is_err(),
        "a finished export must not open the door"
    );
    let operation = reservation["slots"][0]["reservation"]["operation"].clone();
    let pickup_path = format!("/libraries/{serial}/admin/ie-pickups?management_domain={domain}");
    let pickup_request = json!({"request_id":Uuid::new_v4(),"export":operation,
        "handoff_generation":operation});
    let (status, pickup) = send("POST", &pickup_path, pickup_request.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pickup}");
    let pickup_url = format!(
        "{}?management_domain={domain}",
        pickup["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    let cartridge = loop {
        if let Ok(cartridge) = sim.remove_from_ie(0) {
            break cartridge;
        }
        assert!(
            Instant::now() < deadline,
            "accepted pickup did not open its station"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    };
    assert_eq!(cartridge.barcode, "T001L8");
    if let Some(changed_label) = identity_conflict {
        sim.change_removal_event(Uuid::new_v4(), changed_label.then_some("OTHER9L8"));
    }
    sim.set_ie_station_open(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, pickup) = send("GET", &pickup_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{pickup}");
        if identity_conflict.is_some() && !pickup["result"].is_null() {
            assert_eq!(pickup["result"], "pickup_identity_mismatch", "{pickup}");
            let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
            assert_eq!(
                view["slots"][0]["reservation"]["operation"], operation,
                "{view}"
            );
            assert!(view["slots"][0]["case_id"].is_string());
            let (done, ack) = mpsc::channel();
            actor
                .exec
                .send(ExecRequest::Shutdown { done: Some(done) })
                .unwrap();
            ack.recv_timeout(Duration::from_secs(5)).unwrap();
            authorizer.abort();
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if pickup["result"] == "picked_up" {
            break;
        }
        assert!(Instant::now() < deadline, "{pickup}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // No verified station scope exists for an inconsistent replay.
    let different = Uuid::new_v4();
    let (status, hidden) = send("POST", &pickup_path, json!({
        "request_id":pickup_request["request_id"],"export":different,"handoff_generation":different
    })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{hidden}");
    assert_eq!(hidden, json!({"error":"shared_ie_door_conflict"}));
    let (_, replay) = send("POST", &pickup_path, pickup_request).await;
    assert_eq!(replay["result"], "picked_up");
    assert!(
        sim.remove_from_ie(0).is_err(),
        "a pickup replay must not open the door a second time"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, batch) = send("GET", &status_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{batch}");
        if batch["status"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "{batch}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    let second = view["slots"][0]["reservation"]["operation"].clone();
    let (status, pickup) = send(
        "POST",
        &pickup_path,
        json!({"request_id":Uuid::new_v4(),"export":second,"handoff_generation":second}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pickup}");
    let second_url = format!(
        "{}?management_domain={domain}",
        pickup["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Ok(taken) = sim.remove_from_ie(0) {
            assert_eq!(taken.barcode, "T002L8");
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    sim.set_ie_station_open(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, pickup) = send("GET", &second_url, Value::Null).await;
        if pickup["result"] == "picked_up" {
            break;
        }
        assert!(Instant::now() < deadline, "{pickup}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Both exports were picked up. Reuse T001's former address before it returns.
    sim.insert_cartridge(SimCartridge::blank("REUSEL8", 1 << 20), 0)
        .unwrap();
    let deposit_path = format!("/libraries/{serial}/admin/ie-deposits?management_domain={domain}");
    // A complete but unexpected insert/remove pair leaves an unowned empty case.
    let transient = Uuid::new_v4();
    let (status, receipt) = send("POST", &deposit_path, json!({"request_id":transient})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    let station = &sim.changer_as(3);
    let wait_for_open = |id| async move {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if station
                .ie_door_cycle(id)
                .unwrap()
                .is_some_and(|cycle| cycle.open)
            {
                break;
            }
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    wait_for_open(transient).await;
    sim.insert_into_ie(SimCartridge::blank("UNOWNED", 1 << 20), 0)
        .unwrap();
    sim.remove_from_ie(0).unwrap();
    sim.set_ie_station_open(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let orphan = loop {
        let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
        if let Some(id) = view["slots"][0]["case_id"].as_str() {
            break id.to_owned();
        }
        assert!(Instant::now() < deadline, "{view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let inspect = format!(
        "/libraries/{serial}/admin/ie-reconciliations/{orphan}/removals?management_domain={domain}"
    );
    // Admission succeeds. Only the actor's second permission is unavailable.
    grant(Phase::Serving);
    decision.store(DOOR_ADMIT, Ordering::SeqCst);
    let blocked = Uuid::new_v4();
    let (status, receipt) = send("POST", &inspect, json!({"request_id":blocked})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    let url = format!(
        "{}?management_domain={domain}",
        receipt["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let (_, result) = send("GET", &url, Value::Null).await;
        if result["state"] == "refused" {
            assert_eq!(result["result"], "authorization_unavailable");
            break;
        }
        assert!(Instant::now() < deadline, "{result}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert!(station.ie_door_cycle(blocked).unwrap().is_none());
    decision.store(SLOW_DOOR, Ordering::SeqCst);
    let inspection = Uuid::new_v4();
    let (status, receipt) = send("POST", &inspect, json!({"request_id":inspection})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    wait_for_open(inspection).await;
    decision.store(0, Ordering::SeqCst);
    sim.set_ie_station_open(false).unwrap();
    let receipt_url = format!(
        "{}?management_domain={domain}",
        receipt["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, state) = send("GET", &receipt_url, Value::Null).await;
        if state["result"] == "removed_pending_verification" {
            break;
        }
        assert!(Instant::now() < deadline, "{state}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let verify = format!("/libraries/{serial}/admin/ie-reconciliations?management_domain={domain}");
    let request = json!({"request_id":Uuid::new_v4(),"case_id":orphan,"original_generation":orphan,"removal_id":inspection,"address":101});
    let (status, receipt) = send("POST", &verify, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["status"], "unclaimed_slot_empty");
    assert_eq!(send("POST", &verify, request).await.1, receipt);

    let (status, deposit) = send("POST", &deposit_path, json!({"request_id":Uuid::new_v4()})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{deposit}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if sim.insert_into_ie(cartridge.clone(), 0).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "{deposit}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    sim.set_ie_station_open(false).unwrap();
    let deposit_url = format!(
        "{}?management_domain={domain}",
        deposit["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, operation) = send("GET", &deposit_url, Value::Null).await;
        if operation["result"] == "pending_claim" {
            break;
        }
        assert!(Instant::now() < deadline, "{operation}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let prepare_submission = |barcode: &'static str, id: Uuid| async move {
        let (status, proof) = send(
            "POST",
            "/admin/ie-intakes/prepare",
            json!({"management_domain":domain,"request_id":id,"library":logical,"barcode":barcode}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{proof}");
        json!({"version":2,"management_domain":domain,"operation":id,"logical_library":logical,"deposit_generation":proof["deposit_generation"],"source_proofs":proof["source_proofs"]})
    };
    let intake_path =
        format!("/libraries/{serial}/admin/tapes/T001L8/intake?management_domain={domain}");
    let wrong_target = json!({"request_id":Uuid::new_v4(),"logical_library":wrong_logical,"deposit_generation":deposit["door_id"]});
    decision.store(1, Ordering::SeqCst);
    assert_eq!(
        send("POST", &intake_path, wrong_target.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    decision.store(0, Ordering::SeqCst);
    let (status, refused) = send("POST", &intake_path, wrong_target).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let mut intake_request = json!({"request_id":Uuid::new_v4(),"logical_library":logical});
    assert_eq!(
        send("POST", &intake_path, intake_request.clone()).await.0,
        StatusCode::BAD_REQUEST
    );
    intake_request["deposit_generation"] = json!(Uuid::new_v4());
    assert_eq!(
        send("POST", &intake_path, intake_request.clone()).await.0,
        StatusCode::CONFLICT
    );
    intake_request["deposit_generation"] = deposit["door_id"].clone();
    assert_eq!(
        send("POST", &intake_path, intake_request).await.0,
        StatusCode::CONFLICT
    );
    let intake_request = prepare_submission("T001L8", Uuid::new_v4()).await;
    let mut bad = intake_request.clone();
    bad["source_proofs"]["T001L8"] = json!(Uuid::new_v4());
    assert_eq!(
        send("POST", &intake_path, bad).await.0,
        StatusCode::CONFLICT
    );
    let (status, intake) = send("POST", &intake_path, intake_request.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{intake}");
    assert_eq!(intake["target"], 1002);
    let intake_url = format!(
        "{}?management_domain={domain}",
        intake["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (status, terminal) = send("GET", &intake_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{terminal}");
        if terminal["execution"]["phase"] == "succeeded" {
            assert_eq!(send("POST", &intake_path, intake_request).await.1, terminal);
            break;
        }
        assert!(Instant::now() < deadline, "{terminal}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, deposit_new) =
        send("POST", &deposit_path, json!({"request_id":Uuid::new_v4()})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{deposit_new}");
    let external = SimCartridge::blank("T003L8", 1 << 20);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if sim.insert_into_ie(external.clone(), 0).is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "{deposit_new}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    sim.set_ie_station_open(false).unwrap();
    let deposit_new_url = format!(
        "{}?management_domain={domain}",
        deposit_new["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, receipt) = send("GET", &deposit_new_url, Value::Null).await;
        if receipt["result"] == "pending_claim" {
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let manifest_path =
        format!("/libraries/{serial}/admin/shared-ie/handoff-manifests?management_domain={domain}");
    let future_release = Uuid::new_v4();
    let (status, _) = send(
        "POST",
        &manifest_path,
        json!({"release":future_release,
        "layout_generation":reenable,"slots":{}}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, manifest) = send(
        "POST",
        &manifest_path,
        json!({"release":future_release,
        "layout_generation":reenable,"slots":{"101":deposit_new["door_id"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manifest}");

    let prepare_path = "/admin/ie-intakes/prepare";
    let preparation = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"library":logical,"barcode":"T003L8"});
    decision.store(1, Ordering::SeqCst);
    assert_eq!(
        send("POST", prepare_path, preparation.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    decision.store(0, Ordering::SeqCst);
    let (status, proof) = send("POST", prepare_path, preparation.clone()).await;
    assert_eq!(status, StatusCode::OK, "{proof}");
    assert_eq!(proof["physical_library"], serial);
    assert_eq!(proof["deposit_generation"], deposit_new["door_id"]);
    let new_intake_path =
        format!("/libraries/{serial}/admin/tapes/T003L8/intake?management_domain={domain}");
    decision.store(4, Ordering::SeqCst);
    let refused = send(
        "POST",
        &new_intake_path,
        prepare_submission(
            "T003L8",
            Uuid::parse_str(proof["request_id"].as_str().unwrap()).unwrap(),
        )
        .await,
    )
    .await;
    decision.store(0, Ordering::SeqCst);
    assert_eq!(
        refused.0,
        StatusCode::FORBIDDEN,
        "unverified issuance: {:?}",
        refused.1
    );
    grant(Phase::Serving);
    for (mode, reason) in [
        (ISSUANCE_DOWN, "issuance_unavailable"),
        (INTAKE_AUTH_DOWN, "authorization_unavailable"),
    ] {
        let request = prepare_submission("T003L8", Uuid::new_v4()).await;
        decision.store(mode, Ordering::SeqCst);
        let (status, receipt) = send("POST", &new_intake_path, request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
        let url = format!(
            "{}?management_domain={domain}",
            receipt["status_url"].as_str().unwrap()
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (_, terminal) = send("GET", &url, Value::Null).await;
            if terminal["execution"]["phase"] == "refused" {
                assert_eq!(terminal["reason"], reason, "{terminal}");
                break;
            }
            assert!(Instant::now() < deadline, "{terminal}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        decision.store(0, Ordering::SeqCst);
        assert!(!sim.managed_station_locked());
        grant(Phase::Serving);
    }
    decision.store(5, Ordering::SeqCst);
    let (status, receipt) = send(
        "POST",
        &new_intake_path,
        prepare_submission(
            "T003L8",
            Uuid::parse_str(proof["request_id"].as_str().unwrap()).unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    assert_eq!(
        receipt["target"], 1003,
        "the returned tape occupies its newly assigned slot"
    );
    let new_intake_url = format!(
        "{}?management_domain={domain}",
        receipt["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(16);
    loop {
        let (status, terminal) = send("GET", &new_intake_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{terminal}");
        if terminal["execution"]["phase"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "{terminal}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    decision.store(0, Ordering::SeqCst);
    assert_eq!(send("POST", prepare_path, preparation).await.1, proof);
    let single_move = |location: &'static str, refusal: Option<&'static str>| async move {
        let mut request = json!({"management_domain":domain,"request_id":Uuid::new_v4(),
            "barcodes":["T003L8"],"library":logical,"location":location});
        let (status, prepared) = send("POST", "/admin/move-batches/prepare", request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        assert_eq!(prepared["items"][0]["state"], "prepared", "{prepared}");
        request["source_proofs"] = prepared["source_proofs"].clone();
        let (status, accepted) = send("POST", "/admin/move-batches", request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let url = format!(
            "{}?management_domain={domain}",
            accepted["status_url"].as_str().unwrap()
        );
        let deadline = Instant::now() + Duration::from_secs(18);
        loop {
            let (status, batch) = send("GET", &url, Value::Null).await;
            if let Some(reason) = refusal
                && batch["items"][0]["state"] == "rejected"
            {
                assert_eq!(batch["items"][0]["reason"], reason);
                return (url, batch);
            }
            assert_eq!(status, StatusCode::OK, "{batch}");
            if batch["status"] == "succeeded" {
                return (url, batch);
            }
            assert!(Instant::now() < deadline, "{batch}");
            tokio::time::sleep(Duration::from_millis(55)).await;
        }
    };
    let (_, home) = single_move("homeslot", None).await;
    assert_eq!(home["items"][0]["target"], 1003);
    grant(Phase::Serving);
    decision.store(DISPUTE_LOCKED, Ordering::SeqCst);
    let (_, blocked) = single_move("ieslot", Some("source_proof_stale")).await;
    assert_eq!(blocked["items"][0]["state"], "rejected");
    assert!(!sim.managed_station_locked());
    let (_, denied) = send(
        "POST",
        "/admin/move-batches/prepare",
        json!({"management_domain":domain,"request_id":Uuid::new_v4(),
        "barcodes":["T003L8"],"library":logical,"location":"ieslot"}),
    )
    .await;
    assert_eq!(
        denied["items"][0]["reason"], "identity_unverified",
        "{denied}"
    );
    let (identity, revision) = frozen.lock().unwrap().take().unwrap();
    let confirm=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),
        "barcode":"OLD003L8","media_identity":identity,"action":"confirm","expected_revision":revision})).unwrap();
    catalog
        .review_ie_history(&serial, route, domain, operator, &confirm)
        .await
        .unwrap();
    for mode in [BEFORE_LOCK, AFTER_LOCK] {
        decision.store(mode, Ordering::SeqCst);
        let (_, failed) = single_move("ieslot", Some("authorization_unavailable")).await;
        assert_eq!(failed["items"][0]["state"], "rejected", "{failed}");
        assert_eq!(decision.load(Ordering::SeqCst), TIMEOUT_TRIGGER - 1);
        let token = sim
            .lock_ie_station()
            .expect("authorization timeout left the station locked");
        drop(token);
        grant(Phase::Serving);
    }
    decision.store(7, Ordering::SeqCst);
    let (out_url, _) = single_move("ieslot", None).await;
    decision.store(0, Ordering::SeqCst);
    let (_, same) = single_move("ieslot", None).await;
    assert_eq!(same["items"][0]["reason"], "already_at_ie");
    // A batch item ID shares the receipt namespace with direct operations.
    let original = send("GET", &intake_url, Value::Null).await;
    assert_eq!(original.1["execution"]["phase"], "succeeded");
    for conflict in [true, false] {
        let request_id = Uuid::new_v4();
        let mut body = json!({"management_domain":domain,"request_id":request_id,"barcodes":["T003L8"],"library":logical,"location":"homeslot"});
        let (_, prepared) = send("POST", "/admin/move-batches/prepare", body.clone()).await;
        body["source_proofs"] = prepared["source_proofs"].clone();
        if conflict {
            catalog
                .assert_full_return_batch_storage(domain, operator, request_id)
                .await;
            catalog
                .collide_return_fixture(
                    domain,
                    operator,
                    request_id,
                    serde_json::from_value(intake["operation"].clone()).unwrap(),
                )
                .await;
        } else {
            catalog.reserve_return_homes_fixture(&serial, true).await;
        }
        let (_, accepted) = send("POST", "/admin/move-batches", body).await;
        let base = accepted["status_url"].as_str().unwrap();
        let deadline = Instant::now() + Duration::from_secs(7);
        loop {
            let (_, batch) = send(
                "GET",
                &format!("{base}?management_domain={domain}"),
                Value::Null,
            )
            .await;
            if batch["items"][0]["reason"]
                == if conflict {
                    "operation_id_conflict"
                } else {
                    "storage_unavailable"
                }
            {
                assert_eq!(
                    batch["items"][0]["state"],
                    if conflict {
                        "rejected"
                    } else {
                        "waiting_resource"
                    }
                );
                break;
            }
            assert!(Instant::now() < deadline, "{batch}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        if conflict {
            assert_eq!(send("GET", &intake_url, Value::Null).await, original);
        } else {
            let (_, pending) = send("GET", &out_url, Value::Null).await;
            assert_eq!(pending["items"][0]["state"], "succeeded");
            assert_eq!(
                pending["items"][0]["handoff"], "waiting_resource",
                "{pending}"
            );
            let (_, cancelled) = send(
                "POST",
                &format!("{base}/cancel?management_domain={domain}"),
                Value::Null,
            )
            .await;
            assert_eq!(cancelled["items"][0]["state"], "cancelled");
            assert!(cancelled["items"][0].get("reason").is_none());
            catalog.reserve_return_homes_fixture(&serial, false).await;
        }
    }
    sim.fail_second_locked_map_read();
    let (_, failed) = single_move("homeslot", Some("move_not_issued")).await;
    assert_eq!(failed["items"][0]["state"], "rejected");
    let (_, unchanged) = send("GET", &out_url, Value::Null).await;
    assert_eq!(unchanged["items"][0]["handoff"], "awaiting_pickup");
    let (_, returned) = single_move("homeslot", None).await;
    assert_eq!(returned["items"][0]["target"], 1003);
    let (_, export) = send("GET", &out_url, Value::Null).await;
    assert_eq!(export["items"][0]["handoff"], "returned");

    // The single-item endpoint must choose its target during admission, not wait for a batch dispatcher.
    let (_, direct) = single_move("ieslot", None).await;
    let path = format!("/libraries/{serial}/admin/tapes/T003L8/return?management_domain={domain}");
    let mut body = json!({"request_id":Uuid::new_v4(),"physical_library":serial,
        "handoff_generation":direct["items"][0]["handoff_generation"]});
    let mut missing = body.clone();
    missing["handoff_generation"] = json!(Uuid::new_v4());
    let (status, invalid) = send("POST", &path, missing).await;
    assert_eq!(status, StatusCode::CONFLICT, "{invalid}");
    assert_eq!(
        invalid,
        json!({"error":"shared_ie_door_conflict","retryable":false})
    );
    let cancel_url = |id: &Value| {
        format!(
            "/libraries/{serial}/admin/ie-intakes/{}/cancel?management_domain={domain}",
            id.as_str().unwrap()
        )
    };
    // A released station token still names its operation across slots.
    let mut collision = body.clone();
    collision["request_id"] = operation.clone();
    for busy in [false, true] {
        if busy {
            catalog.reserve_return_homes_fixture(&serial, true).await;
        }
        let (status, receipt) = send("POST", &path, collision.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{receipt}");
    }
    let (_, waiting) = send("POST", &path, body.clone()).await;
    assert_eq!(
        waiting["execution"]["phase"], "waiting_resource",
        "{waiting}"
    );
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(view["slots"][0]["reservation"]["state"], "waiting_resource");
    assert!(
        view["slots"][0]["reservation"]
            .get("awaiting_pickup_since_millis")
            .is_none()
    );
    let library = catalog
        .logical_library_view(&serial, route, Some("default"))
        .await
        .unwrap()
        .unwrap();
    let slot = &library["shared_ie"]["slots"][0];
    assert_eq!(slot["state"], "waiting_resource", "{slot}");
    assert!(slot.get("awaiting_pickup_since_millis").is_none());
    let release = Uuid::new_v4();
    let frozen_return = json!({"release":release,"layout_generation":reenable,"slots":{"101":body["handoff_generation"]}});
    let (status, manifest) = send("POST", &manifest_path, frozen_return.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manifest}");
    catalog
        .assert_return_handoff(namespace, &serial, release, 101)
        .await;
    let (status, cancelled) = send("POST", &cancel_url(&body["request_id"]), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["execution"]["phase"], "cancelled", "{cancelled}");
    assert_eq!(
        send("POST", &manifest_path, frozen_return).await.0,
        StatusCode::CONFLICT
    );
    catalog.reserve_return_homes_fixture(&serial, false).await;
    body["request_id"] = json!(Uuid::new_v4());
    let (status, accepted) = send("POST", &path, body.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(accepted["target"], 1003);
    let (status, assigned) = send("POST", &cancel_url(&body["request_id"]), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{assigned}");
    assert_eq!(
        assigned,
        json!({"error":"shared_ie_door_conflict","retryable":false})
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (_, receipt) = send("POST", &path, body.clone()).await;
        if receipt["execution"]["phase"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (_, replacement) = single_move("ieslot", None).await;
    let export = replacement["items"][0]["handoff_generation"].clone();
    let (status, pickup) = send(
        "POST",
        &pickup_path,
        json!({"request_id":Uuid::new_v4(),"export":export,"handoff_generation":export}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pickup}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(removed) = sim.remove_from_ie(0) {
            sim.insert_into_ie(removed, 0).unwrap();
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
    sim.set_ie_station_open(false).unwrap();
    let pickup_url = format!(
        "{}?management_domain={domain}",
        pickup["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, receipt) = send("GET", &pickup_url, Value::Null).await;
        if receipt["state"] == "needs_reconciliation" {
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(45)).await;
    }
    let (_, state) = query_gateway(&listener, &serial, domain, &[operator]).await;
    let case = state["slots"][0]["case_id"].as_str().unwrap();
    let restore = format!(
        "/libraries/{serial}/admin/ie-reconciliations/{case}/restore-pickup?management_domain={domain}"
    );
    let (status, _) = send(
        "POST",
        &restore,
        json!({
            "request_id":Uuid::new_v4(), "original_generation":export,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let before_removal = Uuid::new_v4();
    let previous =
        json!({"release":before_removal,"layout_generation":reenable,"slots":{"101":export}});
    let (status, manifest) = send("POST", &manifest_path, previous.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manifest}");
    let inspect_path = format!(
        "/libraries/{serial}/admin/ie-reconciliations/{case}/removals?management_domain={domain}"
    );
    let (status, removal) = send("POST", &inspect_path, json!({"request_id":Uuid::new_v4()})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{removal}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(tape) = sim.remove_from_ie(0) {
            assert_eq!(tape.barcode, "T003L8");
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    sim.set_ie_station_open(false).unwrap();
    let removal_url = format!(
        "{}?management_domain={domain}",
        removal["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_, receipt) = send("GET", &removal_url, Value::Null).await;
        if receipt["result"] == "removed_pending_verification" {
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(45)).await;
    }
    let (_, state) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(state["slots"][0]["case_id"], case);
    assert_eq!(
        state["slots"][0]["reservation"]["state"],
        "needs_reconciliation"
    );
    let (done, ack) = mpsc::channel();
    actor
        .exec
        .send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    ack.recv_timeout(Duration::from_secs(5)).unwrap();

    assert_eq!(
        send("POST", &manifest_path, previous).await.0,
        StatusCode::CONFLICT
    );
    assert!(
        catalog
            .begin_drive_ha_release(&serial, route, before_removal)
            .await
            .is_err()
    );
    let managed_release = Uuid::new_v4();
    assert!(
        catalog
            .begin_drive_ha_release(&serial, route, managed_release)
            .await
            .is_err()
    );
    let operation = state["slots"][0]["reservation"]["operation"].clone();
    let (status, manifest) = send(
        "POST",
        &manifest_path,
        json!({"release":managed_release,
        "layout_generation":reenable,"slots":{"101":operation}}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{manifest}");
    catalog
        .begin_drive_ha_release(&serial, route, managed_release)
        .await
        .unwrap();
    reservation::clear_reload_registration(
        &sim.changer_as(3),
        DeviceClaim { node: 3, round }.reservation(),
    )
    .unwrap();
    reservation::clear_reload_registration(&drive, drive_claim.reservation()).unwrap();
    executor::verify_library_release_offline(
        &catalog,
        &serial,
        namespace,
        managed_release,
        &provider,
    )
    .await
    .unwrap();
    let managed_acquire = Uuid::new_v4();
    catalog
        .begin_library_acquire(&serial, route, managed_acquire, managed_release)
        .await
        .unwrap();
    let reacquired_drive = DeviceClaim {
        node: 2,
        round: round + 1,
    };
    assert_eq!(
        crate::daemon::device_handoff::fence_acquire(
            &control,
            "SIMDRV0000",
            &drive,
            reacquired_drive
        )
        .await
        .unwrap(),
        Some(managed_acquire)
    );
    catalog
        .confirm_device_acquire(
            &serial,
            route,
            "SIMDRV0000",
            managed_acquire,
            reacquired_drive,
            &DeviceAcquireEvidence::Drive {
                volume: None,
                densities: (0x5e, 0x5e),
            },
        )
        .await
        .unwrap();
    let reacquired_changer = DeviceClaim {
        node: 2,
        round: round + 2,
    };
    assert_eq!(
        crate::daemon::device_handoff::fence_acquire(
            &control,
            &serial,
            &changer,
            reacquired_changer
        )
        .await
        .unwrap(),
        Some(managed_acquire)
    );
    let sample = executor::management::capture_changer(
        &changer,
        &serial,
        &drives,
        reacquired_changer.node,
        reacquired_changer.round,
    )
    .unwrap();
    catalog
        .confirm_device_acquire(
            &serial,
            route,
            &serial,
            managed_acquire,
            reacquired_changer,
            &DeviceAcquireEvidence::Changer(sample.observation),
        )
        .await
        .unwrap();
    let (_, after_handoff) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(
        after_handoff["slots"][0]["reservation"]["operation"],
        operation
    );
    assert_eq!(
        after_handoff["slots"][0]["reservation"]["state"],
        "needs_reconciliation"
    );
    assert_eq!(after_handoff["slots"][0]["case_id"], case);
    assert_ne!(after_handoff["evidence"]["placement_sample"], true);

    let sample = executor::management::capture_changer(
        &changer,
        &serial,
        &drives,
        reacquired_changer.node,
        reacquired_changer.round,
    )
    .unwrap();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            reacquired_changer,
            &sample.observation,
            sample.element_placements.as_ref().map(|proof| &proof.slots),
        )
        .await
        .unwrap();
    let reconciliation_path =
        format!("/libraries/{serial}/admin/ie-reconciliations?management_domain={domain}");
    let mut reconcile = json!({"request_id":Uuid::new_v4(),"case_id":case,
        "address":101,"original_generation":operation,"removal_id":removal["door_id"]});
    let (status, receipt) = send("POST", &reconciliation_path, reconcile.clone()).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(receipt["status"], "picked_up");
    assert_eq!(receipt["original_generation"], operation);
    decision.store(1, Ordering::SeqCst);
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    decision.store(0, Ordering::SeqCst);
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone()).await,
        (StatusCode::OK, receipt)
    );
    let (_, observed) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert!(observed["slots"][0]["reservation"].is_null());
    assert!(observed["slots"][0]["case_id"].is_null());
    reconcile["removal_id"] = json!(Uuid::new_v4());
    assert_eq!(
        send("POST", &reconciliation_path, reconcile).await.0,
        StatusCode::CONFLICT
    );

    let mut robot = crate::changer::commands::MediumChanger::new(&changer);
    let map = robot.load_address_map().unwrap().clone();
    let actual_home = map.storage_start + 1;
    robot.move_medium_once(actual_home, map.dt_start).unwrap();
    let publish_drive_inventory = || async {
        let sample = executor::management::capture_changer(
            &changer,
            &serial,
            &drives,
            reacquired_changer.node,
            reacquired_changer.round,
        )
        .unwrap();
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                reacquired_changer,
                &sample.observation,
                sample.element_placements.as_ref().map(|proof| &proof.slots),
            )
            .await
            .unwrap();
    };
    publish_drive_inventory().await;
    robot
        .move_medium_once(map.storage_start, actual_home)
        .unwrap();
    publish_drive_inventory().await;
    let mut occupied = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":"homeslot"});
    let (_, unavailable) = send("POST", "/admin/move-batches/prepare", occupied.clone()).await;
    assert_eq!(
        unavailable["items"][0]["reason"], "home_unavailable",
        "{unavailable}"
    );
    robot
        .move_medium_once(actual_home, map.storage_start)
        .unwrap();
    publish_drive_inventory().await;
    occupied["source_proofs"] = unavailable["source_proofs"].clone();
    let (_, blocked) = send("POST", "/admin/move-batches", occupied).await;
    assert_eq!(blocked["items"][0]["state"], "rejected", "{blocked}");
    let mut drive_return = json!({"management_domain":domain,"request_id":Uuid::new_v4(),
        "barcodes":["T001L8"],"library":logical,"location":"homeslot"});
    let (status, prepared) =
        send("POST", "/admin/move-batches/prepare", drive_return.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert_eq!(prepared["items"][0]["state"], "prepared", "{prepared}");
    assert_eq!(prepared["items"][0]["source"], map.dt_start);
    assert_eq!(prepared["items"][0]["target"], actual_home);
    // Queue a genuine child while the actors are paused. The gateway can
    // cancel it, but ordinary management APIs must neither see nor mutate it.
    let consumer = catalog
        .create_notify_consumer(
            &serial,
            route,
            "ordinary-tasks",
            &crate::managed_catalog::NotifyFilter {
                event_types: vec!["task.status.changed".into()],
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    let mut protected = drive_return.clone();
    protected["request_id"] = json!(Uuid::new_v4());
    let (_, proof) = send("POST", "/admin/move-batches/prepare", protected.clone()).await;
    protected["source_proofs"] = proof["source_proofs"].clone();
    let (_, batch) = send("POST", "/admin/move-batches", protected).await;
    let mut duplicate = drive_return.clone();
    duplicate["request_id"] = json!(Uuid::new_v4());
    let (_, proof) = send("POST", "/admin/move-batches/prepare", duplicate.clone()).await;
    duplicate["source_proofs"] = proof["source_proofs"].clone();
    let (_, queued) = send("POST", "/admin/move-batches", duplicate).await;
    assert_eq!(queued["items"][0]["state"], "waiting_resource", "{queued}");
    let ExportWork::Waiting(ready) = catalog
        .shared_export_work(&serial, route, reacquired_changer, domain)
        .await
        .unwrap()
    else {
        panic!()
    };
    let crate::managed_catalog::QueuedMove::Drive { order, operation } = ready[0] else {
        panic!()
    };
    let mut incomplete = executor::management::capture_changer(
        &changer,
        &serial,
        &drives,
        reacquired_changer.node,
        reacquired_changer.round,
    )
    .unwrap();
    let row = incomplete.observation["volumes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|v| v["address"] == map.dt_start)
        .unwrap();
    assert!(
        row.as_object_mut()
            .unwrap()
            .remove("media_identity")
            .is_some()
    );
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            reacquired_changer,
            &incomplete.observation,
            incomplete.element_placements.as_ref().map(|p| &p.slots),
        )
        .await
        .unwrap();
    assert!(
        !catalog
            .try_queue_drive_return(route, &serial, reacquired_changer, order, operation)
            .await
            .unwrap()
    );
    let (_, missing) = send(
        "GET",
        &format!(
            "{}?management_domain={domain}",
            batch["status_url"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    assert_eq!(
        missing["items"][0]["reason"], "source_unavailable",
        "{missing}"
    );
    publish_drive_inventory().await;
    assert!(
        catalog
            .try_queue_drive_return(route, &serial, reacquired_changer, order, operation)
            .await
            .unwrap(),
        "{batch}"
    );
    catalog
        .assert_busy_drive_yields(namespace, &serial, "SIMDRV0000")
        .await;
    // Losing the mount UUID after handoff is also a wait, including
    // a refresh between selection and the gate transaction.
    let selected = async || {
        catalog
            .next_changer_move(&serial, route, reacquired_changer)
            .await
            .unwrap()
    };
    let original = selected().await.unwrap();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            reacquired_changer,
            &incomplete.observation,
            incomplete.element_placements.as_ref().map(|p| &p.slots),
        )
        .await
        .unwrap();
    catalog
        .expire_ie_waiters(route, &serial, reacquired_changer)
        .await
        .unwrap();
    assert!(selected().await.is_none());
    let status = async || {
        send(
            "GET",
            &format!(
                "{}?management_domain={domain}",
                batch["status_url"].as_str().unwrap()
            ),
            Value::Null,
        )
        .await
        .1
    };
    assert_eq!(status().await["items"][0]["reason"], "source_unavailable");
    assert!(matches!(
        catalog
            .prepare_changer_move(
                &serial,
                route,
                reacquired_changer,
                &original.request,
                original.drive_return.as_ref().unwrap().plan()
            )
            .await
            .unwrap_err()
            .domain(),
        crate::managed_catalog::CatalogError::PoolBusy
    ));
    publish_drive_inventory().await;
    assert_eq!(
        selected().await.unwrap().request.operation(),
        original.request.operation()
    );
    assert!(status().await["items"][0]["reason"].is_null());
    // A timeout before gate acquisition must yield to the other
    // eligible batch without replacing or expiring this mount.
    catalog
        .defer_drive_return(
            &serial,
            route,
            reacquired_changer,
            &original.request,
            "authorization_unavailable",
        )
        .await
        .unwrap();
    assert!(selected().await.is_none());
    assert!(
        matches!(catalog.shared_export_work(&serial,route,reacquired_changer,domain).await.unwrap(),ExportWork::Waiting(ref jobs) if !jobs.is_empty())
    );
    catalog
        .assert_shared_wait_limit(&serial, domain, operator)
        .await;
    let retry_limit = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(job) = selected().await {
            assert_eq!(job.request.operation(), original.request.operation());
            break;
        }
        assert!(Instant::now() < retry_limit);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Simulate loss of the enqueue reply. On the next poll the child
    // must keep its turn until it acquires the gate or is cancelled.
    assert!(
        matches!(catalog.shared_export_work(&serial,route,reacquired_changer,domain).await.unwrap(),ExportWork::Waiting(ref jobs) if jobs.is_empty())
    );
    let child = Uuid::parse_str(batch["items"][0]["item_id"].as_str().unwrap()).unwrap();
    let epoch = catalog
        .active_management_window(&serial, route)
        .await
        .unwrap()
        .accepting;
    assert!(
        catalog
            .management_task(&serial, route, epoch, child)
            .await
            .unwrap()
            .is_none()
    );
    let page = catalog
        .list_management_tasks(&serial, route, None, 100)
        .await
        .unwrap();
    assert!(
        !page
            .items
            .iter()
            .any(|task| task["operation"] == json!(child))
    );
    assert!(
        catalog
            .cancel_drive_management(&serial, route, epoch, child)
            .await
            .is_err()
    );
    let url = format!(
        "{}/cancel?management_domain={domain}",
        batch["status_url"].as_str().unwrap()
    );
    let (_, cancelled) = send("POST", &url, Value::Null).await;
    assert_eq!(cancelled["items"][0]["state"], "cancelled", "{cancelled}");
    let events = catalog
        .notify_batch(
            &serial,
            route,
            "ordinary-tasks",
            serde_json::from_value(consumer["generation"].clone()).unwrap(),
        )
        .await
        .unwrap();
    assert!(events["events"].as_array().unwrap().is_empty(), "{events}");
    // A duplicate can still be waiting when the original mount ends.
    // Its own cartridge now occupies the home. That is not a temporary block.
    let ExportWork::Waiting(ready) = catalog
        .shared_export_work(&serial, route, reacquired_changer, domain)
        .await
        .unwrap()
    else {
        panic!()
    };
    let crate::managed_catalog::QueuedMove::Drive { order, operation } = ready[0] else {
        panic!()
    };
    robot.move_medium_once(map.dt_start, actual_home).unwrap();
    publish_drive_inventory().await;
    assert!(
        !catalog
            .try_queue_drive_return(route, &serial, reacquired_changer, order, operation)
            .await
            .unwrap()
    );
    let (_, ended) = send(
        "GET",
        &format!(
            "{}?management_domain={domain}",
            queued["status_url"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    assert_eq!(
        ended["items"][0]["reason"], "original_drive_mount_ended",
        "{ended}"
    );
    robot.move_medium_once(actual_home, map.dt_start).unwrap();
    publish_drive_inventory().await;
    // A pooled child has already been handed off when a competing
    // return empties the drive. Idle must not mask the confirmed arrival.
    Box::pin(async {
        let pool = Uuid::new_v4();
        let volume = Uuid::new_v4();
        catalog
            .pooled_drive_fixture(namespace, &serial, logical, pool, volume, true)
            .await;
        let mut pending = drive_return.clone();
        pending["request_id"] = json!(Uuid::new_v4());
        let (_, proof) = send("POST", "/admin/move-batches/prepare", pending.clone()).await;
        assert_eq!(proof["items"][0]["state"], "prepared", "{proof}");
        pending["source_proofs"] = proof["source_proofs"].clone();
        catalog.set_reading_fixture(namespace, &serial, None).await;
        publish_drive_inventory().await;
        let (status, batch) = send("POST", "/admin/move-batches", pending.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{batch}");
        assert_eq!(batch["items"][0]["reason"], "drive_busy", "{batch}");
        let ExportWork::Waiting(ready) = catalog
            .shared_export_work(&serial, route, reacquired_changer, domain)
            .await
            .unwrap()
        else {
            panic!("{batch}")
        };
        let crate::managed_catalog::QueuedMove::Drive { order, operation } = ready[0] else {
            panic!()
        };
        let replay = async || send("POST", "/admin/move-batches", pending.clone()).await.1;
        for handed_off in [false, true] {
            if handed_off {
                catalog.set_reading_fixture(namespace, &serial, None).await;
                publish_drive_inventory().await;
            }
            catalog
                .expire_ie_waiters(route, &serial, reacquired_changer)
                .await
                .unwrap();
            assert_eq!(replay().await["items"][0]["reason"], "drive_busy");
            if !handed_off {
                assert!(
                    !catalog
                        .try_queue_drive_return(
                            route,
                            &serial,
                            reacquired_changer,
                            order,
                            operation
                        )
                        .await
                        .unwrap()
                );
            }
            assert!(selected().await.is_none());
            let held = replay().await;
            assert_eq!(held["items"][0]["state"], "waiting_resource", "{held}");
            assert_eq!(held["items"][0]["reason"], "drive_busy");
            assert_eq!(
                held["items"][0]["queue_deadline"],
                batch["items"][0]["queue_deadline"]
            );
            catalog
                .set_reading_fixture(namespace, &serial, Some(volume))
                .await;
            assert!(replay().await["items"][0].get("reason").is_none());
            if !handed_off {
                assert!(
                    catalog
                        .try_queue_drive_return(
                            route,
                            &serial,
                            reacquired_changer,
                            order,
                            operation
                        )
                        .await
                        .unwrap()
                );
            }
            assert_eq!(selected().await.unwrap().request.operation(), operation);
            let ready = replay().await;
            assert_eq!(ready["items"][0]["state"], "dispatching", "{ready}");
            assert!(ready["items"][0].get("reason").is_none());
        }
        // A disabled home must block selection, replay and gate acquisition,
        // even for a child selected before the sample was published.
        let selected_before = selected().await.unwrap();
        sim.set_inventory_fault(Some(InventoryFault::DisabledStorage(actual_home)));
        publish_drive_inventory().await;
        assert!(selected().await.is_none());
        let held = replay().await;
        assert_eq!(held["items"][0]["state"], "waiting_resource", "{held}");
        assert_eq!(held["items"][0]["reason"], "storage_unavailable", "{held}");
        assert_eq!(held["items"][0]["target"], actual_home);
        assert_eq!(
            held["items"][0]["queue_deadline"],
            batch["items"][0]["queue_deadline"]
        );
        let plan = selected_before.drive_return.as_ref().unwrap().plan();
        let blocked = catalog
            .prepare_changer_move(
                &serial,
                route,
                reacquired_changer,
                &selected_before.request,
                plan,
            )
            .await;
        assert!(matches!(
            blocked.unwrap_err().domain(),
            crate::managed_catalog::CatalogError::PoolBusy
        ));
        sim.set_inventory_fault(None);
        publish_drive_inventory().await;
        assert_eq!(selected().await.unwrap().request.operation(), operation);

        let mut unsubmitted = drive_return.clone();
        unsubmitted["request_id"] = json!(Uuid::new_v4());
        let (_, proof) = send("POST", "/admin/move-batches/prepare", unsubmitted.clone()).await;
        assert_eq!(proof["items"][0]["state"], "prepared", "{proof}");
        unsubmitted["source_proofs"] = proof["source_proofs"].clone();
        // An exceptional descriptor can report an empty drive. Preserve
        // uncertainty across publication and a full queue sweep.
        let mut rows = robot.read_all_status().unwrap();
        let drive = rows
            .iter_mut()
            .find(|row| row.address == map.dt_start)
            .unwrap();
        drive.full = false;
        drive.exception = true;
        drive.volume_tag = None;
        let sample = executor::management::build_snapshot(
            &changer,
            &serial,
            &drives,
            reacquired_changer.node,
            reacquired_changer.round,
            None,
            (map.clone(), rows),
        )
        .unwrap();
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                reacquired_changer,
                &sample.observation,
                None,
            )
            .await
            .unwrap();
        catalog
            .expire_ie_waiters(route, &serial, reacquired_changer)
            .await
            .unwrap();
        let (_, refused) = send("POST", "/admin/move-batches", unsubmitted).await;
        assert_eq!(refused["items"][0]["state"], "rejected", "{refused}");
        assert_eq!(
            refused["items"][0]["reason"], "source_unverified",
            "{refused}"
        );
        let held = replay().await;
        assert_eq!(held["items"][0]["reason"], "source_unavailable", "{held}");
        assert_eq!(
            held["items"][0]["queue_deadline"],
            batch["items"][0]["queue_deadline"]
        );
        assert!(selected().await.is_none());
        publish_drive_inventory().await;
        let job = selected().await.unwrap();
        assert_eq!(job.request.operation(), operation);
        catalog
            .defer_drive_return(
                &serial,
                route,
                reacquired_changer,
                &job.request,
                "authorization_unavailable",
            )
            .await
            .unwrap();
        robot.move_medium_once(map.dt_start, actual_home).unwrap();
        publish_drive_inventory().await;
        catalog.set_reading_fixture(namespace, &serial, None).await;
        catalog
            .expire_ie_waiters(route, &serial, reacquired_changer)
            .await
            .unwrap();
        let (_, ended) = send("POST", "/admin/move-batches", pending).await;
        assert_eq!(
            ended["items"][0]["reason"], "original_drive_mount_ended",
            "{ended}"
        );
        assert_eq!(ended["items"][0]["state"], "rejected");
        assert!(selected().await.is_none());
        catalog
            .assert_drive_queue_released(&serial, order, &job.request)
            .await;
        catalog
            .pooled_drive_fixture(namespace, &serial, logical, pool, volume, false)
            .await;
        robot.move_medium_once(actual_home, map.dt_start).unwrap();
        publish_drive_inventory().await;
    })
    .await;
    let mut expiring = drive_return.clone();
    expiring["request_id"] = json!(Uuid::new_v4());
    let (_, proof) = send("POST", "/admin/move-batches/prepare", expiring.clone()).await;
    expiring["source_proofs"] = proof["source_proofs"].clone();
    let (_, waiting) = send("POST", "/admin/move-batches", expiring).await;
    let ExportWork::Waiting(ready) = catalog
        .shared_export_work(&serial, route, reacquired_changer, domain)
        .await
        .unwrap()
    else {
        panic!()
    };
    let crate::managed_catalog::QueuedMove::Drive { order, operation } = ready[0] else {
        panic!()
    };
    assert!(
        catalog
            .try_queue_drive_return(route, &serial, reacquired_changer, order, operation)
            .await
            .unwrap()
    );
    let job = selected().await.unwrap();
    catalog
        .defer_drive_return(
            &serial,
            route,
            reacquired_changer,
            &job.request,
            "authorization_unavailable",
        )
        .await
        .unwrap();
    let id = Uuid::parse_str(
        waiting["batch_id"]
            .as_str()
            .unwrap()
            .strip_prefix("batch-")
            .unwrap(),
    )
    .unwrap();
    catalog.expire_batch_fixture(domain, operator, id).await;
    let blocker = Uuid::new_v4();
    catalog
        .ordinary_move_fixture(namespace, &serial, blocker, true)
        .await;
    catalog
        .expire_ie_waiters(route, &serial, reacquired_changer)
        .await
        .unwrap();
    catalog
        .ordinary_move_fixture(namespace, &serial, blocker, false)
        .await;
    let expired = catalog
        .get_move_batch(domain, operator, id, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(expired["items"][0]["state"], "rejected", "{expired}");
    assert_eq!(expired["items"][0]["reason"], "queue_deadline_exceeded");
    assert!(selected().await.is_none());
    drive_return["source_proofs"] = prepared["source_proofs"].clone();
    let (status, rejected) = send("POST", "/admin/move-batches", drive_return).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{rejected}");
    assert_eq!(rejected["items"][0]["reason"], "original_drive_mount_ended");

    robot.move_medium_once(map.dt_start, actual_home).unwrap();
    catalog.set_robot_only_fixture(&serial, true).await;
    let (events, returned_events) = mpsc::channel();
    let command_log = Arc::new(Mutex::new(Vec::new()));
    let robot_log = command_log.clone();
    let spawn_drive = |node: u8, reset: bool| {
        let medium = sim.clone();
        let drive_log = command_log.clone();
        let (actor, _) = crate::daemon::drive::spawn_drive_actor_with_shared_ie(
            control.clone(),
            drives[0].clone(),
            node,
            crate::daemon::file_service::FileService::new(
                root.join(format!("return-drive-{node}")),
            )
            .unwrap(),
            events.clone(),
            crate::daemon::drive::DriveActorOptions {
                writable: false,
                shared_ie: Some(config.clone()),
            },
            move || {
                let mut device = medium.drive_as(0, u32::from(node));
                if reset {
                    use crate::scsi::sim::{Fault, FaultAction};
                    device.inject(Fault {
                        opcode: crate::scsi::cdb::opcode::TEST_UNIT_READY,
                        after: 0,
                        remaining: 1,
                        action: FaultAction::CheckCondition {
                            sense_key: 6,
                            asc: 0x29,
                            ascq: 0,
                        },
                    });
                }
                device.share_command_log(drive_log.clone());
                Ok(Box::new(device))
            },
        )
        .unwrap();
        actor
    };
    let mut drive_actor = spawn_drive(4, false);
    let spawn_changer = |node: u8| {
        let medium = sim.clone();
        let log = robot_log.clone();
        crate::daemon::changer::spawn_changer_actor_with_shared_ie(
            control.clone(),
            drives.clone(),
            node,
            events.clone(),
            true,
            Some(config.clone()),
            move || {
                let mut device = medium.changer_as(u32::from(node));
                device.share_command_log(log.clone());
                Ok(Box::new(device))
            },
        )
        .unwrap()
    };
    let mut changer_claim = DeviceClaim {
        node: 5,
        round: reacquired_changer.round + 4,
    };
    let mut return_changer = spawn_changer(changer_claim.node);
    let next_event = || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let event = returned_events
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
    let recover_actor = |actor: &crate::daemon::multilib::LibraryRuntime, round| {
        let permission = Arc::new(Permission::default());
        let grant = |phase| {
            assert!(permission.renew(round, phase, Instant::now() + Duration::from_secs(90)))
        };
        actor
            .exec
            .send(ExecRequest::AttachPermission {
                permission: permission.clone(),
            })
            .unwrap();
        grant(Phase::Fencing);
        actor.exec.send(ExecRequest::Takeover { round }).unwrap();
        let event = next_event();
        assert!(matches!(event, ExecEvent::Fenced { .. }), "{event:?}");
        grant(Phase::Execution);
        actor.exec.send(ExecRequest::Recover { round }).unwrap();
        (permission, next_event())
    };
    let start_actor = |actor: &crate::daemon::multilib::LibraryRuntime, round| {
        let (permission, event) = recover_actor(actor, round);
        assert!(matches!(event, ExecEvent::Serving { .. }), "{event:?}");
        assert!(permission.renew(
            round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(90)
        ));
        permission
    };
    let mut drive_permission = start_actor(&drive_actor, reacquired_drive.round + 5);
    let mut changer_permission = start_actor(&return_changer, changer_claim.round);
    sim.load_into_drive("T001L8", 0).unwrap();
    let input = json!({"management_domain":domain,"barcodes":["T001L8"],"library":serial,"location":"homeslot"});
    let deadline = Instant::now() + Duration::from_secs(85);
    let prepare_drive_return = async || {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let mut input = input.clone();
            input["request_id"] = json!(Uuid::new_v4());
            let (status, prepared) =
                send("POST", "/admin/move-batches/prepare", input.clone()).await;
            if status == StatusCode::OK {
                if prepared["items"][0]["state"] == "prepared" {
                    break (input, prepared);
                }
            } else {
                assert_eq!(
                    (status, &prepared["error"]),
                    (StatusCode::CONFLICT, &json!("move_source_changed")),
                    "{prepared}"
                );
            }
            assert!(Instant::now() < until, "{prepared}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let (mut denied, prepared) = prepare_drive_return().await;
    catalog
        .assert_unverified_scope(&serial, route, logical, domain, operator)
        .await;
    let counts = || {
        let log = command_log.lock().unwrap();
        let count = |code| log.iter().filter(|op| **op == code).count();
        (
            count(crate::scsi::cdb::opcode::LOAD_UNLOAD),
            count(crate::scsi::cdb::opcode::MOVE_MEDIUM),
        )
    };
    // Hold one robot-only I/E return throughout refusal, UNLOAD, MOVE,
    // and recovery. Both tapes must still be able to reach storage.
    let move_neighbor = async |location: &str| {
        let mut body = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["REUSEL8"],"library":logical,"location":location});
        let (_, proof) = send("POST", "/admin/move-batches/prepare", body.clone()).await;
        assert_eq!(proof["items"][0]["state"], "prepared", "{proof}");
        body["source_proofs"] = proof["source_proofs"].clone();
        let (_, batch) = send("POST", "/admin/move-batches", body).await;
        let url = format!(
            "{}?management_domain={domain}",
            batch["status_url"].as_str().unwrap()
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let (_, status) = send("GET", &url, Value::Null).await;
            if status["status"] == "succeeded" {
                break;
            }
            assert!(Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    };
    // Four serial authorization timeouts outlast the first
    // backoff. A different principal can still move the neighbor.
    let mut delayed_batches = Vec::new();
    for _ in 0..4 {
        let request = crate::client::fdb::MoveBatchRequest {
            management_domain: domain,
            request_id: Uuid::new_v4(),
            barcodes: vec!["T001L8".into()],
            library: Some(logical.to_string()),
            location: "homeslot".into(),
            pool: None,
        };
        let preview = catalog
            .preview_move_batch(&routes, slow, &request)
            .await
            .unwrap();
        let prepared = catalog
            .prepare_move_batch(&routes, slow, &request, &preview, &Default::default())
            .await
            .unwrap();
        let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
        let (batch, _) = catalog
            .submit_move_batch(&routes, slow, &request, &preview, &proofs)
            .await
            .unwrap();
        assert_eq!(batch["items"][0]["state"], "waiting_resource", "{batch}");
        delayed_batches.push(
            Uuid::parse_str(
                batch["batch_id"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("batch-")
                    .unwrap(),
            )
            .unwrap(),
        );
    }
    let cutoff = Instant::now() + Duration::from_secs(20);
    while delayed.load(Ordering::SeqCst) < 4 {
        assert!(Instant::now() < cutoff);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    move_neighbor("ieslot").await;
    assert_eq!(delayed.load(Ordering::SeqCst), 4);
    for id in delayed_batches {
        let cancelled = catalog
            .cancel_move_batch(domain, slow, id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cancelled["items"][0]["state"], "cancelled", "{cancelled}");
    }
    let initial = counts();
    denied["source_proofs"] = prepared["source_proofs"].clone();
    let original_uuid = sim
        .changer_as(4)
        .element_media_identity(map.dt_start)
        .unwrap();
    for mode in [
        SWAP_QUEUED,
        DENY_SWAP,
        DENY_RECHECK,
        DENY_DISPATCH,
        DENY_AFTER_HOLD,
        TAKEOVER_AFTER_HOLD,
        DENY_UNLOAD,
    ] {
        if mode == DENY_RECHECK {
            sim.set_inventory_fault(Some(InventoryFault::DisabledStorage(actual_home)));
        }
        decision.store(mode, Ordering::SeqCst);
        let (_, receipt) = send("POST", "/admin/move-batches", denied.clone()).await;
        let operation = serde_json::from_value(receipt["items"][0]["item_id"].clone()).unwrap();
        let url = format!(
            "{}?management_domain={domain}",
            receipt["status_url"].as_str().unwrap()
        );
        if mode == DENY_RECHECK {
            loop {
                let (_, held) = send("GET", &url, Value::Null).await;
                assert_eq!(counts(), initial);
                if held["items"][0]["reason"] == "storage_unavailable" {
                    assert_eq!(held["items"][0]["state"], "waiting_resource");
                    assert_eq!(held["items"][0]["target"], actual_home);
                    break;
                }
                assert!(Instant::now() < deadline, "{held}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            sim.set_inventory_fault(None);
        }
        if mode == TAKEOVER_AFTER_HOLD {
            // The drive has withdrawn its nomination. Change only the
            // changer round before the drive can request another grant.
            let until = Instant::now() + Duration::from_secs(15);
            let held = loop {
                let row = catalog
                    .pending_move_execution_fixture(namespace, &serial)
                    .await;
                if row["error"] == "identity_unverified" && row["unload_check"].is_null() {
                    break row;
                }
                assert!(Instant::now() < until, "{row}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            };
            return_changer
                .exec
                .send(ExecRequest::Stop {
                    round: Some(changer_claim.round),
                    reason: "模拟换带器换主".into(),
                })
                .unwrap();
            while changer_permission.allows(changer_claim.round, Phase::Serving) {
                assert!(Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            changer_claim = DeviceClaim {
                node: 4,
                round: changer_claim.round + 1,
            };
            return_changer = spawn_changer(changer_claim.node);
            changer_permission = start_actor(&return_changer, changer_claim.round);
            loop {
                let (_, receipt) = send("GET", &url, Value::Null).await;
                assert_eq!(counts(), initial);
                if receipt["items"][0]["reason"] == "authorization_interrupted" {
                    assert_eq!(receipt["items"][0]["state"], "dispatching");
                    let adopted = catalog
                        .pending_move_execution_fixture(namespace, &serial)
                        .await;
                    assert_eq!(adopted["unload"], held["unload"]);
                    assert!(adopted["unload_check"].is_null());
                    break;
                }
                assert!(Instant::now() < until, "{receipt}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            sim.set_inventory_fault(None);
        }
        if mode == DENY_AFTER_HOLD {
            let until = Instant::now() + Duration::from_secs(15);
            loop {
                let (_, receipt) = send("GET", &url, Value::Null).await;
                assert_eq!(counts(), initial);
                if receipt["items"][0]["reason"] == "authorization_revoked" {
                    assert_eq!(receipt["items"][0]["state"], "dispatching");
                    break;
                }
                assert!(Instant::now() < until, "{receipt}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            // A later temporary hold cannot reverse the same refusal.
            catalog.hold_pending_unload_fixture(&serial, route).await;
            let held = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            assert_eq!(held["error"], "authorization_revoked");
            assert_eq!(held["unload"]["unissued"], true);
            assert!(held["unload_check"].is_null());
            // Retrying the final decision after a lost reply is idempotent.
            let claim = changer_claim;
            let job = catalog
                .next_changer_move(&serial, route, claim)
                .await
                .unwrap()
                .unwrap();
            let original = serde_json::from_value(held["unload"]["command"].clone()).unwrap();
            for (command, accepted) in [(Uuid::new_v4(), false), (original, true)] {
                assert_eq!(
                    catalog
                        .record_unload_check(
                            &serial,
                            route,
                            claim,
                            &job.request,
                            Some((crate::managed_catalog::MovePhase::Unloading, command)),
                            Some("authorization_revoked")
                        )
                        .await
                        .unwrap(),
                    accepted
                );
                assert_eq!(
                    catalog
                        .pending_move_execution_fixture(namespace, &serial)
                        .await,
                    held
                );
            }
            sim.set_inventory_fault(None);
        }
        loop {
            let (_, status) = send("GET", &url, Value::Null).await;
            if status["items"][0]["reason"] == "identity_unverified"
                && decision.load(Ordering::SeqCst) == DENY_UNLOAD
            {
                assert_eq!(status["items"][0]["state"], "dispatching");
                let current = catalog
                    .pending_move_execution_fixture(namespace, &serial)
                    .await;
                assert_eq!(current["unload"]["unissued"], true);
                assert_eq!(counts(), initial);
                // Even a new grant cannot undo the original refusal.
                decision.store(0, Ordering::SeqCst);
                sim.change_cartridge_identity("T001L8", original_uuid);
            }
            if status["items"][0]["state"] == "rejected" {
                let ended = matches!(mode, SWAP_QUEUED | DENY_SWAP);
                assert_eq!(
                    status["items"][0]["reason"],
                    if ended {
                        "original_drive_mount_ended"
                    } else {
                        "drive_return_refused"
                    },
                    "{status}"
                );
                if mode != DENY_RECHECK {
                    assert_eq!(decision.load(Ordering::SeqCst), 0);
                }
                catalog
                    .assert_closed_drive_child(&serial, operation, ended)
                    .await;
                sim.change_cartridge_identity("T001L8", original_uuid);
                assert_eq!(
                    send("POST", "/admin/move-batches", denied.clone()).await.1,
                    status
                );
                break;
            }
            assert!(Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert_eq!(counts(), initial);
        assert_eq!(sim.loaded_barcode(0).as_deref(), Some("T001L8"));
        decision.store(0, Ordering::SeqCst);
        if mode == DENY_DISPATCH {
            sim.set_inventory_fault(None);
        }
        // Draining invalidated the earlier placement sample, even on refusal.
        let claim = changer_claim;
        let sample = executor::management::capture_changer(
            &sim.changer_as(u32::from(changer_claim.node)),
            &serial,
            &drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                claim,
                &sample.observation,
                sample.element_placements.as_ref().map(|proof| &proof.slots),
            )
            .await
            .unwrap();
        if mode != DENY_UNLOAD {
            let (mut input, prepared) = prepare_drive_return().await;
            input["source_proofs"] = prepared["source_proofs"].clone();
            denied = input;
        }
    }
    for (permission, round) in [
        (&drive_permission, reacquired_drive.round + 5),
        (&changer_permission, changer_claim.round),
    ] {
        assert!(permission.renew(
            round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(90)
        ));
    }
    // Nominate a command but withhold drive-side UUID so the actor cannot
    // consume it. An unrelated unreadable element invalidates the grant,
    // and must not prevent expiry of a never-issued command.
    #[derive(Clone, Copy)]
    enum PreflightExit {
        Cancel { changed: bool },
        Refuse,
        Expire,
    }
    for exit in [
        PreflightExit::Cancel { changed: false },
        PreflightExit::Cancel { changed: true },
        PreflightExit::Refuse,
        PreflightExit::Expire,
    ] {
        Box::pin(async {
            let (mut input, proof) = prepare_drive_return().await;
            input["source_proofs"] = proof["source_proofs"].clone();
            sim.set_inventory_fault(Some(InventoryFault::MissingDriveIdentity));
            let (_, batch) = send("POST", "/admin/move-batches", input.clone()).await;
            let operation = serde_json::from_value(batch["items"][0]["item_id"].clone()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            let pending = async || {
                catalog
                    .pending_move_execution_fixture(namespace, &serial)
                    .await
            };
            loop {
                let held = pending().await;
                if held["phase"] == "prepared" {
                    break;
                }
                assert!(Instant::now() < deadline, "{batch} {held}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            let device = sim.changer_as(u32::from(changer_claim.node));
            let owner = DeviceClaim {
                node: 4,
                round: reacquired_drive.round + 5,
            };
            let command = Uuid::new_v4();
            let start = async |admission| {
                catalog
                    .start_drive_unload(
                        &serial,
                        route,
                        ("SIMDRV0000", owner),
                        (operation, command),
                        admission,
                        device.drive_mount_generation(map.dt_start),
                    )
                    .await
                    .unwrap()
            };
            if matches!(exit, PreflightExit::Cancel { .. }) {
                decision.store(OCCUPY_HOME, Ordering::SeqCst);
            }
            assert!(!start(UnloadAdmission::Nominate).await);
            let wait_check = async |reason: Option<&str>| loop {
                let held = pending().await;
                assert_eq!(held["phase"], "prepared", "{held}");
                assert_eq!(held["unload_check"]["command"], json!(command));
                assert_eq!(counts(), initial);
                if reason.is_some() && held["error"].as_str() == reason {
                    assert!(held["unload_check"]["verified_by"].is_null(), "{held}");
                    break;
                }
                if held["unload_check"]["verified_by"].is_object() {
                    assert!(reason.is_none(), "{held}");
                    break;
                }
                assert!(Instant::now() < deadline, "{held}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            };
            if matches!(exit, PreflightExit::Cancel { .. }) {
                wait_check(Some("storage_unavailable")).await;
                assert!(!start(UnloadAdmission::Checked(None)).await);
                sim.remove_test_storage(1, "BLOCKL8");
            }
            wait_check(None).await;
            assert!(!start(UnloadAdmission::Nominate).await);
            if let PreflightExit::Cancel { changed } = exit {
                let url = format!(
                    "{}/cancel?management_domain={domain}",
                    batch["status_url"].as_str().unwrap()
                );
                sim.hide_identity(Some((map.dt_start, false)));
                let (code, receipt) = send("POST", &url, Value::Null).await;
                assert_eq!(code, StatusCode::OK, "{receipt}");
                assert_eq!(
                    receipt["items"][0]["reason"], "cancel_requested",
                    "{receipt}"
                );
                assert!(!start(UnloadAdmission::Checked(None)).await);
                tokio::time::sleep(Duration::from_millis(1500)).await;
                assert_eq!(pending().await["phase"], "prepared");
                if changed {
                    sim.change_cartridge_identity("T001L8", Uuid::new_v4());
                }
                sim.hide_identity(None);
                loop {
                    let (_, receipt) = send("POST", "/admin/move-batches", input.clone()).await;
                    let item = &receipt["items"][0];
                    if changed && item["state"] == "rejected" {
                        assert_eq!(item["reason"], "original_drive_mount_ended");
                        sim.change_cartridge_identity("T001L8", original_uuid);
                        break;
                    }
                    if !changed && item["state"] == "cancelled" {
                        break;
                    }
                    assert!(Instant::now() < deadline, "{receipt}");
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                assert!(pending().await.is_null());
                assert!(!start(UnloadAdmission::Checked(None)).await);
                assert_eq!(counts(), initial);
                sim.set_inventory_fault(None);
                return;
            }
            if matches!(exit, PreflightExit::Refuse) {
                // A refusal must revoke the grant, even if the drive cannot
                // acknowledge exit yet. Restoring identity cannot undo it.
                sim.set_inventory_fault(Some(InventoryFault::DrivePrUnavailable));
                sim.change_cartridge_identity("T001L8", Uuid::new_v4());
                loop {
                    let held = pending().await;
                    assert_eq!(held["phase"], "prepared", "{held}");
                    if held["preflight_rejection"].is_string() {
                        assert_eq!(held["unload_check"]["command"], json!(command));
                        assert!(held["unload_check"]["verified_by"].is_null());
                        break;
                    }
                    assert!(Instant::now() < deadline, "{held}");
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                sim.change_cartridge_identity("T001L8", original_uuid);
                let url = format!(
                    "{}/cancel?management_domain={domain}",
                    batch["status_url"].as_str().unwrap()
                );
                let (_, receipt) = send("POST", &url, Value::Null).await;
                assert_eq!(receipt["items"][0]["state"], "dispatching", "{receipt}");
                assert_eq!(receipt["items"][0]["reason"], "preflight_stopping");
                assert!(!start(UnloadAdmission::Checked(None)).await);
                tokio::time::sleep(Duration::from_millis(1500)).await;
                assert_eq!(pending().await["unload_check"]["command"], json!(command));
                sim.set_inventory_fault(None);
            } else {
                sim.hide_identity(Some((map.dt_start, false)));
                sim.set_inventory_fault(Some(InventoryFault::ChangerPrUnavailable));
                tokio::time::sleep(Duration::from_millis(2500)).await;
                assert!(pending().await["unload_check"]["verified_by"].is_null());
                assert!(!start(UnloadAdmission::Checked(None)).await);
                sim.set_inventory_fault(Some(InventoryFault::MissingDriveIdentity));
                sim.hide_identity(None);
                wait_check(None).await;
                let other = executor::management::capture_changer(
                    &device,
                    &serial,
                    &drives,
                    4,
                    changer_claim.round,
                )
                .unwrap()
                .barcode("REUSEL8")
                .unwrap()
                .address;
                sim.hide_identity(Some((map.dt_start, false)));
                sim.set_inventory_fault(Some(InventoryFault::UnreadableTag(other)));
                loop {
                    let held = pending().await;
                    if held["error"] == "source_unavailable"
                        && held["unload_check"]["verified_by"].is_null()
                    {
                        break;
                    }
                    assert!(Instant::now() < deadline, "{held}");
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
                assert!(!start(UnloadAdmission::Checked(None)).await);
                catalog
                    .expire_prepared_drive_fixture(&serial, operation)
                    .await;
            }
            loop {
                let (_, status) = send("POST", "/admin/move-batches", input.clone()).await;
                if status["items"][0]["state"] == "rejected" {
                    assert_eq!(status["items"][0]["reason"], "drive_return_refused");
                    break;
                }
                assert!(Instant::now() < deadline, "{status}");
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            assert!(pending().await.is_null());
            assert_eq!(counts(), initial);
            sim.hide_identity(None);
            sim.set_inventory_fault(None);
        })
        .await;
    }
    for (permission, round) in [
        (&drive_permission, reacquired_drive.round + 5),
        (&changer_permission, changer_claim.round),
    ] {
        assert!(permission.renew(
            round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(90)
        ));
    }
    let media = sim
        .changer_as(4)
        .element_media_identity(map.dt_start)
        .unwrap();
    catalog
        .unbound_mount_fixture(&serial, "T001L8", media)
        .await;
    let revise = async |action: &str, expected: Option<Value>| {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"DRV001L8","media_identity":media,"action":action,"expected_revision":expected})).unwrap();
        catalog
            .review_ie_history(&serial, route, domain, operator, &input)
            .await
            .unwrap()["revision"]
            .clone()
    };
    // A complete current 05/24/00 leaves the same cartridge threaded.
    // The next request must still be able to return it to storage.
    sim.reject_unloads_then_reset(true);
    Box::pin(async {
        let publish = async || {
            let sample = executor::management::capture_changer(
                &sim.changer_as(u32::from(changer_claim.node)),
                &serial,
                &drives,
                changer_claim.node,
                changer_claim.round,
            )
            .unwrap();
            catalog
                .record_changer_inventory_sample(
                    &serial,
                    route,
                    changer_claim,
                    &sample.observation,
                    sample.element_placements.as_ref().map(|p| &p.slots),
                )
                .await
                .unwrap();
        };
        publish().await;
        let (mut input, proof) = prepare_drive_return().await;
        input["source_proofs"] = proof["source_proofs"].clone();
        sim.insert_cartridge(SimCartridge::blank("OCCUPYL8", 1 << 20), 1)
            .unwrap();
        // A manual publication can race a pre-insertion sample still being
        // committed by the actor. Wait for its own 30 s inventory cycle so
        // the very first POST must report the occupied home.
        let until = Instant::now() + Duration::from_secs(40);
        loop {
            if let Some(placement) = catalog
                .current_storage_placement(&serial, route, "OCCUPYL8")
                .await
                .unwrap()
            {
                assert_eq!(placement.address, actual_home);
                assert_eq!(placement.claim, changer_claim);
                break;
            }
            assert!(Instant::now() < until, "missing occupied home in changer inventory");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let (_, receipt) = send("POST", "/admin/move-batches", input).await;
        assert_eq!(
            receipt["items"][0]["state"], "waiting_resource",
            "{receipt}"
        );
        assert_eq!(receipt["items"][0]["reason"], "storage_unavailable", "{receipt}");
        assert_eq!(receipt["items"][0]["target"], actual_home);
        assert_eq!(counts(), initial);
        sim.remove_test_storage(1, "OCCUPYL8");
        publish().await;
        // The original issuer stops at the first TUR after persisting the
        // rejection. A reset on the successor's first TUR must stop it too.
        let first = reacquired_drive.round + 5;
        let until = Instant::now() + Duration::from_secs(15);
        while drive_permission.allows(first, Phase::Serving) {
            assert!(Instant::now() < until, "rejected unload did not stop the issuer");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let event = next_event();
        assert!(matches!(event, ExecEvent::Lost { round, .. } if round == first), "{event:?}");
        let pending = async || catalog.pending_move_execution_fixture(namespace, &serial).await;
        let rejected = pending().await;
        assert!(rejected["unload_rejection"].is_object(), "{rejected}");
        let failed = spawn_drive(6, true);
        let (_, event) = recover_actor(&failed, first + 1);
        assert!(matches!(event, ExecEvent::Lost {round, ref reason} if round == first + 1 && reason.contains("0x29")), "{event:?}");
        assert_eq!(pending().await, rejected);
        assert_eq!(counts(), (initial.0 + 1, initial.1));
        drive_actor = spawn_drive(7, false);
        let (permit, event) = recover_actor(&drive_actor, first + 2);
        assert!(matches!(event, ExecEvent::Serving {ref summary, ..} if summary.contains("仍有介质")), "{event:?}");
        let adopted = pending().await;
        assert_eq!(adopted["unload_rejection"], rejected["unload_rejection"]);
        assert_eq!(adopted["unload"]["command"], rejected["unload"]["command"]);
        drive_permission = permit;
        assert!(drive_permission.renew(first + 2, Phase::Serving, Instant::now() + Duration::from_secs(90)));
        let url = format!(
            "{}?management_domain={domain}",
            receipt["status_url"].as_str().unwrap()
        );
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let (_, status) = send("GET", &url, Value::Null).await;
            let item = &status["items"][0];
            if item["state"] == "rejected" {
                assert_eq!(item["reason"], "device_rejected", "{status}");
                assert_eq!(item["execution"]["phase"], "unloading");
                assert_eq!(item["execution"]["unload"]["command"], rejected["unload"]["command"]);
                assert_eq!(item["execution"]["unload"]["settled"], false);
                break;
            }
            assert!(Instant::now() < until, "{status}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        // Draining invalidates the last placement sample. Restore fresh
        // evidence for the next independent identity-dispute scenario.
        publish().await;
    })
    .await;
    sim.reject_unloads_then_reset(false);
    catalog
        .unbound_mount_fixture(&serial, "T001L8", media)
        .await;
    assert_eq!(counts(), (initial.0 + 1, initial.1));
    let initial = counts();
    let (mut stale, proof) = prepare_drive_return().await;
    let (mut disputed, disputed_proof) = prepare_drive_return().await;
    disputed["source_proofs"] = disputed_proof["source_proofs"].clone();
    let revision = revise("dispute", None).await;
    let (_, blocked) = send("POST", "/admin/move-batches", disputed).await;
    assert_eq!(
        blocked["items"][0]["reason"], "identity_unverified",
        "{blocked}"
    );
    assert_eq!(counts(), initial);
    let (_,frozen_receipt)=send("POST","/admin/move-batches/prepare",json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":"homeslot"})).await;
    assert_eq!(
        frozen_receipt["items"][0]["reason"], "identity_unverified",
        "{frozen_receipt}"
    );
    let confirmed = revise("confirm", Some(revision)).await;
    stale["source_proofs"] = proof["source_proofs"].clone();
    let (_, blocked) = send("POST", "/admin/move-batches", stale).await;
    assert_eq!(blocked["items"][0]["state"], "rejected", "{blocked}");
    assert_eq!(
        blocked["items"][0]["reason"], "identity_revision_changed",
        "{blocked}"
    );
    assert_eq!(counts(), initial);
    let (mut input, verified) = prepare_drive_return().await;
    check_foreign_pool("homeslot").await;
    check_foreign_pool("ieslot").await;
    let mut export = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"barcodes":["T001L8"],"library":logical,"location":"ieslot"});
    let (_, rejected) = send("POST", "/admin/move-batches/prepare", export.clone()).await;
    assert_eq!(
        rejected["items"][0]["reason"], "source_in_drive",
        "{rejected}"
    );
    export["source_proofs"] = rejected["source_proofs"].clone();
    let (_, rejected) = send("POST", "/admin/move-batches", export.clone()).await;
    assert_eq!(
        rejected["items"][0]["reason"], "source_in_drive",
        "{rejected}"
    );
    *frozen.lock().unwrap() = Some((media, confirmed));
    // The old published sample still selects this child. Strict live
    // capture must defer only this operation and never publish a partial row.
    sim.set_inventory_fault(Some(InventoryFault::UnreadableTag(map.dt_start)));
    assert!(
        executor::management::capture_changer(
            &sim.changer_as(u32::from(changer_claim.node)),
            &serial,
            &drives,
            4,
            changer_claim.round
        )
        .is_err()
    );
    input["source_proofs"] = verified["source_proofs"].clone();
    let (status, accepted) = send("POST", "/admin/move-batches", input.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let status_url = format!(
        "{}?management_domain={domain}",
        accepted["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    Box::pin(async {
        let wait = async |reason: &str| loop {
            let (_, state) = send("GET", &status_url, Value::Null).await;
            assert_eq!(counts(), initial);
            assert_eq!(
                state["items"][0]["item_id"],
                accepted["items"][0]["item_id"]
            );
            assert_eq!(
                state["items"][0]["queue_deadline"],
                accepted["items"][0]["queue_deadline"]
            );
            assert_eq!(state["status"], "in_progress", "{state}");
            if state["items"][0]["reason"] == reason {
                break state;
            }
            assert!(Instant::now() < deadline, "{state}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        assert_eq!(
            wait("source_unavailable").await["items"][0]["state"],
            "waiting_resource"
        );
        assert!(
            catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await
                .is_null()
        );
        sim.set_inventory_fault(Some(InventoryFault::MissingDriveIdentity));
        loop {
            let pending = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            if pending["phase"] == "prepared" {
                break;
            }
            assert!(Instant::now() < deadline, "{pending}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        // Restore drive identity *before* the changer records a wait.
        // The drive must request a check for its own command and wait.
        sim.set_inventory_fault(Some(InventoryFault::MissingChangerGeneration));
        assert_eq!(
            wait("source_unavailable").await["items"][0]["state"],
            "dispatching"
        );
        let held = loop {
            let held = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            assert_eq!(held["phase"], "prepared", "{held}");
            if held["unload_check"]["command"].is_string() {
                break held;
            }
            assert!(Instant::now() < deadline, "{held}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        assert_eq!(counts(), initial);
        assert!(held["unload_check"]["verified_by"].is_null());
        assert!(held["unload"].is_null());
        let reads = || {
            command_log
                .lock()
                .unwrap()
                .iter()
                .filter(|op| {
                    matches!(
                        **op,
                        crate::scsi::cdb::opcode::LOCATE_16 | crate::scsi::cdb::opcode::READ_6
                    )
                })
                .count()
        };
        let before = reads();
        for kind in [2, 0] {
            assert!(sim.with_cartridge_mut("T001L8", |c| c.medium_type = kind));
            sim.set_inventory_fault(None);
            tokio::time::sleep(Duration::from_millis(2100)).await;
            let row = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            assert_eq!(row["error"], "source_unavailable", "{row}");
            assert_eq!(row["unload_check"], held["unload_check"]);
            assert_eq!(counts(), initial);
            assert_eq!(reads(), before);
        }
        assert!(sim.with_cartridge_mut("T001L8", |c| c.medium_type = 1));
    })
    .await;
    decision.store(DISPUTE_UNLOAD, Ordering::SeqCst);
    sim.set_inventory_fault(None);
    loop {
        let (_, receipt) = send("GET", &status_url, Value::Null).await;
        if receipt["items"][0]["reason"] == "identity_unverified" {
            assert_eq!(receipt["items"][0]["state"], "dispatching");
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(counts(), initial);
    let checkpoint = catalog
        .interrupted_unload_fixture(namespace, &serial, false)
        .await;
    assert_eq!(checkpoint["execution"]["unload"]["unissued"], true);
    assert_eq!(checkpoint["execution"]["unload"]["settled"], false);
    let (_, disputed) = frozen.lock().unwrap().take().unwrap();
    let confirmed = revise("confirm", Some(disputed)).await;
    // A conflicting cartridge must not acquire the original label while
    // UNLOAD is pending, even for a native home with no prior IE history.
    let mut disputed = Value::Null;
    let other = Uuid::new_v4();
    for action in ["dispute", "confirm"] {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"T001L8","media_identity":other,"action":action,"expected_revision":disputed})).unwrap();
        disputed = catalog
            .review_ie_history(&serial, route, domain, operator, &input)
            .await
            .unwrap()["revision"]
            .clone();
    }
    assert_ne!(disputed, confirmed);
    let history_path =
        format!("/libraries/{serial}/admin/shared-ie/media-history?management_domain={domain}");
    let mut confirmation = json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"T001L8","media_identity":media,"action":"confirm","expected_revision":disputed,"drive_return_operation":Uuid::new_v4()});
    let (status, value) = send("POST", &history_path, confirmation.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    assert_eq!(counts(), initial);
    decision.store(OCCUPY_HOME, Ordering::SeqCst);
    confirmation["drive_return_operation"] = accepted["items"][0]["item_id"].clone();
    let (status, value) = send("POST", &history_path, confirmation).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    loop {
        let (_, receipt) = send("GET", &status_url, Value::Null).await;
        assert_eq!(counts(), initial);
        if receipt["items"][0]["reason"] == "storage_unavailable" {
            let held = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            assert_eq!(held["phase"], "unloading");
            assert_eq!(held["unload"]["unissued"], true);
            assert_eq!(
                held["unload"]["command"],
                checkpoint["execution"]["unload"]["command"]
            );
            let url = format!(
                "{}/cancel?management_domain={domain}",
                accepted["status_url"].as_str().unwrap()
            );
            let (_, cancel) = send("POST", &url, Value::Null).await;
            assert_eq!(
                cancel["items"][0]["reason"], "storage_unavailable",
                "{cancel}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    decision.store(DENY_BEFORE_MOVE, Ordering::SeqCst);
    // Slow the identity check after Dispatch consumed the grant. A new
    // owner must be able to distinguish this from an unknown device call.
    sim.set_inventory_fault(Some(InventoryFault::DelayDriveIdentity { skip: 1 }));
    sim.remove_test_storage(1, "BLOCKL8");
    loop {
        let held = catalog
            .pending_move_execution_fixture(namespace, &serial)
            .await;
        assert_eq!(counts(), initial, "{held}");
        if held["error"] == "unload_not_issued" {
            assert_eq!(
                held["unload"]["command"],
                checkpoint["execution"]["unload"]["command"]
            );
            assert_eq!(held["unload"]["unissued"], true);
            assert!(held["unload_check"].is_null());
            let resumed = catalog
                .interrupted_unload_fixture(namespace, &serial, false)
                .await;
            assert_eq!(resumed["execution"]["unload"]["unissued"], true);
            let (_, receipt) = send("GET", &status_url, Value::Null).await;
            assert_eq!(receipt["items"][0]["state"], "dispatching", "{receipt}");
            assert_eq!(
                receipt["items"][0]["reason"], "unload_not_issued",
                "{receipt}"
            );
            sim.set_inventory_fault(Some(InventoryFault::MissingDriveIdentity));
            break;
        }
        assert!(Instant::now() < deadline, "{held}");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    loop {
        let (_, receipt) = send("GET", &status_url, Value::Null).await;
        assert_eq!(counts(), initial);
        if receipt["items"][0]["reason"] == "identity_unverified" {
            assert_eq!(receipt["items"][0]["state"], "dispatching");
            break;
        }
        assert!(Instant::now() < deadline, "{receipt}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    sim.set_inventory_fault(None);
    let assert_unissued_reason = async |reason: &str, staged: bool| {
        let claim = changer_claim;
        let before = loop {
            let held = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            if held["error"] == reason && held["unissued_move"].is_string() == staged {
                break held;
            }
            assert!(Instant::now() < deadline, "{held}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        let job = catalog
            .next_changer_move(&serial, route, claim)
            .await
            .unwrap()
            .unwrap();
        // The UNLOAD already settled. A late refusal of the exact
        // original command must not be merged with the MOVE checkpoint.
        let unload = serde_json::from_value(before["unload"]["command"].clone()).unwrap();
        assert!(
            !catalog
                .record_unload_check(
                    &serial,
                    route,
                    claim,
                    &job.request,
                    Some((crate::managed_catalog::MovePhase::Unloading, unload)),
                    Some("authorization_revoked")
                )
                .await
                .unwrap()
        );
        let task = catalog
            .note_changer_move_failure(&serial, route, claim, &job.request, true, "模拟盘点缺证")
            .await
            .unwrap();
        assert_eq!(task["execution"]["unissued_move"], before["unissued_move"]);
        assert_eq!(task["execution"]["error"], reason);
        let (_, receipt) = send("GET", &status_url, Value::Null).await;
        assert_eq!(receipt["items"][0]["state"], "dispatching", "{receipt}");
        assert_eq!(receipt["items"][0]["reason"], reason, "{receipt}");
        assert_eq!(counts(), (initial.0 + 1, initial.1));
    };
    assert_unissued_reason("authorization_revoked", false).await;
    decision.store(DENY_STAGED_MOVE, Ordering::SeqCst);
    assert_unissued_reason("authorization_revoked", true).await;
    decision.store(FAIL_PREFLIGHT, Ordering::SeqCst);
    assert_unissued_reason("move_not_issued", true).await;
    // Same label and post-UNLOAD generation. A different UUID must
    // prevent staging, even when authorization becomes available again.
    let original = catalog
        .pending_move_execution_fixture(namespace, &serial)
        .await;
    assert!(original["unissued_move"].is_string(), "{original}");
    catalog
        .assert_unload_recovery_identity(namespace, &serial)
        .await;
    sim.change_cartridge_identity("T001L8", Uuid::new_v4());
    decision.store(SWAP_BEFORE_MOVE, Ordering::SeqCst);
    loop {
        let (_, held) = send("GET", &status_url, Value::Null).await;
        assert_eq!(counts(), (initial.0 + 1, initial.1));
        if held["items"][0]["reason"] == "identity_unverified" {
            assert_eq!(held["items"][0]["state"], "dispatching");
            let current = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            assert_eq!(current["unissued_move"], original["unissued_move"]);
            assert_eq!(current["unload"], original["unload"]);
            break;
        }
        assert!(Instant::now() < deadline, "{held}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(decision.load(Ordering::SeqCst), SWAP_BEFORE_MOVE);
    catalog
        .require_unload_recheck_fixture(namespace, &serial)
        .await;
    let held = catalog
        .pending_move_execution_fixture(namespace, &serial)
        .await;
    assert_eq!(held["unload"]["recheck_required"], true, "{held}");
    assert_eq!(held["unissued_move"], original["unissued_move"]);
    sim.change_cartridge_identity("T001L8", media);
    // Now change only the UUID after staging, in the last authorization.
    loop {
        let current = catalog
            .pending_move_execution_fixture(namespace, &serial)
            .await;
        if current["unissued_move"].is_string()
            && current["unissued_move"] != original["unissued_move"]
        {
            assert_eq!(current["unload"], original["unload"]);
            break;
        }
        assert_eq!(counts(), (initial.0 + 1, initial.1));
        assert!(Instant::now() < deadline, "{current}");
        tokio::time::sleep(Duration::from_millis(80)).await;
    }
    assert_eq!(counts(), (initial.0 + 1, initial.1));
    sim.set_inventory_fault(Some(InventoryFault::ExceptionalEmptyDrive(map.dt_start)));
    sim.change_cartridge_identity("T001L8", media);
    decision.store(7, Ordering::SeqCst);
    let move_command = Box::pin(async {
        let claim = changer_claim;
        let held = loop {
            let (_, receipt) = send("GET", &status_url, Value::Null).await;
            assert_eq!(receipt["status"], "in_progress", "{receipt}");
            let pending = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            if counts() == (initial.0 + 1, initial.1 + 1)
                && receipt["items"][0]["state"] == "outcome_unconfirmed"
                && pending["phase"] == "moving"
                && pending["error"].is_string()
            {
                assert_eq!(
                    receipt["items"][0]["state"], "outcome_unconfirmed",
                    "{receipt}"
                );
                break pending;
            }
            assert!(Instant::now() < deadline, "{pending}");
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        let job = catalog
            .next_changer_move(&serial, route, claim)
            .await
            .unwrap()
            .unwrap();
        let sample = executor::management::capture_changer(
            &sim.changer_as(u32::from(changer_claim.node)),
            &serial,
            &drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        assert_eq!(
            sample.observation["unavailable_drives"],
            json!([map.dt_start])
        );
        assert!(
            sample
                .reconcile(job.drive_return.as_ref().unwrap().plan())
                .is_err()
        );
        let blocked = catalog
            .complete_changer_move(
                &serial,
                route,
                claim,
                &job.request,
                &sample.observation,
                (
                    sample.element_placements.as_ref().map(|p| &p.slots),
                    Some(media),
                ),
            )
            .await;
        assert!(matches!(
            blocked.unwrap_err().domain(),
            crate::managed_catalog::CatalogError::Invalid(_)
        ));
        let pending = catalog
            .pending_move_execution_fixture(namespace, &serial)
            .await;
        assert_eq!(pending["command"], held["command"]);
        assert!(pending["command"].is_string());
        assert_eq!(counts(), (initial.0 + 1, initial.1 + 1));
        // A good UUID alone must not pin an uncommittable observation
        // in the worker. The next complete inventory can settle this MOVE.
        sim.set_inventory_fault(Some(InventoryFault::MissingInventoryRevision));
        let device = sim.changer_as(u32::from(changer_claim.node));
        assert!(device.changer_inventory_revision().is_none());
        assert_eq!(device.element_media_identity(actual_home), Some(media));
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let current = catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await;
            assert_eq!(current["command"], held["command"]);
            assert_eq!(current["phase"], "moving");
            assert_eq!(counts(), (initial.0 + 1, initial.1 + 1));
            if current["error"] != held["error"] {
                break;
            }
            assert!(Instant::now() < until, "{current}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // An inventory version does not guarantee a proof for every slot.
        let storage_proof = device.storage_placement(actual_home).unwrap();
        sim.set_inventory_fault(Some(InventoryFault::MissingStoragePlacement(actual_home)));
        let mut sample = executor::management::capture_changer(
            &device,
            &serial,
            &drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        let placements = &mut sample.element_placements.as_mut().unwrap().slots;
        assert!(!placements.contains_key(&actual_home));
        assert_eq!(device.element_media_identity(actual_home), Some(media));
        for missing_slot in [true, false] {
            if !missing_slot {
                // Even a subsequent good identity probe cannot repair a
                // conflicting UUID inside the original inventory.
                placements.insert(actual_home, storage_proof);
                let row = sample.observation["volumes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|v| v["address"] == actual_home)
                    .unwrap();
                row["media_identity"] = json!(Uuid::new_v4());
            }
            let blocked = catalog
                .complete_changer_move(
                    &serial,
                    route,
                    claim,
                    &job.request,
                    &sample.observation,
                    (Some(placements), Some(media)),
                )
                .await;
            assert!(matches!(
                blocked.unwrap_err().domain(),
                crate::managed_catalog::CatalogError::Invalid(_)
            ));
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(
            catalog
                .pending_move_execution_fixture(namespace, &serial)
                .await["command"],
            held["command"]
        );
        let (_, receipt) = send("GET", &status_url, Value::Null).await;
        assert_eq!(receipt["items"][0]["state"], "outcome_unconfirmed");
        let execution = &receipt["items"][0]["execution"];
        assert_eq!(execution["phase"], "moving");
        assert_eq!(execution["command"], held["command"]);
        assert_eq!(execution["unload"]["settled"], true);
        held["command"].clone()
    })
    .await;
    sim.set_inventory_fault(None);
    // The preceding faults deliberately prevent settlement. Measure recovery
    // from the first point a complete inventory can be observed again.
    let recovery_deadline = Instant::now() + Duration::from_secs(8);
    let terminal = loop {
        let (status, receipt) = send("GET", &status_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{receipt}");
        if receipt["status"] == "succeeded" {
            break receipt;
        }
        assert_eq!(receipt["status"], "in_progress", "{receipt}");
        if Instant::now() >= recovery_deadline {
            let claim = changer_claim;
            let job = catalog
                .next_changer_move(&serial, route, claim)
                .await
                .unwrap();
            let execution = job
                .and_then(|job| job.execution)
                .map(|execution| execution.value());
            panic!("归槽未结清：{receipt} {execution:?}");
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    };
    assert_eq!(
        terminal["items"][0]["item_id"],
        verified["items"][0]["item_id"]
    );
    decision.store(0, Ordering::SeqCst);
    assert_eq!(counts(), (initial.0 + 1, initial.1 + 1));
    let confirmed = &terminal["items"][0]["execution"];
    assert_eq!(confirmed["phase"], "confirmed");
    assert_eq!(confirmed["command"], move_command);
    assert_eq!(
        confirmed["unload"]["command"],
        original["unload"]["command"]
    );
    assert_eq!(confirmed["unload"]["settled"], true);
    assert_eq!(terminal["items"][0]["source"], map.dt_start);
    assert_eq!(terminal["items"][0]["target"], actual_home);
    assert_eq!(
        send("POST", "/admin/move-batches", input).await,
        (StatusCode::ACCEPTED, terminal)
    );
    move_neighbor("homeslot").await;
    catalog.set_robot_only_fixture(&serial, false).await;
    drop(drive_actor);
    drop(return_changer);
    drop(drive_permission);
    drop(changer_permission);

    // Pause the worker while the original MOVE is journaled and executed.
    // The controller then records physical access before the arrival receipt.
    use crate::managed_catalog::{
        ExportWork, MoveLocation, MoveLocationKind, MovePlan, SharedIeObservation,
    };
    use crate::scsi::transport::{IeLockState, ScsiTransport};
    let claim = changer_claim;
    let device = sim.changer_as(4);
    let review = async |identity: Uuid, label: &str, expected: Option<Value>| {
        let input=serde_json::from_value(json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":label,"media_identity":identity,"action":if expected.is_some() {"confirm"} else {"dispute"},"expected_revision":expected})).unwrap();
        catalog
            .review_ie_history(&serial, route, domain, operator, &input)
            .await
            .unwrap()["revision"]
            .clone()
    };
    reservation::verify_holder(&device, claim.reservation()).unwrap();
    let publish_replacement = || async {
        let sample = executor::management::capture_changer(
            &device,
            &serial,
            &drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                claim,
                &sample.observation,
                sample.element_placements.as_ref().map(|proof| &proof.slots),
            )
            .await
            .unwrap();
    };
    publish_replacement().await;
    let mut request = json!({"management_domain":domain, "request_id":Uuid::new_v4(),
        "barcodes":["T001L8"], "library":serial, "location":"ieslot"});
    let (status, prepared) = send("POST", "/admin/move-batches/prepare", request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    request["source_proofs"] = prepared["source_proofs"].clone();
    let (status, accepted) = send("POST", "/admin/move-batches", request.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let ExportWork::Waiting(jobs) = catalog
        .shared_export_work(&serial, route, claim, domain)
        .await
        .unwrap()
    else {
        panic!("expected queued export")
    };
    let crate::managed_catalog::QueuedMove::Export(job) = &jobs[0] else {
        panic!()
    };
    let command = Uuid::new_v4();
    let address = map.ie_start;
    let source = actual_home;
    let plan = MovePlan {
        version: 1,
        barcode: "T001L8".into(),
        captured_at: crate::ltfs::label::ltfs_time_now(),
        map: map.clone(),
        source: MoveLocation {
            address: source,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        destination: MoveLocation {
            address,
            kind: MoveLocationKind::ImportExport,
            drive_serial: None,
        },
        home_address: Some(source),
    };
    // A competing MOVE can take the gate after selection. No candidate
    // should reach the slow authorizer while that MOVE needs the actor.
    let mut queued = Vec::new();
    for _ in 0..6 {
        let mut extra = request.clone();
        extra.as_object_mut().unwrap().remove("source_proofs");
        extra["request_id"] = json!(Uuid::new_v4());
        let (_, proof) = send("POST", "/admin/move-batches/prepare", extra.clone()).await;
        extra["source_proofs"] = proof["source_proofs"].clone();
        let (_, batch) = send("POST", "/admin/move-batches", extra).await;
        assert_eq!(batch["items"][0]["state"], "waiting_resource", "{batch}");
        queued.push(batch["status_url"].as_str().unwrap().to_owned());
    }
    let competing = Uuid::new_v4();
    catalog
        .ordinary_move_fixture(namespace, &serial, competing, true)
        .await;
    assert!(
        catalog
            .arm_shared_export(route, claim, job, Ok(&plan))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        matches!(catalog.shared_export_work(&serial,route,claim,domain).await.unwrap(),ExportWork::Waiting(ref ready) if ready.is_empty())
    );
    catalog
        .ordinary_move_fixture(namespace, &serial, competing, false)
        .await;
    assert!(
        matches!(catalog.shared_export_work(&serial,route,claim,domain).await.unwrap(),ExportWork::Waiting(ref ready) if ready.len()==7)
    );
    for url in queued {
        let (_, cancelled) = send(
            "POST",
            &format!("{url}/cancel?management_domain={domain}"),
            Value::Null,
        )
        .await;
        assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    }
    // Cancel after the interlock is acquired, before the MOVE intent commits.
    let gate = catalog
        .arm_shared_export(route, claim, job, Ok(&plan))
        .await
        .unwrap()
        .unwrap();
    let lock = device
        .acquire_ie_lock(address, gate.name(), claim.reservation())
        .unwrap();
    let before = SharedIeObservation::capture(&device, address, source).unwrap();
    let cancel = format!(
        "{}/cancel?management_domain={domain}",
        accepted["status_url"].as_str().unwrap()
    );
    let (status, pending) = send("POST", &cancel, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        pending["items"][0]["reason"], "cancel_requested",
        "{pending}"
    );
    assert!(
        !catalog
            .begin_shared_export_command(route, claim, &gate, command, &before)
            .await
            .unwrap()
    );
    let ExportWork::Pending(cleanup) = catalog
        .shared_export_work(&serial, route, claim, domain)
        .await
        .unwrap()
    else {
        panic!("missing cleanup")
    };
    catalog
        .begin_shared_export_cleanup(
            route,
            claim,
            &cleanup,
            Some(device.ie_lock_state(address, gate.name()).unwrap()),
            crate::managed_catalog::CleanupReason::OriginalOwnerChanged,
            None,
        )
        .await
        .unwrap();
    let ExportWork::Pending(cleanup) = catalog
        .shared_export_work(&serial, route, claim, domain)
        .await
        .unwrap()
    else {
        panic!("missing unlock")
    };
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    let (_, cancelling) = send(
        "GET",
        &format!(
            "{}?management_domain={domain}",
            accepted["status_url"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    for row in [&view["slots"][0]["cleanup"], &cancelling["items"][0]] {
        assert_eq!(row["state"], "unlocking", "{row}");
        assert_eq!(row["reason"], "cancel_requested", "{row}");
    }
    device
        .release_ie_lock(address, gate.name(), lock, claim.reservation())
        .unwrap();
    catalog
        .finish_shared_export(
            route,
            claim,
            &cleanup,
            device.ie_lock_state(address, gate.name()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        send("POST", &cancel, Value::Null).await.1["status"],
        "cancelled"
    );
    let start_export = async || {
        let command = Uuid::new_v4();
        publish_replacement().await;
        let mut request = json!({"management_domain":domain, "request_id":Uuid::new_v4(),
        "barcodes":["T001L8"], "library":serial, "location":"ieslot"});
        let (status, prepared) = send("POST", "/admin/move-batches/prepare", request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{prepared}");
        request["source_proofs"] = prepared["source_proofs"].clone();
        let (status, accepted) = send("POST", "/admin/move-batches", request.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
        let ExportWork::Waiting(jobs) = catalog
            .shared_export_work(&serial, route, claim, domain)
            .await
            .unwrap()
        else {
            panic!("expected queued export")
        };
        let crate::managed_catalog::QueuedMove::Export(job) = &jobs[0] else {
            panic!()
        };
        let gate = catalog
            .arm_shared_export(route, claim, job, Ok(&plan))
            .await
            .unwrap()
            .unwrap();
        let original = gate.name();
        let lock = device
            .acquire_ie_lock(address, original, claim.reservation())
            .unwrap();
        let before = SharedIeObservation::capture(&device, address, source).unwrap();
        assert!(
            catalog
                .begin_shared_export_command(route, claim, &gate, command, &before)
                .await
                .unwrap()
        );
        (gate, command, lock, request)
    };
    let pending_export = async || {
        let ExportWork::Pending(gate) = catalog
            .shared_export_work(&serial, route, claim, domain)
            .await
            .unwrap()
        else {
            panic!("expected pending export")
        };
        gate
    };
    // Manually lose the lock after the batch return. Recover using only
    // the public item receipt, without looking up a single-tape child.
    Box::pin(async {
        let (gate, _, lock, original_request) = start_export().await;
        let transport = sim.changer_as(4);
        let mut robot = crate::changer::commands::MediumChanger::new(&transport);
        robot.load_address_map().unwrap();
        robot.move_medium_once(source, address).unwrap();
        let arrived = SharedIeObservation::capture(&device, address, source).unwrap();
        let snapshot = executor::management::capture_arrival(
            &arrived,
            &serial,
            &drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        catalog
            .confirm_shared_export_command(
                route,
                claim,
                pending_export().await.as_ref(),
                &arrived,
                &snapshot.observation,
                snapshot.element_placements.as_ref().map(|p| &p.slots),
            )
            .await
            .unwrap();
        let original_status = async |state:&str| {
            let (status,batch)=send("POST","/admin/move-batches",original_request.clone()).await;
            assert_eq!(status,StatusCode::ACCEPTED,"{batch}");
            assert_eq!(batch["items"][0]["state"],"succeeded");
            assert_eq!(batch["items"][0]["handoff"],state,"{batch}");
        };
        let check_views = async |state: &str| {
            let logical = catalog.logical_library_view(&serial,route,Some("default")).await.unwrap().unwrap();
            let physical = catalog.shared_ie_physical_view(&serial,route,domain).await.unwrap();
            assert_eq!(physical["slots"][0]["reservation"]["state"],state);
            assert_eq!(logical["shared_ie"]["slots"][0]["state"],state);
            let since = &physical["slots"][0]["reservation"]["awaiting_pickup_since_millis"];
            assert_eq!(since, &logical["shared_ie"]["slots"][0]["awaiting_pickup_since_millis"]);
            assert_eq!(since.is_i64(), state == "awaiting_pickup");
            since.clone()
        };
        check_views("unlocking").await;
        device
            .release_ie_lock(address, gate.name(), lock, claim.reservation())
            .unwrap();
        let unlocking = pending_export().await;
        let released = device.ie_lock_state(address, gate.name()).unwrap();
        let before = chrono::Utc::now().timestamp_millis();
        catalog.finish_shared_export(route, claim, &unlocking, released).await.unwrap();
        let since = check_views("awaiting_pickup").await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(since.as_i64().unwrap() >= before);
        catalog.finish_shared_export(route, claim, &unlocking, released).await.unwrap();
        assert_eq!(check_views("awaiting_pickup").await, since);
        publish_replacement().await;
        let mut body = json!({"management_domain":domain,"request_id":Uuid::new_v4(),"library":logical,"location":"homeslot","barcodes":["T001L8"]});
        let (_, prepared) = send("POST", "/admin/move-batches/prepare", body.clone()).await;
        body["source_proofs"] = prepared["source_proofs"].clone();
        let (_, batch) = send("POST", "/admin/move-batches", body).await;
        assert_eq!(batch["items"][0]["state"], "waiting_resource", "{batch}");
        let url = format!(
            "{}/items/{}?management_domain={domain}",
            batch["status_url"].as_str().unwrap(),
            batch["items"][0]["item_id"].as_str().unwrap()
        );
        let ExportWork::Waiting(ready)=catalog.shared_export_work(&serial,route,claim,domain).await.unwrap() else {panic!()};
        let crate::managed_catalog::QueuedMove::Intake{order,operation}=ready[0] else {panic!()};
        let task = catalog
            .try_arm_queued_return(route, &serial, claim,order,operation)
            .await
            .unwrap()
            .unwrap();
        original_status("dispatching").await;
        let operation = task.request.request_id;
        let target = task.plan.destination.address;
        let token = device
            .acquire_ie_lock(address, operation, claim.reservation())
            .unwrap();
        let before = SharedIeObservation::capture(&device, address, target).unwrap();
        assert!(
            catalog
                .begin_ie_intake_move(route, claim, &task, &before, Uuid::new_v4())
                .await
                .unwrap()
        );
        robot.move_medium_once(address, target).unwrap();
        device
            .release_ie_lock(address, operation, token, claim.reservation())
            .unwrap();
        publish_replacement().await;
        let (status, item) = send("GET", &url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        assert_eq!(item["execution"]["phase"], "moving", "{item}");
        assert_eq!(item["operation"], item["item_id"]);
        assert!(item["execution"].get("lock").is_none());
        let (_,view)=query_gateway(&listener,&serial,domain,&[operator]).await;
        let row=&view["slots"][0]["reservation"];
        assert_eq!(row["state"],"outcome_unconfirmed","{view}");
        assert_eq!(row["move_operation"],item["operation"]);
        assert_eq!(row["command"],item["execution"]["command"]);
        original_status("outcome_unconfirmed").await;
        let reconcile = json!({"request_id":Uuid::new_v4(),"operation":item["operation"],"original_generation":item["handoff_generation"],
            "command":item["execution"]["command"],"evidence_id":domain,"outcome":"inbound_arrived"});
        let (status, settled) = send("POST", &reconciliation_path, reconcile).await;
        assert_eq!(status, StatusCode::OK, "{settled}");
        assert_eq!(send("GET", &url, Value::Null).await.1["state"], "succeeded");
        original_status("returned").await;
        assert_eq!(
            transport
                .command_log()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
                .count(),
            2
        );
    }).await;
    let (gate, command, lock, original_request) = start_export().await;
    let check_pending = async |reason: Option<&str>| {
        let (status, batch) = send("POST", "/admin/move-batches", original_request.clone()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{batch}");
        let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
        for row in [&batch["items"][0], &view["slots"][0]["reservation"]] {
            assert_eq!(row["state"], "outcome_unconfirmed", "{row}");
            assert_eq!(row["command"], json!(command));
            assert_eq!(row["reason"], json!(reason), "{row}");
        }
    };
    check_pending(None).await;
    let identity = device.element_media_identity(source).unwrap();
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    let reservation = &view["slots"][0]["reservation"];
    assert_eq!(reservation["command"], json!(command));
    assert_eq!(reservation["move_operation"], json!(gate.name()));
    let before = SharedIeObservation::capture(&device, address, source).unwrap();
    let revision = review(identity, "PRE001L8", None).await;
    let count_moves = || {
        device
            .command_log()
            .iter()
            .filter(|op| **op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
            .count()
    };
    let initial = count_moves();
    let mut proof = None;
    {
        let mut pending = std::pin::pin!(crate::daemon::changer::shared_ie::issue_shared_export(
            &control, claim, &gate, command, &before, &mut proof
        ));
        assert!(
            std::future::Future::poll(
                pending.as_mut(),
                &mut std::task::Context::from_waker(std::task::Waker::noop())
            )
            .is_pending()
        );
    }
    assert!(proof.as_ref().is_some_and(|p| p.operation == gate.name()
        && p.phase == command
        && p.rejection.is_none()));
    let pending = pending_export().await;
    assert!(matches!(
        pending.phase,
        crate::managed_catalog::DispatchPhase::Moving { .. }
    ));
    crate::daemon::changer::shared_ie::recover_export_fixture(
        &control, claim, &drives, &sim, &pending, proof,
    )
    .await;
    assert_eq!(initial, count_moves());
    assert!(
        matches!(pending_export().await.phase,crate::managed_catalog::DispatchPhase::NotIssued{command:id} if id==command)
    );
    check_pending(Some("move_not_issued")).await;
    let clean = async || {
        let pending = pending_export().await;
        let observed = SharedIeObservation::capture(&device, address, source).unwrap();
        let sample = crate::daemon::executor::management::capture_arrival(
            &observed,
            &serial,
            &drives,
            claim.node,
            claim.round,
        )
        .unwrap();
        catalog
            .begin_shared_export_cleanup(
                route,
                claim,
                &pending,
                Some(device.ie_lock_state(address, gate.name()).unwrap()),
                crate::managed_catalog::CleanupReason::NotIssued,
                Some(crate::managed_catalog::ExportCleanupEvidence {
                    observed: &observed,
                    inventory: &sample.observation,
                    placements: sample.element_placements.as_ref().map(|p| &p.slots),
                }),
            )
            .await
    };
    assert!(clean().await.is_err());
    let confirmed = review(identity, "PRE001L8", Some(revision)).await;
    assert!(clean().await.is_err());
    let mut verify = json!({"request_id":Uuid::new_v4(),"original_generation":gate.name(),"command":command,"barcode":"T001L8","media_identity":identity,"expected_revision":confirmed,"evidence_id":Uuid::new_v4(),"outcome":"export_arrived"});
    assert_eq!(
        send("POST", &reconciliation_path, verify.clone()).await.0,
        StatusCode::CONFLICT
    );
    verify["outcome"] = json!("export_not_issued");
    let receipt = send("POST", &reconciliation_path, verify.clone()).await;
    assert_eq!(receipt.0, StatusCode::OK, "{receipt:?}");
    clean().await.unwrap();
    let (_, cleaning) = send("POST", "/admin/move-batches", original_request.clone()).await;
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert!(view["slots"][0]["reservation"].is_null());
    assert_eq!(view["slots"][0]["cleanup"]["operation"], json!(gate.name()));
    for row in [&cleaning["items"][0], &view["slots"][0]["cleanup"]] {
        assert_eq!(row["state"], "unlocking", "{row}");
        assert_eq!(row["reason"], "move_not_issued", "{row}");
    }
    device
        .release_ie_lock(address, gate.name(), lock, claim.reservation())
        .unwrap();
    catalog
        .finish_shared_export(
            route,
            claim,
            pending_export().await.as_ref(),
            device.ie_lock_state(address, gate.name()).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(send("POST", &reconciliation_path, verify).await, receipt);
    let (gate, command, lock, request) = start_export().await;
    let original = gate.name();
    let check_command = async || {
        catalog
            .shared_export_command_allowed(route, claim, &serial, original, command)
            .await
    };
    assert!(check_command().await.unwrap());
    let identity = device.element_media_identity(source).unwrap();
    let log = device.command_log();
    // The second physical library can reuse a request ID, but cannot
    // restore the identity revision held by the first library's command.
    let other_review = async |action: &str, id: Value, expected: Option<Value>| {
        let input=serde_json::from_value(json!({"request_id":id,"evidence_id":Uuid::new_v4(),"barcode":"OLD003L8","media_identity":identity,"action":action,"expected_revision":expected})).unwrap();
        catalog
            .review_ie_history(&other_serial, other_route, domain, operator, &input)
            .await
            .unwrap()["revision"]
            .clone()
    };
    let revision = other_review("dispute", json!(Uuid::new_v4()), None).await;
    assert!(!check_command().await.unwrap());
    let previous = confirmed;
    let confirmed = other_review("confirm", previous.clone(), Some(revision)).await;
    assert_ne!(confirmed, previous);
    assert!(!check_command().await.unwrap());
    assert_eq!(device.command_log(), log);
    assert!(matches!(
        catalog
            .shared_export_work(&serial, route, claim, domain)
            .await
            .unwrap(),
        ExportWork::Pending(_)
    ));
    // Independent recovery must still handle a physical move with no receipt.
    let evidence = Uuid::new_v4();
    let reconcile = json!({"request_id":Uuid::new_v4(), "address":address,
        "original_generation":original, "command":command, "evidence_id":evidence,
        "outcome":"picked_up_and_deposited"});
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    let mut robot = crate::changer::commands::MediumChanger::new(&device);
    robot.load_address_map().unwrap();
    robot.move_medium_once(source, address).unwrap();
    let verify = json!({"request_id":Uuid::new_v4(),"original_generation":original,"command":command,"barcode":"T001L8","media_identity":identity,"expected_revision":confirmed,"evidence_id":Uuid::new_v4(),"outcome":"export_arrived"});
    let verified = send("POST", &reconciliation_path, verify).await;
    assert_eq!(verified.0, StatusCode::OK, "{verified:?}");
    assert!(check_command().await.is_err());
    publish_replacement().await;
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    device
        .release_ie_lock(address, original, lock, claim.reservation())
        .unwrap();
    assert_eq!(
        device.ie_lock_state(address, original).unwrap(),
        IeLockState::Released(lock)
    );
    device
        .open_ie_door(
            &[address],
            None,
            evidence,
            device.ie_door_revision().unwrap(),
            claim.reservation(),
        )
        .unwrap();
    assert_eq!(sim.remove_from_ie(0).unwrap().barcode, "T001L8");
    sim.insert_into_ie(SimCartridge::blank("T004L8", 1 << 20), 0)
        .unwrap();
    sim.set_ie_station_open(false).unwrap();
    let pending = pending_export().await;
    crate::daemon::changer::shared_ie::recover_export_fixture(
        &control, claim, &drives, &sim, &pending, None,
    )
    .await;
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (_, locked) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(
        locked["slots"][0]["reservation"]["state"],
        "outcome_unconfirmed"
    );
    assert_eq!(
        locked["slots"][0]["reservation"]["operation"],
        json!(original)
    );
    let door = device.ie_door_cycle(evidence).unwrap().unwrap();
    let [removed, inserted] = door.changes.as_slice() else {
        panic!("expected two controller events");
    };
    assert!(door.evidence_complete && !door.open && !removed.inserted && inserted.inserted);
    assert_eq!((removed.address, inserted.address), (address, address));
    *verified_pickup.lock().unwrap() = Some(json!({"evidence_id":evidence, "command":command,
        "original_generation":original, "original":removed.media_identity.unwrap(),
        "replacement":inserted.media_identity.unwrap()}));
    let held = review(identity, "ALT003L8", None).await;
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    review(identity, "ALT003L8", Some(held)).await;
    decision.store(CHANGE_DURING_ATTEST, Ordering::SeqCst);
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(decision.load(Ordering::SeqCst), 0);
    let newer =
        executor::management::capture_changer(&device, &serial, &drives, claim.node, claim.round)
            .unwrap();
    *refresh_for_attestation.lock().unwrap() = Some((
        claim,
        newer.observation,
        newer.element_placements.unwrap().slots,
    ));
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone())
            .await
            .0,
        StatusCode::CONFLICT
    );
    let (_, still_pending) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(
        still_pending["slots"][0]["reservation"]["operation"],
        json!(original)
    );
    if let Some(pid) = fdb_pid {
        let resume = ResumeMatrixFdb(pid);
        pause_for_reconciliation.store(true, Ordering::SeqCst);
        let unavailable = tokio::time::timeout(
            Duration::from_secs(20),
            send("POST", &reconciliation_path, reconcile.clone()),
        )
        .await;
        drop(resume);
        assert_eq!(unavailable.unwrap().0, StatusCode::SERVICE_UNAVAILABLE);
        let (_, pending) = query_gateway(&listener, &serial, domain, &[operator]).await;
        assert_eq!(
            pending["slots"][0]["reservation"]["operation"],
            json!(original)
        );
        assert_eq!(
            pending["slots"][0]["reservation"]["state"],
            "outcome_unconfirmed"
        );
    }
    let (first, duplicate) = tokio::join!(
        send("POST", &reconciliation_path, reconcile.clone()),
        send("POST", &reconciliation_path, reconcile.clone()),
    );
    let (status, receipt) = first;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(duplicate, (StatusCode::OK, receipt.clone()));
    assert_eq!(receipt["status"], "picked_up_and_deposited");
    assert_eq!(receipt["original_generation"], json!(original));
    assert_eq!(receipt["barcode"], "T004L8");
    assert_eq!(
        send("POST", &reconciliation_path, reconcile.clone()).await,
        (StatusCode::OK, receipt.clone())
    );
    let mut changed = reconcile.clone();
    changed["command"] = json!(Uuid::new_v4());
    assert_eq!(
        send("POST", &reconciliation_path, changed).await.0,
        StatusCode::CONFLICT
    );
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(view["slots"][0]["reservation"]["state"], "pending_claim");
    assert_eq!(
        view["slots"][0]["reservation"]["generation"],
        receipt["deposit_generation"]
    );
    assert_eq!(view["slots"][0]["reservation"]["barcode"], "T004L8");
    let (_, finished) = send("POST", "/admin/move-batches", request).await;
    assert_eq!(finished["items"][0]["state"], "succeeded");
    assert_eq!(finished["items"][0]["handoff"], "picked_up");
    assert_eq!(
        device
            .command_log()
            .iter()
            .filter(|&&op| op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
            .count(),
        1
    );

    // Lost lock after an inbound MOVE. A matching barcode alone must not settle it.
    let inbound_path =
        format!("/libraries/{serial}/admin/tapes/T004L8/intake?management_domain={domain}");
    sim.insert_cartridge(SimCartridge::blank("REUSE2L8", 1 << 20), 1)
        .unwrap();
    // The inspected removal also retired T003's claim on 1003.
    sim.insert_cartridge(SimCartridge::blank("REUSE3L8", 1 << 20), 2)
        .unwrap();
    sim.insert_cartridge(SimCartridge::blank("BLOCKER", 1 << 20), 3)
        .unwrap();
    publish_replacement().await;
    let expired_cancel = prepare_submission("T004L8", Uuid::new_v4()).await;
    let (_, queued) = send("POST", &inbound_path, expired_cancel.clone()).await;
    catalog
        .expire_claim_fixture(namespace, &serial, address)
        .await;
    let url = format!(
        "{}/cancel?management_domain={domain}",
        queued["status_url"].as_str().unwrap()
    );
    let (_, ended) = send("POST", &url, Value::Null).await;
    assert_eq!(ended["execution"]["phase"], "expired", "{ended}");
    assert_eq!(send("POST", &inbound_path, expired_cancel).await.1, ended);
    let expiring = prepare_submission("T004L8", Uuid::new_v4()).await;
    let (status, queued) = send("POST", &inbound_path, expiring.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(view["slots"][0]["reservation"]["state"], "waiting_resource");
    let blocker = Uuid::new_v4();
    catalog
        .ordinary_move_fixture(namespace, &serial, blocker, true)
        .await;
    catalog
        .expire_claim_fixture(namespace, &serial, address)
        .await;
    catalog
        .expire_ie_waiters(route, &serial, claim)
        .await
        .unwrap();
    catalog
        .ordinary_move_fixture(namespace, &serial, blocker, false)
        .await;
    let (_, expired) = send("POST", &inbound_path, expiring).await;
    assert_eq!(expired["execution"]["phase"], "expired", "{expired}");
    let waiting = prepare_submission("T004L8", Uuid::new_v4()).await;
    let (status, queued) = send("POST", &inbound_path, waiting.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    assert_eq!(queued["execution"]["phase"], "waiting_resource");
    assert!(queued["target"].is_null());
    assert!(queued["queue_order"].is_u64());
    let frozen = json!({"release":Uuid::new_v4(),"layout_generation":reenable,"slots":{"101":receipt["deposit_generation"]}});
    assert_eq!(
        send("POST", &manifest_path, frozen.clone()).await.0,
        StatusCode::ACCEPTED
    );
    let late = prepare_submission("T004L8", Uuid::new_v4()).await;
    let competing = prepare_submission("T004L8", Uuid::new_v4()).await;
    assert_eq!(
        send("POST", &inbound_path, competing.clone()).await.0,
        StatusCode::CONFLICT
    );
    let cancel = format!(
        "{}/cancel?management_domain={domain}",
        queued["status_url"].as_str().unwrap()
    );
    let (status, cancelled) = send("POST", &cancel, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["execution"]["phase"], "cancelled");
    assert_eq!(
        send("POST", &inbound_path, competing.clone()).await.0,
        StatusCode::ACCEPTED
    );
    assert_eq!(send("POST", &cancel, Value::Null).await.1, cancelled);
    assert_eq!(
        send("POST", &manifest_path, frozen).await.0,
        StatusCode::CONFLICT
    );
    assert!(
        catalog
            .ie_intake_work(route, &serial, claim)
            .await
            .unwrap()
            .is_none()
    );
    robot
        .move_medium_once(map.storage_start + 3, map.dt_start)
        .unwrap();
    publish_replacement().await;
    let replay = catalog
        .ie_intake_preview(
            &serial,
            route,
            domain,
            operator,
            "T004L8",
            &serde_json::from_value(competing.clone()).unwrap(),
        )
        .await
        .unwrap();
    let inbound_id = Uuid::parse_str(competing["operation"].as_str().unwrap()).unwrap();
    let inbound = competing;
    let (status, started) = send("POST", &inbound_path, inbound.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let task = catalog
        .ie_intake_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.request.request_id, inbound_id);
    let resumed = catalog.request_ie_intake(route, &replay).await.unwrap();
    assert_eq!(resumed["operation"], inbound["operation"]);
    assert_eq!(resumed["execution"]["phase"], "locking");
    let (status, value) = send("POST", &inbound_path, late).await;
    assert_eq!(status, StatusCode::CONFLICT, "{value}");
    let (_, view) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(view["slots"][0]["reservation"]["state"], "dispatching");
    let home = task.plan.destination.address;
    assert_eq!(home, map.storage_start + 3);
    // Drop the first proof write after the preflight failed. The same
    // executor must finish the original request without submitting MOVE.
    Box::pin(crate::daemon::changer::interrupt_intake_fixture(
        &control, claim, &config, &drives, &sim,
    ))
    .await;
    let (_, refused) = send("POST", &inbound_path, inbound).await;
    assert_eq!(refused["execution"]["phase"], "refused", "{refused}");
    let inbound_id = Uuid::new_v4();
    let inbound = prepare_submission("T004L8", inbound_id).await;
    let (status, started) = send("POST", &inbound_path, inbound.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let task = catalog
        .ie_intake_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    let token = device
        .acquire_ie_lock(address, inbound_id, claim.reservation())
        .unwrap();
    let before = SharedIeObservation::capture(&device, address, home).unwrap();
    let command = Uuid::new_v4();
    assert!(
        catalog
            .begin_ie_intake_move(route, claim, &task, &before, command)
            .await
            .unwrap()
    );
    use crate::managed_catalog::IntakeProof;
    let current = async || {
        catalog
            .ie_intake_work(route, &serial, claim)
            .await
            .unwrap()
            .unwrap()
    };
    catalog
        .update_ie_intake(route, claim, &current().await, IntakeProof::NotIssued)
        .await
        .unwrap();
    let held = current().await;
    let identity = device.element_media_identity(address).unwrap();
    let revision = review(identity, "ALT004L8", None).await;
    let sample =
        executor::management::capture_changer(&device, &serial, &drives, claim.node, claim.round)
            .unwrap();
    let observed = SharedIeObservation::capture(&device, address, home).unwrap();
    let settle = async || {
        catalog
            .update_ie_intake(
                route,
                claim,
                &held,
                IntakeProof::Position {
                    observed: &observed,
                    inventory: &sample.observation,
                    storage: sample.element_placements.as_ref().map(|p| &p.slots),
                },
            )
            .await
    };
    assert!(settle().await.is_err());
    review(identity, "ALT004L8", Some(revision)).await;
    assert!(settle().await.is_err());
    assert!(current().await == held);
    device
        .release_ie_lock(address, inbound_id, token, claim.reservation())
        .unwrap();
    publish_replacement().await;
    let unissued = json!({"request_id":Uuid::new_v4(),"operation":inbound_id,"original_generation":receipt["deposit_generation"],"command":command,"evidence_id":logical,"outcome":"inbound_not_executed"});
    decision.store(CHANGE_DURING_ATTEST, Ordering::SeqCst);
    assert_eq!(
        send("POST", &reconciliation_path, unissued.clone()).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(decision.load(Ordering::SeqCst), 0);
    let (status, not_executed) = send("POST", &reconciliation_path, unissued.clone()).await;
    assert_eq!(status, StatusCode::OK, "{not_executed}");
    assert_eq!(not_executed["execution"]["phase"], "refused");
    let inbound_id = Uuid::new_v4();
    let inbound = prepare_submission("T004L8", inbound_id).await;
    let (status, started) = send("POST", &inbound_path, inbound.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let task = catalog
        .ie_intake_work(route, &serial, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task.request.request_id, inbound_id);
    let home = task.plan.destination.address;
    let token = device
        .acquire_ie_lock(address, inbound_id, claim.reservation())
        .unwrap();
    let before = SharedIeObservation::capture(&device, address, home).unwrap();
    let command = Uuid::new_v4();
    assert!(
        catalog
            .begin_ie_intake_move(route, claim, &task, &before, command)
            .await
            .unwrap()
    );
    assert_eq!(
        send("POST", &reconciliation_path, unissued).await.1,
        not_executed
    );
    robot.move_medium_once(address, home).unwrap();
    device
        .release_ie_lock(address, inbound_id, token, claim.reservation())
        .unwrap();
    let mut input = json!({"request_id":Uuid::new_v4(),"operation":inbound_id,"original_generation":receipt["deposit_generation"],"command":command,"evidence_id":Uuid::new_v4(),"outcome":"inbound_arrived"});
    let original = sim.cartridge("T004L8").unwrap();
    assert!(sim.with_cartridge_mut("T004L8", |t| *t = SimCartridge::blank("T004L8", 1 << 20)));
    publish_replacement().await;
    assert_eq!(
        send("POST", &reconciliation_path, input.clone()).await.0,
        StatusCode::CONFLICT
    );
    assert!(sim.with_cartridge_mut("T004L8", |t| *t = original));
    publish_replacement().await;
    assert_eq!(
        send("POST", &reconciliation_path, input.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    input["evidence_id"] = json!(operator);
    let history_path =
        format!("/libraries/{serial}/admin/shared-ie/media-history?management_domain={domain}");
    let dispute = json!({"request_id":Uuid::new_v4(),"evidence_id":Uuid::new_v4(),"barcode":"OLD004L8","media_identity":inserted.media_identity.unwrap(),"action":"dispute"});
    let (status, held) = send("POST", &history_path, dispute.clone()).await;
    assert_eq!(status, StatusCode::OK, "{held}");
    assert_eq!(send("POST", &history_path, dispute.clone()).await.1, held);
    assert_eq!(
        send("POST", &reconciliation_path, input.clone()).await.0,
        StatusCode::CONFLICT
    );
    let mut resolution = dispute;
    resolution["action"] = json!("confirm");
    resolution["request_id"] = json!(Uuid::new_v4());
    resolution["evidence_id"] = json!(Uuid::new_v4());
    assert_eq!(
        send("POST", &history_path, resolution.clone()).await.0,
        StatusCode::CONFLICT
    );
    resolution["expected_revision"] = held["revision"].clone();
    assert_eq!(
        send("POST", &history_path, resolution).await.0,
        StatusCode::OK
    );
    let (status, settled) = send("POST", &reconciliation_path, input.clone()).await;
    assert_eq!(status, StatusCode::OK, "{settled}");
    assert_eq!(settled["execution"]["phase"], "succeeded");
    assert_eq!(send("POST", &reconciliation_path, input).await.1, settled);
    assert_eq!(send("POST", &inbound_path, inbound).await.1, settled);
    assert_eq!(
        device
            .command_log()
            .iter()
            .filter(|&&op| op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
            .count(),
        3
    );

    let last_auth_count = requests.load(Ordering::SeqCst);

    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_address = tcp.local_addr().unwrap();
    let untrusted_app = router(Arc::new(Context {
        config: config.clone(),
        catalog: catalog.clone(),
        routes: routes.clone(),
        requests: Semaphore::new(1),
    }));
    let tcp_server = tokio::spawn(async move { axum::serve(tcp, untrusted_app).await.unwrap() });
    let tcp_client = tokio::net::TcpStream::connect(tcp_address).await.unwrap();
    assert_eq!(
        query(tcp_client, &serial, domain, &[operator]).await.0,
        StatusCode::UNAUTHORIZED
    );
    tcp_server.abort();

    let mut wrong_peer = config;
    wrong_peer.listen = root.join("other-ingress");
    wrong_peer.gateway_uid = uid ^ 1;
    let wrong_listener = wrong_peer.listen.clone();
    tokio::task::spawn_blocking(move || serve(wrong_peer, catalog, routes))
        .await
        .unwrap()
        .unwrap();
    let mut wrong_peer = UnixStream::connect(&wrong_listener).await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(1), wrong_peer.read(&mut [0u8; 1]))
        .await
        .unwrap();
    assert!(matches!(read, Ok(0)) || read.unwrap_err().kind() == io::ErrorKind::ConnectionReset);
    assert_eq!(requests.load(Ordering::SeqCst), last_auth_count);
    authorizer.abort();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要全新隔离 FDB_TEST_CLUSTER 和 root Unix 对端"]
async fn local_cluster_reuses_identity_and_rejects_impersonation() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    assert!(catalog.local_ie_identity(false).await.is_err());
    let (a, b) = tokio::join!(
        catalog.local_ie_identity(true),
        catalog.local_ie_identity(true)
    );
    let (domain, operator) = a.unwrap();
    assert_eq!((domain, operator), b.unwrap());
    assert_ne!(domain, operator);
    assert!(
        catalog
            .bind_shared_ie_management_domain(domain)
            .await
            .is_err()
    );
    let path = std::env::temp_dir().join(Uuid::new_v4().to_string());
    let config = SharedIeGatewayConfig::local(path.clone(), domain, operator).unwrap();
    assert!(
        !config
            .verify_issuance(operator, Some(json!({})))
            .await
            .unwrap()
    );
    assert!(
        authorize_scopes(&config, Uuid::new_v4(), "move", &[1])
            .await
            .is_err()
    );
    let (serial, route, _, _) = native_route(&catalog).await;
    let mut intent = json!({"version":1,"operation":Uuid::new_v4(),"release":Uuid::new_v4()});
    let plain = serde_json::from_value(intent.clone()).unwrap();
    config
        .authorize_layout_change(operator, &serial, &plain)
        .await
        .unwrap();
    intent["history_manifest"] = json!([]);
    let history = serde_json::from_value(intent).unwrap();
    assert!(
        config
            .authorize_layout_change(operator, &serial, &history)
            .await
            .is_err()
    );
    let second = path.with_extension("peer");
    let other = SharedIeGatewayConfig::local(second.clone(), domain, operator).unwrap();
    let routes = BTreeMap::from([(serial.clone(), route)]);
    tokio::task::spawn_blocking(move || {
        serve(config, catalog.clone(), routes.clone())?;
        serve(other, catalog, routes)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        query_gateway(&path, "UNKNOWN", domain, &[operator]).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        query_gateway(&path, "UNKNOWN", domain, &[]).await.0,
        StatusCode::NOT_FOUND
    );
    let request = hyper::Request::get("/admin/shared-ie/domain")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (status, value) = exchange(UnixStream::connect(&path).await.unwrap(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["management_domain"], json!(domain));
    let first_path = path.clone();
    let second_path = second.clone();
    tokio::task::spawn_blocking(move || {
        use crate::client::fdb::{FdbClient, MoveBatchRequest};
        let first = FdbClient::new([format!("unix:{}", first_path.display())]).unwrap();
        let peer = FdbClient::new([format!("unix:{}", second_path.display())]).unwrap();
        assert_eq!(first.local_ie_domain().unwrap(), domain);
        assert_eq!(peer.local_ie_domain().unwrap(), domain);
        let report = first.shared_ie_status(domain, &serial).unwrap();
        assert!(report["layout_generation"].is_null());
        assert_eq!(report["evidence"]["inventory"], "unavailable");
        assert!(peer.shared_ie_status(Uuid::new_v4(), &serial).is_err());
        let mut request = MoveBatchRequest {
            management_domain: domain,
            request_id: Uuid::new_v4(),
            barcodes: vec!["T001".into()],
            location: "ieslot".into(),
            library: Some(serial),
            pool: None,
        };
        let prepared = first.prepare_move_batch(request.clone()).unwrap();
        assert_eq!(
            prepared.receipt(),
            peer.prepare_move_batch(request.clone()).unwrap().receipt()
        );
        request.management_domain = Uuid::new_v4();
        assert!(peer.prepare_move_batch(request).is_err());
    })
    .await
    .unwrap();
    std::fs::remove_file(second).unwrap();
    std::fs::remove_file(path).unwrap();
}

fn serve(
    config: SharedIeGatewayConfig,
    catalog: Arc<ManagedCatalog>,
    routes: BTreeMap<String, ActiveLibraryRoute>,
) -> io::Result<()> {
    let file = config.listen.with_extension("json");
    let value = if config.local_root.is_some() {
        json!({"local_root":true,"listen":config.listen})
    } else {
        json!({"listen":config.listen,"gateway_uid":config.gateway_uid,"authorizer":config.authorizer,"authorizer_uid":config.authorizer_uid,"management_domain":config.management_domain})
    };
    std::fs::write(&file, value.to_string())?;
    let prepared = Gateway::prepare(&file, &catalog);
    std::fs::remove_file(file)?;
    prepared?.serve(catalog, routes)
}

async fn native_route(catalog: &ManagedCatalog) -> (String, ActiveLibraryRoute, Uuid, Vec<Value>) {
    let serial = format!("GW-{}", Uuid::new_v4());
    let challenge = Uuid::new_v4();
    let barriers: Vec<_> = (1..=3).map(|node| json!({"version":1,"library_serial":serial,
        "challenge":challenge,"node_id":node,"term":7,"leader":2,"role":if node==2 {"Leader"} else {"Follower"},
        "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
        "applied_index":92,"executor_absent":true,"catalog_pending":false,"shutting_down":false,
        "catalog_empty":true,"devices":[serial,"SIMDRV0000"]})).collect();
    let proof =
        crate::managed_catalog::verify_native_barriers(&serial, challenge, &barriers).unwrap();
    let route = catalog
        .initialize_native_drive_library(Uuid::new_v4(), &proof)
        .await
        .unwrap();
    (serial, route, challenge, barriers)
}

impl SharedIeGatewayConfig {
    pub(in crate::daemon) fn test_admin(domain: Uuid, operator: Uuid) -> Self {
        Self::local("/tmp/unused-ie-test.sock".into(), domain, operator).unwrap()
    }
}

#[tokio::test]
async fn inbound_conflicts_describe_original_request_retry_policy() {
    for (failure, code, retryable) in [
        (CatalogError::PoolBusy, "shared_ie_busy", true),
        (
            CatalogError::OwnerFenced,
            "shared_ie_owner_unverified",
            true,
        ),
        (
            CatalogError::IdempotencyMismatch,
            "shared_ie_request_conflict",
            false,
        ),
        (
            CatalogError::Invalid("internal"),
            "shared_ie_door_conflict",
            false,
        ),
    ] {
        let reply = door_error("LIB", Uuid::new_v4(), "request_intake", failure);
        assert_eq!(reply.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(reply.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"error":code,"retryable":retryable})
        );
    }
}
