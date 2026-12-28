use super::*;

// Independent wire fixture. Neither the production encoder nor decoder
// constructs these bytes. The only supported reader bit is the authority
// envelope itself; shared and paged data bits cannot be activated yet.
fn floor(generation: u64, mask: u32, namespace: Uuid, serial: &str, raw: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut identity = raw.to_vec();
    identity[0] = 1;
    let scope = Sha256::new()
        .chain_update(b"tape-rs/namespace-reader-floor/1")
        .chain_update(namespace.as_bytes())
        .chain_update(1u32.to_be_bytes())
        .chain_update((serial.len() as u32).to_be_bytes())
        .chain_update(serial.as_bytes())
        .chain_update(identity)
        .finalize();
    [
        generation.to_be_bytes().as_slice(),
        mask.to_be_bytes().as_slice(),
        Uuid::from_u128(271).as_bytes(),
        &[19; 32],
        scope.as_slice(),
    ]
    .concat()
}

async fn install(
    catalog: &ManagedCatalog,
    serial: &str,
    namespace: Uuid,
    route: &[u8],
    route_floor: Option<&[u8]>,
    namespace_floor: Option<&[u8]>,
) {
    let tr = catalog.db.create_trx().unwrap();
    let live = match route_floor {
        Some(floor) => [b"F", route, floor].concat(),
        None => route.to_vec(),
    };
    let state = match namespace_floor {
        Some(floor) => [b"F", &[7], floor].concat(),
        None => vec![7],
    };
    tr.set(&routing::active_key(serial), &live);
    tr.set(&namespace_key(namespace), &state);
    tr.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn authority_floor_excludes_old_decoder_and_keeps_matching_catalog_available() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = "FLOOR-TEST";
    let route = catalog
        .init_test_physical_drive_route(serial, ns, "DRV-FLOOR-TEST")
        .await
        .unwrap();
    let raw = catalog
        .db
        .create_trx()
        .unwrap()
        .get(&routing::active_key(serial), false)
        .await
        .unwrap()
        .unwrap()
        .to_vec();
    let root = catalog.node(ns, Uuid::nil()).await.unwrap().unwrap();
    assert_eq!(
        catalog
            .active_management_window(serial, route)
            .await
            .unwrap()
            .accepting,
        1
    );
    let baseline = floor(1, 1, ns, serial, &raw);
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&baseline)).await;
    assert!(
        catalog
            .pending_active_file_reservations(ns, None, 10)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    // Actual public entry points. A pre-existing cached historical route
    // remains the original identity and gets checked against live authority.
    assert_eq!(
        catalog.active_library_route(serial).await.unwrap(),
        Some(route)
    );
    assert_eq!(
        catalog.namespace_state(ns).await.unwrap(),
        Some(NamespaceState::Active)
    );
    assert_eq!(
        catalog.node(ns, Uuid::nil()).await.unwrap().unwrap().kind,
        root.kind
    );
    assert!(
        catalog
            .list_children(ns, Uuid::nil(), None, 10)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        catalog
            .active_management_window(serial, route)
            .await
            .unwrap()
            .accepting,
        1
    );
    assert!(matches!(
        catalog.resolve_path(ns, b"/").await.unwrap(),
        Some(ResolvedPath::Directory { .. })
    ));
    let volume = Uuid::new_v4();
    let pool = Uuid::new_v4();
    catalog
        .mounted_home_fixture(ns, serial, "DRV-FLOOR-TEST", "T001L8", volume, false)
        .await;
    catalog
        .pooled_drive_fixture(ns, serial, None, pool, volume, true)
        .await;
    assert_eq!(
        catalog
            .volume_placement(volume)
            .await
            .unwrap()
            .unwrap()
            .namespace,
        ns
    );
    let before_mode_change = catalog.db.create_trx().unwrap();
    routing::mark_shared_ie_route(&before_mode_change, serial)
        .await
        .unwrap();
    before_mode_change.commit().await.unwrap();
    let live = catalog
        .db
        .create_trx()
        .unwrap()
        .get(&routing::active_key(serial), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live[0], b'F');
    assert_eq!(live[1], b'S');
    assert_eq!(&live[74..], baseline.as_slice());
    assert_eq!(
        catalog.active_library_route(serial).await.unwrap(),
        Some(route)
    );
    assert!(routing::decode_active(&live).is_err());
    // Either half lost is a routed authority contradiction.
    install(&catalog, serial, ns, &raw, Some(&baseline), None).await;
    assert!(catalog.active_library_route(serial).await.is_err());
    install(&catalog, serial, ns, &raw, None, Some(&baseline)).await;
    assert!(
        catalog
            .pending_active_file_reservations(ns, None, 10)
            .await
            .is_err()
    );
    assert!(catalog.active_library_route(serial).await.is_err());
    assert!(catalog.namespace_state(ns).await.is_err());
    assert!(catalog.node(ns, Uuid::nil()).await.is_err());
    assert!(catalog.volume_placement(volume).await.is_err());
    let changed = floor(2, 1, ns, serial, &raw);
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&changed)).await;
    assert!(
        catalog
            .pending_active_file_reservations(ns, None, 10)
            .await
            .is_err()
    );
    assert!(catalog.active_library_route(serial).await.is_err());
    assert!(
        catalog
            .active_management_window(serial, route)
            .await
            .is_err()
    );
    assert!(catalog.resolve_path(ns, b"/").await.is_err());
    assert!(
        catalog
            .list_children(ns, Uuid::nil(), None, 10)
            .await
            .is_err()
    );
    assert!(catalog.pending_requests(ns, None, 10).await.is_err());
    // Route deleted under a supported namespace envelope.
    let tr = catalog.db.create_trx().unwrap();
    tr.clear(&routing::active_key(serial));
    tr.commit().await.unwrap();
    assert!(
        catalog
            .pending_active_file_reservations(ns, None, 10)
            .await
            .is_err()
    );
    assert!(catalog.namespace_state(ns).await.is_err());
    assert_eq!(catalog.active_library_route(serial).await.unwrap(), None);
    assert!(
        catalog
            .active_management_window(serial, route)
            .await
            .is_err()
    );
    assert!(catalog.volume_placement(volume).await.is_err());
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&baseline)).await;
    assert!(catalog.volume_placement(volume).await.unwrap().is_some());
    // Even an extra route with identical bytes is not a registered authority
    // for its claimed serial without the exact original activation certificate.
    let forged = "FLOOR-FORGED";
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&control::library_key(ns, forged), b"");
    tr.set(
        &routing::active_key(forged),
        &[b"F".as_slice(), raw.as_slice(), baseline.as_slice()].concat(),
    );
    tr.commit().await.unwrap();
    assert!(catalog.resolve_path(ns, b"/").await.is_err());
    assert!(catalog.active_library_route(serial).await.is_err());
    assert!(
        catalog
            .active_management_window(serial, route)
            .await
            .is_err()
    );
    let tr = catalog.db.create_trx().unwrap();
    tr.clear(&control::library_key(ns, forged));
    tr.clear(&routing::active_key(forged));
    tr.clear(&control::library_key(ns, serial));
    tr.commit().await.unwrap();
    assert!(catalog.namespace_state(ns).await.is_err());
    assert!(catalog.active_library_route(serial).await.is_err());
    assert!(
        catalog
            .active_management_window(serial, route)
            .await
            .is_err()
    );
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&control::library_key(ns, serial), b"");
    tr.commit().await.unwrap();
    assert!(catalog.volume_placement(volume).await.unwrap().is_some());
    let mut wrong_scope = baseline.clone();
    wrong_scope[60] ^= 1;
    install(
        &catalog,
        serial,
        ns,
        &raw,
        Some(&wrong_scope),
        Some(&wrong_scope),
    )
    .await;
    assert!(catalog.namespace_state(ns).await.is_err());
    assert!(catalog.active_library_route(serial).await.is_err());
    assert!(
        catalog
            .active_management_window(serial, route)
            .await
            .is_err()
    );
    assert!(catalog.volume_placement(volume).await.is_err());
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&baseline)).await;
    // Oversized or malformed membership never silently truncates the scope.
    let tr = catalog.db.create_trx().unwrap();
    for i in 0..64 {
        tr.set(&control::library_key(ns, &format!("EXTRA-{i:02}")), b"");
    }
    tr.commit().await.unwrap();
    assert!(catalog.namespace_state(ns).await.is_err());
    let tr = catalog.db.create_trx().unwrap();
    for i in 0..64 {
        tr.clear(&control::library_key(ns, &format!("EXTRA-{i:02}")));
    }
    tr.commit().await.unwrap();
    assert!(catalog.namespace_state(ns).await.is_ok());
    let unsupported = floor(1, 3, ns, serial, &raw);
    install(
        &catalog,
        serial,
        ns,
        &raw,
        Some(&unsupported),
        Some(&unsupported),
    )
    .await;
    assert!(catalog.active_library_route(serial).await.is_err());
    assert!(catalog.resolve_path(ns, b"/").await.is_err());
    assert!(catalog.node(ns, Uuid::nil()).await.is_err());
}

/// Run the real production executable in metadata-only mode. The process
/// never opens a drive, starts Raft device execution, or changes authority.
struct MetadataProcess(std::process::Child);

impl Drop for MetadataProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn loopback_address() -> String {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string()
}

fn metadata_process(
    binary: &str,
    cluster: &str,
    serial: &str,
    listen: &str,
    dir: &std::path::Path,
) -> MetadataProcess {
    let raft = loopback_address();
    let others = [loopback_address(), loopback_address()];
    let child = std::process::Command::new(binary)
        .arg("--id")
        .arg("1")
        .arg("--listen")
        .arg(&raft)
        .arg("--peer")
        .arg(format!("1={raft}"))
        .arg("--peer")
        .arg(format!("2={}", others[0]))
        .arg("--peer")
        .arg(format!("3={}", others[1]))
        .arg("--data-dir")
        .arg(dir)
        .arg("--fdb-cluster-file")
        .arg(cluster)
        .arg("--fdb-metadata-readonly")
        .arg("--client-listen")
        .arg(listen)
        .arg("--changer-serial")
        .arg(serial)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .unwrap();
    MetadataProcess(child)
}

fn query_context(listen: &str, serial: &str) -> std::io::Result<String> {
    use std::io::{Read, Write};
    use std::time::Duration;
    let mut stream =
        std::net::TcpStream::connect_timeout(&listen.parse().unwrap(), Duration::from_millis(500))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(format!("GET /libraries/{serial}/admin/context HTTP/1.1\r\nHost: {listen}\r\nConnection: close\r\n\r\n").as_bytes())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

fn wait_context(process: &mut MetadataProcess, listen: &str, serial: &str) -> String {
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "metadata-only process exited before listen"
        );
        if let Ok(reply) = query_context(listen, serial) {
            return reply;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "metadata-only startup timed out"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER 和已构建的新旧生产二进制；不访问设备"]
async fn authority_floor_real_metadata_process_and_old_direct_api() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let old = std::env::var("AUTHORITY_OLD_LTFSD").unwrap();
    let new = std::env::var("AUTHORITY_NEW_LTFSD").unwrap();
    let probe = std::env::var("AUTHORITY_OLD_PROBE").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = "FLOOR-METADATA";
    let route = catalog
        .init_test_physical_drive_route(serial, ns, "FLOOR-METADATA-DRIVE")
        .await
        .unwrap();
    let raw = catalog
        .db
        .create_trx()
        .unwrap()
        .get(&routing::active_key(serial), false)
        .await
        .unwrap()
        .unwrap()
        .to_vec();
    let original = catalog
        .active_management_window(serial, route)
        .await
        .unwrap();
    let dir = std::path::Path::new(&cluster).parent().unwrap();
    let old_dir = dir.join("old-metadata");
    let new_dir = dir.join("new-metadata");
    let listen = loopback_address();
    let mut old_process = metadata_process(&old, &cluster, serial, &listen, &old_dir);
    let before = wait_context(&mut old_process, &listen, serial);
    assert!(before.starts_with("HTTP/1.1 200"), "{before}");
    assert!(before.contains("first_retained"), "{before}");
    println!(
        "old metadata before floor: {}",
        before.lines().next().unwrap()
    );
    let old_probe = |namespace: Uuid, code: i32| {
        let output = std::process::Command::new(&probe)
            .arg(&cluster)
            .arg(namespace.to_string())
            .output()
            .unwrap();
        println!("{}", String::from_utf8_lossy(&output.stdout));
        assert_eq!(
            output.status.code(),
            Some(code),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };
    old_probe(ns, 0);
    let baseline = floor(1, 1, ns, serial, &raw);
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&baseline)).await;
    let after = query_context(&listen, serial).unwrap();
    assert!(
        after.starts_with("HTTP/1.1 500") || after.starts_with("HTTP/1.1 503"),
        "{after}"
    );
    assert!(after.contains("活动带库路由格式"), "{after}");
    println!(
        "old cached metadata after floor: {}",
        after.lines().next().unwrap()
    );
    old_probe(ns, 3);
    // Independent unaffected namespace still works for old direct reader.
    let other = Uuid::new_v4();
    catalog
        .init_test_physical_drive_route("FLOOR-OTHER", other, "FLOOR-OTHER-DRIVE")
        .await
        .unwrap();
    old_probe(other, 0);
    drop(old_process);
    let mut restart = metadata_process(&old, &cluster, serial, &listen, &old_dir);
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = restart.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "old metadata restart not fenced"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(2));
    assert!(query_context(&listen, serial).is_err());
    println!("old process restart exit {}", status.code().unwrap());
    let mut current = metadata_process(&new, &cluster, serial, &listen, &new_dir);
    let compatible = wait_context(&mut current, &listen, serial);
    assert!(compatible.starts_with("HTTP/1.1 200"), "{compatible}");
    assert_eq!(
        catalog
            .active_management_window(serial, route)
            .await
            .unwrap(),
        original
    );
    println!(
        "new metadata supported floor: {}",
        compatible.lines().next().unwrap()
    );
    let unsupported = floor(2, 3, ns, serial, &raw);
    install(
        &catalog,
        serial,
        ns,
        &raw,
        Some(&unsupported),
        Some(&unsupported),
    )
    .await;
    let incompatible = query_context(&listen, serial).unwrap();
    assert!(
        incompatible.starts_with("HTTP/1.1 500") || incompatible.starts_with("HTTP/1.1 503"),
        "{incompatible}"
    );
    assert!(
        incompatible.contains("格式兼容性权威无效或不支持"),
        "{incompatible}"
    );
    drop(current);
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn authority_floor_registry_requires_exact_original_route_and_namespace() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = "FLOOR-REGISTRY";
    let route = catalog.onboard_test_library(serial, ns).await.unwrap();
    let raw = catalog
        .db
        .create_trx()
        .unwrap()
        .get(&routing::active_key(serial), false)
        .await
        .unwrap()
        .unwrap()
        .to_vec();
    let baseline = floor(1, 1, ns, serial, &raw);
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&baseline)).await;
    assert_eq!(
        catalog
            .get_active_managed_library(serial)
            .await
            .unwrap()
            .unwrap()
            .1,
        route
    );
    assert_eq!(
        catalog.list_active_managed_libraries().await.unwrap().len(),
        1
    );
    let changed = floor(2, 1, ns, serial, &raw);
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&changed)).await;
    assert!(catalog.get_active_managed_library(serial).await.is_err());
    assert!(catalog.list_active_managed_libraries().await.is_err());
    // Replacing the registry with another valid library payload must not
    // make a mismatched original serial or namespace appear active.
    install(&catalog, serial, ns, &raw, Some(&baseline), Some(&baseline)).await;
    let other = "FLOOR-REGISTRY-OTHER";
    catalog
        .onboard_test_library(other, Uuid::new_v4())
        .await
        .unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let unrelated = tr
        .get(&library_registry::library_key(other), false)
        .await
        .unwrap()
        .unwrap();
    tr.set(&library_registry::library_key(serial), &unrelated);
    tr.commit().await.unwrap();
    assert!(catalog.get_active_managed_library(serial).await.is_err());
    assert!(catalog.list_active_managed_libraries().await.is_err());
}
