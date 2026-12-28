//! Opt-in private FDB and loopback HTTP only; no device provider or EE process.
use super::*;
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use uuid::Uuid;

async fn request(address: &str, path: &str, ns: Option<&str>) -> (u16, Value) {
    request_method("GET", address, path, ns).await
}
async fn request_method(method: &str, address: &str, path: &str, ns: Option<&str>) -> (u16, Value) {
    let socket = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(socket))
        .await
        .unwrap();
    let connection = tokio::spawn(async move {
        let _ = connection.await;
    });
    let mut request = hyper::Request::builder()
        .method(method)
        .uri(path)
        .header("host", address);
    if let Some(ns) = ns {
        request = request.header("x-tapers-catalog-namespace", ns);
    }
    let response = sender
        .send_request(
            request
                .body(http_body_util::Empty::<bytes::Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    let code = response.status().as_u16();
    let raw = response.into_body().collect().await.unwrap().to_bytes();
    connection.abort();
    (
        code,
        serde_json::from_slice(&raw)
            .unwrap_or_else(|_| json!({"raw":String::from_utf8_lossy(&raw)})),
    )
}
async fn seed_assignment(
    db: &foundationdb::Database,
    ns: Uuid,
    pool: Uuid,
    serial: &str,
    barcode: &str,
    offline: bool,
) {
    let component = |raw: &[u8]| {
        let mut value = raw.to_vec();
        value.extend_from_slice(b"\0\0");
        value
    };
    let mut suffix = component(serial.as_bytes());
    suffix.extend_from_slice(&component(barcode.as_bytes()));
    let mut primary = b"tape-rs/catalog/22/d/".to_vec();
    primary.extend_from_slice(&suffix);
    let volume = offline.then(Uuid::new_v4);
    let mut record = vec![0; if volume.is_some() { 60 } else { 44 }];
    record[0] = 1;
    record[1] = u8::from(volume.is_some());
    record[2..18].copy_from_slice(ns.as_bytes());
    record[18..34].copy_from_slice(pool.as_bytes());
    record[34..42].copy_from_slice(&(if offline { 2u64 } else { 1u64 }).to_be_bytes());
    record[42] = u8::from(!offline);
    record[43] = u8::from(offline);
    let mut index = b"tape-rs/catalog/22/e/".to_vec();
    index.extend_from_slice(ns.as_bytes());
    index.push(2);
    index.extend_from_slice(pool.as_bytes());
    index.extend_from_slice(&suffix);
    let mut identity = vec![serial.len() as u8];
    identity.extend_from_slice(serial.as_bytes());
    identity.push(barcode.len() as u8);
    identity.extend_from_slice(barcode.as_bytes());
    let tr = db.create_trx().unwrap();
    if let Some(volume) = volume {
        record[44..60].copy_from_slice(volume.as_bytes());
        let mut attributes = b"tape-rs/catalog/22/@/".to_vec();
        attributes.extend_from_slice(ns.as_bytes());
        attributes.push(b'Y');
        attributes.extend_from_slice(&suffix);
        attributes.extend_from_slice(volume.as_bytes());
        tr.set(&attributes, br#"{"offline_message":"device maintenance"}"#);
        let mut placement_key = b"tape-rs/catalog/22/b/".to_vec();
        placement_key.extend_from_slice(volume.as_bytes());
        let mut placement = vec![1];
        placement.extend_from_slice(ns.as_bytes());
        placement.extend_from_slice(pool.as_bytes());
        placement.extend_from_slice(&identity);
        tr.set(&placement_key, &placement);
        let mut reverse = b"tape-rs/catalog/22/c/".to_vec();
        reverse.extend_from_slice(&suffix);
        tr.set(&reverse, volume.as_bytes());
    }
    tr.set(&primary, &record);
    tr.set(&index, &identity);
    tr.commit().await.unwrap();
}
#[test]
#[ignore = "显式隔离FDB_TEST_CLUSTER；仅合成管理事实和loopback HTTP，不访问设备"]
fn native_library_and_tape_queries_use_fdb_facts_without_legacy_projection() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run_queries(&cluster));
}
async fn run_queries(cluster: &str) {
    let catalog = Arc::new(ManagedCatalog::open(Some(cluster)).unwrap());
    let ns = Uuid::new_v4();
    let serial = format!("QUERY-{ns}");
    let route = catalog
        .init_test_whole_library_route(&serial, ns)
        .await
        .unwrap();
    let ctx = Arc::new(Context {
        catalog: catalog.clone(),
        registry: http::DynamicLibraryRegistry::from_routes(BTreeMap::from([(
            serial.clone(),
            route,
        )])),
        discover_replica_member_routes: false,
        owner: None,
        upload_budget: None,
        range_uploads: Default::default(),
        notify_streams: Arc::new(Semaphore::new(1)),
        notify_requests: Arc::new(Semaphore::new(1)),
        admin_requests: Arc::new(Semaphore::new(32)),
    });
    let busy = ctx
        .admin_requests
        .clone()
        .try_acquire_many_owned(32)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        axum::serve(listener, metadata_router(ctx)).await.unwrap();
    });
    let base = format!("/libraries/{serial}/admin");
    let logical = format!("{base}/logical-libraries");
    let target = format!("{logical}/{}", Uuid::new_v4());
    for (method, path) in [
        ("POST", format!("{base}/pools")),
        ("POST", logical.clone()),
        ("PATCH", target.clone()),
        ("DELETE", target),
        ("GET", logical),
    ] {
        let (code, body) = request_method(method, &address, &path, Some(&ns.to_string())).await;
        assert_eq!(code, 503, "{method} {path}: {body}");
        if method == "GET" {
            assert!(body.get("dispatched").is_none());
        } else {
            assert_eq!(
                body["error"], "writer_route_unavailable",
                "{method} {path}: {body}"
            );
            assert_eq!(body["dispatched"], false);
        }
    }
    drop(busy);
    let (code, value) = request(&address, "/admin/libraries", None).await;
    assert_eq!(
        code, 200,
        "native library list must use real FDB route: {value}"
    );
    assert_eq!(value["items"][0]["library_serial"], serial);
    assert_eq!(value["items"][0]["namespace"], ns.to_string());
    assert!(value["items"][0]["inventory"].is_null());
    let prefix = format!("/libraries/{serial}/admin");
    let (code, value) = request(
        &address,
        &format!("{prefix}/library"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 200);
    assert!(value["library"]["inventory"].is_null());
    assert!(value["library"]["active_node"].is_null());
    let (code, value) = request(&address, &format!("{prefix}/tapes"), Some(&ns.to_string())).await;
    assert_eq!(code, 200);
    assert_eq!(value["items"], json!([]));
    let epoch = route.initial_owner_epoch;
    let first_pool = crate::managed_catalog::PoolRecord {
        id: Uuid::new_v4(),
        library_serial: serial.clone(),
        name: "archive alpha".into(),
        file_limit: 200000,
        created_at_millis: 1_793_405_000_123,
        revision: 1,
        policy: Default::default(),
    };
    let second_pool = crate::managed_catalog::PoolRecord {
        id: Uuid::new_v4(),
        name: "other".into(),
        ..first_pool.clone()
    };
    for pool in [&first_pool, &second_pool] {
        catalog
            .create_active_pool(&serial, route, epoch, pool)
            .await
            .unwrap();
    }
    // Synthetic records model future native assignments. The staging-only
    // assign API must continue rejecting Active namespaces; do not relax it.
    let db = foundationdb::Database::new(Some(cluster)).unwrap();
    for (barcode, pool, offline) in [
        ("AOFFL8", first_pool.id, true),
        ("T003L8", first_pool.id, false),
        ("T100L8", second_pool.id, false),
        ("ZLASTL8", second_pool.id, false),
    ] {
        seed_assignment(&db, ns, pool, &serial, barcode, offline).await;
    }
    let observed_at = crate::ltfs::label::ltfs_time_now();
    let physical=(0..105).rev().map(|i|json!({"barcode":format!("T{i:03}L8"),"address":1001+i,"element_type":2,"medium_type":1,"source_address":null,"home_slot":i+1})).collect::<Vec<_>>();
    let observation = json!({"num_of_slots":8,"num_of_ieslots":1,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,"owner":2,"round":epoch,"observed_at":observed_at,"volumes":physical,"drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]});
    catalog
        .record_active_library_inventory(&serial, route, epoch, &observation)
        .await
        .unwrap();
    // A valid intermediate pair can have different sample times.
    catalog
        .record_library_monitor(&serial, route, epoch, "2026-11-01T00:00:00Z", None)
        .await
        .unwrap();
    let (code, view) = request(
        &address,
        &format!("{prefix}/library"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(view["library"]["num_of_volumes"], 105);
    let (code, drives) =
        request(&address, &format!("{prefix}/drives"), Some(&ns.to_string())).await;
    assert_eq!(code, 200, "{drives}");
    assert_eq!(drives["items"][0]["serial"], "SIMDRV0000");
    assert_eq!(drives["items"][0]["policy"]["revision"], 0);
    assert!(drives["inventory_observation"]["observed_at"].is_string());
    let (code, drive) = request(
        &address,
        &format!("{prefix}/drives/SIMDRV0000"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(drive["item"], drives["items"][0]);
    let (code, nodes) = request(&address, &format!("{prefix}/nodes"), Some(&ns.to_string())).await;
    assert_eq!(code, 200);
    assert_eq!(
        nodes["items"],
        json!([]),
        "metadata-only mode cannot invent nodes"
    );
    for resource in ["drives", "nodes"] {
        assert_eq!(
            request(&address, &format!("{prefix}/{resource}"), None)
                .await
                .0,
            409
        );
        assert_eq!(
            request(
                &address,
                &format!("{prefix}/{resource}/missing"),
                Some(&ns.to_string())
            )
            .await
            .0,
            404
        );
    }
    assert!(
        view["library"]["inventory_owner_current"]
            .as_bool()
            .unwrap()
    );
    assert_ne!(
        view["library"]["inventory"]["observed_at"],
        view["library"]["monitor"]["last_attempt"]
    );
    let mut after = None;
    let mut items = Vec::new();
    let mut first_cursor = None;
    loop {
        let path = format!(
            "{prefix}/tapes?limit=7{}",
            after
                .as_ref()
                .map(|v| format!("&after={v}"))
                .unwrap_or_default()
        );
        let (code, page) = request(&address, &path, Some(&ns.to_string())).await;
        assert_eq!(code, 200, "{page}");
        assert!(page["items"].as_array().unwrap().len() <= 7);
        items.extend(page["items"].as_array().unwrap().clone());
        let next = page["next"].as_str().map(str::to_owned);
        if first_cursor.is_none() {
            first_cursor = next.clone();
        }
        assert!(next.is_none() || next != after);
        after = next;
        if after.is_none() {
            break;
        }
    }
    let expected = std::iter::once("AOFFL8".to_owned())
        .chain((0..105).map(|i| format!("T{i:03}L8")))
        .chain(std::iter::once("ZLASTL8".to_owned()))
        .collect::<Vec<_>>();
    assert_eq!(
        items
            .iter()
            .map(|v| v["barcode"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(items[0]["presence"], "not_observed");
    assert_eq!(items[0]["assignment"]["online"], false);
    assert_eq!(items[0]["assignment"]["blacklisted"], true);
    assert_eq!(
        catalog
            .active_resource_policy(&serial, route, "tape", "AOFFL8")
            .await
            .unwrap()["offline_message"],
        "device maintenance"
    );
    assert_eq!(items[0]["offline_message"], "device maintenance");
    assert!(
        items
            .iter()
            .all(|v| v["health"].is_null() && v["capacity"].is_null())
    );
    for selector in [first_pool.id.to_string(), "archive%20alpha".into()] {
        let (code, page) = request(
            &address,
            &format!("{prefix}/tapes?pool={selector}"),
            Some(&ns.to_string()),
        )
        .await;
        assert_eq!(code, 200, "{page}");
        assert_eq!(page["items"].as_array().unwrap().len(), 2);
        assert_eq!(page["items"][0]["barcode"], "AOFFL8");
        assert_eq!(page["items"][1]["barcode"], "T003L8");
    }
    for query in [
        "limit=0".to_owned(),
        "limit=101".into(),
        "limit=1&limit=2".into(),
        "unknown=x".into(),
        format!("after={}&pool={}", first_cursor.unwrap(), first_pool.id),
    ] {
        assert_eq!(
            request(
                &address,
                &format!("{prefix}/tapes?{query}"),
                Some(&ns.to_string())
            )
            .await
            .0,
            400
        );
    }
    assert_eq!(
        request(&address, &format!("{prefix}/tapes"), None).await.0,
        409
    );
    assert_eq!(
        request(
            &address,
            &format!("{prefix}/library"),
            Some(&Uuid::new_v4().to_string())
        )
        .await
        .0,
        409
    );
    assert_eq!(
        request(
            &address,
            &format!("{prefix}/tapes/UNKNOWN"),
            Some(&ns.to_string())
        )
        .await
        .0,
        404
    );
    let (code, value) = request(
        &address,
        &format!("{prefix}/tapes/T003L8"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(
        value["tape"]["assignment"]["pool"],
        first_pool.id.to_string()
    );
    assert_eq!(
        request(
            &address,
            &format!("{prefix}/tapes/T003L8?pool={}", second_pool.id),
            Some(&ns.to_string())
        )
        .await
        .0,
        404
    );
    let mut inventory_key = b"tape-rs/catalog/22/O/".to_vec();
    inventory_key.extend_from_slice(serial.as_bytes());
    inventory_key.extend_from_slice(b"\0\0/inventory/");
    inventory_key.extend_from_slice(ns.as_bytes());
    let tr = db.create_trx().unwrap();
    let original = tr
        .get(&inventory_key, false)
        .await
        .unwrap()
        .unwrap()
        .to_vec();
    tr.set(&inventory_key, b"corrupt-cache");
    tr.commit().await.unwrap();
    let (code, error) = request(
        &address,
        &format!("{prefix}/library"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 500);
    assert_eq!(error["retryable"], false);
    let tr = db.create_trx().unwrap();
    assert_eq!(
        tr.get(&inventory_key, false)
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        b"corrupt-cache"
    );
    tr.set(&inventory_key, &original);
    tr.commit().await.unwrap();
    // The public HTTP client must preserve the chosen namespace and scope.
    let (client_address, client_serial, client_ns, client_pool) = (
        address.clone(),
        serial.clone(),
        ns.to_string(),
        first_pool.id.to_string(),
    );
    tokio::task::spawn_blocking(move || {
        let client = crate::client::fdb::FdbClient::new([client_address]).unwrap();
        assert_eq!(
            client.libraries(None).unwrap()["items"][0]["library_serial"],
            client_serial
        );
        assert_eq!(
            client.library(&client_serial, &client_ns).unwrap()["library"]["num_of_volumes"],
            105
        );
        let first = client
            .tape_page(&client_serial, &client_ns, None, None)
            .unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), 100);
        let second = client
            .tape_page(&client_serial, &client_ns, None, first["next"].as_str())
            .unwrap();
        assert_eq!(second["items"].as_array().unwrap().len(), 7);
        assert!(second["next"].is_null());
        assert_eq!(
            client
                .tape_page(&client_serial, &client_ns, Some(&client_pool), None)
                .unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            client
                .tape(&client_serial, &client_ns, Some(&client_pool), "AOFFL8")
                .unwrap()["tape"]["assignment"]["online"],
            false
        );
        assert!(
            client
                .library(&client_serial, &Uuid::new_v4().to_string())
                .is_err()
        );
    })
    .await
    .unwrap();
    let spool = std::env::temp_dir().join(format!("tapers-query-http-{ns}"));
    let files = crate::daemon::file_service::FileService::new(spool.clone()).unwrap();
    let status = Arc::new(std::sync::Mutex::new(crate::daemon::node::RaftNodeStatus {
        id: 2,
        executor: Some(crate::daemon::state::Executor {
            node: 2,
            round: epoch,
            term: 7,
            fenced: true,
        }),
        executor_ready: true,
        catalog_frozen_index: Some(route.frozen_index),
        ..Default::default()
    }));
    let (exec, execution_requests) = std::sync::mpsc::channel();
    let (node, node_requests) = std::sync::mpsc::channel();
    let _http = Arc::new(RuntimeContext {
        files: files.clone(),
        status: status.clone(),
        exec: std::sync::Mutex::new(exec),
        node: std::sync::Mutex::new(node),
        client_addrs: HashMap::new(),
        wait_timeout: std::time::Duration::from_secs(1),
    });
    let owner_ctx = Arc::new(Context {
        catalog: catalog.clone(),
        registry: http::DynamicLibraryRegistry::from_static(
            BTreeMap::from([(serial.clone(), route)]),
            BTreeMap::from([(serial.clone(), status.clone())]),
            Vec::new(),
            std::collections::BTreeSet::new(),
            Vec::new(),
            String::new(),
        ),
        upload_budget: None,
        range_uploads: Default::default(),
        discover_replica_member_routes: false,
        owner: Some(DeviceRuntime {
            peers: HashMap::from([
                (1, "a:7411".into()),
                (2, "b:7411".into()),
                (3, "c:7411".into()),
            ]),
            requests: Arc::new(Semaphore::new(1)),
        }),
        notify_streams: Arc::new(Semaphore::new(1)),
        notify_requests: Arc::new(Semaphore::new(1)),
        admin_requests: Arc::new(Semaphore::new(32)),
    });
    let view = queries::library_view(&owner_ctx, &serial, route, true)
        .await
        .unwrap();
    assert_eq!(view["active_node"], 2);
    assert_eq!(view["nodes"].as_array().unwrap().len(), 3);
    assert!(view.to_string().find("nodegroup").is_none());
    assert!(
        view["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v.get("group").is_none())
    );
    status.lock().unwrap().catalog_pending = true;
    assert!(
        queries::library_view(&owner_ctx, &serial, route, true)
            .await
            .unwrap()["active_node"]
            .is_null()
    );
    status.lock().unwrap().catalog_pending = false;
    let mut pool_key = b"tape-rs/catalog/22/T/".to_vec();
    pool_key.extend_from_slice(ns.as_bytes());
    pool_key.extend_from_slice(first_pool.id.as_bytes());
    let tr = db.create_trx().unwrap();
    let saved_pool = tr.get(&pool_key, false).await.unwrap().unwrap().to_vec();
    tr.clear(&pool_key);
    tr.commit().await.unwrap();
    for path in [format!("{prefix}/tapes"), format!("{prefix}/tapes/AOFFL8")] {
        let (code, error) = request(&address, &path, Some(&ns.to_string())).await;
        assert_eq!(
            code, 500,
            "stored assignment references a missing pool: {error}"
        );
        assert_eq!(error["retryable"], false);
    }
    let tr = db.create_trx().unwrap();
    assert!(tr.get(&pool_key, false).await.unwrap().is_none());
    tr.set(&pool_key, &saved_pool);
    tr.commit().await.unwrap();
    let mut assignment_key = b"tape-rs/catalog/22/d/".to_vec();
    assignment_key.extend_from_slice(serial.as_bytes());
    assignment_key.extend_from_slice(b"\0\0AOFFL8\0\0");
    let tr = db.create_trx().unwrap();
    let saved_assignment = tr
        .get(&assignment_key, false)
        .await
        .unwrap()
        .unwrap()
        .to_vec();
    let mut wrong_assignment = saved_assignment.clone();
    wrong_assignment[2..18].copy_from_slice(Uuid::new_v4().as_bytes());
    tr.set(&assignment_key, &wrong_assignment);
    tr.commit().await.unwrap();
    assert_eq!(
        request(
            &address,
            &format!("{prefix}/tapes/AOFFL8"),
            Some(&ns.to_string())
        )
        .await
        .0,
        500
    );
    let tr = db.create_trx().unwrap();
    assert_eq!(
        tr.get(&assignment_key, false)
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        wrong_assignment
    );
    tr.set(&assignment_key, &saved_assignment);
    tr.commit().await.unwrap();
    catalog
        .claim_active_owner_epoch(&serial, epoch + 1)
        .await
        .unwrap();
    let (code, value) = request(
        &address,
        &format!("{prefix}/library"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(value["library"]["inventory_owner_current"], false);
    assert_eq!(value["library"]["inventory"]["round"], epoch);
    assert!(
        queries::library_view(&owner_ctx, &serial, route, true)
            .await
            .unwrap()["active_node"]
            .is_null()
    );
    assert!(execution_requests.try_recv().is_err());
    assert!(node_requests.try_recv().is_err());
    drop(owner_ctx);
    drop(files);
    std::fs::remove_dir_all(spool).unwrap();
    let mut head_key = b"tape-rs/catalog/22/~/".to_vec();
    head_key.extend_from_slice(ns.as_bytes());
    head_key.extend_from_slice(serial.as_bytes());
    head_key.extend_from_slice(b"\0\0h");
    let tr = db.create_trx().unwrap();
    let before_head = tr.get(&head_key, false).await.unwrap().map(|v| v.to_vec());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let fail_root = std::env::temp_dir().join(format!("tapers-query-unavailable-{ns}"));
    std::fs::create_dir(&fail_root).unwrap();
    let fail_path = fail_root.join("unavailable.cluster");
    std::fs::write(
        &fail_path,
        format!(
            "query:{}@{}",
            Uuid::new_v4().simple(),
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let unavailable = Arc::new(Context {
        catalog: Arc::new(ManagedCatalog::open(Some(fail_path.to_str().unwrap())).unwrap()),
        registry: http::DynamicLibraryRegistry::from_routes(BTreeMap::from([(
            serial.clone(),
            route,
        )])),
        discover_replica_member_routes: false,
        owner: None,
        upload_budget: None,
        range_uploads: Default::default(),
        notify_streams: Arc::new(Semaphore::new(1)),
        notify_requests: Arc::new(Semaphore::new(1)),
        admin_requests: Arc::new(Semaphore::new(32)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let failed_address = listener.local_addr().unwrap().to_string();
    let failed_server = tokio::spawn(async move {
        axum::serve(listener, metadata_router(unavailable))
            .await
            .unwrap();
    });
    let (code, error) = request(
        &failed_address,
        &format!("{prefix}/library"),
        Some(&ns.to_string()),
    )
    .await;
    assert_eq!(code, 503);
    assert_eq!(error["retryable"], true);
    failed_server.abort();
    std::fs::remove_dir_all(fail_root).unwrap();
    let tr = db.create_trx().unwrap();
    assert_eq!(
        tr.get(&head_key, false).await.unwrap().map(|v| v.to_vec()),
        before_head,
        "管理查询不能生成事件或修改确认进度"
    );
    server.abort();
}

#[test]
#[ignore = "显式隔离 FDB_TEST_CLUSTER 和回环 HTTP，不访问设备"]
fn metadata_route_cache_miss_obeys_admin_budget() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
            let ns = Uuid::new_v4();
            let serial = format!("MISS-{ns}");
            catalog.onboard_test_library(&serial, ns).await.unwrap();
            let ctx = Arc::new(Context {
                catalog,
                registry: http::DynamicLibraryRegistry::new_empty(),
                discover_replica_member_routes: true,
                owner: None,
                upload_budget: None,
                range_uploads: Default::default(),
                notify_streams: Arc::new(Semaphore::new(1)),
                notify_requests: Arc::new(Semaphore::new(1)),
                admin_requests: Arc::new(Semaphore::new(1)),
            });
            let busy = ctx.admin_requests.clone().try_acquire_owned().unwrap();
            let app = metadata_router(ctx.clone()).layer(axum::middleware::from_fn_with_state(
                (ctx.clone(), None),
                refresh_metadata_only_routes_middleware,
            ));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let path = format!("/libraries/{serial}/admin/context");
            assert_eq!(request(&address, &path, None).await.0, 503);
            assert!(!ctx.contains_route(&serial));
            drop(busy);
            assert_eq!(request(&address, &path, None).await.0, 200);
            assert!(ctx.contains_route(&serial));
            server.abort();
        });
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，仅使用 loopback HTTP 和 FDB，不访问设备"]
fn library_tasks_read_original_receipts_without_device_ownership() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
            let ns = Uuid::new_v4();
            let serial = format!("TASK-{ns}");
            let drive = format!("DRIVE-{ns}");
            let route = catalog
                .onboard_test_library_with_drives(&serial, ns, &[&drive])
                .await
                .unwrap();
            let operation = Uuid::new_v4();
            let preview = catalog
                .preview_drive_ha_release(&serial, route)
                .await
                .unwrap();
            let mut other_cluster = preview.basis.clone();
            other_cluster.cluster = "00".repeat(32);
            assert_ne!(preview.basis.cluster, other_cluster.cluster);
            assert!(matches!(
                catalog
                    .begin_drive_ha_release_with_preview(
                        &serial,
                        route,
                        operation,
                        Some(&other_cluster),
                    )
                    .await,
                Err(crate::managed_catalog::CatalogError::ReleasePreviewChanged)
            ));
            for _ in 0..2 {
                let receipt = catalog
                    .begin_drive_ha_release_with_preview(
                        &serial,
                        route,
                        operation,
                        Some(&preview.basis),
                    )
                    .await
                    .unwrap();
                assert_eq!(receipt.operation, operation);
            }
            let mut changed_basis = preview.basis;
            changed_basis.previous = Some(Uuid::new_v4());
            assert!(matches!(
                catalog
                    .begin_drive_ha_release_with_preview(
                        &serial,
                        route,
                        operation,
                        Some(&changed_basis),
                    )
                    .await,
                Err(crate::managed_catalog::CatalogError::IdempotencyMismatch)
            ));

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let app = metadata_only_router(catalog.clone(), BTreeMap::new());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (code, list) = request(
                &address,
                &format!("/admin/libraries/{serial}/lifecycle-tasks"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{list}");
            let items = list["items"].as_array().unwrap();
            assert_eq!(items.len(), 2, "{list}");
            let handoff = format!("/admin/library-tasks/handoff:{serial}:{ns}:{operation}");
            let (code, mut shown) = request(&address, &handoff, None).await;
            assert_eq!(code, 200, "{shown}");
            assert_eq!(shown, items[1]);
            let (code, onboard) = request(
                &address,
                &format!("/admin/library-tasks/onboard:{serial}:{ns}"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{onboard}");
            assert_eq!(onboard, items[0]);
            assert_eq!(
                request(
                    &address,
                    &format!("/admin/library-tasks/onboard:{serial}:{}", Uuid::new_v4()),
                    None
                )
                .await
                .0,
                404
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let scoped = listener.local_addr().unwrap().to_string();
            let app = metadata_only_scoped_router(
                catalog.clone(),
                BTreeMap::from([(serial.clone(), route)]),
                Some(serial.clone()),
            );
            let scoped_server =
                tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (code, original) = request(
                &scoped,
                &format!("/libraries/{serial}/admin/library/handoffs/{operation}"),
                Some(&ns.to_string()),
            )
            .await;
            assert_eq!(code, 200, "{original}");
            assert_eq!(request(&scoped, &handoff, None).await.0, 200);
            let other = format!(
                "/admin/library-tasks/handoff:{serial}:{}:{operation}",
                Uuid::new_v4()
            );
            assert_eq!(request(&scoped, &other, None).await.0, 404);
            shown.as_object_mut().unwrap().remove("task_id");
            shown.as_object_mut().unwrap().remove("kind");
            assert_eq!(shown, original);
            scoped_server.abort();

            // Simulate a detached catalog route, preserving the original receipt.
            let db = foundationdb::Database::new(Some(&cluster)).unwrap();
            let tr = db.create_trx().unwrap();
            let mut active_key = b"tape-rs/catalog/22/A/".to_vec();
            active_key.extend_from_slice(serial.as_bytes());
            active_key.extend_from_slice(b"\0\0");
            assert!(tr.get(&active_key, false).await.unwrap().is_some());
            tr.clear(&active_key);
            tr.commit().await.unwrap();
            let (code, history) = request(&address, &handoff, None).await;
            assert_eq!(code, 200, "{history}");
            assert_eq!(history, items[1]);
            let (code, detached) = request(
                &address,
                &format!("/admin/libraries/{serial}/lifecycle-tasks"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{detached}");
            assert_eq!(detached["items"], list["items"]);
            assert_eq!(detached["active_management"], false);
            let tr = db.create_trx().unwrap();
            for prefix in [
                b"tape-rs/catalog/22/\x84/L/".as_slice(),
                b"tape-rs/catalog/22/\x85/A/",
                b"tape-rs/catalog/22/z/",
                b"tape-rs/catalog/22/x/",
            ] {
                let key = [prefix, serial.as_bytes(), b"\0\0"].concat();
                assert!(tr.get(&key, false).await.unwrap().is_some());
                tr.clear(&key);
            }
            for device in [&serial, &drive] {
                let key = [
                    b"tape-rs/catalog/22/\x84/D/".as_slice(),
                    device.as_bytes(),
                    b"\0\0",
                ]
                .concat();
                tr.clear(&key);
            }
            tr.commit().await.unwrap();

            let mut next = String::new();
            loop {
                let (code, unregistered) =
                    request(&address, &format!("/admin/library-tasks{next}"), None).await;
                assert_eq!(code, 200, "{unregistered}");
                if unregistered["libraries"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(serial))
                {
                    break;
                }
                let after = unregistered["next"]
                    .as_str()
                    .expect("serial must be in history");
                let following = format!("?after={after}");
                assert_ne!(next, following);
                next = following;
            }
            let (code, history) = request(
                &address,
                &format!("/admin/libraries/{serial}/lifecycle-tasks"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{history}");
            assert_eq!(history["items"], list["items"]);
            assert_eq!(history["management_namespace"], Value::Null);

            let replacement = Uuid::new_v4();
            let replacement_route = catalog
                .onboard_test_library_with_drives(&serial, replacement, &[&drive])
                .await
                .unwrap();
            let (code, history) = request(
                &address,
                &format!("/admin/libraries/{serial}/lifecycle-tasks"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{history}");
            let items = history["items"].as_array().unwrap();
            assert_eq!(items.len(), 3, "{history}");
            assert!(items.contains(&onboard));
            assert!(
                items
                    .iter()
                    .any(|item| item["task_id"] == format!("handoff:{serial}:{ns}:{operation}"))
            );
            assert_eq!(history["management_namespace"], replacement.to_string());
            let (code, point) = request(
                &address,
                &format!("/admin/library-tasks/onboard:{serial}:{ns}"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{point}");
            assert_eq!(point, onboard);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let scoped = listener.local_addr().unwrap().to_string();
            let app = metadata_only_scoped_router(
                catalog,
                BTreeMap::from([(serial.clone(), replacement_route)]),
                Some(serial.clone()),
            );
            let scoped_server =
                tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let (code, old) = request(&scoped, &handoff, None).await;
            assert_eq!(code, 404, "{old}");
            assert_eq!(old["error"], "library_task_scope_unavailable");
            let (code, snapshot) = request(
                &scoped,
                &format!("/admin/libraries/{serial}/lifecycle-tasks"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{snapshot}");
            let items = snapshot["items"].as_array().unwrap();
            assert_eq!(items.len(), 1, "{snapshot}");
            assert_eq!(items[0]["namespace"], replacement.to_string());
            let (code, unavailable) = request(&scoped, "/admin/library-tasks", None).await;
            assert_eq!(code, 404, "{unavailable}");
            let (code, unavailable) = request(
                &scoped,
                &format!("/admin/libraries/{serial}/lifecycle-tasks?after=Zw"),
                None,
            )
            .await;
            assert_eq!(code, 404, "{unavailable}");
            assert_eq!(unavailable["error"], "library_task_scope_unavailable");
            scoped_server.abort();
            server.abort();
        });
}
