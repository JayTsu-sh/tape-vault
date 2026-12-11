use super::*;

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；1000+ 对象排序分页，模拟磁带，不访问真实设备"]
fn fdb_objects_follow_listobjects_v2_order_and_pagination() {
    use tape_rs::client::fdb::{FdbClient, ListObjectsOptions};
    use tape_rs::daemon::http::catalog as catalog_http;
    let cluster = std::env::var("FDB_TEST_CLUSTER").expect("FDB_TEST_CLUSTER");
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut objects = (0..1005).map(|i| format!("/x{i:04}")).collect::<Vec<_>>();
    objects.extend(["/a/x", "/a-/x", "/a.txt", "/a0", "/é/a", "/中文/a"].map(str::to_owned));
    let f = rt.block_on(fixture_with_objects(&cluster, &objects));
    let server = TestHttpServer::start(catalog_http::loaded_drive_status_router(
        f.catalog.clone(),
        [(f.serial.clone(), f.route)].into(),
        Vec::new(),
    ));
    let client = FdbClient::new([server.address.clone()])
        .unwrap()
        .with_timeouts(Duration::from_secs(1), Duration::from_secs(15));
    let mut options = ListObjectsOptions::default();
    let first = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(first["key_count"], 1000);
    assert_eq!(first["max_keys"], 1000);
    assert_eq!(first["is_truncated"], true);
    let token = first["next_continuation_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut keys = first["contents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["key"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    options.continuation_token = Some(token.clone());
    let second = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(second["is_truncated"], false);
    keys.extend(
        second["contents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["key"].as_str().unwrap().to_owned()),
    );
    let mut expected = objects
        .iter()
        .map(|p| p.trim_start_matches('/').to_owned())
        .collect::<Vec<_>>();
    expected.extend(["file-0", "file-1", "file-3"].map(str::to_owned));
    expected.sort();
    assert_eq!(
        keys, expected,
        "全池完整对象键排序，包含跨目录与 Unicode，排除其他池"
    );
    assert_eq!(
        keys.iter().take(4).map(String::as_str).collect::<Vec<_>>(),
        ["a-/x", "a.txt", "a/x", "a0"]
    );
    options.continuation_token = None;
    options.prefix.clear();
    options.delimiter = "/".into();
    options.max_keys = 2;
    let page = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(page["common_prefixes"], json!(["a-/"]));
    assert_eq!(page["contents"][0]["key"], "a.txt");
    assert_eq!(page["key_count"], 2);
    options.continuation_token = page["next_continuation_token"].as_str().map(str::to_owned);
    let page = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(page["common_prefixes"], json!(["a/"]));
    assert_eq!(page["contents"][0]["key"], "a0");
    options.continuation_token = None;
    options.prefix = "a".into();
    options.start_after = Some("a/x".into());
    let page = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(page["contents"][0]["key"], "a0");
    assert_eq!(page["common_prefixes"], json!([]));
    options.prefix = "中文/".into();
    options.start_after = None;
    let page = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(page["contents"][0]["key"], "中文/a");
    options.prefix = "missing/".into();
    assert_eq!(
        client
            .list_objects_v2(&f.serial, f.pools[0], &options)
            .unwrap()["key_count"],
        0
    );
    options = ListObjectsOptions {
        max_keys: 0,
        ..Default::default()
    };
    let page = client
        .list_objects_v2(&f.serial, f.pools[0], &options)
        .unwrap();
    assert_eq!(page["key_count"], 0);
    assert_eq!(page["is_truncated"], false);
    for (prefix, pool, delimiter) in [
        ("x", f.pools[0], ""),
        ("", f.pools[1], ""),
        ("", f.pools[0], "/"),
    ] {
        options = ListObjectsOptions {
            prefix: prefix.into(),
            delimiter: delimiter.into(),
            continuation_token: Some(token.clone()),
            ..Default::default()
        };
        assert!(
            client.list_objects_v2(&f.serial, pool, &options).is_err(),
            "token 不能跨池或查询条件重用"
        );
    }
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_ltfsctl"))
        .args([
            "-e",
            &server.address,
            "--library",
            &f.serial,
            "--pool",
            &f.pools[0].to_string(),
            "fdb",
            "list",
            "--prefix",
            "a",
            "--max-keys",
            "1000",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(result["key_count"], 4);
    drop(server);
    fs::remove_dir_all(f.root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；空池虚拟根，无真实设备"]
fn empty_pool_has_a_root_without_any_assigned_tapes() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").expect("FDB_TEST_CLUSTER");
    let _network = unsafe { foundationdb::boot() };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let pool = Uuid::new_v4();
    let f = rt.block_on(fixture_with_extra_pool(&cluster, &[], Some(pool)));
    let path = tape_rs::managed_catalog::pool_catalog_path(pool, b"/").unwrap();
    let root = rt
        .block_on(
            f.catalog
                .resolve_active_metadata_for_route(&f.serial, &path, f.route),
        )
        .unwrap();
    assert!(matches!(root,Some(ResolvedPath::Directory{id,..}) if !id.is_nil()));
    assert!(
        rt.block_on(
            f.catalog
                .resolve_active_metadata_for_route(&f.serial, b"/", f.route)
        )
        .is_err()
    );
    assert!(
        rt.block_on(
            f.catalog
                .list_active_children_for_route(&f.serial, b"/", None, 100, f.route)
        )
        .is_err()
    );
    let page = rt
        .block_on(f.catalog.list_active_objects_for_route(
            &f.serial,
            f.route,
            tape_rs::managed_catalog::ObjectListRequest {
                pool,
                prefix: "",
                delimiter: "",
                max_keys: 1000,
                start_after: "",
            },
        ))
        .unwrap();
    assert!(page.items.is_empty() && page.next.is_none());
    fs::remove_dir_all(f.root).unwrap();
}
