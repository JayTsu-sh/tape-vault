use super::*;
use crate::daemon::http::DynamicLibraryRegistry;
use crate::daemon::multilib::LibraryConfig;
use serde_json::Value;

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
    let serial = format!("GW-{}", Uuid::new_v4());
    let namespace = Uuid::new_v4();
    let route = catalog
        .onboard_test_library(&serial, namespace)
        .await
        .unwrap();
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
    let registry = DynamicLibraryRegistry::new_empty();
    let first_registry = registry.clone();
    let peer_registry =
        DynamicLibraryRegistry::from_routes(BTreeMap::from([(serial.clone(), route)]));
    tokio::task::spawn_blocking(move || {
        serve(config, catalog.clone(), first_registry)?;
        serve(other, catalog, peer_registry)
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
    assert_eq!(
        query_gateway(&path, &serial, domain, &[]).await.0,
        StatusCode::OK
    );
    registry.upsert_metadata_route(
        LibraryConfig {
            changer_serial: serial.clone(),
            changer_target_port: None,
            drive_serials: vec![format!("DRV-{namespace}")],
        },
        route,
        None,
    );
    assert_eq!(
        query_gateway(&path, &serial, domain, &[]).await.0,
        StatusCode::OK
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

#[tokio::test]
#[ignore = "需要全新隔离 FDB_TEST_CLUSTER，无硬件操作"]
async fn unscoped_move_preparation_rejects_a_stale_library_snapshot() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (domain, operator) = catalog.local_ie_identity(true).await.unwrap();
    let serial = format!("GW-{}", Uuid::new_v4());
    let route = catalog
        .onboard_test_library(&serial, Uuid::new_v4())
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial, route)]);
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: vec!["T001".into()],
        location: "ieslot".into(),
        library: None,
        pool: None,
    };
    let preview = catalog
        .preview_move_batch(&routes, operator, &request)
        .await
        .unwrap();

    let second = format!("GW-{}", Uuid::new_v4());
    catalog
        .onboard_test_library(&second, Uuid::new_v4())
        .await
        .unwrap();

    assert!(
        catalog
            .prepare_move_batch(&routes, operator, &request, &preview, &BTreeSet::new())
            .await
            .is_err_and(|error| matches!(error.domain(), CatalogError::OwnerFenced))
    );
    assert!(
        catalog
            .preview_move_batch(&routes, operator, &request)
            .await
            .is_err_and(|error| matches!(error.domain(), CatalogError::OwnerFenced))
    );
}

fn serve(
    config: SharedIeGatewayConfig,
    catalog: Arc<ManagedCatalog>,
    registry: DynamicLibraryRegistry,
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
    prepared?.serve(catalog, registry)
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和 root Unix 对端；无硬件操作"]
async fn shared_ie_reads_committed_receipts_without_local_library_attachment() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let (domain, operator) = catalog.local_ie_identity(true).await.unwrap();
    let a = format!("GW-A-{}", Uuid::new_v4());
    let b = format!("GW-B-{}", Uuid::new_v4());
    let ns = Uuid::new_v4();
    let route_a = catalog
        .onboard_test_library(&a, Uuid::new_v4())
        .await
        .unwrap();
    let route_b = catalog.onboard_test_library(&b, ns).await.unwrap();
    let (door, intake) = catalog
        .seed_completed_shared_ie_receipts(&b, ns, domain, operator)
        .await;
    let directory = std::env::temp_dir().join(format!("ie-read-{}", Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let owner_socket = directory.join("owner.sock");
    let partial_socket = directory.join("partial.sock");
    let owner = SharedIeGatewayConfig::local(owner_socket.clone(), domain, operator).unwrap();
    let partial = SharedIeGatewayConfig::local(partial_socket.clone(), domain, operator).unwrap();
    let local_routes = DynamicLibraryRegistry::from_routes(BTreeMap::from([(a, route_a)]));
    let full = DynamicLibraryRegistry::from_routes(BTreeMap::from([(b.clone(), route_b)]));
    tokio::task::spawn_blocking(move || {
        serve(owner, catalog.clone(), full)?;
        serve(partial, catalog, local_routes)
    })
    .await
    .unwrap()
    .unwrap();

    async fn request(
        socket: &FilePath,
        method: hyper::Method,
        endpoint: &str,
        domain: Uuid,
    ) -> (StatusCode, Value) {
        exchange(
            UnixStream::connect(socket).await.unwrap(),
            hyper::Request::builder()
                .method(method)
                .uri(format!("{endpoint}?management_domain={domain}"))
                .header("host", "localhost")
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
    }

    let prefix = format!("/libraries/{b}/admin");
    let queries = [
        format!("{prefix}/shared-ie"),
        format!("{prefix}/ie-door-operations/{door}"),
        format!("{prefix}/ie-intakes/{intake}"),
    ];
    for endpoint in queries {
        let (status, expected) =
            request(&owner_socket, hyper::Method::GET, &endpoint, domain).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {expected}");
        let (status, found) = request(&partial_socket, hyper::Method::GET, &endpoint, domain).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {found}");
        assert_eq!(found, expected);
    }
    let missing = format!("{prefix}/ie-door-operations/{}", Uuid::new_v4());
    let (status, json) = request(&partial_socket, hyper::Method::GET, &missing, domain).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"], "door_operation_not_found");
    let (status, json) = request(
        &partial_socket,
        hyper::Method::GET,
        "/libraries/UNKNOWN/admin/shared-ie",
        domain,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"], "library_not_found");
    let (status, json) = request(
        &partial_socket,
        hyper::Method::GET,
        &format!("{prefix}/shared-ie"),
        Uuid::new_v4(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json["error"], "management_domain_mismatch");
    let (status, json) = request(
        &partial_socket,
        hyper::Method::POST,
        &format!("{prefix}/ie-intakes/{intake}/cancel"),
        domain,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json["error"], "library_not_found");
    std::fs::remove_file(owner_socket).unwrap();
    std::fs::remove_file(partial_socket).unwrap();
    std::fs::remove_dir(directory).unwrap();
}
