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
            assert!(matches!(request["action"].as_str(), Some("inspect_shared_ie" | "configure_shared_ie")));
            assert!(request["scopes"] == json!([{"library_serial":expected_serial}])
                || request["scopes"] == json!([{"library_serial":expected_other}]));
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

    let operation = Uuid::new_v4();
    let release = Uuid::new_v4();
    let logical = Uuid::new_v4();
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
    assert_eq!(requests.load(Ordering::SeqCst), 9);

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
