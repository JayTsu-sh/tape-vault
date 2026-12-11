use super::*;
use crate::daemon::executor::{self, DeviceKind, DeviceProvider, ManagedDevice};
use crate::managed_catalog::DeviceClaim;
use crate::scsi::{
    reservation,
    sim::{SimCartridge, SimLibrary},
};
use axum::routing::post;
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncReadExt;

struct OfflineDevices<'a> {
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
                dev: Box::new(self.library.changer_as(2)),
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，网关和授权服务仅使用本机 Unix socket"]
async fn unix_gateway_requires_peer_identity_and_current_authorization() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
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
    let config = SharedIeGatewayConfig {
        listen: root.join("ingress"),
        gateway_uid: uid,
        authorizer: root.join("auth"),
        authorizer_uid: uid,
        management_domain: domain,
    };
    let logical = Uuid::new_v4();
    let expected_serial = serial.clone();
    let expected_other = other_serial.clone();
    let requests = Arc::new(AtomicUsize::new(0));
    let decision = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let behavior = decision.clone();
    let allow = Router::new().route("/v1/authorize", post(move |request: Request| {
        let expected_serial = expected_serial.clone();
        let expected_other = expected_other.clone();
        let counter = counter.clone();
        let behavior = behavior.clone();
        async move {
            let bytes = axum::body::to_bytes(request.into_body(), 4096).await.unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request["principal"], json!(operator));
            assert_eq!(request["management_domain"], json!(domain));
            assert!(matches!(request["action"].as_str(), Some("inspect_shared_ie" | "configure_shared_ie" | "move" | "query_move" | "cancel_move" | "pickup" | "deposit" | "intake" | "handoff_shared_ie" | "inspect_remove")));
            assert!(request["scopes"] == json!([{"library_serial":expected_serial}])
                || request["scopes"] == json!([{"library_serial":expected_other}])
                || request["scopes"] == json!([{"library_serial":expected_serial,"logical_library":logical}])
                || request["scopes"] == json!([{"library_serial":expected_serial,"lock_domain":"physical_station","ie_slots":[101]}]));
            let mode = behavior.load(Ordering::SeqCst);
            let allow = mode != 1 && (mode != 3 || request["action"] == "inspect_shared_ie");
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
    let submit = |target: &str, address: u16| {
        let request = hyper::Request::post(format!(
            "/libraries/{target}/admin/shared-ie/layout-intents?management_domain={domain}"
        ))
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(PRINCIPAL, operator.to_string())
        .body(Full::new(Bytes::from(
            json!({"version":1,"operation":operation,
                "release":release,"expected_generation":null,"slots":[{"address":address,
                    "station":"front","logical_libraries":[logical]}]})
            .to_string(),
        )))
        .unwrap();
        let listener = &listener;
        async move { exchange(UnixStream::connect(listener).await.unwrap(), request).await }
    };
    decision.store(3, Ordering::SeqCst);
    assert_eq!(submit(&serial, 102).await.0, StatusCode::FORBIDDEN);
    decision.store(0, Ordering::SeqCst);
    let (status, receipt) = submit(&serial, 101).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(receipt["operation"], json!(operation));
    assert_eq!(receipt["release"], json!(release));
    assert_eq!(receipt["status"], "awaiting_offline_inventory");
    assert_eq!(submit(&serial, 101).await, (StatusCode::ACCEPTED, receipt));
    assert_eq!(submit(&serial, 102).await.0, StatusCode::CONFLICT);
    assert_eq!(submit(&other_serial, 101).await.0, StatusCode::CONFLICT);
    let (_, after_intent) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(after_intent["layout_generation"], Value::Null);
    assert_eq!(after_intent["slots"], json!([]));
    assert_eq!(requests.load(Ordering::SeqCst), 16);

    let sim = SimLibrary::new(1, 4, 1);
    sim.enable_changer_pr();
    let provider = OfflineDevices {
        serial: &serial,
        library: &sim,
        revoke_on_open: None,
    };
    let namespace = route.route.namespace;
    let apply = || {
        executor::apply_shared_ie_layout_offline(
            &catalog, &serial, namespace, operation, &config, &provider,
        )
    };
    assert!(apply().await.is_err());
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
    assert_eq!(active["slots"][0]["logical_libraries"], json!([logical]));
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
    let layout_request = |operation: Uuid, expected: Uuid, slots: Value, restore: Value| {
        let mut intent = json!({"version":1,"operation":operation,"release":release,
            "expected_generation":expected,"slots":slots,"exclusive_restore":restore});
        if intent["slots"]
            .as_array()
            .is_some_and(|slots| !slots.is_empty())
        {
            intent["history_manifest"] = json!([]);
        }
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
    let rollback = Uuid::new_v4();
    assert_eq!(
        layout_request(rollback, operation, json!([]), json!({"102":logical}))
            .await
            .0,
        StatusCode::CONFLICT,
    );
    assert_eq!(
        layout_request(rollback, operation, json!([]), json!({"101":logical}))
            .await
            .0,
        StatusCode::ACCEPTED,
    );
    let restored = executor::apply_shared_ie_layout_offline(
        &catalog, &serial, namespace, rollback, &config, &provider,
    )
    .await
    .unwrap();
    assert_eq!(restored["layout_generation"], json!(rollback));
    let restored_view = catalog
        .logical_library_view(&serial, route, Some("default"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restored_view["logical_library"]["resources"]["ie_slots"],
        json!([101])
    );
    let (_, inactive) = query_gateway(&listener, &serial, domain, &[operator]).await;
    assert_eq!(inactive["slots"], json!([]));
    let reenable = Uuid::new_v4();
    assert_eq!(
        layout_request(
            reenable,
            rollback,
            json!([{"address":101,"station":"front","logical_libraries":[logical]}]),
            json!({})
        )
        .await
        .0,
        StatusCode::ACCEPTED,
    );
    executor::apply_shared_ie_layout_offline(
        &catalog, &serial, namespace, reenable, &config, &provider,
    )
    .await
    .unwrap();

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
            .record_changer_inventory_sample(
                &serial,
                route,
                changer_claim,
                &sample.observation,
                sample.storage_placements.as_ref().map(|proof| &proof.slots),
            )
            .await
            .unwrap();
    };
    publish().await;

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
    assert_eq!(send("POST", "/admin/move-batches", body).await.1, read);

    use crate::daemon::{
        executor::{ExecEvent, ExecRequest},
        net::NodeInput,
        permission::{Permission, Phase},
    };
    use std::sync::mpsc;
    use std::time::Instant;
    let (events, received) = mpsc::channel();
    let medium = sim.clone();
    let actor = crate::daemon::changer::spawn_changer_actor_with_shared_ie(
        control.clone(),
        drives.clone(),
        3,
        events,
        true,
        Some(config.clone()),
        move || Ok(Box::new(medium.changer_as(3))),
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
            assert_eq!(batch["items"][1]["state"], "waiting_resource", "{batch}");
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
    sim.set_ie_station_open(false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, pickup) = send("GET", &pickup_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{pickup}");
        if pickup["result"] == "picked_up" {
            break;
        }
        assert!(Instant::now() < deadline, "{pickup}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    let deposit_path = format!("/libraries/{serial}/admin/ie-deposits?management_domain={domain}");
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
    let intake_path =
        format!("/libraries/{serial}/admin/tapes/T001L8/intake?management_domain={domain}");
    let (status, refused) = send(
        "POST",
        &intake_path,
        json!({"request_id":Uuid::new_v4(),"logical_library":Uuid::new_v4()}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    let intake_request = json!({"request_id":Uuid::new_v4(),"logical_library":logical});
    let (status, intake) = send("POST", &intake_path, intake_request.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{intake}");
    assert_eq!(intake["target"], 1001);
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

    let new_intake_path =
        format!("/libraries/{serial}/admin/tapes/T003L8/intake?management_domain={domain}");
    let (status, receipt) = send(
        "POST",
        &new_intake_path,
        json!({"request_id":Uuid::new_v4(),"logical_library":logical}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{receipt}");
    assert_eq!(
        receipt["target"], 1003,
        "the out-of-library tape still owns 1002"
    );
    let new_intake_url = format!(
        "{}?management_domain={domain}",
        receipt["status_url"].as_str().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (status, terminal) = send("GET", &new_intake_url, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{terminal}");
        if terminal["execution"]["phase"] == "succeeded" {
            break;
        }
        assert!(Instant::now() < deadline, "{terminal}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let single_move = |location: &'static str| async move {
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
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let (status, batch) = send("GET", &url, Value::Null).await;
            assert_eq!(status, StatusCode::OK, "{batch}");
            if batch["status"] == "succeeded" {
                return (url, batch);
            }
            assert!(Instant::now() < deadline, "{batch}");
            tokio::time::sleep(Duration::from_millis(55)).await;
        }
    };
    let (out_url, _) = single_move("ieslot").await;
    let (_, returned) = single_move("homeslot").await;
    assert_eq!(returned["items"][0]["target"], 1003);
    let (_, export) = send("GET", &out_url, Value::Null).await;
    assert_eq!(export["items"][0]["handoff"], "returned");

    let (_, replacement) = single_move("ieslot").await;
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
