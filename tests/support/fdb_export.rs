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
    export_after_unknown_move(UnknownMove::Host);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；换带器复位与接管，仅使用模拟磁带"]
fn physical_export_stops_after_move_reset_attention() {
    export_after_unknown_move(UnknownMove::Reset);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；延迟 sense 不证明当前 MOVE 未执行，仅使用模拟磁带"]
fn physical_export_does_not_settle_move_with_deferred_attention() {
    export_after_unknown_move(UnknownMove::DeferredAttention);
}

#[derive(Clone, Copy)]
enum UnknownMove {
    Host,
    Reset,
    DeferredAttention,
}

fn export_after_unknown_move(fault: UnknownMove) {
    let reset = matches!(fault, UnknownMove::Reset);
    let original_error = match fault {
        UnknownMove::Host => "SCSI host error: 0x0003",
        UnknownMove::Reset => "原MOVE",
        UnknownMove::DeferredAttention => "sense_key=0x06, asc=0x28, ascq=0x00",
    };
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
    match fault {
        UnknownMove::Reset => owner
            .move_busy
            .reset_attention
            .store(true, Ordering::SeqCst),
        UnknownMove::Host => owner.fail_move.store(true, Ordering::SeqCst),
        UnknownMove::DeferredAttention => {
            *owner.move_busy.rejection.lock().unwrap() =
                MoveTestRejection::DeferredMediumMayHaveChanged;
            *owner.move_busy.remaining.lock().unwrap() = Some(1);
        }
    }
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
                    .is_some_and(|s| s.contains(original_error))
            {
                assert_eq!(task["status"], "running");
                assert!(task["execution"]["non_execution"].is_null());
                return task;
            }
            assert!(Instant::now() < deadline, "{task}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let unknown = if reset {
        let lost = next_owner_event(&owner.events);
        assert!(
            matches!(lost, ExecEvent::Lost { round: 100, .. }),
            "{lost:?}"
        );
        client.management_status(&request).unwrap().unwrap()
    } else {
        wait_unknown(&client, 100)
    };
    assert_eq!(owner.moves(), 1);
    assert_eq!(unknown["status"], "running");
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
    let device = f.library.changer_as(71);
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    if !reset {
        changer
            .move_medium(map.storage_start, map.storage_start + 1)
            .unwrap();
    }
    let owner = Owner::start_mode(&f, 101, json!({}), true);
    let inventory_reads = || {
        owner
            .trace
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c[0] == 0xb8)
            .count()
    };
    let start = inventory_reads();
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
    if !reset {
        // The second new inventory poll follows the first reconciliation
        // and its diagnostic update. Keep the contradictory slot until then.
        let deadline = Instant::now() + Duration::from_secs(25);
        while inventory_reads() < start + 2 {
            assert!(Instant::now() < deadline, "接管尚未复核矛盾库存");
            std::thread::sleep(Duration::from_millis(20));
        }
        let task = client.management_status(&request).unwrap().unwrap();
        assert_eq!(task["execution"]["error"], unknown["execution"]["error"]);
        changer
            .move_medium(map.storage_start + 1, map.storage_start)
            .unwrap();
        assert!(
            unknown["execution"]["error"]
                .as_str()
                .unwrap()
                .contains(original_error)
        );
        assert!(
            recovered["execution"]["error"]
                .as_str()
                .unwrap()
                .contains(original_error)
        );
    }
    assert_eq!(owner.moves(), 0);
    assert_eq!(recovered["execution"]["plan"], unknown["execution"]["plan"]);
    // Simulate the original device effect becoming visible after the unknown
    // reply. Recovery may confirm that effect; it must not submit another MOVE.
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
    pre_upgrade_online_move(UpgradeMove::Moved);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；旧在线 Prepared 安全失败，仅使用模拟磁带"]
fn pre_upgrade_online_prepared_move_fails_without_mechanical_effects() {
    pre_upgrade_online_move(UpgradeMove::Prepared);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；旧在线 Unloading 接管，仅使用模拟磁带"]
fn pre_upgrade_online_unloading_waits_for_unload_then_fails_without_move() {
    pre_upgrade_online_move(UpgradeMove::Unloading { completed: false });
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；接管前已完成旧在线 UNLOAD，仅使用模拟磁带"]
fn pre_upgrade_online_unloading_can_settle_an_already_unloaded_drive() {
    pre_upgrade_online_move(UpgradeMove::Unloading { completed: true });
}

#[derive(Clone, Copy)]
enum UpgradeMove {
    Prepared,
    Unloading { completed: bool },
    Moved,
}

fn pre_upgrade_online_move(checkpoint: UpgradeMove) {
    let already_moved = matches!(checkpoint, UpgradeMove::Moved);
    let unloading = matches!(checkpoint, UpgradeMove::Unloading { .. });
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
        if unloading {
            changer
                .move_medium(map.storage_start, map.dt_start)
                .unwrap();
        }
        let plan = MovePlan {
            version: 1,
            barcode: barcode.into(),
            captured_at: tape_rs::ltfs::label::ltfs_time_now(),
            map: map.clone(),
            source: MoveLocation {
                address: if unloading {
                    map.dt_start
                } else {
                    map.storage_start
                },
                kind: if unloading {
                    MoveLocationKind::Drive
                } else {
                    MoveLocationKind::Storage
                },
                drive_serial: unloading.then(|| "SIMDRV0000".into()),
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
        if unloading {
            f.catalog
                .stage_media_move(&f.serial, f.route, 100, &native, MovePhase::Unloading)
                .await
                .unwrap();
            if matches!(checkpoint, UpgradeMove::Unloading { completed: true }) {
                TapeDrive::new(&f.library.drive_as(0, 71)).unload().unwrap();
            }
        }
        if already_moved {
            f.catalog
                .stage_media_move(&f.serial, f.route, 100, &native, MovePhase::Moving)
                .await
                .unwrap();
            changer
                .move_medium(map.storage_start, map.ie_start)
                .unwrap();
        }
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
    if matches!(checkpoint, UpgradeMove::Unloading { completed: false }) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let task = client.management_status(&request).unwrap().unwrap();
            assert_eq!(task["status"], "running", "{task}");
            if task["owner_epoch"] == 101
                && task["execution"]["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("Access=0"))
            {
                assert_eq!(task["execution"]["phase"], "unloading");
                break;
            }
            assert!(Instant::now() < deadline, "{task}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            server
                .request("GET", &format!("/readyz?library={}", f.serial), None)
                .0,
            503
        );
        // Make the original effect visible at the simulator device boundary.
        TapeDrive::new(&f.library.drive_as(0, 71)).unload().unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    let done = loop {
        let task = client.management_status(&request).unwrap().unwrap();
        if task["status"] == if already_moved { "succeeded" } else { "failed" } {
            break task;
        }
        assert!(
            Instant::now() < deadline,
            "旧在线搬带必须结清原回执：{task}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(done["request"], *request.value());
    assert_eq!(done["owner_epoch"], 101);
    let after = client
        .tape(&f.serial, &ns.to_string(), None, barcode)
        .unwrap();
    assert_eq!(
        after["tape"]["location_kind"],
        if already_moved {
            "ieslot"
        } else if unloading {
            "drive"
        } else {
            "homeslot"
        }
    );
    assert_eq!(after["tape"]["assignment"], before["tape"]["assignment"]);
    if !already_moved {
        assert_eq!(
            done["execution"]["phase"],
            if unloading { "unloading" } else { "prepared" }
        );
        assert_eq!(
            done["result"]["effects"],
            if unloading {
                "move_not_started"
            } else {
                "not_started"
            }
        );
        assert!(
            !owner
                .trace
                .lock()
                .unwrap()
                .iter()
                .any(|c| c[0] == 0xa5 || c[0] == 0x1b),
            "接管不得发机械命令"
        );
    }
    let ready = server.request("GET", &format!("/readyz?library={}", f.serial), None);
    assert_eq!(ready.0, 200, "结清后应解除原机械占用");
    assert_eq!(client.management_status(&request).unwrap(), Some(done));
    drop(server);
    drop(ctx);
    drop(owner);
    fs::remove_dir_all(f.root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；单次及持续 BUSY 安全失败，仅使用模拟磁带"]
fn physical_export_busy_fails_durably_and_releases_the_library() {
    rejected_export_fails_durably_and_releases_the_library(MoveTestRejection::Busy);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；TASK SET FULL 安全失败，仅使用模拟磁带"]
fn physical_export_task_set_full_is_a_durable_rejection() {
    rejected_export_fails_durably_and_releases_the_library(MoveTestRejection::TaskSetFull);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；非 fencing UNIT ATTENTION，仅使用模拟磁带"]
fn physical_export_medium_attention_is_a_durable_rejection() {
    rejected_export_fails_durably_and_releases_the_library(MoveTestRejection::MediumMayHaveChanged);
}

fn rejected_export_fails_durably_and_releases_the_library(rejection: MoveTestRejection) {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (remaining, from_drive) in [(1, false), (0, false), (1, true)] {
        let f = rt.block_on(fixture(&cluster));
        let barcode = "BUSY00L8";
        f.library
            .insert_cartridge(SimCartridge::blank(barcode, 64 << 20), 0)
            .unwrap();
        if from_drive {
            f.library.load_into_drive(barcode, 0).unwrap();
        }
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
        let request = client.prepare_control(&f.serial, ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot","pool":null,"volume":null,"revision":null}),
        ).unwrap();
        let path = format!("/libraries/{}/admin/tapes/{barcode}/export", f.serial);
        *owner.move_busy.rejection.lock().unwrap() = rejection;
        *owner.move_busy.remaining.lock().unwrap() = Some(remaining);
        assert_eq!(
            post(&server, &path, &ns.to_string(), request.value()).0,
            202
        );
        let done = wait_task(&client, &request);
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["request"], *request.value());
        assert_eq!(done["execution"]["phase"], "moving");
        assert_eq!(done["result"]["non_execution"], rejection.receipt_kind());
        assert_eq!(done["result"]["scsi_status"], rejection.status());
        assert_eq!(
            done["result"]["effects"],
            if from_drive {
                "move_not_started"
            } else {
                "not_started"
            }
        );
        assert_eq!(
            owner
                .trace
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c[0] == 0x1b && c[4] == 0)
                .count(),
            usize::from(from_drive)
        );
        assert_eq!(
            done["execution"]["non_execution"]["scsi_sense"],
            json!(rejection.sense())
        );
        assert_eq!(done["result"]["scsi_sense"], json!(rejection.sense()));
        assert_eq!(owner.moves(), 1, "明确拒绝后不自动重发 MOVE");
        assert_eq!(
            client
                .tape(&f.serial, &ns.to_string(), None, barcode)
                .unwrap()["tape"]["location_kind"],
            if from_drive { "drive" } else { "homeslot" }
        );
        assert_eq!(
            server
                .request("GET", &format!("/readyz?library={}", f.serial), None)
                .0,
            200
        );
        assert_eq!(
            post(&server, &path, &ns.to_string(), request.value()),
            (202, done.clone())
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
            post(&server, &path, &ns.to_string(), request.value()),
            (202, done.clone())
        );
        assert_eq!(client.management_status(&request).unwrap(), Some(done));
        assert_eq!(owner.moves(), 0, "接管不能重发已安全失败的原请求");
        // A distinct, explicitly requested operation can now use the released gate
        // and the preserved home proof; it does not rewrite the failed request.
        let next = client
            .prepare_control(&f.serial, ns, request.value()["change"].clone())
            .unwrap();
        assert_eq!(post(&server, &path, &ns.to_string(), next.value()).0, 202);
        assert_eq!(wait_task(&client, &next)["status"], "succeeded");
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
}

/// Pauses only the explicitly supplied disposable FDB process and always resumes
/// it on unwind. Its argv must bind exactly the test cluster; never accepts a
/// production FDB service or a PID discovered by process-name matching.
struct StoppedTestFdb {
    pid: u32,
}
impl StoppedTestFdb {
    fn stop(cluster: &str) -> Self {
        let pid: u32 = std::env::var("FDB_TEST_SERVER_PID")
            .expect("requires dedicated FDB_TEST_SERVER_PID")
            .parse()
            .unwrap();
        assert!(pid > 1);
        let argv = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        let args: Vec<_> = argv.split(|b| *b == 0).collect();
        assert!(args[0].ends_with(b"/fdbserver"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == b"-C" && w[1] == cluster.as_bytes())
        );
        assert!(
            std::process::Command::new("kill")
                .args(["-STOP", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
        Self { pid }
    }
}
impl Drop for StoppedTestFdb {
    fn drop(&mut self) {
        assert!(
            std::process::Command::new("kill")
                .args(["-CONT", &self.pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
}
struct HeldBusyReply(Arc<MoveBusy>);
impl Drop for HeldBusyReply {
    fn drop(&mut self) {
        self.0.hold_reply.store(false, Ordering::SeqCst);
    }
}

#[test]
#[ignore = "需要独占隔离 FDB_TEST_CLUSTER 与 FDB_TEST_SERVER_PID；暂停测试 FDB，仅使用模拟磁带"]
fn physical_export_busy_keeps_its_proof_during_fdb_failure_and_fails_closed_on_takeover() {
    export_rejection_during_fdb_failure(MoveTestRejection::Busy);
}

#[test]
#[ignore = "需要独占隔离 FDB_TEST_CLUSTER 与 FDB_TEST_SERVER_PID；TASK SET FULL 与 FDB 故障"]
fn physical_export_task_set_full_survives_fdb_failure_or_stays_unknown() {
    export_rejection_during_fdb_failure(MoveTestRejection::TaskSetFull);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；UNIT ATTENTION 拒绝证明恢复，仅使用模拟磁带"]
fn physical_export_medium_attention_survives_fdb_failure_or_stays_unknown() {
    export_rejection_during_fdb_failure(MoveTestRejection::MediumMayHaveChanged);
}

fn export_rejection_during_fdb_failure(rejection: MoveTestRejection) {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for lose_owner in [false, true] {
        let f = rt.block_on(fixture(&cluster));
        let barcode = "BUSY01L8";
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
        let request = client.prepare_control(&f.serial, ns,
            json!({"kind":"media-move","barcode":barcode,"destination":"ieslot","pool":null,"volume":null,"revision":null}),
        ).unwrap();
        let path = format!("/libraries/{}/admin/tapes/{barcode}/export", f.serial);
        *owner.move_busy.rejection.lock().unwrap() = rejection;
        *owner.move_busy.remaining.lock().unwrap() = Some(1);
        owner.move_busy.hold_reply.store(true, Ordering::SeqCst);
        let held = HeldBusyReply(owner.move_busy.clone());
        assert_eq!(
            post(&server, &path, &ns.to_string(), request.value()).0,
            202
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while !owner.move_busy.reply_waiting.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let original = client.management_status(&request).unwrap().unwrap();
        assert_eq!(original["execution"]["phase"], "moving");
        let stopped = StoppedTestFdb::stop(&cluster);
        drop(held); // The target rejection now returns while the actual database is unavailable.
        std::thread::sleep(if lose_owner {
            Duration::from_secs(6)
        } else {
            Duration::from_millis(100)
        });
        assert_eq!(owner.moves(), 1, "FDB 故障时不能重发已被拒绝的 MOVE");
        if !lose_owner {
            drop(stopped);
            let done = wait_task(&client, &request);
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(done["result"]["non_execution"], rejection.receipt_kind());
            assert_eq!(done["result"]["scsi_status"], rejection.status());
            assert_eq!(done["result"]["scsi_sense"], json!(rejection.sense()));
            assert_eq!(done["execution"]["plan"], original["execution"]["plan"]);
            assert_eq!(owner.moves(), 1);
            assert_eq!(
                post(&server, &path, &ns.to_string(), request.value()),
                (202, done)
            );
            drop(server);
            drop(ctx);
            drop(owner);
        } else {
            // Losing the executor before its hardware reply is durable cannot
            // manufacture a rejection proof on the next owner. Keep Moving unknown.
            let lost = next_owner_event(&owner.events);
            assert!(
                matches!(lost, ExecEvent::Lost { round: 100, .. }),
                "FDB 故障须撤销原 owner：{lost:?}"
            );
            assert!(!owner.permission.allows(100, Phase::Serving));
            drop(owner);
            drop(stopped);
            drop(server);
            drop(ctx);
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
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let task = client.management_status(&request).unwrap().unwrap();
                assert_eq!(task["status"], "running", "{task}");
                assert_eq!(task["execution"]["plan"], original["execution"]["plan"]);
                if task["execution"]["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("原MOVE"))
                {
                    break;
                }
                assert!(Instant::now() < deadline, "{task}");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(owner.moves(), 0, "非执行证据未落库，接管不得重放原 MOVE");
            assert_eq!(
                client
                    .tape(&f.serial, &ns.to_string(), None, barcode)
                    .unwrap()["tape"]["location_kind"],
                "homeslot"
            );
            assert_eq!(
                server
                    .request("GET", &format!("/readyz?library={}", f.serial), None)
                    .0,
                503
            );
            // As in the existing unknown-result regression, make the original
            // effect visible at the simulator boundary to verify safe settlement.
            let device = f.library.changer_as(71);
            let mut changer = MediumChanger::new(&device);
            let map = changer.load_address_map().unwrap().clone();
            changer
                .move_medium(map.storage_start, map.ie_start)
                .unwrap();
            assert_eq!(wait_task(&client, &request)["status"], "succeeded");
            assert_eq!(owner.moves(), 0);
            drop(server);
            drop(ctx);
            drop(owner);
        }
        fs::remove_dir_all(f.root).unwrap();
    }
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；BUSY 与外部位置矛盾及接管，仅使用模拟磁带"]
fn physical_export_busy_proof_survives_a_conflicting_target_and_takeover() {
    export_rejection_proof_survives_conflicting_target(MoveTestRejection::Busy);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；TASK SET FULL、库存矛盾与接管，仅使用模拟磁带"]
fn physical_export_task_set_full_proof_survives_conflict_and_takeover() {
    export_rejection_proof_survives_conflicting_target(MoveTestRejection::TaskSetFull);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；UNIT ATTENTION 拒绝证明恢复，仅使用模拟磁带"]
fn physical_export_medium_attention_survives_conflict_and_takeover() {
    export_rejection_proof_survives_conflicting_target(MoveTestRejection::MediumMayHaveChanged);
}

fn export_rejection_proof_survives_conflicting_target(rejection: MoveTestRejection) {
    let status = rejection.status();
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let f = rt.block_on(fixture(&cluster));
    let barcode = "BUSY02L8";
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
    let request = client.prepare_control(&f.serial, ns, json!({"kind":"media-move","barcode":barcode,"destination":"ieslot","pool":null,"volume":null,"revision":null})).unwrap();
    let path = format!("/libraries/{}/admin/tapes/{barcode}/export", f.serial);
    *owner.move_busy.rejection.lock().unwrap() = rejection;
    *owner.move_busy.remaining.lock().unwrap() = Some(1);
    owner.move_busy.hold_reply.store(true, Ordering::SeqCst);
    let held = HeldBusyReply(owner.move_busy.clone());
    assert_eq!(
        post(&server, &path, &ns.to_string(), request.value()).0,
        202
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    while !owner.move_busy.reply_waiting.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    // Out-of-band simulated movement contradicts the original rejection; it
    // must never be attributed to the command that was explicitly rejected.
    let device = f.library.changer_as(71);
    let mut changer = MediumChanger::new(&device);
    let map = changer.load_address_map().unwrap().clone();
    changer
        .move_medium(map.storage_start, map.ie_start)
        .unwrap();
    drop(held);
    let wait_conflict = |client: &FdbClient| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let task = client.management_status(&request).unwrap().unwrap();
            assert_eq!(
                task["status"], "running",
                "明确拒绝不能将独立移动记为原操作成功：{task}"
            );
            if task["execution"]["non_execution"]["scsi_status"] == status
                && task["execution"]["non_execution"]["scsi_sense"] == json!(rejection.sense())
                && task["execution"]["error"]
                    .as_str()
                    .is_some_and(|s| s.contains("矛盾"))
            {
                return task;
            }
            assert!(Instant::now() < deadline, "{task}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let rejected = wait_conflict(&client);
    assert_eq!(owner.moves(), 1);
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
    let recovered = wait_conflict(&client);
    assert_eq!(
        recovered["execution"]["non_execution"],
        rejected["execution"]["non_execution"]
    );
    assert_eq!(
        recovered["execution"]["plan"],
        rejected["execution"]["plan"]
    );
    assert_eq!(owner.moves(), 0);
    assert_eq!(
        server
            .request("GET", &format!("/readyz?library={}", f.serial), None)
            .0,
        503
    );
    // Restore the simulator's original source; now only the original failure
    // may settle, even after the contradictory target was once observed.
    changer
        .move_medium(map.ie_start, map.storage_start)
        .unwrap();
    let done = wait_task(&client, &request);
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["result"]["scsi_status"], status);
    assert_eq!(done["result"]["scsi_sense"], json!(rejection.sense()));
    assert_eq!(owner.moves(), 0);
    drop(server);
    drop(ctx);
    drop(owner);
    fs::remove_dir_all(f.root).unwrap();
}
