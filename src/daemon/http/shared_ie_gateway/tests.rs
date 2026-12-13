use super::*;
use axum::routing::post;
use serde_json::Value;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncReadExt;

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
    let config = SharedIeGatewayConfig {
        local_root: None,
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
            assert!(matches!(request["action"].as_str(), Some("review_ie_history" | "inspect_shared_ie" | "configure_shared_ie" | "move" | "query_move" | "cancel_move" | "pickup" | "deposit" | "intake" | "cancel_intake" | "handoff_shared_ie" | "inspect_remove" | "reconcile_shared_ie")));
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
    {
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
        assert_eq!(requests.load(Ordering::SeqCst), 16);
    }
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
