use super::*;

fn observation(serial: &str, owner: u64) -> Value {
    json!({"num_of_slots":8,"num_of_ieslots":1,"scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001","library_serial":serial,"owner":1,"round":owner,"observed_at":"2026-11-05T00:00:00.000000000Z",
        "volumes":[{"barcode":"A001L8","address":1001,"element_type":2,"medium_type":1,"source_address":null,"home_slot":1},
            {"barcode":"B001L8","address":1002,"element_type":2,"medium_type":null,"source_address":null,"home_slot":2}],
        "drives":[{"serial":"DRIVE-A","address":256,"barcode":null},{"serial":"DRIVE-B","address":257,"barcode":null}]})
}
fn event_key(ns: Uuid, serial: &str, sequence: u64) -> Vec<u8> {
    let mut k = notify_key(ns, serial, b'e');
    k.extend_from_slice(&sequence.to_be_bytes());
    k
}
fn notify_key(ns: Uuid, serial: &str, kind: u8) -> Vec<u8> {
    let mut k = key(b'~');
    k.extend_from_slice(ns.as_bytes());
    append_component(&mut k, serial.as_bytes());
    k.push(kind);
    k
}
fn projection_key(ns: Uuid, serial: &str, entity: &str) -> Vec<u8> {
    let mut k = notify_key(ns, serial, b's');
    append_component(&mut k, entity.as_bytes());
    k
}
async fn rows(c: &ManagedCatalog, keys: &[Vec<u8>]) -> Vec<Option<Vec<u8>>> {
    let tr = c.db.create_trx().unwrap();
    let mut values = Vec::new();
    for k in keys {
        values.push(tr.get(k, false).await.unwrap().map(|v| v.to_vec()));
    }
    values
}
async fn setup(c: &ManagedCatalog) -> (Uuid, String, ActiveLibraryRoute) {
    let ns = Uuid::new_v4();
    let serial = format!("OBS-{ns}");
    let route = c.init_test_whole_library_route(&serial, ns).await.unwrap();
    (ns, serial, route)
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用回环 HTTP 和合成机械手声明，不访问设备"]
async fn changer_rescan_rolls_back_inventory_when_receipt_transaction_fails() {
    use crate::client::{
        ClientError,
        fdb::{FdbClient, LibraryRescanSubmission},
    };
    use crate::daemon::http::catalog::{drive_ha_router, metadata_only_router};
    use crate::managed_catalog::RescanAdmission;
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let (ns, serial, route) = setup(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    tr.commit().await.unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .begin_recall_changer(
            &serial,
            route,
            claim,
            &crate::scsi::reservation::PrStatus {
                generation: 0,
                keys: Vec::new(),
                holder: None,
            },
        )
        .await
        .unwrap();
    let issue = Uuid::new_v4();
    for update in [
        crate::managed_catalog::InitialRegistrationUpdate::Issue,
        crate::managed_catalog::InitialRegistrationUpdate::Confirm,
    ] {
        catalog
            .update_initial_registration(&serial, route, &serial, claim, issue, update)
            .await
            .unwrap();
    }
    catalog
        .confirm_recall_changer(&serial, route, claim)
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial.clone(), route)]);
    // Reserve a loopback address whose listener never serves FoundationDB.
    let unresponsive = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let id = Uuid::new_v4().simple().to_string();
    let unavailable_cluster = std::env::temp_dir().join(format!("rescan-{id}.cluster"));
    std::fs::write(
        &unavailable_cluster,
        format!("unavailable:{id}@{}\n", unresponsive.local_addr().unwrap()),
    )
    .unwrap();
    let unavailable_catalog =
        Arc::new(ManagedCatalog::open(Some(unavailable_cluster.to_str().unwrap())).unwrap());
    unavailable_catalog
        .db
        .set_option(foundationdb::options::DatabaseOption::TransactionTimeout(
            200,
        ))
        .unwrap();
    let owner_router = |catalog, routes| {
        drive_ha_router(
            catalog,
            routes,
            Default::default(),
            None,
            Vec::new(),
            Default::default(),
        )
        .unwrap()
    };
    // Synchronize the first request on each healthy HTTP listener before
    // letting either handler access FDB. Later requests bypass the barrier.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let concurrent_owner_router = || {
        use std::sync::atomic::{AtomicBool, Ordering};

        let barrier = barrier.clone();
        let first = Arc::new(AtomicBool::new(true));
        owner_router(catalog.clone(), routes.clone()).layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let barrier = barrier.clone();
                let first = first.swap(false, Ordering::Relaxed);
                async move {
                    if first {
                        tokio::time::timeout(Duration::from_secs(3), barrier.wait())
                            .await
                            .expect("两个健康 HTTP 入口都应收到提交");
                    }
                    next.run(request).await
                }
            },
        ))
    };
    let mut servers = Vec::new();
    let mut addresses = Vec::new();
    for router in [
        metadata_only_router(unavailable_catalog.clone(), BTreeMap::new()),
        concurrent_owner_router(),
        concurrent_owner_router(),
        owner_router(unavailable_catalog.clone(), routes),
        owner_router(unavailable_catalog, BTreeMap::new()),
        owner_router(catalog.clone(), BTreeMap::new()),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        addresses.push(listener.local_addr().unwrap().to_string());
        servers.push(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap()
        }));
    }
    let submit_library = |indices: &[usize], library: &str| {
        let endpoints: Vec<_> = indices
            .iter()
            .map(|&index| addresses[index].clone())
            .collect();
        let library = library.to_owned();
        tokio::task::spawn_blocking(move || {
            FdbClient::new(endpoints)
                .unwrap()
                .with_timeouts(Duration::from_secs(5), Duration::from_secs(2))
                .rescan_library(&library)
        })
    };
    let submit = |indices: &[usize]| submit_library(indices, &serial);
    let (first, second) = tokio::join!(submit(&[1]), submit(&[2]));
    let id = match (first.unwrap().unwrap(), second.unwrap().unwrap()) {
        (LibraryRescanSubmission::Accepted(id), LibraryRescanSubmission::InProgress(existing))
        | (LibraryRescanSubmission::InProgress(existing), LibraryRescanSubmission::Accepted(id)) => {
            assert_eq!(id, existing);
            id
        }
        _ => panic!("两个健康 HTTP 入口并发提交只应受理一次"),
    };
    let readonly = submit(&[0]).await.unwrap();
    assert!(
        matches!(&readonly, Err(ClientError::Rejected { status: 503, body })
            if serde_json::from_str::<Value>(body).is_ok_and(|value|
                value["dispatched"] == false && value["reason"] == "metadata_only")),
        "{readonly:?}"
    );
    let unknown_library = submit_library(&[5], &format!("{serial}-unknown"))
        .await
        .unwrap();
    assert!(
        matches!(&unknown_library, Err(ClientError::Rejected { status: 404, body })
            if serde_json::from_str::<Value>(body).is_ok_and(|value| value["error"] == "带库未配置")),
        "{unknown_library:?}"
    );
    for endpoint in [0, 3, 4] {
        assert_eq!(
            submit(&[endpoint, 1]).await.unwrap().unwrap(),
            LibraryRescanSubmission::InProgress(id.clone())
        );
    }
    let tasks = catalog
        .list_management_tasks(&serial, route, None, 10)
        .await
        .unwrap();
    assert_eq!(tasks.items.len(), 1);
    assert_eq!(tasks.items[0]["operation"], json!(id.operation));
    let request = catalog
        .begin_next_changer_rescan(&serial, route, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.operation(), id.operation);
    assert_eq!(
        submit(&[2]).await.unwrap().unwrap(),
        LibraryRescanSubmission::InProgress(id)
    );
    let mut competing = request.value().clone();
    competing["operation"] = json!(Uuid::new_v4());
    let competing = ManagementRequest::parse(competing).unwrap();
    let mut original = observation(&serial, claim.round);
    original["slot_layout"] = json!({"storage_start":1001,"ie_start":501});
    catalog
        .record_changer_inventory(&serial, route, claim, &original)
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&monitor_key(ns, &serial), b"invalid-monitor");
    tr.commit().await.unwrap();
    let mut changed = original.clone();
    changed["observed_at"] = json!("2026-11-05T00:00:15Z");
    changed["volumes"].as_array_mut().unwrap().pop();
    let sample = ChangerRescanSample::Inventory(changed.clone());
    let keys = [inventory_key(ns, &serial), notify_key(ns, &serial, b'h')];
    let before = rows(&catalog, &keys).await;
    let error = catalog
        .complete_changer_rescan(&serial, route, claim, &request, &sample)
        .await
        .unwrap_err();
    assert!(matches!(error.domain(), CatalogError::Corrupt(_)));
    assert_eq!(rows(&catalog, &keys).await, before);
    let blocked = catalog
        .admit_changer_rescan(&serial, route, &competing)
        .await
        .unwrap();
    assert!(matches!(blocked, RescanAdmission::InProgress(task)
        if task["operation"] == json!(request.operation()) && task["status"] == "running"));
    let tr = catalog.db.create_trx().unwrap();
    tr.clear(&monitor_key(ns, &serial));
    tr.commit().await.unwrap();
    let receipt = catalog
        .complete_changer_rescan(&serial, route, claim, &request, &sample)
        .await
        .unwrap();
    assert_eq!(receipt["status"], "succeeded");
    assert_eq!(receipt["result"]["captured_at"], changed["observed_at"]);
    assert_eq!(
        catalog
            .active_library_inventory(&serial, route)
            .await
            .unwrap(),
        Some(changed.clone())
    );
    assert!(matches!(
        catalog.admit_changer_rescan(&serial, route, &competing).await.unwrap(),
        RescanAdmission::Accepted(task)
            if task["operation"] == json!(competing.operation()) && task["status"] == "queued"
    ));
    let next = catalog
        .begin_next_changer_rescan(&serial, route, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.operation(), competing.operation());
    let failed = catalog
        .complete_changer_rescan(
            &serial,
            route,
            claim,
            &next,
            &ChangerRescanSample::Failed {
                captured_at: "2026-11-05T00:00:30Z".into(),
                error: "模拟库存采样失败".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        catalog
            .active_library_inventory(&serial, route)
            .await
            .unwrap(),
        Some(changed)
    );
    let legacy_path = std::env::temp_dir().join(format!("rescan-legacy-{}.json", Uuid::new_v4()));
    let healthy = addresses[1].clone();
    let library = serial.clone();
    let path = legacy_path.clone();
    let legacy = tokio::task::spawn_blocking(move || {
        let request = FdbClient::new([healthy])
            .unwrap()
            .prepare_control(&library, ns, json!({"kind":"library-rescan"}))
            .unwrap();
        request.save_new(&path).unwrap();
        request.value().clone()
    })
    .await
    .unwrap();

    // A client still using the generic endpoint must get an explicit refusal
    // from the metadata-only listener even though its first route read would fail.
    use http_body_util::BodyExt;
    let stream = tokio::net::TcpStream::connect(&addresses[0]).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
            .await
            .unwrap();
    let connection = tokio::spawn(connection);
    let mut drive_policy = legacy.clone();
    drive_policy["change"] =
        json!({"kind":"drive","serial":"DRV-A","revision":0,"patch":{"enabled":false}});
    for (request, is_rescan) in [(&legacy, true), (&drive_policy, false)] {
        let response = sender
            .send_request(
                hyper::Request::post(format!("/libraries/{serial}/admin/requests"))
                    .header("host", &addresses[0])
                    .header("content-type", "application/json")
                    .header("x-tapers-catalog-namespace", ns.to_string())
                    .body(http_body_util::Full::new(bytes::Bytes::from(
                        request.to_string(),
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), hyper::StatusCode::SERVICE_UNAVAILABLE);
        let response: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        if is_rescan {
            assert_eq!(response["dispatched"], false);
            assert_eq!(response["reason"], "metadata_only");
        } else {
            assert!(response.get("dispatched").is_none());
            assert!(response["error"].as_str().unwrap().contains("FDB"));
        }
    }
    drop(sender);
    connection.abort();

    let endpoints = [
        addresses[4].clone(),
        addresses[0].clone(),
        addresses[1].clone(),
    ];
    let (admitted, replay) = tokio::task::spawn_blocking(move || {
        let client = FdbClient::new(endpoints)
            .unwrap()
            .with_timeouts(Duration::from_secs(5), Duration::from_secs(2));
        let original = std::fs::read(&legacy_path).unwrap();
        let admitted = client.submit_management_saved(&legacy_path);
        let replay = client.submit_management_saved(&legacy_path);
        assert_eq!(std::fs::read(&legacy_path).unwrap(), original);
        std::fs::remove_file(&legacy_path).unwrap();
        (admitted, replay)
    })
    .await
    .unwrap();
    std::fs::remove_file(&unavailable_cluster).unwrap();
    let admitted = admitted.unwrap();
    assert_eq!(admitted["request"], legacy);
    assert_eq!(admitted["status"], "queued");
    assert_eq!(replay.unwrap(), admitted);
    let tasks = catalog
        .list_management_tasks(&serial, route, None, 10)
        .await
        .unwrap();
    assert_eq!(tasks.items.len(), 3);
    assert_eq!(
        tasks
            .items
            .iter()
            .filter(|task| task["status"] == "queued")
            .map(|task| &task["operation"])
            .collect::<Vec<_>>(),
        vec![&legacy["operation"]]
    );
    for server in servers {
        server.abort();
    }
}
#[test]
fn inventory_semantics_ignore_order_owner_and_poll_time_but_detect_slot_moves() {
    let original = observation("LIB", 100);
    let first = input("LIB", 100, &original).unwrap();
    let mut next = original.clone();
    next["volumes"].as_array_mut().unwrap().reverse();
    next["drives"].as_array_mut().unwrap().reverse();
    next["owner"] = json!(2);
    next["round"] = json!(101);
    next["observed_at"] = json!("2026-11-05T00:01:00Z");
    let unchanged = input("LIB", 101, &next).unwrap();
    assert_eq!(inventory_view(&first), inventory_view(&unchanged));
    next["volumes"][1]["address"] = json!(1003);
    next["volumes"][1]["home_slot"] = json!(3);
    let moved = input("LIB", 101, &next).unwrap();
    assert_ne!(inventory_view(&first), inventory_view(&moved));
    let mut descriptor = original.clone();
    descriptor["scsi_firmware_revision"] = json!("0002");
    assert_ne!(
        inventory_view(&first),
        inventory_view(&input("LIB", 100, &descriptor).unwrap())
    );
    assert_eq!(
        inventory_view(&first)["num_of_volumes"],
        inventory_view(&moved)["num_of_volumes"]
    );
}
#[test]
fn inventory_rejects_inconsistent_duplicate_unbounded_and_malformed_facts() {
    let original = observation("LIB", 100);
    let mut variants = Vec::new();
    for (path, value) in [
        ("/num_of_slots", json!(65536)),
        ("/num_of_ieslots", json!(-1)),
        ("/scsi_vendor_id", json!("")),
        ("/scsi_product_id", json!("01234567890123456")),
        ("/scsi_firmware_revision", json!("bad\n")),
        ("/round", json!(99)),
        ("/owner", json!(0)),
        ("/owner", Value::Null),
        ("/observed_at", json!("bad")),
        ("/volumes/0/address", json!(65536)),
        ("/volumes/0/address", json!(1.5)),
        ("/volumes/0/element_type", json!(0)),
        ("/volumes/0/home_slot", json!(0)),
        ("/volumes/0/medium_type", json!(256)),
        ("/volumes/0/source_address", json!(65536)),
        ("/volumes/0/barcode", json!("bad/name")),
        ("/volumes/0/medium_type", json!({"nested":[1,2]})),
        ("/drives/0/serial", json!("bad serial")),
        ("/drives/0/barcode", json!("NOT-LOADED")),
        ("/drives/0/address", json!(1001)),
        ("/volumes/1/barcode", json!("A001L8")),
        ("/volumes/1/address", json!(1001)),
        ("/drives/1/serial", json!("DRIVE-A")),
        ("/drives/1/address", json!(256)),
    ] {
        let mut v = original.clone();
        *v.pointer_mut(path).unwrap() = value;
        variants.push(v);
    }
    let mut missing = original.clone();
    missing["volumes"][0]
        .as_object_mut()
        .unwrap()
        .remove("medium_type");
    variants.push(missing);
    let mut unknown = original.clone();
    unknown["callback"] = json!("not-supported");
    variants.push(unknown);
    let mut too_many = original.clone();
    too_many["volumes"] = json!(vec![original["volumes"][0].clone(); MAX_ITEMS + 1]);
    variants.push(too_many);
    for v in variants {
        assert!(
            matches!(input("LIB", 100, &v), Err(CatalogError::Invalid(_))),
            "{v}"
        );
    }
    // Unconfigured transfer elements may appear in a complete changer snapshot.
    let mut detached = original.clone();
    detached["volumes"][0]["address"] = json!(258);
    detached["volumes"][0]["element_type"] = json!(4);
    detached["volumes"][0]["home_slot"] = Value::Null;
    assert!(input("LIB", 100, &detached).is_ok());
    detached["drives"][0]["serial"] = json!("d".repeat(255));
    assert!(input("LIB", 100, &detached).is_ok());
}
#[test]
fn escaped_monitor_errors_fit_the_same_writer_and_reader_bound() {
    let r = MonitorRecord {
        version: 1,
        namespace: Uuid::new_v4().to_string(),
        library_serial: "LIB".into(),
        owner_epoch: 100,
        interval_seconds: 30,
        last_attempt: "2026-11-05T00:00:00Z".into(),
        last_success: None,
        error: Some("\0".repeat(2048)),
    };
    let raw = encode(&r).unwrap();
    assert!(raw.len() > 4096 && raw.len() < MAX_MONITOR_RECORD);
    assert_eq!(
        json_value(&serde_json::from_slice::<MonitorRecord>(&raw).unwrap()),
        json_value(&r)
    );
}

#[tokio::test]
#[ignore = "需要隔离FDB_TEST_CLUSTER；仅合成库存/巡检事实与事件回滚，不发SCSI或调用EE"]
async fn library_observations_are_scoped_deduplicated_fenced_and_atomic_with_events() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (ns, serial, route) = setup(&c).await;
    let owner = route.initial_owner_epoch;
    let (ns_b, serial_b, route_b) = setup(&c).await;
    let owner_b = route_b.initial_owner_epoch;
    assert_eq!(
        c.active_library_inventory(&serial, route).await.unwrap(),
        None
    );
    assert_eq!(
        c.active_library_monitor(&serial, route).await.unwrap(),
        None
    );
    let consumer = c
        .create_notify_consumer(
            &serial,
            route,
            "audit",
            &NotifyFilter {
                event_types: vec![INVENTORY_EVENT.into(), MONITOR_EVENT.into()],
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    let generation = Uuid::parse_str(consumer["generation"].as_str().unwrap()).unwrap();
    let original = observation(&serial, owner);
    c.record_active_library_inventory(&serial, route, owner, &original)
        .await
        .unwrap();
    let mut next = original.clone();
    next["observed_at"] = json!("2026-11-05T00:00:01Z");
    c.record_active_library_inventory(&serial, route, owner, &next)
        .await
        .unwrap();
    let head = notify_key(ns, &serial, b'h');
    assert_eq!(
        rows(&c, std::slice::from_ref(&head)).await,
        vec![Some(3u64.to_be_bytes().to_vec())]
    );
    assert_eq!(
        c.active_library_inventory(&serial, route)
            .await
            .unwrap()
            .unwrap()["observed_at"],
        next["observed_at"]
    );
    // Taking over does not rewrite the original observer identity during reads.
    let current = owner + 10;
    c.claim_active_owner_epoch(&serial, current).await.unwrap();
    assert_eq!(
        c.active_library_inventory(&serial, route)
            .await
            .unwrap()
            .unwrap()["round"],
        owner
    );
    next["round"] = json!(current);
    next["owner"] = json!(2);
    c.record_active_library_inventory(&serial, route, current, &next)
        .await
        .unwrap();
    assert_eq!(
        rows(&c, std::slice::from_ref(&head)).await,
        vec![Some(3u64.to_be_bytes().to_vec())]
    );
    let cache = inventory_key(ns, &serial);
    let before = rows(&c, &[cache.clone(), head.clone()]).await;
    assert!(matches!(
        c.record_active_library_inventory(&serial, route, owner, &original)
            .await,
        Err(CatalogError::OwnerFenced)
    ));
    assert_eq!(rows(&c, &[cache.clone(), head.clone()]).await, before);
    // Same cartridge count, different slot: an event must still be appended.
    next["volumes"][0]["address"] = json!(1003);
    next["volumes"][0]["home_slot"] = json!(3);
    c.record_active_library_inventory(&serial, route, current, &next)
        .await
        .unwrap();
    assert_eq!(
        rows(&c, std::slice::from_ref(&head)).await,
        vec![Some(6u64.to_be_bytes().to_vec())]
    );
    next["volumes"].as_array_mut().unwrap().reverse();
    next["drives"].as_array_mut().unwrap().reverse();
    c.record_active_library_inventory(&serial, route, current, &next)
        .await
        .unwrap();
    assert_eq!(
        rows(&c, std::slice::from_ref(&head)).await,
        vec![Some(6u64.to_be_bytes().to_vec())]
    );
    next = input(&serial, current, &next)
        .map(|v| json_value(&v))
        .unwrap();
    let a = next["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .position(|v| v["barcode"] == "A001L8")
        .unwrap();
    next["volumes"][a]["address"] = json!(256);
    next["volumes"][a]["element_type"] = json!(4);
    next["volumes"][a]["home_slot"] = Value::Null;
    next["volumes"][a]["source_address"] = json!(1003);
    next["drives"][0]["barcode"] = json!("A001L8");
    c.record_active_library_inventory(&serial, route, current, &next)
        .await
        .unwrap();
    let canonical = c
        .active_library_inventory(&serial, route)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(canonical["drives"][0]["barcode"], "A001L8");
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        Some("timeout"),
    )
    .await
    .unwrap();
    assert!(
        c.active_library_monitor(&serial, route)
            .await
            .unwrap()
            .unwrap()["last_success"]
            .is_null()
    );
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        Some("timeout"),
    )
    .await
    .unwrap();
    let escaped = "\0".repeat(2048);
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        Some(&escaped),
    )
    .await
    .unwrap();
    assert_eq!(
        c.active_library_monitor(&serial, route)
            .await
            .unwrap()
            .unwrap()["error"],
        escaped
    );
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        None,
    )
    .await
    .unwrap();
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        None,
    )
    .await
    .unwrap();
    let success = c
        .active_library_monitor(&serial, route)
        .await
        .unwrap()
        .unwrap()["last_success"]
        .clone();
    assert!(success.is_string());
    // A successful record must carry this attempt's success time. Losing it
    // must be reported, not silently repaired by another healthy heartbeat.
    let monitor = monitor_key(ns, &serial);
    let tr = c.db.create_trx().unwrap();
    let saved_healthy = tr.get(&monitor, false).await.unwrap().unwrap().to_vec();
    let mut damaged: Value = serde_json::from_slice(&saved_healthy).unwrap();
    damaged["last_success"] = Value::Null;
    tr.set(&monitor, damaged.to_string().as_bytes());
    tr.commit().await.unwrap();
    assert!(matches!(
        c.active_library_monitor(&serial, route).await,
        Err(CatalogError::Corrupt(_))
    ));
    let before = rows(&c, std::slice::from_ref(&monitor)).await;
    assert!(
        c.record_library_monitor(
            &serial,
            route,
            current,
            &crate::ltfs::label::ltfs_time_now(),
            None
        )
        .await
        .is_err()
    );
    assert_eq!(rows(&c, std::slice::from_ref(&monitor)).await, before);
    let tr = c.db.create_trx().unwrap();
    tr.set(&monitor, &saved_healthy);
    tr.commit().await.unwrap();
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        Some("drive unavailable"),
    )
    .await
    .unwrap();
    assert_eq!(
        c.active_library_monitor(&serial, route)
            .await
            .unwrap()
            .unwrap()["last_success"],
        success
    );
    assert_eq!(
        rows(&c, std::slice::from_ref(&head)).await,
        // Inventory changes also emit per-tape state and location events.
        vec![Some(13u64.to_be_bytes().to_vec())]
    );
    let keys = vec![cache.clone(), monitor_key(ns, &serial), head.clone()];
    let before = rows(&c, &keys).await;
    assert!(matches!(
        c.record_library_monitor(
            &serial,
            route,
            owner,
            &crate::ltfs::label::ltfs_time_now(),
            None
        )
        .await,
        Err(CatalogError::OwnerFenced)
    ));
    let mut oversized = observation(&serial, current);
    oversized["volumes"]=json!((0..700).map(|i|json!({"barcode":format!("{i:04}{}","X".repeat(60)),"address":i+1,"element_type":2,"medium_type":1,"source_address":null,"home_slot":i+1})).collect::<Vec<_>>());
    oversized["drives"] = json!([]);
    assert!(matches!(
        c.record_active_library_inventory(&serial, route, current, &oversized)
            .await,
        Err(CatalogError::Invalid(_))
    ));
    assert_eq!(rows(&c, &keys).await, before);
    // Another library's broken cache cannot poison the healthy library.
    let other = observation(&serial_b, owner_b);
    c.record_active_library_inventory(&serial_b, route_b, owner_b, &other)
        .await
        .unwrap();
    c.record_library_monitor(
        &serial_b,
        route_b,
        owner_b,
        &crate::ltfs::label::ltfs_time_now(),
        None,
    )
    .await
    .unwrap();
    let other_key = inventory_key(ns_b, &serial_b);
    let tr = c.db.create_trx().unwrap();
    let saved_other = tr.get(&other_key, false).await.unwrap().unwrap().to_vec();
    tr.set(&other_key, b"broken");
    tr.commit().await.unwrap();
    assert!(
        c.active_library_inventory(&serial_b, route_b)
            .await
            .is_err()
    );
    assert_eq!(
        c.active_library_inventory(&serial, route).await.unwrap(),
        Some(canonical.clone())
    );
    assert!(
        c.record_active_library_inventory(&serial_b, route_b, owner_b, &other)
            .await
            .is_err()
    );
    assert_eq!(
        rows(&c, std::slice::from_ref(&other_key)).await,
        vec![Some(b"broken".to_vec())]
    );
    let tr = c.db.create_trx().unwrap();
    tr.set(&other_key, &saved_other);
    tr.commit().await.unwrap();
    // Missing projection, original event, or cache is rejected and never rebuilt.
    let projection = projection_key(ns, &serial, INVENTORY_ENTITY);
    let tr = c.db.create_trx().unwrap();
    let raw = tr.get(&projection, false).await.unwrap().unwrap().to_vec();
    let p: Value = serde_json::from_slice(&raw).unwrap();
    let event = event_key(ns, &serial, p["sequence"].as_u64().unwrap());
    for damaged in [projection.clone(), event.clone(), cache.clone()] {
        let tr = c.db.create_trx().unwrap();
        let saved = tr.get(&damaged, false).await.unwrap().unwrap().to_vec();
        tr.clear(&damaged);
        tr.commit().await.unwrap();
        let tracked = [keys.clone(), vec![projection.clone(), event.clone()]].concat();
        let before = rows(&c, &tracked).await;
        assert!(c.active_library_inventory(&serial, route).await.is_err());
        assert!(
            c.record_active_library_inventory(&serial, route, current, &canonical)
                .await
                .is_err()
        );
        assert_eq!(rows(&c, &tracked).await, before);
        let tr = c.db.create_trx().unwrap();
        tr.set(&damaged, &saved);
        tr.commit().await.unwrap();
    }
    // A well-formed but altered snapshot cannot borrow the old semantic proof.
    let tr = c.db.create_trx().unwrap();
    let saved_cache = tr.get(&cache, false).await.unwrap().unwrap().to_vec();
    let mut tampered: Value = serde_json::from_slice(&saved_cache).unwrap();
    tampered["observation"]["volumes"][0]["source_address"] = json!(12);
    tr.set(&cache, tampered.to_string().as_bytes());
    tr.commit().await.unwrap();
    let before = rows(&c, &keys).await;
    assert!(c.active_library_inventory(&serial, route).await.is_err());
    assert!(
        c.record_active_library_inventory(&serial, route, current, &canonical)
            .await
            .is_err()
    );
    assert_eq!(rows(&c, &keys).await, before);
    let tr = c.db.create_trx().unwrap();
    tr.set(&cache, &saved_cache);
    tr.commit().await.unwrap();
    // Both writers fail at notification append after all their record validation.
    let mut changed = canonical.clone();
    changed["volumes"][0]["source_address"] = json!(12);
    let tr = c.db.create_trx().unwrap();
    let saved_head = tr.get(&head, false).await.unwrap().unwrap().to_vec();
    tr.set(&head, &u64::MAX.to_be_bytes());
    tr.commit().await.unwrap();
    let tracked = [
        keys.clone(),
        vec![
            projection.clone(),
            projection_key(ns, &serial, MONITOR_ENTITY),
        ],
    ]
    .concat();
    let before = rows(&c, &tracked).await;
    let error = c
        .record_active_library_inventory(&serial, route, current, &changed)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("通知序号耗尽"), "{error}");
    let error = c
        .record_library_monitor(
            &serial,
            route,
            current,
            &crate::ltfs::label::ltfs_time_now(),
            Some("new error"),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("通知序号耗尽"), "{error}");
    assert_eq!(rows(&c, &tracked).await, before);
    let tr = c.db.create_trx().unwrap();
    tr.set(&head, &saved_head);
    tr.commit().await.unwrap();
    c.record_active_library_inventory(&serial, route, current, &changed)
        .await
        .unwrap();
    c.record_library_monitor(
        &serial,
        route,
        current,
        &crate::ltfs::label::ltfs_time_now(),
        Some("new error"),
    )
    .await
    .unwrap();
    let batch = c
        .notify_batch(&serial, route, "audit", generation)
        .await
        .unwrap();
    assert_eq!(batch["through"], 15);
    assert_eq!(batch["events"].as_array().unwrap().len(), 9);
    assert_eq!(
        batch["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["event_type"] == INVENTORY_EVENT)
            .count(),
        4
    );
    assert!(
        batch["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["injected"] == false && e["library"] == serial)
    );
    let inventory_events = batch["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event_type"] == INVENTORY_EVENT)
        .collect::<Vec<_>>();
    assert_eq!(
        inventory_events[0]["data"]["current"]["num_of_volumes"],
        inventory_events[1]["data"]["current"]["num_of_volumes"]
    );
    assert_ne!(
        inventory_events[0]["data"]["current"]["snapshot_sha256"],
        inventory_events[1]["data"]["current"]["snapshot_sha256"]
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn drive_observation_rechecks_time_before_reading_mount_evidence() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = "OBSERVED-DRIVE";
    let tr = catalog.db.create_trx().unwrap();
    // A damaged sample makes it observable whether the mount lookup ran.
    tr.set(&element_sample_key(ns, serial), b"bad sample");
    let observed = |offset| DriveObservation {
        tr: &tr,
        ns,
        serial,
        changer_claim: DeviceClaim { node: 1, round: 1 },
        observed_at: (chrono::Utc::now() + chrono::TimeDelta::seconds(offset)).to_rfc3339(),
        drive: Some(Drive {
            serial: "DRIVE-A".into(),
            address: 256,
            barcode: Some("T001L8".into()),
        }),
    };
    for offset in [-120, 60] {
        assert!(
            observed(offset)
                .mount_after_authorization()
                .await
                .unwrap()
                .is_none()
        );
    }
    assert!(matches!(
        observed(0).mount_after_authorization().await,
        Err(CatalogError::Corrupt(_))
    ));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn move_source_location_does_not_substitute_for_placement_proof() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (ns, serial, route) = setup(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    tr.commit().await.unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .fence_test_changer(&serial, route, claim)
        .await
        .unwrap();
    let empty = catalog.db.create_trx().unwrap();
    assert!(
        current_move_source_at(&empty, ns, &serial, "A001L8", false, false)
            .await
            .unwrap()
            .is_none()
    );
    let mut sample = observation(&serial, claim.round);
    sample["slot_layout"] = json!({"storage_start":1001,"ie_start":501});
    sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    catalog
        .record_changer_inventory(&serial, route, claim, &sample)
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    for barcode in ["A001L8", "B001L8", "MISSINGL8"] {
        let result = current_move_source_at(&tr, ns, &serial, barcode, false, false)
            .await
            .unwrap()
            .unwrap();
        let expected = match barcode {
            "A001L8" => Some(1001),
            "B001L8" => Some(1002),
            _ => None,
        };
        assert_eq!(result.storage_address, expected);
        assert!(result.placement.is_none());
    }
    tr.clear(&inventory_key(ns, &serial));
    // A missing inventory with an existing projection is corruption.
    assert!(matches!(
        current_move_source_at(&tr, ns, &serial, "A001L8", false, false).await,
        Err(CatalogError::Corrupt(_))
    ));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn invalid_element_geometry_cannot_replace_published_inventory() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (ns, serial, route) = setup(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    tr.commit().await.unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .fence_test_changer(&serial, route, claim)
        .await
        .unwrap();
    let mut sample = observation(&serial, claim.round);
    sample["slot_layout"] = json!({"storage_start":1001,"ie_start":501});
    sample["move_map"] = json!({"transport_start":0,"transport_count":1,
        "storage_start":1001,"storage_count":8,"ie_start":501,"ie_count":1,
        "dt_start":256,"dt_count":2});
    sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &sample, None)
        .await
        .unwrap();
    let keys = [inventory_key(ns, &serial), element_sample_key(ns, &serial)];
    let original = rows(&catalog, &keys).await;
    for (path, value) in [
        ("/move_map/transport_start", json!(1001)),
        ("/move_map/dt_start", json!(65535)),
        ("/move_map/dt_start", json!(257)),
        ("/drives/1/address", json!(258)),
        ("/volumes/0/address", json!(42)),
    ] {
        let mut invalid = sample.clone();
        invalid["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        *invalid.pointer_mut(path).unwrap() = value;
        assert!(
            matches!(catalog.record_changer_inventory_sample(&serial,route,claim,&invalid,None).await, Err(error) if matches!(error.domain(),CatalogError::Invalid(_))),
            "accepted malformed geometry at {path}: {invalid}"
        );
        assert_eq!(rows(&catalog, &keys).await, original);
    }
    for (field, address) in [
        ("unavailable_storage", 256),
        ("unavailable_drives", 1001),
        ("deposit_slots", 502),
    ] {
        let mut invalid = sample.clone();
        invalid["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        invalid[field] = json!([address]);
        assert!(
            matches!(catalog.record_changer_inventory_sample(&serial,route,claim,&invalid,None).await, Err(error) if matches!(error.domain(),CatalogError::Invalid(_))),
            "accepted capability {field}"
        );
        assert_eq!(rows(&catalog, &keys).await, original);
    }
    let mut oversized = sample.clone();
    oversized["move_map"]["dt_start"] = json!(2000);
    oversized["move_map"]["dt_count"] = json!(4096);
    oversized["drives"][0]["address"] = json!(2000);
    oversized["drives"][1]["address"] = json!(2001);
    oversized["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    assert!(
        matches!(catalog.record_changer_inventory_sample(&serial,route,claim,&oversized,None).await, Err(error) if matches!(error.domain(),CatalogError::Invalid(_)))
    );
    assert_eq!(rows(&catalog, &keys).await, original);
    // The final 16-bit address is legitimate, including an unconfigured DTE.
    sample["move_map"]["dt_start"] = json!(65534);
    sample["drives"][0]["address"] = json!(65534);
    sample["drives"].as_array_mut().unwrap().pop();
    sample["volumes"].as_array_mut().unwrap().push(json!({"barcode":"DETACHEDL8","address":65535,"element_type":4,"medium_type":1,"source_address":null,"home_slot":null}));
    sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &sample, None)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn inventory_publication_rejects_older_and_conflicting_samples() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (ns, serial, route) = setup(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    tr.commit().await.unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .fence_test_changer(&serial, route, claim)
        .await
        .unwrap();
    let captured = chrono::Utc::now();
    let mut sample = observation(&serial, claim.round);
    sample["slot_layout"] = json!({"storage_start":1001,"ie_start":501});
    sample["move_map"] = json!({"transport_start":0,"transport_count":1,
        "storage_start":1001,"storage_count":8,"ie_start":501,"ie_count":1,
        "dt_start":256,"dt_count":2});
    sample["observed_at"] = json!(captured.to_rfc3339());
    let identity = Uuid::new_v4();
    sample["volumes"][0]["media_identity"] = json!(identity);
    let placements = BTreeMap::from([(1001, [7; 24])]);
    let publish = async |sample: &Value, placements: Option<&BTreeMap<u16, [u8; 24]>>| {
        catalog
            .record_changer_inventory_sample(&serial, route, claim, sample, placements)
            .await
    };
    publish(&sample, Some(&placements)).await.unwrap();
    let keys = [
        inventory_key(ns, &serial),
        element_sample_key(ns, &serial),
        placement_stamp(ns, &serial),
        placement_key(&placement_prefix(ns, &serial), 1001),
    ];
    let original = rows(&catalog, &keys).await;
    publish(&sample, Some(&placements)).await.unwrap();
    assert_eq!(rows(&catalog, &keys).await, original);
    let mut stale = sample.clone();
    stale["observed_at"] = json!((captured - chrono::Duration::seconds(1)).to_rfc3339());
    let mut changed_identity = sample.clone();
    changed_identity["volumes"][0]["media_identity"] = json!(Uuid::new_v4());
    let mut inaccessible = sample.clone();
    inaccessible["unavailable_storage"] = json!([1003]);
    let mut different_map = sample.clone();
    different_map["move_map"]["transport_start"] = json!(10);
    let mut changed_rows = sample.clone();
    changed_rows["volumes"][0]["barcode"] = json!("OTHERL8");
    for invalid in [
        &stale,
        &changed_identity,
        &inaccessible,
        &different_map,
        &changed_rows,
    ] {
        assert!(
            matches!(publish(invalid, Some(&placements)).await, Err(error) if matches!(error.domain(), CatalogError::Invalid(_))),
            "conflicting sample accepted: {invalid}"
        );
        assert_eq!(rows(&catalog, &keys).await, original);
    }
    for evidence in [None, Some(&BTreeMap::from([(1001, [8; 24])]))] {
        assert!(
            matches!(publish(&sample, evidence).await, Err(error) if matches!(error.domain(), CatalogError::Invalid(_)))
        );
        assert_eq!(rows(&catalog, &keys).await, original);
    }
    let tr = catalog.db.create_trx().unwrap();
    assert!(matches!(
        commit_changer_inventory_at(&tr, ns, &serial, claim, &stale).await,
        Err(CatalogError::Invalid(_))
    ));
    assert!(matches!(
        commit_changer_inventory_at(&tr, ns, &serial, claim, &sample).await,
        Err(CatalogError::Invalid(_))
    ));
    drop(tr);
    let mut newer = sample.clone();
    newer["observed_at"] = json!((captured + chrono::Duration::seconds(1)).to_rfc3339());
    publish(&newer, Some(&placements)).await.unwrap();
    assert!(
        matches!(publish(&sample,Some(&placements)).await, Err(error) if matches!(error.domain(), CatalogError::Invalid(_)))
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn ie_placement_identity_and_generation_must_match_same_inventory() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (ns, serial, route) = setup(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    tr.commit().await.unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .fence_test_changer(&serial, route, claim)
        .await
        .unwrap();
    let identity = Uuid::new_v4();
    let generation = [7; 24];
    let mut sample = observation(&serial, claim.round);
    sample["slot_layout"] = json!({"storage_start":1001,"ie_start":501});
    sample["move_map"] = json!({"transport_start":0,"transport_count":1,
        "storage_start":1001,"storage_count":8,"ie_start":501,"ie_count":1,
        "dt_start":256,"dt_count":2});
    sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    sample["volumes"].as_array_mut().unwrap().push(json!({
        "barcode":"IE001L8","address":501,"element_type":3,"medium_type":1,
        "source_address":null,"home_slot":null,"media_identity":identity
    }));
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &sample,
            Some(&BTreeMap::from([(501, generation)])),
        )
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    for (barcode, expected_generation, expected_identity, expected) in [
        ("IE001L8", generation, identity, true),
        ("IE001L8", [8; 24], identity, false),
        ("IE001L8", generation, Uuid::new_v4(), false),
        ("OTHERL8", generation, identity, false),
    ] {
        assert_eq!(
            current_ie_placement_matches(
                &tr,
                ns,
                &serial,
                501,
                barcode,
                expected_generation,
                expected_identity
            )
            .await
            .unwrap(),
            expected
        );
    }
    invalidate_element_placements(&tr, ns, &serial);
    assert!(
        !current_ie_placement_matches(&tr, ns, &serial, 501, "IE001L8", generation, identity)
            .await
            .unwrap()
    );
    tr.set(
        &placement_stamp(ns, &serial),
        sample["observed_at"].as_str().unwrap().as_bytes(),
    );
    tr.set(
        &placement_key(&placement_prefix(ns, &serial), 501),
        b"bad generation",
    );
    assert!(matches!(
        current_ie_placement_matches(&tr, ns, &serial, 501, "IE001L8", generation, identity).await,
        Err(CatalogError::Corrupt(_))
    ));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn export_pickup_requires_unique_replacement_and_original_absence() {
    use crate::managed_catalog::{MoveLocation, MoveLocationKind, MovePlan};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (ns, serial, route) = setup(&catalog).await;
    let tr = catalog.db.create_trx().unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    tr.commit().await.unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 100,
    };
    catalog
        .fence_test_changer(&serial, route, claim)
        .await
        .unwrap();
    let replacement = Uuid::new_v4();
    let original = Uuid::new_v4();
    let mut sample = observation(&serial, claim.round);
    sample["slot_layout"] = json!({"storage_start":1001,"ie_start":501});
    sample["move_map"] = json!({"transport_start":0,"transport_count":1,
        "storage_start":1001,"storage_count":8,"ie_start":501,"ie_count":1,
        "dt_start":256,"dt_count":2});
    let plan = MovePlan {
        version: 1,
        barcode: "OLDL8".into(),
        captured_at: chrono::Utc::now().to_rfc3339(),
        map: serde_json::from_value(sample["move_map"].clone()).unwrap(),
        source: MoveLocation {
            address: 1001,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        destination: MoveLocation {
            address: 501,
            kind: MoveLocationKind::ImportExport,
            drive_serial: None,
        },
        home_address: Some(1001),
    };
    let row = |barcode, address, kind, identity| {
        json!({"barcode":barcode,"address":address,
        "element_type":kind,"medium_type":1,"source_address":null,"home_slot":null,
        "media_identity":identity})
    };
    let placements = BTreeMap::from([(501, [7; 24])]);
    for (other_identity, other_address, other_kind, target_identity, valid) in [
        (replacement, 1002, 2, Some(replacement), false),
        (replacement, 256, 4, Some(replacement), false),
        (original, 1002, 2, None, false),
        (original, 256, 4, Some(replacement), false),
        (Uuid::new_v4(), 1002, 2, Some(original), false),
        (Uuid::new_v4(), 1002, 2, Some(replacement), true),
        (Uuid::new_v4(), 1002, 2, None, true),
    ] {
        sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        let mut volumes = vec![row("OTHERL8", other_address, other_kind, other_identity)];
        if let Some(identity) = target_identity {
            volumes.push(row("NEWL8", 501, 3, identity));
        }
        sample["volumes"] = json!(volumes);
        sample["drives"][0]["barcode"] = if other_kind == 4 {
            json!("OTHERL8")
        } else {
            Value::Null
        };
        catalog
            .record_changer_inventory_sample(&serial, route, claim, &sample, Some(&placements))
            .await
            .unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let result = export_pickup_inventory_at(&tr, ns, &serial, &plan, original).await;
        if valid {
            assert_eq!(result.unwrap().medium.map(|m| m.identity), target_identity);
        } else {
            assert!(
                matches!(result, Err(CatalogError::Invalid(_))),
                "conflicting identity was accepted at {other_address}"
            );
        }
    }
}
