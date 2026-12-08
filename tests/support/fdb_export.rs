//! Physical export through public HTTP and SimLibrary; no real device paths.
use super::*;
use tape_rs::client::fdb::PreparedManagement;

fn post(
    server: &ReadHttpServer,
    path: &str,
    namespace: &str,
    value: &serde_json::Value,
) -> (u16, serde_json::Value) {
    let body = value.to_string();
    let (code, _, bytes) = server.request_body(
        "POST",
        path,
        Some(&format!(
            "Content-Type: application/json\r\nx-tapers-catalog-namespace: {namespace}\r\nContent-Length: {}\r\n",
            body.len()
        )),
        body.as_bytes(),
    );
    (code, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn wait_task(client: &FdbClient, request: &PreparedManagement) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let task = client.management_status(request).unwrap().unwrap();
        if matches!(
            task["status"].as_str(),
            Some("succeeded" | "failed" | "cancelled")
        ) {
            return task;
        }
        assert!(Instant::now() < deadline, "{task}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；公开 HTTP 与模拟磁带，不访问真实硬件"]
fn physical_export_moves_to_ie_and_retries_the_original_task() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = rt.block_on(fixture(&cluster));
    let barcode = "EXPO01L8";
    f.library
        .insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
        .unwrap();
    f.library
        .insert_cartridge(SimCartridge::blank("EXPFULL8", 64 << 20), 1)
        .unwrap();
    let owner = Owner::start_mode(&f, 100, json!({}), true);
    let ctx = context(&owner, 71, 100);
    // The device observer needs the same applied Serving state as HTTP.
    *owner.status.lock().unwrap() = ctx.status.lock().unwrap().clone();
    let server = ReadHttpServer::start(
        fdb_http::writer_router(
            f.catalog.clone(),
            BTreeMap::from([(f.serial.clone(), f.route)]),
            BTreeMap::from([(f.serial.clone(), ctx.clone())]),
            HashMap::new(),
            Default::default(),
        )
        .unwrap(),
    );
    let client = FdbClient::new([&server.address]).unwrap();
    let ns = f.route.route.namespace;
    let request = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot",
            "pool":null,"volume":null,"revision":null}),
        )
        .unwrap();
    let path = format!("/libraries/{}/admin/tapes/{barcode}/export", f.serial);
    let wrong_destination = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"homeslot",
            "pool":null,"volume":null,"revision":null}),
        )
        .unwrap();
    let (code, error) = post(&server, &path, &ns.to_string(), wrong_destination.value());
    assert_eq!(code, 400, "export 只能移至 I/E：{error}");
    assert!(
        client
            .management_status(&wrong_destination)
            .unwrap()
            .is_none()
    );
    for (field, value) in [
        ("library", json!("ANOTHER-LIBRARY")),
        ("namespace", json!(Uuid::new_v4().to_string())),
        ("operation", json!("not-a-uuid")),
    ] {
        let mut invalid = request.value().clone();
        invalid[field] = value;
        assert_eq!(
            post(&server, &path, &ns.to_string(), &invalid).0,
            400,
            "{field}"
        );
    }
    for (field, value) in [
        ("barcode", json!("OTHER0L8")),
        ("kind", json!("media-assign")),
        ("pool", json!(Uuid::new_v4().to_string())),
    ] {
        let mut invalid = request.value().clone();
        invalid["change"][field] = value;
        assert_eq!(
            post(&server, &path, &ns.to_string(), &invalid).0,
            400,
            "{field}"
        );
    }
    let mut missing = request.value().clone();
    missing["change"]
        .as_object_mut()
        .unwrap()
        .remove("revision");
    assert_eq!(post(&server, &path, &ns.to_string(), &missing).0, 400);
    for namespace in [String::new(), Uuid::new_v4().to_string()] {
        assert_eq!(post(&server, &path, &namespace, request.value()).0, 409);
    }
    assert!(client.management_status(&request).unwrap().is_none());
    let (code, queued) = post(&server, &path, &ns.to_string(), request.value());
    assert_eq!(code, 202, "{queued}");
    assert_eq!(queued["operation"], request.value()["operation"]);
    assert_eq!(queued["request"], *request.value());
    let done = wait_task(&client, &request);
    assert_eq!(done["status"], "succeeded", "{done}");
    let tape = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(tape["tape"]["location_kind"], "ieslot", "{tape}");
    assert!(tape["tape"]["assignment"].is_null());
    let (code, retried) = post(&server, &path, &ns.to_string(), request.value());
    assert_eq!(code, 202);
    assert_eq!(retried, done);
    let full = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":"EXPFULL8","destination":"ieslot",
            "pool":null,"volume":null,"revision":null}),
        )
        .unwrap();
    let full_path = format!("/libraries/{}/admin/tapes/EXPFULL8/export", f.serial);
    assert_eq!(
        post(&server, &full_path, &ns.to_string(), full.value()).0,
        202
    );
    assert_eq!(
        wait_task(&client, &full)["status"],
        "failed",
        "I/E 槽满不能成功"
    );
    assert_eq!(
        client
            .tape(&f.serial, &ns.to_string(), None, "EXPFULL8")
            .unwrap()["tape"]["location_kind"],
        "homeslot"
    );
    assert_eq!(
        post(
            &server,
            &path.replace("/export", "/move"),
            &ns.to_string(),
            wrong_destination.value()
        )
        .0,
        202
    );
    assert_eq!(
        wait_task(&client, &wrong_destination)["status"],
        "succeeded"
    );
    // A completed export must remain a receipt query even after a later move.
    assert_eq!(
        post(&server, &path, &ns.to_string(), request.value()).1,
        done
    );
    assert_eq!(
        client
            .tape(&f.serial, &ns.to_string(), None, barcode)
            .unwrap()["tape"]["location_kind"],
        "homeslot"
    );
    drop(server);
    drop(ctx);
    drop(owner);
    fs::remove_dir_all(f.root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；已分池卷出库安全条件，仅使用模拟磁带"]
fn physical_export_requires_offline_and_preserves_assignment_and_files() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = rt.block_on(fixture(&cluster));
    let barcode = "EXPO02L8";
    f.library
        .insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
        .unwrap();
    f.library.load_into_drive(barcode, 0).unwrap();
    let dev = f.library.drive(0);
    mkltfs(
        &dev,
        &MkltfsOptions {
            block_size: 64 << 10,
            ..Default::default()
        },
    )
    .unwrap();
    let mut volume = LtfsVolume::mount(&dev).unwrap();
    volume
        .append_file("/retained.txt", &mut b"retained on export".as_slice())
        .unwrap();
    volume.commit().unwrap();
    drop(volume);
    fixture_return_to_storage(&f.library, 0);
    let owner = Owner::start_mode(&f, 100, json!({}), true);
    let ctx = context(&owner, 71, 100);
    *owner.status.lock().unwrap() = ctx.status.lock().unwrap().clone();
    let server = ReadHttpServer::start(
        fdb_http::writer_router(
            f.catalog.clone(),
            BTreeMap::from([(f.serial.clone(), f.route)]),
            BTreeMap::from([(f.serial.clone(), ctx.clone())]),
            HashMap::new(),
            Default::default(),
        )
        .unwrap(),
    );
    let client = FdbClient::new([&server.address]).unwrap();
    let ns = f.route.route.namespace;
    client
        .create_pool(
            &f.serial,
            ns,
            f.pools[0],
            "export-test",
            200_000,
            1_793_405_000_123,
        )
        .unwrap();
    let import = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-import","pool":f.pools[0].to_string(),"barcode":barcode,
            "volume":null,"path":"/","merge_tapes":true}),
        )
        .unwrap();
    let saved = f.root.join("import.json");
    import.save_new(&saved).unwrap();
    super::intake::wait_media(&client, &saved).unwrap();
    let original_file = client
        .stat(&f.serial, f.pools[0], "/retained.txt")
        .unwrap()
        .unwrap();
    let policy = client
        .management_policy(&f.serial, "tape", barcode)
        .unwrap();
    assert_eq!(policy["policy"]["online"], true);
    let request = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot",
            "pool":policy["policy"]["pool"],"volume":policy["policy"]["volume"],
            "revision":policy["policy"]["revision"]}),
        )
        .unwrap();
    let path = format!("/libraries/{}/admin/tapes/{barcode}/export", f.serial);
    assert_eq!(
        post(&server, &path, &ns.to_string(), request.value()).0,
        202
    );
    let refused = wait_task(&client, &request);
    assert_eq!(refused["status"], "failed", "在线卷禁止出库：{refused}");
    let tape = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(tape["tape"]["location_kind"], "drive");
    assert_eq!(
        client.stat(&f.serial, f.pools[0], "/retained.txt").unwrap(),
        Some(original_file.clone())
    );
    let offline = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"tape","barcode":barcode,"pool":policy["policy"]["pool"],
            "volume":policy["policy"]["volume"],"revision":policy["policy"]["revision"],
            "patch":{"online":false,"offline_message":"physical export"}}),
        )
        .unwrap();
    let saved = f.root.join("offline.json");
    offline.save_new(&saved).unwrap();
    assert_eq!(
        client.run_management_saved(&saved).unwrap()["status"],
        "succeeded"
    );
    let offline_policy = client
        .management_policy(&f.serial, "tape", barcode)
        .unwrap();
    let before = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(before["tape"]["assignment"]["online"], false);
    let stale = client
        .prepare_control(&f.serial, ns, request.value()["change"].clone())
        .unwrap();
    assert_eq!(post(&server, &path, &ns.to_string(), stale.value()).0, 202);
    assert_eq!(wait_task(&client, &stale)["status"], "failed");
    let export = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot",
            "pool":offline_policy["policy"]["pool"],"volume":offline_policy["policy"]["volume"],
            "revision":offline_policy["policy"]["revision"]}),
        )
        .unwrap();
    assert_eq!(post(&server, &path, &ns.to_string(), export.value()).0, 202);
    let done = wait_task(&client, &export);
    assert_eq!(done["status"], "succeeded", "{done}");
    let after = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(after["tape"]["location_kind"], "ieslot");
    assert_eq!(after["tape"]["assignment"], before["tape"]["assignment"]);
    assert_eq!(
        client.stat(&f.serial, f.pools[0], "/retained.txt").unwrap(),
        Some(original_file)
    );
    drop(server);
    drop(ctx);
    drop(owner);
    fs::remove_dir_all(f.root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；MOVE 未知结果与接管，仅使用模拟磁带"]
fn physical_export_does_not_replay_an_unconfirmed_move_after_takeover() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = rt.block_on(fixture(&cluster));
    let barcode = "EXPO03L8";
    f.library
        .insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
        .unwrap();
    let owner = Owner::start_mode(&f, 100, json!({}), true);
    let ctx = context(&owner, 71, 100);
    *owner.status.lock().unwrap() = ctx.status.lock().unwrap().clone();
    let routes = BTreeMap::from([(f.serial.clone(), f.route)]);
    let server = ReadHttpServer::start(
        fdb_http::writer_router(
            f.catalog.clone(),
            routes.clone(),
            BTreeMap::from([(f.serial.clone(), ctx.clone())]),
            HashMap::new(),
            Default::default(),
        )
        .unwrap(),
    );
    let client = FdbClient::new([&server.address]).unwrap();
    let ns = f.route.route.namespace;
    let request = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot",
            "pool":null,"volume":null,"revision":null}),
        )
        .unwrap();
    let path = format!("/libraries/{}/admin/tapes/{barcode}/export", f.serial);
    owner.fail_move.store(true, Ordering::SeqCst);
    assert_eq!(
        post(&server, &path, &ns.to_string(), request.value()).0,
        202
    );
    let wait_unknown = |client: &FdbClient, epoch: u64| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let task = client.management_status(&request).unwrap().unwrap();
            assert_eq!(task["request"], *request.value());
            assert!(
                task["status"] != "succeeded" && task["status"] != "failed",
                "未知 MOVE 不能重发或结清：{task}"
            );
            if task["owner_epoch"] == epoch
                && task["execution"]["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("原MOVE"))
            {
                assert_eq!(task["status"], "running");
                return task;
            }
            assert!(Instant::now() < deadline, "{task}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let unknown = wait_unknown(&client, 100);
    assert_eq!(unknown["execution"]["phase"], "moving");
    assert_eq!(
        client
            .tape(&f.serial, &ns.to_string(), None, barcode)
            .unwrap()["tape"]["location_kind"],
        "homeslot"
    );
    drop(server);
    drop(ctx);
    drop(owner);
    let owner = Owner::start_mode(&f, 101, json!({}), true);
    let ctx = context(&owner, 71, 101);
    *owner.status.lock().unwrap() = ctx.status.lock().unwrap().clone();
    let server = ReadHttpServer::start(
        fdb_http::writer_router(
            f.catalog.clone(),
            routes,
            BTreeMap::from([(f.serial.clone(), ctx.clone())]),
            HashMap::new(),
            Default::default(),
        )
        .unwrap(),
    );
    let client = FdbClient::new([&server.address]).unwrap();
    assert_eq!(
        post(&server, &path, &ns.to_string(), request.value()).0,
        202
    );
    let recovered = wait_unknown(&client, 101);
    assert_eq!(recovered["execution"]["plan"], unknown["execution"]["plan"]);
    // Simulate the original device effect becoming visible after the unknown
    // reply. Recovery may confirm that effect; it must not submit another MOVE.
    let device = f.library.changer_as(71);
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    changer
        .move_medium(map.storage_start, map.ie_start)
        .unwrap();
    let done = wait_task(&client, &request);
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["execution"]["plan"], unknown["execution"]["plan"]);
    assert_eq!(
        client
            .tape(&f.serial, &ns.to_string(), None, barcode)
            .unwrap()["tape"]["location_kind"],
        "ieslot"
    );
    drop(server);
    drop(ctx);
    drop(owner);
    fs::remove_dir_all(f.root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；旧版在线搬带检查点恢复，仅使用模拟磁带"]
fn pre_upgrade_online_move_can_finalize_its_confirmed_original_destination() {
    use tape_rs::managed_catalog::{
        ManagementRequest, MoveLocation, MoveLocationKind, MovePhase, MovePlan,
    };

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = rt.block_on(fixture(&cluster));
    let barcode = "UPGR00L8";
    f.library
        .insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
        .unwrap();
    f.library.load_into_drive(barcode, 0).unwrap();
    mkltfs(
        &f.library.drive(0),
        &MkltfsOptions {
            block_size: 64 << 10,
            ..Default::default()
        },
    )
    .unwrap();
    fixture_return_to_storage(&f.library, 0);
    let owner = Owner::start_mode(&f, 100, json!({}), true);
    let ctx = context(&owner, 71, 100);
    *owner.status.lock().unwrap() = ctx.status.lock().unwrap().clone();
    let routes = BTreeMap::from([(f.serial.clone(), f.route)]);
    let server = ReadHttpServer::start(
        fdb_http::writer_router(
            f.catalog.clone(),
            routes.clone(),
            BTreeMap::from([(f.serial.clone(), ctx.clone())]),
            HashMap::new(),
            Default::default(),
        )
        .unwrap(),
    );
    let client = FdbClient::new([&server.address]).unwrap();
    let ns = f.route.route.namespace;
    client
        .create_pool(
            &f.serial,
            ns,
            f.pools[0],
            "upgrade",
            200_000,
            1_793_405_000_123,
        )
        .unwrap();
    let import = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-import","pool":f.pools[0],
            "barcode":barcode,"volume":null,"path":"/","merge_tapes":true}),
        )
        .unwrap();
    let saved = f.root.join("import.json");
    import.save_new(&saved).unwrap();
    super::intake::wait_media(&client, &saved).unwrap();
    let before = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(before["tape"]["assignment"]["online"], true);
    assert_eq!(before["tape"]["location_kind"], "homeslot");
    let policy = client
        .management_policy(&f.serial, "tape", barcode)
        .unwrap();
    let request = client
        .prepare_control(
            &f.serial,
            ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot",
            "pool":policy["policy"]["pool"],"volume":policy["policy"]["volume"],
            "revision":policy["policy"]["revision"]}),
        )
        .unwrap();
    drop(server);
    drop(ctx);
    drop(owner);

    // Build an exact pre-upgrade checkpoint. The old implementation allowed
    // online members to move; temporarily clear only that bit while using the
    // current journal API, then restore the original bytes and pinned revision.
    // This is isolated fixture setup, never an application recovery operation.
    rt.block_on(async {
        let db = foundationdb::Database::new(Some(&cluster)).unwrap();
        let mut key = b"tape-rs/catalog/22/d/".to_vec();
        for component in [f.serial.as_bytes(), barcode.as_bytes()] {
            key.extend_from_slice(component);
            key.extend_from_slice(b"\0\0");
        }
        let tr = db.create_trx().unwrap();
        let original = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        assert_eq!(original.len(), 60);
        assert_eq!(original[42], 1);
        let mut offline = original.clone();
        offline[42] = 0;
        tr.set(&key, &offline);
        tr.commit().await.unwrap();
        let native = ManagementRequest::parse(request.value().clone()).unwrap();
        f.catalog
            .admit_management(&f.serial, f.route, 100, &native)
            .await
            .unwrap();
        let device = f.library.changer_as(71);
        let mut changer = MediumChanger::new(&device);
        let map = changer.load_address_map().unwrap().clone();
        let plan = MovePlan {
            version: 1,
            barcode: barcode.into(),
            captured_at: tape_rs::ltfs::label::ltfs_time_now(),
            map: map.clone(),
            source: MoveLocation {
                address: map.storage_start,
                kind: MoveLocationKind::Storage,
                drive_serial: None,
            },
            destination: MoveLocation {
                address: map.ie_start,
                kind: MoveLocationKind::ImportExport,
                drive_serial: None,
            },
            home_address: Some(map.storage_start),
        };
        f.catalog
            .prepare_media_move(&f.serial, f.route, 100, &native, &plan)
            .await
            .unwrap();
        f.catalog
            .stage_media_move(&f.serial, f.route, 100, &native, MovePhase::Moving)
            .await
            .unwrap();
        changer
            .move_medium(map.storage_start, map.ie_start)
            .unwrap();
        let tr = db.create_trx().unwrap();
        tr.set(&key, &original);
        tr.commit().await.unwrap();
    });

    let owner = Owner::start_mode(&f, 101, json!({}), true);
    let ctx = context(&owner, 71, 101);
    *owner.status.lock().unwrap() = ctx.status.lock().unwrap().clone();
    let server = ReadHttpServer::start(
        fdb_http::writer_router(
            f.catalog.clone(),
            routes,
            BTreeMap::from([(f.serial.clone(), ctx.clone())]),
            HashMap::new(),
            Default::default(),
        )
        .unwrap(),
    );
    let client = FdbClient::new([&server.address]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let done = loop {
        let task = client.management_status(&request).unwrap().unwrap();
        if task["status"] == "succeeded" {
            break task;
        }
        assert!(
            Instant::now() < deadline,
            "旧版在线搬带已经到达原目标，升级后必须结清原回执：{task}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(done["request"], *request.value());
    assert_eq!(done["owner_epoch"], 101);
    let after = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(after["tape"]["location_kind"], "ieslot");
    assert_eq!(after["tape"]["assignment"], before["tape"]["assignment"]);
    let ready = server.request("GET", &format!("/readyz?library={}", f.serial), None);
    assert_eq!(ready.0, 200, "结清后应解除原机械占用");
    assert_eq!(client.management_status(&request).unwrap(), Some(done));
    drop(server);
    drop(ctx);
    drop(owner);
    fs::remove_dir_all(f.root).unwrap();
}
