use super::*;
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
