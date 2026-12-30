mod ip_readback;
mod paged_publication;

use ip_readback::{IpFault, IpOutcome};

use super::tests::{fixture, start_target, target_entries};
use super::*;
use crate::daemon::drive::AutomaticPaged;
use crate::ltfs::index::{DirectoryNode, Extent, FileNode, LtfsIndex};
use crate::managed_catalog::DriveAppendBoundary::{Confirmed, Mounted};

fn source_at(
    root: &std::path::Path,
    volume: Uuid,
    generation: u64,
    files: &[(&str, u64, u64)],
) -> (ImportSpool, TapeImportSource) {
    let mut index = LtfsIndex::empty(volume, "refresh-test".into(), 'b');
    index.generation = generation;
    index.self_location.start_block = generation * 20;
    let mut dir = DirectoryNode {
        name: "docs".into(),
        meta: index.root.meta.clone(),
        ..Default::default()
    };
    dir.meta.file_uid = 2;
    for (name, uid, length) in files {
        let mut f = FileNode {
            name: (*name).into(),
            length: *length,
            meta: index.root.meta.clone(),
            ..Default::default()
        };
        f.meta.file_uid = *uid;
        if *length > 0 {
            f.extents.push(Extent {
                partition: 'b',
                start_block: 100 + uid,
                byte_offset: 0,
                byte_count: *length,
                file_offset: 0,
            });
        }
        dir.files.push(f);
        index.highest_file_uid = index.highest_file_uid.max(*uid);
    }
    index.highest_file_uid = index.highest_file_uid.max(2);
    index.root.subdirs.push(dir);
    let xml = index.to_xml().unwrap();
    let expected = ExpectedIndex {
        volume_uuid: volume,
        generation,
        location: index.self_location,
        sha256: Sha256::digest(&xml).into(),
    };
    let path = root.join(format!("{}-{}.sqlite", generation, Uuid::new_v4()));
    ImportSpool::build(&xml[..], &path, expected).unwrap();
    let spool = ImportSpool::open(&path, expected).unwrap();
    let proof = TapeImportSource {
        identity: spool.identity().clone(),
        files: files.len() as u64,
        paths: spool.candidate_stats().entries,
    };
    (spool, proof)
}
async fn project(
    c: &ManagedCatalog,
    i: &TapeImport,
    owner: u64,
    s: &ImportSpool,
    p: &TapeImportSource,
) {
    c.bind_tape_import_source(i, owner, p).await.unwrap();
    for e in target_entries(i, s) {
        c.project_tape_import_entry(i, owner, &e, false)
            .await
            .unwrap();
    }
    c.begin_tape_import_projection(i, owner).await.unwrap();
    for e in target_entries(i, s) {
        c.project_tape_import_entry(i, owner, &e, true)
            .await
            .unwrap();
    }
}
async fn file(
    c: &ManagedCatalog,
    serial: &str,
    route: ActiveLibraryRoute,
    pool: Uuid,
    path: &str,
) -> Option<ResolvedPath> {
    c.resolve_active_path_for_route(
        serial,
        &pool_catalog_path(pool, path.as_bytes()).unwrap(),
        route,
    )
    .await
    .unwrap()
}
// Independent persisted wire fixture. No paged producer or visibility marker.
fn unsupported_paged_reference(
    request: &ActiveFileRequest,
    volume: Uuid,
    copy: Uuid,
    key: &[u8],
    purpose: u8,
) -> Vec<u8> {
    let mut raw = vec![if purpose == b'o' { 3 } else { 2 }, purpose];
    raw.extend_from_slice(request.namespace.as_bytes());
    raw.extend_from_slice(volume.as_bytes());
    raw.extend_from_slice(&request.request_epoch.to_be_bytes());
    raw.extend_from_slice(request.operation_id.as_bytes());
    raw.extend_from_slice(&request.request_epoch.to_be_bytes());
    raw.extend_from_slice(request.operation_id.as_bytes());
    raw.extend_from_slice(request.file_id.as_bytes());
    raw.extend_from_slice(copy.as_bytes());
    raw.extend_from_slice(request.parent.as_bytes());
    raw.extend_from_slice(&Sha256::digest(&request.name));
    raw.extend_from_slice(&0u16.to_be_bytes());
    raw.extend_from_slice(&[11; 32]);
    raw.extend_from_slice(&[22; 32]);
    raw.extend_from_slice(&request.fingerprint());
    let digest = Sha256::new()
        .chain_update(b"tape-rs/paged-target-reference/2")
        .chain_update(key)
        .chain_update(&raw)
        .finalize();
    raw.extend_from_slice(&digest);
    raw
}

#[tokio::test]
#[ignore = "隔离 FDB；公共目录读取拒绝未启用分页定位记录"]
async fn public_catalog_refuses_unsupported_paged_target_references() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, route, pool) = fixture(&c).await;
    let root = std::env::temp_dir().join(format!("paged-read-reference-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let volume = Uuid::new_v4();
    let (spool, proof) = source_at(&root, volume, 1, &[("a", 3, 3)]);
    let import = start_target(&c, &serial, route, pool.id, 100, "REFREADL8", ("/", true)).await;
    project(&c, &import, 100, &spool, &proof).await;
    c.finish_tape_import(&import, 100, &proof).await.unwrap();

    let namespace = route.route.namespace;
    let parent_path = pool_catalog_path(pool.id, b"/docs").unwrap();
    let path = pool_catalog_path(pool.id, b"/docs/paged").unwrap();
    let ResolvedPath::Directory { id: parent, .. } = c
        .resolve_active_path_for_route(&serial, &parent_path, route)
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected existing parent directory");
    };
    let spec = ActiveUploadSpec {
        pool_id: pool.id,
        path: b"/docs/paged".to_vec(),
        operation_id: Uuid::new_v4(),
        expected_version: None,
        size: 0,
        digest: ContentDigest::Sha256(Sha256::digest([]).into()),
    };
    let intent = c
        .prepare_active_upload(&serial, route, 100, "REFREADL8", &spec)
        .await
        .unwrap();
    let request = intent.request();
    assert_eq!(request.parent, parent);
    assert_eq!(intent.volume_id, volume);
    let copy = Uuid::new_v4();
    let reverse = [
        active_batch::reverse_claim_prefix_for(volume).as_slice(),
        namespace.as_bytes(),
        request.file_id.as_bytes(),
        copy.as_bytes(),
    ]
    .concat();
    let refs = [
        (
            active_batch::path_claim_key_for(namespace, parent, &request.name),
            b'l',
        ),
        (
            active_batch::file_claim_key_for(namespace, request.file_id),
            b'n',
        ),
        (reverse, b'v'),
        (
            op_key(namespace, request.request_epoch, request.operation_id),
            b'o',
        ),
    ];
    assert!(
        c.resolve_active_metadata_for_route(&serial, &path, route)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        c.active_upload_result(&request, route)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        c.list_children(namespace, parent, None, 100)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    for malformed in [false, true] {
        let tr = c.db.create_trx().unwrap();
        for (key, purpose) in &refs {
            let mut value = unsupported_paged_reference(&request, volume, copy, key, *purpose);
            if malformed {
                *value.last_mut().unwrap() ^= 1;
            }
            tr.set(key, &value);
        }
        tr.commit().await.unwrap();
        fn refused<T>(result: Result<T>, malformed: bool) {
            match result {
                Err(CatalogError::Corrupt(_)) if malformed => {}
                Err(CatalogError::Incomplete) if !malformed => {}
                Err(error) => panic!("unexpected refusal: {error}"),
                Ok(_) => panic!("unsupported locator returned a successful result"),
            }
        }
        refused(
            c.resolve_active_metadata_for_route(&serial, &path, route)
                .await,
            malformed,
        );
        refused(
            c.resolve_active_read_source_for_owner(&serial, &path, route, 100)
                .await,
            malformed,
        );
        refused(c.resolve_path(namespace, &path).await, malformed);
        refused(
            c.resolve_child(namespace, parent, &request.name).await,
            malformed,
        );
        refused(c.node(namespace, request.file_id).await, malformed);
        refused(c.file_head(namespace, request.file_id).await, malformed);
        refused(
            c.physical_copy(namespace, request.file_id, copy).await,
            malformed,
        );
        refused(
            c.node_attributes_to(namespace, request.file_id, &mut Vec::new())
                .await,
            malformed,
        );
        refused(
            c.list_children(namespace, parent, None, 100).await,
            malformed,
        );
        refused(
            c.list_active_children_for_route(&serial, &parent_path, None, 100, route)
                .await,
            malformed,
        );
        refused(c.copies_on_volume(volume, None, 100).await, malformed);
        refused(
            c.list_active_objects_for_route(
                &serial,
                route,
                crate::managed_catalog::ObjectListRequest {
                    pool: pool.id,
                    prefix: "docs/",
                    delimiter: "",
                    max_keys: 100,
                    start_after: "",
                },
            )
            .await,
            malformed,
        );
        refused(c.active_upload_result(&request, route).await, malformed);
        refused(c.active_upload_progress(&request, route).await, malformed);
        refused(
            c.active_upload_receipt(&request, route, 1 << 20).await,
            malformed,
        );
        // Neither old same-operation mutation nor a new request on the
        // occupied path may replace the unknown format.
        assert!(matches!(
            c.reserve_active_file(&intent).await,
            Err(CatalogError::Corrupt(_))
        ));
        assert!(matches!(
            c.cancel_active_file_reservation(&intent).await,
            Err(CatalogError::Corrupt(_))
        ));
        let mut another = spec.clone();
        another.operation_id = Uuid::new_v4();
        assert!(matches!(
            c.prepare_active_upload(&serial, route, 100, "REFREADL8", &another)
                .await,
            Err(CatalogError::Incomplete)
        ));
        let tr = c.db.create_trx().unwrap();
        for (key, purpose) in &refs {
            let mut value = unsupported_paged_reference(&request, volume, copy, key, *purpose);
            if malformed {
                *value.last_mut().unwrap() ^= 1;
            }
            assert_eq!(
                tr.get(key, false).await.unwrap().as_deref(),
                Some(value.as_slice())
            );
        }
        // Unrelated ordinary path stays readable despite unsupported locators.
        assert!(file(&c, &serial, route, pool.id, "/docs/a").await.is_some());
    }
    let tr = c.db.create_trx().unwrap();
    for (key, _) in &refs {
        tr.clear(key);
    }
    tr.commit().await.unwrap();
    assert!(
        c.resolve_active_metadata_for_route(&serial, &path, route)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        c.active_upload_result(&request, route)
            .await
            .unwrap()
            .is_none()
    );
    // The existing bounded cleanup must not delete unsupported operation
    // references even when the request epoch is no longer retained.
    let (terminal_key, purpose) = &refs[3];
    let original = unsupported_paged_reference(&request, volume, copy, terminal_key, *purpose);
    let legacy_key = op_key(namespace, request.request_epoch, Uuid::from_u128(1));
    let legacy = requests::terminal_value(&[33; 32], None);
    let tr = c.db.create_trx().unwrap();
    tr.set(terminal_key, &original);
    tr.set(&legacy_key, &legacy);
    tr.commit().await.unwrap();
    assert!(matches!(
        c.rotate_active_request_epoch(namespace, &serial, 100, 1)
            .await
            .unwrap(),
        WindowOutcome::Advanced(_)
    ));
    assert!(matches!(
        c.advance_active_request_floor(namespace, &serial, 100, 1, 2)
            .await
            .unwrap(),
        WindowOutcome::Advanced(_)
    ));
    for malformed in [false, true] {
        let mut value = original.clone();
        if malformed {
            *value.last_mut().unwrap() ^= 1;
        }
        let tr = c.db.create_trx().unwrap();
        tr.set(terminal_key, &value);
        tr.commit().await.unwrap();
        let refused = c
            .purge_active_expired_requests(namespace, &serial, 100, 100)
            .await;
        if malformed {
            assert!(matches!(refused, Err(CatalogError::Corrupt(_))));
        } else {
            assert!(matches!(refused, Err(CatalogError::Incomplete)));
        }
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(terminal_key, false).await.unwrap().as_deref(),
            Some(value.as_slice())
        );
        assert_eq!(
            tr.get(&legacy_key, false).await.unwrap().as_deref(),
            Some(legacy.as_slice())
        );
    }
    for version in [0, 1, 2, 9] {
        let mut value = original.clone();
        value[0] = version;
        let tr = c.db.create_trx().unwrap();
        tr.set(terminal_key, &value);
        tr.commit().await.unwrap();
        assert!(matches!(
            c.purge_active_expired_requests(namespace, &serial, 100, 100)
                .await,
            Err(CatalogError::Corrupt(_))
        ));
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(terminal_key, false).await.unwrap().as_deref(),
            Some(value.as_slice())
        );
        assert_eq!(
            tr.get(&legacy_key, false).await.unwrap().as_deref(),
            Some(legacy.as_slice())
        );
    }
    let tr = c.db.create_trx().unwrap();
    tr.clear(terminal_key);
    tr.commit().await.unwrap();
    assert!(
        c.purge_active_expired_requests(namespace, &serial, 100, 100)
            .await
            .unwrap()
            >= 1
    );
    assert!(
        c.db.create_trx()
            .unwrap()
            .get(&legacy_key, false)
            .await
            .unwrap()
            .is_none()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "需要隔离FDB；外部新索引更新/新增/删除、原请求重放和同卷归属，不触硬件"]
async fn assigned_refresh_changes_source_without_duplicate_paths_or_rebinding() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, route, pool) = fixture(&c).await;
    let root = std::env::temp_dir().join(format!("refresh-diff-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let volume = Uuid::new_v4();
    let (s, p) = source_at(&root, volume, 1, &[("a", 3, 3), ("removed", 4, 2)]);
    let i = start_target(
        &c,
        &serial,
        route,
        pool.id,
        100,
        "REFRESH1L8",
        ("/custom", true),
    )
    .await;
    project(&c, &i, 100, &s, &p).await;
    c.finish_tape_import(&i, 100, &p).await.unwrap();
    let before = file(&c, &serial, route, pool.id, "/custom/docs/a")
        .await
        .unwrap();
    let directory = file(&c, &serial, route, pool.id, "/custom/docs")
        .await
        .unwrap();
    let ResolvedPath::Directory { id, .. } = directory else {
        panic!("expected imported parent directory");
    };
    let key = head_key(route.route.namespace, id);
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&key, false).await.unwrap().is_none());
    tr.set(&key, b"unexpected file head");
    tr.commit().await.unwrap();
    assert!(matches!(
        c.resolve_active_path_for_route(
            &serial,
            &pool_catalog_path(pool.id, b"/custom/docs/a").unwrap(),
            route,
        )
        .await,
        Err(CatalogError::Corrupt("目录存在文件 head"))
    ));
    let tr = c.db.create_trx().unwrap();
    tr.clear(&key);
    tr.commit().await.unwrap();
    assert!(matches!(
        c.resolve_active_path_for_route(
            &serial,
            &pool_catalog_path(pool.id, b"/custom/docs/a/missing").unwrap(),
            route,
        )
        .await,
        Err(CatalogError::Invalid("路径中间分量不是目录"))
    ));
    let assigned = c.tape_assignment(&serial, "REFRESH1L8").await.unwrap();
    let (s2, p2) = source_at(&root, volume, 2, &[("a", 3, 7), ("新文件 +%", 5, 9)]);
    let request = ManagementRequest::parse(json!({"version":1,"library":serial,"namespace":route.route.namespace.to_string(),"epoch":1,"operation":Uuid::new_v4().to_string(),"change":{"kind":"media-import","pool":pool.id.to_string(),"barcode":"REFRESH1L8","volume":volume.to_string(),"path":"/","merge_tapes":true}})).unwrap();
    c.admit_management(&serial, route, 100, &request)
        .await
        .unwrap();
    let r = c
        .start_library_tape_import(&serial, route, 100, request.epoch(), request.operation())
        .await
        .unwrap()
        .unwrap();
    project(&c, &r, 100, &s2, &p2).await;
    assert!(matches!(
        c.resolve_active_path_for_route(
            &serial,
            &pool_catalog_path(pool.id, b"/custom/docs/a").unwrap(),
            route
        )
        .await,
        Err(CatalogError::PoolImporting)
    ));
    let done = c.finish_tape_import(&r, 100, &p2).await.unwrap();
    assert_eq!(done["result"]["refreshed"], true);
    assert_eq!(c.finish_tape_import(&r, 100, &p2).await.unwrap(), done);
    assert!(
        c.start_library_tape_import(
            &serial,
            route,
            100,
            r.request.epoch(),
            r.request.operation()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        c.tape_assignment(&serial, "REFRESH1L8").await.unwrap(),
        assigned
    );
    let after = file(&c, &serial, route, pool.id, "/custom/docs/a")
        .await
        .unwrap();
    match (before, after) {
        (
            ResolvedPath::File {
                id: a, head: old, ..
            },
            ResolvedPath::File {
                id: b,
                head: new,
                copy,
                ..
            },
        ) => {
            assert_eq!(a, b);
            assert_eq!(new.version, old.version + 1);
            assert_eq!(new.size, 7);
            assert_eq!(copy.volume_scan_id, r.scan());
            assert_eq!(copy.volume_generation, 2);
        }
        _ => panic!("files"),
    }
    assert!(
        file(&c, &serial, route, pool.id, "/custom/docs/新文件 +%")
            .await
            .is_some()
    );
    assert!(
        file(&c, &serial, route, pool.id, "/custom/docs/removed")
            .await
            .is_none()
    );
    assert!(
        file(&c, &serial, route, pool.id, "/custom/docs/a_1")
            .await
            .is_none()
    );
    assert!(
        file(&c, &serial, route, pool.id, "/IMPORT/REFRESH1L8")
            .await
            .is_none()
    );
    let observed = c
        .observed_active_volume_index(&serial, volume)
        .await
        .unwrap();
    assert_eq!(observed.generation, 2);
    std::fs::remove_dir_all(root).unwrap();
}
#[tokio::test]
#[ignore = "需要隔离FDB；刷新部分发布/退休后的取消、重开目录和owner接任回滚，不触硬件"]
async fn assigned_refresh_rollback_restores_exact_old_files_after_owner_takeover() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, route, pool) = fixture(&c).await;
    let root = std::env::temp_dir().join(format!("refresh-undo-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let volume = Uuid::new_v4();
    let (s, p) = source_at(&root, volume, 1, &[("a", 3, 3), ("removed", 4, 2)]);
    let i = start_target(&c, &serial, route, pool.id, 100, "REFRESH2L8", ("/", true)).await;
    project(&c, &i, 100, &s, &p).await;
    c.finish_tape_import(&i, 100, &p).await.unwrap();
    let old_a = file(&c, &serial, route, pool.id, "/docs/a").await.unwrap();
    let old_removed = file(&c, &serial, route, pool.id, "/docs/removed")
        .await
        .unwrap();
    let old_assignment = c.tape_assignment(&serial, "REFRESH2L8").await.unwrap();
    let (s2, p2) = source_at(&root, volume, 2, &[("a", 3, 7), ("new", 5, 9)]);
    let r = start_target(
        &c,
        &serial,
        route,
        pool.id,
        100,
        "REFRESH2L8",
        ("/IMPORT", false),
    )
    .await;
    project(&c, &r, 100, &s2, &p2).await;
    c.db.run(|tr, _| {
        let r = &r;
        async move {
            requests::retry_result(
                async {
                    let value = state(&tr, r, 100).await?;
                    refresh::sweep(&tr, r, &value).await
                }
                .await,
            )
        }
    })
    .await
    .unwrap()
    .unwrap();
    drop(c);
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    c.claim_active_owner_epoch(&serial, 101).await.unwrap();
    assert!(matches!(
        c.abort_tape_import(&r, 100, None)
            .await
            .as_ref()
            .map_err(|error| error.domain()),
        Err(CatalogError::OwnerFenced)
    ));
    let resumed = c
        .start_library_tape_import(
            &serial,
            route,
            101,
            r.request.epoch(),
            r.request.operation(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.refresh, r.refresh);
    c.abort_tape_import(&resumed, 101, None).await.unwrap();
    // The second corrupt undo must abort the first undo's writes and deletion.
    let mut undo_prefix = target::prefix(&resumed);
    undo_prefix.push(b'u');
    let tr = c.db.create_trx().unwrap();
    let undo = read_page(&tr, &undo_prefix, None, 8, false).await.unwrap();
    assert!(undo.items.len() >= 2);
    let (broken_key, original) = undo.items[1].clone();
    let mut watched = std::collections::BTreeSet::new();
    for (key, raw) in &undo.items {
        watched.insert(key.clone());
        let value: Value = serde_json::from_slice(raw).unwrap();
        for change in value["changes"].as_array().unwrap() {
            watched.insert(serde_json::from_value::<Vec<u8>>(change["key"].clone()).unwrap());
        }
    }
    watched.insert(native_device::library_gate(
        resumed.request.namespace(),
        &serial,
    ));
    tr.set(&broken_key, b"corrupt-second-undo");
    tr.commit().await.unwrap();
    let tr = c.db.create_trx().unwrap();
    let mut before = Vec::new();
    for key in &watched {
        before.push((
            key.clone(),
            tr.get(key, false).await.unwrap().map(|raw| raw.to_vec()),
        ));
    }
    drop(tr);
    assert!(c.rollback_tape_import_page(&resumed, 101).await.is_err());
    let tr = c.db.create_trx().unwrap();
    for (key, raw) in before {
        assert_eq!(
            tr.get(&key, false).await.unwrap().map(|raw| raw.to_vec()),
            raw,
            "失败回滚页不能提交部分undo"
        );
    }
    tr.set(&broken_key, &original);
    tr.commit().await.unwrap();
    while !c.rollback_tape_import_page(&resumed, 101).await.unwrap() {}
    assert_eq!(
        file(&c, &serial, route, pool.id, "/docs/a").await.unwrap(),
        old_a
    );
    assert_eq!(
        file(&c, &serial, route, pool.id, "/docs/removed")
            .await
            .unwrap(),
        old_removed
    );
    assert!(
        file(&c, &serial, route, pool.id, "/docs/new")
            .await
            .is_none()
    );
    assert_eq!(
        c.tape_assignment(&serial, "REFRESH2L8").await.unwrap(),
        old_assignment
    );
    assert_eq!(
        c.observed_active_volume_index(&serial, volume)
            .await
            .unwrap()
            .generation,
        1
    );
    std::fs::remove_dir_all(root).unwrap();
}
#[tokio::test]
#[ignore = "需要隔离FDB；刷新拒换卷、旧代数和同代异源，不触硬件"]
async fn assigned_refresh_rejects_foreign_or_older_source_and_retains_old_catalog() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, route, pool) = fixture(&c).await;
    let root = std::env::temp_dir().join(format!("refresh-reject-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let volume = Uuid::new_v4();
    let (s, p) = source_at(&root, volume, 5, &[("a", 3, 3)]);
    let i = start_target(&c, &serial, route, pool.id, 100, "REFRESH3L8", ("/", true)).await;
    project(&c, &i, 100, &s, &p).await;
    c.finish_tape_import(&i, 100, &p).await.unwrap();
    let original = file(&c, &serial, route, pool.id, "/docs/a").await;
    for (id, generation, size) in [(Uuid::new_v4(), 6, 3), (volume, 4, 3), (volume, 5, 7)] {
        let (_, bad) = source_at(&root, id, generation, &[("a", 3, size)]);
        let r = start_target(&c, &serial, route, pool.id, 100, "REFRESH3L8", ("/", true)).await;
        assert!(matches!(
            c.bind_tape_import_source(&r, 100, &bad)
                .await
                .as_ref()
                .map_err(|error| error.domain()),
            Err(CatalogError::Invalid(_))
        ));
        c.abort_tape_import(&r, 100, Some("invalid source"))
            .await
            .unwrap();
        while !c.rollback_tape_import_page(&r, 100).await.unwrap() {}
        assert_eq!(file(&c, &serial, route, pool.id, "/docs/a").await, original);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "需要隔离FDB；多页刷新和中途owner接任，流式进度不重建命名空间，不触硬件"]
async fn assigned_refresh_multiple_pages_resume_under_original_source_and_request() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, route, pool) = fixture(&c).await;
    let root = std::env::temp_dir().join(format!("refresh-pages-{}", Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let volume = Uuid::new_v4();
    let names = (0..37).map(|n| format!("file-{n:03}")).collect::<Vec<_>>();
    let files = names
        .iter()
        .enumerate()
        .map(|(n, name)| (name.as_str(), n as u64 + 3, 3))
        .collect::<Vec<_>>();
    let (s, p) = source_at(&root, volume, 1, &files);
    let i = start_target(
        &c,
        &serial,
        route,
        pool.id,
        100,
        "REFRESH4L8",
        ("/paged", true),
    )
    .await;
    project(&c, &i, 100, &s, &p).await;
    c.finish_tape_import(&i, 100, &p).await.unwrap();
    let mut newer = names
        .iter()
        .enumerate()
        .filter(|(n, _)| n % 2 == 0)
        .map(|(n, name)| (name.as_str(), n as u64 + 3, 7))
        .collect::<Vec<_>>();
    newer.push(("extra", 40, 9));
    let (s2, p2) = source_at(&root, volume, 2, &newer);
    let r = start_target(
        &c,
        &serial,
        route,
        pool.id,
        100,
        "REFRESH4L8",
        ("/IMPORT", false),
    )
    .await;
    c.bind_tape_import_source(&r, 100, &p2).await.unwrap();
    let entries = target_entries(&r, &s2);
    for e in &entries {
        c.project_tape_import_entry(&r, 100, e, false)
            .await
            .unwrap();
    }
    c.begin_tape_import_projection(&r, 100).await.unwrap();
    for e in entries.iter().take(10) {
        c.project_tape_import_entry(&r, 100, e, true).await.unwrap();
    }
    assert_eq!(c.tape_import_status(&r, 100).await.unwrap()["rows"], 10);
    drop(c);
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    c.claim_active_owner_epoch(&serial, 101).await.unwrap();
    let resumed = c
        .start_library_tape_import(
            &serial,
            route,
            101,
            r.request.epoch(),
            r.request.operation(),
        )
        .await
        .unwrap()
        .unwrap();
    c.bind_tape_import_source(&resumed, 101, &p2).await.unwrap();
    // Completed pages replay exactly; the remaining original entries continue.
    for e in &entries {
        c.project_tape_import_entry(&resumed, 101, e, true)
            .await
            .unwrap();
    }
    assert_eq!(
        c.tape_import_status(&resumed, 101).await.unwrap()["rows"],
        p2.paths
    );
    c.finish_tape_import(&resumed, 101, &p2).await.unwrap();
    for (n, name) in names.iter().enumerate() {
        let found = file(&c, &serial, route, pool.id, &format!("/paged/docs/{name}")).await;
        if n % 2 == 0 {
            assert!(matches!(found,Some(ResolvedPath::File{head,..}) if head.size==7));
        } else {
            assert!(found.is_none());
        }
    }
    assert!(
        file(&c, &serial, route, pool.id, "/paged/docs/extra")
            .await
            .is_some()
    );
    assert!(
        file(&c, &serial, route, pool.id, "/IMPORT/REFRESH4L8")
            .await
            .is_none()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB；验证已排队整对象的布局提示与原归属，不操作设备"]
fn queued_read_plans_require_current_identity_and_exact_layout() {
    run_queued_read_fixture(false);
}

#[test]
#[ignore = "isolated FDB, synthetic >64GiB media proof; actual pagination, publication and range read"]
fn large_deferred_object_publishes_only_with_complete_authenticated_pages() {
    run_queued_read_fixture(true);
}

fn run_queued_read_fixture(large: bool) {
    // Queue planning and the synthetic publication fixture use the same
    // bounded stack as the device actor which calls the planning path.
    std::thread::Builder::new()
        .name("queued-read-plans".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(
                    run_queued_read_plans_require_current_identity_and_exact_layout(large),
                ))
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_queued_read_plans_require_current_identity_and_exact_layout(large: bool) {
    use crate::ltfs::index::{XATTR_SHA256, Xattr};
    use crate::managed_catalog::drive_ownership::{
        DriveReadOwner, Phase, Record, owner_key, store,
    };
    // Check snapshot semantics independently of the device scheduler's
    // wall-clock budget. The runtime caller supplies its original 50 ms.
    let queue_budget = || {
        (
            1 << 20,
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        )
    };
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let namespace = Uuid::new_v4();
    let serial = format!("QUEUE-{namespace}");
    let drive = format!("DRV-{namespace}");
    let other_drive = format!("DRV-{namespace}-other");
    let route = c
        .init_test_whole_library_route(&serial, namespace)
        .await
        .unwrap();
    let changer = DeviceClaim {
        node: 1,
        round: 100,
    };
    c.claim_active_owner_epoch(&serial, changer.round)
        .await
        .unwrap();
    let pool = PoolRecord {
        id: Uuid::new_v4(),
        library_serial: serial.clone(),
        name: "queue".into(),
        file_limit: 200_000,
        created_at_millis: management::now(),
        policy: PoolPolicy::default(),
        revision: 1,
    };
    c.create_active_pool(&serial, route, changer.round, &pool)
        .await
        .unwrap();
    let volume = Uuid::new_v4();
    let root = std::env::temp_dir().join(format!("queue-plans-{namespace}"));
    std::fs::create_dir(&root).unwrap();
    let mut index = LtfsIndex::empty(volume, "queue-test".into(), 'b');
    index.self_location.start_block = 50;
    let length = 8_u64 << 20;
    for (name, uid, start) in [("a", 2, 100), ("b", 3, 116)] {
        let mut file = FileNode {
            name: name.into(),
            length,
            meta: index.root.meta.clone(),
            extents: vec![Extent {
                partition: 'b',
                start_block: start,
                byte_offset: 0,
                byte_count: length,
                file_offset: 0,
            }],
            xattrs: vec![Xattr {
                key: XATTR_SHA256.into(),
                value: "11".repeat(32),
                base64: false,
            }],
            ..Default::default()
        };
        file.meta.file_uid = uid;
        index.root.files.push(file);
    }
    index.highest_file_uid = 3;
    let xml = index.to_xml().unwrap();
    let expected = ExpectedIndex {
        volume_uuid: volume,
        generation: index.generation,
        location: index.self_location,
        sha256: Sha256::digest(&xml).into(),
    };
    let path = root.join("index.sqlite");
    ImportSpool::build(&xml[..], &path, expected).unwrap();
    let spool = ImportSpool::open(&path, expected).unwrap();
    let proof = TapeImportSource {
        identity: spool.identity().clone(),
        files: 2,
        paths: spool.candidate_stats().entries,
    };
    let import = start_target(
        &c,
        &serial,
        route,
        pool.id,
        changer.round,
        "QUEUE1L8",
        ("/", true),
    )
    .await;
    project(&c, &import, changer.round, &spool, &proof).await;
    c.finish_tape_import(&import, changer.round, &proof)
        .await
        .unwrap();
    let owner = DriveReadOwner {
        drive: drive.clone(),
        claim: DeviceClaim {
            node: 1,
            round: 101,
        },
        volume,
    };
    let tr = c.db.create_trx().unwrap();
    let mut devices = vec![serial.clone(), drive.clone(), other_drive.clone()];
    devices.sort();
    crate::managed_catalog::control::management::handoff::drive::publish_native_activation_at(
        &tr, namespace, &serial, &devices,
    )
    .unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    store(
        &tr,
        &owner_key(namespace, &serial, &drive),
        Record {
            claim: owner.claim,
            phase: Phase::Reading { volume },
            densities: 1,
            write_densities: 1,
            write_after_unix_ms: None,
            recall_mount: None,
            identity_wait: false,
        },
    )
    .unwrap();
    tr.commit().await.unwrap();
    let paths: Vec<_> = ["/a", "/b"]
        .iter()
        .map(|name| {
            String::from_utf8(pool_catalog_path(pool.id, name.as_bytes()).unwrap()).unwrap()
        })
        .collect();
    let mut requests = Vec::new();
    for path in &paths {
        let Some(ResolvedPath::File { id, head, .. }) = c
            .resolve_active_metadata_for_route(&serial, path.as_bytes(), route)
            .await
            .unwrap()
        else {
            panic!("imported file missing");
        };
        requests.push((path.as_str(), (id, head.version), head.size));
    }
    let drive_names = [drive.as_str(), other_drive.as_str()];
    let admit_route = || {
        c.admit_loaded_object_read(
            &serial,
            paths[0].as_bytes(),
            route,
            None,
            &drive_names,
            |_| true,
        )
    };
    let expected_metadata = c
        .resolve_active_metadata_for_route(&serial, paths[0].as_bytes(), route)
        .await
        .unwrap();
    let mut selected_policy = management::prefix(namespace, b'd');
    append_component(&mut selected_policy, drive.as_bytes());
    let mut unrelated_policy = management::prefix(namespace, b'd');
    append_component(&mut unrelated_policy, other_drive.as_bytes());
    let (metadata, loaded) = c
        .admit_loaded_object_read(
            &serial,
            paths[0].as_bytes(),
            route,
            None,
            &["invalid drive"],
            |_| false,
        )
        .await
        .unwrap();
    assert_eq!(metadata, expected_metadata);
    assert!(loaded.unwrap().is_none());
    let tr = c.db.create_trx().unwrap();
    tr.set(
        &unrelated_policy,
        br#"{"enabled":false,"revision":1,"role":"m"}"#,
    );
    tr.commit().await.unwrap();
    let (metadata, loaded) = admit_route().await.unwrap();
    assert_eq!(metadata, expected_metadata);
    assert_eq!(loaded.unwrap().as_ref(), Some(&owner));
    let tr = c.db.create_trx().unwrap();
    tr.set(
        &selected_policy,
        br#"{"enabled":true,"revision":1,"role":"m"}"#,
    );
    tr.commit().await.unwrap();
    let (metadata, loaded) = admit_route().await.unwrap();
    assert_eq!(metadata, expected_metadata);
    assert!(matches!(loaded, Err(CatalogError::OwnerFenced)));
    let tr = c.db.create_trx().unwrap();
    tr.clear(&selected_policy);
    let other_key = owner_key(namespace, &serial, &other_drive);
    store(
        &tr,
        &other_key,
        Record {
            claim: DeviceClaim {
                node: 2,
                round: 102,
            },
            phase: Phase::Reading { volume },
            densities: 1,
            write_densities: 1,
            write_after_unix_ms: None,
            recall_mount: None,
            identity_wait: false,
        },
    )
    .unwrap();
    tr.commit().await.unwrap();
    assert!(matches!(
        admit_route().await.unwrap().1,
        Err(CatalogError::Corrupt("目标卷出现多台驱动器绑定"))
    ));
    let tr = c.db.create_trx().unwrap();
    tr.clear(&unrelated_policy);
    tr.clear(&other_key);
    tr.commit().await.unwrap();
    c.require_drive_read_owner(&serial, route, &owner)
        .await
        .unwrap();
    // Native imported objects are deliberately ineligible. Build an exact
    // synthetic legacy managed copy binding on the same immutable body.
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &requests, queue_budget())
            .await
            .is_none()
    );
    for (i, &(path, _, _)) in requests.iter().enumerate() {
        let Some(ResolvedPath::File { id, head, copy, .. }) = c
            .resolve_active_metadata_for_route(&serial, path.as_bytes(), route)
            .await
            .unwrap()
        else {
            panic!("fixture source missing");
        };
        assert!(copy.media.is_some());
        let receipt = CommitReceipt {
            namespace,
            parent: import_materialize::import_inode(namespace, pool.id, "/"),
            name: if i == 0 { b"a".to_vec() } else { b"b".to_vec() },
            file_id: id,
            expected_version: (head.version > 1).then_some(head.version - 1),
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            copy_id: head.copy_id,
            library_serial: serial.clone(),
            pool_id: Some(pool.id),
            owner_epoch: owner.claim.round,
            volume_id: copy.volume_id,
            volume_generation: copy.volume_generation,
            volume_scan_id: copy.volume_scan_id,
            ltfs_file_uid: copy.ltfs_file_uid,
            size: copy.size,
            content_digest: copy.content_digest,
            metadata_digest: None,
        };
        c.fixture_install_queued_layout(
            receipt,
            ActiveIndexIdentity {
                volume_uuid: expected.volume_uuid,
                generation: expected.generation,
                incremental: false,
                location: expected.location,
                sha256: expected.sha256,
            },
            if i == 0 { "/a".into() } else { "/b".into() },
            Extent {
                partition: 'b',
                start_block: 100 + 16 * i as u64,
                file_offset: 0,
                byte_offset: 0,
                byte_count: length,
            },
        )
        .await
        .unwrap();
    }
    let plans = c
        .queued_read_plans(&serial, route, &owner, pool.id, &requests, queue_budget())
        .await
        .unwrap();
    assert_eq!(plans.len(), 2);
    assert_eq!(plans[0].extents().next().unwrap().unwrap().start_block, 100);
    assert_eq!(plans[1].extents().next().unwrap().unwrap().start_block, 116);
    let source = c
        .resolve_active_read_source_for_drive(&serial, paths[1].as_bytes(), route, &owner)
        .await
        .unwrap()
        .unwrap();
    let marker = source.layout_binding().unwrap().fixture_required_copy_key();
    let tr = c.db.create_trx().unwrap();
    let original = tr.get(&marker, false).await.unwrap().unwrap();
    tr.set(&marker, b"invalid layout requirement");
    tr.commit().await.unwrap();
    assert!(matches!(
        c.resolve_active_read_source_for_drive(&serial, paths[1].as_bytes(), route, &owner)
            .await,
        Err(CatalogError::Corrupt("必需正文布局标记与全局绑定不同"))
    ));
    let tr = c.db.create_trx().unwrap();
    tr.clear(&marker);
    tr.commit().await.unwrap();
    let legacy = c
        .resolve_active_read_source_for_drive(&serial, paths[1].as_bytes(), route, &owner)
        .await
        .unwrap()
        .unwrap();
    assert!(legacy.needs_marker_upgrade());
    assert!(legacy.has_existing_snapshot());
    assert_eq!(legacy.layout_binding(), source.layout_binding());
    let tr = c.db.create_trx().unwrap();
    tr.set(&marker, &original);
    tr.commit().await.unwrap();

    let mut no_match = vec![plans.into_iter().next().unwrap()];
    assert!(
        source
            .take_queued_body_plan(&c, &mut no_match)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(no_match.len(), 1);

    let mut cached = c
        .queued_read_plans(&serial, route, &owner, pool.id, &requests, queue_budget())
        .await
        .unwrap();
    for key in source.layout_binding().unwrap().fixture_plan_proof_keys() {
        let tr = c.db.create_trx().unwrap();
        let original = tr.get(&key, false).await.unwrap().unwrap();
        tr.clear(&key);
        tr.commit().await.unwrap();
        assert!(source.take_queued_body_plan(&c, &mut cached).await.is_err());
        assert_eq!(cached.len(), 2);
        let tr = c.db.create_trx().unwrap();
        tr.set(&key, &original);
        tr.commit().await.unwrap();
    }
    let reused = source
        .take_queued_body_plan(&c, &mut cached)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reused.extents().next().unwrap().unwrap().start_block, 116);
    assert_eq!(cached.len(), 1);
    let mut wide = requests.repeat(crate::managed_catalog::QUEUED_READ_WINDOW / requests.len());
    assert_eq!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &wide, queue_budget())
            .await
            .unwrap()
            .len(),
        crate::managed_catalog::QUEUED_READ_WINDOW
    );
    let invalid_ninth = crate::managed_catalog::DEFAULT_QUEUED_READ_WINDOW;
    wide[invalid_ninth].1.1 += 1;
    assert_eq!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &wide, queue_budget())
            .await
            .unwrap()
            .len(),
        invalid_ninth
    );
    wide.push(requests[0]);
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &wide, queue_budget())
            .await
            .is_none()
    );
    let mut stale = owner.clone();
    stale.claim.round += 1;
    let (closing_source, closing_head) = c
        .closing_loaded_read_snapshot(&serial, paths[0].as_bytes(), "QUEUE1L8", route, &owner)
        .await
        .unwrap();
    let closing_source = closing_source.unwrap();
    let closing_head = closing_head.unwrap();
    assert_eq!(closing_source.metadata().id, requests[0].1.0);
    assert_eq!(closing_head.index, closing_source.source);
    let reconcile = reconcile_volume_key(volume);
    let tr = c.db.create_trx().unwrap();
    tr.set(&reconcile, &[]);
    tr.commit().await.unwrap();
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &requests, queue_budget())
            .await
            .is_none()
    );
    let tr = c.db.create_trx().unwrap();
    tr.clear(&reconcile);
    tr.commit().await.unwrap();
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &requests, queue_budget())
            .await
            .is_some()
    );
    let missing_path = pool_catalog_path(pool.id, b"/not-published").unwrap();
    let (missing_source, same_head) = c
        .closing_loaded_read_snapshot(&serial, &missing_path, "QUEUE1L8", route, &owner)
        .await
        .unwrap();
    assert!(missing_source.is_none());
    assert_eq!(same_head, Some(closing_head));
    assert!(matches!(
        c.closing_loaded_read_snapshot(&serial, paths[0].as_bytes(), "QUEUE1L8", route, &stale)
            .await,
        Err(CatalogError::OwnerFenced)
    ));
    assert!(
        c.queued_read_plans(&serial, route, &stale, pool.id, &requests, queue_budget())
            .await
            .is_none()
    );
    let mut wrong = requests.clone();
    wrong[0].1.1 += 1;
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &wrong, queue_budget())
            .await
            .is_none()
    );
    wrong = requests.clone();
    wrong[0].2 -= 1;
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &wrong, queue_budget())
            .await
            .is_none()
    );
    assert!(
        c.queued_read_plans(
            &serial,
            route,
            &owner,
            Uuid::new_v4(),
            &requests,
            queue_budget()
        )
        .await
        .is_none()
    );
    active_volume::fixture_check_observed_history_reuse(&c, &serial, volume).await;

    // Reuse the verified loaded route to exercise the experimental original
    // durable-body registration with actual reservation and writer claims.
    let epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
    let current = c
        .observed_active_volume_index(&serial, volume)
        .await
        .unwrap();
    c.record_drive_write_space(
        &serial,
        route,
        epoch,
        current,
        if large { 128 << 30 } else { 8 << 30 },
        Mounted(current.location.start_block + 2),
    )
    .await
    .unwrap();
    let spec = ActiveUploadSpec {
        pool_id: pool.id,
        path: b"/deferred-body".to_vec(),
        operation_id: Uuid::new_v4(),
        expected_version: None,
        size: if large {
            (64u64 << 30) + 524_288
        } else {
            crate::tape::commands::BATCH_RECORD_BYTES as u64
        },
        digest: ContentDigest::Sha256(if large {
            [0xa5; 32]
        } else {
            sha2::Sha256::digest(vec![0x42; crate::tape::commands::BATCH_RECORD_BYTES]).into()
        }),
    };
    let intent = c
        .prepare_active_upload(&serial, route, epoch, "QUEUE1L8", &spec)
        .await
        .unwrap();
    let start = crate::ltfs::volume::BodyBatchStart {
        index: crate::ltfs::volume::CommittedIndexConstruct {
            volume_uuid: current.volume_uuid,
            generation: current.generation,
            location: current.location,
            sha256: current.sha256,
            incremental: current.incremental,
        },
        partition: current.location.partition,
        block_size: crate::tape::commands::BATCH_RECORD_BYTES as u32,
        block: current.location.start_block + 2,
        reservation: owner.claim.reservation(),
    };
    let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
    assert_eq!(
        c.reserve_active_body_file(&intent, &admission)
            .await
            .unwrap(),
        PublishOutcome::Registered
    );
    assert!(
        c.fixture_register_durable_body_debt(&admission)
            .await
            .unwrap()
    );
    assert!(
        !c.fixture_register_durable_body_debt(&admission)
            .await
            .unwrap()
    );
    c.fixture_check_durable_body_debt_conflicts(&intent)
        .await
        .unwrap();
    if large {
        let path = pool_catalog_path(pool.id, &spec.path).unwrap();
        // Missing or changed final page prevents *any* object visibility.
        c.fixture_toggle_deferred_digest_page(&intent)
            .await
            .unwrap();
        assert!(c.fixture_publish_deferred_body(&intent).await.is_err());
        c.fixture_toggle_deferred_digest_page(&intent)
            .await
            .unwrap();
        c.fixture_remove_deferred_digest_page(&intent)
            .await
            .unwrap();
        assert!(c.fixture_publish_deferred_body(&intent).await.is_err());
        assert!(
            c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                .await
                .unwrap()
                .is_none()
        );
        // Restore the fixture's known synthetic page. No production recovery
        // is allowed to reconstruct missing evidence.
        assert!(
            !c.fixture_register_durable_body_debt(&admission)
                .await
                .unwrap()
        );
        assert_eq!(
            c.fixture_publish_deferred_body(&intent).await.unwrap(),
            PublishOutcome::Applied(1)
        );
        let source = c
            .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.metadata().head.size, spec.size);
        let binding = source.layout_binding().unwrap();
        let checksums = c
            .read_range_checksums(binding, (64u64 << 30) - 1, (64u64 << 30) + 1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(checksums.digests, [[31; 32], [32; 32]]);
        assert_eq!(checksums.first_offset, (64u64 << 30) - RANGE_CHUNK_BYTES);
        assert_eq!(
            c.fixture_publish_deferred_body(&intent).await.unwrap(),
            PublishOutcome::AlreadyApplied(1)
        );
        // Published large-object pages must still authenticate before
        // either sealing a checkpoint or touching the device during recovery.
        // A simulated empty drive makes any erroneous device access visible.
        let library = crate::scsi::onboarding_test_fixture::SimLibrary::new(1, 2, 1);
        let device = library.drive(0);
        let reservation = owner.claim.reservation();
        let assert_bad_checkpoint = || async {
            assert!(matches!(
                c.checkpoint_published_deferred_body(&intent, route, epoch, reservation, &device)
                    .await,
                Err(crate::error::TapeError::Catalog(ref reason))
                    if reason.contains("大对象原范围摘要页缺失、冲突或顺序无效")
            ));
            assert!(device.command_log().is_empty());
            assert!(matches!(
                c.fixture_seal_deferred_full_checkpoint(&intent, route, epoch, reservation)
                    .await,
                Err(CatalogError::Corrupt(
                    "大对象原范围摘要页缺失、冲突或顺序无效"
                ))
            ));
        };
        c.fixture_toggle_deferred_digest_page(&intent)
            .await
            .unwrap();
        assert_bad_checkpoint().await;
        c.fixture_toggle_deferred_digest_page(&intent)
            .await
            .unwrap();
        use crate::managed_catalog::body_layouts::paged_digests;
        let page_key =
            paged_digests::fixture_page_key(binding, paged_digests::page_count(spec.size) - 1)
                .unwrap();
        let tr = c.db.create_trx().unwrap();
        let saved_page = tr.get(&page_key, false).await.unwrap().unwrap();
        tr.clear(&page_key);
        tr.commit().await.unwrap();
        assert!(
            c.read_range_checksums(binding, spec.size - 1, spec.size)
                .await
                .is_err()
        );
        assert_bad_checkpoint().await;
        // Only the fixture restores these exact saved bytes.
        let tr = c.db.create_trx().unwrap();
        tr.set(&page_key, &saved_page);
        tr.commit().await.unwrap();
        c.fixture_seal_deferred_full_checkpoint(&intent, route, epoch, reservation)
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    // Take away the original volume-to-reservation reverse index, then
    // restore it before the independent missing-Q test.
    let mut reverse = crate::managed_catalog::reservation::volume_prefix(
        intent.volume_id,
        intent.volume_generation,
    );
    reverse.extend_from_slice(&intent.request_epoch.to_be_bytes());
    reverse.extend_from_slice(intent.operation_id.as_bytes());
    let tr = c.db.create_trx().unwrap();
    tr.clear(&reverse);
    tr.commit().await.unwrap();
    assert!(
        c.fixture_register_durable_body_debt(&admission)
            .await
            .is_err()
    );
    let tr = c.db.create_trx().unwrap();
    tr.set(&reverse, intent.namespace.as_bytes());
    tr.commit().await.unwrap();
    // Retain the physical range and claims, but remove the original Q row.
    // Even byte-identical evidence cannot be accepted with missing authority.
    let tr = c.db.create_trx().unwrap();
    let mut key = requests::epoch_prefix(b'0', intent.namespace, intent.request_epoch);
    key.extend_from_slice(intent.operation_id.as_bytes());
    let saved = tr.get(&key, false).await.unwrap().unwrap();
    tr.clear(&key);
    tr.commit().await.unwrap();
    assert!(
        c.fixture_register_durable_body_debt(&admission)
            .await
            .is_err()
    );
    let tr = c.db.create_trx().unwrap();
    tr.set(&key, &saved);
    tr.commit().await.unwrap();

    // Synthetic member proof only. Exercise the same FDB logical publication
    // transaction and ordinary read planning, without claiming device I/O.
    let path = pool_catalog_path(pool.id, &spec.path).unwrap();
    c.fixture_toggle_deferred_digest_page(&intent)
        .await
        .unwrap();
    assert!(c.fixture_publish_deferred_body(&intent).await.is_err());
    c.fixture_toggle_deferred_digest_page(&intent)
        .await
        .unwrap();
    assert!(
        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        c.fixture_publish_deferred_body(&intent).await.unwrap(),
        PublishOutcome::Applied(1)
    );
    assert_eq!(
        c.fixture_publish_deferred_body(&intent).await.unwrap(),
        PublishOutcome::AlreadyApplied(1)
    );
    c.fixture_toggle_deferred_digest_page(&intent)
        .await
        .unwrap();
    assert!(c.fixture_publish_deferred_body(&intent).await.is_err());
    c.fixture_toggle_deferred_digest_page(&intent)
        .await
        .unwrap();
    c.fixture_seal_deferred_full_checkpoint(&intent, route, epoch, owner.claim.reservation())
        .await
        .unwrap();
    let source = c
        .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.copy().volume_generation, 0);
    assert!(matches!(
        source.copy().origin,
        CopyOrigin::DeferredBody { .. }
    ));
    assert_eq!(source.source, current);
    let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
    assert_eq!(layout.extents()[0].start_block, start.block);
    let binding = source.layout_binding().unwrap();
    c.require_current_read_copy(&serial, route, &owner, binding)
        .await
        .unwrap();
    let checksums = c
        .read_range_checksums(binding, 0, spec.size)
        .await
        .unwrap()
        .unwrap();
    let ContentDigest::Sha256(expected) = spec.digest else {
        unreachable!()
    };
    assert_eq!(checksums.digests, vec![expected]);
    c.fixture_toggle_deferred_debt_base(&intent).await.unwrap();
    assert!(
        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .is_err()
    );
    assert!(c.read_range_checksums(binding, 0, spec.size).await.is_err());
    c.fixture_toggle_deferred_debt_base(&intent).await.unwrap();
    assert_eq!(
        c.observed_active_volume_index(&serial, volume)
            .await
            .unwrap(),
        current
    );
    assert!(
        source
            .clone()
            .plan_read(std::path::Path::new("/nonexistent-deferred-index"))
            .is_err()
    );
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&key, false).await.unwrap().is_some());
    drop(tr);
    let settled = c
        .fixture_settle_deferred_checkpoint(&intent, route, epoch, owner.claim.reservation())
        .await
        .unwrap();
    assert_eq!(
        c.observed_active_volume_index(&serial, volume)
            .await
            .unwrap(),
        settled
    );
    assert_eq!(settled.generation, current.generation + 1);
    let deferred = c
        .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
        .await
        .unwrap()
        .unwrap();
    let deferred_metadata = deferred.metadata();
    let deferred_request = (
        std::str::from_utf8(&path).unwrap(),
        (deferred_metadata.id, deferred_metadata.head.version),
        deferred_metadata.head.size,
    );
    let mixed = [requests[1], deferred_request];
    assert_eq!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &mixed, queue_budget())
            .await
            .unwrap()
            .len(),
        2
    );
    let (retained_source, new_head) = c
        .closing_loaded_read_snapshot(&serial, paths[0].as_bytes(), "QUEUE1L8", route, &owner)
        .await
        .unwrap();
    assert_eq!(retained_source.unwrap().source, closing_source.source);
    assert_eq!(new_head.unwrap().index, settled);
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&key, false).await.unwrap().is_none());
    assert!(
        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .unwrap()
            .is_some()
    );
    c.require_current_read_copy(&serial, route, &owner, binding)
        .await
        .unwrap();
    c.fixture_remove_deferred_digest_page(&intent)
        .await
        .unwrap();
    assert!(c.read_range_checksums(binding, 0, spec.size).await.is_err());
    assert!(
        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .unwrap()
            .is_some()
    );
    c.fixture_remove_deferred_body_proof(&intent).await.unwrap();
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &mixed, queue_budget())
            .await
            .is_none()
    );
    assert!(
        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .is_err()
    );
    assert!(
        c.require_current_read_copy(&serial, route, &owner, binding)
            .await
            .is_err()
    );
    assert!(c.read_range_checksums(binding, 0, spec.size).await.is_err());
    c.quarantine_read_copy(route, &owner, &closing_source)
        .await
        .unwrap();
    assert!(
        c.queued_read_plans(&serial, route, &owner, pool.id, &requests, queue_budget())
            .await
            .is_none()
    );
    assert!(
        c.queued_read_plans(
            &serial,
            route,
            &owner,
            pool.id,
            &requests[1..],
            queue_budget()
        )
        .await
        .is_some()
    );
    // Reuse the published test objects under an actual logical-library
    // definition, then move only the synthetic loaded owner between drives.
    use crate::logical_library::{CreateLogicalLibrary, LogicalLibraryResources};
    use crate::managed_catalog::control::logical_libraries::{
        pool_binding_key, pool_membership_key, seed_logical_definition_fixture,
    };
    c.enable_logical_business_fixture(&serial).await.unwrap();
    let logical = Uuid::new_v4();
    let tr = c.db.create_trx().unwrap();
    seed_logical_definition_fixture(
        &tr,
        namespace,
        &serial,
        CreateLogicalLibrary {
            version: 1,
            id: logical,
            name: "s3-route-snapshot".into(),
            resources: LogicalLibraryResources {
                drives: vec![drive.clone()],
                storage_slots: vec![1001],
                ie_slots: vec![],
            },
        },
    );
    tr.set(
        &pool_binding_key(namespace, &serial, pool.id),
        logical.as_bytes(),
    );
    tr.set(
        &pool_membership_key(namespace, &serial, logical, pool.id),
        &[],
    );
    tr.commit().await.unwrap();
    assert!(admit_route().await.is_err());
    let scoped = || {
        c.admit_loaded_object_read(
            &serial,
            paths[0].as_bytes(),
            route,
            Some(logical),
            &drive_names,
            |_| true,
        )
    };
    let (metadata, loaded) = scoped().await.unwrap();
    assert!(metadata.is_some());
    assert_eq!(loaded.unwrap().as_ref(), Some(&owner));
    let tr = c.db.create_trx().unwrap();
    tr.clear(&owner_key(namespace, &serial, &drive));
    store(
        &tr,
        &other_key,
        Record {
            claim: DeviceClaim {
                node: 2,
                round: 103,
            },
            phase: Phase::Reading { volume },
            densities: 1,
            write_densities: 1,
            write_after_unix_ms: None,
            recall_mount: None,
            identity_wait: false,
        },
    )
    .unwrap();
    tr.commit().await.unwrap();
    let (same_metadata, loaded) = scoped().await.unwrap();
    assert_eq!(same_metadata, metadata);
    assert!(matches!(loaded, Err(CatalogError::OwnerFenced)));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；真实 FDB 与模拟介质执行完整实验延迟索引链路"]
fn deferred_body_execution_publishes_before_full_and_settles_original() {
    run_body_fixture(BodyCase::Deferred);
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn cold_range_resume_proves_prefix_and_publishes_original_suffix() {
    run_body_fixture(BodyCase::ColdRangeResume(ColdRangeCase::Suffix));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn cold_range_resume_retains_unaligned_partial_part() {
    run_body_fixture(BodyCase::ColdRangeResume(ColdRangeCase::Partial));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn cold_range_resume_barrier_unknown_keeps_original_unissued() {
    run_body_fixture(BodyCase::ColdRangeResume(ColdRangeCase::Barrier));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn cold_range_complete_tail_registers_without_rewrite() {
    run_body_fixture(BodyCase::ColdRangeResume(ColdRangeCase::Complete));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn capacity_swap_forces_published_body_and_ip_before_unload_receipt() {
    run_body_fixture(BodyCase::CapacitySwap(None, false));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn capacity_swap_retains_original_when_forced_index_write_fails() {
    run_body_fixture(BodyCase::CapacitySwap(
        Some(crate::scsi::cdb::opcode::WRITE_6),
        false,
    ));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn deferred_file_limit_rotates_writer_before_checkpoint() {
    run_body_fixture(BodyCase::CapacitySwap(None, true));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn capacity_swap_retains_original_when_forced_mam_write_fails() {
    run_body_fixture(BodyCase::CapacitySwap(
        Some(crate::scsi::cdb::opcode::WRITE_ATTRIBUTE),
        false,
    ));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn capacity_swap_retains_original_when_unload_result_is_unknown() {
    run_body_fixture(BodyCase::CapacitySwap(
        Some(crate::scsi::cdb::opcode::LOAD_UNLOAD),
        false,
    ));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn capacity_exhausted_writer_is_removed_from_new_upload_selection() {
    run_body_fixture(BodyCase::CapacitySelection);
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_nonstandard_label_short_records() {
    run_body_fixture(BodyCase::WorkerLabel((700 << 10) + 1, 256 << 10));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_nonstandard_label_empty() {
    run_body_fixture(BodyCase::WorkerLabel(0, 1024 << 10));
}

#[test]
#[ignore = "isolated FDB and simulated tape; normal fdb build, no experiment selection"]
fn ordinary_http_and_s3_aligned_singletons_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(256 << 20));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_short_singletons_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(150 << 10));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_512kib_minus_one_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton((512 << 10) - 1));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_512kib_plus_one_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton((512 << 10) + 1));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_8mib_minus_one_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton((8 << 20) - 1));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_8mib_plus_one_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton((8 << 20) + 1));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_512kib_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(512 << 10));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_1mib_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(1 << 20));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_8mib_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(8 << 20));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_16mib_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(16 << 20));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_32mib_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(32 << 20));
}

#[cfg(feature = "hardware-fault-tests")]
#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_tiny_frames_have_one_application_copy() {
    run_body_fixture(BodyCase::WorkerCopy(32 << 20, 19));
}

#[cfg(feature = "hardware-fault-tests")]
#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_tiny_frames_with_short_tail_have_one_application_copy() {
    run_body_fixture(BodyCase::WorkerCopy((8 << 20) + 1, 19));
}

#[cfg(feature = "hardware-fault-tests")]
#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_tiny_frames_short_file_have_one_application_copy() {
    run_body_fixture(BodyCase::WorkerCopy(150 << 10, 19));
}

#[cfg(feature = "hardware-fault-tests")]
#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_tiny_frames_variable_records_have_one_application_copy() {
    run_body_fixture(BodyCase::WorkerCopy((1 << 20) + 3073, 19));
}

#[cfg(feature = "hardware-fault-tests")]
#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_regular_frames_have_one_application_copy() {
    run_body_fixture(BodyCase::WorkerCopy(32 << 20, 65539));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_2gib_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(2 << 30));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_http_and_s3_empty_singletons_publish_deferred_original_versions() {
    run_body_fixture(BodyCase::WorkerSingleton(0));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn zero_body_publishes_debt_without_write_or_filemark_and_cold_recovers() {
    run_body_fixture(BodyCase::ExactShortProof(0, None));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn short_record_publishes_exact_body_without_padding_and_cold_recovers() {
    run_body_fixture(BodyCase::ExactShortProof((512 << 10) + 1, None));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn short_write_unknown_retains_original_attempt_without_publication() {
    run_body_fixture(BodyCase::ExactShortProof(
        150 << 10,
        Some(crate::scsi::cdb::opcode::WRITE_6),
    ));
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn short_body_barrier_unknown_retains_original_attempt_without_publication() {
    run_body_fixture(BodyCase::ExactShortProof(
        150 << 10,
        Some(crate::scsi::cdb::opcode::WRITE_FILEMARKS_6),
    ));
}

#[test]
#[ignore = "isolated FDB and simulated tape; ordinary aligned overwrite and implicit parent publication"]
fn ordinary_http_and_s3_conditions_and_implicit_parents_publish_deferred() {
    run_body_fixture(BodyCase::WorkerConditions);
}

#[test]
#[ignore = "isolated FDB and simulated tape"]
fn ordinary_s3_rename_retains_deferred_body_and_original_native_receipt() {
    run_body_fixture(BodyCase::WorkerRename);
}

#[test]
#[ignore = "isolated FDB and simulated tape; native unlink and S3 delete/recreate"]
fn ordinary_http_and_s3_delete_recreate_preserve_original_receipts() {
    run_body_fixture(BodyCase::WorkerDeleteRecreate);
}

#[test]
#[ignore = "isolated FDB; ordinary worker, native out-of-order Range and simulated tape"]
fn ordinary_native_range_streams_continuous_prefix_and_publishes_complete_object() {
    run_body_fixture(BodyCase::WorkerRange);
}

#[test]
#[ignore = "isolated FDB; declared >64GiB singleton, real simulated segment-prefix takeover"]
fn large_deferred_interruption_recovers_bounded_prefix_without_rewriting() {
    run_body_fixture(BodyCase::LargeInterrupted);
}

#[test]
#[ignore = "isolated FDB; original large digest page conflict and commit-unknown replay"]
fn large_deferred_digest_staging_retries_same_immutable_page() {
    run_body_fixture(BodyCase::DigestRetry);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟原组半写后换执行者"]
fn interrupted_group_rechecks_real_prefix_and_keeps_every_member_pending() {
    run_body_fixture(BodyCase::Interrupted(Interruption::Partial));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟整块和下一块首条记录落带后接管"]
fn interrupted_group_checks_original_chunk_and_record_prefix_after_takeover() {
    run_body_fixture(BodyCase::Interrupted(Interruption::SegmentProof(5)));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟卷尾落在首个 2 MiB 块内"]
fn interrupted_group_checks_first_chunk_after_record_1() {
    run_body_fixture(BodyCase::Interrupted(Interruption::SegmentProof(1)));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟卷尾落在首个 2 MiB 块内"]
fn interrupted_group_checks_first_chunk_after_record_2() {
    run_body_fixture(BodyCase::Interrupted(Interruption::SegmentProof(2)));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟卷尾落在首个 2 MiB 块内"]
fn interrupted_group_checks_first_chunk_after_record_3() {
    run_body_fixture(BodyCase::Interrupted(Interruption::SegmentProof(3)));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟跨 64 MiB 的卷尾"]
fn interrupted_group_checks_prefix_across_segment_pages() {
    run_body_fixture(BodyCase::Interrupted(Interruption::SegmentProof(129)));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟登记前临时摘要丢失"]
fn interrupted_group_requires_original_segments_before_barrier() {
    run_body_fixture(BodyCase::MissingPage);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟临时摘要写入冲突"]
fn interrupted_group_fails_on_conflicting_segment_write() {
    run_body_fixture(BodyCase::ChangedPage);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟首条 WRITE 前接管"]
fn interrupted_group_empty_eod_does_not_authorize_cancellation() {
    run_body_fixture(BodyCase::Interrupted(Interruption::BeforeWrite));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟完整正文未发屏障"]
fn interrupted_group_before_barrier_freezes_full_tail() {
    run_body_fixture(BodyCase::Interrupted(Interruption::BeforeBarrier));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟原屏障超时"]
fn interrupted_group_unknown_barrier_never_reissues_it() {
    run_body_fixture(BodyCase::Interrupted(Interruption::UnknownBarrier));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟屏障后末块核验失败"]
fn interrupted_group_unknown_end_never_infers_durability() {
    run_body_fixture(BodyCase::Interrupted(Interruption::UnknownEnd));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟介质执行普通流式 PUT 与延迟索引"]
fn ordinary_stream_publishes_unaligned_body_before_index_checkpoint() {
    run_body_fixture(BodyCase::Direct);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟八路乱序直写与延迟索引"]
fn concurrent_ranges_publish_once_and_read_complete_version() {
    run_body_fixture(BodyCase::Range);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟区间断流时原物理尝试保持待核验"]
fn concurrent_range_disconnect_after_write_keeps_original_attempt_pending() {
    run_body_fixture(BodyCase::RangeAbort);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟分段持久化后重新挂载并继续写入"]
fn segments_remount_and_resume_without_rewriting_confirmed_prefix() {
    run_body_fixture(BodyCase::Segments);
}
#[test]
#[ignore = "isolated FDB + simulated tape"]
fn adaptive_rolling_direct_shares_original_group_barrier() {
    run_body_fixture(BodyCase::Adaptive);
}

#[test]
#[ignore = "isolated FDB + simulated tape"]
fn mixed_ordinary_and_out_of_order_range_share_group_and_read_back() {
    run_body_fixture(BodyCase::Mixed);
}

#[test]
#[ignore = "isolated FDB and simulated tape; stationary empty and short group members"]
fn stationary_zero_and_short_members_share_group_and_read_back() {
    run_body_fixture(BodyCase::StationaryGroup);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟 DP Full 保留旧 IP 并安全收尾"]
fn dp_full_checkpoint_retains_original_ip_until_forced_release() {
    run_body_fixture(BodyCase::DpOnlyFull);
}

#[test]
#[ignore = "隔离 FDB，交还库存未封存前不能把 IP 欠账报告为已清"]
fn ip_settlement_waits_for_release_inventory() {
    run_body_fixture(BodyCase::ReleaseScope);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟连续组增量链上限与真实 DP Full"]
fn dp_only_checkpoint_chain_limit_keeps_old_ip_and_full_timestamp() {
    run_body_fixture(BodyCase::DpOnlyChain);
}
#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟空闲 DP Full、前台优先和 VCI 恢复"]
fn idle_dp_full_preserves_old_ip_and_recovers_original_plan() {
    run_body_fixture(BodyCase::IdleDpFull);
}
#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟分页成员清单损坏与原子发布"]
fn paged_group_manifest_rejects_missing_repeated_and_reordered_pages() {
    run_body_fixture(BodyCase::PagedManifest);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟第 17 个成员和分页清单原子发布"]
fn authoritative_paged_group_expands_to_seventeen_members() {
    run_body_fixture(BodyCase::ExpandedPagedManifest);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，接管只暂存了部分成员页的原组"]
fn unsealed_authoritative_pages_allow_only_read_only_recovery() {
    run_body_fixture(BodyCase::StagedPagedTakeover);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，原屏障成功后分页登记回复丢失并接管"]
fn paged_body_registration_resumes_after_lost_member_reply() {
    run_body_fixture(BodyCase::PagedRegistrationTakeover);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，原正文屏障观察事务回复丢失"]
fn paged_body_registration_resumes_after_lost_barrier_observation_reply() {
    run_body_fixture(BodyCase::PagedBarrierReply);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，原正文屏障结果不明时禁止分页登记"]
fn paged_body_registration_never_reissues_unknown_original_barrier() {
    run_body_fixture(BodyCase::PagedUnknownBarrier);
}

#[test]
#[ignore = "隔离 FDB；完整 v9 原正文未知屏障恢复"]
fn paged_normal_registration_recovers_complete_original_before_visibility() {
    run_body_fixture(BodyCase::PagedRegistrationNormal(true));
}

#[test]
#[ignore = "隔离 FDB；v9 已观察原屏障分页登记恢复不重复发令"]
fn paged_normal_registration_resumes_known_barrier_without_cdb() {
    run_body_fixture(BodyCase::PagedRegistrationNormal(false));
}

#[test]
#[ignore = "隔离 FDB；分页登记暂存期间设备代次改变禁止正文屏障"]
fn paged_normal_registration_rejects_live_stage_session_change() {
    run_body_fixture(BodyCase::PagedRegistrationLiveStageChange);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；实验目录分页和单次可见切换"]
fn paged_directory_overlay_is_invisible_until_original_marker() {
    run_body_fixture(BodyCase::PagedDirectoryVisibility);
}

#[test]
#[ignore = "隔离 FDB；公开路径按分页定位记录读取原组"]
fn paged_public_metadata_and_results_follow_original_marker() {
    run_body_fixture(BodyCase::PagedDirectoryPublicRefs);
}

#[test]
#[ignore = "隔离 FDB；分页原组物理结清与目录原子迁移"]
fn paged_typed_checkpoint_settles_original_and_migrates_directory() {
    run_body_fixture(BodyCase::PagedDirectoryCheckpoint);
}

#[test]
#[ignore = "隔离 FDB；普通守护下的分页 DP Full 和原代 IP 追平"]
fn paged_normal_checkpoint_without_global_medium_token() {
    run_body_fixture(BodyCase::PagedDirectoryNormalCheckpoint(
        false, false, false,
    ));
}

#[test]
#[ignore = "隔离 FDB；普通 SG-like 分页强制 IP 追平复用严格 mount"]
fn paged_normal_sg_ip_catchup_retains_mount() {
    run_body_fixture(BodyCase::PagedDirectoryNormalCheckpoint(false, true, false));
}

#[test]
#[ignore = "隔离 FDB；强制 Full 恢复已封存 DP-only 后必须追平原代 IP"]
fn paged_normal_forced_checkpoint_catches_up_exact_dp_only() {
    run_body_fixture(BodyCase::PagedDirectoryNormalCheckpoint(true, false, false));
}

#[test]
#[ignore = "隔离 FDB；封存时在原 SG 通道之外定位到相同 DP EOD"]
fn paged_ip_catchup_stale_seal_recovers_without_early_write() {
    run_body_fixture(BodyCase::PagedIpStaleSeal);
}

#[test]
#[ignore = "隔离 FDB；旧 IP 损坏时禁止覆盖，恢复只结清原计划"]
fn paged_ip_catchup_conflicting_ip_stops_before_overwrite() {
    run_body_fixture(BodyCase::PagedIpConflict);
}

#[test]
#[ignore = "隔离 FDB；DP 原构造冲突禁止屏障，两分区同时改变块长禁止覆盖和空闲重试"]
fn paged_ip_catchup_rechecks_original_layout_before_overwrite() {
    run_body_fixture(BodyCase::PagedIpLayoutConflict);
}

fn assert_fresh_ip_dp_readbacks(
    trace: &[crate::scsi::onboarding_test_fixture::SimCommandTiming],
    dp_start: u64,
) {
    use crate::scsi::cdb;
    let opening_mark = cdb::locate_16(1, dp_start - 1, true, false);
    let mut readbacks = vec![0];
    for command in trace {
        if command.cdb == cdb::write_filemarks(0) && command.status == Some(0) {
            readbacks.push(0);
        }
        if command.cdb == opening_mark {
            *readbacks.last_mut().unwrap() += 1;
        }
    }
    assert_eq!(
        readbacks,
        [1, 1, 1],
        "read exact DP once across sealing, again after the DP barrier and after IP/VCI"
    );
}

#[test]
#[ignore = "隔离 FDB；SG 回到 DP 时另一句柄改写 IP，禁止结清原计划"]
fn paged_normal_sg_ip_rejects_other_handle_overwrite_on_return() {
    run_body_fixture(BodyCase::PagedIpReadback(IpFault::Overwrite));
}

#[test]
#[ignore = "隔离 FDB；重挂后另一句柄覆盖刚读回的 IP"]
fn paged_ip_catchup_recovery_rejects_other_handle_overwrite() {
    run_body_fixture(BodyCase::PagedIpReadback(IpFault::RecoveryOverwrite));
}

#[test]
#[ignore = "隔离 FDB；重挂后缺少最终 VCR，保留原计划"]
fn paged_ip_catchup_recovery_requires_closing_vcr() {
    run_body_fixture(BodyCase::PagedIpReadback(IpFault::MissingFinal));
}

#[test]
#[ignore = "隔离 FDB；双区复核后末次 VCR 返回换带 UA，禁止重试或结清"]
fn paged_ip_catchup_recovery_stops_on_closing_attention() {
    run_body_fixture(BodyCase::PagedIpReadback(IpFault::FinalAttention));
}

#[test]
#[ignore = "隔离 FDB；重挂无初始 VCR 时保持独立末端定位"]
fn paged_ip_catchup_recovery_keeps_return_without_baseline() {
    run_body_fixture(BodyCase::PagedIpReadback(IpFault::MissingBaseline));
}

#[test]
#[ignore = "隔离 FDB；重挂后初次 VCR 读取失败不得按缺失处理"]
fn paged_ip_catchup_recovery_stops_on_baseline_host_error() {
    run_body_fixture(BodyCase::PagedIpReadback(IpFault::BaselineHostError));
}

fn assert_fresh_checkpoint_mam_reads(
    trace: &[crate::scsi::onboarding_test_fixture::SimCommandTiming],
    vci_partitions: &[u8],
) {
    use crate::ltfs::mam::{ATTR_VCI, ATTR_VCR};
    use crate::scsi::cdb;
    let barrier = trace
        .iter()
        .rposition(|entry| entry.cdb == cdb::write_filemarks(0) && entry.status == Some(0))
        .expect("fresh checkpoint requires a successful physical barrier");
    let reads = trace[barrier + 1..]
        .iter()
        .filter(|entry| entry.cdb[0] == cdb::opcode::READ_ATTRIBUTE)
        .map(|entry| {
            assert_eq!(entry.status, Some(0));
            (
                entry.cdb[7],
                u16::from_be_bytes([entry.cdb[8], entry.cdb[9]]),
            )
        })
        .collect::<Vec<_>>();
    let mut expected = vec![(0, ATTR_VCR)];
    expected.extend(
        vci_partitions
            .iter()
            .map(|&partition| (partition, ATTR_VCI)),
    );
    expected.push((0, ATTR_VCR));
    assert_eq!(
        reads, expected,
        "post-barrier and final VCR must bracket both physical VCI reads"
    );
}

#[test]
#[ignore = "isolated FDB; fresh SG DP index readback loses original lane"]
fn paged_fresh_dp_readback_loses_lane_recovers_original_checkpoint() {
    run_body_fixture(BodyCase::PagedDirectoryNormalCheckpoint(false, true, true));
}

#[test]
#[ignore = "隔离 FDB；已登记正文未发布时接管只核验原正文并发布"]
fn paged_normal_recovery_publishes_unstaged_original() {
    run_body_fixture(BodyCase::PagedDirectoryNormalPublishRecovery(
        PublicationStop::Registered,
    ));
}

#[test]
#[ignore = "隔离 FDB；已暂存分页目录未发布时接管核验及发布"]
fn paged_normal_recovery_publishes_staged_original() {
    run_body_fixture(BodyCase::PagedDirectoryNormalPublishRecovery(
        PublicationStop::Staged,
    ));
}

#[test]
#[ignore = "隔离 FDB 与模拟带库，分页发布应答丢失后换节点接管"]
fn paged_publication_lost_reply_survives_writer_takeover() {
    run_body_fixture(BodyCase::PagedDirectoryNormalPublishRecovery(
        PublicationStop::ReplyLost,
    ));
}

#[test]
#[ignore = "隔离 FDB；结清分页原组后由实际机械手和驱动器模拟冷召回"]
fn paged_typed_checkpoint_cold_recall_uses_original_body_without_index_scan() {
    run_body_fixture(BodyCase::PagedDirectoryColdRecall);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；实验目录逐页物化及接管"]
fn paged_directory_materialization_preserves_original_marker_and_receipts() {
    run_body_fixture(BodyCase::PagedDirectoryMaterialization);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；共享记录组原子准入和冻结恢复"]
fn shared_record_admission_replays_original_and_freezes_all_members() {
    run_body_fixture(BodyCase::Shared);
}

#[test]
#[ignore = "隔离 FDB；新延迟共享预约版本与旧协议互斥"]
fn deferred_shared_record_reservation_is_immutable_and_fences_old_protocols() {
    run_body_fixture(BodyCase::SharedDeferredAdmission);
}

#[test]
#[ignore = "隔离 FDB；延迟共享原组未发令取消"]
fn deferred_shared_record_cancel_releases_exact_group() {
    run_body_fixture(BodyCase::SharedDeferredCancel);
}

#[test]
#[ignore = "隔离 FDB；延迟共享原组原子发布与旧索引公开读取"]
fn deferred_shared_record_atomic_publication_and_http_reads_old_index() {
    run_body_fixture(BodyCase::SharedDeferredPublish);
}

#[test]
#[ignore = "隔离 FDB；共享延迟正文冷接管与双分区索引结清"]
fn deferred_shared_record_cold_checkpoint_settles_original_receipts() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(0));
}

#[test]
#[ignore = "隔离 FDB；共享延迟正文结清后覆盖、删除与逐版本回收"]
fn deferred_shared_record_reclaim_after_cold_checkpoint() {
    run_body_fixture(BodyCase::SharedDeferredReclaim);
}

#[test]
#[ignore = "隔离 FDB 与双驱模拟库，共享记录迁移及残留引用保护"]
fn shared_record_reclaim_pair_respects_retained_reference() {
    run_body_fixture(BodyCase::SharedReclaimPair);
}

#[test]
#[ignore = "隔离 FDB 与双驱模拟库，迁移仍存活的跨记录文件及两侧邻居"]
fn shared_record_reclaim_pair_migrates_live_split_member() {
    run_body_fixture(BodyCase::SharedReclaimAllLive);
}

#[test]
#[ignore = "隔离 FDB 与双驱模拟库，分页共享组结清后回收并核对原 PUT 回执"]
fn shared_record_reclaim_pair_migrates_paged_split_member() {
    run_body_fixture(BodyCase::PagedSharedReclaim);
}

#[test]
#[ignore = "隔离 FDB；共享原组 DP Full 独立结清"]
fn deferred_shared_record_dp_full_retains_original_ip() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(9));
}

#[test]
#[ignore = "隔离 FDB；共享 DP Full 与同代 IP 追平 VCI 未明恢复"]
fn deferred_shared_record_dp_full_and_ip_catchup_unknown_vci_recover() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(10));
}

#[test]
#[ignore = "隔离 FDB；共享同代 IP 追平 VCI 成功额外介质变化"]
fn deferred_shared_record_ip_catchup_extra_mutation_freezes_original() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(11));
}

#[test]
#[ignore = "隔离 FDB；共享 IP 追平正文核验后写隔离"]
fn deferred_shared_record_ip_catchup_late_write_isolation_prevents_mutation() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(12));
}

#[test]
#[ignore = "隔离 FDB；共享原索引 VCI 未明恢复"]
fn deferred_shared_record_checkpoint_unknown_vci_recovers_without_rewrite() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(1));
}

#[test]
#[ignore = "隔离 FDB；共享原索引部分写入冻结"]
fn deferred_shared_record_checkpoint_unknown_index_freezes_original() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(2));
}

#[test]
#[ignore = "隔离 FDB；共享原正文物理记录损坏拒绝结清"]
fn deferred_shared_record_checkpoint_corruption_rejects_before_index() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(3));
}

#[test]
#[ignore = "隔离 FDB；共享原索引发令通道改变冻结"]
fn deferred_shared_record_checkpoint_issue_transition_freezes_before_write() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(4));
}

#[test]
#[ignore = "隔离 FDB；共享检查点 DP 成功写入额外介质变化"]
fn deferred_shared_record_checkpoint_dp_extra_mutation_freezes() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(5));
}

#[test]
#[ignore = "隔离 FDB；共享检查点 IP 成功写入额外介质变化"]
fn deferred_shared_record_checkpoint_ip_extra_mutation_freezes() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(6));
}

#[test]
#[ignore = "隔离 FDB；共享检查点 VCI 成功写入额外介质变化"]
fn deferred_shared_record_checkpoint_vci_extra_mutation_freezes() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(7));
}

#[test]
#[ignore = "隔离 FDB；共享检查点文件标记成功写入额外介质变化"]
fn deferred_shared_record_checkpoint_filemark_extra_mutation_freezes() {
    run_body_fixture(BodyCase::SharedDeferredCheckpoint(8));
}

#[test]
#[ignore = "隔离 FDB；实际驱动器队列共享准备好的小文件"]
fn shared_ready_actor_packs_and_publishes_original_members() {
    run_body_fixture(BodyCase::WorkerSharedPacked(false, false, false, false));
}

#[test]
#[ignore = "隔离 FDB；共享实际 S3 原属性及操作"]
fn shared_ready_actor_preserves_original_s3_metadata() {
    run_body_fixture(BodyCase::WorkerSharedPacked(true, false, false, false));
}

#[test]
#[ignore = "隔离 FDB；普通连续正文后实际共享 S3 原属性，不触发中途索引"]
fn shared_ready_actor_appends_after_ordinary_frontier() {
    run_body_fixture(BodyCase::WorkerSharedPacked(true, true, false, false));
}

#[test]
#[ignore = "隔离 FDB；分页、共享和分页连续追加同卷"]
fn paged_shared_typed_actor_retains_common_prefix() {
    run_body_fixture(BodyCase::WorkerSharedPacked(true, true, true, false));
}

#[test]
#[ignore = "isolated FDB and guarded worker; clean short singleton then shared, ordinary, short continuation"]
fn initial_short_shared_typed_actor_retains_common_prefix() {
    run_body_fixture(BodyCase::WorkerSharedPacked(true, false, true, true));
}

#[test]
#[ignore = "isolated FDB and guarded worker; shared first then typed ordinary, cold common DP and IP"]
fn shared_first_typed_actor_retains_common_prefix() {
    run_body_fixture(BodyCase::WorkerSharedPacked(true, false, true, false));
}

#[test]
#[ignore = "隔离 FDB；分页共享原组共同检查点的分批退休故障"]
fn paged_shared_retirement_fault_preserves_live_and_retired_reads() {
    run_body_fixture(BodyCase::PagedSharedFault);
}

#[test]
#[ignore = "isolated FDB and simulator; unknown typed barrier after typed and shared predecessors"]
fn paged_shared_then_typed_recovers_unknown_wfm() {
    run_body_fixture(BodyCase::PagedSharedTypedRecovery);
}

#[test]
#[ignore = "isolated FDB and simulator; registered Range body after typed and shared predecessors"]
fn paged_shared_then_range_recovers_registered_body() {
    run_body_fixture(BodyCase::PagedSharedRangeRecovery);
}

#[test]
#[ignore = "isolated FDB and guarded worker; exact qualified paged route before body input"]
fn qualified_paged_worker_routes_published_original() {
    run_body_fixture(BodyCase::PagedQualifiedRoute);
}

#[test]
#[ignore = "隔离 FDB；结清后、归槽接收凭证前另一句柄发令，原任务必须停止"]
fn paged_home_return_rejects_lost_checkpoint_handoff() {
    run_body_fixture(BodyCase::HomeReturn(
        crate::daemon::drive::HomeReturnCase::LostHandoff,
    ));
}

#[test]
#[ignore = "隔离 FDB，准入后末次 PR 换带不能在后续轮次复发"]
fn paged_home_return_final_attention_cannot_resume_dispatch() {
    run_body_fixture(BodyCase::HomeReturn(
        crate::daemon::drive::HomeReturnCase::FinalAttention,
    ));
}

#[test]
#[ignore = "隔离 FDB，等待驱动器时原机械手丢失 PR"]
fn paged_home_return_stops_on_lost_changer_reservation() {
    run_body_fixture(BodyCase::HomeReturn(
        crate::daemon::drive::HomeReturnCase::LostChangerPr,
    ));
}

#[test]
#[ignore = "隔离 FDB，退带结清后源驱动器换卷，禁止原 MOVE"]
fn paged_home_return_checks_source_again_after_unload() {
    run_body_fixture(BodyCase::HomeReturn(
        crate::daemon::drive::HomeReturnCase::ChangedSource,
    ));
}

#[test]
#[ignore = "隔离 FDB，原任务实退带后才登记该卷回执"]
fn paged_home_return_records_confirmed_unload() {
    run_body_fixture(BodyCase::HomeReturn(
        crate::daemon::drive::HomeReturnCase::Confirmed,
    ));
}

impl ManagedCatalog {
    pub(crate) async fn fixture_confirmed_unload(&self, volume: Uuid) -> Option<Uuid> {
        unload::fixture_confirmed(&self.db.create_trx().unwrap(), volume).await
    }
}

#[test]
#[ignore = "isolated FDB and guarded worker; typed17, shared3, eight Range lanes and aligned ordinary on one drive"]
fn paged_shared_range_ordinary_worker_retains_common_prefix() {
    run_body_fixture(BodyCase::PagedSharedRange);
}

#[test]
#[ignore = "isolated FDB and guarded worker; fresh IP success with unknown MAM response, then cold recovery"]
fn paged_shared_ip_catchup_resumes_after_vci_failure() {
    run_body_fixture(BodyCase::PagedSharedIpCatchupFault);
}

#[test]
#[ignore = "isolated FDB and guarded worker; Range then short shared original after DP-only checkpoint"]
fn paged_range_shared_worker_after_ip_debt() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebt);
}

#[test]
#[ignore = "isolated FDB and guarded SG-epoch worker; ordinary and shared paged DP checkpoint"]
fn paged_dp_checkpoint_retains_ip_on_sg_epoch_lane() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtSg);
}

#[test]
#[ignore = "isolated FDB and guarded SG worker; GET the published version after DP checkpoint"]
fn paged_get_after_dp_checkpoint_stays_on_dp() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::Current,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_rereads_label_for_legacy_pr() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::LegacyPr,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_stops_on_reset() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::Reset,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_stops_on_unknown_pr() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::UnknownPr,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_rereads_label_after_media_change_attention() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::UnitAttention(0),
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_stops_on_ua_after_label_selection() {
    // First PR snapshot after staging the checkpoint label.
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::UnitAttention(6),
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_stops_on_ua_before_body_locate() {
    // Final PR IN before positioning to the published extent.
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::UnitAttention(9),
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_rereads_label_after_vcr_change() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::VcrChanged,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker"]
fn paged_get_after_dp_checkpoint_rereads_label_after_sibling_dispatch() {
    run_body_fixture(BodyCase::PagedGetAfterDp(
        crate::daemon::drive::AfterDp::Sibling,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded SG worker; retain original paged checkpoint after catalog GET"]
fn paged_dp_checkpoint_after_verified_get() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHop);
}

#[test]
#[ignore = "requires isolated FoundationDB; original GET command comparison"]
fn paged_dp_checkpoint_get_without_observer_baseline() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHopBaseline);
}

#[test]
#[ignore = "requires isolated FoundationDB"]
fn paged_dp_checkpoint_after_verified_get_stale_receipt() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHopStale);
}

#[test]
#[ignore = "requires isolated FoundationDB"]
fn paged_dp_checkpoint_after_verified_get_failed_completion() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHopFailed);
}

#[test]
#[ignore = "requires isolated FoundationDB; failed original read-reanchor EOD LOCATE"]
fn paged_dp_checkpoint_reanchor_unknown_command_isolated() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHopReanchorFault);
}

#[test]
#[ignore = "isolated FDB; failed final position after sealing the original DP plan"]
fn paged_dp_checkpoint_final_position_fault_preserves_seal() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHopPositionFault);
}

#[test]
#[ignore = "isolated FDB; checkpoint-only GET evidence cannot authorize a PUT after yielding"]
fn paged_dp_checkpoint_after_get_yield_keeps_write_route_closed() {
    run_body_fixture(BodyCase::PagedSharedAfterIpDebtReadHopYield);
}

#[test]
#[ignore = "isolated FDB and guarded worker; shared original unknown barrier and registration recovery after DP-only checkpoint"]
fn paged_shared_recovery_after_ip_debt() {
    run_body_fixture(BodyCase::PagedSharedRecoveryAfterIpDebt);
}

#[test]
#[ignore = "isolated FDB and guarded worker, shared original lost barrier after typed prefix"]
fn paged_shared_pending_barrier_recovers_original_prefix() {
    run_body_fixture(BodyCase::PagedSharedPending);
}

#[test]
#[ignore = "隔离 FDB；延迟共享正文独立屏障证明"]
fn deferred_shared_record_body_proof_precedes_index() {
    run_body_fixture(BodyCase::SharedDeferredBody);
}

#[test]
#[ignore = "隔离 FDB；延迟共享正文短写"]
fn deferred_shared_record_short_write_freezes_group() {
    run_body_fixture(BodyCase::SharedDeferredFault(0));
}

#[test]
#[ignore = "隔离 FDB；延迟共享正文屏障未明"]
fn deferred_shared_record_unknown_barrier_freezes_group() {
    run_body_fixture(BodyCase::SharedDeferredFault(1));
}

#[test]
#[ignore = "隔离 FDB；独立共享未知原屏障接管"]
fn standalone_shared_unknown_barrier_recovers_original() {
    run_body_fixture(BodyCase::SharedDeferredFault(5));
}

#[test]
#[ignore = "隔离 FDB；独立共享已登记原正文接管"]
fn standalone_shared_registered_original_recovers_without_barrier() {
    run_body_fixture(BodyCase::SharedDeferredFault(6));
}

#[test]
#[ignore = "隔离 FDB；独立共享部分正文不得重写"]
fn standalone_shared_partial_original_remains_fenced() {
    run_body_fixture(BodyCase::SharedDeferredFault(7));
}

#[test]
#[ignore = "隔离 FDB；SG 无全局令牌独立共享原屏障接管"]
fn standalone_shared_sg_unknown_barrier_recovers_original() {
    run_body_fixture(BodyCase::SharedDeferredFault(8));
}

#[test]
#[ignore = "隔离 FDB；健康共享原执行通道与正常 DP/IP 检查点"]
fn standalone_shared_normal_lane_and_checkpoint() {
    run_body_fixture(BodyCase::SharedDeferredFault(9));
}

#[test]
#[ignore = "隔离 FDB；共享预约后执行通道改变拒绝发令"]
fn standalone_shared_lane_change_before_issue_refused() {
    run_body_fixture(BodyCase::SharedDeferredFault(10));
}

#[test]
#[ignore = "隔离 FDB；独立共享孤立后缀阶段拒绝发令和退款"]
fn standalone_shared_orphan_suffix_refuses_issue_and_cancel() {
    run_body_fixture(BodyCase::SharedDeferredFault(11));
}

#[test]
#[ignore = "隔离 FDB；共享首次核验后打包期间设备通道变化拒绝预约"]
fn standalone_shared_lane_change_before_reserve_refused() {
    run_body_fixture(BodyCase::SharedDeferredFault(12));
}

#[test]
#[ignore = "隔离 FDB；共享默认属性在原预约事务核对"]
fn standalone_shared_explicit_metadata_rejected_before_reserve() {
    run_body_fixture(BodyCase::SharedDeferredFault(13));
}

#[test]
#[ignore = "隔离 FDB；共享原预约后新增属性不得发令"]
fn standalone_shared_late_metadata_refuses_issue() {
    run_body_fixture(BodyCase::SharedDeferredFault(14));
}

#[test]
#[ignore = "隔离 FDB；共享原 S3 属性屏障未知后恢复"]
fn standalone_shared_original_metadata_recovers_after_unknown_barrier() {
    run_body_fixture(BodyCase::SharedDeferredFault(15));
}

#[test]
#[ignore = "隔离 FDB；共享原 S3 属性已登记未发布后恢复"]
fn standalone_shared_registered_original_metadata_recovers() {
    run_body_fixture(BodyCase::SharedDeferredFault(16));
}

#[test]
#[ignore = "isolated FDB; shared-first unknown barrier recovers exact original then common DP/IP"]
fn paged_shared_first_unknown_barrier_recovers_original() {
    run_body_fixture(BodyCase::SharedDeferredFault(17));
}

#[test]
#[ignore = "isolated FDB; shared-first registered original recovers before common DP/IP"]
fn paged_shared_first_registered_original_recovers() {
    run_body_fixture(BodyCase::SharedDeferredFault(18));
}

#[test]
#[ignore = "isolated FDB; shared-first lost reserve response can be recovered without physical write"]
fn paged_shared_first_lost_reserve_releases_original() {
    run_body_fixture(BodyCase::SharedDeferredFault(20));
}

#[test]
#[ignore = "isolated FDB; shared-first partial original remains fenced"]
fn paged_shared_first_partial_original_remains_fenced() {
    run_body_fixture(BodyCase::SharedDeferredFault(19));
}

#[test]
#[ignore = "隔离 FDB；延迟共享发令后原执行许可改变"]
fn deferred_shared_record_issue_guard_transition_freezes_before_write() {
    run_body_fixture(BodyCase::SharedDeferredFault(3));
}

#[test]
#[ignore = "隔离 FDB；延迟共享正文屏障内带位证据失效"]
fn deferred_shared_record_inner_barrier_read_change_prevents_wfm() {
    run_body_fixture(BodyCase::SharedDeferredFault(4));
}

#[test]
#[ignore = "隔离 FDB；延迟共享正文额外介质变化"]
fn deferred_shared_record_extra_mutation_freezes_group() {
    run_body_fixture(BodyCase::SharedDeferredFault(2));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，运行共享正文 S4 发布与模拟带读回"]
fn shared_record_execution_publishes_exact_members_and_replays_receipts() {
    run_body_fixture(BodyCase::SharedPublish);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；共享记录发布后经普通 S3 覆盖和删除"]
fn shared_record_lifecycle_preserves_siblings_through_s3() {
    run_body_fixture(BodyCase::SharedLifecycle);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，运行共享正文清零填充 S4 发布"]
fn padded_shared_record_execution_debits_physical_tail() {
    run_body_fixture(BodyCase::SharedPadded);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，运行共享 WRITE 中断"]
fn shared_record_execution_failure_freezes_original_group() {
    run_body_fixture(BodyCase::SharedFailed);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，运行共享正文 S4 中断"]
fn shared_record_s4_failure_retains_original_sealed_group() {
    run_body_fixture(BodyCase::SharedS4Failed);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_issued_group_rejects_write_isolation() {
    run_body_fixture(BodyCase::SharedIsolated);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_s4_short_good_reply_freezes_original_group() {
    run_body_fixture(BodyCase::SharedShortS4);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_unobserved_s4_blocks_ordinary_observation() {
    run_body_fixture(BodyCase::SharedUnobserved);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_unobserved_s4_recovers_exact_group_without_rewriting() {
    run_body_fixture(BodyCase::SharedRecover);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_observed_s4_replays_publication_after_lost_observation_reply() {
    run_body_fixture(BodyCase::SharedRecoverObserved);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_unobserved_s4_rejects_corrupt_body_with_same_index() {
    run_body_fixture(BodyCase::SharedRecoverCorrupt);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_media_change_before_write_freezes_group() {
    run_body_fixture(BodyCase::SharedMediumChanged);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_isolation_after_body_prevents_s4() {
    run_body_fixture(BodyCase::SharedPostBodyIsolated);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_two_hot_groups_preserve_committed_identity() {
    run_body_fixture(BodyCase::SharedHot);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_s4_final_eod_change_prevents_observation() {
    run_body_fixture(BodyCase::SharedS4EodChanged);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_s4_successful_write_with_extra_mutation_freezes_group() {
    run_body_fixture(BodyCase::SharedS4WriteChanged);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_body_successful_write_with_extra_mutation_freezes_group() {
    run_body_fixture(BodyCase::SharedBodyWriteChanged);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_fake_good_body_barrier_freezes_group() {
    run_body_fixture(BodyCase::SharedFakeBodyBarrier);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER"]
fn shared_record_fake_good_s4_barrier_never_observes() {
    run_body_fixture(BodyCase::SharedFakeS4Barrier);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟旧分页伴随证据完整缺失后的兼容读取"]
fn legacy_paged_companion_can_fall_back_to_original_manifest() {
    run_body_fixture(BodyCase::LegacyCompanion);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，原组发布的持久卷尾及欠账前沿"]
fn published_frontier_is_required_until_original_checkpoint() {
    run_body_fixture(BodyCase::Frontier);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，原组持久化但未发布时接任"]
fn unpublished_frontier_recovers_original_after_writer_rebind() {
    run_body_fixture(BodyCase::FrontierUnpublished);
}

#[test]
#[ignore = "隔离 FDB；普通前沿和共享原组的原子准入与未发令取消"]
fn mixed_frontier_admission_restores_exact_original_on_cancel() {
    run_body_fixture(BodyCase::MixedFrontier);
}

#[test]
#[ignore = "隔离 FDB；SG 观察合同下混合共享正文发布及共同 Full 检查点"]
fn mixed_s3_metadata_preserves_original_attributes() {
    run_body_fixture(BodyCase::MixedWrite(32));
}

#[test]
#[ignore = "隔离 FDB；混合共享完整未登记正文的 S3 原属性"]
fn mixed_s3_metadata_recovers_complete_original() {
    run_body_fixture(BodyCase::MixedWrite(33));
}

#[test]
#[ignore = "隔离 FDB；混合共享已登记未发布正文的 S3 原属性"]
fn mixed_s3_metadata_recovers_registered_original() {
    run_body_fixture(BodyCase::MixedWrite(34));
}

#[test]
#[ignore = "隔离 FDB；SG 观察合同下混合共享正文发布及共同 Full 检查点"]
fn mixed_sg_epoch_lane_publishes_and_settles_original_groups() {
    run_body_fixture(BodyCase::MixedWrite(30));
}

#[test]
#[ignore = "隔离 FDB；SG 观察合同下混合共享部分正文不提前发布"]
fn mixed_sg_epoch_unknown_partial_refuses_publication() {
    run_body_fixture(BodyCase::MixedWrite(31));
}

#[test]
#[ignore = "隔离 FDB；混合普通前沿后的共享正文持久化"]
fn mixed_frontier_writes_exact_shared_records_without_checkpoint() {
    run_body_fixture(BodyCase::MixedWrite(0));
}

#[test]
#[ignore = "隔离 FDB；混合原组发布和独立原回执"]
fn mixed_frontier_publishes_shared_and_prior_receipts() {
    run_body_fixture(BodyCase::MixedWrite(8));
}

#[test]
#[ignore = "隔离 FDB；接管已持久未发布混合共享原组"]
fn mixed_registered_unpublished_body_recovers_under_successor() {
    run_body_fixture(BodyCase::MixedWrite(21));
}

#[test]
#[ignore = "隔离 FDB；混合共享原部分正文未持久登记禁止接管发布"]
fn mixed_unregistered_partial_body_refuses_cold_publication() {
    run_body_fixture(BodyCase::MixedWrite(22));
}

#[test]
#[ignore = "隔离 FDB；原混合部分后缀发令结果不明后再次接管"]
fn mixed_partial_suffix_lost_write_reconciles_on_next_writer() {
    run_body_fixture(BodyCase::MixedWrite(26));
}

#[test]
#[ignore = "隔离 FDB；混合正文屏障已执行但登记结果缺失接管"]
fn mixed_complete_unregistered_body_recovers_after_barrier_witness_loss() {
    run_body_fixture(BodyCase::MixedWrite(23));
}

#[test]
#[ignore = "隔离 FDB；混合正文完整但原屏障失败接管"]
fn mixed_complete_unregistered_body_recovers_after_failed_barrier() {
    run_body_fixture(BodyCase::MixedWrite(24));
}

#[test]
#[ignore = "隔离 FDB；混合正文已屏障但原登记未执行接管"]
fn mixed_complete_unregistered_body_recovers_after_registration_loss() {
    run_body_fixture(BodyCase::MixedWrite(25));
}

#[test]
#[ignore = "隔离 FDB；混合共同检查点原正文严格读回"]
fn mixed_common_cold_prepares_both_original_groups() {
    run_body_fixture(BodyCase::MixedWrite(9));
}

#[test]
#[ignore = "隔离 FDB；混合共同 Full 原组结清"]
fn mixed_common_cold_settles_both_original_groups() {
    run_body_fixture(BodyCase::MixedWrite(10));
}

#[test]
#[ignore = "隔离 FDB；混合共同 DP Full 保留旧 IP"]
fn mixed_common_dp_only_retains_original_ip() {
    run_body_fixture(BodyCase::MixedWrite(19));
}

#[test]
#[ignore = "隔离 FDB；混合共同 DP Full 后同代 IP 追平"]
fn mixed_common_dp_only_ip_catchup_reuses_original() {
    run_body_fixture(BodyCase::MixedWrite(20));
}

#[test]
#[ignore = "隔离 FDB；混合共同 Full VCI 回执丢失后恢复"]
fn mixed_common_cold_lost_vci_reuses_exact_full() {
    run_body_fixture(BodyCase::MixedWrite(11));
}

#[test]
#[ignore = "隔离 FDB；混合普通原记录损坏拒绝检查点"]
fn mixed_common_cold_corrupt_ordinary_blocks_checkpoint() {
    run_body_fixture(BodyCase::MixedWrite(12));
}

#[test]
#[ignore = "隔离 FDB；混合共享原记录损坏拒绝检查点"]
fn mixed_common_cold_corrupt_shared_blocks_checkpoint() {
    run_body_fixture(BodyCase::MixedWrite(13));
}

#[test]
#[ignore = "隔离 FDB；混合共同 Full 未知 DP 结果禁止重发"]
fn mixed_common_cold_unknown_dp_never_reissues() {
    run_body_fixture(BodyCase::MixedWrite(14));
}

#[test]
#[ignore = "隔离 FDB；混合共同 Full 发令后原 FDB 执行权撤销"]
fn mixed_common_cold_lost_writer_after_issue_stops() {
    run_body_fixture(BodyCase::MixedWrite(15));
}

#[test]
#[ignore = "隔离 FDB；混合共同 Full 原子结清回执丢失"]
fn mixed_common_cold_lost_settlement_reply_is_idempotent() {
    run_body_fixture(BodyCase::MixedWrite(16));
}

#[test]
#[ignore = "隔离 FDB；混合共享原正文发令前拒绝孤立共同计划"]
fn mixed_common_orphan_plan_refuses_body_issue_and_cancel() {
    run_body_fixture(BodyCase::MixedWrite(17));
}

#[test]
#[ignore = "隔离 FDB；混合共同 Full 原目标历史冲突"]
fn mixed_common_cold_conflicting_history_refuses_write() {
    run_body_fixture(BodyCase::MixedWrite(18));
}

#[test]
#[ignore = "隔离 FDB；混合发令回执丢失或设备资格改变"]
fn mixed_frontier_unknown_issue_is_not_reissued() {
    run_body_fixture(BodyCase::MixedWrite(1));
}

#[test]
#[ignore = "隔离 FDB；混合发令后许可改变，禁止后续 WRITE"]
fn mixed_frontier_lost_guard_after_issue_prevents_write() {
    run_body_fixture(BodyCase::MixedWrite(2));
}

#[test]
#[ignore = "隔离 FDB；混合共享 WRITE GOOD 但介质证据改变"]
fn mixed_frontier_extra_write_mutation_preserves_original() {
    run_body_fixture(BodyCase::MixedWrite(3));
}

#[test]
#[ignore = "隔离 FDB；混合共享屏障响应不确定"]
fn mixed_frontier_fake_good_barrier_preserves_original() {
    run_body_fixture(BodyCase::MixedWrite(4));
}

#[test]
#[ignore = "隔离 FDB；发令提交后原卷写入绑定丢失"]
fn mixed_frontier_writer_loss_after_issue_prevents_commands() {
    run_body_fixture(BodyCase::MixedWrite(5));
}

#[test]
#[ignore = "隔离 FDB；发令提交后原卷写隔离生效"]
fn mixed_frontier_write_isolation_after_issue_prevents_commands() {
    run_body_fixture(BodyCase::MixedWrite(6));
}

#[test]
#[ignore = "隔离 FDB；混合正文证明提交回执丢失，原证明重查"]
fn mixed_frontier_lost_body_registration_reply_replays_without_write() {
    run_body_fixture(BodyCase::MixedWrite(7));
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，两个原组的共同物理检查点"]
fn common_checkpoint_hot_two_original_groups() {
    run_body_fixture(BodyCase::CommonHot);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，两组共用 DP Full 和保留原 IP"]
fn common_checkpoint_dp_full_two_original_groups() {
    run_body_fixture(BodyCase::CommonDpFull);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，两个原组的冷恢复检查点"]
fn common_checkpoint_cold_two_original_groups() {
    run_body_fixture(BodyCase::CommonCold);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，共同检查点回执恢复"]
fn common_checkpoint_lost_vci_reply_two_original_groups() {
    run_body_fixture(BodyCase::CommonLostReply);
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，多组原正文后中断的只读接管检查"]
fn common_interrupted_later_preserves_all_original_groups() {
    run_body_fixture(BodyCase::CommonInterrupted);
}

#[cfg(feature = "hardware-fault-tests")]
#[test]
#[ignore = "isolated FDB + simulator performance sample; see docs/reference/write-software-acceptance.md"]
fn managed_write_software_acceptance() {
    run_body_fixture(BodyCase::Performance);
}

#[test]
#[ignore = "isolated FDB and simulated guarded worker, predeclared paged cohort"]
fn paged_worker_cohort_publishes_seventeen_then_yields_to_idle() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, false, false, false, 0, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB and simulated guarded worker, existing ordinary bound"]
fn ordinary_worker_predeclared_sixteen_fixed_members() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        false, false, false, false, 0, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB + guarded worker; two original typed groups retain one physical append session"]
fn common_typed_two_group_worker_cohort() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, false, 0, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB/simulator common typed physical and publication faults"]
fn common_typed_two_group_worker_recovers_unknown_vci_and_lost_reply() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, true, false, 0, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB/simulator later typed original unknown WFM and publication recovery"]
fn common_typed_later_group_recovers_unknown_original_wfm() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, true, 0, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB/simulator; fourth typed original recovers against paged predecessor prefix"]
fn common_typed_fourth_group_recovers_unknown_original_wfm() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, true, 2, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB/simulator registered later original without publication, then takeover"]
fn common_typed_later_group_recovers_registered_original() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, true, true, 0, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB + actual guarded worker, growing typed predecessor"]
fn common_typed_many_group_worker_cohort() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, false, 2, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded worker, common DP and bounded partial retirement"]
fn common_typed_many_group_worker_recovers_partial_retirement() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, true, false, 2, false, false,
    ));
}

#[test]
#[ignore = "isolated FDB and guarded worker; native/S3 compatible singleton starts paged session"]
fn paged_automatic_native_singleton_then_range() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Ready(1)));
}

#[test]
#[ignore = "isolated FDB; next public S3 PUT arrives during the first native WRITE"]
fn paged_automatic_http_queues_behind_open_original() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::QueuedHttp));
}

#[test]
#[ignore = "isolated FDB and actual HTTP native/S3 through clean qualified actor"]
fn paged_automatic_native_http_starts_clean_session() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Http));
}

#[test]
#[ignore = "isolated FDB actual native slow short body, then aligned S3 continuation"]
fn paged_automatic_native_short_http_starts_clean_session() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::NativeShort));
}

#[test]
#[ignore = "isolated FDB actual S3 exact retry of a slow short body, then aligned native continuation"]
fn paged_automatic_s3_short_retry_starts_clean_session() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::S3ShortRetry));
}

#[test]
#[ignore = "isolated FDB and guarded worker; one v9 group at the ordinary group limit"]
fn paged_automatic_sixteen_ready_members() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Scale(16)));
}

#[test]
#[ignore = "isolated FDB and guarded worker; one full v9 group"]
fn paged_automatic_seventeen_ready_members() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Scale(17)));
}

#[test]
#[ignore = "isolated FDB and guarded worker; repeated full groups and interrupted retirement"]
fn paged_automatic_sixty_four_recovers_partial_retirement() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Retirement(64)));
}

#[test]
#[ignore = "isolated FDB; synthetic lengths, no body data"]
fn paged_group_reserves_one_record_below_sixty_four_gib() {
    run_body_fixture(BodyCase::PagedGroupCapacity((64 << 30) - 524_288));
}

#[test]
#[ignore = "isolated FDB; synthetic lengths, no body data"]
fn paged_group_reserves_exactly_sixty_four_gib() {
    run_body_fixture(BodyCase::PagedGroupCapacity(64 << 30));
}

#[test]
#[ignore = "isolated FDB and guarded worker; consecutive bounded v9 groups"]
fn paged_automatic_thirty_two_ready_members() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Scale(32)));
}

#[test]
#[ignore = "isolated FDB and guarded worker; adaptive native/S3 ready prefix"]
fn paged_automatic_mixed_ready_prefix_then_range() {
    run_body_fixture(BodyCase::PagedAutomatic(AutomaticPaged::Ready(3)));
}

#[test]
#[ignore = "isolated FDB and guarded worker with actual ready queue and S3 metadata"]
fn paged_ready_worker_selects_real_s3_metadata() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, false, 0, true, false,
    ));
}

#[test]
#[ignore = "isolated FDB and simulator with actual ready S3 sources and cold original recovery"]
fn paged_ready_worker_recovers_s3_metadata_after_unknown_wfm() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, true, 2, true, false,
    ));
}

#[test]
#[ignore = "isolated FDB and simulator with actual ready S3 sources and registered original recovery"]
fn paged_ready_worker_recovers_registered_s3_metadata() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, true, true, 0, true, false,
    ));
}

#[test]
#[ignore = "isolated FDB and actual guarded worker; eight concurrent Range lanes between typed originals"]
fn paged_worker_continues_completed_range_original() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, false, 1, true, true,
    ));
}

#[test]
#[ignore = "isolated FDB and eight concurrent Range lanes with ambiguous group barrier"]
fn paged_worker_recovers_completed_range_original_after_unknown_wfm() {
    run_body_fixture(BodyCase::PagedWorkerCohort(
        true, true, false, true, 0, true, true,
    ));
}

#[derive(Clone, Copy, PartialEq)]
enum PublicationStop {
    Registered,
    Staged,
    ReplyLost,
}

#[derive(Clone, Copy, PartialEq)]
enum BodyCase {
    #[cfg(feature = "hardware-fault-tests")]
    Performance,
    Shared,
    SharedDeferredAdmission,
    SharedDeferredCancel,
    SharedDeferredBody,
    SharedDeferredPublish,
    SharedDeferredCheckpoint(u8),
    SharedDeferredReclaim,
    SharedReclaimPair,
    SharedReclaimAllLive,
    PagedSharedReclaim,
    SharedDeferredFault(u8),
    SharedPublish,
    SharedLifecycle,
    SharedPadded,
    SharedFailed,
    SharedS4Failed,
    SharedIsolated,
    SharedShortS4,
    SharedUnobserved,
    SharedRecover,
    SharedRecoverObserved,
    SharedRecoverCorrupt,
    SharedMediumChanged,
    SharedPostBodyIsolated,
    SharedHot,
    SharedS4EodChanged,
    SharedS4WriteChanged,
    SharedBodyWriteChanged,
    SharedFakeBodyBarrier,
    SharedFakeS4Barrier,
    Adaptive,
    Mixed,
    StationaryGroup,
    Deferred,
    Interrupted(Interruption),
    MissingPage,
    ChangedPage,
    Direct,
    Range,
    RangeAbort,
    DpOnlyFull,
    ReleaseScope,
    DpOnlyChain,
    IdleDpFull,
    PagedManifest,
    ExpandedPagedManifest,
    StagedPagedTakeover,
    PagedRegistrationTakeover,
    PagedBarrierReply,
    PagedUnknownBarrier,
    PagedRegistrationNormal(bool),
    PagedRegistrationLiveStageChange,
    PagedDirectoryVisibility,
    PagedDirectoryPublicRefs,
    PagedDirectoryCheckpoint,
    PagedDirectoryNormalCheckpoint(bool, bool, bool),
    PagedIpReadback(IpFault),
    PagedIpStaleSeal,
    PagedIpConflict,
    PagedIpLayoutConflict,
    PagedDirectoryNormalPublishRecovery(PublicationStop),
    PagedDirectoryColdRecall,
    PagedDirectoryMaterialization,
    LegacyCompanion,
    Frontier,
    FrontierUnpublished,
    WorkerSingleton(usize),
    PagedWorkerCohort(bool, bool, bool, bool, usize, bool, bool),
    PagedSharedFault,
    PagedSharedRange,
    HomeReturn(crate::daemon::drive::HomeReturnCase),
    PagedSharedIpCatchupFault,
    PagedSharedAfterIpDebt,
    PagedSharedAfterIpDebtSg,
    PagedGetAfterDp(crate::daemon::drive::AfterDp),
    PagedSharedAfterIpDebtReadHop,
    PagedSharedAfterIpDebtReadHopBaseline,
    PagedSharedAfterIpDebtReadHopStale,
    PagedSharedAfterIpDebtReadHopFailed,
    PagedSharedAfterIpDebtReadHopReanchorFault,
    PagedSharedAfterIpDebtReadHopYield,
    PagedSharedAfterIpDebtReadHopPositionFault,
    PagedSharedRecoveryAfterIpDebt,
    PagedSharedTypedRecovery,
    PagedSharedRangeRecovery,
    PagedSharedPending,
    PagedQualifiedRoute,
    PagedAutomatic(AutomaticPaged),
    PagedGroupCapacity(u64),
    WorkerCopy(usize, usize),
    WorkerLabel(usize, u32),
    CapacitySelection,
    CapacitySwap(Option<u8>, bool),
    WorkerConditions,
    WorkerSharedPacked(bool, bool, bool, bool),
    WorkerRename,
    WorkerDeleteRecreate,
    WorkerRange,
    ColdRangeResume(ColdRangeCase),
    LargeInterrupted,
    DigestRetry,
    ExactShortProof(usize, Option<u8>),
    MixedFrontier,
    MixedWrite(u8),
    CommonHot,
    CommonDpFull,
    CommonCold,
    CommonLostReply,
    CommonInterrupted,
    Segments,
}

impl BodyCase {
    // Scheduled paged groups followed by a Range and an ordinary PUT
    // in the same session, with an optional common checkpoint fault.
    fn paged_range_cohort(interrupt_retirement: bool) -> Self {
        Self::PagedWorkerCohort(true, true, interrupt_retirement, false, 1, true, true)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ColdRangeCase {
    Suffix,
    Partial,
    Barrier,
    Complete,
}
#[derive(Clone, Copy, PartialEq)]
enum Interruption {
    BeforeWrite,
    Partial,
    SegmentProof(u32),
    BeforeBarrier,
    UnknownBarrier,
    UnknownEnd,
}

/// Fragment input independently of the physical record size. Stop supplying
/// the second chunk until the first one is visible in a separate FDB read.
struct ProbeUpload<'a> {
    catalog: &'a ManagedCatalog,
    remaining: &'a [u8],
    midstream: Option<Vec<u8>>,
}

impl std::io::Read for ProbeUpload<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining.len() == 1 << 20
            && let Some(key) = self.midstream.take()
        {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                let tr = self.catalog.db.create_trx().unwrap();
                if let Some(raw) = futures_executor::block_on(tr.get(&key, false)).unwrap() {
                    assert_eq!(raw.len(), 41 + 4 * 32);
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "missing midstream segment"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let n = buf.len().min(70_003);
        self.remaining.read(&mut buf[..n])
    }
}

fn run_normal_shared_reader(
    members: &[(ActiveFileRequest, Vec<u8>, Vec<crate::ltfs::index::Extent>)],
    phase: &str,
) {
    run_normal_shared_reader_with_attributes(members, phase, &[]);
}

fn run_normal_shared_reader_with_attributes(
    members: &[(ActiveFileRequest, Vec<u8>, Vec<crate::ltfs::index::Extent>)],
    phase: &str,
    attributes: &[(
        Uuid,
        crate::ltfs::index::NodeMeta,
        Vec<crate::ltfs::index::Xattr>,
    )],
) {
    let Some(binary) = std::env::var_os("SHARED_NORMAL_READER_BINARY") else {
        return;
    };
    let status = std::process::Command::new(binary)
        .args([
            "--ignored",
            "--exact",
            "normal_shared_isolated_reader",
            "--nocapture",
        ])
        .env(
            "SHARED_NORMAL_MEMBERS",
            serde_json::to_string(members).unwrap(),
        )
        .env("SHARED_NORMAL_PHASE", phase)
        .env(
            "SHARED_NORMAL_ATTRIBUTES",
            serde_json::to_string(attributes).unwrap(),
        )
        .status()
        .unwrap();
    assert!(status.success(), "普通构建共享正文读取失败: {phase}");
}

fn run_body_fixture(case: BodyCase) {
    let _ = env_logger::try_init();
    // The full matrix keeps multiple debug-build FDB and LTFS futures in one
    // fixture. Give the test harness room for those branches; the drive actor
    // uses its own production stack budget.
    std::thread::Builder::new()
        .name("body-integration".into())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(run_body_execution(case)))
        })
        .unwrap()
        .join()
        .unwrap();
}

enum GroupFault {
    Missing(Vec<u8>),
    WrongKind(Vec<u8>),
}

async fn reject_damaged_group_receipt(
    c: &ManagedCatalog,
    intent: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    damage: GroupFault,
    checkpoint: Option<(
        u64,
        crate::scsi::reservation::ReservationKey,
        &dyn crate::scsi::transport::ScsiTransport,
    )>,
) {
    let request = intent.request();
    let tr = c.db.create_trx().unwrap();
    let key = match &damage {
        GroupFault::Missing(key) | GroupFault::WrongKind(key) => key,
    };
    let saved = tr.get(key, false).await.unwrap().unwrap();
    if matches!(damage, GroupFault::Missing(_)) {
        tr.clear(key);
    } else {
        // Both S4 and deferred successes use 73 bytes. The fingerprint
        // excludes the discriminator, so a flipped bit still decodes.
        let mut ordinary = saved.to_vec();
        assert_eq!(ordinary[0], 2);
        ordinary[0] = 0;
        tr.set(key, &ordinary);
    }
    tr.commit().await.unwrap();
    assert!(c.active_upload_result(&request, route).await.is_err());
    assert!(c.active_upload_progress(&request, route).await.is_err());
    assert!(
        c.active_upload_receipt(&request, route, 1 << 20)
            .await
            .is_err()
    );
    if let Some((epoch, reservation, device)) = checkpoint {
        assert!(c.publish_deferred_group(intent).await.is_err());

        assert!(
            Box::pin(c.checkpoint_published_deferred_body(
                intent,
                route,
                epoch,
                reservation,
                device,
            ))
            .await
            .is_err()
        );
    }
    let tr = c.db.create_trx().unwrap();
    tr.set(key, &saved);
    tr.commit().await.unwrap();
}

// Capture the complete physical directory independently of PUT receipts and
// of the open writer's in-memory index. This exercises the media leg only.
fn assert_shared_volume_migration(
    device: &dyn crate::scsi::transport::ScsiTransport,
    label: &crate::ltfs::label::LtfsLabel,
    reservation: crate::scsi::reservation::ReservationKey,
    bodies: &[Vec<u8>],
) {
    use crate::ltfs::{
        index::IndexEntry,
        mkltfs::{MkltfsOptions, mkltfs},
        recovery::{CapturedIndexSource, RecoveryBudget, capture_complete_index_source},
        volume::LtfsVolume,
    };
    use crate::scsi::{
        onboarding_test_fixture::{SimCartridge, SimLibrary},
        reservation::fence,
    };
    use crate::tape::commands::TapeDrive;
    let capture = |device: &dyn crate::scsi::transport::ScsiTransport,
                   label: &crate::ltfs::label::LtfsLabel| {
        capture_complete_index_source(&TapeDrive::new(device), label, &RecoveryBudget::default())
            .unwrap()
    };
    let assert_inventory = |captured: &CapturedIndexSource| {
        let inventory =
            crate::managed_catalog::ReclaimSourceInventory::from_captured(captured).unwrap();
        assert_eq!(
            (
                inventory.objects(),
                inventory.directories(),
                inventory.files(),
                inventory.data_bytes()
            ),
            (5, 1, 4, 575_587)
        );
    };
    let source = capture(device, label);
    assert_inventory(&source);
    let expected = bodies
        .iter()
        .enumerate()
        .map(|(i, body)| (format!("/shared-{i}"), body.as_slice()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut files = Vec::new();
    source
        .for_each_entry(|entry| {
            if let IndexEntry::File { path, node } = entry {
                files.push((format!("/{path}"), node));
            }
            Ok(())
        })
        .unwrap();
    assert!(files.iter().map(|(path, _)| path).eq(expected.keys()));
    // Prove the source is physically shared, independently of the in-memory plan.
    let first = files[0].1.extents[0].start_block;
    let slices = |i: usize| {
        files[i]
            .1
            .extents
            .iter()
            .map(|e| (e.start_block, e.byte_offset, e.byte_count, e.file_offset))
            .collect::<Vec<_>>()
    };
    assert_eq!(slices(0), [(first, 0, 412 << 10, 0)]);
    assert_eq!(
        slices(1),
        [
            (first, 412 << 10, 100 << 10, 0),
            (first + 1, 0, 50 << 10, 100 << 10),
        ]
    );
    assert_eq!(slices(2), [(first + 1, 50 << 10, 99, 0)]);
    assert!(slices(3).is_empty());
    // The reclaim media reader must handle adjacent byte ranges
    // within the same record, including repositioning to the
    // previous member's final record. Copy to an independent
    // destination with the raw reclaim append protocol.
    let destination = SimLibrary::new(1, 2, 1);
    destination
        .insert_cartridge(SimCartridge::blank("COPY01L8", 8 << 30), 0)
        .unwrap();
    destination.load_into_drive("COPY01L8", 0).unwrap();
    let target = destination.drive(0);
    mkltfs(&target, &MkltfsOptions::default()).unwrap();
    fence(&target, reservation).unwrap();
    let mut target_volume = LtfsVolume::mount(&target).unwrap();
    target_volume.set_reservation_guard(Some(reservation));
    for (path, node) in files {
        let expected = expected.get(&path).unwrap();
        let mut copy = Vec::new();
        crate::ltfs::volume::read_extent_plan_sequential_to_writer(
            device,
            label,
            &path,
            node.length,
            node.extents.iter().cloned().map(Ok),
            &mut copy,
        )
        .unwrap();
        assert_eq!(copy.as_slice(), *expected);
        let target_start = target_volume.body_append_start().unwrap();
        let md5 = node
            .xattrs
            .iter()
            .any(|attr| attr.key == crate::ltfs::index::XATTR_MD5)
            .then(|| md5::Md5::digest(&copy).into());
        let node = FileNode::reclaimed_body(
            &path,
            target_volume.index().highest_file_uid + 1,
            &IndexEntry::File {
                path: path.trim_start_matches('/').into(),
                node,
            },
            crate::ltfs::index::IndexLocation {
                partition: target_start.partition,
                start_block: target_start.block,
            },
            Sha256::digest(&copy).into(),
            md5,
        )
        .unwrap_or_else(|err| panic!("reclaim {path}: {err:?}"));
        target_volume
            .append_reclaimed_body(&path, &node, &mut copy.as_slice())
            .unwrap();
        target_volume.sync_batch().unwrap();
    }
    drop(target_volume);
    let target_volume = LtfsVolume::mount(&target).unwrap();
    let target_proof = capture(&target, target_volume.label());
    assert_ne!(
        source.header().volume_uuid,
        target_proof.header().volume_uuid
    );
    assert_inventory(&target_proof);
    for (path, expected) in expected {
        let mut read = Vec::new();
        target_volume.read_file_to_writer(&path, &mut read).unwrap();
        assert_eq!(read, expected);
    }
}

async fn assert_original_shared_receipt(
    c: &ManagedCatalog,
    route: ActiveLibraryRoute,
    intent: &ActiveFileIntent,
    original: &crate::managed_catalog::CommitReceipt,
    barcode: &str,
) {
    let crate::managed_catalog::UploadReceiptOutcome::Committed(receipt) = c
        .active_upload_receipt(&intent.request(), route, 1 << 20)
        .await
        .unwrap()
    else {
        panic!("共享文件原 PUT 回执丢失 {}", intent.operation_id)
    };
    assert_eq!(receipt.version, 1);
    assert_eq!(receipt.barcode, barcode);
    assert_eq!(receipt.receipt, *original);
}

// The old UUID has already been replaced. A retained original must still
// depend on the exact DP checkpoint. Discard this transaction without committing.
async fn assert_reclaimed_paged_receipt_requires_checkpoint(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    intent: &ActiveFileIntent,
    original: &crate::managed_catalog::CommitReceipt,
) {
    let tr = catalog.db.create_trx().unwrap();
    let request = intent.request();
    let read = || ManagedCatalog::original_result_at(&tr, &request, route, None);
    let expected = Some(PublishOutcome::AlreadyApplied(1));
    assert_eq!(read().await.unwrap().0, expected);
    let key = active_volume::generation_key(original.volume_id, original.volume_generation);
    let history = tr.get(&key, false).await.unwrap().unwrap();
    tr.clear(&key);
    assert!(
        matches!(read().await, Err(CatalogError::Corrupt(_))),
        "缺少原 DP 历史时应报告证据损坏"
    );
    tr.set(&key, &history);
    assert_eq!(read().await.unwrap().0, expected);
}

async fn assert_migrated_shared_versions(
    c: &ManagedCatalog,
    route: ActiveLibraryRoute,
    intents: &[ActiveFileIntent],
    originals: &[crate::managed_catalog::CommitReceipt],
    barcode: &str,
    alternate_barcode: &str,
) {
    assert_eq!(intents.len(), 4);
    let serial = &intents[0].library_serial;
    let destination = c
        .tape_assignment(serial, alternate_barcode)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(originals.len(), 4);
    for (intent, original) in intents.iter().zip(originals) {
        let path = pool_catalog_path(
            intent.pool_id.unwrap(),
            intent.ltfs_path().unwrap().as_bytes(),
        )
        .unwrap();
        let Some(ResolvedPath::File { id, head, copy, .. }) = c
            .resolve_active_path_for_route(serial, &path, route)
            .await
            .unwrap()
        else {
            panic!("迁移后找不到原文件")
        };
        assert_eq!(id, intent.file_id);
        assert_eq!(head.version, 2);
        assert_ne!(head.copy_id, original.copy_id);
        assert_eq!(Some(copy.volume_id), destination.volume_id);
        assert_eq!(copy.content_digest, original.content_digest);
        assert_original_shared_receipt(c, route, intent, original, barcode).await;
    }
}

async fn run_body_execution(case: BodyCase) {
    let unsealed_release = case == BodyCase::ReleaseScope;
    let case = if unsealed_release {
        BodyCase::DpOnlyFull
    } else {
        case
    };
    let paged_reclaim = case == BodyCase::PagedSharedReclaim;
    let all_live = paged_reclaim || case == BodyCase::SharedReclaimAllLive;
    let pair = all_live || case == BodyCase::SharedReclaimPair;
    let reclaim_after_checkpoint = pair || case == BodyCase::SharedDeferredReclaim;
    let case = if reclaim_after_checkpoint {
        BodyCase::SharedDeferredCheckpoint(0)
    } else {
        case
    };
    use crate::daemon::drive::ReadHopFixture;
    let read_hop = match case {
        BodyCase::PagedGetAfterDp(case) => Some(ReadHopFixture::AfterDp(case)),
        BodyCase::PagedSharedAfterIpDebtReadHop => Some(ReadHopFixture::Complete),
        BodyCase::PagedSharedAfterIpDebtReadHopBaseline => Some(ReadHopFixture::Baseline),
        BodyCase::PagedSharedAfterIpDebtReadHopStale => Some(ReadHopFixture::Stale),
        BodyCase::PagedSharedAfterIpDebtReadHopFailed => Some(ReadHopFixture::Failed),
        BodyCase::PagedSharedAfterIpDebtReadHopReanchorFault => Some(ReadHopFixture::ReanchorFault),
        BodyCase::PagedSharedAfterIpDebtReadHopYield => Some(ReadHopFixture::Yield),
        BodyCase::PagedSharedAfterIpDebtReadHopPositionFault => Some(ReadHopFixture::PositionFault),
        _ => None,
    };
    // All GET placements use the same SG-only worker cohort.
    let case = if read_hop.is_some() {
        BodyCase::PagedSharedAfterIpDebtSg
    } else {
        case
    };
    // Reuse the exact physical/FDB scenario with only SG observations.
    let sg_epoch = matches!(
        case,
        BodyCase::MixedWrite(30 | 31 | 32)
            | BodyCase::SharedDeferredFault(8)
            | BodyCase::PagedSharedAfterIpDebtSg
    );
    let mixed_metadata = matches!(case, BodyCase::MixedWrite(32..=34));
    let shared_group = matches!(
        case,
        BodyCase::PagedSharedFault
            | BodyCase::HomeReturn(_)
            | BodyCase::PagedSharedRange
            | BodyCase::PagedSharedIpCatchupFault
            | BodyCase::PagedSharedAfterIpDebt
            | BodyCase::PagedSharedAfterIpDebtSg
            | BodyCase::PagedSharedRecoveryAfterIpDebt
            | BodyCase::PagedSharedTypedRecovery
            | BodyCase::PagedSharedRangeRecovery
            | BodyCase::PagedSharedPending
    );
    let prior_ip_debt = matches!(
        case,
        BodyCase::PagedSharedAfterIpDebt
            | BodyCase::PagedSharedAfterIpDebtSg
            | BodyCase::PagedSharedRecoveryAfterIpDebt
    );
    let shared_recovery = matches!(
        case,
        BodyCase::PagedSharedPending | BodyCase::PagedSharedRecoveryAfterIpDebt
    );
    let route_qualified = matches!(case, BodyCase::PagedQualifiedRoute);
    let home = if let BodyCase::HomeReturn(home) = case {
        Some(home)
    } else {
        None
    };
    let ip_catchup_fault = matches!(case, BodyCase::PagedSharedIpCatchupFault);
    let automatic = match case {
        BodyCase::PagedAutomatic(scenario) => Some(scenario),
        _ => None,
    };
    let bad_layout = matches!(case, BodyCase::PagedIpLayoutConflict);
    let bad_ip = bad_layout || matches!(case, BodyCase::PagedIpConflict);
    let ip_fault = match case {
        BodyCase::PagedIpReadback(fault) => Some(fault),
        _ => None,
    };
    let (recover_ip, ip_outcome) = ip_fault
        .map(IpFault::scenario)
        .unwrap_or((false, IpOutcome::WithHints));
    let stale_ip_seal = matches!(case, BodyCase::PagedIpStaleSeal) || recover_ip;
    let case = match case {
        BodyCase::PagedIpReadback(_)
        | BodyCase::PagedIpStaleSeal
        | BodyCase::PagedIpConflict
        | BodyCase::PagedIpLayoutConflict => {
            BodyCase::PagedDirectoryNormalCheckpoint(false, true, false)
        }
        BodyCase::PagedSharedPending | BodyCase::PagedSharedRecoveryAfterIpDebt => {
            BodyCase::PagedWorkerCohort(true, true, false, false, 0, true, false)
        }
        BodyCase::PagedSharedFault => {
            BodyCase::PagedWorkerCohort(true, true, true, false, 0, true, false)
        }
        BodyCase::PagedSharedIpCatchupFault
        | BodyCase::HomeReturn(_)
        | BodyCase::PagedSharedRange
        | BodyCase::PagedSharedAfterIpDebt
        | BodyCase::PagedSharedAfterIpDebtSg
        | BodyCase::PagedQualifiedRoute => BodyCase::paged_range_cohort(false),
        BodyCase::PagedAutomatic(scenario) => {
            BodyCase::paged_range_cohort(matches!(scenario, AutomaticPaged::Retirement(_)))
        }
        BodyCase::PagedSharedTypedRecovery => {
            BodyCase::PagedWorkerCohort(true, true, false, true, 0, true, false)
        }
        BodyCase::PagedSharedRangeRecovery => {
            BodyCase::PagedWorkerCohort(true, true, true, true, 0, true, true)
        }
        BodyCase::MixedWrite(30 | 32) => BodyCase::MixedWrite(10),
        BodyCase::MixedWrite(33) => BodyCase::MixedWrite(24),
        BodyCase::MixedWrite(34) => BodyCase::MixedWrite(21),
        BodyCase::MixedWrite(31) => BodyCase::MixedWrite(22),
        other => other,
    };
    use crate::ltfs::{
        mkltfs::{MkltfsOptions, mkltfs, reset_ltfs_at},
        volume::LtfsVolume,
    };
    use crate::managed_catalog::drive_ownership::{
        DriveReadOwner, Phase, Record, owner_key, store,
    };
    use crate::scsi::onboarding_test_fixture::{LogicalObject, SimCartridge, SimLibrary};
    use crate::scsi::reservation::fence;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RegistrationFault {
        None,
        LostAuthority,
        CatalogUnavailable,
    }
    use RegistrationFault::{CatalogUnavailable, LostAuthority, None as NoFault};
    let common = matches!(
        case,
        BodyCase::WorkerSingleton(_)
            | BodyCase::PagedWorkerCohort(..)
            | BodyCase::WorkerCopy(..)
            | BodyCase::WorkerLabel(..)
            | BodyCase::CapacitySelection
            | BodyCase::CapacitySwap(..)
            | BodyCase::WorkerConditions
            | BodyCase::WorkerSharedPacked(..)
            | BodyCase::WorkerRename
            | BodyCase::WorkerDeleteRecreate
            | BodyCase::WorkerRange
            | BodyCase::ColdRangeResume(_)
            | BodyCase::PagedGroupCapacity(_)
            | BodyCase::LargeInterrupted
            | BodyCase::DigestRetry
            | BodyCase::ExactShortProof(_, _)
            | BodyCase::MixedFrontier
            | BodyCase::MixedWrite(_)
            | BodyCase::CommonHot
            | BodyCase::CommonDpFull
            | BodyCase::CommonCold
            | BodyCase::CommonLostReply
            | BodyCase::CommonInterrupted
    );
    for (registration_fault, lost_publication, hot, aged_ip, hot_fault, partial_abort, group) in [
        (LostAuthority, false, false, false, false, false, false),
        (CatalogUnavailable, false, false, false, false, false, false),
        (NoFault, false, false, false, false, false, false),
        (NoFault, true, false, false, false, false, false),
        (NoFault, false, true, false, false, false, false),
        (NoFault, false, true, true, false, false, false),
        (NoFault, false, true, false, true, false, false),
        (NoFault, false, false, false, false, true, false),
        (NoFault, false, true, false, false, false, true),
        (NoFault, true, false, false, false, false, true),
    ] {
        #[cfg(feature = "hardware-fault-tests")]
        if case == BodyCase::Performance
            && (registration_fault != NoFault || lost_publication || hot || partial_abort || group)
        {
            continue;
        }
        if common && !(group && hot) {
            continue;
        }
        if matches!(
            case,
            BodyCase::Interrupted(_) | BodyCase::MissingPage | BodyCase::ChangedPage
        ) && (!group || hot)
        {
            continue;
        }
        if case == BodyCase::RangeAbort && !partial_abort {
            continue;
        }
        if matches!(
            case,
            BodyCase::Shared
                | BodyCase::SharedDeferredAdmission
                | BodyCase::SharedDeferredCancel
                | BodyCase::SharedDeferredBody
                | BodyCase::SharedDeferredPublish
                | BodyCase::SharedDeferredCheckpoint(_)
                | BodyCase::SharedDeferredFault(_)
                | BodyCase::SharedPublish
                | BodyCase::SharedLifecycle
                | BodyCase::SharedPadded
                | BodyCase::SharedFailed
                | BodyCase::SharedS4Failed
                | BodyCase::SharedIsolated
                | BodyCase::SharedShortS4
                | BodyCase::SharedUnobserved
                | BodyCase::SharedRecover
                | BodyCase::SharedRecoverObserved
                | BodyCase::SharedRecoverCorrupt
                | BodyCase::SharedMediumChanged
                | BodyCase::SharedPostBodyIsolated
                | BodyCase::SharedHot
                | BodyCase::SharedS4EodChanged
                | BodyCase::SharedS4WriteChanged
                | BodyCase::SharedBodyWriteChanged
                | BodyCase::SharedFakeBodyBarrier
                | BodyCase::SharedFakeS4Barrier
        ) && !(group && hot)
        {
            continue;
        }
        if matches!(
            case,
            BodyCase::PagedManifest
                | BodyCase::ExpandedPagedManifest
                | BodyCase::StagedPagedTakeover
                | BodyCase::PagedRegistrationTakeover
                | BodyCase::PagedBarrierReply
                | BodyCase::PagedUnknownBarrier
                | BodyCase::PagedRegistrationNormal(..)
                | BodyCase::PagedRegistrationLiveStageChange
                | BodyCase::PagedDirectoryVisibility
                | BodyCase::PagedDirectoryPublicRefs
                | BodyCase::PagedDirectoryCheckpoint
                | BodyCase::PagedDirectoryNormalCheckpoint(..)
                | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                | BodyCase::PagedDirectoryColdRecall
                | BodyCase::PagedDirectoryMaterialization
                | BodyCase::LegacyCompanion
                | BodyCase::Frontier
                | BodyCase::FrontierUnpublished
        ) && !(group && hot)
        {
            continue;
        }
        let dp_only_full = matches!(
            case,
            BodyCase::DpOnlyFull | BodyCase::DpOnlyChain | BodyCase::IdleDpFull
        );
        if dp_only_full && !aged_ip {
            continue;
        }
        let file_limit_swap = matches!(case, BodyCase::CapacitySwap(_, true));
        let routing_alternate =
            pair || case == BodyCase::PagedWorkerCohort(true, false, false, false, 0, false, false);
        let (serial, route, pool) = super::tests::fixture_with_drives(
            &c,
            if file_limit_swap { 1 } else { 200_000 },
            routing_alternate,
        )
        .await;
        let namespace = route.route.namespace;
        let drive = format!("DRV-{namespace}");
        let alternate_drive = format!("DRV-ALT-{namespace}");
        let alternate_claim = DeviceClaim {
            node: 1,
            round: 102,
        };
        let library = if routing_alternate {
            SimLibrary::with_serials(&serial, vec![drive.clone(), alternate_drive.clone()], 2, 1)
        } else if home.is_some()
            || matches!(
                automatic,
                Some(AutomaticPaged::NativeShort | AutomaticPaged::S3ShortRetry)
            )
            || matches!(
                case,
                BodyCase::CapacitySwap(..)
                    | BodyCase::PagedDirectoryColdRecall
                    | BodyCase::WorkerSharedPacked(..)
            )
        {
            SimLibrary::with_serials(&serial, vec![drive.clone()], 2, 1)
        } else {
            SimLibrary::new(1, 2, 1)
        };
        let barcode = "D00005L8";
        let alternate_barcode = "D00006L8";
        let alternate = if routing_alternate || matches!(case, BodyCase::CapacitySwap(..)) {
            library
                .insert_cartridge(SimCartridge::blank(alternate_barcode, 8 << 30), 1)
                .unwrap();
            let robot_transport = library.changer();
            let mut robot = crate::changer::commands::MediumChanger::new(&robot_transport);
            let map = robot.load_address_map().unwrap().clone();
            robot
                .move_medium(
                    map.storage_start + 1,
                    map.dt_start + u16::from(routing_alternate),
                )
                .unwrap();
            let other = library.drive_as(usize::from(routing_alternate), 1);
            let tape = crate::tape::commands::TapeDrive::new(&other);
            tape.load().unwrap();
            let uuid = mkltfs(&other, &MkltfsOptions::default()).unwrap();
            let other_key = if routing_alternate {
                alternate_claim
            } else {
                DeviceClaim {
                    node: 1,
                    round: 101,
                }
            }
            .reservation();
            fence(&other, other_key).unwrap();
            let mut other_volume = LtfsVolume::mount(&other).unwrap();
            other_volume.set_reservation_guard(Some(other_key));
            let index = other_volume.verified_committed_index_construct().unwrap();
            let last = other_volume.recovery().dp.last_index.as_ref().unwrap();
            let cart = library.cartridge(alternate_barcode).unwrap();
            let mut xml = Vec::new();
            for object in
                &cart.partitions[1].objects[last.start_block as usize..last.end_block as usize]
            {
                let LogicalObject::Record(bytes) = object else {
                    panic!("unexpected filemark")
                };
                xml.extend_from_slice(bytes);
            }
            drop(other_volume);
            if !routing_alternate {
                tape.unload().unwrap();
                robot
                    .move_medium(map.dt_start, map.storage_start + 1)
                    .unwrap();
            }
            Some((uuid, index, xml))
        } else {
            None
        };

        library
            .insert_cartridge(SimCartridge::blank(barcode, 8 << 30), 0)
            .unwrap();
        if pair || matches!(case, BodyCase::CapacitySwap(..)) {
            let robot_transport = library.changer();
            let mut robot = crate::changer::commands::MediumChanger::new(&robot_transport);
            let map = robot.load_address_map().unwrap().clone();
            robot.move_medium(map.storage_start, map.dt_start).unwrap();
            crate::tape::commands::TapeDrive::new(&library.drive_as(0, 1))
                .load()
                .unwrap();
        } else {
            library.load_into_drive(barcode, 0).unwrap();
        }
        let device = if matches!(
            case,
            BodyCase::WorkerSingleton(_)
                | BodyCase::PagedWorkerCohort(..)
                | BodyCase::WorkerCopy(..)
                | BodyCase::WorkerLabel(..)
                | BodyCase::WorkerConditions
                | BodyCase::WorkerSharedPacked(..)
                | BodyCase::WorkerRename
                | BodyCase::WorkerDeleteRecreate
                | BodyCase::SharedLifecycle
                | BodyCase::SharedDeferredPublish
                | BodyCase::SharedDeferredCheckpoint(_)
                | BodyCase::CapacitySwap(..)
                | BodyCase::WorkerRange
                | BodyCase::ColdRangeResume(_)
        ) {
            library.drive_as(0, 1)
        } else {
            library.drive(0)
        };
        let device = if sg_epoch {
            device.fixture_sg_epoch()
        } else {
            device
        };
        let paged_get_permission = crate::daemon::permission::Permission::default();
        if matches!(
            case,
            BodyCase::PagedDirectoryPublicRefs
                | BodyCase::PagedDirectoryCheckpoint
                | BodyCase::PagedDirectoryNormalCheckpoint(..)
                | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                | BodyCase::PagedDirectoryColdRecall
        ) {
            assert!(paged_get_permission.renew(
                101,
                crate::daemon::permission::Phase::Execution,
                std::time::Instant::now() + std::time::Duration::from_secs(120),
            ));
            device.fixture_set_execution_guard(Some((
                101,
                &paged_get_permission as *const _ as usize,
            )));
        } else {
            device.fixture_set_execution_guard(Some((101, 42)));
        }
        let options = match case {
            BodyCase::WorkerLabel(_, block_size) => MkltfsOptions {
                block_size,
                ..MkltfsOptions::default()
            },
            _ => MkltfsOptions::default(),
        };
        #[cfg(feature = "hardware-fault-tests")]
        let options = match case {
            BodyCase::Adaptive => MkltfsOptions {
                volume_uuid: Some(Uuid::parse_str("00000000-0000-4000-8000-000000000277").unwrap()),
                ..options
            },
            BodyCase::Mixed => MkltfsOptions {
                volume_uuid: Some(Uuid::parse_str("00000000-0000-4000-8000-000000000279").unwrap()),
                ..options
            },
            BodyCase::Performance => MkltfsOptions {
                volume_uuid: Some(Uuid::parse_str("00000000-0000-4000-8000-000000000284").unwrap()),
                ..options
            },
            _ => options,
        };
        let volume_id = mkltfs(&device, &options).unwrap();
        if aged_ip || case == BodyCase::CommonDpFull {
            reset_ltfs_at(
                &device,
                &MkltfsOptions {
                    volume_uuid: Some(volume_id),
                    quick: true,
                    ..Default::default()
                },
                "2020-01-01T00:00:00.000000000Z",
                false,
            )
            .unwrap();
        }
        let mut owner = DriveReadOwner {
            drive: drive.clone(),
            claim: DeviceClaim {
                node: 1,
                round: 101,
            },
            volume: volume_id,
        };
        let mut reservation = owner.claim.reservation();
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let base = volume.verified_committed_index_construct().unwrap();
        let last = volume.recovery().dp.last_index.as_ref().unwrap();
        let cartridge = library.cartridge(barcode).unwrap();
        let mut xml = Vec::new();
        for object in
            &cartridge.partitions[1].objects[last.start_block as usize..last.end_block as usize]
        {
            let LogicalObject::Record(bytes) = object else {
                panic!("unexpected filemark in index")
            };
            xml.extend_from_slice(bytes);
        }
        assert_eq!(<[u8; 32]>::from(Sha256::digest(&xml)), base.sha256);
        let root = std::env::temp_dir().join(format!("deferred-execution-{namespace}"));
        std::fs::create_dir(&root).unwrap();
        let expected = ExpectedIndex {
            volume_uuid: volume_id,
            generation: base.generation,
            location: base.location,
            sha256: base.sha256,
        };
        let path = root.join("index.sqlite");
        ImportSpool::build(&xml[..], &path, expected).unwrap();
        let spool = ImportSpool::open(&path, expected).unwrap();
        let proof = TapeImportSource {
            identity: spool.identity().clone(),
            files: 0,
            paths: spool.candidate_stats().entries,
        };
        let import = start_target(&c, &serial, route, pool.id, 100, barcode, ("/", true)).await;
        project(&c, &import, 100, &spool, &proof).await;
        c.finish_tape_import(&import, 100, &proof).await.unwrap();
        if let Some((uuid, index, xml)) = &alternate {
            let expected = ExpectedIndex {
                volume_uuid: *uuid,
                generation: index.generation,
                location: index.location,
                sha256: index.sha256,
            };
            let path = root.join("alternate.sqlite");
            ImportSpool::build(&xml[..], &path, expected).unwrap();
            let spool = ImportSpool::open(&path, expected).unwrap();
            let proof = TapeImportSource {
                identity: spool.identity().clone(),
                files: 0,
                paths: spool.candidate_stats().entries,
            };
            let import = start_target(
                &c,
                &serial,
                route,
                pool.id,
                100,
                alternate_barcode,
                ("/", true),
            )
            .await;
            project(&c, &import, 100, &spool, &proof).await;
            c.finish_tape_import(&import, 100, &proof).await.unwrap();
        }
        let tr = c.db.create_trx().unwrap();
        let mut devices = vec![serial.clone(), drive.clone()];
        let alternate_owner = routing_alternate.then(|| DriveReadOwner {
            drive: alternate_drive.clone(),
            claim: alternate_claim,
            volume: alternate.as_ref().unwrap().0,
        });
        if let Some(other) = &alternate_owner {
            devices.push(other.drive.clone());
        }
        devices.sort();
        crate::managed_catalog::control::management::handoff::drive::publish_native_activation_at(
            &tr, namespace, &serial, &devices,
        )
        .unwrap();
        let mut active = routing::encode_active(route);
        active[0] = routing::DRIVE_ROUTE_VERSION;
        tr.set(&routing::active_key(&serial), &active);
        store(
            &tr,
            &owner_key(namespace, &serial, &drive),
            Record {
                claim: owner.claim,
                phase: Phase::Reading { volume: volume_id },
                densities: if matches!(
                    case,
                    BodyCase::WorkerSingleton(_)
                        | BodyCase::PagedWorkerCohort(..)
                        | BodyCase::WorkerCopy(..)
                        | BodyCase::WorkerLabel(..)
                        | BodyCase::WorkerConditions
                        | BodyCase::WorkerSharedPacked(..)
                        | BodyCase::WorkerRename
                        | BodyCase::WorkerDeleteRecreate
                        | BodyCase::SharedLifecycle
                        | BodyCase::SharedDeferredPublish
                        | BodyCase::SharedDeferredCheckpoint(_)
                        | BodyCase::CapacitySwap(..)
                        | BodyCase::WorkerRange
                ) {
                    crate::tape::recall_density(0x5e)
                } else {
                    1
                },
                write_densities: if matches!(
                    case,
                    BodyCase::WorkerSingleton(_)
                        | BodyCase::PagedWorkerCohort(..)
                        | BodyCase::WorkerCopy(..)
                        | BodyCase::WorkerLabel(..)
                        | BodyCase::WorkerConditions
                        | BodyCase::WorkerSharedPacked(..)
                        | BodyCase::WorkerRename
                        | BodyCase::WorkerDeleteRecreate
                        | BodyCase::SharedLifecycle
                        | BodyCase::SharedDeferredPublish
                        | BodyCase::SharedDeferredCheckpoint(_)
                        | BodyCase::CapacitySwap(..)
                        | BodyCase::WorkerRange
                ) {
                    crate::tape::recall_density(0x5e)
                } else {
                    1
                },
                write_after_unix_ms: None,
                recall_mount: None,
                identity_wait: false,
            },
        )
        .unwrap();
        if let Some(other) = &alternate_owner {
            store(
                &tr,
                &owner_key(namespace, &serial, &other.drive),
                Record {
                    claim: other.claim,
                    phase: Phase::Reading {
                        volume: other.volume,
                    },
                    densities: crate::tape::recall_density(0x5e),
                    write_densities: crate::tape::recall_density(0x5e),
                    write_after_unix_ms: None,
                    recall_mount: None,
                    identity_wait: false,
                },
            )
            .unwrap();
        }
        tr.commit().await.unwrap();
        let mut epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
        // Tail evidence survives retries but never crosses writer or head.
        let eod = volume.append_position();
        let head = crate::managed_catalog::ActiveIndexIdentity::from(base);
        c.confirm_recovered_writer(&serial, route, epoch, head, eod)
            .await
            .unwrap();
        c.verify_append_tail(&serial, route, epoch, head, eod)
            .await
            .unwrap();
        let mut other = head;
        other.sha256[0] ^= 1;
        assert!(
            c.verify_append_tail(&serial, route, epoch, other, eod)
                .await
                .is_err()
        );
        assert!(
            c.verify_append_tail(&serial, route, epoch, head, eod + 1)
                .await
                .is_err()
        );
        assert!(
            c.verify_append_tail(&serial, route, epoch + 1, head, eod)
                .await
                .is_err()
        );
        assert!(
            c.record_drive_write_space(&serial, route, epoch, head, 8 << 30, Confirmed(eod + 1))
                .await
                .is_err()
        );
        for _ in 0..2 {
            c.record_drive_write_space(&serial, route, epoch, head, 8 << 30, Confirmed(eod))
                .await
                .unwrap();
        }
        c.verify_append_tail(&serial, route, epoch, head, eod)
            .await
            .unwrap();
        if let BodyCase::ColdRangeResume(cold_case) = case {
            use crate::managed_catalog::OriginalRangePart;
            use crate::scsi::cdb::opcode;
            use crate::scsi::reservation::{FenceOutcome, fence_expected};
            let span = 2 << 20;
            let mut data = vec![0x53; span];
            data.extend(vec![0x92; span]);
            let spec = ActiveUploadSpec {
                pool_id: pool.id,
                path: b"/cold-range".to_vec(),
                operation_id: Uuid::new_v4(),
                expected_version: None,
                size: data.len() as u64,
                digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
            };
            let intent = c
                .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                .await
                .unwrap();
            let parts = vec![
                OriginalRangePart {
                    start: 0,
                    end: span as u64,
                    digest: Sha256::digest(&data[..span]).into(),
                },
                OriginalRangePart {
                    start: span as u64,
                    end: data.len() as u64,
                    digest: Sha256::digest(&data[span..]).into(),
                },
            ];
            c.remember_range_plan(route, &intent.request(), &parts)
                .await
                .unwrap();
            let (start, lane) = volume.first_deferred_body_start().unwrap();
            let admission = BodyAppendAdmission::new_ordered_deferred_group(
                route,
                Uuid::new_v4(),
                &start,
                &intent,
                0,
                true,
            )
            .unwrap();
            c.reserve_active_deferred_group(std::slice::from_ref(&admission))
                .await
                .unwrap();
            let prefix = match cold_case {
                ColdRangeCase::Complete => data.len(),
                ColdRangeCase::Partial => span + volume.block_size() as usize,
                _ => span,
            };
            let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
                &data[..prefix],
                spec.size,
                spec.digest,
            )
            .unwrap();
            let result = c.append_group_member(
                &mut volume,
                std::slice::from_ref(&admission),
                &mut reader,
                None,
                0,
            );
            if cold_case == ColdRangeCase::Complete {
                result.unwrap();
                reader.finish().unwrap();
            } else {
                assert!(result.is_err());
                assert!(reader.finish().is_err());
            }
            drop(lane);
            drop(volume);
            let prior = library.cartridge(barcode).unwrap();
            let prior_records = prior.partitions[1].objects[eod as usize..].to_vec();
            assert_eq!(
                prior_records.len(),
                prefix / crate::tape::commands::BATCH_RECORD_BYTES
            );
            // Old process has ended, but no device power cycle or inferred
            // barrier. A distinct initiator actually aborts the previous PR.
            let terminated = owner.claim.reservation();
            owner.claim = DeviceClaim {
                node: 2,
                round: 102,
            };
            let next_device = library.drive_as(0, 2);
            let next_key = owner.claim.reservation();
            next_device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
            let outcome = fence_expected(&next_device, next_key, Some(terminated)).unwrap();
            assert!(matches!(outcome, FenceOutcome::Fenced { before, after }
                if before.holder.is_some_and(|(holder, _)| holder == terminated.0)
                && after.holder.is_some_and(|(holder, _)| holder == next_key.0)));
            let tr = c.db.create_trx().unwrap();
            store(
                &tr,
                &owner_key(namespace, &serial, &drive),
                Record {
                    claim: owner.claim,
                    phase: Phase::Reading { volume: volume_id },
                    densities: crate::tape::recall_density(0x5e),
                    write_densities: crate::tape::recall_density(0x5e),
                    write_after_unix_ms: None,
                    recall_mount: None,
                    identity_wait: false,
                },
            )
            .unwrap();
            tr.commit().await.unwrap();
            if cold_case == ColdRangeCase::Partial {
                let epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = next_device.command_log().len();
                assert!(
                    c.recover_range_prefix(&intent, route, epoch, &owner, terminated, &next_device)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(matches!(
                    c.checkpoint_published_deferred_body(
                        &intent,
                        route,
                        epoch,
                        next_key,
                        &next_device
                    )
                    .await,
                    Err(crate::error::TapeError::RecoveryRestricted { .. })
                ));
                assert!(
                    !next_device.command_log()[before..]
                        .iter()
                        .any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6))
                );
                assert_eq!(
                    c.active_file_attempt(&intent.request(), route)
                        .await
                        .unwrap(),
                    Some(intent)
                );
            } else if cold_case == ColdRangeCase::Barrier {
                use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                let epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                next_device.inject(Fault {
                    opcode: opcode::WRITE_FILEMARKS_6,
                    action: FaultAction::HostError(7),
                    after: 0,
                    remaining: 1,
                });
                let before = next_device.command_log().len();
                assert!(
                    c.recover_range_prefix(&intent, route, epoch, &owner, terminated, &next_device)
                        .await
                        .is_err()
                );
                assert!(
                    c.range_resume_target(route, &intent.request())
                        .await
                        .unwrap()
                        .is_none()
                );
                assert_eq!(
                    c.active_file_attempt(&intent.request(), route)
                        .await
                        .unwrap(),
                    Some(intent)
                );
                assert!(!next_device.command_log()[before..].contains(&opcode::WRITE_6));
            } else if cold_case == ColdRangeCase::Complete {
                let epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = next_device.command_log().len();
                assert!(
                    c.recover_range_prefix(&intent, route, epoch, &owner, terminated, &next_device)
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(!next_device.command_log()[before..].contains(&opcode::WRITE_6));
                assert_eq!(
                    next_device.command_log()[before..]
                        .iter()
                        .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                        .count(),
                    1
                );
                assert!(
                    c.active_upload_result(&intent.request(), route)
                        .await
                        .unwrap()
                        .is_none()
                );
                Box::pin(c.checkpoint_published_deferred_body(
                    &intent,
                    route,
                    epoch,
                    next_key,
                    &next_device,
                ))
                .await
                .unwrap();
                assert_eq!(
                    c.active_upload_result(&intent.request(), route)
                        .await
                        .unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
                let mounted = LtfsVolume::mount(&next_device).unwrap();
                let mut actual = Vec::new();
                mounted
                    .read_file_to_writer("/cold-range", &mut actual)
                    .unwrap();
                assert_eq!(actual, data);
            } else {
                let epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = next_device.command_log();
                assert!(
                    c.recover_range_prefix(
                        &intent,
                        route,
                        epoch,
                        &owner,
                        DeviceClaim { node: 1, round: 99 }.reservation(),
                        &next_device,
                    )
                    .await
                    .unwrap()
                    .is_none()
                );
                assert_eq!(next_device.command_log(), before);
                Box::pin(crate::daemon::drive::fixture_http_cold_range_resume(
                    crate::daemon::executor::DeviceCatalog {
                        catalog: std::sync::Arc::new(c),
                        serial: serial.clone(),
                        route,
                        storage: Default::default(),
                    },
                    owner,
                    terminated,
                    intent,
                    pool.id,
                    crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
                    library.clone(),
                    parts,
                    &data,
                    eod,
                ))
                .await;
                let cartridge = library.cartridge(barcode).unwrap();
                assert_eq!(
                    &cartridge.partitions[1].objects
                        [eod as usize..eod as usize + prior_records.len()],
                    prior_records.as_slice()
                );
            }
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if let BodyCase::PagedGroupCapacity(total) = case {
            use crate::managed_catalog::{ActiveUploadProgress, BodyAppendAdmission};
            // Synthetic declarations only. The v9 reservation must reject a
            // single extra physical record before claiming any original.
            c.record_drive_write_space(&serial, route, epoch, head, 128 << 30, Confirmed(eod))
                .await
                .unwrap();
            let start = volume.body_append_start().unwrap();
            let before = device.command_log();
            for bytes in [(64_u64 << 30) + 524_288, total] {
                let mut cursor = start.clone();
                let batch = Uuid::new_v4();
                let mut members = Vec::new();
                for index in 0..17 {
                    let spec = ActiveUploadSpec {
                        pool_id: pool.id,
                        path: format!("/capacity-{index}").into_bytes(),
                        operation_id: Uuid::new_v4(),
                        expected_version: None,
                        size: if index == 16 {
                            bytes - (48 << 30)
                        } else {
                            3 << 30
                        },
                        digest: ContentDigest::Sha256([index; 32]),
                    };
                    let intent = c
                        .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                        .await
                        .unwrap();
                    let member = BodyAppendAdmission::new_deferred_paged_visibility_group(
                        route, batch, &cursor, &intent,
                    )
                    .unwrap();
                    cursor.block = member.end_block();
                    members.push(member);
                }
                let reserved = c.reserve_active_deferred_group(&members).await;
                let expected = if bytes > (64 << 30) {
                    assert!(matches!(reserved, Err(CatalogError::Invalid(_))));
                    ActiveUploadProgress::Ready
                } else {
                    reserved.unwrap();
                    ActiveUploadProgress::Pending
                };
                for member in &members {
                    let request = member.original().request();
                    assert_eq!(
                        c.active_upload_progress(&request, route).await.unwrap(),
                        expected
                    );
                    assert_eq!(c.active_upload_result(&request, route).await.unwrap(), None);
                }
                let root_path = pool_catalog_path(pool.id, b"/").unwrap();
                let listed = c
                    .list_active_children_for_route(&serial, &root_path, None, 100, route)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(listed.items.is_empty());
                assert_eq!(device.command_log(), before);
            }
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if matches!(case, BodyCase::LargeInterrupted | BodyCase::DigestRetry) {
            use crate::scsi::cdb::opcode;
            let length = (64u64 << 30) + 524_288;
            let prefix_bytes = 65u64 << 20;
            c.record_drive_write_space(&serial, route, epoch, head, 128 << 30, Confirmed(eod))
                .await
                .unwrap();
            let spec = ActiveUploadSpec {
                pool_id: pool.id,
                path: b"/large-interrupted".to_vec(),
                operation_id: Uuid::new_v4(),
                expected_version: None,
                size: length,
                digest: ContentDigest::Sha256([0xa5; 32]),
            };
            let intent = c
                .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                .await
                .unwrap();
            let admission = BodyAppendAdmission::new_deferred_group(
                route,
                Uuid::new_v4(),
                &volume.body_append_start().unwrap(),
                &intent,
            )
            .unwrap();
            c.reserve_active_deferred_group(std::slice::from_ref(&admission))
                .await
                .unwrap();
            if case == BodyCase::DigestRetry {
                let before = device.command_log();
                c.fixture_retry_large_range_page(&admission).await.unwrap();
                assert_eq!(device.command_log(), before);
                assert!(
                    c.active_upload_result(&intent.request(), route)
                        .await
                        .unwrap()
                        .is_none()
                );
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            let input = std::io::Read::take(std::io::repeat(0x73), prefix_bytes);
            let mut reader =
                crate::managed_catalog::DeferredUploadDigests::new(input, length, spec.digest)
                    .unwrap();
            assert!(
                c.append_group_member(
                    &mut volume,
                    std::slice::from_ref(&admission),
                    &mut reader,
                    None,
                    0
                )
                .is_err()
            );
            assert!(reader.finish().is_err());
            assert!(
                c.active_upload_result(&intent.request(), route)
                    .await
                    .unwrap()
                    .is_none()
            );
            let records = prefix_bytes / u64::from(volume.block_size());
            drop(volume);
            // Model an unknown WRITE outcome with a physically retained prefix,
            // without inventing a successful persistence barrier.
            library.with_cartridge_mut(barcode, |tape| {
                let dp = &mut tape.partitions[1];
                assert_eq!(dp.objects.len() as u64, eod + records);
                dp.flushed = dp.objects.len();
            });
            library.reset_drive(0);
            owner.claim.round += 1;
            let tr = c.db.create_trx().unwrap();
            store(
                &tr,
                &owner_key(namespace, &serial, &drive),
                Record {
                    claim: owner.claim,
                    phase: Phase::Reading { volume: volume_id },
                    densities: 1,
                    write_densities: 1,
                    write_after_unix_ms: None,
                    recall_mount: None,
                    identity_wait: false,
                },
            )
            .unwrap();
            tr.commit().await.unwrap();
            let key = owner.claim.reservation();
            device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
            fence(&device, key).unwrap();
            let next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
            let before = device.command_log().len();
            let recover = || {
                Box::pin(c.checkpoint_published_deferred_body(&intent, route, next, key, &device))
            };
            let error = recover().await.unwrap_err();
            assert!(
                matches!(error, crate::error::TapeError::RecoveryRestricted { ref reason } if reason.contains(&format!("分段证明匹配 {prefix_bytes} 字节"))),
                "{error:?}"
            );
            let first_page = admission.fixture_segment_key(0, 0);
            let tr = c.db.create_trx().unwrap();
            let saved = tr.get(&first_page, false).await.unwrap().unwrap();
            tr.clear(&first_page);
            tr.commit().await.unwrap();
            assert!(matches!(
                recover().await,
                Err(crate::error::TapeError::Catalog(_))
            ));
            let tr = c.db.create_trx().unwrap();
            tr.set(&first_page, &saved);
            tr.commit().await.unwrap();
            assert!(recover().await.is_err());
            assert!(
                !device.command_log()[before..]
                    .iter()
                    .any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6))
            );
            assert!(
                c.active_upload_result(&intent.request(), route)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                c.pending_deferred_body(&serial, route, next, volume_id, key)
                    .await
                    .unwrap()
                    .is_some()
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if case == BodyCase::CapacitySelection {
            assert!(
                c.loaded_write_candidate(&serial, route, &drive, &pool)
                    .await
                    .unwrap()
                    .is_some()
            );
            c.record_drive_write_space(&serial, route, epoch, head, 0, Confirmed(eod))
                .await
                .unwrap();
            assert!(
                c.loaded_write_candidate(&serial, route, &drive, &pool)
                    .await
                    .unwrap()
                    .is_none()
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if let Some((size, fault)) = match case {
            BodyCase::ExactShortProof(size, fault) => Some((size, fault)),
            BodyCase::CapacitySwap(..) => Some((512 << 10, None)),
            _ => None,
        } {
            use crate::managed_catalog::{
                BodyAppendAdmission, DeferredManifestFormat, DeferredUploadDigests,
                PreparedDeferredMember, prepare_active_file,
            };
            use crate::scsi::{
                cdb::opcode,
                onboarding_test_fixture::{Fault, FaultAction},
            };
            if matches!(case, BodyCase::CapacitySwap(..)) {
                c.record_drive_write_space(
                    &serial,
                    route,
                    epoch,
                    head,
                    2 * size as u64,
                    Confirmed(eod),
                )
                .await
                .unwrap();
            }
            let data = vec![0x67; size];
            let spec = ActiveUploadSpec {
                pool_id: pool.id,
                path: b"/exact-short".to_vec(),
                operation_id: Uuid::new_v4(),
                expected_version: None,
                size: size as u64,
                digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
            };
            let intent = c
                .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                .await
                .unwrap();
            let previous = volume.index().clone();
            volume.set_hash_policy(crate::ltfs::volume::HashPolicy {
                md5: true,
                sha256: true,
            });
            let (start, _lane) = volume.first_deferred_body_start().unwrap();
            let admission = if matches!(case, BodyCase::CapacitySwap(..)) {
                BodyAppendAdmission::new_ordered_deferred_group(
                    route,
                    Uuid::new_v4(),
                    &start,
                    &intent,
                    0,
                    true,
                )
            } else {
                BodyAppendAdmission::new_deferred_group(route, Uuid::new_v4(), &start, &intent)
            }
            .unwrap();
            let admissions = [admission];
            let admission = &admissions[0];
            c.reserve_active_deferred_group(&admissions).await.unwrap();
            if matches!(case, BodyCase::CapacitySwap(..)) && !file_limit_swap {
                let candidate = c
                    .loaded_write_candidate(&serial, route, &drive, &pool)
                    .await
                    .unwrap()
                    .expect("same-writer open Frontier can still queue");
                assert!(candidate.pending);
                assert_eq!(candidate.remaining, Some(size as u64));
            }
            let mut reader =
                DeferredUploadDigests::new(data.as_slice(), spec.size, spec.digest).unwrap();
            let before = device.command_log().len();
            if fault == Some(opcode::WRITE_6) {
                device.inject(Fault {
                    opcode: opcode::WRITE_6,
                    action: FaultAction::GoodShort(1),
                    after: 0,
                    remaining: 1,
                });
            }
            let appended = c.append_group_member(&mut volume, &admissions, &mut reader, None, 8);
            if fault == Some(opcode::WRITE_6) {
                assert!(appended.is_err());
                assert!(!volume.writable());
            } else {
                appended.unwrap();
                let path = intent.ltfs_path().unwrap();
                let prepared = prepare_active_file(&volume, &path, &intent).unwrap();
                let written = admission
                    .require_written(&volume, &path, &prepared.receipt)
                    .unwrap();
                let member = PreparedDeferredMember::capture(
                    written,
                    &volume,
                    &previous,
                    reader.finish().unwrap(),
                )
                .unwrap();
                if fault == Some(opcode::WRITE_FILEMARKS_6) {
                    device.inject(Fault {
                        opcode: opcode::WRITE_FILEMARKS_6,
                        action: FaultAction::HostError(7),
                        after: 0,
                        remaining: 1,
                    });
                }
                let registered = c
                    .register_deferred_group_with_manifest(
                        &mut volume,
                        &[member],
                        if matches!(case, BodyCase::CapacitySwap(..)) {
                            DeferredManifestFormat::Frontier
                        } else {
                            DeferredManifestFormat::Legacy
                        },
                    )
                    .await;
                if fault.is_some() {
                    assert!(registered.is_err());
                    assert!(!volume.writable());
                } else {
                    registered.unwrap();
                    use crate::tape::commands::BATCH_RECORD_BYTES;
                    let cart = library.cartridge(barcode).unwrap();
                    let exact: Vec<_> = data
                        .chunks(BATCH_RECORD_BYTES)
                        .map(|part| LogicalObject::Record(part.to_vec()))
                        .collect();
                    assert_eq!(
                        &cart.partitions[1].objects[start.block as usize..],
                        exact.as_slice()
                    );
                    assert_eq!(
                        device.command_log()[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                            .count(),
                        usize::from(size != 0)
                    );
                    assert_eq!(
                        device.command_log()[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_6)
                            .count(),
                        exact.len()
                    );
                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        base.into()
                    );
                    if file_limit_swap {
                        let tr = c.db.create_trx().unwrap();
                        assert_eq!(
                            reservation::occupied_file_count_at(&tr, namespace, &serial, volume_id)
                                .await
                                .unwrap(),
                            1
                        );
                        assert!(
                            volume_write_binding::capacity_rotation_required_at(
                                &tr,
                                namespace,
                                &serial,
                                pool.id,
                                volume_id,
                                size as u64
                            )
                            .await
                            .unwrap()
                        );
                    }
                    assert_eq!(
                        c.publish_deferred_group(&intent).await.unwrap(),
                        vec![PublishOutcome::Applied(1)]
                    );
                    assert_eq!(
                        c.publish_deferred_group(&intent).await.unwrap(),
                        vec![PublishOutcome::AlreadyApplied(1)]
                    );
                    if matches!(case, BodyCase::CapacitySwap(..)) && !file_limit_swap {
                        // The initial debit alone still leaves a candidate.
                        // A later closing-space measurement can only lower
                        // that budget under the exact published frontier.
                        assert!(
                            c.loaded_write_candidate(&serial, route, &drive, &pool)
                                .await
                                .unwrap()
                                .is_some()
                        );
                        let prior = c
                            .published_deferred_group(&intent, route, epoch, reservation)
                            .await
                            .unwrap();
                        volume.next_deferred_body_start(&prior).unwrap();
                        c.reduce_deferred_write_space(&prior, route, epoch, 0)
                            .await
                            .unwrap();
                    }
                    drop(volume);
                    if let BodyCase::CapacitySwap(fault, _) = case {
                        drop(_lane);
                        use crate::managed_catalog::{
                            RecallCandidate, RecallCandidateKind, RecallPhase, RecallRequest,
                            WriteRecall,
                        };
                        use crate::scsi::transport::ScsiTransport;
                        use std::time::Duration;
                        let target = alternate.as_ref().unwrap().0;
                        let changer = DeviceClaim {
                            node: 2,
                            round: 102,
                        };
                        c.fence_test_changer(&serial, route, changer).await.unwrap();
                        // Older persisted writer records retain the verified
                        // debit without the separate per-volume observation.
                        let tr = c.db.create_trx().unwrap();
                        volume_write_binding::clear_capacity_observation_at(&tr, volume_id);
                        tr.commit().await.unwrap();
                        let request = RecallRequest {
                            id: Uuid::new_v4(),
                            pool: pool.id,
                            volume: target,
                            timeout: Duration::from_secs(30),
                            yield_after: None,
                            write: Some(WriteRecall {
                                avoid_node: None,
                                resume: None,
                                member: None,
                                upload: Some(Uuid::new_v4()),
                                node_epoch: None,
                                rotate_writer: true,
                                capacity_required: Some(size as u64),
                            }),
                        };
                        assert!(
                            c.loaded_write_candidate(&serial, route, &drive, &pool)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        let recall = c
                            .request_drive_recall(&serial, route, &request, &[&drive])
                            .await
                            .unwrap()
                            .unwrap();
                        let robot_device = library.changer();
                        let mut robot = crate::changer::commands::MediumChanger::new(&robot_device);
                        let map = robot.load_address_map().unwrap().clone();
                        let mounted = [barcode];
                        let names = [drive.clone()];
                        let (plan, _) = c
                            .select_recall_plan(
                                &serial,
                                route,
                                &recall,
                                RecallCandidate {
                                    map: &map,
                                    drive: &drive,
                                    density: crate::tape::recall_density(0x5e),
                                    source: map.storage_start + 1,
                                    destination: map.dt_start,
                                    loaded: Some((
                                        barcode,
                                        map.storage_start,
                                        device.element_media_identity(map.dt_start),
                                    )),
                                    mounted: &mounted,
                                    other_drives: &names,
                                    allow_writer: true,
                                    kind: RecallCandidateKind::Load,
                                },
                            )
                            .await
                            .unwrap()
                            .expect("capacity exhausted writer should be eligible");
                        assert!(
                            c.advance_drive_recall(
                                &serial,
                                route,
                                changer,
                                &recall,
                                &RecallPhase::Offered { plan: plan.clone() }
                            )
                            .await
                            .unwrap()
                        );
                        let offered = c
                            .pending_drive_recall(&serial, route)
                            .await
                            .unwrap()
                            .unwrap();
                        assert!(
                            c.start_recall_unthreading(
                                &serial,
                                route,
                                owner.claim,
                                &offered,
                                &RecallPhase::Unthreading { plan: plan.clone() },
                                Some(head)
                            )
                            .await
                            .is_err()
                        );
                        let trace = device.fixture_command_log_handle();
                        let before = trace.lock().unwrap().len();
                        if let Some(opcode) = fault {
                            device.inject(Fault {
                                opcode,
                                action: FaultAction::HostError(7),
                                after: 0,
                                remaining: 1,
                            });
                        }
                        let c = std::sync::Arc::new(c);
                        let result =
                            Box::pin(crate::daemon::drive::fixture_capacity_recall_worker(
                                crate::daemon::executor::DeviceCatalog {
                                    catalog: c.clone(),
                                    serial: serial.clone(),
                                    route,
                                    storage: Default::default(),
                                },
                                owner.clone(),
                                epoch,
                                crate::daemon::file_service::FileService::new(root.join("spool"))
                                    .unwrap(),
                                device,
                            ))
                            .await;
                        let commands = trace.lock().unwrap().clone();
                        let observed = c
                            .pending_drive_recall(&serial, route)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                        if fault == Some(opcode::LOAD_UNLOAD) {
                            assert!(result.is_err());
                            assert!(
                                matches!(&observed.phase, RecallPhase::Unthreading { plan: retained } if retained == &plan)
                            );
                            assert_eq!(observed.id, offered.id);
                            assert!(observed.unload_rejection.is_none());
                            assert_eq!(
                                commands[before..]
                                    .iter()
                                    .filter(|&&op| op == opcode::LOAD_UNLOAD)
                                    .count(),
                                1
                            );
                            let final_index = c
                                .observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap();
                            assert!(final_index.generation > head.generation);
                            assert!(!final_index.incremental);
                            let returning = RecallPhase::Returning {
                                plan: plan.clone(),
                                changer,
                            };
                            assert!(
                                !c.advance_drive_recall(
                                    &serial, route, changer, &observed, &returning
                                )
                                .await
                                .unwrap_or(false)
                            );
                            assert_eq!(
                                c.pending_drive_recall(&serial, route).await.unwrap(),
                                Some(observed)
                            );
                        } else if fault.is_some() {
                            assert!(result.is_err());
                            assert_eq!(observed, offered);
                            assert!(!commands[before..].contains(&opcode::LOAD_UNLOAD));
                            if fault == Some(opcode::WRITE_6) {
                                assert_eq!(
                                    c.observed_active_volume_index(&serial, volume_id)
                                        .await
                                        .unwrap(),
                                    head
                                );
                            }
                            let tr = c.db.create_trx().unwrap();
                            assert!(
                                volume_write_binding::require_settled_eviction(
                                    &tr, &serial, volume_id, head
                                )
                                .await
                                .is_err()
                            );
                        } else {
                            result.unwrap();
                            assert!(matches!(observed.phase, RecallPhase::Unthreaded { .. }));
                            let final_index = c
                                .observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap();
                            assert!(final_index.generation > head.generation);
                            let unload = commands[before..]
                                .iter()
                                .position(|op| *op == opcode::LOAD_UNLOAD)
                                .unwrap()
                                + before;
                            assert!(!commands[unload + 1..].contains(&opcode::WRITE_6));
                            assert!(commands[before..unload].contains(&opcode::WRITE_6));
                            assert!(commands[before..unload].contains(&opcode::WRITE_ATTRIBUTE));
                            assert!(!final_index.incremental);
                            let cart = library.cartridge(barcode).unwrap();
                            assert_eq!(
                                &cart.partitions[1].objects
                                    [start.block as usize..start.block as usize + exact.len()],
                                exact.as_slice(),
                            );
                            for partition in [0, 1] {
                                let (_, bytes) = cart.mam.get(&(partition, 0x080c)).unwrap();
                                let vci =
                                    crate::ltfs::mam::VolumeCoherencyInfo::decode(bytes).unwrap();
                                assert_eq!(
                                    (vci.volume_uuid, vci.generation),
                                    (volume_id, final_index.generation)
                                );
                                assert!(crate::ltfs::mam::vcr_matches(
                                    &vci.vcr,
                                    &cart.vcr.to_be_bytes()
                                ));
                            }

                            let tr = c.db.create_trx().unwrap();
                            assert!(
                                active_volume::deferred_ip_debt_at(&tr, volume_id)
                                    .await
                                    .unwrap()
                                    .is_none()
                            );
                            volume_write_binding::require_settled_eviction(
                                &tr,
                                &serial,
                                volume_id,
                                final_index,
                            )
                            .await
                            .unwrap();
                            let returning = RecallPhase::Returning {
                                plan: plan.clone(),
                                changer,
                            };
                            assert!(
                                c.advance_drive_recall(
                                    &serial, route, changer, &observed, &returning
                                )
                                .await
                                .unwrap()
                            );
                            robot.move_medium(map.dt_start, map.storage_start).unwrap();
                            let returned = c
                                .pending_drive_recall(&serial, route)
                                .await
                                .unwrap()
                                .unwrap();
                            assert!(
                                c.advance_drive_recall(
                                    &serial,
                                    route,
                                    changer,
                                    &returned,
                                    &RecallPhase::Accepted { plan: plan.clone() }
                                )
                                .await
                                .unwrap()
                            );
                            assert!(
                                c.appendable_pool_volumes(
                                    &serial,
                                    route,
                                    &pool,
                                    None,
                                    None,
                                    size as u64
                                )
                                .await
                                .unwrap()
                                .items
                                .iter()
                                .all(|(volume, _)| *volume != volume_id)
                            );
                            assert_eq!(library.loaded_barcode(0), None);
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    let recovered = c
                        .checkpoint_published_deferred_body(
                            &intent,
                            route,
                            epoch,
                            reservation,
                            &device,
                        )
                        .await
                        .unwrap();
                    assert_eq!(recovered.generation, base.generation + 1);
                    let cart = library.cartridge(barcode).unwrap();
                    assert_eq!(
                        &cart.partitions[1].objects
                            [start.block as usize..start.block as usize + exact.len()],
                        exact.as_slice()
                    );
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
            }
            assert!(c.publish_deferred_group(&intent).await.is_err());
            assert_eq!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap(),
                Some(intent.clone())
            );
            assert!(c.cancel_active_file_reservation(&intent).await.is_err());
            assert_eq!(
                c.observed_active_volume_index(&serial, volume_id)
                    .await
                    .unwrap(),
                base.into()
            );
            drop(volume);
            device.clear_faults();
            let before = device.command_log().len();
            let recovery = c
                .checkpoint_published_deferred_body(&intent, route, epoch, reservation, &device)
                .await;
            let error = recovery.unwrap_err();
            if fault == Some(opcode::WRITE_FILEMARKS_6) {
                assert!(
                    error.to_string().contains("完整成员摘要匹配 1/1"),
                    "{error}"
                );
            }
            let commands = device.command_log();
            assert!(!commands[before..].contains(&opcode::WRITE_6));
            assert!(!commands[before..].contains(&opcode::WRITE_FILEMARKS_6));
            assert_eq!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap(),
                Some(intent)
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if let BodyCase::WorkerSharedPacked(retain_metadata, mixed, hetero, initial_short) = case {
            let format_time = volume.label().format_time.clone();
            drop(volume);
            Box::pin(crate::daemon::drive::fixture_queued_shared_actor(
                crate::daemon::executor::DeviceCatalog {
                    catalog: std::sync::Arc::new(c),
                    serial: serial.clone(),
                    route,
                    storage: Default::default(),
                },
                owner,
                epoch,
                pool.id,
                crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
                library,
                barcode,
                format_time,
                retain_metadata,
                mixed,
                hetero,
                initial_short,
            ))
            .await;
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if let BodyCase::PagedWorkerCohort(
            paged,
            continuing,
            common_fault,
            later_registration_fault,
            additional_groups,
            scheduled,
            range_group,
        ) = case
        {
            let alternate_writer = if let Some(other) = alternate_owner {
                let other_device = library.drive_as(1, 1);
                let mut other_volume = LtfsVolume::mount(&other_device).unwrap();
                other_volume.set_reservation_guard(Some(other.claim.reservation()));
                let other_head = other_volume
                    .verified_committed_index_construct()
                    .unwrap()
                    .into();
                let other_epoch = c.bind_volume_writer(&serial, route, &other).await.unwrap();
                c.confirm_recovered_writer(
                    &serial,
                    route,
                    other_epoch,
                    other_head,
                    other_volume.append_position(),
                )
                .await
                .unwrap();
                c.record_drive_write_space(
                    &serial,
                    route,
                    other_epoch,
                    other_head,
                    8 << 30,
                    Confirmed(other_volume.append_position()),
                )
                .await
                .unwrap();
                Some((other, other_epoch))
            } else {
                None
            };
            drop(volume);
            Box::pin(crate::daemon::drive::fixture_paged_worker_cohort(
                crate::daemon::executor::DeviceCatalog {
                    catalog: std::sync::Arc::new(c),
                    serial: serial.clone(),
                    route,
                    storage: Default::default(),
                },
                owner,
                epoch,
                pool.id,
                barcode,
                paged,
                continuing,
                common_fault,
                later_registration_fault,
                additional_groups,
                scheduled,
                shared_group,
                shared_recovery,
                range_group,
                route_qualified,
                prior_ip_debt,
                sg_epoch,
                read_hop,
                ip_catchup_fault,
                home,
                automatic,
                crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
                library,
                alternate_writer,
            ))
            .await;
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if let Some(size) = match case {
            BodyCase::WorkerSingleton(size)
            | BodyCase::WorkerCopy(size, _)
            | BodyCase::WorkerLabel(size, _) => Some(size),
            BodyCase::WorkerConditions => Some(8 << 20),
            BodyCase::WorkerRename => Some(150 << 10),
            BodyCase::WorkerDeleteRecreate => Some(150 << 10),
            BodyCase::WorkerRange => Some(24 << 20),
            _ => None,
        } {
            drop(volume);
            Box::pin(crate::daemon::drive::fixture_http_deferred_singleton(
                crate::daemon::executor::DeviceCatalog {
                    catalog: std::sync::Arc::new(c),
                    serial: serial.clone(),
                    route,
                    storage: Default::default(),
                },
                owner,
                epoch,
                pool.id,
                crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
                library,
                size,
                case == BodyCase::WorkerConditions,
                case == BodyCase::WorkerRange,
                case == BodyCase::WorkerRename,
                case == BodyCase::WorkerDeleteRecreate,
                false,
                false,
                match case {
                    BodyCase::WorkerCopy(_, frame) => Some(frame),
                    _ => None,
                },
            ))
            .await;
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if matches!(
            case,
            BodyCase::Shared
                | BodyCase::SharedDeferredAdmission
                | BodyCase::SharedDeferredCancel
                | BodyCase::SharedDeferredBody
                | BodyCase::SharedDeferredPublish
                | BodyCase::SharedDeferredCheckpoint(_)
                | BodyCase::SharedDeferredFault(_)
                | BodyCase::SharedPublish
                | BodyCase::SharedLifecycle
                | BodyCase::SharedPadded
                | BodyCase::SharedFailed
                | BodyCase::SharedS4Failed
                | BodyCase::SharedIsolated
                | BodyCase::SharedShortS4
                | BodyCase::SharedUnobserved
                | BodyCase::SharedRecover
                | BodyCase::SharedRecoverObserved
                | BodyCase::SharedRecoverCorrupt
                | BodyCase::SharedMediumChanged
                | BodyCase::SharedPostBodyIsolated
                | BodyCase::SharedHot
                | BodyCase::SharedS4EodChanged
                | BodyCase::SharedS4WriteChanged
                | BodyCase::SharedBodyWriteChanged
                | BodyCase::SharedFakeBodyBarrier
                | BodyCase::SharedFakeS4Barrier
        ) {
            use crate::managed_catalog::reservation::shared_records::{
                PackedSharedRecords, SharedRecordPlan, SharedTail,
            };
            let start = volume.body_append_start().unwrap();
            let mut bodies = vec![vec![0x11; (512 - 100) << 10], vec![0x22; 150 << 10]];
            if reclaim_after_checkpoint
                || matches!(
                    case,
                    BodyCase::SharedDeferredPublish | BodyCase::SharedLifecycle
                )
            {
                bodies[1][100 << 10..].fill(0x44);
            }
            if matches!(
                case,
                BodyCase::SharedLifecycle
                    | BodyCase::SharedDeferredPublish
                    | BodyCase::SharedDeferredCheckpoint(_)
            ) {
                bodies.push(vec![0x33; 99]);
            }
            if case != BodyCase::Shared {
                bodies.push(Vec::new());
            }
            let mut intents = Vec::new();
            for (index, body) in bodies.iter().enumerate() {
                let spec = ActiveUploadSpec {
                    pool_id: pool.id,
                    path: format!("/shared-{index}").into_bytes(),
                    operation_id: Uuid::new_v4(),
                    expected_version: None,
                    size: body.len() as u64,
                    digest: ContentDigest::Sha256(Sha256::digest(body).into()),
                };
                let mut intent = c
                    .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                    .await
                    .unwrap();
                if all_live {
                    // Match a pool-routed PUT whose caller did not pin a barcode.
                    let original = c
                        .prepare_drive_upload(&serial, route, None, &spec)
                        .await
                        .unwrap();
                    intent.file_id = original.file_id;
                    intent.barcode_constraint = original.barcode.clone();
                    assert_eq!(intent.request(), original);
                }
                intents.push(intent);
            }
            if matches!(
                case,
                BodyCase::SharedDeferredAdmission
                    | BodyCase::SharedDeferredCancel
                    | BodyCase::SharedDeferredBody
                    | BodyCase::SharedDeferredPublish
                    | BodyCase::SharedDeferredCheckpoint(_)
                    | BodyCase::SharedDeferredFault(_)
            ) {
                let plan = SharedRecordPlan::new(
                    route,
                    Uuid::new_v4(),
                    &start,
                    &intents,
                    SharedTail::ZeroPadded,
                )
                .unwrap();
                let metadata_recovery = matches!(case, BodyCase::SharedDeferredFault(15 | 16));
                let original_metadata = crate::ltfs::volume::FileMetadata::replacement(vec![
                    crate::ltfs::index::Xattr {
                        key: "user.shared-original".into(),
                        value: "original S3 property".into(),
                        base64: false,
                    },
                ]);
                let metadata = if metadata_recovery {
                    c.remember_s3_upload_operation(
                        route,
                        epoch,
                        &intents[0].request(),
                        &original_metadata,
                        [19; 32],
                    )
                    .await
                    .unwrap();
                    Some(c.prepare_shared_metadata(&plan).await.unwrap())
                } else {
                    None
                };
                let budget = plan.storage_bytes();
                let mut packed =
                    PackedSharedRecords::fill(plan, bodies.iter().map(Vec::as_slice), budget)
                        .unwrap();
                if let Some(metadata) = metadata {
                    packed.bind_metadata(metadata).unwrap();
                }
                let writer_key = [
                    PREFIX,
                    b"drive-write-owner/1/",
                    namespace.as_bytes(),
                    volume_id.as_bytes(),
                ]
                .concat();
                let remaining = || async {
                    let tr = c.db.create_trx().unwrap();
                    let raw = tr.get(&writer_key, false).await.unwrap().unwrap();
                    let writer: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                    writer["space"]["remaining"].as_u64().unwrap()
                };
                let before = remaining().await;
                let commands = device.command_log();
                device.fixture_set_execution_guard(None);
                assert!(
                    c.reserve_deferred_shared_records(&mut volume, &packed)
                        .await
                        .is_err()
                );
                assert_eq!(device.command_log(), commands);
                device.fixture_set_execution_guard(Some((101, 42)));
                if case == BodyCase::SharedDeferredFault(12) {
                    let (_start, _lane) = volume.first_deferred_body_start().unwrap();
                    let guard = volume.deferred_shared_issue_guard().unwrap();
                    // Simulate a same-handle reposition in the interval in which
                    // an actor packs its final transfer buffer from input frames.
                    crate::tape::commands::TapeDrive::new(&device)
                        .deferred_locate(1, Some(packed.plan().start_block()))
                        .unwrap();
                    let commands = device.command_log();
                    assert!(
                        c.reserve_deferred_shared_records_with_guard(&mut volume, &packed, &guard)
                            .await
                            .is_err()
                    );
                    assert_eq!(device.command_log(), commands);
                    assert_eq!(remaining().await, before);
                    for intent in &intents {
                        assert!(
                            c.active_file_attempt(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                if case == BodyCase::SharedDeferredFault(13) {
                    c.remember_s3_upload_metadata(
                        route,
                        epoch,
                        &intents[0].request(),
                        &crate::ltfs::volume::FileMetadata::replacement(vec![]),
                    )
                    .await
                    .unwrap();
                    let before_commands = device.command_log().len();
                    assert!(
                        c.reserve_deferred_shared_records(&mut volume, &packed)
                            .await
                            .is_err()
                    );
                    assert!(
                        !device.command_log()[before_commands..]
                            .iter()
                            .any(|op| matches!(
                                *op,
                                crate::scsi::cdb::opcode::WRITE_6
                                    | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                    | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                            ))
                    );
                    assert_eq!(remaining().await, before);
                    for intent in &intents {
                        assert!(
                            c.active_file_attempt(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                let paged_first =
                    paged_reclaim || matches!(case, BodyCase::SharedDeferredFault(17..=20));
                if paged_first {
                    let (_start, _lane) = volume.first_deferred_body_start().unwrap();
                    let guard = volume.deferred_shared_issue_guard().unwrap();
                    c.reserve_first_paged_shared_records_with_guard(
                        &mut volume,
                        &packed,
                        &guard,
                        true,
                    )
                    .await
                    .unwrap();
                } else {
                    c.reserve_deferred_shared_records(&mut volume, &packed)
                        .await
                        .unwrap();
                    c.reserve_deferred_shared_records(&mut volume, &packed)
                        .await
                        .unwrap();
                }
                assert_eq!(remaining().await, before - (1 << 20));
                let saved = c
                    .pending_deferred_shared_records(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(saved.plan().encode(), packed.plan().encode());
                assert_eq!(saved.proof().encode(), packed.record_proof().encode());
                assert!(
                    c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                        .await
                        .is_err()
                );
                if paged_first {
                    assert_eq!(
                        c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap(),
                        Some(intents[0].clone())
                    );
                } else {
                    assert!(
                        c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                            .await
                            .is_err()
                    );
                }
                let trace_before = device.command_log();
                let candidate = c
                    .loaded_write_candidate(&serial, route, &drive, &pool)
                    .await
                    .unwrap();
                if paged_first {
                    let candidate = candidate.expect("qualified shared first open group can queue");
                    assert!(candidate.pending);
                    assert_eq!(candidate.paged_continuation, Some(true));
                } else {
                    assert!(candidate.is_none());
                }
                let recovery = crate::daemon::media_write::discover_writer_body_recovery(
                    &c,
                    &serial,
                    route,
                    epoch,
                    volume_id,
                    reservation,
                )
                .await;
                if paged_first {
                    assert!(
                        matches!(recovery, Ok(crate::daemon::media_write::WriterBodyRecovery::Deferred(original)) if original == intents[0])
                    );
                } else {
                    assert!(
                        matches!(recovery, Err(crate::error::TapeError::Refused { reason }) if reason.contains("延迟共享原组") && reason.contains("已预约"))
                    );
                }
                assert_eq!(device.command_log(), trace_before);
                assert!(c.reserve_active_shared_records(&packed).await.is_err());
                for intent in &intents {
                    assert!(c.reserve_active_file(intent).await.is_err());
                    assert!(c.cancel_active_file_reservation(intent).await.is_err());
                }
                let alternative = SharedRecordPlan::new(
                    route,
                    packed.plan().group(),
                    &start,
                    &intents,
                    SharedTail::Short,
                )
                .unwrap();
                let alternative = PackedSharedRecords::fill(
                    alternative,
                    bodies.iter().map(Vec::as_slice),
                    budget,
                )
                .unwrap();
                assert!(
                    c.reserve_deferred_shared_records(&mut volume, &alternative)
                        .await
                        .is_err()
                );
                assert!(c.begin_shared_execution(&packed).await.is_err());
                assert!(
                    c.pending_confirmed_shared_recovery(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation
                    )
                    .await
                    .is_err()
                );
                assert_eq!(remaining().await, before - (1 << 20));
                if case == BodyCase::SharedDeferredCancel {
                    c.cancel_deferred_shared_records(&packed).await.unwrap();
                    c.cancel_deferred_shared_records(&packed).await.unwrap();
                    assert_eq!(remaining().await, before);
                    assert!(
                        c.pending_deferred_shared_records(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation
                        )
                        .await
                        .unwrap()
                        .is_none()
                    );
                    assert!(
                        c.reserve_deferred_shared_records(&mut volume, &packed)
                            .await
                            .is_err()
                    );
                    for intent in &intents {
                        assert!(matches!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            crate::managed_catalog::ActiveUploadProgress::Terminal(_)
                        ));
                    }
                }
                if matches!(
                    case,
                    BodyCase::SharedDeferredBody
                        | BodyCase::SharedDeferredPublish
                        | BodyCase::SharedDeferredCheckpoint(_)
                        | BodyCase::SharedDeferredFault(_)
                ) {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    if matches!(case, BodyCase::SharedDeferredFault(9..=11 | 14)) {
                        let (_start, lane) = volume.first_deferred_body_start().unwrap();
                        let guard = c
                            .reserve_deferred_shared_records_on_lane(&mut volume, &packed)
                            .await
                            .unwrap();
                        if case == BodyCase::SharedDeferredFault(14) {
                            c.remember_s3_upload_metadata(
                                route,
                                epoch,
                                &intents[0].request(),
                                &crate::ltfs::volume::FileMetadata::replacement(vec![]),
                            )
                            .await
                            .unwrap();
                            let commands = device.command_log();
                            assert!(
                                c.append_publish_deferred_shared_group_on_lane(
                                    &mut volume,
                                    &packed,
                                    &guard
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), commands);
                            for intent in &intents {
                                assert_eq!(
                                    c.active_file_attempt(&intent.request(), route)
                                        .await
                                        .unwrap(),
                                    Some(intent.clone())
                                );
                                assert!(
                                    c.active_upload_result(&intent.request(), route)
                                        .await
                                        .unwrap()
                                        .is_none()
                                );
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if case == BodyCase::SharedDeferredFault(11) {
                            let orphan = [
                                PREFIX,
                                b"shared-deferred/1/suffix-history/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                packed.plan().group().as_bytes(),
                                &epoch.to_be_bytes(),
                            ]
                            .concat();
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&orphan, b"orphan suffix");
                            tr.commit().await.unwrap();
                            let commands = device.command_log();
                            let remaining_before = remaining().await;
                            assert!(c.cancel_deferred_shared_records(&packed).await.is_err());
                            assert_eq!(remaining().await, remaining_before);
                            assert!(
                                c.append_publish_deferred_shared_group_on_lane(
                                    &mut volume,
                                    &packed,
                                    &guard
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), commands);
                            for intent in &intents {
                                assert_eq!(
                                    c.active_file_attempt(&intent.request(), route)
                                        .await
                                        .unwrap(),
                                    Some(intent.clone())
                                );
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if case == BodyCase::SharedDeferredFault(10) {
                            crate::tape::commands::TapeDrive::new(&device)
                                .deferred_locate(1, Some(packed.plan().start_block()))
                                .unwrap();
                            let before = device.command_log();
                            assert!(
                                c.append_publish_deferred_shared_group_on_lane(
                                    &mut volume,
                                    &packed,
                                    &guard
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), before);
                            let issued = [
                                PREFIX,
                                b"shared-deferred/1/issued/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                packed.plan().group().as_bytes(),
                            ]
                            .concat();
                            assert!(
                                c.db.create_trx()
                                    .unwrap()
                                    .get(&issued, false)
                                    .await
                                    .unwrap()
                                    .is_none()
                            );
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        let before = device.command_log().len();
                        assert_eq!(
                            c.append_publish_deferred_shared_group_on_lane(
                                &mut volume,
                                &packed,
                                &guard
                            )
                            .await
                            .unwrap(),
                            vec![PublishOutcome::Applied(1); intents.len()]
                        );
                        let trace = device.command_log();
                        assert!(!trace[before..].contains(&opcode::READ_6));
                        assert_eq!(
                            trace[before..]
                                .iter()
                                .filter(|&&op| op == opcode::WRITE_6)
                                .count(),
                            2
                        );
                        drop(guard);
                        drop(lane);
                        drop(volume);
                        let before = device.command_log();
                        assert!(
                            c.checkpoint_original_standalone_shared_group(
                                namespace,
                                volume_id,
                                packed.plan().group(),
                                route,
                                epoch,
                                reservation,
                                &device,
                                false,
                                || false
                            )
                            .await
                            .unwrap()
                            .is_none()
                        );
                        assert_eq!(device.command_log(), before);
                        let old_ip = library.cartridge(barcode).unwrap().partitions[0]
                            .objects
                            .clone();
                        let dp = c
                            .checkpoint_original_standalone_shared_group(
                                namespace,
                                volume_id,
                                packed.plan().group(),
                                route,
                                epoch,
                                reservation,
                                &device,
                                false,
                                || true,
                            )
                            .await
                            .unwrap()
                            .unwrap();
                        let written_dp = library.cartridge(barcode).unwrap().partitions[1]
                            .objects
                            .clone();
                        assert_eq!(
                            library.cartridge(barcode).unwrap().partitions[0].objects,
                            old_ip
                        );
                        assert!(
                            c.deferred_ip_maintenance_due(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                true
                            )
                            .await
                            .unwrap()
                        );
                        assert_eq!(
                            c.checkpoint_deferred_ip_maintenance(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                &device
                            )
                            .await
                            .unwrap(),
                            Some(dp)
                        );
                        assert_eq!(
                            library.cartridge(barcode).unwrap().partitions[1].objects,
                            written_dp
                        );
                        assert!(
                            !c.deferred_ip_maintenance_due(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                true
                            )
                            .await
                            .unwrap()
                        );
                        let mounted = crate::ltfs::volume::LtfsVolume::mount(&device).unwrap();
                        for (intent, expected) in intents.iter().zip(&bodies) {
                            let mut out = Vec::new();
                            mounted
                                .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut out)
                                .unwrap();
                            assert_eq!(&out, expected);
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    if let BodyCase::SharedDeferredFault(fault @ 0..=2) = case {
                        let (opcode, action) = match fault {
                            0 => (opcode::WRITE_6, FaultAction::GoodShort(1)),
                            1 => (opcode::WRITE_FILEMARKS_6, FaultAction::HostError(3)),
                            2 => (opcode::WRITE_6, FaultAction::InvalidateMediumEvidence),
                            _ => unreachable!(),
                        };
                        device.inject(Fault {
                            opcode,
                            action,
                            after: 0,
                            remaining: 1,
                        });
                    }
                    if matches!(case, BodyCase::SharedDeferredFault(5 | 8 | 15 | 17)) {
                        device.inject(Fault {
                            opcode: opcode::WRITE_FILEMARKS_6,
                            action: FaultAction::HostError(3),
                            after: 0,
                            remaining: 1,
                        });
                    }
                    if matches!(case, BodyCase::SharedDeferredFault(7 | 19)) {
                        device.inject(Fault {
                            opcode: opcode::WRITE_6,
                            action: FaultAction::HostError(3),
                            after: 1,
                            remaining: 1,
                        });
                    }
                    if case == BodyCase::SharedDeferredFault(4) {
                        device.inject(Fault {
                            opcode: opcode::READ_POSITION,
                            action: FaultAction::InvalidateMediumEvidence,
                            after: 2,
                            remaining: 1,
                        });
                    }
                    let first = device.command_log().len();
                    let proof = if case == BodyCase::SharedDeferredFault(20) {
                        Err(crate::error::TapeError::Catalog(
                            "模拟原预约已提交、回执丢失".into(),
                        ))
                    } else if case == BodyCase::SharedDeferredFault(3) {
                        c.fixture_append_deferred_shared_after_issue(&mut volume, &packed, || {
                            device.fixture_set_execution_guard(Some((102, 42)))
                        })
                        .await
                    } else {
                        c.append_deferred_shared_group(&mut volume, &packed).await
                    };
                    let proof_good = proof.is_ok();
                    let trace = device.command_log();
                    if matches!(
                        case,
                        BodyCase::SharedDeferredBody
                            | BodyCase::SharedDeferredPublish
                            | BodyCase::SharedDeferredCheckpoint(_)
                            | BodyCase::SharedDeferredFault(6 | 16 | 18)
                    ) {
                        assert_eq!(
                            c.deferred_shared_body_proof(&packed).await.unwrap(),
                            Some(proof.unwrap())
                        );
                        assert_eq!(
                            trace[first..]
                                .iter()
                                .filter(|&&op| op == opcode::WRITE_6)
                                .count(),
                            2
                        );
                        assert_eq!(
                            trace[first..]
                                .iter()
                                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                                .count(),
                            1
                        );
                        let replay = c
                            .fixture_replay_deferred_shared_debt(&packed, volume.index())
                            .await
                            .unwrap();
                        assert_eq!(
                            crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(&replay)
                                .unwrap(),
                            crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(
                                volume.staged_index()
                            )
                            .unwrap()
                        );
                        for member in packed.plan().members() {
                            let path = member.intent().ltfs_path().unwrap();
                            assert_eq!(replay.find_file(&path).unwrap().extents, member.extents());
                        }
                        let mut wrong_base = volume.index().clone();
                        wrong_base.highest_file_uid += 1;
                        assert!(
                            c.fixture_replay_deferred_shared_debt(&packed, &wrong_base)
                                .await
                                .is_err()
                        );
                        let key = [
                            PREFIX,
                            b"shared-deferred/1/debt-member/",
                            namespace.as_bytes(),
                            volume_id.as_bytes(),
                            packed.plan().group().as_bytes(),
                            &[1],
                        ]
                        .concat();
                        let tr = c.db.create_trx().unwrap();
                        let saved = tr.get(&key, false).await.unwrap().unwrap().to_vec();
                        tr.clear(&key);
                        tr.commit().await.unwrap();
                        if case == BodyCase::SharedDeferredPublish {
                            assert!(c.publish_deferred_shared_group(&packed).await.is_err());
                        }
                        assert!(c.deferred_shared_body_proof(&packed).await.is_err());
                        assert!(
                            c.fixture_replay_deferred_shared_debt(&packed, volume.index())
                                .await
                                .is_err()
                        );
                        let tr = c.db.create_trx().unwrap();
                        let mut corrupt = saved.clone();
                        corrupt[0] ^= 1;
                        tr.set(&key, &corrupt);
                        tr.commit().await.unwrap();
                        assert!(c.deferred_shared_body_proof(&packed).await.is_err());
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&key, &saved);
                        tr.commit().await.unwrap();
                        assert!(
                            c.deferred_shared_body_proof(&packed)
                                .await
                                .unwrap()
                                .is_some()
                        );
                        let cartridge = library.cartridge(barcode).unwrap();
                        assert_eq!(
                            cartridge.partitions[1].objects.len() as u64,
                            packed.plan().end_block()
                        );
                        assert_eq!(
                            cartridge.partitions[1].flushed as u64,
                            packed.plan().end_block()
                        );
                        for (offset, record) in packed.records().enumerate() {
                            assert_eq!(
                                cartridge.partitions[1].objects[start.block as usize + offset],
                                LogicalObject::Record(record.to_vec())
                            );
                        }
                    } else {
                        assert!(proof.is_err());
                        if case == BodyCase::SharedDeferredFault(4) {
                            assert_eq!(
                                trace[first..]
                                    .iter()
                                    .filter(|&&op| op == opcode::WRITE_6)
                                    .count(),
                                2
                            );
                            assert!(!trace[first..].contains(&opcode::WRITE_FILEMARKS_6));
                        }
                        if case == BodyCase::SharedDeferredFault(3) {
                            assert_eq!(
                                trace.len(),
                                first,
                                "original issue guard changed before any device command"
                            );
                        }
                        assert!(
                            c.deferred_shared_body_proof(&packed)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    let pending_trace = device.command_log();
                    if case == BodyCase::SharedDeferredFault(1) {
                        assert!(
                            matches!(c.pending_writer_body(&serial, route, epoch, volume_id, reservation).await.unwrap(), crate::managed_catalog::PendingWriterBody::DeferredShared(value) if value.group == packed.plan().group() && !value.mixed && value.phase == crate::managed_catalog::shared_records::SharedBodyPhase::IssuedUnconfirmed)
                        );
                    } else if proof_good {
                        let pending = c
                            .pending_writer_body(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap();
                        if paged_first {
                            assert!(
                                matches!(pending, crate::managed_catalog::PendingWriterBody::Deferred(value) if value == intents[0])
                            );
                        } else {
                            assert!(
                                matches!(pending, crate::managed_catalog::PendingWriterBody::DeferredShared(value) if value.group == packed.plan().group() && !value.mixed && value.phase == crate::managed_catalog::shared_records::SharedBodyPhase::Registered)
                            );
                        }
                    }
                    assert_eq!(device.command_log(), pending_trace);
                    if matches!(case, BodyCase::SharedDeferredFault(5..=8 | 15..=20)) {
                        drop(volume);
                        owner.claim.round += 1;
                        let tr = c.db.create_trx().unwrap();
                        store(
                            &tr,
                            &owner_key(namespace, &serial, &drive),
                            Record {
                                claim: owner.claim,
                                phase: Phase::Reading { volume: volume_id },
                                densities: crate::tape::recall_density(0x5e),
                                write_densities: crate::tape::recall_density(0x5e),
                                write_after_unix_ms: None,
                                recall_mount: None,
                                identity_wait: false,
                            },
                        )
                        .unwrap();
                        tr.commit().await.unwrap();
                        let key = owner.claim.reservation();
                        device.fixture_set_execution_guard(None);
                        let successor = library.drive_as(0, 23);
                        let successor = if sg_epoch {
                            successor.fixture_sg_epoch()
                        } else {
                            successor
                        };
                        successor.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                        assert!(matches!(
                            crate::scsi::reservation::fence_expected(
                                &successor,
                                key,
                                Some(reservation)
                            )
                            .unwrap(),
                            crate::scsi::reservation::FenceOutcome::Fenced { .. }
                        ));
                        let next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                        if case == BodyCase::SharedDeferredFault(20) {
                            let trace_before = successor.command_log().len();
                            assert_eq!(
                                c.checkpoint_published_deferred_body(
                                    &intents[0],
                                    route,
                                    next,
                                    key,
                                    &successor,
                                )
                                .await
                                .unwrap(),
                                packed.plan().index()
                            );
                            assert!(!successor.command_log()[trace_before..].iter().any(
                                |op| matches!(
                                    *op,
                                    opcode::WRITE_6
                                        | opcode::WRITE_FILEMARKS_6
                                        | opcode::WRITE_ATTRIBUTE
                                )
                            ));
                            assert_eq!(
                                c.pending_deferred_body(&serial, route, next, volume_id, key)
                                    .await
                                    .unwrap(),
                                None
                            );
                            for intent in &intents {
                                let request = intent.request();
                                assert!(matches!(
                                    c.active_upload_progress(&request, route).await.unwrap(),
                                    crate::managed_catalog::ActiveUploadProgress::Ready
                                ));
                                assert!(matches!(
                                    c.active_upload_receipt(&request, route, 1 << 20)
                                        .await
                                        .unwrap(),
                                    crate::managed_catalog::UploadReceiptOutcome::Unconfirmed
                                ));
                                assert!(
                                    c.active_file_attempt(&request, route)
                                        .await
                                        .unwrap()
                                        .is_none()
                                );
                                let mut changed = request.clone();
                                changed.expected_digest = ContentDigest::Sha256([0x79; 32]);
                                assert_eq!(
                                    c.active_upload_result(&changed, route).await.unwrap(),
                                    Some(PublishOutcome::OperationConflict)
                                );
                            }
                            c.confirm_recovered_writer(
                                &serial,
                                route,
                                next,
                                packed.plan().index(),
                                packed.plan().start_block(),
                            )
                            .await
                            .unwrap();
                            c.record_drive_write_space(
                                &serial,
                                route,
                                next,
                                packed.plan().index(),
                                before,
                                crate::managed_catalog::DriveAppendBoundary::Confirmed(
                                    packed.plan().start_block(),
                                ),
                            )
                            .await
                            .unwrap();
                            let mut retry = Vec::new();
                            for intent in &intents {
                                let spec = ActiveUploadSpec {
                                    pool_id: pool.id,
                                    path: intent.ltfs_path().unwrap().into_bytes(),
                                    operation_id: intent.operation_id,
                                    expected_version: intent.expected_version,
                                    size: intent.expected_size,
                                    digest: intent.expected_digest,
                                };
                                let changed = ActiveUploadSpec {
                                    digest: ContentDigest::Sha256([0x79; 32]),
                                    ..spec.clone()
                                };
                                assert!(
                                    c.prepare_active_upload(
                                        &serial, route, next, barcode, &changed
                                    )
                                    .await
                                    .is_err()
                                );
                                let prepared = c
                                    .prepare_active_upload(&serial, route, next, barcode, &spec)
                                    .await
                                    .unwrap();
                                assert_eq!(prepared.request(), intent.request());
                                retry.push(prepared);
                            }
                            let mut volume =
                                crate::ltfs::volume::LtfsVolume::mount(&successor).unwrap();
                            volume.set_reservation_guard(Some(key));
                            let (start, _lane) = volume.first_deferred_body_start().unwrap();
                            let guard = volume.deferred_shared_issue_guard().unwrap();
                            let plan = SharedRecordPlan::new(
                                route,
                                Uuid::new_v4(),
                                &start,
                                &retry,
                                SharedTail::Short,
                            )
                            .unwrap();
                            let budget = plan.storage_bytes();
                            let packed = PackedSharedRecords::fill(
                                plan,
                                bodies.iter().map(Vec::as_slice),
                                budget,
                            )
                            .unwrap();
                            c.reserve_first_paged_shared_records_with_guard(
                                &mut volume,
                                &packed,
                                &guard,
                                true,
                            )
                            .await
                            .unwrap();
                            assert_eq!(
                                c.append_publish_deferred_shared_group_on_lane(
                                    &mut volume,
                                    &packed,
                                    &guard
                                )
                                .await
                                .unwrap(),
                                vec![PublishOutcome::Applied(1); retry.len()]
                            );
                            for intent in &retry {
                                assert_eq!(
                                    c.active_upload_result(&intent.request(), route)
                                        .await
                                        .unwrap(),
                                    Some(PublishOutcome::AlreadyApplied(1))
                                );
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if metadata_recovery {
                            let row_prefix = [
                                PREFIX,
                                b"shared-deferred/1/metadata-member/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                packed.plan().group().as_bytes(),
                            ]
                            .concat();
                            let original_page = [row_prefix.as_slice(), &[0]].concat();
                            let extra_page = [row_prefix.as_slice(), &[254]].concat();
                            let source = [
                                crate::managed_catalog::control::management::prefix(
                                    namespace, b'Q',
                                )
                                .as_slice(),
                                b"U",
                                &intents[0].request_epoch.to_be_bytes(),
                                intents[0].operation_id.as_bytes(),
                            ]
                            .concat();
                            for row in [&original_page, &extra_page, &source] {
                                let tr = c.db.create_trx().unwrap();
                                let original = tr.get(row, false).await.unwrap();
                                if original.is_some() {
                                    tr.clear(row);
                                } else {
                                    tr.set(row, b"orphan metadata");
                                }
                                tr.commit().await.unwrap();
                                let before = successor.command_log();
                                assert!(
                                    c.recover_original_standalone_shared_group(
                                        namespace,
                                        volume_id,
                                        packed.plan().group(),
                                        route,
                                        next,
                                        key,
                                        &successor,
                                    )
                                    .await
                                    .is_err()
                                );
                                assert_eq!(successor.command_log(), before);
                                let tr = c.db.create_trx().unwrap();
                                if let Some(original) = original {
                                    tr.set(row, &original);
                                } else {
                                    tr.clear(row);
                                }
                                tr.commit().await.unwrap();
                            }
                        }
                        if case == BodyCase::SharedDeferredFault(5) {
                            for phase in [b"suffix-issued/".as_slice(), b"suffix-history/"] {
                                let mut orphan = [
                                    PREFIX,
                                    b"shared-deferred/1/",
                                    phase,
                                    namespace.as_bytes(),
                                    volume_id.as_bytes(),
                                    packed.plan().group().as_bytes(),
                                ]
                                .concat();
                                if phase == b"suffix-history/" {
                                    orphan.extend_from_slice(&next.to_be_bytes());
                                }
                                let tr = c.db.create_trx().unwrap();
                                tr.set(&orphan, b"orphan suffix");
                                tr.commit().await.unwrap();
                                let before = successor.command_log();
                                assert!(
                                    c.recover_original_standalone_shared_group(
                                        namespace,
                                        volume_id,
                                        packed.plan().group(),
                                        route,
                                        next,
                                        key,
                                        &successor
                                    )
                                    .await
                                    .is_err()
                                );
                                assert_eq!(successor.command_log(), before);
                                let tr = c.db.create_trx().unwrap();
                                tr.clear(&orphan);
                                tr.commit().await.unwrap();
                            }
                            let mutate = || {
                                assert!(library.with_cartridge_mut(barcode, |cart| {
                                    let LogicalObject::Record(bytes) = &mut cart.partitions[1]
                                        .objects
                                        [packed.plan().end_block() as usize - 1]
                                    else {
                                        panic!("original shared record")
                                    };
                                    let last = bytes.len() - 1;
                                    bytes[last] ^= 1;
                                }))
                            };
                            mutate();
                            let before = successor.command_log().len();
                            assert!(
                                c.recover_original_standalone_shared_group(
                                    namespace,
                                    volume_id,
                                    packed.plan().group(),
                                    route,
                                    next,
                                    key,
                                    &successor
                                )
                                .await
                                .is_err()
                            );
                            assert!(!successor.command_log()[before..].iter().any(|op| matches!(
                                *op,
                                opcode::WRITE_6
                                    | opcode::WRITE_FILEMARKS_6
                                    | opcode::WRITE_ATTRIBUTE
                            )));
                            mutate();
                        }
                        let before_commands = successor.command_log().len();
                        let outcome = c
                            .recover_original_standalone_shared_group(
                                namespace,
                                volume_id,
                                packed.plan().group(),
                                route,
                                next,
                                key,
                                &successor,
                            )
                            .await;
                        let trace = successor.command_log();
                        assert!(!trace[before_commands..].contains(&opcode::WRITE_6));
                        assert_eq!(
                            trace[before_commands..]
                                .iter()
                                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                                .count(),
                            usize::from(matches!(
                                case,
                                BodyCase::SharedDeferredFault(5 | 8 | 15 | 17)
                            ))
                        );
                        if matches!(case, BodyCase::SharedDeferredFault(7 | 19)) {
                            assert!(outcome.is_err());
                            for intent in &intents {
                                assert!(
                                    c.active_upload_result(&intent.request(), route)
                                        .await
                                        .unwrap()
                                        .is_none()
                                );
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        assert_eq!(
                            outcome.unwrap(),
                            vec![PublishOutcome::Applied(1); intents.len()]
                        );
                        assert_eq!(
                            c.recover_original_standalone_shared_group(
                                namespace,
                                volume_id,
                                packed.plan().group(),
                                route,
                                next,
                                key,
                                &successor
                            )
                            .await
                            .unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); intents.len()]
                        );
                        assert_eq!(successor.command_log(), trace);
                        for (ordinal, intent) in intents.iter().enumerate() {
                            let crate::managed_catalog::UploadReceiptOutcome::Committed(receipt) =
                                c.active_upload_receipt(&intent.request(), route, 1 << 20)
                                    .await
                                    .unwrap()
                            else {
                                panic!("missing original shared receipt");
                            };
                            if metadata_recovery && ordinal == 0 {
                                let mut expected = original_metadata.meta.clone();
                                expected.file_uid = receipt.receipt.ltfs_file_uid;
                                assert_eq!(receipt.attributes.meta(), Some(&expected));
                                assert!(
                                    receipt
                                        .attributes
                                        .xattrs()
                                        .unwrap()
                                        .contains(&original_metadata.xattrs[0])
                                );
                            }
                        }
                        if metadata_recovery {
                            let members: Vec<_> = packed
                                .plan()
                                .members()
                                .iter()
                                .map(|member| {
                                    (
                                        member.intent().request(),
                                        pool_catalog_path(
                                            pool.id,
                                            member.intent().ltfs_path().unwrap().as_bytes(),
                                        )
                                        .unwrap(),
                                        member.extents().to_vec(),
                                    )
                                })
                                .collect();
                            let expected = [(
                                intents[0].file_id,
                                original_metadata.meta.clone(),
                                original_metadata.xattrs.clone(),
                            )];
                            run_normal_shared_reader_with_attributes(
                                &members,
                                "published",
                                &expected,
                            );
                            // The published result must remain readable from immutable
                            // original metadata even if the upload source row is removed.
                            let source = [
                                crate::managed_catalog::control::management::prefix(
                                    namespace, b'Q',
                                )
                                .as_slice(),
                                b"U",
                                &intents[0].request_epoch.to_be_bytes(),
                                intents[0].operation_id.as_bytes(),
                            ]
                            .concat();
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(&source);
                            tr.commit().await.unwrap();
                            assert!(matches!(
                                c.active_upload_receipt(&intents[0].request(), route, 1 << 20)
                                    .await
                                    .unwrap(),
                                crate::managed_catalog::UploadReceiptOutcome::Committed(_)
                            ));
                            run_normal_shared_reader_with_attributes(
                                &members,
                                "published",
                                &expected,
                            );
                        }
                        if paged_first {
                            let root = &intents[0];
                            let settled = c
                                .checkpoint_published_deferred_body(
                                    root, route, next, key, &successor,
                                )
                                .await
                                .unwrap();
                            assert_eq!(settled.generation, root.volume_generation);
                            assert_eq!(
                                c.pending_deferred_body(&serial, route, next, volume_id, key)
                                    .await
                                    .unwrap(),
                                None
                            );
                            let mounted =
                                crate::ltfs::volume::LtfsVolume::mount(&successor).unwrap();
                            for (intent, expected) in intents.iter().zip(&bodies) {
                                let mut actual = Vec::new();
                                mounted
                                    .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut actual)
                                    .unwrap();
                                assert_eq!(&actual, expected);
                                assert_eq!(
                                    c.active_upload_result(&intent.request(), route)
                                        .await
                                        .unwrap(),
                                    Some(PublishOutcome::AlreadyApplied(1))
                                );
                            }
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    if let BodyCase::SharedDeferredCheckpoint(fault) = case {
                        let dp_only = fault >= 9;
                        let catchup_fault = matches!(fault, 10 | 11);
                        let catchup_extra = fault == 11;
                        let isolation_fault = fault == 12;
                        let fault = if fault == 10 {
                            1
                        } else if dp_only {
                            0
                        } else {
                            fault
                        };
                        use crate::scsi::cdb::opcode;
                        assert_eq!(
                            c.publish_deferred_shared_group(&packed).await.unwrap(),
                            vec![PublishOutcome::Applied(1); intents.len()]
                        );
                        let publication_trace = device.command_log();
                        use crate::managed_catalog::PendingWriterBody;
                        let pending = c
                            .pending_writer_body(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap();
                        if paged_reclaim {
                            assert!(
                                matches!(pending, PendingWriterBody::Deferred(leader) if leader == intents[0])
                            );
                        } else {
                            assert!(matches!(pending, PendingWriterBody::DeferredShared(value)
                                if value.group == packed.plan().group() && !value.mixed
                                    && value.phase == crate::managed_catalog::shared_records::SharedBodyPhase::Published));
                        }
                        assert_eq!(device.command_log(), publication_trace);
                        let normal_members: Vec<_> = packed
                            .plan()
                            .members()
                            .iter()
                            .map(|member| {
                                (
                                    member.intent().request(),
                                    pool_catalog_path(
                                        pool.id,
                                        member.intent().ltfs_path().unwrap().as_bytes(),
                                    )
                                    .unwrap(),
                                    member.extents().to_vec(),
                                )
                            })
                            .collect();
                        if fault == 0 && !dp_only {
                            run_normal_shared_reader(&normal_members, "published");
                            let neighbor = &intents[1];
                            let locator = [
                                PREFIX,
                                b"shared-deferred-source/1/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                &neighbor.request_epoch.to_be_bytes(),
                                neighbor.operation_id.as_bytes(),
                            ]
                            .concat();
                            let tr = c.db.create_trx().unwrap();
                            let original = tr.get(&locator, false).await.unwrap().unwrap().to_vec();
                            let mut corrupt = original.clone();
                            corrupt[20] ^= 1;
                            tr.set(&locator, &corrupt);
                            tr.commit().await.unwrap();
                            run_normal_shared_reader(&normal_members, "damaged");
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&locator, &original);
                            tr.commit().await.unwrap();
                            let contradictory = [
                                PREFIX,
                                b"shared-deferred/1/mixed-envelope/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                packed.plan().group().as_bytes(),
                            ]
                            .concat();
                            let tr = c.db.create_trx().unwrap();
                            assert!(tr.get(&contradictory, false).await.unwrap().is_none());
                            tr.set(&contradictory, b"orphan mixed envelope");
                            tr.commit().await.unwrap();
                            run_normal_shared_reader(&normal_members, "damaged");
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(&contradictory);
                            tr.commit().await.unwrap();
                        }
                        let mut originals = Vec::new();
                        for intent in &intents {
                            let crate::managed_catalog::UploadReceiptOutcome::Committed(receipt) =
                                c.active_upload_receipt(&intent.request(), route, 1 << 20)
                                    .await
                                    .unwrap()
                            else {
                                panic!("missing shared receipt")
                            };
                            originals.push(receipt.receipt);
                        }
                        let original_proof_key = [
                            PREFIX,
                            b"shared-deferred/1/",
                            b"body/",
                            namespace.as_bytes(),
                            volume_id.as_bytes(),
                            packed.plan().group().as_bytes(),
                        ]
                        .concat();
                        let original_proof =
                            c.db.create_trx()
                                .unwrap()
                                .get(&original_proof_key, false)
                                .await
                                .unwrap()
                                .unwrap()
                                .to_vec();
                        drop(volume);
                        library.reset_drive(0);
                        owner.claim.round += 1;
                        let tr = c.db.create_trx().unwrap();
                        store(
                            &tr,
                            &owner_key(namespace, &serial, &drive),
                            Record {
                                claim: owner.claim,
                                phase: Phase::Reading { volume: volume_id },
                                densities: crate::tape::recall_density(0x5e),
                                write_densities: crate::tape::recall_density(0x5e),
                                write_after_unix_ms: None,
                                recall_mount: None,
                                identity_wait: false,
                            },
                        )
                        .unwrap();
                        tr.commit().await.unwrap();
                        let mut key = owner.claim.reservation();
                        device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                        fence(&device, key).unwrap();
                        let mut next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                        assert_ne!(next, epoch);
                        let before = device.command_log().len();
                        let original_ip = library.cartridge(barcode).unwrap().partitions[0]
                            .objects
                            .clone();
                        let original_records = library.cartridge(barcode).unwrap().partitions[1]
                            .objects
                            [start.block as usize..packed.plan().end_block() as usize]
                            .to_vec();
                        if fault == 1 || fault == 2 {
                            device.inject(Fault {
                                opcode: if fault == 1 {
                                    opcode::WRITE_ATTRIBUTE
                                } else {
                                    opcode::WRITE_6
                                },
                                action: FaultAction::HostError(3),
                                after: 0,
                                remaining: 1,
                            });
                        }
                        if (5..=8).contains(&fault) {
                            device.inject(Fault {
                                opcode: match fault {
                                    7 => opcode::WRITE_ATTRIBUTE,
                                    8 => opcode::WRITE_FILEMARKS_6,
                                    _ => opcode::WRITE_6,
                                },
                                action: FaultAction::InvalidateMediumEvidence,
                                after: u32::from(fault == 6),
                                remaining: 1,
                            });
                        }
                        if fault == 3 {
                            assert!(library.with_cartridge_mut(barcode, |cart| {
                                let LogicalObject::Record(data) =
                                    &mut cart.partitions[1].objects[start.block as usize]
                                else {
                                    panic!("expected original record")
                                };
                                data[0] ^= 1;
                            }));
                        }
                        // After takeover and on replay, use the checkpoint for the
                        // original reservation. Only the standalone full path injects faults here.
                        let checkpoint = async |writer, reservation| {
                            if paged_reclaim {
                                c.checkpoint_published_deferred_body(
                                    &intents[0],
                                    route,
                                    writer,
                                    reservation,
                                    &device,
                                )
                                .await
                            } else if dp_only {
                                c.checkpoint_deferred_shared_dp_only(
                                    &packed,
                                    route,
                                    writer,
                                    reservation,
                                    &device,
                                )
                                .await
                            } else {
                                c.checkpoint_deferred_shared_group(
                                    &packed,
                                    route,
                                    writer,
                                    reservation,
                                    &device,
                                )
                                .await
                            }
                        };
                        let first = if paged_reclaim || dp_only {
                            Box::pin(checkpoint(next, key)).await
                        } else {
                            Box::pin(c.fixture_checkpoint_deferred_shared_after_issue(
                                &packed,
                                route,
                                next,
                                key,
                                &device,
                                || {
                                    if fault == 4 {
                                        device.fixture_set_execution_guard(Some((
                                            owner.claim.round,
                                            99,
                                        )));
                                    }
                                },
                            ))
                            .await
                        };
                        if fault == 4 {
                            let trace = device.command_log();
                            assert!(!trace[before..].contains(&opcode::WRITE_6));
                            assert!(!trace[before..].contains(&opcode::WRITE_FILEMARKS_6));
                            assert!(!trace[before..].contains(&opcode::WRITE_ATTRIBUTE));
                        }
                        if fault == 0 {
                            assert!(
                                first.is_ok(),
                                "initial cold checkpoint must succeed: {first:?}"
                            );
                        }
                        if dp_only {
                            assert!(
                                library.cartridge(barcode).unwrap().partitions[0].objects
                                    == original_ip,
                                "DP-only checkpoint must retain exact original IP objects"
                            );
                        }
                        if fault != 0 {
                            assert!(first.is_err(), "expected original checkpoint fault");
                            if dp_only {
                                let commands = device.command_log();
                                assert!(
                                    Box::pin(c.checkpoint_deferred_shared_group(
                                        &packed, route, next, key, &device
                                    ))
                                    .await
                                    .is_err()
                                );
                                assert_eq!(commands, device.command_log());
                            }
                            assert_eq!(
                                c.observed_active_volume_index(&serial, volume_id)
                                    .await
                                    .unwrap(),
                                head
                            );
                            if (5..=8).contains(&fault) {
                                let trace = device.command_log();
                                let mutations: Vec<_> = trace[before..]
                                    .iter()
                                    .copied()
                                    .filter(|op| {
                                        matches!(
                                            *op,
                                            opcode::WRITE_6
                                                | opcode::WRITE_FILEMARKS_6
                                                | opcode::WRITE_ATTRIBUTE
                                        )
                                    })
                                    .collect();
                                match fault {
                                    5 => assert_eq!(
                                        mutations,
                                        [opcode::WRITE_FILEMARKS_6, opcode::WRITE_6]
                                    ),
                                    6 => {
                                        assert_eq!(
                                            mutations
                                                .iter()
                                                .filter(|&&op| op == opcode::WRITE_6)
                                                .count(),
                                            2
                                        );
                                        assert_eq!(mutations.last(), Some(&opcode::WRITE_6));
                                    }
                                    7 => {
                                        assert_eq!(
                                            mutations
                                                .iter()
                                                .filter(|&&op| op == opcode::WRITE_ATTRIBUTE)
                                                .count(),
                                            1
                                        );
                                        assert_eq!(
                                            mutations.last(),
                                            Some(&opcode::WRITE_ATTRIBUTE)
                                        );
                                    }
                                    8 => assert_eq!(mutations, [opcode::WRITE_FILEMARKS_6]),
                                    _ => unreachable!(),
                                }
                                assert_eq!(
                                    c.db.create_trx()
                                        .unwrap()
                                        .get(&original_proof_key, false)
                                        .await
                                        .unwrap()
                                        .unwrap()
                                        .as_ref(),
                                    original_proof.as_slice()
                                );
                                for (intent, original) in intents.iter().zip(&originals) {
                                    let crate::managed_catalog::UploadReceiptOutcome::Committed(
                                        receipt,
                                    ) = c
                                        .active_upload_receipt(&intent.request(), route, 1 << 20)
                                        .await
                                        .unwrap()
                                    else {
                                        panic!("original shared receipt lost")
                                    };
                                    assert_eq!(receipt.receipt, *original);
                                }
                                std::fs::remove_dir_all(root).unwrap();
                                return;
                            }
                            if fault == 3 {
                                let trace = device.command_log();
                                assert!(!trace[before..].contains(&opcode::WRITE_6));
                                assert!(!trace[before..].contains(&opcode::WRITE_FILEMARKS_6));
                                assert!(library.with_cartridge_mut(barcode, |cart| {
                                    cart.partitions[1].objects[start.block as usize] =
                                        original_records[0].clone();
                                }));
                            }
                            device.clear_faults();
                            let stale_epoch = next;
                            let stale_key = key;
                            library.reset_drive(0);
                            owner.claim.round += 1;
                            let tr = c.db.create_trx().unwrap();
                            store(
                                &tr,
                                &owner_key(namespace, &serial, &drive),
                                Record {
                                    claim: owner.claim,
                                    phase: Phase::Reading { volume: volume_id },
                                    densities: crate::tape::recall_density(0x5e),
                                    write_densities: crate::tape::recall_density(0x5e),
                                    write_after_unix_ms: None,
                                    recall_mount: None,
                                    identity_wait: false,
                                },
                            )
                            .unwrap();
                            tr.commit().await.unwrap();
                            key = owner.claim.reservation();
                            device.fixture_set_execution_guard(Some((owner.claim.round, 44)));
                            fence(&device, key).unwrap();
                            next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                            assert_ne!(next, stale_epoch);
                            let commands = device.command_log();
                            let stale = Box::pin(checkpoint(stale_epoch, stale_key)).await;
                            assert!(stale.is_err());
                            assert_eq!(commands, device.command_log());
                        }
                        let retry_start = device.command_log().len();
                        let result = Box::pin(checkpoint(next, key)).await;
                        if fault == 2 || fault == 4 {
                            assert!(result.is_err());
                            let trace = device.command_log();
                            assert!(!trace[retry_start..].contains(&opcode::WRITE_6));
                            assert!(!trace[retry_start..].contains(&opcode::WRITE_FILEMARKS_6));
                            assert_eq!(
                                c.observed_active_volume_index(&serial, volume_id)
                                    .await
                                    .unwrap(),
                                head
                            );
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        let index = result.unwrap();
                        assert_eq!(index.generation, head.generation + 1);
                        assert!(!index.incremental);
                        assert_eq!(index.location.start_block, packed.plan().end_block() + 1);
                        if fault == 1 || fault == 0 {
                            assert!(
                                !device.command_log()[retry_start..].contains(&opcode::WRITE_6)
                            );
                        }
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            index
                        );
                        assert!(
                            c.pending_deferred_body(&serial, route, next, volume_id, key)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        for (intent, original) in intents.iter().zip(&originals) {
                            assert_original_shared_receipt(&c, route, intent, original, barcode)
                                .await;
                            let path =
                                pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes())
                                    .unwrap();
                            assert!(
                                c.resolve_active_read_source_for_drive(
                                    &serial, &path, route, &owner
                                )
                                .await
                                .unwrap()
                                .is_some()
                            );
                        }
                        let after = device.command_log().len();
                        let replay = Box::pin(checkpoint(next, key)).await;
                        assert_eq!(replay.unwrap(), index);
                        assert!(!device.command_log()[after..].iter().any(|&op| matches!(
                            op,
                            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                        )));
                        assert_eq!(
                            c.publish_deferred_shared_group(&packed).await.unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); intents.len()]
                        );
                        if dp_only {
                            let tr = c.db.create_trx().unwrap();
                            assert_eq!(
                                active_volume::deferred_ip_debt_at(&tr, volume_id)
                                    .await
                                    .unwrap(),
                                Some(index)
                            );
                            assert!(
                                volume_write_binding::require_settled_eviction(
                                    &tr, &serial, volume_id, index
                                )
                                .await
                                .is_err()
                            );
                            drop(tr);
                            assert!(
                                library.cartridge(barcode).unwrap().partitions[0].objects
                                    == original_ip
                            );
                            if isolation_fault {
                                let error = TapeMonitorError {
                                    operation: "write".into(),
                                    cdb: vec![10, 0, 0, 0, 0, 0],
                                    observed_at: crate::ltfs::label::ltfs_time_now(),
                                    status: Some(2),
                                    sense_key: Some(3),
                                    asc: Some(0x11),
                                    ascq: Some(0),
                                    raw_sense: vec![0x72, 3, 0x11, 0, 0, 0, 0, 0],
                                    received_sense_len: 8,
                                    message: "模拟介质故障".into(),
                                };
                                let isolate = async {
                                    c.record_write_isolation(
                                        &serial,
                                        route,
                                        &owner,
                                        Some(next),
                                        Uuid::new_v4(),
                                        WriteFault::Volume,
                                        &error,
                                        None,
                                    )
                                    .await
                                    .map_err(|error| {
                                        crate::error::TapeError::Catalog(error.to_string())
                                    })?;
                                    Ok(())
                                };
                                let before = device.command_log().len();
                                assert!(
                                    Box::pin(
                                        c.fixture_checkpoint_deferred_shared_ip_catchup_after_body(
                                            &packed, route, next, key, &device, isolate,
                                        )
                                    )
                                    .await
                                    .is_err()
                                );
                                assert!(!device.command_log()[before..].iter().any(
                                    |&op| matches!(
                                        op,
                                        opcode::WRITE_6
                                            | opcode::WRITE_FILEMARKS_6
                                            | opcode::WRITE_ATTRIBUTE
                                    )
                                ));
                                let tr = c.db.create_trx().unwrap();
                                assert_eq!(
                                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                                        .await
                                        .unwrap(),
                                    Some(index)
                                );
                                assert!(
                                    tr.get(
                                        &active_volume::deferred_maintenance_key(volume_id),
                                        false
                                    )
                                    .await
                                    .unwrap()
                                    .is_none()
                                );
                                drop(tr);
                                assert!(c.active_write_restriction(&crate::managed_catalog::write_isolation::WriteRestrictionScope::Volume(volume_id)).await.unwrap().is_some());
                                assert!(
                                    library.cartridge(barcode).unwrap().partitions[0].objects
                                        == original_ip
                                );
                                std::fs::remove_dir_all(root).unwrap();
                                return;
                            }
                            if !catchup_fault {
                                // A corrupted retained-IP proof must block both
                                // historical reads and any forced maintenance CDB.
                                let plan_key = [
                                    PREFIX,
                                    b"shared-deferred/1/",
                                    b"checkpoint/",
                                    namespace.as_bytes(),
                                    volume_id.as_bytes(),
                                    packed.plan().group().as_bytes(),
                                ]
                                .concat();
                                let tr = c.db.create_trx().unwrap();
                                let saved =
                                    tr.get(&plan_key, false).await.unwrap().unwrap().to_vec();
                                assert_eq!(saved.len(), 382);
                                assert!(saved.starts_with(b"SCP2"));
                                let mut damaged = saved.clone();
                                damaged[255] ^= 1;
                                tr.set(&plan_key, &damaged);
                                tr.commit().await.unwrap();
                                let before = device.command_log();
                                assert!(
                                    c.observed_active_volume_generation(
                                        &serial,
                                        volume_id,
                                        index.generation
                                    )
                                    .await
                                    .is_err()
                                );
                                assert!(
                                    Box::pin(c.checkpoint_deferred_shared_ip_catchup(
                                        &packed, route, next, key, &device
                                    ))
                                    .await
                                    .is_err()
                                );
                                assert_eq!(device.command_log(), before);
                                let tr = c.db.create_trx().unwrap();
                                tr.set(&plan_key, &saved);
                                tr.commit().await.unwrap();

                                // A damaged old physical IP cannot be replaced
                                // merely by inferring its state from the good DP.
                                let ip_record = original_ip.len() - 2;
                                assert!(library.with_cartridge_mut(barcode, |cart| {
                                    let LogicalObject::Record(bytes) =
                                        &mut cart.partitions[0].objects[ip_record]
                                    else {
                                        panic!("expected original IP index record");
                                    };
                                    bytes[0] ^= 1;
                                }));
                                let before = device.command_log().len();
                                assert!(
                                    Box::pin(c.checkpoint_deferred_shared_ip_catchup(
                                        &packed, route, next, key, &device
                                    ))
                                    .await
                                    .is_err()
                                );
                                assert!(!device.command_log()[before..].iter().any(
                                    |&op| matches!(
                                        op,
                                        opcode::WRITE_6
                                            | opcode::WRITE_FILEMARKS_6
                                            | opcode::WRITE_ATTRIBUTE
                                    )
                                ));
                                let tr = c.db.create_trx().unwrap();
                                assert_eq!(
                                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                                        .await
                                        .unwrap(),
                                    Some(index)
                                );
                                drop(tr);
                                assert!(library.with_cartridge_mut(barcode, |cart| {
                                    cart.partitions[0].objects[ip_record] =
                                        original_ip[ip_record].clone();
                                }));
                            }
                            let original_dp = library.cartridge(barcode).unwrap().partitions[1]
                                .objects
                                .clone();
                            let before_forced = device.command_log();
                            assert!(
                                Box::pin(c.checkpoint_deferred_shared_group(
                                    &packed, route, next, key, &device
                                ))
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), before_forced);
                            let before_ordinary = device.command_log();
                            // Normal maintenance now dispatches authenticated shared IP
                            // catchup. A routine unadmitted turn still must issue no CDB.
                            assert_eq!(
                                Box::pin(c.checkpoint_deferred_maintenance_at(
                                    &serial,
                                    route,
                                    next,
                                    volume_id,
                                    key,
                                    &device,
                                    false,
                                    || false,
                                    chrono::Utc::now()
                                ))
                                .await
                                .unwrap(),
                                None
                            );
                            assert_eq!(device.command_log(), before_ordinary);
                            if catchup_fault {
                                let fault_start = device.command_log().len();
                                device.inject(Fault {
                                    opcode: opcode::WRITE_ATTRIBUTE,
                                    action: if catchup_extra {
                                        FaultAction::InvalidateMediumEvidence
                                    } else {
                                        FaultAction::HostError(3)
                                    },
                                    after: 0,
                                    remaining: 1,
                                });
                                assert!(
                                    Box::pin(c.checkpoint_deferred_shared_ip_catchup(
                                        &packed, route, next, key, &device
                                    ))
                                    .await
                                    .is_err()
                                );
                                if catchup_extra {
                                    let log = device.command_log();
                                    let mutations = log[fault_start..]
                                        .iter()
                                        .copied()
                                        .filter(|op| {
                                            matches!(
                                                *op,
                                                opcode::WRITE_6
                                                    | opcode::WRITE_FILEMARKS_6
                                                    | opcode::WRITE_ATTRIBUTE
                                            )
                                        })
                                        .collect::<Vec<_>>();
                                    assert_eq!(mutations.last(), Some(&opcode::WRITE_ATTRIBUTE));
                                    assert_eq!(
                                        mutations
                                            .iter()
                                            .filter(|&&op| op == opcode::WRITE_ATTRIBUTE)
                                            .count(),
                                        1
                                    );
                                    assert_eq!(
                                        mutations
                                            .iter()
                                            .filter(|&&op| op == opcode::WRITE_6)
                                            .count(),
                                        1
                                    );
                                }
                                let tr = c.db.create_trx().unwrap();
                                assert_eq!(
                                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                                        .await
                                        .unwrap(),
                                    Some(index)
                                );
                                assert!(
                                    volume_write_binding::require_settled_eviction(
                                        &tr, &serial, volume_id, index
                                    )
                                    .await
                                    .is_err()
                                );
                                assert!(
                                    tr.get(
                                        &active_volume::deferred_maintenance_key(volume_id),
                                        false
                                    )
                                    .await
                                    .unwrap()
                                    .is_some()
                                );
                                if catchup_extra {
                                    let maintenance_key =
                                        active_volume::deferred_maintenance_key(volume_id);
                                    let saved = tr
                                        .get(&maintenance_key, false)
                                        .await
                                        .unwrap()
                                        .unwrap()
                                        .to_vec();
                                    assert_eq!(saved.len(), 323);
                                    assert_eq!(saved[32], 3);
                                    drop(tr);
                                    let mut different = saved.clone();
                                    different[32] = 2;
                                    different[139..147]
                                        .copy_from_slice(&(index.generation + 1).to_be_bytes());
                                    let eod = original_dp.len() as u64;
                                    different[148..156].copy_from_slice(&(eod + 1).to_be_bytes());
                                    different[221..229].copy_from_slice(&eod.to_be_bytes());
                                    let seal = Sha256::new()
                                        .chain_update(b"tape-rs/deferred-ip-maintenance/1")
                                        .chain_update(volume_id.as_bytes())
                                        .chain_update(&different[32..])
                                        .finalize();
                                    different[..32].copy_from_slice(&seal);
                                    let tr = c.db.create_trx().unwrap();
                                    tr.set(&maintenance_key, &different);
                                    tr.commit().await.unwrap();
                                    let before = device.command_log().len();
                                    assert!(
                                        Box::pin(c.checkpoint_deferred_shared_ip_catchup(
                                            &packed, route, next, key, &device
                                        ))
                                        .await
                                        .is_err()
                                    );
                                    assert!(!device.command_log()[before..].iter().any(
                                        |&op| matches!(
                                            op,
                                            opcode::WRITE_6
                                                | opcode::WRITE_FILEMARKS_6
                                                | opcode::WRITE_ATTRIBUTE
                                        )
                                    ));
                                    let tr = c.db.create_trx().unwrap();
                                    assert_eq!(
                                        tr.get(&maintenance_key, false)
                                            .await
                                            .unwrap()
                                            .unwrap()
                                            .as_ref(),
                                        different.as_slice()
                                    );
                                    tr.set(&maintenance_key, &saved);
                                    tr.commit().await.unwrap();
                                } else {
                                    drop(tr);
                                }
                                assert!(
                                    library.cartridge(barcode).unwrap().partitions[1].objects
                                        == original_dp
                                );
                                device.clear_faults();
                                library.reset_drive(0);
                                owner.claim.round += 1;
                                let tr = c.db.create_trx().unwrap();
                                store(
                                    &tr,
                                    &owner_key(namespace, &serial, &drive),
                                    Record {
                                        claim: owner.claim,
                                        phase: Phase::Reading { volume: volume_id },
                                        densities: crate::tape::recall_density(0x5e),
                                        write_densities: crate::tape::recall_density(0x5e),
                                        write_after_unix_ms: None,
                                        recall_mount: None,
                                        identity_wait: false,
                                    },
                                )
                                .unwrap();
                                tr.commit().await.unwrap();
                                key = owner.claim.reservation();
                                device.fixture_set_execution_guard(Some((owner.claim.round, 45)));
                                fence(&device, key).unwrap();
                                next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                            }
                            let catchup_start = device.command_log().len();
                            let caught_up = if catchup_fault && !catchup_extra {
                                // Idle maintenance must resume the same sealed original IP operation.
                                Box::pin(c.checkpoint_deferred_maintenance_at(
                                    &serial,
                                    route,
                                    next,
                                    volume_id,
                                    key,
                                    &device,
                                    false,
                                    || true,
                                    chrono::Utc::now(),
                                ))
                                .await
                                .unwrap()
                            } else {
                                Box::pin(c.checkpoint_deferred_shared_ip_catchup(
                                    &packed, route, next, key, &device,
                                ))
                                .await
                                .unwrap()
                            };
                            assert_eq!(caught_up, Some(index));
                            if catchup_fault {
                                assert!(
                                    !device.command_log()[catchup_start..]
                                        .contains(&opcode::WRITE_6)
                                );
                            }
                            assert!(
                                library.cartridge(barcode).unwrap().partitions[1].objects
                                    == original_dp
                            );
                            let tr = c.db.create_trx().unwrap();
                            assert!(
                                active_volume::deferred_ip_debt_at(&tr, volume_id)
                                    .await
                                    .unwrap()
                                    .is_none()
                            );
                            volume_write_binding::require_settled_eviction(
                                &tr, &serial, volume_id, index,
                            )
                            .await
                            .unwrap();
                            drop(tr);
                            let after_catchup = device.command_log();
                            assert_eq!(
                                Box::pin(c.checkpoint_deferred_shared_ip_catchup(
                                    &packed, route, next, key, &device
                                ))
                                .await
                                .unwrap(),
                                None
                            );
                            assert_eq!(device.command_log(), after_catchup);
                            let after_catchup = device.command_log().len();
                            assert_eq!(
                                Box::pin(c.checkpoint_deferred_shared_group(
                                    &packed, route, next, key, &device
                                ))
                                .await
                                .unwrap(),
                                index
                            );
                            assert!(!device.command_log()[after_catchup..].iter().any(
                                |&op| matches!(
                                    op,
                                    opcode::WRITE_6
                                        | opcode::WRITE_FILEMARKS_6
                                        | opcode::WRITE_ATTRIBUTE
                                )
                            ));
                            for (intent, original) in intents.iter().zip(&originals) {
                                assert_original_shared_receipt(
                                    &c, route, intent, original, barcode,
                                )
                                .await;
                            }
                        }
                        if catchup_fault && !catchup_extra {
                            run_normal_shared_reader(&normal_members, "settled");
                        }
                        let cartridge = library.cartridge(barcode).unwrap();
                        assert_eq!(
                            &cartridge.partitions[1].objects
                                [start.block as usize..packed.plan().end_block() as usize],
                            original_records.as_slice()
                        );
                        let mounted = LtfsVolume::mount(&device).unwrap();
                        assert_eq!(
                            mounted
                                .recovery()
                                .dp
                                .last_index
                                .as_ref()
                                .unwrap()
                                .index
                                .generation,
                            index.generation
                        );
                        assert_eq!(
                            mounted
                                .recovery()
                                .ip
                                .last_index
                                .as_ref()
                                .unwrap()
                                .index
                                .generation,
                            index.generation
                        );
                        for (intent, expected) in intents.iter().zip(&bodies) {
                            let mut actual = Vec::new();
                            mounted
                                .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut actual)
                                .unwrap();
                            assert_eq!(&actual, expected);
                        }
                        if reclaim_after_checkpoint {
                            c.confirm_recovered_writer(
                                &serial,
                                route,
                                next,
                                index,
                                mounted.append_position(),
                            )
                            .await
                            .unwrap();
                            assert_shared_volume_migration(
                                &device,
                                mounted.label(),
                                reservation,
                                &bodies,
                            );
                            drop(mounted);
                            Box::pin(c.assert_shared_reclaim(
                                route,
                                barcode,
                                &intents,
                                owner,
                                next,
                                library,
                                &root,
                                pair.then_some((alternate_barcode, alternate_drive)),
                                all_live.then_some(bodies.as_slice()),
                            ))
                            .await;
                            if all_live {
                                Box::pin(assert_migrated_shared_versions(
                                    &c,
                                    route,
                                    &intents,
                                    &originals,
                                    barcode,
                                    alternate_barcode,
                                ))
                                .await;
                            }
                            if paged_reclaim {
                                Box::pin(assert_reclaimed_paged_receipt_requires_checkpoint(
                                    &c,
                                    route,
                                    &intents[1],
                                    &originals[1],
                                ))
                                .await;
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if fault == 0 {
                            if !dp_only {
                                run_normal_shared_reader(&normal_members, "settled");
                                let settlement = [
                                    PREFIX,
                                    b"shared-deferred/1/settled/",
                                    namespace.as_bytes(),
                                    volume_id.as_bytes(),
                                    packed.plan().group().as_bytes(),
                                ]
                                .concat();
                                let tr = c.db.create_trx().unwrap();
                                let original =
                                    tr.get(&settlement, false).await.unwrap().unwrap().to_vec();
                                let mut corrupt = original.clone();
                                corrupt[40] ^= 1;
                                tr.set(&settlement, &corrupt);
                                tr.commit().await.unwrap();
                                run_normal_shared_reader(&normal_members, "damaged");
                                let tr = c.db.create_trx().unwrap();
                                tr.set(&settlement, &original);
                                tr.commit().await.unwrap();
                                let intent = &intents[0];
                                let admission = [
                                    crate::managed_catalog::key(BODY_LAYOUT_KIND),
                                    namespace.as_bytes().to_vec(),
                                    vec![10],
                                    volume_id.as_bytes().to_vec(),
                                    intent.request_epoch.to_be_bytes().to_vec(),
                                    intent.operation_id.as_bytes().to_vec(),
                                ]
                                .concat();
                                for contradictory in [
                                    admission,
                                    crate::managed_catalog::requests::intent_key(&originals[0]),
                                    crate::managed_catalog::reservation::path_key_for(
                                        namespace,
                                        intent.parent,
                                        &intent.name,
                                    ),
                                ] {
                                    let tr = c.db.create_trx().unwrap();
                                    assert!(tr.get(&contradictory, false).await.unwrap().is_none());
                                    tr.set(&contradictory, b"orphan retired original");
                                    tr.commit().await.unwrap();
                                    run_normal_shared_reader(&normal_members, "damaged");
                                    let tr = c.db.create_trx().unwrap();
                                    tr.clear(&contradictory);
                                    tr.commit().await.unwrap();
                                }
                                run_normal_shared_reader(&normal_members, "settled");
                            }
                            let first = &intents[0];
                            let tr = c.db.create_trx().unwrap();
                            assert!(
                                crate::managed_catalog::requests::fixture_expire_request_window_at(
                                    &tr, namespace
                                )
                                .await
                                .unwrap()
                                    >= intents.len()
                            );
                            tr.commit().await.unwrap();
                            for intent in &intents {
                                assert!(matches!(
                                    c.active_upload_receipt(&intent.request(), route, 1 << 20)
                                        .await
                                        .unwrap(),
                                    crate::managed_catalog::UploadReceiptOutcome::Rejected(
                                        PublishOutcome::RequestExpired
                                    )
                                ));
                                let path = pool_catalog_path(
                                    pool.id,
                                    intent.ltfs_path().unwrap().as_bytes(),
                                )
                                .unwrap();
                                assert!(
                                    c.resolve_active_read_source_for_drive(
                                        &serial, &path, route, &owner
                                    )
                                    .await
                                    .unwrap()
                                    .is_some()
                                );
                            }
                            assert_eq!(
                                c.observed_active_volume_generation(
                                    &serial,
                                    volume_id,
                                    index.generation
                                )
                                .await
                                .unwrap(),
                                Some(index)
                            );
                            let member_key = [
                                PREFIX,
                                b"shared-deferred-source/1/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                &first.request_epoch.to_be_bytes(),
                                first.operation_id.as_bytes(),
                            ]
                            .concat();
                            let publication_key = [
                                PREFIX,
                                b"shared-deferred/1/",
                                b"published/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                packed.plan().group().as_bytes(),
                            ]
                            .concat();
                            let settlement_key = [
                                PREFIX,
                                b"shared-deferred/1/",
                                b"settled/",
                                namespace.as_bytes(),
                                volume_id.as_bytes(),
                                packed.plan().group().as_bytes(),
                            ]
                            .concat();
                            for corrupt_key in [member_key, publication_key, settlement_key] {
                                let tr = c.db.create_trx().unwrap();
                                let original =
                                    tr.get(&corrupt_key, false).await.unwrap().unwrap().to_vec();
                                if original.starts_with(b"SDS1") {
                                    let mut value = original.clone();
                                    value[51] ^= 1;
                                    tr.set(&corrupt_key, &value);
                                } else if original.starts_with(b"SCS") {
                                    let mut value = original.clone();
                                    let eod = u64::from_be_bytes(value[36..44].try_into().unwrap());
                                    value[36..44].copy_from_slice(&(eod + 1).to_be_bytes());
                                    tr.set(&corrupt_key, &value);
                                } else {
                                    tr.clear(&corrupt_key);
                                }
                                tr.commit().await.unwrap();
                                assert!(
                                    c.observed_active_volume_generation(
                                        &serial,
                                        volume_id,
                                        index.generation
                                    )
                                    .await
                                    .is_err()
                                );
                                let path = pool_catalog_path(
                                    pool.id,
                                    first.ltfs_path().unwrap().as_bytes(),
                                )
                                .unwrap();
                                assert!(
                                    c.resolve_active_read_source_for_drive(
                                        &serial, &path, route, &owner
                                    )
                                    .await
                                    .is_err()
                                );
                                let tr = c.db.create_trx().unwrap();
                                tr.set(&corrupt_key, &original);
                                tr.commit().await.unwrap();
                                assert_eq!(
                                    c.observed_active_volume_generation(
                                        &serial,
                                        volume_id,
                                        index.generation
                                    )
                                    .await
                                    .unwrap(),
                                    Some(index)
                                );
                            }
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    if case == BodyCase::SharedDeferredPublish {
                        let last = intents.last().unwrap();
                        let child = child_key(last.namespace, last.parent, &last.name);
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&child, Uuid::new_v4().as_bytes());
                        tr.commit().await.unwrap();
                        assert!(c.publish_deferred_shared_group(&packed).await.is_err());
                        for intent in &intents[..intents.len() - 1] {
                            let path =
                                pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes())
                                    .unwrap();
                            assert!(
                                c.resolve_active_metadata_for_route(&serial, &path, route)
                                    .await
                                    .unwrap()
                                    .is_none()
                            );
                        }
                        let tr = c.db.create_trx().unwrap();
                        tr.clear(&child);
                        tr.commit().await.unwrap();
                        assert_eq!(
                            c.publish_deferred_shared_group(&packed).await.unwrap(),
                            vec![PublishOutcome::Applied(1); intents.len()]
                        );
                        assert_eq!(
                            c.publish_deferred_shared_group(&packed).await.unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); intents.len()]
                        );
                        assert_eq!(device.command_log(), trace);
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            head
                        );
                        for intent in &intents {
                            assert!(
                                matches!(c.active_upload_receipt(&intent.request(), route, 1 << 20).await.unwrap(), crate::managed_catalog::UploadReceiptOutcome::Committed(original) if original.version == 1)
                            );
                            let path =
                                pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes())
                                    .unwrap();
                            let source = c
                                .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                                .await
                                .unwrap()
                                .unwrap();
                            let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
                            assert_eq!(
                                layout.extents(),
                                packed
                                    .plan()
                                    .members()
                                    .iter()
                                    .find(|member| member.intent() == intent)
                                    .unwrap()
                                    .extents()
                            );
                        }
                        let crossing = &intents[1];
                        let path =
                            pool_catalog_path(pool.id, crossing.ltfs_path().unwrap().as_bytes())
                                .unwrap();
                        let source = c
                            .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                            .await
                            .unwrap()
                            .unwrap();
                        let binding = source.layout_binding().unwrap();
                        let digest_key = body_layouts::fixture_range_key(binding, 0).unwrap();
                        let tr = c.db.create_trx().unwrap();
                        let digest = tr.get(&digest_key, false).await.unwrap().unwrap().to_vec();
                        let mut damaged = digest.clone();
                        damaged[0] ^= 1;
                        tr.set(&digest_key, &damaged);
                        tr.commit().await.unwrap();
                        assert!(
                            c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                                .await
                                .is_err()
                        );
                        assert!(
                            c.active_upload_receipt(&intents[0].request(), route, 1 << 20)
                                .await
                                .is_err()
                        );
                        assert!(c.publish_deferred_shared_group(&packed).await.is_err());
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&digest_key, &digest);
                        tr.commit().await.unwrap();
                        assert_eq!(
                            c.publish_deferred_shared_group(&packed).await.unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); intents.len()]
                        );
                        assert_eq!(device.command_log(), trace);
                        drop(volume);
                        Box::pin(crate::daemon::drive::fixture_http_deferred_singleton(
                            crate::daemon::executor::DeviceCatalog {
                                catalog: std::sync::Arc::new(c),
                                serial: serial.clone(),
                                route,
                                storage: Default::default(),
                            },
                            owner,
                            epoch,
                            pool.id,
                            crate::daemon::file_service::FileService::new(root.join("spool"))
                                .unwrap(),
                            library,
                            0,
                            false,
                            false,
                            false,
                            false,
                            false,
                            true,
                            None,
                        ))
                        .await;
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    assert!(!volume.writable());
                    assert!(c.cancel_deferred_shared_records(&packed).await.is_err());
                    assert!(
                        c.append_deferred_shared_group(&mut volume, &packed)
                            .await
                            .is_err()
                    );
                    assert_eq!(device.command_log(), trace);
                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            crate::managed_catalog::ActiveUploadProgress::Pending
                        );
                    }
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                if case == BodyCase::SharedDeferredAdmission {
                    c.fixture_deferred_shared_lose_issue_reply(&volume, &packed)
                        .await
                        .unwrap();
                    assert!(c.cancel_deferred_shared_records(&packed).await.is_err());
                    assert!(
                        c.append_deferred_shared_group(&mut volume, &packed)
                            .await
                            .is_err()
                    );
                    assert!(
                        c.deferred_shared_body_proof(&packed)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert_eq!(remaining().await, before - (1 << 20));
                }
                let trace = device.command_log();
                assert!(!trace[commands.len()..].contains(&crate::scsi::cdb::opcode::WRITE_6));
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            if case != BodyCase::Shared {
                let tail = if case == BodyCase::SharedPadded {
                    SharedTail::ZeroPadded
                } else {
                    SharedTail::Short
                };
                let plan =
                    SharedRecordPlan::new(route, Uuid::new_v4(), &start, &intents, tail).unwrap();
                let budget = plan.storage_bytes();
                let packed =
                    PackedSharedRecords::fill(plan, bodies.iter().map(Vec::as_slice), budget)
                        .unwrap();
                // Admission debits physical bytes once, regardless of
                // exact replay and zero-length members.
                let writer_key = [
                    PREFIX,
                    b"drive-write-owner/1/",
                    namespace.as_bytes(),
                    volume_id.as_bytes(),
                ]
                .concat();
                let remaining = || async {
                    let tr = c.db.create_trx().unwrap();
                    let raw = tr.get(&writer_key, false).await.unwrap().unwrap();
                    let writer: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                    writer["space"]["remaining"].as_u64().unwrap()
                };
                let before = remaining().await;
                if case == BodyCase::SharedRecover {
                    // Unsupported/unguarded transports must avoid creating an
                    // issued reservation and leave the ordinary session usable.
                    let commands = device.command_log();
                    device.fixture_set_execution_guard(None);
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert_eq!(device.command_log(), commands);
                    assert_eq!(remaining().await, before);
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(volume.writable());
                    device.fixture_set_execution_guard(Some((101, 42)));
                    let mut frontier = key(BODY_LAYOUT_KIND);
                    frontier.extend_from_slice(namespace.as_bytes());
                    frontier.push(17);
                    frontier.extend_from_slice(volume_id.as_bytes());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&frontier, b"orphan frontier");
                    tr.commit().await.unwrap();
                    assert!(c.reserve_active_shared_records(&packed).await.is_err());
                    assert_eq!(remaining().await, before);
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&frontier);
                    tr.commit().await.unwrap();
                }
                c.reserve_active_shared_records(&packed).await.unwrap();
                let physical_bytes = packed
                    .records()
                    .map(|record| record.len() as u64)
                    .sum::<u64>();
                assert_eq!(remaining().await, before - physical_bytes);
                c.reserve_active_shared_records(&packed).await.unwrap();
                assert_eq!(remaining().await, before - physical_bytes);
                if matches!(
                    case,
                    BodyCase::SharedIsolated | BodyCase::SharedPostBodyIsolated
                ) {
                    use crate::managed_catalog::WriteFault;
                    let error = TapeMonitorError {
                        operation: "write".into(),
                        cdb: vec![10, 0, 0, 0, 0, 0],
                        observed_at: crate::ltfs::label::ltfs_time_now(),
                        status: Some(2),
                        sense_key: Some(3),
                        asc: Some(0x11),
                        ascq: Some(0),
                        raw_sense: vec![0x72, 3, 0x11, 0, 0, 0, 0, 0],
                        received_sense_len: 8,
                        message: "模拟介质故障".into(),
                    };
                    let isolate = async {
                        c.record_write_isolation(
                            &serial,
                            route,
                            &owner,
                            Some(epoch),
                            Uuid::new_v4(),
                            WriteFault::Volume,
                            &error,
                            None,
                        )
                        .await
                        .map_err(|e| crate::error::TapeError::Catalog(e.to_string()))?;
                        Ok(())
                    };
                    if case == BodyCase::SharedPostBodyIsolated {
                        let before = device.command_log().len();
                        assert!(
                            c.fixture_append_shared_after_body(&mut volume, &packed, isolate)
                                .await
                                .is_err()
                        );
                        let commands = device.command_log();
                        assert_eq!(
                            commands[before..]
                                .iter()
                                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                                .count(),
                            2
                        );
                        assert!(
                            c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                                .await
                                .unwrap()
                                .is_some()
                        );
                    } else {
                        isolate.await.unwrap();
                        let commands = device.command_log();
                        assert!(c.reserve_active_shared_records(&packed).await.is_err());
                        assert!(c.begin_shared_execution(&packed).await.is_err());
                        assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                        assert_eq!(device.command_log(), commands);
                    }
                } else if matches!(
                    case,
                    BodyCase::SharedFakeBodyBarrier | BodyCase::SharedFakeS4Barrier
                ) {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    let before = device.command_log().len();
                    let result = if case == BodyCase::SharedFakeS4Barrier {
                        let after_body = async {
                            device.inject(Fault {
                                opcode: opcode::WRITE_FILEMARKS_6,
                                action: FaultAction::GoodShort(0),
                                after: 2,
                                remaining: 1,
                            });
                            Ok(())
                        };
                        c.fixture_append_shared_after_body(&mut volume, &packed, after_body)
                            .await
                    } else {
                        device.inject(Fault {
                            opcode: opcode::WRITE_FILEMARKS_6,
                            action: FaultAction::GoodShort(0),
                            after: 0,
                            remaining: 1,
                        });
                        c.append_shared_group(&mut volume, &packed).await
                    };
                    assert!(result.is_err());
                    let commands = device.command_log();
                    assert_eq!(
                        commands[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_6)
                            .count(),
                        if case == BodyCase::SharedFakeS4Barrier {
                            3
                        } else {
                            2
                        }
                    );
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    let issued_key = [
                        PREFIX,
                        b"shared-record-issued/1/",
                        namespace.as_bytes(),
                        volume_id.as_bytes(),
                        packed.plan().group().as_bytes(),
                    ]
                    .concat();
                    let tr = c.db.create_trx().unwrap();
                    assert!(
                        tr.get(&issued_key, false)
                            .await
                            .unwrap()
                            .unwrap()
                            .starts_with(b"SRR1")
                    );
                    drop(tr);
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            crate::managed_catalog::ActiveUploadProgress::Pending
                        );
                        assert!(c.cancel_active_file_reservation(intent).await.is_err());
                    }
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert_eq!(device.command_log(), commands);
                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                } else if case == BodyCase::SharedBodyWriteChanged {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    device.inject(Fault {
                        opcode: opcode::WRITE_6,
                        action: FaultAction::InvalidateMediumEvidence,
                        after: 0,
                        remaining: 1,
                    });
                    let before = device.command_log().len();
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    let commands = device.command_log();
                    assert_eq!(
                        commands[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_6)
                            .count(),
                        1
                    );
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    let cartridge = library.cartridge(barcode).unwrap();
                    assert!(matches!(
                        &cartridge.partitions[1].objects[start.block as usize],
                        LogicalObject::Record(_)
                    ));
                    let issued_key = [
                        PREFIX,
                        b"shared-record-issued/1/",
                        namespace.as_bytes(),
                        volume_id.as_bytes(),
                        packed.plan().group().as_bytes(),
                    ]
                    .concat();
                    let tr = c.db.create_trx().unwrap();
                    let issued = tr.get(&issued_key, false).await.unwrap().unwrap();
                    assert!(issued.starts_with(b"SRR1"));
                    drop(tr);
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            crate::managed_catalog::ActiveUploadProgress::Pending
                        );
                        assert!(c.cancel_active_file_reservation(intent).await.is_err());
                    }
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert_eq!(device.command_log(), commands);

                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                } else if case == BodyCase::SharedS4WriteChanged {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    let after_body = async {
                        device.inject(Fault {
                            opcode: opcode::WRITE_6,
                            action: FaultAction::InvalidateMediumEvidence,
                            after: 0,
                            remaining: 1,
                        });
                        Ok(())
                    };
                    let before = device.command_log().len();
                    assert!(
                        c.fixture_append_shared_after_body(&mut volume, &packed, after_body)
                            .await
                            .is_err()
                    );
                    let commands = device.command_log();
                    assert_eq!(
                        commands[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_6)
                            .count(),
                        3
                    );
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    let cartridge = library.cartridge(barcode).unwrap();
                    assert!(matches!(
                        &cartridge.partitions[1].objects[(packed.plan().end_block() + 1) as usize],
                        LogicalObject::Record(_)
                    ));
                    let issued_key = [
                        PREFIX,
                        b"shared-record-issued/1/",
                        namespace.as_bytes(),
                        volume_id.as_bytes(),
                        packed.plan().group().as_bytes(),
                    ]
                    .concat();
                    let tr = c.db.create_trx().unwrap();
                    let issued = tr.get(&issued_key, false).await.unwrap().unwrap();
                    assert!(issued.starts_with(b"SRR1"));
                    drop(tr);
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            crate::managed_catalog::ActiveUploadProgress::Pending
                        );
                        assert!(c.cancel_active_file_reservation(intent).await.is_err());
                    }
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert_eq!(device.command_log(), commands);

                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                } else if case == BodyCase::SharedS4EodChanged {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    let after_body = async {
                        device.inject(Fault {
                            opcode: opcode::LOCATE_16,
                            action: FaultAction::InvalidateMediumEvidence,
                            after: 0,
                            remaining: 1,
                        });
                        Ok(())
                    };
                    let before = device.command_log().len();
                    assert!(
                        c.fixture_append_shared_after_body(&mut volume, &packed, after_body)
                            .await
                            .is_err()
                    );
                    let commands = device.command_log();
                    assert_eq!(
                        commands[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_6)
                            .count(),
                        3
                    );
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                } else if case == BodyCase::SharedMediumChanged {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    device.inject(Fault {
                        opcode: opcode::LOCATE_16,
                        action: FaultAction::InvalidateMediumEvidence,
                        after: 0,
                        remaining: 1,
                    });
                    let before = device.command_log().len();
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert!(!device.command_log()[before..].contains(&opcode::WRITE_6));
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                } else if matches!(
                    case,
                    BodyCase::SharedUnobserved
                        | BodyCase::SharedRecover
                        | BodyCase::SharedRecoverObserved
                        | BodyCase::SharedRecoverCorrupt
                ) {
                    c.fixture_append_shared_without_observation(&mut volume, &packed)
                        .await
                        .unwrap();
                    let current = ActiveIndexIdentity::from(
                        volume.verified_committed_index_construct().unwrap(),
                    );
                    let mut different = current;
                    different.sha256[0] ^= 1;
                    let eod = volume.confirm_drive_tail().unwrap();
                    for candidate in [different, current] {
                        assert!(
                            c.record_active_volume_index_with_tail(
                                &serial,
                                epoch,
                                volume_id,
                                packed.plan().group(),
                                head,
                                candidate,
                                intents.len() as u64,
                                Some(eod)
                            )
                            .await
                            .is_err()
                        );
                    }
                    if matches!(
                        case,
                        BodyCase::SharedRecover
                            | BodyCase::SharedRecoverObserved
                            | BodyCase::SharedRecoverCorrupt
                    ) {
                        drop(volume);
                        if case == BodyCase::SharedRecoverCorrupt {
                            assert!(library.with_cartridge_mut(barcode, |tape| {
                                let LogicalObject::Record(bytes) = &mut tape.partitions[1].objects
                                    [packed.plan().start_block() as usize]
                                else {
                                    panic!("expected shared record")
                                };
                                bytes[0] ^= 1;
                            }));
                        }
                        library.reset_drive(0);
                        owner.claim.round += 1;
                        let tr = c.db.create_trx().unwrap();
                        store(
                            &tr,
                            &owner_key(namespace, &serial, &drive),
                            Record {
                                claim: owner.claim,
                                phase: Phase::Reading { volume: volume_id },
                                densities: 1,
                                write_densities: 1,
                                write_after_unix_ms: None,
                                recall_mount: None,
                                identity_wait: false,
                            },
                        )
                        .unwrap();
                        tr.commit().await.unwrap();
                        let key = owner.claim.reservation();
                        device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                        fence(&device, key).unwrap();
                        let next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                        assert_ne!(epoch, next);
                        assert!(
                            c.pending_deferred_body(&serial, route, next, volume_id, key)
                                .await
                                .is_err()
                        );
                        if case == BodyCase::SharedRecover {
                            let mut frontier = crate::managed_catalog::key(BODY_LAYOUT_KIND);
                            frontier.extend_from_slice(namespace.as_bytes());
                            frontier.push(17);
                            frontier.extend_from_slice(volume_id.as_bytes());
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&frontier, b"orphan frontier");
                            tr.commit().await.unwrap();
                            let commands = device.command_log();
                            assert!(
                                crate::daemon::media_write::discover_writer_body_recovery(
                                    &c, &serial, route, next, volume_id, key,
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), commands);
                            assert_eq!(
                                c.observed_active_volume_index(&serial, volume_id)
                                    .await
                                    .unwrap(),
                                head
                            );
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(&frontier);
                            tr.commit().await.unwrap();
                        }
                        let recovery = crate::daemon::media_write::discover_writer_body_recovery(
                            &c, &serial, route, next, volume_id, key,
                        )
                        .await
                        .unwrap();
                        let crate::daemon::media_write::WriterBodyRecovery::Shared(expected) =
                            recovery
                        else {
                            panic!("expected confirmed shared writer recovery")
                        };
                        assert_eq!(expected, current);
                        let mut mounted = LtfsVolume::mount(&device).unwrap();
                        mounted.set_reservation_guard(Some(key));
                        let commands = device.command_log().len();
                        let recovered = if case == BodyCase::SharedRecoverObserved {
                            // Stop after the exact observation commits, as if its
                            // response had been lost before publication.
                            let committed = Box::pin(
                                crate::daemon::media_write::recover_sealed_active_media_batch(
                                    &c, mounted, &serial, next,
                                ),
                            )
                            .await
                            .unwrap();
                            drop(committed);
                            assert!(matches!(
                                crate::daemon::media_write::discover_writer_body_recovery(
                                    &c, &serial, route, next, volume_id, key,
                                )
                                .await
                                .unwrap(),
                                crate::daemon::media_write::WriterBodyRecovery::Ordinary
                            ));
                            let mut remounted = LtfsVolume::mount(&device).unwrap();
                            remounted.set_reservation_guard(Some(key));
                            crate::daemon::media_write::reconcile_active_media_on_takeover(
                                &c, remounted, &serial, next,
                            )
                            .await
                        } else {
                            Box::pin(crate::daemon::media_write::recover_confirmed_shared_writer(
                                &c, mounted, &serial, route, next, expected,
                            ))
                            .await
                        };
                        if case == BodyCase::SharedRecoverCorrupt {
                            assert!(recovered.is_err());
                            assert_eq!(
                                c.observed_active_volume_index(&serial, volume_id)
                                    .await
                                    .unwrap(),
                                head
                            );
                            assert!(
                                c.pending_shared_records(&serial, route, next, volume_id, key)
                                    .await
                                    .unwrap()
                                    .is_some()
                            );
                            let trace = device.command_log();
                            assert!(
                                !trace[commands..].contains(&crate::scsi::cdb::opcode::WRITE_6)
                            );
                            assert!(
                                !trace[commands..]
                                    .contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                            );
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        let _published = recovered.unwrap();
                        let trace = device.command_log();
                        assert!(!trace[commands..].contains(&crate::scsi::cdb::opcode::WRITE_6));
                        assert!(
                            !trace[commands..]
                                .contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                        );
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            current
                        );
                        assert!(
                            c.pending_shared_records(&serial, route, next, volume_id, key)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        for intent in &intents {
                            assert!(matches!(
                                c.active_upload_progress(&intent.request(), route)
                                    .await
                                    .unwrap(),
                                crate::managed_catalog::ActiveUploadProgress::Terminal(_)
                            ));
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    // Change a real LTFS byte offset without changing the
                    // generation, UID, logical size or digest attributes.
                    let mut corrupt = volume.index().clone();
                    let node = corrupt
                        .root
                        .files
                        .iter_mut()
                        .find(|node| node.name == "shared-0")
                        .unwrap();
                    node.extents[0].byte_offset += 1;
                    let xml = corrupt.to_xml().unwrap();
                    assert!(xml.len() <= 512 << 10);
                    drop(volume);
                    assert!(library.with_cartridge_mut(barcode, |tape| {
                        tape.partitions[1].objects[current.location.start_block as usize] =
                            LogicalObject::Record(xml.to_vec());
                    }));
                    let mut mounted = LtfsVolume::mount(&device).unwrap();
                    mounted.set_reservation_guard(Some(reservation));
                    let changed = ActiveIndexIdentity::from(
                        mounted.verified_committed_index_construct().unwrap(),
                    );
                    assert_eq!(changed.generation, current.generation);
                    assert_ne!(changed.sha256, current.sha256);
                    assert!(
                        Box::pin(
                            crate::daemon::media_write::recover_sealed_active_media_batch(
                                &c, mounted, &serial, epoch
                            )
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                } else if matches!(
                    case,
                    BodyCase::SharedFailed | BodyCase::SharedS4Failed | BodyCase::SharedShortS4
                ) {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    device.inject(Fault {
                        opcode: opcode::WRITE_6,
                        action: if case == BodyCase::SharedShortS4 {
                            FaultAction::GoodShort(1)
                        } else {
                            FaultAction::HostError(3)
                        },
                        after: if case != BodyCase::SharedFailed { 2 } else { 1 },
                        remaining: 1,
                    });
                    let before = device.command_log().len();
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert!(!volume.writable());
                    let after = device.command_log();
                    let expected_writes = if case != BodyCase::SharedFailed { 3 } else { 2 };
                    assert_eq!(
                        after[before..]
                            .iter()
                            .filter(|&&op| op == opcode::WRITE_6)
                            .count(),
                        expected_writes
                    );
                    assert!(c.append_shared_group(&mut volume, &packed).await.is_err());
                    assert_eq!(device.command_log(), after);
                    assert!(
                        crate::daemon::media_write::discover_writer_body_recovery(
                            &c,
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                        )
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log(), after);
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            crate::managed_catalog::ActiveUploadProgress::Pending
                        );
                        assert!(c.cancel_active_file_reservation(intent).await.is_err());
                    }
                } else {
                    let committed = Box::pin(
                        crate::daemon::media_write::commit_shared_media_group(&c, volume, &packed),
                    )
                    .await
                    .unwrap();
                    let committed = Box::pin(
                        crate::daemon::media_write::publish_active_media_batch(&c, committed),
                    )
                    .await
                    .unwrap();
                    let cartridge = library.cartridge(barcode).unwrap();
                    let bytes = if tail == SharedTail::ZeroPadded {
                        512 << 10
                    } else {
                        (50 << 10)
                            + if case == BodyCase::SharedLifecycle {
                                99
                            } else {
                                0
                            }
                    };
                    assert!(
                        matches!(&cartridge.partitions[1].objects[start.block as usize + 1],
                        LogicalObject::Record(record) if record.len() == bytes && record[..50 << 10] == bodies[1][100 << 10..] && record[50 << 10..].iter().all(|&byte| byte == if case == BodyCase::SharedLifecycle { 0x33 } else { 0 }))
                    );
                    for (intent, body) in intents.iter().zip(&bodies) {
                        let path = intent.ltfs_path().unwrap();
                        let file = committed
                            .files()
                            .iter()
                            .find(|file| file.receipt.file_id == intent.file_id)
                            .unwrap();
                        let mut actual = Vec::new();
                        committed
                            .volume()
                            .read_file_to_writer(&path, &mut actual)
                            .unwrap();
                        assert_eq!(&actual, body);
                        let commands = device.command_log();
                        for _ in 0..2 {
                            assert_eq!(
                                c.active_upload_result(&intent.request(), route)
                                    .await
                                    .unwrap(),
                                Some(PublishOutcome::AlreadyApplied(1))
                            );
                            assert!(
                                matches!(c.active_upload_receipt(&intent.request(), route, 1 << 20).await.unwrap(),
                                crate::managed_catalog::UploadReceiptOutcome::Committed(original) if original.version == 1 && original.receipt == file.receipt)
                            );
                        }
                        assert_eq!(device.command_log(), commands);
                        let catalog_path = pool_catalog_path(pool.id, path.as_bytes()).unwrap();
                        let source = Box::pin(c.resolve_active_read_source_for_drive(
                            &serial,
                            &catalog_path,
                            route,
                            &owner,
                        ))
                        .await
                        .unwrap()
                        .unwrap();
                        let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
                        assert_eq!(
                            layout.extents(),
                            committed.volume().index().find_file(&path).unwrap().extents
                        );
                        let mut read = Vec::new();
                        crate::ltfs::volume::read_extent_plan_to_writer(
                            &device,
                            committed.volume().label(),
                            &path,
                            intent.expected_size,
                            layout.extents().iter().cloned().map(Ok),
                            &mut read,
                        )
                        .unwrap();
                        assert_eq!(&read, body);
                        if body.len() == 150 << 10 {
                            use crate::daemon::media_read::range::{
                                RangeRequest, RangeWriter, pipe,
                            };
                            use std::sync::Arc;
                            use std::time::Duration;
                            use tokio::sync::Semaphore;
                            let request = RangeRequest {
                                file: intent.file_id,
                                version: 1,
                                start: (100 << 10) - 1,
                                end: (100 << 10) + 1,
                            };
                            let checksums = c
                                .read_range_checksums(
                                    source.layout_binding().unwrap(),
                                    request.start,
                                    request.end,
                                )
                                .await
                                .unwrap()
                                .unwrap();
                            let permit =
                                Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
                            let (output, mut receiver) = pipe(permit, Duration::from_secs(5));
                            let range = RangeWriter::stream(
                                request,
                                checksums,
                                intent.expected_size,
                                &output,
                                |writer| {
                                    crate::ltfs::volume::read_extent_plan_to_writer(
                                        &device,
                                        committed.volume().label(),
                                        &path,
                                        intent.expected_size,
                                        layout.extents().iter().cloned().map(Ok),
                                        writer,
                                    )?;
                                    Ok(())
                                },
                            )
                            .unwrap();
                            assert_eq!(range.as_ref(), &body[(100 << 10) - 1..(100 << 10) + 1]);
                            assert!(receiver.try_recv().is_err());
                        }
                    }
                    assert!(
                        c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    if case == BodyCase::SharedLifecycle {
                        assert_shared_volume_migration(
                            &device,
                            committed.volume().label(),
                            reservation,
                            &bodies,
                        );
                        drop(committed);
                        Box::pin(c.assert_shared_reclaim(
                            route, barcode, &intents, owner, epoch, library, &root, None, None,
                        ))
                        .await;
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    if case == BodyCase::SharedHot {
                        let mut hot = committed.into_volume();
                        let current = ActiveIndexIdentity::from(
                            hot.verified_committed_index_construct().unwrap(),
                        );
                        crate::tape::commands::TapeDrive::new(&device)
                            .locate_eod(1)
                            .unwrap();
                        let eod = hot.confirm_drive_tail().unwrap();
                        c.record_drive_write_space(
                            &serial,
                            route,
                            epoch,
                            current,
                            8 << 30,
                            Confirmed(eod),
                        )
                        .await
                        .unwrap();
                        let start = hot.body_append_start().unwrap();
                        let mut next_intents = Vec::new();
                        for (i, body) in bodies.iter().enumerate() {
                            let spec = ActiveUploadSpec {
                                pool_id: pool.id,
                                path: format!("/shared-hot-{i}").into_bytes(),
                                operation_id: Uuid::new_v4(),
                                expected_version: None,
                                size: body.len() as u64,
                                digest: ContentDigest::Sha256(Sha256::digest(body).into()),
                            };
                            next_intents.push(
                                c.prepare_active_upload(&serial, route, epoch, barcode, &spec)
                                    .await
                                    .unwrap(),
                            );
                        }
                        let plan = SharedRecordPlan::new(
                            route,
                            Uuid::new_v4(),
                            &start,
                            &next_intents,
                            SharedTail::Short,
                        )
                        .unwrap();
                        let budget = plan.storage_bytes();
                        let packed = PackedSharedRecords::fill(
                            plan,
                            bodies.iter().map(Vec::as_slice),
                            budget,
                        )
                        .unwrap();
                        let committed = Box::pin(
                            crate::daemon::media_write::commit_shared_media_group(&c, hot, &packed),
                        )
                        .await
                        .unwrap();
                        let committed = Box::pin(
                            crate::daemon::media_write::publish_active_media_batch(&c, committed),
                        )
                        .await
                        .unwrap();
                        for (intent, body) in next_intents.iter().zip(&bodies) {
                            let mut actual = Vec::new();
                            committed
                                .volume()
                                .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut actual)
                                .unwrap();
                            assert_eq!(&actual, body);
                        }
                    }
                }
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            // A failure on the second member must roll back the first
            // logical reservation and the physical group row.
            let mut rejected = intents.clone();
            rejected[1].request_epoch += 1;
            let plan =
                SharedRecordPlan::new(route, Uuid::new_v4(), &start, &rejected, SharedTail::Short)
                    .unwrap();
            let budget = plan.storage_bytes();
            let invalid =
                PackedSharedRecords::fill(plan, bodies.iter().map(Vec::as_slice), budget).unwrap();
            assert!(c.reserve_active_shared_records(&invalid).await.is_err());
            assert!(
                c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                c.active_upload_progress(&intents[0].request(), route)
                    .await
                    .unwrap(),
                crate::managed_catalog::ActiveUploadProgress::Ready
            );
            let plan =
                SharedRecordPlan::new(route, Uuid::new_v4(), &start, &intents, SharedTail::Short)
                    .unwrap();
            let budget = plan.storage_bytes();
            let packed =
                PackedSharedRecords::fill(plan, bodies.iter().map(Vec::as_slice), budget).unwrap();
            c.reserve_active_shared_records(&packed).await.unwrap();
            c.reserve_active_shared_records(&packed).await.unwrap();
            for intent in &intents {
                assert!(c.reserve_active_file(intent).await.is_err());
            }
            let mut different = start.clone();
            different.block += 1;
            let alternative = SharedRecordPlan::new(
                route,
                Uuid::new_v4(),
                &different,
                &intents,
                SharedTail::Short,
            )
            .unwrap();
            let alternative =
                PackedSharedRecords::fill(alternative, bodies.iter().map(Vec::as_slice), budget)
                    .unwrap();
            assert!(c.reserve_active_shared_records(&alternative).await.is_err());
            let loaded = c
                .pending_shared_records(&serial, route, epoch, volume_id, reservation)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(loaded.plan().encode(), packed.plan().encode());
            assert_eq!(loaded.proof().encode(), packed.record_proof().encode());
            // Simulate an interrupted shared WRITE. Recovery reads the media
            // and checks the saved proof, retaining both original claims.
            use crate::scsi::cdb::opcode;
            use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
            use crate::tape::commands::TapeDrive;
            let tape = TapeDrive::new(&device);
            tape.locate(1, start.block, true).unwrap();
            device.inject(Fault {
                opcode: opcode::WRITE_6,
                action: FaultAction::HostError(3),
                after: 1,
                remaining: 1,
            });
            let mut records = packed.records();
            assert_eq!(
                tape.write_block(records.next().unwrap()).unwrap(),
                512 << 10
            );
            assert!(tape.write_block(records.next().unwrap()).is_err());
            tape.locate_eod(1).unwrap();
            tape.require_exact_position(1, start.block + 1).unwrap();
            tape.locate(1, start.block, true).unwrap();
            let mut observed = vec![0u8; 512 << 10];
            assert_eq!(tape.read_block(&mut observed).unwrap(), 512 << 10);
            let loaded = c
                .pending_shared_records(&serial, route, epoch, volume_id, reservation)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                loaded
                    .proof()
                    .verify_prefix(loaded.plan(), [&observed[..]])
                    .unwrap(),
                start.block + 1
            );
            observed[0] ^= 1;
            assert!(
                loaded
                    .proof()
                    .verify_prefix(loaded.plan(), [&observed[..]])
                    .is_err()
            );
            for intent in &intents {
                assert!(c.cancel_active_file_reservation(intent).await.is_err());
                assert!(c.cancel_recovering_active_file(intent).await.is_err());
                assert_eq!(
                    c.active_upload_progress(&intent.request(), route)
                        .await
                        .unwrap(),
                    crate::managed_catalog::ActiveUploadProgress::Pending
                );
            }
            assert!(
                c.pending_shared_records(&serial, route, epoch + 1, volume_id, reservation)
                    .await
                    .is_err()
            );
            let tr = c.db.create_trx().unwrap();
            assert!(
                crate::managed_catalog::reservation::require_no_deferred_at(
                    &tr, namespace, volume_id
                )
                .await
                .is_err()
            );
            drop(tr);
            drop(volume);
            // A surviving physical prefix can be inspected by the successor
            // but does not settle the original group or authorize a retry.
            library.with_cartridge_mut(barcode, |tape| {
                let dp = &mut tape.partitions[1];
                assert_eq!(dp.objects.len() as u64, start.block + 1);
                dp.flushed = dp.objects.len();
            });
            library.reset_drive(0);
            owner.claim.round += 1;
            let tr = c.db.create_trx().unwrap();
            store(
                &tr,
                &owner_key(namespace, &serial, &drive),
                Record {
                    claim: owner.claim,
                    phase: Phase::Reading { volume: volume_id },
                    densities: 1,
                    write_densities: 1,
                    write_after_unix_ms: None,
                    recall_mount: None,
                    identity_wait: false,
                },
            )
            .unwrap();
            tr.commit().await.unwrap();
            let key = owner.claim.reservation();
            device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
            fence(&device, key).unwrap();
            let next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
            assert_ne!(epoch, next);
            assert!(
                c.pending_shared_records(&serial, route, epoch, volume_id, reservation)
                    .await
                    .is_err()
            );
            let loaded = c
                .pending_shared_records(&serial, route, next, volume_id, key)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(loaded.plan().encode(), packed.plan().encode());
            let tape = TapeDrive::new(&device);
            tape.locate_eod(1).unwrap();
            tape.require_exact_position(1, start.block + 1).unwrap();
            tape.locate(1, start.block, true).unwrap();
            assert_eq!(tape.read_block(&mut observed).unwrap(), 512 << 10);
            assert_eq!(
                loaded
                    .proof()
                    .verify_prefix(loaded.plan(), [&observed[..]])
                    .unwrap(),
                start.block + 1
            );
            assert!(
                c.confirm_recovered_writer(&serial, route, next, head, start.block + 1)
                    .await
                    .is_err()
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        #[cfg(feature = "hardware-fault-tests")]
        if case == BodyCase::Performance {
            let workload = std::env::var("TAPE_RS_SOFTWARE_WORKLOAD").unwrap();
            let part_mib: usize = std::env::var("TAPE_RS_SOFTWARE_PART_MIB")
                .unwrap_or_else(|_| "8".into())
                .parse()
                .unwrap();
            assert!((1..=256).contains(&part_mib));
            let part = part_mib << 20;
            let members = match workload.as_str() {
                "single256" => vec![(part, 0)],
                "single2g" => vec![(8 * part, 0)],
                "multi" => vec![(part, 0); 8],
                "range" => vec![(8 * part, 8)],
                "mixed" => vec![(part, 0), (part, 0), (4 * part, 4), (part, 0), (part, 0)],
                _ => panic!("unknown workload"),
            };
            let mut inputs = Vec::new();
            let mut rng = 0x8e75_3c59_f804_2a01u64;
            for (index, (size, parts)) in members.into_iter().enumerate() {
                let mut data = vec![0u8; size];
                for bytes in data.chunks_exact_mut(8) {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    bytes.copy_from_slice(&rng.to_le_bytes());
                }
                let spec = ActiveUploadSpec {
                    pool_id: pool.id,
                    path: format!("/perf-{index}").into_bytes(),
                    operation_id: Uuid::new_v4(),
                    expected_version: None,
                    size: size as u64,
                    digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
                };
                let intent = c
                    .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                    .await
                    .unwrap();
                inputs.push((intent, bytes::Bytes::from(data), parts));
            }
            let label = volume.label().clone();
            let begin = std::time::Instant::now();
            device.start_timing(begin);
            crate::daemon::write_perf_fixture::start();
            Box::pin(crate::daemon::media_write::fixture_mixed_range_group(
                &c, volume, route, &inputs,
            ))
            .await;
            let elapsed = begin.elapsed().as_nanos() as u64;
            let counters = crate::daemon::write_perf_fixture::finish();
            let ranged_bytes: u64 = inputs
                .iter()
                .filter(|(_, _, parts)| *parts != 0)
                .map(|(intent, _, _)| intent.expected_size)
                .sum();
            assert_eq!(
                counters["range_original_bytes"],
                serde_json::json!((ranged_bytes != 0).then_some(ranged_bytes))
            );
            assert!(counters["transfer_peak_bytes"].as_u64().unwrap() > 0);
            assert_eq!(
                counters["transfer_end_bytes"],
                counters["transfer_start_bytes"]
            );
            if workload == "single256" && part_mib == 8 {
                // The complete deferred body crosses from its producer to
                // the WRITE actor by owned aligned batch, with one receive gather.
                assert_eq!(counters["prefetch_swap"]["bytes"], part as u64);
                assert_eq!(counters["prefetch_swap"]["calls"], 4);
                assert_eq!(counters["direct_reader_copy"]["bytes"], part as u64);
                assert_eq!(counters["receive_overflow_copy"]["bytes"], 0);
            }
            let commands = device.finish_timing();
            let expected_bytes = inputs
                .iter()
                .map(|(intent, _, _)| intent.expected_size)
                .sum::<u64>();
            // The simulator deferred path emits only fixed, whole-record
            // body writes; no index checkpoint is invoked by this fixture.
            let writes = commands
                .iter()
                .filter(|command| command.cdb[0] == crate::scsi::cdb::opcode::WRITE_6)
                .collect::<Vec<_>>();
            if workload == "single256" && part_mib == 8 {
                assert_eq!(writes.len(), 4);
                assert!(writes.iter().all(|write| write.requested_bytes == 2 << 20));
            }
            for write in &writes {
                assert_eq!(write.status, Some(0));
                assert_eq!(write.transferred_bytes, Some(write.requested_bytes));
            }
            assert_eq!(
                writes.iter().map(|w| w.requested_bytes as u64).sum::<u64>(),
                expected_bytes
            );
            let first = writes.first().unwrap().start_ns;
            let last = writes.last().unwrap().end_ns;
            assert!(last > first);
            if workload == "multi" && part_mib == 8 {
                use crate::scsi::cdb::opcode;
                let middle = commands
                    .iter()
                    .filter(|c| c.start_ns > first && c.end_ns < last);
                assert!(
                    middle.clone().all(|c| !matches!(
                        c.cdb[0],
                        opcode::MODE_SELECT_10
                            | opcode::MODE_SENSE_10
                            | opcode::READ_POSITION
                            | opcode::PERSISTENT_RESERVE_IN
                    )),
                    "aligned original group interrupted by redundant per-file controls: {:?}",
                    middle.map(|c| c.cdb[0]).collect::<Vec<_>>()
                );
                let tail = commands
                    .iter()
                    .filter(|c| c.start_ns >= last)
                    .map(|c| c.cdb[0])
                    .collect::<Vec<_>>();
                assert_eq!(
                    tail.iter()
                        .filter(|&&op| op == opcode::MODE_SELECT_10)
                        .count(),
                    1
                );
                assert_eq!(
                    tail.iter()
                        .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                        .count(),
                    1
                );
                assert!(
                    tail.iter()
                        .position(|&op| op == opcode::MODE_SELECT_10)
                        .unwrap()
                        < tail
                            .iter()
                            .position(|&op| op == opcode::WRITE_FILEMARKS_6)
                            .unwrap()
                );
            }
            let mut clients = Vec::new();
            for (intent, data, parts) in inputs {
                let path = intent.ltfs_path().unwrap();
                let catalog_path = pool_catalog_path(pool.id, path.as_bytes()).unwrap();
                let source = Box::pin(c.resolve_active_read_source_for_drive(
                    &serial,
                    &catalog_path,
                    route,
                    &owner,
                ))
                .await
                .unwrap()
                .unwrap();
                let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
                c.require_current_read_copy(
                    &serial,
                    route,
                    &owner,
                    source.layout_binding().unwrap(),
                )
                .await
                .unwrap();
                // Stream to an independent digest, keeping the readback bounded.
                let mut actual = PerfDigest(Sha256::new(), 0);
                crate::ltfs::volume::read_extent_plan_to_writer(
                    &device,
                    &label,
                    &path,
                    intent.expected_size,
                    layout.extents().iter().cloned().map(Ok),
                    &mut actual,
                )
                .unwrap();
                assert_eq!(actual.1, intent.expected_size);
                let digest = ContentDigest::Sha256(actual.0.finalize().into());
                assert_eq!(digest, intent.expected_digest);
                assert_eq!(digest, ContentDigest::Sha256(Sha256::digest(&data).into()));
                clients.push(serde_json::json!({
                    "path": path, "bytes": intent.expected_size, "parts": parts.max(1),
                    "published_version": 1, "readback_verified": true
                }));
            }
            println!(
                "SOFTWARE_ACCEPTANCE {}",
                serde_json::json!({
                    "environment": "isolated_fdb_simulator", "hardware_acceptance": null,
                    "workload": workload, "part_mib": part_mib, "bytes": expected_bytes,
                    "clients": clients, "body_write_ns": last - first, "first_write_start_ns": first,
                    "last_write_end_ns": last, "write_count": writes.len(),
                    "fixture_release_to_receipts_ns": elapsed, "after_last_write_to_receipts_ns": elapsed - last,
                    "commands": commands, "counters": counters,
                    "raw_drive_baseline": null, "meets_90pct": null,
                    "http_route_latency": null, "small_p95": null, "resource_peak_bytes": null
                })
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if case == BodyCase::Adaptive {
            let mut intents = Vec::new();
            for (path, byte) in [
                (b"/adaptive-first".as_slice(), 0x11),
                (b"/adaptive-second".as_slice(), 0x22),
            ] {
                let data = vec![byte; 4 * crate::tape::commands::BATCH_RECORD_BYTES];
                let spec = ActiveUploadSpec {
                    pool_id: pool.id,
                    path: path.to_vec(),
                    operation_id: Uuid::new_v4(),
                    expected_version: None,
                    size: data.len() as u64,
                    digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
                };
                intents.push(
                    c.prepare_active_upload(&serial, route, epoch, barcode, &spec)
                        .await
                        .unwrap(),
                );
            }
            let commands = device.command_log().len();
            Box::pin(crate::daemon::media_write::fixture_rolling_direct(
                &c,
                volume,
                route,
                intents.remove(0),
                intents.remove(0),
                &root,
            ))
            .await;
            assert_eq!(
                device.command_log()[commands..]
                    .iter()
                    .filter(|&&opcode| opcode == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    .count(),
                1
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if matches!(case, BodyCase::Mixed | BodyCase::StationaryGroup) {
            let mut inputs = Vec::new();
            for index in 0..5 {
                let size = if case == BodyCase::StationaryGroup {
                    [0, 150 << 10, 0, (512 << 10) + 1, 0][index as usize]
                } else {
                    4 * crate::tape::commands::BATCH_RECORD_BYTES
                };
                let mut data = vec![index; size];
                for (record, bytes) in data.chunks_mut(256 << 10).enumerate() {
                    bytes[0] = record as u8;
                }
                let spec = ActiveUploadSpec {
                    pool_id: pool.id,
                    path: format!("/mixed-{index}").into_bytes(),
                    operation_id: Uuid::new_v4(),
                    expected_version: None,
                    size: data.len() as u64,
                    digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
                };
                let intent = c
                    .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                    .await
                    .unwrap();
                inputs.push((
                    intent,
                    bytes::Bytes::from(data),
                    if index == 2 && case != BodyCase::StationaryGroup {
                        8
                    } else {
                        0
                    },
                ));
            }
            let label = volume.label().clone();
            let commands = device.command_log().len();
            Box::pin(crate::daemon::media_write::fixture_mixed_range_group(
                &c, volume, route, &inputs,
            ))
            .await;
            assert_eq!(
                device.command_log()[commands..]
                    .iter()
                    .filter(|&&opcode| opcode == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    .count(),
                1
            );
            for (intent, data, _) in inputs {
                let path = intent.ltfs_path().unwrap();
                let catalog_path = pool_catalog_path(pool.id, path.as_bytes()).unwrap();
                let source = Box::pin(c.resolve_active_read_source_for_drive(
                    &serial,
                    &catalog_path,
                    route,
                    &owner,
                ))
                .await
                .unwrap()
                .unwrap();
                let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
                let binding = source.layout_binding().unwrap();
                c.require_current_read_copy(&serial, route, &owner, binding)
                    .await
                    .unwrap();
                let mut actual = Vec::new();
                crate::ltfs::volume::read_extent_plan_to_writer(
                    &device,
                    &label,
                    &path,
                    intent.expected_size,
                    layout.extents().iter().cloned().map(Ok),
                    &mut actual,
                )
                .unwrap();
                assert_eq!(actual, data);
            }
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if matches!(
            case,
            BodyCase::Direct | BodyCase::Range | BodyCase::Segments
        ) {
            let extra = if matches!(case, BodyCase::Direct | BodyCase::Range) {
                crate::tape::commands::BATCH_RECORD_BYTES
            } else {
                0
            };
            let mut data = vec![0x5a; (8 << 20) + extra + 17];
            data[4 << 20] = 0xa5;
            let spec = ActiveUploadSpec {
                pool_id: pool.id,
                path: b"/ordinary-stream".to_vec(),
                operation_id: Uuid::new_v4(),
                expected_version: None,
                size: data.len() as u64,
                digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
            };
            let intent = c
                .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                .await
                .unwrap();
            let group = std::slice::from_ref(&intent);
            assert_eq!(
                c.check_active_write_group(&serial, route, epoch, group)
                    .await
                    .unwrap(),
                vec![false],
            );
            if case == BodyCase::Direct {
                // The drive must remain enabled for both reading its loaded
                // volume and writing data at every new authority observation.
                let mut policy_key = management::prefix(route.route.namespace, b'd');
                append_component(&mut policy_key, owner.drive.as_bytes());
                let original =
                    c.db.create_trx()
                        .unwrap()
                        .get(&policy_key, false)
                        .await
                        .unwrap();
                for value in [
                    &br#"{"enabled":true,"revision":1,"role":"r"}"#[..],
                    &br#"{"enabled":true,"revision":1,"role":"m"}"#[..],
                    &br#"{"enabled":false,"revision":1,"role":"mr"}"#[..],
                ] {
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&policy_key, value);
                    tr.commit().await.unwrap();
                    assert!(matches!(
                        c.check_active_write_group(&serial, route, epoch, group)
                            .await,
                        Err(CatalogError::OwnerFenced)
                    ));
                }
                let tr = c.db.create_trx().unwrap();
                match original {
                    Some(raw) => tr.set(&policy_key, &raw),
                    None => tr.clear(&policy_key),
                }
                tr.commit().await.unwrap();
                let started = std::time::Instant::now();
                for _ in 0..100 {
                    assert_eq!(
                        c.check_active_write_group(&serial, route, epoch, group)
                            .await
                            .unwrap(),
                        vec![false],
                    );
                }
                eprintln!(
                    "drive_write_group_checks rounds=100 elapsed_seconds={:.6}",
                    started.elapsed().as_secs_f64()
                );
            }
            // A valid loaded writer and matching namespace are insufficient
            // when the caller has an obsolete route or certificate.
            let mut stale = route;
            stale.certificate_sha256[0] ^= 1;
            assert!(
                c.check_active_write_group(&serial, stale, epoch, group)
                    .await
                    .is_err()
            );
            stale = route;
            stale.frozen_index ^= 1;
            assert!(
                c.check_active_write_group(&serial, stale, epoch, group)
                    .await
                    .is_err()
            );
            let request = intent.request();
            use crate::managed_catalog::ActiveUploadProgress;
            assert_eq!(
                c.active_upload_progress(&request, route).await.unwrap(),
                ActiveUploadProgress::Ready
            );
            if case == BodyCase::Segments {
                Box::pin(crate::daemon::media_write::fixture_segments(
                    &c,
                    volume,
                    &device,
                    intent,
                    data,
                    route,
                    || {
                        library.reset_drive(0);
                        assert!(
                            crate::scsi::reservation::verify_holder_without_ua_retry(
                                &device,
                                reservation
                            )
                            .is_err()
                        );
                        device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                        fence(&device, reservation).unwrap();
                    },
                ))
                .await;
                assert_eq!(
                    c.active_upload_result(&request, route).await.unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            c.remember_s3_upload_metadata(
                route,
                epoch,
                &request,
                &crate::ltfs::volume::FileMetadata::replacement(vec![]),
            )
            .await
            .unwrap();
            let label = volume.label().clone();
            let path = intent.ltfs_path().unwrap();
            let data = bytes::Bytes::from(data);
            Box::pin(crate::daemon::media_write::fixture_stream_commit(
                &c,
                volume,
                intent,
                data.clone(),
                route,
                case == BodyCase::Range,
            ))
            .await;
            assert_eq!(
                c.active_upload_progress(&request, route).await.unwrap(),
                ActiveUploadProgress::Terminal(PublishOutcome::AlreadyApplied(1))
            );
            let mut wrong = request.clone();
            wrong.expected_size += 1;
            assert_eq!(
                c.active_upload_progress(&wrong, route).await.unwrap(),
                ActiveUploadProgress::Terminal(PublishOutcome::OperationConflict)
            );
            assert_eq!(
                c.active_upload_result(&request, route).await.unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
            // Read through the published version and FDB layout. No LTFS
            // index lookup or access to the producer's original input.
            let catalog_path = pool_catalog_path(pool.id, &spec.path).unwrap();
            let source = Box::pin(c.resolve_active_read_source_for_drive(
                &serial,
                &catalog_path,
                route,
                &owner,
            ))
            .await
            .unwrap()
            .unwrap();
            let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
            let binding = source.layout_binding().unwrap();
            c.require_current_read_copy(&serial, route, &owner, binding)
                .await
                .unwrap();
            let checksums = c
                .read_range_checksums(binding, 0, spec.size)
                .await
                .unwrap()
                .unwrap();
            let expected: Vec<[u8; 32]> = data
                .chunks(2 << 20)
                .map(|chunk| Sha256::digest(chunk).into())
                .collect();
            assert_eq!(checksums.digests, expected);
            let mut actual = Vec::new();
            crate::ltfs::volume::read_extent_plan_to_writer(
                &device,
                &label,
                &path,
                spec.size,
                layout.extents().iter().cloned().map(Ok),
                &mut actual,
            )
            .unwrap();
            assert_eq!(actual, data);
            assert_eq!(
                ContentDigest::Sha256(Sha256::digest(&actual).into()),
                spec.digest
            );
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        if group && hot {
            // An actual reset loses PR and position. Only the new claim can
            // recover the original FDB head and proceed with the batch below.
            drop(volume);
            library.reset_drive(0);
            assert!(
                crate::scsi::reservation::verify_holder_without_ua_retry(&device, reservation)
                    .is_err()
            );
            let mut successor = owner.clone();
            successor.claim.round += 1;
            let tr = c.db.create_trx().unwrap();
            store(
                &tr,
                &owner_key(namespace, &serial, &drive),
                Record {
                    claim: successor.claim,
                    phase: Phase::Reading { volume: volume_id },
                    densities: 1,
                    write_densities: 1,
                    write_after_unix_ms: None,
                    recall_mount: None,
                    identity_wait: false,
                },
            )
            .unwrap();
            tr.commit().await.unwrap();
            let new_key = successor.claim.reservation();
            if matches!(
                case,
                BodyCase::PagedDirectoryPublicRefs
                    | BodyCase::PagedDirectoryCheckpoint
                    | BodyCase::PagedDirectoryNormalCheckpoint(..)
                    | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                    | BodyCase::PagedDirectoryColdRecall
            ) {
                assert!(paged_get_permission.renew(
                    successor.claim.round,
                    crate::daemon::permission::Phase::Execution,
                    std::time::Instant::now() + std::time::Duration::from_secs(120),
                ));
                device.fixture_set_execution_guard(Some((
                    successor.claim.round,
                    &paged_get_permission as *const _ as usize,
                )));
            } else {
                device.fixture_set_execution_guard(Some((successor.claim.round, 43)));
            }
            fence(&device, new_key).unwrap();
            let next = c
                .bind_volume_writer(&serial, route, &successor)
                .await
                .unwrap();
            assert_ne!(epoch, next);
            assert!(
                c.verify_append_tail(&serial, route, epoch, head, eod)
                    .await
                    .is_err()
            );
            assert!(
                c.verify_append_tail(&serial, route, next, head, eod)
                    .await
                    .is_err()
            );
            assert!(
                c.confirm_recovered_writer(&serial, route, next, head, eod + 1)
                    .await
                    .is_err()
            );
            assert!(
                c.record_drive_write_space(&serial, route, next, head, 8 << 30, Mounted(eod))
                    .await
                    .is_err()
            );
            volume = LtfsVolume::mount(&device).unwrap();
            volume.set_reservation_guard(Some(new_key));
            assert_eq!(
                ActiveIndexIdentity::from(volume.verified_committed_index_construct().unwrap()),
                head
            );
            assert_eq!(volume.append_position(), eod);
            c.confirm_recovered_writer(&serial, route, next, head, volume.append_position())
                .await
                .unwrap();
            assert!(
                c.record_drive_write_space(&serial, route, next, head, 8 << 30, Mounted(eod + 1))
                    .await
                    .is_err()
            );
            c.record_drive_write_space(&serial, route, next, head, 8 << 30, Confirmed(eod))
                .await
                .unwrap();
            c.verify_append_tail(&serial, route, next, head, eod)
                .await
                .unwrap();
            assert!(
                c.verify_append_tail(&serial, route, epoch, head, eod)
                    .await
                    .is_err()
            );
            epoch = next;
            reservation = new_key;
            owner = successor;
        }
        if case == BodyCase::Frontier {
            let mut key = key(BODY_LAYOUT_KIND);
            key.extend_from_slice(namespace.as_bytes());
            key.push(17);
            key.extend_from_slice(volume_id.as_bytes());
            let tr = c.db.create_trx().unwrap();
            crate::managed_catalog::reservation::require_no_deferred_at(&tr, namespace, volume_id)
                .await
                .unwrap();
            volume_write_binding::require_settled_eviction(&tr, &serial, volume_id, head)
                .await
                .unwrap();
            native_device::require_volume_quiescent_at(&tr, namespace, volume_id)
                .await
                .unwrap();
            management::handoff::require_loaded_deferred_ip_drained_at(
                &tr,
                namespace,
                &serial,
                std::slice::from_ref(&drive),
            )
            .await
            .unwrap();
            tr.set(&key, b"orphan frontier");
            tr.commit().await.unwrap();
            let tr = c.db.create_trx().unwrap();
            assert!(
                crate::managed_catalog::reservation::require_no_deferred_at(
                    &tr, namespace, volume_id
                )
                .await
                .is_err()
            );
            assert!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .is_err()
            );
            assert!(
                volume_write_binding::require_settled_eviction(&tr, &serial, volume_id, head)
                    .await
                    .is_err()
            );
            let native_blocked =
                native_device::require_volume_quiescent_at(&tr, namespace, volume_id)
                    .await
                    .is_err();
            let handoff_blocked = management::handoff::require_loaded_deferred_ip_drained_at(
                &tr,
                namespace,
                &serial,
                std::slice::from_ref(&drive),
            )
            .await
            .is_err();
            assert_eq!((native_blocked, handoff_blocked), (true, true));
            tr.clear(&key);
            tr.commit().await.unwrap();
        }
        if group {
            let paged = matches!(
                case,
                BodyCase::ExpandedPagedManifest
                    | BodyCase::StagedPagedTakeover
                    | BodyCase::PagedRegistrationTakeover
                    | BodyCase::PagedBarrierReply
                    | BodyCase::PagedUnknownBarrier
                    | BodyCase::PagedRegistrationNormal(..)
                    | BodyCase::PagedRegistrationLiveStageChange
                    | BodyCase::PagedDirectoryVisibility
                    | BodyCase::PagedDirectoryPublicRefs
                    | BodyCase::PagedDirectoryCheckpoint
                    | BodyCase::PagedDirectoryNormalCheckpoint(..)
                    | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                    | BodyCase::PagedDirectoryColdRecall
                    | BodyCase::PagedDirectoryMaterialization
            );
            let batch = Uuid::new_v4();
            let mut start = volume.body_append_start().unwrap();
            let initial_body_start = start.block;
            let mut sources = Vec::new();
            let mut intents = Vec::new();
            let mut admissions = Vec::new();
            let registration_paged = matches!(
                case,
                BodyCase::PagedRegistrationTakeover
                    | BodyCase::PagedBarrierReply
                    | BodyCase::PagedUnknownBarrier
                    | BodyCase::PagedRegistrationNormal(..)
                    | BodyCase::PagedRegistrationLiveStageChange
                    | BodyCase::PagedDirectoryVisibility
                    | BodyCase::PagedDirectoryPublicRefs
                    | BodyCase::PagedDirectoryCheckpoint
                    | BodyCase::PagedDirectoryNormalCheckpoint(..)
                    | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                    | BodyCase::PagedDirectoryColdRecall
                    | BodyCase::PagedDirectoryMaterialization
            );
            let typed_paged = matches!(
                case,
                BodyCase::PagedRegistrationNormal(..)
                    | BodyCase::PagedRegistrationLiveStageChange
                    | BodyCase::PagedDirectoryVisibility
                    | BodyCase::PagedDirectoryMaterialization
                    | BodyCase::PagedDirectoryPublicRefs
                    | BodyCase::PagedDirectoryCheckpoint
                    | BodyCase::PagedDirectoryNormalCheckpoint(..)
                    | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                    | BodyCase::PagedDirectoryColdRecall
            );
            let new_group = if typed_paged {
                crate::managed_catalog::BodyAppendAdmission::new_deferred_paged_visibility_group
            } else if registration_paged {
                crate::managed_catalog::BodyAppendAdmission::new_deferred_paged_registration_group
            } else if paged {
                crate::managed_catalog::BodyAppendAdmission::new_deferred_paged_group
            } else if common {
                crate::managed_catalog::BodyAppendAdmission::new_deferred_frontier_group
            } else {
                crate::managed_catalog::BodyAppendAdmission::new_deferred_group
            };
            let member_count = if paged {
                17
            } else if common || case == BodyCase::FrontierUnpublished {
                3
            } else if hot {
                crate::managed_catalog::MAX_DEFERRED_GROUP_FILES
            } else {
                3
            };
            for member in 0..member_count {
                let blocks = if member == 1
                    && case == BodyCase::Interrupted(Interruption::SegmentProof(129))
                {
                    132
                } else if member == 1
                    && (hot
                        || matches!(
                            case,
                            BodyCase::MissingPage
                                | BodyCase::ChangedPage
                                | BodyCase::Interrupted(Interruption::SegmentProof(_))
                        ))
                {
                    // Short final range chunk after one complete chunk.
                    6
                } else if matches!(case, BodyCase::Interrupted(_)) {
                    2
                } else {
                    member % 2 + 1
                };
                let mut data = vec![0x40 + member as u8; blocks * start.block_size as usize];
                if blocks > 4 {
                    for (index, record) in
                        data.chunks_exact_mut(start.block_size as usize).enumerate()
                    {
                        record[0] = index as u8;
                    }
                }
                let spec = ActiveUploadSpec {
                    pool_id: pool.id,
                    path: format!("/group-{member}").into_bytes(),
                    operation_id: Uuid::new_v4(),
                    expected_version: None,
                    size: data.len() as u64,
                    digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
                };
                let intent = c
                    .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                    .await
                    .unwrap();
                let admission = if case == BodyCase::CommonInterrupted {
                    crate::managed_catalog::BodyAppendAdmission::new_ordered_deferred_group(
                        route, batch, &start, &intent, member, true,
                    )
                } else {
                    new_group(route, batch, &start, &intent)
                }
                .unwrap();
                start.block = admission.end_block();
                sources.push(data);
                intents.push(intent);
                admissions.push(admission);
            }
            // The second member fails at actual logical reservation, after the
            // first was staged in the same transaction. No prefix may commit.
            let mut conflict = intents[1].clone();
            conflict.parent = Uuid::new_v4();
            let mut conflict_start = volume.body_append_start().unwrap();
            conflict_start.block = admissions[0].end_block();
            let conflicting = if case == BodyCase::CommonInterrupted {
                crate::managed_catalog::BodyAppendAdmission::new_ordered_deferred_group(
                    route,
                    batch,
                    &conflict_start,
                    &conflict,
                    1,
                    true,
                )
            } else {
                new_group(route, batch, &conflict_start, &conflict)
            }
            .unwrap();
            let first = admissions[0].clone();
            assert!(
                c.reserve_active_deferred_group(&[first, conflicting])
                    .await
                    .is_err()
            );
            assert!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap()
                    .is_none()
            );
            crate::daemon::check_interrupted_spool(
                &c,
                route,
                &root,
                &intents[0],
                &sources[0],
                false,
            )
            .await;
            // Normal v9 worker declares the complete immutable cohort before
            // the first WRITE. Keep rolling extension coverage for ordinary
            // and v8 fixtures but never manufacture a changed v9 admission.
            let initial = if hot && !typed_paged { 3 } else { member_count };
            c.reserve_active_deferred_group(&admissions[..initial])
                .await
                .unwrap();
            if typed_paged {
                let before = device.command_log();
                c.fixture_paged_reserved_orphan_refuses_replay(&admissions[..initial])
                    .await;
                assert_eq!(device.command_log(), before);
            }
            if paged {
                // Switching a writer back to the legacy group protocol must
                // not replace a live v4 original, even while it has <16 files.
                let mut legacy_start = volume.body_append_start().unwrap();
                let legacy = intents[..initial]
                    .iter()
                    .map(|intent| {
                        let member =
                            crate::managed_catalog::BodyAppendAdmission::new_deferred_group(
                                route,
                                batch,
                                &legacy_start,
                                intent,
                            )
                            .unwrap();
                        legacy_start.block = member.end_block();
                        member
                    })
                    .collect::<Vec<_>>();
                assert!(c.reserve_active_deferred_group(&legacy).await.is_err());
                let extension = intents.get(initial).cloned().unwrap_or_else(|| {
                    let mut extra = intents[0].clone();
                    extra.operation_id = Uuid::new_v4();
                    extra.file_id = Uuid::new_v4();
                    extra.name = b"extra-legacy-member".to_vec();
                    extra
                });
                if registration_paged {
                    let old_paged_next =
                        crate::managed_catalog::BodyAppendAdmission::new_deferred_paged_group(
                            route,
                            batch,
                            &legacy_start,
                            &extension,
                        )
                        .unwrap();
                    assert_eq!(
                        c.extend_active_deferred_group(&admissions[..initial], &old_paged_next)
                            .await
                            .unwrap(),
                        PublishOutcome::OperationConflict
                    );
                }
                let legacy_next = crate::managed_catalog::BodyAppendAdmission::new_deferred_group(
                    route,
                    batch,
                    &legacy_start,
                    &extension,
                )
                .unwrap();
                assert_eq!(
                    c.extend_active_deferred_group(&admissions[..initial], &legacy_next)
                        .await
                        .unwrap(),
                    PublishOutcome::OperationConflict
                );
                assert!(
                    c.active_file_attempt(&extension.request(), route)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            crate::daemon::check_interrupted_spool(
                &c,
                route,
                &root,
                &intents[0],
                &sources[0],
                true,
            )
            .await;
            assert!(
                c.reserve_active_deferred_group(&admissions[..1])
                    .await
                    .is_err()
            );
            c.reserve_active_deferred_group(&admissions[..initial])
                .await
                .unwrap();
            assert_eq!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap(),
                Some(intents[0].clone())
            );
            if let BodyCase::Interrupted(stage) = case {
                use crate::scsi::cdb::opcode;
                use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                let (attempts, records) = match stage {
                    Interruption::BeforeWrite => (0, 0),
                    Interruption::Partial | Interruption::SegmentProof(_) => {
                        let count = if let Interruption::SegmentProof(n) = stage {
                            2 + n
                        } else {
                            3
                        };
                        device.inject(Fault {
                            opcode: opcode::WRITE_6,
                            action: FaultAction::HostError(0x03),
                            after: count,
                            remaining: 1,
                        });
                        (2, u64::from(count))
                    }
                    _ => (3, 6),
                };
                let first_page = admissions[0].fixture_segment_key(1, 0);
                let next_page = admissions[0].fixture_segment_key(1, 2 << 20);
                for (index, intent) in intents.iter().take(attempts).enumerate() {
                    let mut input = ProbeUpload {
                        catalog: &c,
                        remaining: &sources[index],
                        midstream: (index == 1 && stage == Interruption::SegmentProof(5))
                            .then(|| first_page.clone()),
                    };
                    let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
                        &mut input,
                        intent.expected_size,
                        intent.expected_digest,
                    )
                    .unwrap();
                    let result = if matches!(stage, Interruption::SegmentProof(_)) {
                        c.append_group_member(
                            &mut volume,
                            &admissions[..=index],
                            &mut reader,
                            None,
                            0,
                        )
                    } else {
                        volume.append_deferred_managed_file(
                            &intent.ltfs_path().unwrap(),
                            &mut reader,
                            None,
                            intent.expected_size,
                            0,
                            reservation,
                        )
                    };
                    assert_eq!(
                        result.is_err(),
                        matches!(stage, Interruption::Partial | Interruption::SegmentProof(_))
                            && index == 1
                    );
                    assert!(input.midstream.is_none());
                }
                let hashes = if stage == Interruption::SegmentProof(5) {
                    (1..=4)
                        .map(|n| {
                            <[u8; 32]>::from(Sha256::digest(
                                &sources[1][..n * start.block_size as usize],
                            ))
                        })
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };
                if stage == Interruption::SegmentProof(5) {
                    use crate::managed_catalog::BodyAppendAdmission;
                    BodyAppendAdmission::fixture_replay_segment(&admissions[..2], &c, &hashes)
                        .await
                        .unwrap();
                    let mut different = hashes.clone();
                    different[2][0] ^= 1;
                    assert!(
                        BodyAppendAdmission::fixture_replay_segment(
                            &admissions[..2],
                            &c,
                            &different
                        )
                        .await
                        .is_err()
                    );
                    assert!(c.reserve_active_deferred_group(&admissions).await.is_err());
                }
                if matches!(
                    stage,
                    Interruption::UnknownBarrier | Interruption::UnknownEnd
                ) {
                    let (opcode, after, expected_stage) = if stage == Interruption::UnknownBarrier {
                        (opcode::WRITE_FILEMARKS_6, 0, "body_barrier")
                    } else {
                        (opcode::READ_POSITION, 1, "body_position_after")
                    };
                    device.inject(Fault {
                        opcode,
                        action: FaultAction::HostError(0x03),
                        after,
                        remaining: 1,
                    });
                    let error = volume
                        .persist_original_body_append(reservation, eod + records)
                        .unwrap_err();
                    assert!(
                        matches!(&error, crate::error::TapeError::CommitFailed { stage, .. } if stage == expected_stage),
                        "{error:?}"
                    );
                }
                drop(volume);
                // The observed records survived the reset. No barrier or
                // body proof was acknowledged.
                library.with_cartridge_mut(barcode, |tape| {
                    let dp = &mut tape.partitions[1];
                    assert_eq!(dp.objects.len() as u64, eod + records);
                    dp.flushed = dp.objects.len();
                });
                library.reset_drive(0);
                owner.claim.round += 1;
                let tr = c.db.create_trx().unwrap();
                store(
                    &tr,
                    &owner_key(namespace, &serial, &drive),
                    Record {
                        claim: owner.claim,
                        phase: Phase::Reading { volume: volume_id },
                        densities: 1,
                        write_densities: 1,
                        write_after_unix_ms: None,
                        recall_mount: None,
                        identity_wait: false,
                    },
                )
                .unwrap();
                tr.commit().await.unwrap();
                let key = owner.claim.reservation();
                device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                fence(&device, key).unwrap();
                let next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = device.command_log().len();
                assert!(
                    Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        epoch,
                        reservation,
                        &device,
                    ))
                    .await
                    .is_err()
                );
                assert_eq!(before, device.command_log().len());
                for _ in 0..2 {
                    let error = Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        next,
                        key,
                        &device,
                    ))
                    .await
                    .unwrap_err();
                    let crate::error::TapeError::RecoveryRestricted { reason } = error else {
                        panic!("{error:?}");
                    };
                    assert!(reason.contains(&format!("EOD={}", eod + records)));
                    if records == 6 {
                        assert!(reason.contains("3/3"));
                    }
                    if let Interruption::SegmentProof(n) = stage {
                        assert!(
                            reason.contains(&format!("分段证明匹配 {} 字节", n * start.block_size)),
                            "{reason}"
                        );
                        assert!(reason.contains("已读但缺证 0 字节"), "{reason}");
                    }
                    if stage == Interruption::Partial {
                        let prefix = Sha256::digest(&sources[1][..start.block_size as usize]);
                        assert!(reason.contains(&format!("{prefix:x}")));
                    }
                }
                if stage == Interruption::SegmentProof(5) {
                    use crate::error::TapeError;
                    use crate::managed_catalog::BodyAppendAdmission;
                    let recover = || {
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0],
                            route,
                            next,
                            key,
                            &device,
                        ))
                    };
                    // Simulate a stale asynchronous worker even for an identical page.
                    assert!(
                        BodyAppendAdmission::fixture_replay_segment(&admissions[..2], &c, &hashes)
                            .await
                            .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    let first = tr.get(&first_page, false).await.unwrap().unwrap().to_vec();
                    let tail = tr.get(&next_page, false).await.unwrap().unwrap().to_vec();
                    assert_eq!(first.len(), 41 + 4 * 32);
                    assert_eq!(tail.len(), 41 + 2 * 32);
                    assert_eq!(first[41..], *hashes.as_flattened());
                    assert_eq!(&tail[73..], &Sha256::digest(&sources[1][2 << 20..])[..]);
                    tr.clear(&next_page);
                    tr.commit().await.unwrap();
                    let error = recover().await.unwrap_err();
                    assert!(
                        matches!(&error, TapeError::RecoveryRestricted { reason } if reason.contains("分段证明匹配 2097152 字节，已读但缺证 524288 字节")),
                        "{error:?}"
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&first_page);
                    tr.commit().await.unwrap();
                    let error = recover().await.unwrap_err();
                    assert!(
                        matches!(&error, TapeError::RecoveryRestricted { reason } if reason.contains("缺少前缀承诺")),
                        "{error:?}"
                    );
                    let mut unknown = first.clone();
                    unknown[32] = 2;
                    let mut corrupt = first.clone();
                    corrupt[42] ^= 1;
                    let before_invalid = device.command_log().len();
                    for value in [
                        None,
                        Some(&first[..first.len() - 1]),
                        Some(&unknown[..]),
                        Some(&corrupt[..]),
                        Some(&tail[..]),
                    ] {
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&next_page, &tail);
                        if let Some(value) = value {
                            tr.set(&first_page, value);
                        }
                        tr.commit().await.unwrap();
                        assert!(matches!(recover().await, Err(TapeError::Catalog(_))));
                    }
                    let another_member = admissions[0].fixture_segment_key(2, 0);
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&first_page, &first);
                    tr.set(&another_member, &tail);
                    tr.commit().await.unwrap();
                    assert!(matches!(recover().await, Err(TapeError::Catalog(_))));
                    assert_eq!(before_invalid, device.command_log().len());
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&another_member);
                    tr.commit().await.unwrap();
                }
                if let Interruption::SegmentProof(n) = stage {
                    // A byte change in the final observed record also matters
                    // when the corresponding chunk was never fully written.
                    library.with_cartridge_mut(barcode, |tape| {
                        let LogicalObject::Record(record) =
                            &mut tape.partitions[1].objects[(eod + u64::from(n) + 1) as usize]
                        else {
                            panic!("missing partial record")
                        };
                        record[1] ^= 1;
                    });
                    let error = Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        next,
                        key,
                        &device,
                    ))
                    .await
                    .unwrap_err();
                    assert!(
                        matches!(error, crate::error::TapeError::ReadIntegrity(_)),
                        "{error:?}"
                    );
                }
                if stage == Interruption::Partial {
                    // A changed byte in the first complete member must block
                    // recovery even when both the tail and second member match.
                    library.with_cartridge_mut(barcode, |tape| {
                        let LogicalObject::Record(record) =
                            &mut tape.partitions[1].objects[eod as usize]
                        else {
                            panic!("missing first record")
                        };
                        record[0] ^= 1;
                    });
                    let error = Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        next,
                        key,
                        &device,
                    ))
                    .await
                    .unwrap_err();
                    assert!(
                        matches!(error, crate::error::TapeError::ReadIntegrity(_)),
                        "{error:?}"
                    );
                }
                let commands = device.command_log();
                assert!(commands[before..].contains(&opcode::READ_6));
                assert!(!commands[before..].iter().any(|&opcode| matches!(
                    opcode,
                    opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                )));
                for intent in &intents {
                    assert_eq!(
                        c.cancel_active_file_reservation(intent).await.unwrap(),
                        PublishOutcome::StaleOwner
                    );
                    let mut takeover = intent.clone();
                    takeover.owner_epoch = next;
                    assert!(c.cancel_recovering_active_file(&takeover).await.is_err());
                    assert_eq!(
                        c.active_upload_progress(&intent.request(), route)
                            .await
                            .unwrap(),
                        crate::managed_catalog::ActiveUploadProgress::Pending,
                    );
                }
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            let before = device.command_log().len();
            let mut previous = volume.index().clone();
            let mut members = Vec::new();
            for (member, ((source, intent), admission)) in
                sources.iter().zip(&intents).zip(&admissions).enumerate()
            {
                if member >= initial {
                    assert_eq!(volume.append_position(), admissions[member - 1].end_block());
                    assert_eq!(
                        c.extend_active_deferred_group(&admissions[..member], admission)
                            .await
                            .unwrap(),
                        PublishOutcome::Registered
                    );
                }
                let path = intent.ltfs_path().unwrap();
                let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
                    &source[..],
                    intent.expected_size,
                    intent.expected_digest,
                )
                .unwrap();
                if member == 1 && case == BodyCase::ChangedPage {
                    let key = admissions[0].fixture_segment_key(member, 0);
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&key, b"conflict");
                    tr.commit().await.unwrap();
                    assert!(
                        c.append_group_member(
                            &mut volume,
                            &admissions[..=member],
                            &mut reader,
                            None,
                            8
                        )
                        .is_err()
                    );
                    assert_eq!(
                        c.db.create_trx()
                            .unwrap()
                            .get(&key, false)
                            .await
                            .unwrap()
                            .unwrap()
                            .as_ref(),
                        b"conflict"
                    );
                    assert!(
                        !device.command_log()[before..]
                            .contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    );
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                c.append_group_member(&mut volume, &admissions[..=member], &mut reader, None, 8)
                    .unwrap();
                let digests = reader.finish().unwrap();
                let prepared =
                    crate::managed_catalog::prepare_active_file(&volume, &path, intent).unwrap();
                let written = admission
                    .require_written(&volume, &path, &prepared.receipt)
                    .unwrap();
                members.push(
                    crate::managed_catalog::PreparedDeferredMember::capture(
                        written, &volume, &previous, digests,
                    )
                    .unwrap(),
                );
                previous = volume.staged_index().clone();
            }
            if !hot {
                // A definite late member conflict must not prevent the
                // original three bodies from sharing their durability barrier.
                let mut rejected = intents[0].clone();
                rejected.operation_id = Uuid::new_v4();
                rejected.file_id = Uuid::new_v4();
                rejected.parent = Uuid::new_v4();
                rejected.name = b"rejected-late".to_vec();
                let admission = new_group(route, batch, &start, &rejected).unwrap();
                c.fixture_set_orphan_group_debt(&intents[0], true)
                    .await
                    .unwrap();
                assert!(
                    c.extend_active_deferred_group(&admissions, &admission)
                        .await
                        .is_err()
                );
                c.fixture_set_orphan_group_debt(&intents[0], false)
                    .await
                    .unwrap();
                assert_eq!(
                    c.extend_active_deferred_group(&admissions, &admission)
                        .await
                        .unwrap(),
                    PublishOutcome::MissingParent
                );
                assert!(
                    c.active_file_attempt(&rejected.request(), route)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            if paged {
                let mut rejected = intents[0].clone();
                rejected.operation_id = Uuid::new_v4();
                rejected.file_id = Uuid::new_v4();
                rejected.name = b"eighteenth".to_vec();
                let admission = new_group(route, batch, &start, &rejected).unwrap();
                assert_eq!(
                    c.extend_active_deferred_group(&admissions, &admission)
                        .await
                        .unwrap(),
                    PublishOutcome::OperationConflict
                );
                assert!(
                    c.active_file_attempt(&rejected.request(), route)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            let temporary_page = admissions[0].fixture_segment_key(1, 0);
            assert_eq!(
                c.db.create_trx()
                    .unwrap()
                    .get(&temporary_page, false)
                    .await
                    .unwrap()
                    .is_some(),
                hot || case == BodyCase::MissingPage
            );
            if case == BodyCase::MissingPage {
                let tr = c.db.create_trx().unwrap();
                tr.clear(&temporary_page);
                tr.commit().await.unwrap();
                assert!(
                    c.register_deferred_group(&mut volume, &members)
                        .await
                        .is_err()
                );
                assert!(
                    !device.command_log()[before..]
                        .contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                );
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            use crate::managed_catalog::DeferredManifestFormat;
            if matches!(
                case,
                BodyCase::PagedDirectoryVisibility
                    | BodyCase::PagedDirectoryMaterialization
                    | BodyCase::PagedDirectoryPublicRefs
                    | BodyCase::PagedDirectoryCheckpoint
                    | BodyCase::PagedDirectoryNormalCheckpoint(..)
                    | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                    | BodyCase::PagedDirectoryColdRecall
            ) {
                c.register_deferred_group_with_manifest(
                    &mut volume,
                    &members,
                    DeferredManifestFormat::PagedRegistration,
                )
                .await
                .unwrap();
                let leader = &intents[0];
                let paths = intents
                    .iter()
                    .map(|intent| {
                        pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes()).unwrap()
                    })
                    .collect::<Vec<_>>();
                let root_path = pool_catalog_path(pool.id, b"/").unwrap();
                if let BodyCase::PagedDirectoryNormalPublishRecovery(stop) = case {
                    let group = paged_publication::Group {
                        route,
                        intents: &intents,
                        paths: &paths,
                        root: &root_path,
                        spool: &root,
                    };
                    let mut prior_lane = None;
                    if stop != PublicationStop::Registered {
                        let lane = c
                            .fixture_capture_typed_publication_lane(leader, &device)
                            .await
                            .unwrap();
                        let initial = c.fixture_directory_stage_snapshot(leader).await.unwrap();
                        let reverse = [
                            active_batch::reverse_claim_prefix_for(volume_id).as_slice(),
                            namespace.as_bytes(),
                            leader.file_id.as_bytes(),
                            reservation::receipt_stub(leader).copy_id.as_bytes(),
                        ]
                        .concat();
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&reverse, b"occupied original locator");
                        tr.commit().await.unwrap();
                        assert!(matches!(
                            c.stage_typed_directory(leader, route, epoch, reservation, &lane)
                                .await,
                            Err(CatalogError::Corrupt("分页目标定位记录已被占用"))
                        ));
                        assert_eq!(
                            c.fixture_directory_stage_snapshot(leader).await.unwrap(),
                            initial
                        );
                        let tr = c.db.create_trx().unwrap();
                        assert_eq!(
                            tr.get(&reverse, false).await.unwrap().unwrap().as_ref(),
                            b"occupied original locator"
                        );
                        tr.clear(&reverse);
                        tr.commit().await.unwrap();
                        let execution =
                            crate::scsi::transport::ScsiTransport::execution_guard(&device);
                        assert!(matches!(
                            c.fixture_stage_typed_before_apply(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &lane,
                                || device.fixture_set_execution_guard(None)
                            )
                            .await,
                            Err(CatalogError::OwnerFenced)
                        ));
                        device.fixture_set_execution_guard(execution);
                        assert_eq!(
                            c.fixture_directory_stage_snapshot(leader).await.unwrap(),
                            initial
                        );
                        assert!(
                            c.active_upload_result(&leader.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        c.stage_typed_directory(leader, route, epoch, reservation, &lane)
                            .await
                            .unwrap();
                        if stop == PublicationStop::ReplyLost {
                            assert!(matches!(
                                c.activate_typed_directory(
                                    leader,
                                    route,
                                    epoch + 1,
                                    reservation,
                                    &lane
                                )
                                .await,
                                Err(CatalogError::OwnerFenced)
                            ));
                            // A late competing child on the last page must block
                            // activation even for the current, fenced writer.
                            let last = intents.last().unwrap();
                            let target = child_key(namespace, last.parent, &last.name);
                            let competing_child = Uuid::new_v4();
                            let tr = c.db.create_trx().unwrap();
                            assert!(tr.get(&target, false).await.unwrap().is_none());
                            tr.set(&target, competing_child.as_bytes());
                            tr.commit().await.unwrap();
                            c.activate_typed_directory(leader, route, epoch, reservation, &lane)
                                .await
                                .expect_err("occupied last member must prevent publication");
                            let tr = c.db.create_trx().unwrap();
                            assert_eq!(
                                tr.get(&target, false).await.unwrap().unwrap().as_ref(),
                                competing_child.as_bytes()
                            );
                            tr.clear(&target);
                            tr.commit().await.unwrap();
                            Box::pin(group.assert_visibility(&c, false)).await;
                            // Another transaction conditions its write on the final
                            // member still being absent at publication.
                            let competing = c.db.create_trx().unwrap();
                            assert!(
                                lookup::resolve_read_path_at(
                                    &competing,
                                    namespace,
                                    lookup::path_components(paths.last().unwrap()).unwrap(),
                                    false,
                                )
                                .await
                                .unwrap()
                                .is_none()
                            );
                            competing.set(b"test/282/conditional", b"absent");
                            // Discard the successful commit result. The next owner
                            // has only the original requests and durable catalog.
                            drop(
                                c.activate_typed_directory(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    &lane,
                                )
                                .await
                                .unwrap(),
                            );
                            assert_eq!(competing.commit().await.unwrap_err().code(), 1020);
                            device.fixture_set_execution_guard(None);
                            prior_lane = Some(lane);
                        }
                    }
                    if prior_lane.is_none() {
                        assert!(
                            c.active_upload_result(&leader.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    drop(volume);
                    library.reset_drive(0);
                    let previous = owner.clone();
                    owner.claim.round += 1;
                    let peer = prior_lane.as_ref().map(|_| {
                        owner.claim.node = 2;
                        library.drive_as(0, 1)
                    });
                    let active = peer.as_ref().unwrap_or(&device);
                    let tr = c.db.create_trx().unwrap();
                    store(
                        &tr,
                        &owner_key(namespace, &serial, &drive),
                        Record {
                            claim: owner.claim,
                            phase: Phase::Reading { volume: volume_id },
                            densities: 1,
                            write_densities: 1,
                            write_after_unix_ms: None,
                            recall_mount: None,
                            identity_wait: false,
                        },
                    )
                    .unwrap();
                    tr.commit().await.unwrap();
                    let takeover_key = owner.claim.reservation();
                    active.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                    fence(active, takeover_key).unwrap();
                    let takeover = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                    let restarted =
                        ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap()))
                            .unwrap();
                    if let Some(lane) = prior_lane.take() {
                        assert_ne!(epoch, takeover);
                        let commands = (device.command_log(), active.command_log());
                        assert!(matches!(
                            restarted
                                .require_drive_read_owner(&serial, route, &previous)
                                .await,
                            Err(CatalogError::OwnerFenced)
                        ));
                        restarted
                            .require_drive_read_owner(&serial, route, &owner)
                            .await
                            .unwrap();
                        Box::pin(group.assert_visibility(&restarted, true)).await;
                        // The old writer may learn the outcome, even though its
                        // execution guard and reservation are no longer valid.
                        assert_eq!(
                            restarted
                                .activate_typed_directory(leader, route, epoch, reservation, &lane)
                                .await
                                .unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); member_count]
                        );
                        assert_eq!((device.command_log(), active.command_log()), commands);
                        drop(lane);
                        assert_eq!(sources.len(), intents.len());
                        let files =
                            crate::daemon::file_service::FileService::new(root.join("spool"))
                                .unwrap();
                        let control = crate::daemon::executor::DeviceCatalog {
                            catalog: std::sync::Arc::new(restarted),
                            serial: serial.clone(),
                            route,
                            storage: Default::default(),
                        };
                        for (intent, source) in intents.iter().zip(&sources) {
                            Box::pin(crate::daemon::drive::fixture_http_paged_read(
                                control.clone(),
                                owner.clone(),
                                takeover,
                                pool.id,
                                files.clone(),
                                library.clone(),
                                1,
                                &intent.ltfs_path().unwrap(),
                                source,
                                None,
                                None,
                            ))
                            .await;
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    drop(prior_lane);
                    let device = device.fixture_without_medium_token();
                    // Registered barrier proof does not establish current
                    // body identity after takeover. A bad byte must block
                    // publication without any tape mutation.
                    let flip = || {
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) =
                                &mut tape.partitions[1].objects[initial_body_start as usize]
                            else {
                                panic!("missing original body");
                            };
                            bytes[0] ^= 1;
                        })
                    };
                    flip();
                    let refused_start = device.command_log().len();
                    assert!(
                        Box::pin(restarted.checkpoint_published_deferred_body_with_admission(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            &device,
                            true,
                            || false,
                        ))
                        .await
                        .is_err()
                    );
                    assert!(
                        device.command_log()[refused_start..]
                            .iter()
                            .all(|op| !matches!(
                                *op,
                                crate::scsi::cdb::opcode::WRITE_6
                                    | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                    | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                            ))
                    );
                    assert!(
                        restarted
                            .active_upload_result(&leader.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    flip();
                    // A successful positioning command after the original
                    // readback cannot establish a new publication witness.
                    let refused_start = device.command_log().len();
                    let refused =
                        Box::pin(restarted.fixture_recover_unpublished_typed_after_verified(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            &device,
                            || {
                                crate::tape::commands::TapeDrive::new(&device)
                                    .deferred_locate(1, Some(initial_body_start))
                            },
                        ))
                        .await;
                    assert!(
                        matches!(
                            refused,
                            Err(crate::error::TapeError::ReadIntegrity(
                                "连续原正文设备证据改变"
                            ))
                        ),
                        "{refused:?}"
                    );
                    assert!(
                        device.command_log()[refused_start..]
                            .iter()
                            .all(|op| !matches!(
                                *op,
                                crate::scsi::cdb::opcode::WRITE_6
                                    | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                    | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                            ))
                    );
                    assert!(
                        restarted
                            .active_upload_result(&leader.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    let before = device.command_log().len();
                    assert!(
                        Box::pin(restarted.checkpoint_published_deferred_body_with_admission(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            &device,
                            true,
                            || false,
                        ))
                        .await
                        .unwrap()
                        .is_none()
                    );
                    assert!(device.command_log()[before..].iter().all(|op| !matches!(
                        *op,
                        crate::scsi::cdb::opcode::WRITE_6
                            | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                            | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                    )));
                    for intent in &intents {
                        assert_eq!(
                            restarted
                                .active_upload_result(&intent.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                    }
                    assert_eq!(
                        restarted
                            .list_active_children_for_route(&serial, &root_path, None, 100, route)
                            .await
                            .unwrap()
                            .unwrap()
                            .items
                            .len(),
                        member_count
                    );
                    assert_eq!(
                        restarted
                            .observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        head
                    );
                    let before = device.command_log();
                    assert!(
                        Box::pin(restarted.checkpoint_published_deferred_body_with_admission(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            &device,
                            true,
                            || false,
                        ))
                        .await
                        .unwrap()
                        .is_none()
                    );
                    assert_eq!(device.command_log(), before);
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                let commands = device.command_log();
                assert!(
                    matches!(c.fixture_stage_directory_overlay(leader, 1, true).await, Err(CatalogError::Client(error)) if error.code() == 1021)
                );
                c.fixture_stage_directory_overlay(leader, 1, false)
                    .await
                    .unwrap();
                assert!(
                    c.fixture_activate_directory_overlay(leader, route, epoch, reservation, false)
                        .await
                        .is_err()
                );
                assert_eq!(
                    c.fixture_directory_overlay_snapshot(
                        leader, &intents, &paths, &root_path, route, &owner, None
                    )
                    .await
                    .unwrap()
                    .1,
                    [0; 4]
                );
                assert!(c.publish_deferred_group(leader).await.is_err());
                let publication_lane =
                    if matches!(case, BodyCase::PagedDirectoryNormalCheckpoint(..)) {
                        Some(
                            c.fixture_capture_typed_publication_lane(leader, &device)
                                .await
                                .unwrap(),
                        )
                    } else {
                        None
                    };
                if let Some(lane) = &publication_lane {
                    c.stage_typed_directory(leader, route, epoch, reservation, lane)
                        .await
                        .unwrap();
                } else {
                    c.fixture_stage_directory_overlay(leader, member_count, false)
                        .await
                        .unwrap();
                }
                if matches!(
                    case,
                    BodyCase::PagedDirectoryPublicRefs
                        | BodyCase::PagedDirectoryCheckpoint
                        | BodyCase::PagedDirectoryNormalCheckpoint(..)
                        | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                        | BodyCase::PagedDirectoryColdRecall
                ) {
                    assert!(matches!(
                        c.fixture_stage_directory_references(leader, route, epoch, reservation, true).await,
                        Err(CatalogError::Client(error)) if error.code() == 1021
                    ));
                    c.fixture_stage_directory_references(leader, route, epoch, reservation, false)
                        .await
                        .unwrap();
                    assert!(
                        c.resolve_active_metadata_for_route(&serial, &paths[0], route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        c.resolve_active_read_source_for_drive(&serial, &paths[0], route, &owner)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        c.active_upload_result(&leader.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(matches!(
                        c.active_upload_progress(&leader.request(), route)
                            .await
                            .unwrap(),
                        crate::managed_catalog::ActiveUploadProgress::Pending
                    ));
                    assert!(matches!(
                        c.active_upload_receipt(&leader.request(), route, 1 << 20)
                            .await
                            .unwrap(),
                        UploadReceiptOutcome::Unconfirmed
                    ));
                    assert_eq!(
                        c.list_active_children_for_route(&serial, &root_path, None, 100, route)
                            .await
                            .unwrap()
                            .unwrap()
                            .items
                            .len(),
                        0
                    );

                    let reader_binary = if matches!(
                        case,
                        BodyCase::PagedDirectoryPublicRefs
                            | BodyCase::PagedDirectoryCheckpoint
                            | BodyCase::PagedDirectoryNormalCheckpoint(..)
                            | BodyCase::PagedDirectoryNormalPublishRecovery(..)
                    ) {
                        std::env::var_os("V9_NORMAL_READER_BINARY")
                    } else {
                        None
                    };
                    let original_copy = reservation::receipt_stub(leader).copy_id;
                    let original_attributes = NodeAttributes::from_file(
                        volume
                            .staged_index()
                            .find_file(&leader.ltfs_path().unwrap())
                            .unwrap(),
                    )
                    .unwrap();
                    let original_attribute_bytes = original_attributes.bytes().unwrap().to_vec();
                    let child = |phase: &str| {
                        let Some(binary) = &reader_binary else {
                            return;
                        };
                        let status = std::process::Command::new(binary)
                            .args([
                                "--ignored",
                                "--exact",
                                "normal_v9_isolated_reader",
                                "--nocapture",
                            ])
                            .env(
                                "V9_READER_REQUEST",
                                serde_json::to_string(&leader.request()).unwrap(),
                            )
                            .env("V9_READER_PATH", serde_json::to_string(&paths[0]).unwrap())
                            .env("V9_READER_ROOT", serde_json::to_string(&root_path).unwrap())
                            .env("V9_READER_COUNT", member_count.to_string())
                            .env("V9_READER_PHASE", phase)
                            .env("V9_READER_COPY", original_copy.to_string())
                            .env("V9_READER_VOLUME", volume_id.to_string())
                            .env(
                                "V9_READER_ATTRIBUTES",
                                serde_json::to_string(&original_attribute_bytes).unwrap(),
                            )
                            .env("V9_READER_FIRST_BLOCK", initial_body_start.to_string())
                            .status()
                            .unwrap();
                        assert!(status.success(), "ordinary reader phase {phase} failed");
                    };
                    child("staged");
                    let sibling = &intents[member_count - 1];
                    let sibling_file = active_batch::file_claim_key_for(namespace, sibling.file_id);
                    let tr = c.db.create_trx().unwrap();
                    let saved = tr
                        .get(&sibling_file, false)
                        .await
                        .unwrap()
                        .unwrap()
                        .to_vec();
                    tr.clear(&sibling_file);
                    tr.commit().await.unwrap();
                    if let Some(lane) = &publication_lane {
                        assert!(
                            c.activate_typed_directory(leader, route, epoch, reservation, lane)
                                .await
                                .is_err()
                        );
                    }
                    assert!(
                        c.fixture_activate_directory_overlay(
                            leader,
                            route,
                            epoch,
                            reservation,
                            false
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        c.resolve_active_metadata_for_route(&serial, &paths[0], route)
                            .await
                            .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&sibling_file, &saved);
                    tr.commit().await.unwrap();

                    assert!(
                        c.fixture_activate_directory_overlay(
                            leader,
                            route,
                            epoch + 1,
                            reservation,
                            false
                        )
                        .await
                        .is_err()
                    );
                    let old_version = c.db.create_trx().unwrap().get_read_version().await.unwrap();
                    if let Some(lane) = &publication_lane {
                        // A normal marker activation must refuse a stale
                        // execution, and atomically publish all original
                        // members even when the first response is discarded.
                        assert!(
                            c.activate_typed_directory(leader, route, epoch + 1, reservation, lane)
                                .await
                                .is_err()
                        );
                        let issue = c.fixture_typed_checkpoint_history_keys(leader)[2].clone();
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&issue, b"orphan checkpoint issue");
                        tr.commit().await.unwrap();
                        assert!(matches!(
                            c.stage_typed_directory(leader, route, epoch, reservation, lane)
                                .await,
                            Err(CatalogError::Corrupt(_))
                        ));
                        assert!(matches!(
                            c.activate_typed_directory(leader, route, epoch, reservation, lane)
                                .await,
                            Err(CatalogError::Corrupt(_))
                        ));
                        assert!(
                            c.active_upload_result(&leader.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        let tr = c.db.create_trx().unwrap();
                        tr.clear(&issue);
                        tr.commit().await.unwrap();
                        let unrelated =
                            reservation::directory_overlay::TypedPublicationLane::capture(
                                &device, [0; 32],
                            )
                            .unwrap();
                        assert!(matches!(
                            c.activate_typed_directory(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &unrelated
                            )
                            .await,
                            Err(CatalogError::Corrupt("分页发布原正文证明不同"))
                        ));
                        drop(unrelated);
                        let execution =
                            crate::scsi::transport::ScsiTransport::execution_guard(&device);
                        device.fixture_set_execution_guard(None);
                        assert!(matches!(
                            c.activate_typed_directory(leader, route, epoch, reservation, lane)
                                .await,
                            Err(CatalogError::OwnerFenced)
                        ));
                        device.fixture_set_execution_guard(execution);
                        assert!(
                            c.active_upload_result(&leader.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        assert_eq!(
                            c.activate_typed_directory(leader, route, epoch, reservation, lane)
                                .await
                                .unwrap(),
                            vec![PublishOutcome::Applied(1); member_count]
                        );
                    } else {
                        assert!(matches!(
                            c.fixture_activate_directory_overlay(leader, route, epoch, reservation, true).await,
                            Err(CatalogError::Client(error)) if error.code() == 1021
                        ));
                    }
                    let mut pinned = c.db.create_trx().unwrap();
                    pinned.set_read_version(old_version);
                    assert_eq!(
                        routing::require_expected_active_namespace(&pinned, &serial, Some(route))
                            .await
                            .unwrap(),
                        namespace
                    );
                    assert!(
                        lookup::resolve_read_path_at(
                            &pinned,
                            namespace,
                            lookup::path_components(&paths[0]).unwrap(),
                            false
                        )
                        .await
                        .unwrap()
                        .is_none()
                    );
                    drop(pinned);
                    if let Some(lane) = &publication_lane {
                        assert_eq!(
                            c.publish_typed_deferred_group(leader, route, epoch, reservation, lane)
                                .await
                                .unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); member_count]
                        );
                    } else {
                        c.fixture_activate_directory_overlay(
                            leader,
                            route,
                            epoch,
                            reservation,
                            false,
                        )
                        .await
                        .unwrap();
                    }
                    drop(publication_lane);
                    if case == BodyCase::PagedDirectoryPublicRefs && reader_binary.is_some() {
                        child("published");
                        let tr = c.db.create_trx().unwrap();
                        let saved = tr
                            .get(&sibling_file, false)
                            .await
                            .unwrap()
                            .unwrap()
                            .to_vec();
                        tr.clear(&sibling_file);
                        tr.commit().await.unwrap();
                        child("corrupt");
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&sibling_file, &saved);
                        tr.commit().await.unwrap();
                        child("published");
                        let marker = c.fixture_directory_overlay_marker_key(leader);
                        let tr = c.db.create_trx().unwrap();
                        let saved = tr.get(&marker, false).await.unwrap().unwrap().to_vec();
                        tr.clear(&marker);
                        tr.commit().await.unwrap();
                        child("corrupt");
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&marker, &saved);
                        tr.commit().await.unwrap();
                        child("published");
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    if let BodyCase::PagedDirectoryNormalCheckpoint(force, sg, readback_fault) =
                        case
                    {
                        drop(volume);
                        let device = if sg {
                            device.fixture_sg_epoch()
                        } else {
                            device.fixture_without_medium_token()
                        };
                        let before = device.command_log().len();
                        assert!(
                            Box::pin(c.checkpoint_published_deferred_body_with_admission(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                true,
                                || false,
                            ))
                            .await
                            .unwrap()
                            .is_none()
                        );
                        assert_eq!(device.command_log().len(), before);
                        // A foreground request arriving only at the final
                        // plan admission must still prevent index issuance.
                        let before = device.command_log().len();
                        device.start_timing(std::time::Instant::now());
                        let mut admissions = 0;
                        assert!(
                            Box::pin(c.checkpoint_published_deferred_body_with_admission(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                true,
                                || {
                                    admissions += 1;
                                    admissions < 4
                                },
                            ))
                            .await
                            .unwrap()
                            .is_none()
                        );
                        assert_eq!(admissions, 4);
                        let trace = device.finish_timing();
                        assert!(
                            trace
                                .iter()
                                .filter(|entry| entry.cdb[0]
                                    == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                                .all(|entry| entry.cdb == crate::scsi::cdb::write_filemarks(0))
                        );
                        let commands = device.command_log();
                        assert!(!commands[before..].iter().any(|&opcode| matches!(
                            opcode,
                            crate::scsi::cdb::opcode::WRITE_6
                                | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                        )));
                        let tr = c.db.create_trx().unwrap();
                        let keys = c.fixture_typed_checkpoint_history_keys(leader);
                        for key in [&keys[0], &keys[2], &keys[3]] {
                            assert!(tr.get(key, false).await.unwrap().is_none());
                        }
                        drop(tr);
                        // The ordinary guarded lane may lack a global medium
                        // mutation token, as SG does. Keep exact original body
                        // SHA, DP construct, and the retained IP identity.
                        if readback_fault {
                            let before = device.command_log().len();
                            device.start_timing(std::time::Instant::now());
                            let failed = Box::pin(c.fixture_checkpoint_ordinary_typed_with_hooks(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                || {
                                    // The original body is already read. The
                                    // next READ is the freshly sealed index's
                                    // opening mark after successful WRITE/WFM0.
                                    device.inject(crate::scsi::onboarding_test_fixture::Fault {
                                        opcode: crate::scsi::cdb::opcode::READ_6,
                                        action: crate::scsi::onboarding_test_fixture::FaultAction::InvalidateGuardedLane,
                                        after: 0,
                                        remaining: 1,
                                    });
                                    Ok(())
                                },
                            ))
                            .await;
                            assert!(failed.is_err(), "changed lane must not settle a fresh DP");
                            assert_fresh_checkpoint_mam_reads(&device.finish_timing(), &[0, 1]);
                            let commands = device.command_log();
                            let commands = &commands[before..];
                            let index = commands
                                .iter()
                                .rposition(|opcode| *opcode == crate::scsi::cdb::opcode::WRITE_6)
                                .expect("new DP was written");
                            assert_eq!(
                                commands
                                    .iter()
                                    .filter(|opcode| **opcode == crate::scsi::cdb::opcode::WRITE_6)
                                    .count(),
                                1
                            );
                            assert!(
                                commands[index + 1..].contains(&crate::scsi::cdb::opcode::READ_6)
                            );
                            assert!(
                                crate::scsi::transport::ScsiTransport::guarded_handle_id(&device)
                                    .is_none()
                            );
                        } else {
                            device.inject(crate::scsi::onboarding_test_fixture::Fault {
                                opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                                action:
                                    crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                                        sense_key: 6,
                                        asc: 0x29,
                                        ascq: 0,
                                    },
                                after: 0,
                                remaining: 1,
                            });
                            assert!(
                                Box::pin(c.checkpoint_published_deferred_body_with_admission(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    &device,
                                    true,
                                    || true,
                                ))
                                .await
                                .is_err()
                            );
                        }
                        device.clear_faults();
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            head
                        );
                        assert_eq!(
                            c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                                .await
                                .unwrap(),
                            Some(leader.clone()),
                            "failed fresh checkpoint must retain its original plan"
                        );
                        child("published");
                        let mut device = if readback_fault {
                            // The original simulator handle cannot be
                            // requalified after lane loss. Reopen the same
                            // nexus while retaining and checking its current
                            // writer authority and reservation.
                            let reopened = library.drive(0).fixture_sg_epoch();
                            reopened.fixture_set_execution_guard(Some((
                                owner.claim.round,
                                &paged_get_permission as *const _ as usize,
                            )));
                            crate::scsi::reservation::verify_holder_without_ua_retry(
                                &reopened,
                                reservation,
                            )
                            .unwrap();
                            reopened
                        } else {
                            device
                        };
                        // A successful external LOCATE after the original
                        // SHA readback changes only the SG-like session
                        // epoch. FDB and physical PR remain current; the
                        // retained read witness must stop every mutation.
                        let before = device.command_log().len();
                        let refused = Box::pin(c.fixture_checkpoint_ordinary_typed_with_hooks(
                            leader,
                            route,
                            epoch,
                            reservation,
                            &device,
                            || {
                                crate::tape::commands::TapeDrive::new(&device)
                                    .deferred_locate(1, Some(initial_body_start))
                            },
                        ))
                        .await;
                        assert!(
                            matches!(
                                refused,
                                Err(crate::error::TapeError::ReadIntegrity(
                                    "分页原正文读回通道改变"
                                ))
                            ),
                            "{refused:?}"
                        );
                        let commands = device.command_log();
                        assert!(commands[before..].contains(&crate::scsi::cdb::opcode::READ_6));
                        assert!(!commands[before..].iter().any(|opcode| matches!(
                            *opcode,
                            crate::scsi::cdb::opcode::WRITE_6
                                | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                        )));
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            head
                        );

                        let before = device.command_log().len();
                        let original_dp = library.cartridge(barcode).unwrap().partitions[1]
                            .objects
                            .clone();
                        if readback_fault {
                            device.start_timing(std::time::Instant::now());
                        }
                        let settled =
                            Box::pin(c.checkpoint_published_deferred_body_with_admission(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                !force,
                                || true,
                            ))
                            .await
                            .unwrap()
                            .unwrap();
                        if readback_fault {
                            let trace = device.finish_timing();
                            assert!(
                                trace.iter().any(|command| {
                                    command.cdb == crate::scsi::cdb::locate_eod_16(1)
                                }),
                                "original sealed recovery must explicitly locate actual EOD"
                            );
                        }
                        assert_eq!(settled.generation, head.generation + 1);
                        assert!(!settled.incremental);
                        let writes = device.command_log()[before..]
                            .iter()
                            .filter(|&&opcode| opcode == crate::scsi::cdb::opcode::WRITE_6)
                            .count();
                        assert_eq!(
                            writes,
                            usize::from(force),
                            "recover original DP without duplicate writes; forced IP writes once"
                        );
                        assert_eq!(
                            library.cartridge(barcode).unwrap().partitions[1].objects,
                            original_dp
                        );
                        assert_eq!(
                            c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                                .await
                                .unwrap(),
                            None
                        );
                        let tr = c.db.create_trx().unwrap();
                        assert_eq!(
                            active_volume::deferred_ip_debt_at(&tr, volume_id)
                                .await
                                .unwrap(),
                            (!force).then_some(settled)
                        );
                        for intent in &intents {
                            for key in c.fixture_directory_original_claim_keys(intent) {
                                assert!(tr.get(&key, false).await.unwrap().is_none());
                            }
                        }
                        drop(tr);
                        child("settled");
                        let lane = c
                            .fixture_capture_typed_publication_lane(leader, &device)
                            .await
                            .unwrap();
                        assert_eq!(
                            c.publish_typed_deferred_group(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &lane
                            )
                            .await
                            .unwrap(),
                            vec![PublishOutcome::AlreadyApplied(1); member_count]
                        );
                        drop(lane);
                        let dp = library.cartridge(barcode).unwrap().partitions[1]
                            .objects
                            .clone();
                        if bad_ip {
                            use crate::ltfs::mam::{ATTR_VCI, VolumeCoherencyInfo};
                            let idle_retry = || {
                                Box::pin(c.checkpoint_deferred_maintenance_with_policy(
                                    &serial,
                                    route,
                                    epoch,
                                    volume_id,
                                    reservation,
                                    &device,
                                    false,
                                    || true,
                                ))
                            };
                            let assert_no_mutation = |from: usize| {
                                assert!(!device.command_log()[from..].iter().any(|op| matches!(
                                    *op,
                                    cdb::opcode::WRITE_6
                                        | cdb::opcode::WRITE_ATTRIBUTE
                                        | cdb::opcode::WRITE_FILEMARKS_6
                                )));
                            };
                            let saved_mam = library.cartridge(barcode).unwrap().mam;
                            assert!(library.with_cartridge_mut(barcode, |tape| {
                                let bytes = &mut tape.mam.get_mut(&(1, ATTR_VCI)).unwrap().1;
                                let mut vci = VolumeCoherencyInfo::decode(bytes).unwrap();
                                vci.block += 1;
                                *bytes = vci.encode().unwrap();
                            }));
                            let before = device.command_log().len();
                            assert!(
                                Box::pin(c.checkpoint_deferred_ip_maintenance(
                                    &serial,
                                    route,
                                    epoch,
                                    volume_id,
                                    reservation,
                                    &device
                                ))
                                .await
                                .is_err()
                            );
                            assert!(!device.command_log()[before..].iter().any(|op| matches!(
                                *op,
                                cdb::opcode::WRITE_6
                                    | cdb::opcode::WRITE_ATTRIBUTE
                                    | cdb::opcode::WRITE_FILEMARKS_6
                                    | cdb::opcode::LOCATE_16
                            )));
                            assert!(
                                library.with_cartridge_mut(barcode, |tape| tape.mam = saved_mam)
                            );

                            let ip = library.cartridge(barcode).unwrap().partitions[0]
                                .objects
                                .clone();
                            if bad_layout {
                                // Even matching fresh VCIs are not physical DP proof.
                                let record = settled.location.start_block as usize;
                                assert!(library.with_cartridge_mut(barcode, |tape| {
                                    let LogicalObject::Record(bytes) =
                                        &mut tape.partitions[1].objects[record]
                                    else {
                                        panic!("missing DP record")
                                    };
                                    bytes[0] ^= 1;
                                }));
                                let start = device.command_log().len();
                                assert!(
                                    Box::pin(c.checkpoint_deferred_ip_maintenance(
                                        &serial,
                                        route,
                                        epoch,
                                        volume_id,
                                        reservation,
                                        &device
                                    ))
                                    .await
                                    .is_err()
                                );
                                assert_no_mutation(start);
                                assert!(library.with_cartridge_mut(barcode, |tape| {
                                    tape.partitions[1].objects[record] = dp[record].clone();
                                    // The two labels agree with each other but not with
                                    // the settled, fixed-size paged body admission.
                                    for part in &mut tape.partitions[..2] {
                                        let LogicalObject::Record(bytes) = &mut part.objects[2]
                                        else {
                                            panic!("missing label")
                                        };
                                        let mut altered =
                                            crate::ltfs::label::LtfsLabel::parse(bytes).unwrap();
                                        altered.blocksize = 256 * 1024;
                                        *bytes = altered.to_xml().unwrap().to_vec();
                                    }
                                }));
                            } else {
                                let block = ip.len() - 2;
                                assert!(library.with_cartridge_mut(barcode, |tape| {
                                    let LogicalObject::Record(bytes) =
                                        &mut tape.partitions[0].objects[block]
                                    else {
                                        panic!("missing IP record")
                                    };
                                    bytes[0] ^= 1;
                                }));
                            }
                            device.start_timing(std::time::Instant::now());
                            let failure = Box::pin(c.checkpoint_deferred_ip_maintenance(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                &device,
                            ))
                            .await
                            .unwrap_err();
                            let trace = device.finish_timing();
                            use crate::scsi::cdb;
                            let mutations: Vec<_> = trace
                                .iter()
                                .filter(|e| {
                                    matches!(
                                        e.cdb[0],
                                        cdb::opcode::WRITE_6
                                            | cdb::opcode::WRITE_FILEMARKS_6
                                            | cdb::opcode::WRITE_ATTRIBUTE
                                    )
                                })
                                .map(|e| e.cdb.to_vec())
                                .collect();
                            assert_eq!(mutations, [cdb::write_filemarks(0).to_vec()], "{failure}");
                            assert!(
                                c.deferred_ip_maintenance_due_policy(
                                    &serial,
                                    route,
                                    epoch,
                                    volume_id,
                                    reservation,
                                    false,
                                    false
                                )
                                .await
                                .unwrap()
                            );
                            let pending =
                                c.db.create_trx()
                                    .unwrap()
                                    .get(&active_volume::deferred_maintenance_key(volume_id), false)
                                    .await
                                    .unwrap()
                                    .unwrap();
                            assert_eq!(pending[32], 5, "older writers must reject the sealed plan");
                            if bad_layout {
                                let before = device.command_log().len();
                                assert!(
                                    idle_retry().await.is_err(),
                                    "idle retry must also check the original block size"
                                );
                                assert_no_mutation(before);
                                assert!(library.with_cartridge_mut(barcode, |tape| {
                                    tape.partitions[0].objects[2] = ip[2].clone();
                                    tape.partitions[1].objects[2] = dp[2].clone();
                                }));
                            }
                            let block = ip.len() - 2;
                            assert!(library.with_cartridge_mut(barcode, |tape| {
                                tape.partitions[0].objects[block] = ip[block].clone();
                                assert_eq!(tape.partitions[0].objects, ip);
                            }));
                            // Even an already sealed plan must not overwrite a cartridge
                            // whose DP and IP labels disagree on an otherwise valid field.
                            let label = library.cartridge(barcode).unwrap().partitions[1].objects
                                [2]
                            .clone();
                            assert!(library.with_cartridge_mut(barcode, |tape| {
                                let LogicalObject::Record(bytes) =
                                    &mut tape.partitions[1].objects[2]
                                else {
                                    panic!("missing DP label")
                                };
                                let mut altered =
                                    crate::ltfs::label::LtfsLabel::parse(bytes).unwrap();
                                altered.creator.push_str("-conflict");
                                *bytes = altered.to_xml().unwrap().to_vec();
                            }));
                            let before = device.command_log().len();
                            assert!(
                                Box::pin(c.checkpoint_deferred_ip_maintenance(
                                    &serial,
                                    route,
                                    epoch,
                                    volume_id,
                                    reservation,
                                    &device
                                ))
                                .await
                                .is_err(),
                                "sealed recovery must verify both labels"
                            );
                            assert!(
                                idle_retry().await.is_err(),
                                "idle recovery must not bypass a sealed label conflict"
                            );
                            assert_no_mutation(before);
                            assert!(
                                library.with_cartridge_mut(barcode, |tape| tape.partitions[1]
                                    .objects[2] = label)
                            );
                        }
                        if stale_ip_seal {
                            let before = device.command_log().len();
                            let mut admissions = 0;
                            let failed =
                                Box::pin(c.checkpoint_deferred_ip_maintenance_with_admission(
                                    &serial,
                                    route,
                                    epoch,
                                    volume_id,
                                    reservation,
                                    &device,
                                    || {
                                        admissions += 1;
                                        // At the last admission immediately before sealing, change
                                        // only the SG session epoch. The actual EOD still matches.
                                        if admissions == 4 {
                                            crate::tape::commands::TapeDrive::new(&device)
                                                .deferred_locate(1, None)
                                                .unwrap();
                                        }
                                        true
                                    },
                                ))
                                .await;
                            assert_eq!(admissions, 4);
                            assert!(failed.is_err());
                            assert!(
                                !device.command_log()[before..].iter().any(|opcode| matches!(
                                    *opcode,
                                    crate::scsi::cdb::opcode::WRITE_6
                                        | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                        | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                                ))
                            );
                            // DP Full normally has no idle work. Only a sealed original plan
                            // makes it due even with periodic IP disabled.
                            assert!(
                                c.deferred_ip_maintenance_due_policy(
                                    &serial,
                                    route,
                                    epoch,
                                    volume_id,
                                    reservation,
                                    false,
                                    false
                                )
                                .await
                                .unwrap()
                            );
                        }
                        if !force {
                            device.start_timing(std::time::Instant::now());
                            let injection =
                                ip_fault.map(|fault| fault.inject(&mut device, library.drive(0)));
                            let done = Box::pin(c.checkpoint_ip_for_unload(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                &device,
                                || true,
                            ))
                            .await;
                            let trace = device.finish_timing();
                            if let Some(injected) = injection {
                                assert!(injected.load(std::sync::atomic::Ordering::Acquire));
                            }
                            if ip_outcome.expect_stop(done.as_ref().err(), &trace) {
                                let tr = c.db.create_trx().unwrap();
                                assert_eq!(
                                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                                        .await
                                        .unwrap(),
                                    Some(settled)
                                );
                                assert!(
                                    tr.get(
                                        &active_volume::deferred_maintenance_key(volume_id),
                                        false
                                    )
                                    .await
                                    .unwrap()
                                    .is_some()
                                );
                                std::fs::remove_dir_all(root).unwrap();
                                return;
                            }
                            let done = done.unwrap().unwrap();
                            assert_eq!(done.index, settled);
                            if stale_ip_seal || bad_ip {
                                ip_readback::assert_final_full_readback(
                                    &trace,
                                    settled.location.start_block,
                                    ip_outcome == IpOutcome::WithoutHints,
                                );
                                assert!(done.unload_end.is_none(), "recovery exported an end");
                                assert_eq!(
                                    trace
                                        .iter()
                                        .filter(|entry| entry.cdb[0]
                                            == crate::scsi::cdb::opcode::WRITE_6)
                                        .count(),
                                    1,
                                    "recover the sealed original with just one IP write"
                                );
                            } else if sg && !readback_fault {
                                // Each old VCI is inspected, updated, and independently read back.
                                assert_fresh_checkpoint_mam_reads(&trace, &[0, 0, 1, 1]);
                                let locates = trace
                                    .iter()
                                    .filter(|command| {
                                        command.cdb[0] == crate::scsi::cdb::opcode::LOCATE_16
                                    })
                                    .collect::<Vec<_>>();
                                let labels = locates
                                    .iter()
                                    .filter(|command| {
                                        command.cdb
                                            == crate::scsi::cdb::locate_16(0, 2, true, false)
                                    })
                                    .count();
                                let changes = std::iter::once(1)
                                    .chain(locates.iter().map(|c| c.cdb[3]))
                                    .zip(locates.iter().map(|c| c.cdb[3]))
                                    .filter(|(from, to)| from != to)
                                    .count();
                                let diagnostic = format!(
                                    "ordinary SG IP catch-up: {labels} label LOCATE, {} total LOCATE, {changes} partition changes",
                                    locates.len()
                                );
                                eprintln!("{diagnostic}");
                                assert_eq!((labels, changes), (1, 2), "{diagnostic}");
                                // TD8: DP tail -> DP label -> DP tail alone took 163 s.
                                // Visit both labels in one pass on the way to old IP.
                                let dp_label = crate::scsi::cdb::locate_16(1, 2, true, false);
                                let ip_label = crate::scsi::cdb::locate_16(0, 2, true, false);
                                assert_eq!(locates.iter().filter(|c| c.cdb == dp_label).count(), 1);
                                assert!(
                                    locates
                                        .windows(2)
                                        .any(|pair| pair[0].cdb == dp_label
                                            && pair[1].cdb == ip_label),
                                    "DP label must not cause a separate return to the DP tail"
                                );
                                assert!(
                                    locates.iter().all(|c| c.cdb
                                        != crate::scsi::cdb::locate_16(
                                            1,
                                            settled.location.start_block,
                                            true,
                                            false
                                        )),
                                    "duplicate DP XML seek"
                                );
                                assert!(
                                    locates
                                        .iter()
                                        .all(|c| c.cdb
                                            != crate::scsi::cdb::locate_16(0, 5, true, false)),
                                    "duplicate IP XML seek"
                                );
                                ip_readback::assert_final_full_readback(
                                    &trace,
                                    settled.location.start_block,
                                    false,
                                );
                                assert_fresh_ip_dp_readbacks(&trace, settled.location.start_block);
                                assert_eq!(
                                    trace
                                        .iter()
                                        .filter(|command| command.cdb[0]
                                            == crate::scsi::cdb::opcode::WRITE_6)
                                        .count(),
                                    1
                                );
                                let end = done.unload_end.expect("fresh SG DP end");
                                let start = device.command_log().len();
                                assert_eq!(
                                    end.confirm_unload_position(&device, reservation).unwrap(),
                                    dp.len() as u64,
                                );
                                use crate::scsi::cdb::opcode;
                                assert_eq!(
                                    &device.command_log()[start..],
                                    &[opcode::READ_POSITION, opcode::READ_ATTRIBUTE]
                                );
                                // Another handle moves the tape without changing
                                // this SG session or the medium's VCR.
                                let other = library.drive(0);
                                let drive = crate::tape::commands::TapeDrive::new(&other);
                                drive.deferred_locate(1, Some(2)).unwrap();
                                let before = device.command_log().len();
                                assert!(end.confirm_unload_position(&device, reservation).is_err());
                                assert_eq!(
                                    &device.command_log()[before..],
                                    &[opcode::READ_POSITION]
                                );
                                drive.deferred_locate(1, None).unwrap();
                                // Same position and local epoch, changed media elsewhere.
                                let vcr = library.cartridge(barcode).unwrap().vcr;
                                assert!(library.with_cartridge_mut(barcode, |tape| tape.vcr += 1));
                                assert!(matches!(
                                    end.confirm_unload_position(&device, reservation),
                                    Err(crate::error::TapeError::ReadIntegrity(
                                        "归槽前 DP 卷尾 VCR 改变"
                                    ))
                                ));
                                assert!(library.with_cartridge_mut(barcode, |tape| tape.vcr = vcr));
                                crate::tape::commands::TapeDrive::new(&device)
                                    .deferred_locate(1, None)
                                    .unwrap();
                                let before = device.command_log().len();
                                assert!(end.confirm_unload_position(&device, reservation).is_err());
                                assert_eq!(device.command_log().len(), before);
                            }
                        }
                        assert_eq!(
                            library.cartridge(barcode).unwrap().partitions[1].objects,
                            dp
                        );
                        let tr = c.db.create_trx().unwrap();
                        assert!(
                            active_volume::deferred_ip_debt_at(&tr, volume_id)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        drop(tr);
                        child("settled");
                        let mounted = LtfsVolume::mount(&device).unwrap();
                        if sg {
                            let recovery = mounted.recovery();
                            for partition in [&recovery.ip, &recovery.dp] {
                                // Without a direct baseline neither old VCI may be
                                // trusted. The independent remount must still find
                                // both new constructs and all original objects.
                                assert_eq!(partition.hint_used, ip_outcome == IpOutcome::WithHints);
                                assert_eq!(
                                    partition.last_index.as_ref().unwrap().index.generation,
                                    settled.generation
                                );
                            }
                        }
                        for intent in &intents {
                            assert!(
                                mounted
                                    .index()
                                    .find_file(&intent.ltfs_path().unwrap())
                                    .is_some()
                            );
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    if matches!(
                        case,
                        BodyCase::PagedDirectoryCheckpoint | BodyCase::PagedDirectoryColdRecall
                    ) {
                        // Forge the exact canonical publication bytes while
                        // deleting every typed locator and registration. Live
                        // original Q still forbids an ordinary public source;
                        // only the scoped discarded RYW fixture may use it.
                        let saved = c
                            .fixture_inject_unsettled_canonical_rows(
                                leader,
                                route,
                                epoch,
                                reservation,
                            )
                            .await
                            .unwrap();
                        assert!(
                            c.resolve_active_read_source_for_drive(
                                &serial, &paths[0], route, &owner
                            )
                            .await
                            .is_err()
                        );
                        assert!(
                            c.active_upload_result(&leader.request(), route)
                                .await
                                .is_err()
                        );
                        let tr = c.db.create_trx().unwrap();
                        for (key, value) in saved {
                            if let Some(value) = value {
                                tr.set(&key, &value);
                            } else {
                                tr.clear(&key);
                            }
                        }
                        tr.commit().await.unwrap();
                        // A partially materialized group must retain one original
                        // logical view until the exact physical checkpoint closes Q.
                        c.fixture_materialize_typed_layouts(
                            leader,
                            route,
                            epoch,
                            reservation,
                            1,
                            false,
                        )
                        .await
                        .unwrap();
                        let marker = c.fixture_directory_overlay_marker_key(leader);
                        let peer = active_batch::file_claim_key_for(namespace, sibling.file_id);
                        let writer = [
                            PREFIX,
                            b"drive-write-owner/1/",
                            namespace.as_bytes(),
                            volume_id.as_bytes(),
                        ]
                        .concat();
                        let original_block = volume
                            .staged_index()
                            .find_file(&leader.ltfs_path().unwrap())
                            .unwrap()
                            .extents[0]
                            .start_block;
                        let tr = c.db.create_trx().unwrap();
                        let original_marker =
                            tr.get(&marker, false).await.unwrap().unwrap().to_vec();
                        assert!(
                            tr.get(&head_key(namespace, leader.file_id), false)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        drop(tr);
                        drop(volume);
                        // Missing original peer or current writer must block
                        // before the cold mount or any command.
                        for key in [&peer, &writer] {
                            let tr = c.db.create_trx().unwrap();
                            let saved = tr.get(key, false).await.unwrap().unwrap().to_vec();
                            tr.clear(key);
                            tr.commit().await.unwrap();
                            let before = device.command_log();
                            assert!(
                                c.fixture_checkpoint_typed_directory(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    &device,
                                    false
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), before);
                            let tr = c.db.create_trx().unwrap();
                            tr.set(key, &saved);
                            tr.commit().await.unwrap();
                        }
                        let target_conflicts = active_volume::checkpoint_target_keys(head)
                            .unwrap()
                            .into_iter()
                            .chain([
                                active_batch::batch_key(volume_id, head.generation + 1),
                                active_batch::prepared_batch_key(volume_id, head.generation + 1),
                            ])
                            .collect::<Vec<_>>();
                        // A contradictory target history or legacy batch may not
                        // allow even the original cold WFM0 rebarrier.
                        for key in &target_conflicts {
                            let tr = c.db.create_trx().unwrap();
                            assert!(tr.get(key, false).await.unwrap().is_none());
                            tr.set(key, b"orphan checkpoint target");
                            tr.commit().await.unwrap();
                            let before = device.command_log();
                            assert!(
                                c.fixture_checkpoint_typed_directory(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    &device,
                                    false
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), before);
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(key);
                            tr.commit().await.unwrap();
                        }
                        // Revoke only the original FDB writer after the actual
                        // body readback, leaving the simulator's PR untouched.
                        // The independent WFM0 admission must still fence it.
                        let tr = c.db.create_trx().unwrap();
                        let saved_writer = tr.get(&writer, false).await.unwrap().unwrap().to_vec();
                        drop(tr);
                        let before = device.command_log().len();
                        let mut unset_version = 0;
                        assert!(
                            c.fixture_checkpoint_typed_directory_with_hooks(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                false,
                                &mut unset_version,
                                || {
                                    futures_executor::block_on(async {
                                        let tr = c.db.create_trx().unwrap();
                                        tr.clear(&writer);
                                        tr.commit().await.unwrap();
                                    });
                                    Ok(())
                                }
                            )
                            .await
                            .is_err()
                        );
                        assert_eq!(unset_version, 0);
                        let commands = device.command_log();
                        assert!(commands[before..].contains(&crate::scsi::cdb::opcode::READ_6));
                        assert!(!commands[before..].iter().any(|opcode| matches!(
                            *opcode,
                            crate::scsi::cdb::opcode::WRITE_6
                                | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                        )));
                        let tr = c.db.create_trx().unwrap();
                        assert!(tr.get(&writer, false).await.unwrap().is_none());
                        tr.set(&writer, &saved_writer);
                        tr.commit().await.unwrap();
                        // Actual DP/IP Full, unknown VCI response. Both original
                        // typed visibility and original Q survive the failed attempt.
                        device.start_timing(std::time::Instant::now());
                        device.inject(crate::scsi::onboarding_test_fixture::Fault {
                            opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                            action:
                                crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                                    sense_key: 6,
                                    asc: 0x29,
                                    ascq: 0,
                                },
                            after: 0,
                            remaining: 1,
                        });
                        assert!(
                            c.fixture_checkpoint_typed_directory(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                false
                            )
                            .await
                            .is_err()
                        );
                        device.clear_faults();
                        let trace = device.finish_timing();
                        use crate::scsi::cdb::opcode;
                        let mutations = trace
                            .iter()
                            .filter(|entry| {
                                matches!(
                                    entry.cdb[0],
                                    opcode::WRITE_6
                                        | opcode::WRITE_FILEMARKS_6
                                        | opcode::WRITE_ATTRIBUTE
                                )
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(mutations[0].cdb, crate::scsi::cdb::write_filemarks(0));
                        let writes = mutations
                            .iter()
                            .filter(|entry| entry.cdb[0] == opcode::WRITE_6)
                            .collect::<Vec<_>>();
                        assert_eq!(writes.len(), 2, "only the two physical index writes");
                        assert!(writes.iter().all(|entry| {
                            entry.transferred_bytes.is_some_and(|bytes| bytes < 524288)
                        }));
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            head
                        );
                        assert_eq!(
                            c.active_upload_result(&leader.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                        let tr = c.db.create_trx().unwrap();
                        for intent in &intents {
                            assert!(
                                tr.get(&head_key(namespace, intent.file_id), false)
                                    .await
                                    .unwrap()
                                    .is_none()
                            );
                            assert!(
                                tr.get(&c.fixture_directory_original_claim_keys(intent)[0], false)
                                    .await
                                    .unwrap()
                                    .is_some()
                            );
                        }
                        drop(tr);
                        // Even exact physical DP already present cannot repair
                        // or publish through conflicting next-generation rows.
                        for key in &target_conflicts {
                            let tr = c.db.create_trx().unwrap();
                            assert!(tr.get(key, false).await.unwrap().is_none());
                            tr.set(key, b"orphan checkpoint target");
                            tr.commit().await.unwrap();
                            let before = device.command_log();
                            assert!(
                                c.fixture_checkpoint_typed_directory(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    &device,
                                    false
                                )
                                .await
                                .is_err()
                            );
                            assert_eq!(device.command_log(), before);
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(key);
                            tr.commit().await.unwrap();
                        }
                        // A matching DP index alone is not a body proof after
                        // unknown reply. Corrupt original body, deny settlement
                        // without rewriting it, then restore the test medium.
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) =
                                &mut tape.partitions[1].objects[original_block as usize]
                            else {
                                panic!("original body missing")
                            };
                            bytes[0] ^= 1;
                        });
                        let before = device.command_log().len();
                        assert!(
                            c.fixture_checkpoint_typed_directory(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                false
                            )
                            .await
                            .is_err()
                        );
                        assert!(
                            !device.command_log()[before..]
                                .contains(&crate::scsi::cdb::opcode::WRITE_6)
                        );
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            head
                        );
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) =
                                &mut tape.partitions[1].objects[original_block as usize]
                            else {
                                panic!("original body missing")
                            };
                            bytes[0] ^= 1;
                        });
                        // Revoke the physical proof only after the original
                        // SHA was verified. FDB and PR stay valid but the
                        // strict simulator medium token changed; no recovery
                        // barrier, index, or VCI mutation may follow.
                        let before = device.command_log().len();
                        let mut unset_version = 0;
                        assert!(
                            c.fixture_checkpoint_typed_directory_with_hooks(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                false,
                                &mut unset_version,
                                || {
                                    assert!(library.with_cartridge_mut(barcode, |tape| {
                                        let LogicalObject::Record(bytes) = &mut tape.partitions[1]
                                            .objects
                                            [original_block as usize]
                                        else {
                                            panic!("original body missing");
                                        };
                                        bytes[0] ^= 1;
                                    }));
                                    Ok(())
                                },
                            )
                            .await
                            .is_err()
                        );
                        assert_eq!(unset_version, 0);
                        let commands = device.command_log();
                        assert!(commands[before..].contains(&crate::scsi::cdb::opcode::READ_6));
                        assert!(!commands[before..].iter().any(|opcode| matches!(
                            *opcode,
                            crate::scsi::cdb::opcode::WRITE_6
                                | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                                | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
                        )));
                        assert!(library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) =
                                &mut tape.partitions[1].objects[original_block as usize]
                            else {
                                panic!("original body missing");
                            };
                            bytes[0] ^= 1;
                        }));
                        let mut old_version = 0;
                        let before = device.command_log().len();
                        // Fault injection at catalog reply boundary after exact
                        // physical verification and successful migration commit.
                        assert!(
                            c.fixture_checkpoint_typed_directory_with_version(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                true,
                                &mut old_version
                            )
                            .await
                            .is_err()
                        );
                        assert!(
                            !device.command_log()[before..]
                                .contains(&crate::scsi::cdb::opcode::WRITE_6)
                        );
                        assert!(
                            old_version > 0,
                            "expected exact committed migration before lost reply"
                        );
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap()
                                .generation,
                            head.generation + 1
                        );
                        let mut pinned = c.db.create_trx().unwrap();
                        pinned.set_read_version(old_version);
                        assert!(
                            pinned
                                .get(&head_key(namespace, leader.file_id), false)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        assert!(
                            matches!(lookup::resolve_read_path_at(&pinned, namespace, lookup::path_components(&paths[0]).unwrap(), false).await.unwrap(), Some(ResolvedPath::File { id, .. }) if id == leader.file_id)
                        );
                        let Some(ResolvedPath::Directory { id: parent, .. }) =
                            lookup::resolve_read_path_at(
                                &pinned,
                                namespace,
                                lookup::path_components(&root_path).unwrap(),
                                false,
                            )
                            .await
                            .unwrap()
                        else {
                            panic!("missing old original parent")
                        };
                        let old_children =
                            lookup::list_active_children_at(&pinned, namespace, parent, None, 100)
                                .await
                                .unwrap();
                        assert_eq!(old_children.items.len(), member_count);
                        assert!(intents.iter().all(|intent| {
                            old_children.items.iter().any(|child| {
                                child.id == intent.file_id && child.name == intent.name
                            })
                        }));
                        drop(pinned);
                        let restarted = ManagedCatalog::open(Some(&cluster)).unwrap();
                        let before = device.command_log();
                        let result = restarted
                            .fixture_checkpoint_typed_directory(
                                leader,
                                route,
                                epoch,
                                reservation,
                                &device,
                                false,
                            )
                            .await
                            .unwrap();
                        assert_eq!(device.command_log(), before);
                        assert_eq!(result.generation, head.generation + 1);
                        assert_eq!(
                            restarted
                                .observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            result
                        );
                        let tr = c.db.create_trx().unwrap();
                        assert_eq!(
                            tr.get(&marker, false).await.unwrap().unwrap().as_ref(),
                            original_marker
                        );
                        for intent in &intents {
                            assert!(
                                tr.get(&head_key(namespace, intent.file_id), false)
                                    .await
                                    .unwrap()
                                    .is_some()
                            );
                            assert!(
                                tr.get(
                                    &active_batch::file_claim_key_for(namespace, intent.file_id),
                                    false
                                )
                                .await
                                .unwrap()
                                .is_none()
                            );
                            for key in c.fixture_directory_original_claim_keys(intent) {
                                assert!(tr.get(&key, false).await.unwrap().is_none());
                            }
                        }
                        drop(tr);
                        let listed = restarted
                            .list_active_children_for_route(&serial, &root_path, None, 100, route)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(listed.items.len(), member_count);
                        child("settled");
                        for (intent, path) in
                            [(leader, &paths[0]), (sibling, &paths[member_count - 1])]
                        {
                            assert_eq!(
                                restarted
                                    .active_upload_result(&intent.request(), route)
                                    .await
                                    .unwrap(),
                                Some(PublishOutcome::AlreadyApplied(1))
                            );
                            assert!(
                                matches!(restarted.active_upload_receipt(&intent.request(), route, 1 << 20).await.unwrap(), UploadReceiptOutcome::Committed(receipt) if receipt.receipt.file_id == intent.file_id)
                            );
                            assert!(
                                matches!(restarted.resolve_active_metadata_for_route(&serial, path, route).await.unwrap(), Some(ResolvedPath::File { id, .. }) if id == intent.file_id)
                            );
                            let selected = restarted
                                .resolve_active_read_source_for_drive(&serial, path, route, &owner)
                                .await
                                .unwrap()
                                .unwrap();
                            selected
                                .prepare_inline_body_plan(&restarted, 64 << 10)
                                .await
                                .unwrap();
                        }
                        if case == BodyCase::PagedDirectoryColdRecall {
                            use crate::managed_catalog::UploadReceiptOutcome;
                            let UploadReceiptOutcome::Committed(before) = restarted
                                .active_upload_receipt(&leader.request(), route, 1 << 20)
                                .await
                                .unwrap()
                            else {
                                panic!("missing original receipt");
                            };
                            let mounted = LtfsVolume::mount(&device).unwrap();
                            assert_eq!(
                                mounted
                                    .recovery()
                                    .dp
                                    .last_index
                                    .as_ref()
                                    .unwrap()
                                    .index
                                    .generation,
                                result.generation
                            );
                            assert_eq!(
                                mounted
                                    .recovery()
                                    .ip
                                    .last_index
                                    .as_ref()
                                    .unwrap()
                                    .index
                                    .generation,
                                result.generation
                            );
                            let selected = restarted
                                .resolve_active_read_source_for_drive(
                                    &serial, &paths[0], route, &owner,
                                )
                                .await
                                .unwrap()
                                .unwrap();
                            let layout = selected
                                .body_layout(&restarted, 64 << 10)
                                .await
                                .unwrap()
                                .unwrap();
                            let first_block = layout.extents()[0].start_block;
                            drop(mounted);
                            // Establish an empty-drive starting fixture only after the
                            // exact settled DP/IP index and original claims were proved.
                            let robot_device = library.changer();
                            let mut robot =
                                crate::changer::commands::MediumChanger::new(&robot_device);
                            let map = robot.load_address_map().unwrap().clone();
                            crate::tape::commands::TapeDrive::new(&device)
                                .unload()
                                .unwrap();
                            robot.move_medium(map.dt_start, map.storage_start).unwrap();
                            assert!(library.loaded_barcode(0).is_none());
                            let tr = c.db.create_trx().unwrap();
                            reservation::require_no_deferred_at(&tr, namespace, volume_id)
                                .await
                                .unwrap();
                            volume_write_binding::retire_evicted_writer(&tr, namespace, volume_id);
                            store(
                                &tr,
                                &owner_key(namespace, &serial, &drive),
                                Record {
                                    claim: owner.claim,
                                    phase: Phase::Idle,
                                    densities: crate::tape::recall_density(0x5e),
                                    write_densities: crate::tape::recall_density(0x5e),
                                    write_after_unix_ms: None,
                                    recall_mount: None,
                                    identity_wait: false,
                                },
                            )
                            .unwrap();
                            tr.commit().await.unwrap();
                            let changer = DeviceClaim {
                                node: 2,
                                round: 102,
                            };
                            restarted
                                .fence_test_changer(&serial, route, changer)
                                .await
                                .unwrap();
                            library.set_quirks(crate::scsi::onboarding_test_fixture::SimQuirks {
                                changer_leaves_drive_unthreaded: true,
                                ..Default::default()
                            });
                            library.enable_changer_pr();
                            assert!(matches!(
                                fence(&robot_device, changer.reservation()).unwrap(),
                                crate::scsi::reservation::FenceOutcome::Fenced { .. }
                            ));
                            let restarted = std::sync::Arc::new(restarted);
                            Box::pin(crate::daemon::drive::fixture_http_typed_cold_recall(
                                crate::daemon::executor::DeviceCatalog {
                                    catalog: restarted.clone(),
                                    serial: serial.clone(),
                                    route,
                                    storage: Default::default(),
                                },
                                owner.clone(),
                                changer,
                                pool.id,
                                crate::daemon::file_service::FileService::new(root.join("spool"))
                                    .unwrap(),
                                library,
                                &leader.ltfs_path().unwrap(),
                                &sources[0],
                                first_block,
                            ))
                            .await;
                            let UploadReceiptOutcome::Committed(after) = restarted
                                .active_upload_receipt(&leader.request(), route, 1 << 20)
                                .await
                                .unwrap()
                            else {
                                panic!("missing original receipt after recall");
                            };
                            assert_eq!(after.receipt, before.receipt);
                            assert_eq!(
                                restarted
                                    .observed_active_volume_index(&serial, volume_id)
                                    .await
                                    .unwrap(),
                                result
                            );
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        // The retained marker is a permanent part of the
                        // historical checkpoint, not optional metadata.
                        let tr = c.db.create_trx().unwrap();
                        tr.clear(&marker);
                        tr.commit().await.unwrap();
                        child("corrupt_history");
                        assert!(
                            restarted
                                .active_upload_result(&leader.request(), route)
                                .await
                                .is_err()
                        );
                        assert!(
                            restarted
                                .resolve_active_read_source_for_drive(
                                    &serial, &paths[0], route, &owner
                                )
                                .await
                                .is_err()
                        );
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&marker, &original_marker);
                        tr.commit().await.unwrap();
                        assert_eq!(
                            restarted
                                .active_upload_result(&leader.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                        // The durable plan explicitly carries the v9-only
                        // version. Even deletion of all auxiliary records and
                        // original leader proof cannot masquerade as v3 history.
                        let [plan_key, proof_key, issue_key, settled_key] =
                            c.fixture_typed_checkpoint_history_keys(leader);
                        let tr = c.db.create_trx().unwrap();
                        assert_eq!(tr.get(&plan_key, false).await.unwrap().unwrap()[32], 8);
                        let mut historical = Vec::new();
                        for key in [proof_key, issue_key, settled_key] {
                            historical.push((
                                key.clone(),
                                tr.get(&key, false).await.unwrap().unwrap().to_vec(),
                            ));
                            tr.clear(&key);
                        }
                        tr.commit().await.unwrap();
                        assert!(
                            restarted
                                .observed_active_volume_index(&serial, volume_id)
                                .await
                                .is_err()
                        );
                        let tr = c.db.create_trx().unwrap();
                        for (key, raw) in historical {
                            tr.set(&key, &raw);
                        }
                        tr.commit().await.unwrap();
                        assert_eq!(
                            restarted
                                .observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            result
                        );
                        // Historical reads must reject residue from any
                        // original retired peer, including old protocol rows.
                        let member = sibling;
                        let stub = crate::managed_catalog::reservation::receipt_stub(member);
                        let original_claim = [
                            member.request_epoch.to_be_bytes().as_slice(),
                            member.operation_id.as_bytes(),
                        ]
                        .concat();
                        let foreign_claim = [
                            member.request_epoch.to_be_bytes().as_slice(),
                            Uuid::new_v4().as_bytes(),
                        ]
                        .concat();
                        let [_, path, file, _, admission] =
                            c.fixture_directory_original_claim_keys(member);
                        let upgraded = crate::managed_catalog::reservation::upgraded_key_for(&stub);
                        let legacy = crate::managed_catalog::requests::intent_key(&stub);
                        let batch = active_batch::claim_key(&stub);
                        let Some(ResolvedPath::File {
                            head: original_head,
                            copy: original_copy,
                            ..
                        }) = restarted
                            .resolve_active_metadata_for_route(&serial, &paths[0], route)
                            .await
                            .unwrap()
                        else {
                            panic!("settled leader must have a canonical copy");
                        };
                        restarted
                            .require_cold_read_layout(namespace, leader.file_id, &original_head)
                            .await
                            .expect("settled canonical member qualifies for cold recall");
                        // Populate a read page with the exact original proof.
                        // A later page must repeat full group authentication,
                        // even when it requests only the unaffected leader.
                        let mut tr = c.db.create_trx().unwrap();
                        crate::managed_catalog::reservation::with_typed_history_read_scope(
                            &mut tr,
                            |tr| async {
                                for _ in 0..2 {
                                    crate::managed_catalog::lookup::deferred_serving_source_at(
                                        tr,
                                        namespace,
                                        leader.file_id,
                                        original_head.copy_id,
                                        &original_copy,
                                    )
                                    .await
                                    .unwrap();
                                }
                            },
                        )
                        .await;
                        drop(tr);
                        for (key, value) in [
                            (path.clone(), b"malformed claim".to_vec()),
                            (path, foreign_claim),
                            (file, original_claim),
                            (admission, b"old admission".to_vec()),
                            (upgraded, b"old upgrade".to_vec()),
                            (legacy, b"old intent".to_vec()),
                            (batch, b"old batch".to_vec()),
                        ] {
                            let tr = c.db.create_trx().unwrap();
                            assert!(tr.get(&key, false).await.unwrap().is_none());
                            tr.set(&key, &value);
                            tr.commit().await.unwrap();
                            let mut read = c.db.create_trx().unwrap();
                            assert!(
                                crate::managed_catalog::reservation::with_typed_history_read_scope(
                                    &mut read,
                                    |tr| crate::managed_catalog::lookup::deferred_serving_source_at(
                                        tr,
                                        namespace,
                                        leader.file_id,
                                        original_head.copy_id,
                                        &original_copy
                                    )
                                )
                                .await
                                .is_err()
                            );
                            drop(read);
                            assert!(
                                restarted
                                    .active_upload_result(&leader.request(), route)
                                    .await
                                    .is_err()
                            );
                            assert!(
                                restarted
                                    .resolve_active_read_source_for_drive(
                                        &serial, &paths[0], route, &owner
                                    )
                                    .await
                                    .is_err()
                            );
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(&key);
                            tr.commit().await.unwrap();
                        }
                        // A legitimate later reservation may use an old target
                        // while its original immutable result stays readable.
                        let mounted = LtfsVolume::mount(&device).unwrap();
                        let eod = mounted.append_position();
                        drop(mounted);
                        c.record_drive_write_space(
                            &serial,
                            route,
                            epoch,
                            result,
                            8 << 30,
                            Confirmed(eod),
                        )
                        .await
                        .unwrap();
                        let later = c
                            .prepare_active_upload(
                                &serial,
                                route,
                                epoch,
                                barcode,
                                &ActiveUploadSpec {
                                    pool_id: pool.id,
                                    path: member.ltfs_path().unwrap().into_bytes(),
                                    operation_id: Uuid::new_v4(),
                                    expected_version: Some(1),
                                    size: member.expected_size,
                                    digest: member.expected_digest,
                                },
                            )
                            .await
                            .unwrap();
                        assert_eq!(
                            c.reserve_active_file(&later).await.unwrap(),
                            PublishOutcome::Registered
                        );
                        assert_eq!(
                            restarted
                                .active_upload_result(&leader.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                        assert!(
                            restarted
                                .resolve_active_read_source_for_drive(
                                    &serial,
                                    &paths[member_count - 1],
                                    route,
                                    &owner
                                )
                                .await
                                .unwrap()
                                .is_some()
                        );
                        assert_eq!(
                            restarted
                                .active_upload_result(&member.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                        assert!(matches!(
                            restarted
                                .active_upload_receipt(&member.request(), route, 1 << 20)
                                .await
                                .unwrap(),
                            UploadReceiptOutcome::Committed(_)
                        ));
                        let before = device.command_log();
                        assert_eq!(
                            restarted
                                .fixture_checkpoint_typed_directory(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    &device,
                                    false
                                )
                                .await
                                .unwrap(),
                            result
                        );
                        assert_eq!(device.command_log(), before);
                        assert_eq!(
                            c.active_file_attempt(&later.request(), route)
                                .await
                                .unwrap(),
                            Some(later.clone())
                        );
                        c.cancel_active_file_reservation(&later).await.unwrap();
                        // The canonical group now also exercises the actual
                        // ordinary writer and metadata lifecycle against the
                        // original immutable paged upload.
                        let tr = c.db.create_trx().unwrap();
                        store(
                            &tr,
                            &owner_key(namespace, &serial, &drive),
                            Record {
                                claim: owner.claim,
                                phase: Phase::Reading { volume: volume_id },
                                densities: crate::tape::recall_density(0x5e),
                                write_densities: crate::tape::recall_density(0x5e),
                                write_after_unix_ms: None,
                                recall_mount: None,
                                identity_wait: false,
                            },
                        )
                        .unwrap();
                        tr.commit().await.unwrap();
                        // Actual public GET of a migrated member must still
                        // use its original body and pass the original SHA.
                        Box::pin(crate::daemon::drive::fixture_http_paged_read(
                            crate::daemon::executor::DeviceCatalog {
                                catalog: std::sync::Arc::new(restarted),
                                serial: serial.clone(),
                                route,
                                storage: Default::default(),
                            },
                            owner,
                            epoch,
                            pool.id,
                            crate::daemon::file_service::FileService::new(root.join("spool"))
                                .unwrap(),
                            library,
                            0,
                            &leader.ltfs_path().unwrap(),
                            &sources[0],
                            None,
                            Some((
                                &leader.request(),
                                &intents[2].request(),
                                &sibling.request(),
                                sources.last().unwrap(),
                            )),
                        ))
                        .await;
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    let restarted = ManagedCatalog::open(Some(&cluster)).unwrap();
                    for (intent, path) in [(leader, &paths[0]), (sibling, &paths[member_count - 1])]
                    {
                        assert!(
                            matches!(restarted.resolve_active_metadata_for_route(&serial, path, route).await.unwrap(), Some(ResolvedPath::File { id, head, copy, .. }) if id == intent.file_id && head.version == 1 && head.size == intent.expected_size && copy.content_digest == intent.expected_digest)
                        );
                        assert_eq!(
                            restarted
                                .active_upload_result(&intent.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                        let UploadReceiptOutcome::Committed(receipt) = restarted
                            .active_upload_receipt(&intent.request(), route, 1 << 20)
                            .await
                            .unwrap()
                        else {
                            panic!("expected original receipt");
                        };
                        assert_eq!(receipt.receipt.file_id, intent.file_id);
                        assert_eq!(receipt.version, 1);
                    }
                    let listed = restarted
                        .list_active_children_for_route(&serial, &root_path, None, 100, route)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(listed.items.len(), member_count);
                    assert!(intents.iter().all(|intent| {
                        listed
                            .items
                            .iter()
                            .any(|child| child.id == intent.file_id && child.name == intent.name)
                    }));
                    assert!(
                        c.fixture_materialize_directory_overlay(
                            leader,
                            route,
                            epoch,
                            reservation,
                            1,
                            false
                        )
                        .await
                        .is_err()
                    );
                    let selected = restarted
                        .resolve_active_read_source_for_drive(&serial, &paths[0], route, &owner)
                        .await
                        .unwrap()
                        .unwrap();
                    let binding = selected.layout_binding().unwrap();
                    let original_chunk = binding.layout_chunk_key(0);
                    let old = c.db.create_trx().unwrap();
                    assert!(old.get(&original_chunk, false).await.unwrap().is_none());
                    let old_version = old.get_read_version().await.unwrap();
                    drop(old);
                    assert!(
                        matches!(c.fixture_materialize_typed_layouts(leader, route, epoch, reservation, 1, true).await, Err(CatalogError::Client(error)) if error.code() == 1021),
                        "first original layout member must commit before lost reply"
                    );
                    let mut pinned = c.db.create_trx().unwrap();
                    pinned.set_read_version(old_version);
                    assert!(pinned.get(&original_chunk, false).await.unwrap().is_none());
                    assert!(
                        matches!(lookup::resolve_read_path_at(&pinned, namespace, lookup::path_components(&paths[0]).unwrap(), false).await.unwrap(), Some(ResolvedPath::File { id, .. }) if id == leader.file_id)
                    );
                    drop(pinned);
                    assert!(
                        c.db.create_trx()
                            .unwrap()
                            .get(&original_chunk, false)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    c.fixture_materialize_typed_layouts(
                        leader,
                        route,
                        epoch,
                        reservation,
                        1,
                        false,
                    )
                    .await
                    .unwrap();
                    c.fixture_activate_directory_overlay(leader, route, epoch, reservation, false)
                        .await
                        .unwrap();
                    let layout_seal = c.fixture_directory_typed_layout_seal_key(leader, 0);
                    let next_seal = c.fixture_directory_typed_layout_seal_key(leader, 1);
                    assert!(
                        c.fixture_materialize_typed_layouts(
                            leader,
                            route,
                            epoch + 1,
                            reservation,
                            2,
                            false
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        c.db.create_trx()
                            .unwrap()
                            .get(&next_seal, false)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    let (cold_metadata, loaded) = restarted
                        .admit_loaded_object_read(&serial, &paths[0], route, None, &[], |_| true)
                        .await
                        .unwrap();
                    assert!(loaded.unwrap().is_none());
                    let ResolvedPath::File {
                        head: cold_head, ..
                    } = cold_metadata.unwrap()
                    else {
                        panic!("missing published cold read target");
                    };
                    // Only the canonical layout now exists. The original
                    // directory identity and terminal marker are still typed.
                    assert_eq!(
                        body_layouts::binding_at(
                            &c.db.create_trx().unwrap(),
                            namespace,
                            leader.file_id,
                            cold_head.copy_id
                        )
                        .await
                        .unwrap()
                        .as_ref(),
                        Some(binding)
                    );
                    restarted
                        .require_cold_read_layout(namespace, leader.file_id, &cold_head)
                        .await
                        .expect("published paged member must qualify for cold read routing");
                    for changed in [
                        FileHead {
                            version: cold_head.version + 1,
                            ..cold_head.clone()
                        },
                        FileHead {
                            size: cold_head.size + 1,
                            ..cold_head.clone()
                        },
                        FileHead {
                            copy_id: Uuid::new_v4(),
                            ..cold_head.clone()
                        },
                    ] {
                        assert!(
                            restarted
                                .require_cold_read_layout(namespace, leader.file_id, &changed)
                                .await
                                .is_err()
                        );
                    }
                    let plan = selected
                        .prepare_inline_body_plan(&restarted, 64 << 10)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(plan.length(), leader.expected_size);
                    assert!(
                        selected
                            .prepare_inline_body_plan(&restarted, 1)
                            .await
                            .is_err()
                    );
                    let layout = selected
                        .body_layout(&restarted, 64 << 10)
                        .await
                        .unwrap()
                        .unwrap();
                    let temporary = crate::local_read_storage::download_file(
                        &root,
                        binding.encoded_bytes(),
                        crate::daemon::media_read::ReadStorageBudget::default(),
                    )
                    .unwrap();
                    let file_plan = selected
                        .prepare_body_plan(&restarted, temporary, 64 << 10)
                        .await
                        .unwrap();
                    assert_eq!(
                        file_plan
                            .extents()
                            .collect::<crate::error::Result<Vec<_>>>()
                            .unwrap(),
                        layout.extents()
                    );
                    let extent = plan.extents().next().unwrap().unwrap();
                    assert_eq!(extent.partition, volume.label().data_partition);
                    let checksums = restarted
                        .read_range_checksums(binding, 0, leader.expected_size)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(checksums.first_offset, 0);
                    assert_eq!(
                        checksums.digests,
                        sources[0]
                            .chunks(crate::managed_catalog::RANGE_CHUNK_BYTES as usize)
                            .map(|data| <[u8; 32]>::from(Sha256::digest(data)))
                            .collect::<Vec<_>>()
                    );

                    // An intact discovered member cannot authorize visibility
                    // if any sibling locator or original page/marker is missing or changed.
                    let sibling_path =
                        active_batch::path_claim_key_for(namespace, sibling.parent, &sibling.name);
                    let sibling_op = op_key(namespace, sibling.request_epoch, sibling.operation_id);
                    let page = c.fixture_directory_overlay_page_key(leader, member_count - 1);
                    let marker = c.fixture_directory_overlay_marker_key(leader);
                    let digest_page = body_layouts::fixture_range_key(binding, 0).unwrap();
                    for (key, missing) in [
                        (sibling_file, true),
                        (sibling_path, false),
                        (sibling_op, true),
                        (page, false),
                        (marker, true),
                        (digest_page, false),
                        (layout_seal.clone(), true),
                        (original_chunk.clone(), false),
                    ] {
                        let tr = c.db.create_trx().unwrap();
                        let raw = tr.get(&key, false).await.unwrap().unwrap().to_vec();
                        if missing {
                            tr.clear(&key);
                        } else {
                            let mut changed = raw.clone();
                            *changed.last_mut().unwrap() ^= 1;
                            tr.set(&key, &changed);
                        }
                        tr.commit().await.unwrap();
                        if key == layout_seal || key == original_chunk {
                            assert!(
                                c.fixture_materialize_typed_layouts(
                                    leader,
                                    route,
                                    epoch,
                                    reservation,
                                    2,
                                    false
                                )
                                .await
                                .is_err()
                            );
                            assert!(
                                c.db.create_trx()
                                    .unwrap()
                                    .get(&next_seal, false)
                                    .await
                                    .unwrap()
                                    .is_none()
                            );
                        }
                        assert!(
                            restarted
                                .resolve_active_metadata_for_route(&serial, &paths[0], route)
                                .await
                                .is_err()
                        );
                        assert!(
                            restarted
                                .require_cold_read_layout(namespace, leader.file_id, &cold_head)
                                .await
                                .is_err()
                        );
                        assert!(
                            selected
                                .prepare_inline_body_plan(&restarted, 64 << 10)
                                .await
                                .is_err()
                        );
                        assert!(
                            restarted
                                .read_range_checksums(binding, 0, leader.expected_size)
                                .await
                                .is_err()
                        );
                        assert!(
                            restarted
                                .require_current_read_copy(&serial, route, &owner, binding)
                                .await
                                .is_err()
                        );
                        assert!(
                            restarted
                                .active_upload_result(&leader.request(), route)
                                .await
                                .is_err()
                        );
                        assert!(
                            restarted
                                .list_active_children_for_route(
                                    &serial, &root_path, None, 100, route
                                )
                                .await
                                .is_err()
                        );
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&key, &raw);
                        tr.commit().await.unwrap();
                    }
                    assert_eq!(
                        restarted
                            .active_upload_result(&leader.request(), route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    c.fixture_materialize_typed_layouts(
                        leader,
                        route,
                        epoch,
                        reservation,
                        2,
                        false,
                    )
                    .await
                    .unwrap();
                    assert!(
                        c.db.create_trx()
                            .unwrap()
                            .get(&next_seal, false)
                            .await
                            .unwrap()
                            .is_some()
                    );
                    assert_eq!(
                        c.list_active_children_for_route(&serial, &root_path, None, 100, route)
                            .await
                            .unwrap()
                            .unwrap()
                            .items
                            .len(),
                        member_count
                    );
                    let mut changed_request = leader.request();
                    changed_request.expected_size += 1;
                    assert_eq!(
                        restarted
                            .active_upload_result(&changed_request, route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::OperationConflict)
                    );
                    let tr = c.db.create_trx().unwrap();
                    assert!(
                        tr.get(&child_key(namespace, leader.parent, &leader.name), false)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        tr.get(&node_key(namespace, leader.file_id), false)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        tr.get(&head_key(namespace, leader.file_id), false)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert_eq!(device.command_log(), commands);
                    let label = volume.label().clone();
                    drop(volume);
                    assert_eq!(
                        crate::scsi::transport::ScsiTransport::execution_guard(&device),
                        Some((
                            owner.claim.round,
                            &paged_get_permission as *const _ as usize
                        ))
                    );
                    assert!(paged_get_permission.allows(
                        owner.claim.round,
                        crate::daemon::permission::Phase::Execution
                    ));
                    let checked_at = std::time::Instant::now();
                    restarted
                        .require_current_read_copy(&serial, route, &owner, binding)
                        .await
                        .unwrap();
                    eprintln!(
                        "typed GET exact current copy authorization elapsed_ms={}",
                        checked_at.elapsed().as_millis()
                    );
                    let mounted = crate::daemon::media_read::MountedReadLabel::witnessed(
                        label.clone(),
                        &device,
                    )
                    .unwrap();
                    let reader = crate::daemon::media_read::ActiveMediaReader {
                        catalog: &restarted,
                        device: &device,
                        serial: &serial,
                        route,
                        key: reservation,
                        permission: &paged_get_permission,
                        storage: crate::daemon::media_read::ReadStorageBudget::default(),
                        reclaim: None,
                    };
                    let mut session = None;
                    device.start_timing(std::time::Instant::now());
                    let mut file = reader
                        .read_loaded_with_session(
                            &owner,
                            &paths[0],
                            pool.id,
                            &root,
                            (&mut session, Some(mounted)),
                            Some((leader.file_id, 1)),
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    let trace = device.finish_timing();
                    let mut actual = Vec::new();
                    std::io::Read::read_to_end(&mut file, &mut actual).unwrap();
                    assert_eq!(actual, sources[0]);
                    assert_eq!(
                        ContentDigest::Sha256(Sha256::digest(&actual).into()),
                        leader.expected_digest
                    );
                    use crate::scsi::cdb::opcode;
                    let read_bytes = trace
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::READ_6)
                        .map(|entry| entry.transferred_bytes.unwrap())
                        .sum::<usize>();
                    assert_eq!(read_bytes, actual.len());
                    assert!(trace.iter().all(|entry| !matches!(
                        entry.cdb[0],
                        opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::SPACE_6
                    )));
                    assert!(trace.iter().any(|entry| entry.cdb[0] == opcode::LOCATE_16));
                    for locate in trace
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                    {
                        assert_eq!(
                            u64::from_be_bytes(locate.cdb[4..12].try_into().unwrap()),
                            extent.start_block
                        );
                    }
                    // A changed simulator record must never produce success
                    // from the immutable selected whole-file SHA. The existing
                    // read-integrity path quarantines this exact typed binding.
                    library.with_cartridge_mut(barcode, |tape| {
                        let partition = usize::from(extent.partition == 'b');
                        let LogicalObject::Record(bytes) =
                            &mut tape.partitions[partition].objects[extent.start_block as usize]
                        else {
                            panic!("missing original body record");
                        };
                        bytes[0] ^= 1;
                    });
                    let mut session = None;
                    let mounted =
                        crate::daemon::media_read::MountedReadLabel::witnessed(label, &device)
                            .unwrap();
                    let error = reader
                        .read_loaded_with_session(
                            &owner,
                            &paths[0],
                            pool.id,
                            &root,
                            (&mut session, Some(mounted)),
                            Some((leader.file_id, 1)),
                        )
                        .await
                        .err()
                        .expect("damaged original body must fail");
                    assert!(
                        matches!(error, crate::error::TapeError::ReadIntegrity(_)),
                        "{error:?}"
                    );
                    assert!(
                        restarted
                            .require_copy_not_quarantined(binding)
                            .await
                            .is_err()
                    );
                    assert!(
                        restarted
                            .require_cold_read_layout(namespace, leader.file_id, &cold_head)
                            .await
                            .is_err()
                    );
                    // The quarantined original copy cannot authorize a new
                    // recall. A different intact original member remains
                    // readable through the actual HTTP routers and worker.
                    Box::pin(crate::daemon::drive::fixture_http_paged_read(
                        crate::daemon::executor::DeviceCatalog {
                            catalog: std::sync::Arc::new(restarted),
                            serial: serial.clone(),
                            route,
                            storage: Default::default(),
                        },
                        owner,
                        epoch,
                        pool.id,
                        crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
                        library,
                        0,
                        &sibling.ltfs_path().unwrap(),
                        sources.last().unwrap(),
                        None,
                        None,
                    ))
                    .await;
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                // A concurrent competing child invalidates the original
                // conditions and blocks the single visibility marker.
                let conflict = child_key(namespace, intents[1].parent, &intents[1].name);
                let tr = c.db.create_trx().unwrap();
                tr.set(&conflict, Uuid::new_v4().as_bytes());
                tr.commit().await.unwrap();
                assert!(
                    c.fixture_activate_directory_overlay(leader, route, epoch, reservation, false)
                        .await
                        .is_err()
                );
                let tr = c.db.create_trx().unwrap();
                tr.clear(&conflict);
                tr.commit().await.unwrap();
                assert_eq!(
                    c.fixture_directory_overlay_snapshot(
                        leader, &intents, &paths, &root_path, route, &owner, None
                    )
                    .await
                    .unwrap()
                    .1,
                    [0; 4]
                );
                if case == BodyCase::PagedDirectoryVisibility {
                    // No valid materializer runs until the original marker.
                    // An isolated orphan row is conflicting evidence, not
                    // something activation may legitimize.
                    let orphan = c.fixture_directory_shadow_key(leader, 0, &conflict);
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&orphan, b"orphan");
                    tr.commit().await.unwrap();
                    assert!(
                        c.fixture_directory_overlay_snapshot(
                            leader, &intents, &paths, &root_path, route, &owner, None
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        c.fixture_activate_directory_overlay(
                            leader,
                            route,
                            epoch,
                            reservation,
                            false
                        )
                        .await
                        .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    assert_eq!(
                        tr.get(&orphan, false).await.unwrap().as_deref(),
                        Some(b"orphan".as_slice())
                    );
                    tr.clear(&orphan);
                    tr.commit().await.unwrap();
                    assert_eq!(
                        c.fixture_directory_overlay_snapshot(
                            leader, &intents, &paths, &root_path, route, &owner, None
                        )
                        .await
                        .unwrap()
                        .1,
                        [0; 4]
                    );
                }
                assert_eq!(device.command_log(), commands);
                drop(volume);
                library.reset_drive(0);
                owner.claim.round += 1;
                let tr = c.db.create_trx().unwrap();
                store(
                    &tr,
                    &owner_key(namespace, &serial, &drive),
                    Record {
                        claim: owner.claim,
                        phase: Phase::Reading { volume: volume_id },
                        densities: 1,
                        write_densities: 1,
                        write_after_unix_ms: None,
                        recall_mount: None,
                        identity_wait: false,
                    },
                )
                .unwrap();
                tr.commit().await.unwrap();
                let takeover_key = owner.claim.reservation();
                device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                fence(&device, takeover_key).unwrap();
                let takeover = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = device.command_log();
                assert!(
                    c.fixture_activate_directory_overlay(leader, route, epoch, reservation, false)
                        .await
                        .is_err()
                );
                let (old_version, old) = c
                    .fixture_directory_overlay_snapshot(
                        leader, &intents, &paths, &root_path, route, &owner, None,
                    )
                    .await
                    .unwrap();
                assert_eq!(old, [0; 4]);
                let restarted =
                    ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap()))
                        .unwrap();
                // Model a committed marker whose reply was lost, with no
                // original writer's in-memory plan available to the new owner.
                assert!(
                    matches!(restarted.fixture_activate_directory_overlay(leader, route, takeover, takeover_key, true).await, Err(CatalogError::Client(error)) if error.code() == 1021)
                );
                restarted
                    .fixture_activate_directory_overlay(
                        leader,
                        route,
                        takeover,
                        takeover_key,
                        false,
                    )
                    .await
                    .unwrap();
                let (visible, old_snapshot) = tokio::join!(
                    restarted.fixture_directory_overlay_snapshot(
                        leader, &intents, &paths, &root_path, route, &owner, None,
                    ),
                    c.fixture_directory_overlay_snapshot(
                        leader,
                        &intents,
                        &paths,
                        &root_path,
                        route,
                        &owner,
                        Some(old_version),
                    ),
                );
                assert_eq!(visible.unwrap().1, [member_count; 4]);
                assert_eq!(old_snapshot.unwrap().1, [0; 4]);
                // A missing or changed claim of another member must
                // invalidate the whole original group, not just that member.
                for key in c.fixture_directory_original_claim_keys(&intents[2]) {
                    let tr = c.db.create_trx().unwrap();
                    let saved = tr.get(&key, false).await.unwrap().unwrap().to_vec();
                    drop(tr);
                    for value in [None, Some(b"changed original claim".as_slice())] {
                        let tr = c.db.create_trx().unwrap();
                        if let Some(value) = value {
                            tr.set(&key, value);
                        } else {
                            tr.clear(&key);
                        }
                        tr.commit().await.unwrap();
                        assert!(
                            c.fixture_directory_overlay_snapshot(
                                leader,
                                &intents[..1],
                                &paths[..1],
                                &root_path,
                                route,
                                &owner,
                                None,
                            )
                            .await
                            .is_err()
                        );
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&key, &saved);
                        tr.commit().await.unwrap();
                    }
                }
                // The shared proof remains group-wide even when the caller
                // asks for only an unaffected sibling's result.
                c.fixture_toggle_deferred_digest_page(&intents[2])
                    .await
                    .unwrap();
                assert!(
                    c.fixture_directory_overlay_snapshot(
                        leader,
                        &intents[..1],
                        &paths[..1],
                        &root_path,
                        route,
                        &owner,
                        None,
                    )
                    .await
                    .is_err()
                );
                c.fixture_toggle_deferred_digest_page(&intents[2])
                    .await
                    .unwrap();
                assert_eq!(
                    c.fixture_directory_overlay_snapshot(
                        leader,
                        &intents[..1],
                        &paths[..1],
                        &root_path,
                        route,
                        &owner,
                        None,
                    )
                    .await
                    .unwrap()
                    .1,
                    [1; 4]
                );
                let mut unrelated = intents[0].clone();
                unrelated.operation_id = Uuid::new_v4();
                assert!(
                    c.fixture_directory_overlay_snapshot(
                        leader,
                        &[unrelated],
                        &paths[..1],
                        &root_path,
                        route,
                        &owner,
                        None,
                    )
                    .await
                    .is_err()
                );
                let first = c.fixture_directory_overlay_page_key(leader, 2);
                let second = c.fixture_directory_overlay_page_key(leader, 3);
                let tr = c.db.create_trx().unwrap();
                let first_saved = tr.get(&first, false).await.unwrap().unwrap().to_vec();
                let second_saved = tr.get(&second, false).await.unwrap().unwrap().to_vec();
                drop(tr);
                let mut changed = first_saved.clone();
                *changed.last_mut().unwrap() ^= 1;
                for mutations in [
                    vec![(first.clone(), None)],
                    vec![(first.clone(), Some(changed))],
                    vec![
                        (first.clone(), Some(second_saved.clone())),
                        (second.clone(), Some(first_saved.clone())),
                    ],
                ] {
                    let tr = c.db.create_trx().unwrap();
                    for (key, value) in mutations {
                        if let Some(value) = value {
                            tr.set(&key, &value);
                        } else {
                            tr.clear(&key);
                        }
                    }
                    tr.commit().await.unwrap();
                    assert!(
                        c.fixture_directory_overlay_snapshot(
                            leader,
                            &intents[..1],
                            &paths[..1],
                            &root_path,
                            route,
                            &owner,
                            None,
                        )
                        .await
                        .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&first, &first_saved);
                    tr.set(&second, &second_saved);
                    tr.commit().await.unwrap();
                }
                assert_eq!(
                    c.fixture_directory_overlay_snapshot(
                        leader, &intents, &paths, &root_path, route, &owner, None
                    )
                    .await
                    .unwrap()
                    .1,
                    [member_count; 4]
                );
                if case == BodyCase::PagedDirectoryMaterialization {
                    let initial = c
                        .fixture_directory_materialization_state(leader)
                        .await
                        .unwrap();
                    assert_eq!((initial.0, initial.1, initial.2), (0, false, member_count));
                    assert!(
                        matches!(c.fixture_materialize_directory_overlay(leader, route, takeover, takeover_key, 1, true).await, Err(CatalogError::Client(error)) if error.code() == 1021)
                    );
                    let partial = c
                        .fixture_directory_materialization_state(leader)
                        .await
                        .unwrap();
                    assert_eq!((partial.0, partial.1, partial.2), (1, false, member_count));
                    assert_eq!(partial.3, initial.3);
                    assert_eq!(
                        c.fixture_directory_overlay_snapshot(
                            leader, &intents, &paths, &root_path, route, &owner, None
                        )
                        .await
                        .unwrap()
                        .1,
                        [member_count; 4]
                    );
                    assert!(
                        c.fixture_finish_directory_materialization(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            false
                        )
                        .await
                        .is_err()
                    );
                    for (intent, path) in intents.iter().zip(&paths) {
                        assert!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        assert!(
                            c.resolve_active_metadata_for_route(&serial, path, route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    let materializer =
                        ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap()))
                            .unwrap();
                    assert!(
                        materializer
                            .fixture_materialize_directory_overlay(
                                leader,
                                route,
                                epoch,
                                reservation,
                                2,
                                false
                            )
                            .await
                            .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&conflict, Uuid::new_v4().as_bytes());
                    tr.commit().await.unwrap();
                    assert!(
                        materializer
                            .fixture_materialize_directory_overlay(
                                leader,
                                route,
                                takeover,
                                takeover_key,
                                2,
                                false
                            )
                            .await
                            .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&conflict);
                    tr.commit().await.unwrap();
                    assert_eq!(
                        materializer
                            .fixture_directory_materialization_state(leader)
                            .await
                            .unwrap(),
                        partial
                    );
                    // Exact already materialized rows are required, not silently
                    // repaired from a surviving staged page.
                    let shadow = materializer
                        .fixture_directory_materialized_row_key(leader, 0)
                        .await
                        .unwrap();
                    let tr = c.db.create_trx().unwrap();
                    let shadow_saved = tr.get(&shadow, false).await.unwrap().unwrap().to_vec();
                    tr.set(&shadow, b"corrupt");
                    tr.commit().await.unwrap();
                    assert!(
                        materializer
                            .fixture_materialize_directory_overlay(
                                leader,
                                route,
                                takeover,
                                takeover_key,
                                2,
                                false
                            )
                            .await
                            .is_err()
                    );
                    // Until the completion marker, the intact stage remains
                    // authoritative even if a shadow member is damaged.
                    assert_eq!(
                        materializer
                            .fixture_directory_overlay_snapshot(
                                leader, &intents, &paths, &root_path, route, &owner, None
                            )
                            .await
                            .unwrap()
                            .1,
                        [member_count; 4]
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&shadow, &shadow_saved);
                    tr.commit().await.unwrap();
                    // The first member is valid during its replay transaction.
                    // Corrupt it before the next advancing transaction begins.
                    let catalog = &c;
                    let shadow_key = &shadow;
                    assert!(
                        materializer
                            .fixture_materialize_directory_overlay_after_member(
                                leader,
                                route,
                                takeover,
                                takeover_key,
                                2,
                                false,
                                |ordinal| async move {
                                    if ordinal == 0 {
                                        let tr = catalog.db.create_trx()?;
                                        tr.set(shadow_key, b"inter-transaction corruption");
                                        tr.commit().await.map_err(foundationdb::FdbError::from)?;
                                    }
                                    Ok(())
                                },
                            )
                            .await
                            .is_err()
                    );
                    assert_eq!(
                        materializer
                            .fixture_directory_materialization_state(leader)
                            .await
                            .unwrap(),
                        partial
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&shadow, &shadow_saved);
                    tr.commit().await.unwrap();
                    materializer
                        .fixture_materialize_directory_overlay(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            member_count,
                            false,
                        )
                        .await
                        .unwrap();
                    let ready = materializer
                        .fixture_directory_materialization_state(leader)
                        .await
                        .unwrap();
                    assert_eq!(
                        (ready.0, ready.1, ready.2),
                        (member_count, false, member_count)
                    );
                    assert_eq!(ready.3, initial.3);
                    let (_, visible) = materializer
                        .fixture_directory_overlay_snapshot(
                            leader, &intents, &paths, &root_path, route, &owner, None,
                        )
                        .await
                        .unwrap();
                    assert_eq!(visible, [member_count; 4]);
                    let mut pinned = None;
                    assert!(
                        matches!(materializer.fixture_finish_directory_materialization_pinned(leader, route, takeover, takeover_key, true, &mut pinned).await, Err(CatalogError::Client(error)) if error.code() == 1021)
                    );
                    let (before_switch, pinned_since) = pinned.unwrap();
                    let completed = c
                        .fixture_directory_materialization_state(leader)
                        .await
                        .unwrap();
                    assert_eq!(
                        (completed.0, completed.1, completed.2),
                        (member_count, true, 0)
                    );
                    assert_eq!(completed.3, initial.3);
                    let recovered =
                        ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap()))
                            .unwrap();
                    // The entire original group must remain visible at the
                    // precise pre-switch read version after completion.
                    let pinned_view = c
                        .fixture_directory_overlay_snapshot(
                            leader,
                            &intents,
                            &paths,
                            &root_path,
                            route,
                            &owner,
                            Some(before_switch),
                        )
                        .await
                        .unwrap();
                    assert_eq!(pinned_view.0, before_switch);
                    assert_eq!(pinned_view.1, [member_count; 4]);
                    let read_age = pinned_since.elapsed();
                    eprintln!("paged pinned old snapshot age_ms={}", read_age.as_millis());
                    assert!(read_age < std::time::Duration::from_secs(5));
                    let new_view = recovered
                        .fixture_directory_overlay_snapshot(
                            leader, &intents, &paths, &root_path, route, &owner, None,
                        )
                        .await
                        .unwrap();
                    assert_eq!(new_view.1, [member_count; 4]);
                    recovered
                        .fixture_finish_directory_materialization(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            false,
                        )
                        .await
                        .unwrap();
                    recovered
                        .fixture_activate_directory_overlay(
                            leader,
                            route,
                            takeover,
                            takeover_key,
                            false,
                        )
                        .await
                        .unwrap();
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&shadow);
                    tr.commit().await.unwrap();
                    assert!(
                        recovered
                            .fixture_directory_overlay_snapshot(
                                leader,
                                &intents[1..2],
                                &paths[1..2],
                                &root_path,
                                route,
                                &owner,
                                None
                            )
                            .await
                            .is_err()
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&shadow, &shadow_saved);
                    tr.commit().await.unwrap();
                    assert_eq!(
                        recovered
                            .fixture_directory_overlay_snapshot(
                                leader, &intents, &paths, &root_path, route, &owner, None
                            )
                            .await
                            .unwrap()
                            .1,
                        [member_count; 4]
                    );
                }
                // The local reader projection is not a live materialization.
                for (intent, path) in intents.iter().zip(&paths) {
                    assert!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        c.resolve_active_metadata_for_route(&serial, path, route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                assert_eq!(device.command_log(), before);
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            if matches!(
                case,
                BodyCase::PagedRegistrationTakeover
                    | BodyCase::PagedBarrierReply
                    | BodyCase::PagedUnknownBarrier
                    | BodyCase::PagedRegistrationNormal(..)
                    | BodyCase::PagedRegistrationLiveStageChange
            ) {
                if case == BodyCase::PagedRegistrationLiveStageChange {
                    let before = device.command_log().len();
                    let error = c
                        .fixture_register_paged_group_after_stage(&mut volume, &members, &|| {
                            crate::tape::commands::TapeDrive::new(&device).deferred_locate(1, None)
                        })
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(error, crate::error::TapeError::ReadIntegrity(_)),
                        "{error:?}"
                    );
                    let commands = device.command_log();
                    assert!(commands[before..].contains(&crate::scsi::cdb::opcode::LOCATE_16));
                    assert!(
                        !commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    );
                    assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
                    let [barrier, member_page] = c.fixture_paged_registration_keys(&intents[0]);
                    let tr = c.db.create_trx().unwrap();
                    assert!(tr.get(&barrier, false).await.unwrap().is_none());
                    assert!(tr.get(&member_page, false).await.unwrap().is_some());
                    drop(tr);
                    assert_eq!(
                        c.fixture_paged_registration_progress(&intents)
                            .await
                            .unwrap(),
                        0
                    );
                    for intent in &intents {
                        assert!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                let normal_registration = matches!(case, BodyCase::PagedRegistrationNormal(..));
                let unknown_barrier = case == BodyCase::PagedRegistrationNormal(true)
                    || case == BodyCase::PagedUnknownBarrier;
                let stop_after = usize::from(
                    case == BodyCase::PagedRegistrationTakeover
                        || case == BodyCase::PagedRegistrationNormal(false),
                );
                if unknown_barrier {
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    device.inject(Fault {
                        opcode: crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
                        action: FaultAction::HostError(0x03),
                        after: 0,
                        remaining: 1,
                    });
                }
                let commands_before = device.command_log().len();
                let error = c
                    .fixture_register_paged_group_lost_reply(&mut volume, &members, stop_after)
                    .await
                    .unwrap_err();
                if unknown_barrier {
                    assert!(
                        matches!(&error, crate::error::TapeError::CommitFailed { stage, .. } if stage == "body_barrier"),
                        "{error:?}"
                    );
                }
                assert_eq!(
                    c.fixture_paged_registration_progress(&intents)
                        .await
                        .unwrap(),
                    stop_after
                );
                let commands = device.command_log();
                assert_eq!(
                    commands[commands_before..]
                        .iter()
                        .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                        .count(),
                    1
                );
                // Neither a lost barrier-observation reply nor a lost first
                // registration reply grants visibility to a partial group.
                assert!(c.fixture_group_manifest_version(&intents[0]).await.is_err());
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                assert!(
                    c.fixture_register_paged_group_lost_reply(&mut volume, &members, stop_after)
                        .await
                        .is_err()
                );
                assert_eq!(device.command_log(), commands);
                let [barrier, member_page] = c.fixture_paged_registration_keys(&intents[0]);
                let tr = c.db.create_trx().unwrap();
                assert_eq!(
                    tr.get(&barrier, false).await.unwrap().is_some(),
                    !unknown_barrier
                );
                assert!(tr.get(&member_page, false).await.unwrap().is_some());
                drop(tr);
                for intent in &intents {
                    assert_eq!(
                        c.active_upload_progress(&intent.request(), route)
                            .await
                            .unwrap(),
                        ActiveUploadProgress::Pending
                    );
                    assert!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    let path =
                        pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes()).unwrap();
                    assert!(
                        c.resolve_active_metadata_for_route(&serial, &path, route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(matches!(
                        c.active_upload_receipt(&intent.request(), route, 1 << 20)
                            .await
                            .unwrap(),
                        crate::managed_catalog::UploadReceiptOutcome::Unconfirmed
                    ));
                }
                let root_path = pool_catalog_path(pool.id, b"/").unwrap();
                let visible = c
                    .list_active_children_for_route(&serial, &root_path, None, 100, route)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    visible
                        .items
                        .iter()
                        .all(|child| !intents.iter().any(|intent| child.name == intent.name))
                );
                drop(volume);
                if unknown_barrier {
                    // All original records survive the modeled power cut; this
                    // alone cannot establish the unacknowledged barrier.
                    library.with_cartridge_mut(barcode, |tape| {
                        let dp = &mut tape.partitions[1];
                        dp.flushed = dp.objects.len();
                    });
                }
                let original = library.cartridge(barcode).unwrap();
                library.reset_drive(0);
                owner.claim.round += 1;
                let tr = c.db.create_trx().unwrap();
                store(
                    &tr,
                    &owner_key(namespace, &serial, &drive),
                    Record {
                        claim: owner.claim,
                        phase: Phase::Reading { volume: volume_id },
                        densities: 1,
                        write_densities: 1,
                        write_after_unix_ms: None,
                        recall_mount: None,
                        identity_wait: false,
                    },
                )
                .unwrap();
                tr.commit().await.unwrap();
                let takeover_key = owner.claim.reservation();
                device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                fence(&device, takeover_key).unwrap();
                let takeover = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = device.command_log().len();
                assert!(
                    Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        epoch,
                        reservation,
                        &device,
                    ))
                    .await
                    .is_err()
                );
                assert_eq!(device.command_log().len(), before);
                if normal_registration {
                    // No staged page can be reconstructed or silently ignored.
                    let tr = c.db.create_trx().unwrap();
                    let saved_page = tr.get(&member_page, false).await.unwrap().unwrap().to_vec();
                    tr.clear(&member_page);
                    tr.commit().await.unwrap();
                    assert!(
                        c.recover_pending_paged_registration(
                            &intents[0],
                            route,
                            takeover,
                            takeover_key,
                            &device
                        )
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log().len(), before);
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&member_page, &saved_page);
                    tr.commit().await.unwrap();
                    // Contradictory later phase rows can never authorize
                    // re-establishing the original barrier.
                    let issue = c.fixture_typed_checkpoint_history_keys(&intents[0])[2].clone();
                    let overlay = c.fixture_directory_overlay_marker_key(&intents[0]);
                    let mut extra_ordinal = member_page.clone();
                    let suffix = extra_ordinal.len() - 4;
                    extra_ordinal[suffix..suffix + 2]
                        .copy_from_slice(&(u16::MAX - 1).to_be_bytes());
                    let mut extra_seal = member_page.clone();
                    extra_seal[suffix..suffix + 2].copy_from_slice(&u16::MAX.to_be_bytes());
                    extra_seal[suffix + 2..].copy_from_slice(&(u16::MAX - 1).to_be_bytes());
                    for key in [issue, overlay, extra_ordinal, extra_seal] {
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&key, b"orphan");
                        tr.commit().await.unwrap();
                        assert!(
                            c.recover_pending_paged_registration(
                                &intents[0],
                                route,
                                takeover,
                                takeover_key,
                                &device
                            )
                            .await
                            .is_err()
                        );
                        assert_eq!(device.command_log().len(), before);
                        let tr = c.db.create_trx().unwrap();
                        tr.clear(&key);
                        tr.commit().await.unwrap();
                    }
                    if !unknown_barrier {
                        // A partial member registration without the original
                        // barrier observation is corruption, not an unknown
                        // unissued attempt.
                        let tr = c.db.create_trx().unwrap();
                        let saved_barrier =
                            tr.get(&barrier, false).await.unwrap().unwrap().to_vec();
                        tr.clear(&barrier);
                        tr.commit().await.unwrap();
                        assert!(
                            c.recover_pending_paged_registration(
                                &intents[0],
                                route,
                                takeover,
                                takeover_key,
                                &device
                            )
                            .await
                            .is_err()
                        );
                        assert_eq!(device.command_log().len(), before);
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&barrier, &saved_barrier);
                        tr.commit().await.unwrap();
                    } else {
                        // Complete staging without matching physical bytes is
                        // also insufficient to authorize a persistence barrier.
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) =
                                &mut tape.partitions[1].objects[initial_body_start as usize]
                            else {
                                panic!("original body missing")
                            };
                            bytes[0] ^= 1;
                        });
                        assert!(matches!(
                            c.recover_pending_paged_registration(
                                &intents[0],
                                route,
                                takeover,
                                takeover_key,
                                &device
                            )
                            .await,
                            Err(crate::error::TapeError::ReadIntegrity(
                                "延迟正文恢复读回与原 SHA-256 不符"
                            ))
                        ));
                        let commands = device.command_log();
                        assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
                        assert!(
                            !commands[before..]
                                .contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                        );
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) =
                                &mut tape.partitions[1].objects[initial_body_start as usize]
                            else {
                                panic!("original body missing")
                            };
                            bytes[0] ^= 1;
                        });
                    }
                    // Restore the original staged registration only, leaving
                    // logical publication to the typed directory protocol.
                    assert!(
                        c.recover_pending_paged_registration(
                            &intents[0],
                            route,
                            takeover,
                            takeover_key,
                            &device
                        )
                        .await
                        .unwrap()
                    );
                    assert_eq!(
                        c.fixture_group_manifest_version(&intents[0]).await.unwrap(),
                        5
                    );
                    let after = device.command_log();
                    assert_eq!(
                        after[before..]
                            .iter()
                            .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                            .count(),
                        usize::from(unknown_barrier)
                    );
                    if !unknown_barrier {
                        assert_eq!(after.len(), before);
                    }
                    assert!(!after[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
                    assert_eq!(
                        library.cartridge(barcode).unwrap().partitions[1].objects,
                        original.partitions[1].objects
                    );
                    for intent in &intents {
                        assert!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    let before = device.command_log();
                    assert!(
                        !c.recover_pending_paged_registration(
                            &intents[0],
                            route,
                            takeover,
                            takeover_key,
                            &device
                        )
                        .await
                        .unwrap()
                    );
                    assert_eq!(device.command_log(), before);
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                if unknown_barrier {
                    assert!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0],
                            route,
                            takeover,
                            takeover_key,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log().len(), before);
                    assert_eq!(
                        c.fixture_paged_registration_progress(&intents)
                            .await
                            .unwrap(),
                        0
                    );
                    assert!(c.fixture_group_manifest_version(&intents[0]).await.is_err());
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    assert_eq!(
                        library.cartridge(barcode).unwrap().partitions[1].objects,
                        original.partitions[1].objects
                    );
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            ActiveUploadProgress::Pending
                        );
                    }
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                for key in [&barrier, &member_page] {
                    let tr = c.db.create_trx().unwrap();
                    let saved = tr.get(key, false).await.unwrap().unwrap().to_vec();
                    tr.clear(key);
                    tr.commit().await.unwrap();
                    assert!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0],
                            route,
                            takeover,
                            takeover_key,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log().len(), before);
                    assert!(c.fixture_group_manifest_version(&intents[0]).await.is_err());
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(key, &saved);
                    tr.commit().await.unwrap();
                }
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                assert_eq!(
                    c.fixture_paged_registration_progress(&intents)
                        .await
                        .unwrap(),
                    2
                );
                let settled = Box::pin(c.checkpoint_published_deferred_body(
                    &intents[0],
                    route,
                    takeover,
                    takeover_key,
                    &device,
                ))
                .await
                .unwrap();
                assert_eq!(settled.generation, base.generation + 1);
                assert_eq!(
                    c.fixture_group_manifest_version(&intents[0]).await.unwrap(),
                    5
                );
                let original_manifest = c
                    .fixture_downgrade_paged_registration_manifest(&intents[0])
                    .await
                    .unwrap();
                // Recomputed legacy pages and hashes do not grant permission
                // to discard the original format's barrier observation.
                assert!(
                    c.active_upload_result(&intents[0].request(), route)
                        .await
                        .is_err()
                );
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                let tr = c.db.create_trx().unwrap();
                for (key, value) in original_manifest {
                    tr.set(&key, &value);
                }
                tr.commit().await.unwrap();
                let tr = c.db.create_trx().unwrap();
                let saved = tr.get(&barrier, false).await.unwrap().unwrap().to_vec();
                tr.clear(&barrier);
                tr.commit().await.unwrap();
                assert!(
                    c.active_upload_result(&intents[0].request(), route)
                        .await
                        .is_err()
                );
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                let tr = c.db.create_trx().unwrap();
                tr.set(&barrier, &saved);
                tr.commit().await.unwrap();
                let actual = library.cartridge(barcode).unwrap();
                let original_dp = &original.partitions[1].objects;
                assert_eq!(
                    &actual.partitions[1].objects[..original_dp.len()],
                    original_dp
                );
                let mounted = LtfsVolume::mount(&device).unwrap();
                for (intent, source) in intents.iter().zip(&sources) {
                    assert_eq!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    let mut read = Vec::new();
                    mounted
                        .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut read)
                        .unwrap();
                    assert_eq!(&read, source);
                }
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            let manifest_format = match case {
                BodyCase::PagedManifest => DeferredManifestFormat::RequiredPages,
                BodyCase::ExpandedPagedManifest | BodyCase::StagedPagedTakeover => {
                    DeferredManifestFormat::AuthoritativePages
                }
                BodyCase::LegacyCompanion => DeferredManifestFormat::Companion,
                BodyCase::Frontier
                | BodyCase::FrontierUnpublished
                | BodyCase::MixedFrontier
                | BodyCase::MixedWrite(_)
                | BodyCase::CommonHot
                | BodyCase::CommonDpFull
                | BodyCase::CommonCold
                | BodyCase::CommonLostReply
                | BodyCase::CommonInterrupted => DeferredManifestFormat::Frontier,
                _ => DeferredManifestFormat::Legacy,
            };
            if paged {
                // The first committed stage response is deliberately discarded.
                // Restarting the stage must preserve its bytes and finish the
                // remaining pages while every file is still invisible.
                let staged = c
                    .fixture_stage_deferred_manifest(&members, 2)
                    .await
                    .unwrap();
                assert_eq!(staged.len(), 2);
                assert_eq!(
                    c.fixture_stage_deferred_manifest(&members, 2)
                        .await
                        .unwrap(),
                    staged
                );
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                assert!(c.reserve_active_deferred_group(&admissions).await.is_err());
                for intent in &intents {
                    assert!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert_eq!(
                        c.active_upload_progress(&intent.request(), route)
                            .await
                            .unwrap(),
                        ActiveUploadProgress::Pending
                    );
                    assert!(matches!(
                        c.active_upload_receipt(&intent.request(), route, 1 << 20)
                            .await
                            .unwrap(),
                        crate::managed_catalog::UploadReceiptOutcome::Unconfirmed
                    ));
                    let path =
                        pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes()).unwrap();
                    assert!(
                        c.resolve_active_metadata_for_route(&serial, &path, route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert!(
                        c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                let root_path = pool_catalog_path(pool.id, b"/").unwrap();
                let visible = c
                    .list_active_children_for_route(&serial, &root_path, None, 100, route)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    visible
                        .items
                        .iter()
                        .all(|child| !intents.iter().any(|intent| child.name == intent.name))
                );
                assert!(
                    !device.command_log()[before..]
                        .contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                );
                let (key, value) = &staged[1];
                let mut wrong = value.clone();
                wrong[0] ^= 1;
                let tr = c.db.create_trx().unwrap();
                tr.set(key, &wrong);
                tr.commit().await.unwrap();
                assert!(
                    c.fixture_stage_deferred_manifest(&members, 3)
                        .await
                        .is_err()
                );
                let tr = c.db.create_trx().unwrap();
                assert_eq!(
                    tr.get(key, false).await.unwrap().unwrap().as_ref(),
                    wrong.as_slice()
                );
                tr.set(key, value);
                tr.commit().await.unwrap();
                if case == BodyCase::StagedPagedTakeover {
                    // Simulate process exit with original body records still
                    // present, but never certify a successful body barrier.
                    drop(volume);
                    library.with_cartridge_mut(barcode, |tape| {
                        let dp = &mut tape.partitions[1];
                        dp.flushed = dp.objects.len();
                    });
                    library.reset_drive(0);
                    let original = library.cartridge(barcode).unwrap();
                    owner.claim.round += 1;
                    let tr = c.db.create_trx().unwrap();
                    store(
                        &tr,
                        &owner_key(namespace, &serial, &drive),
                        Record {
                            claim: owner.claim,
                            phase: Phase::Reading { volume: volume_id },
                            densities: 1,
                            write_densities: 1,
                            write_after_unix_ms: None,
                            recall_mount: None,
                            identity_wait: false,
                        },
                    )
                    .unwrap();
                    tr.commit().await.unwrap();
                    let takeover_key = owner.claim.reservation();
                    device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                    fence(&device, takeover_key).unwrap();
                    let takeover = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                    assert_eq!(
                        c.pending_deferred_body(&serial, route, takeover, volume_id, takeover_key)
                            .await
                            .unwrap(),
                        Some(intents[0].clone())
                    );
                    let before = device.command_log().len();
                    assert!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0],
                            route,
                            epoch,
                            reservation,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log().len(), before);
                    for (damaged_key, damaged) in
                        [(key, Some(wrong.as_slice())), (&staged[0].0, None)]
                    {
                        let tr = c.db.create_trx().unwrap();
                        if let Some(damaged) = damaged {
                            tr.set(damaged_key, damaged);
                        } else {
                            tr.clear(damaged_key);
                        }
                        tr.commit().await.unwrap();
                        assert!(
                            Box::pin(c.checkpoint_published_deferred_body(
                                &intents[0],
                                route,
                                takeover,
                                takeover_key,
                                &device,
                            ))
                            .await
                            .is_err()
                        );
                        assert_eq!(device.command_log().len(), before);
                        let tr = c.db.create_trx().unwrap();
                        for (key, value) in &staged {
                            tr.set(key, value);
                        }
                        tr.commit().await.unwrap();
                    }
                    let error = Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        takeover,
                        takeover_key,
                        &device,
                    ))
                    .await
                    .unwrap_err();
                    assert!(
                        matches!(error, crate::error::TapeError::RecoveryRestricted { .. }),
                        "{error:?}"
                    );
                    let commands = device.command_log();
                    assert!(commands[before..].contains(&crate::scsi::cdb::opcode::READ_6));
                    assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
                    assert!(
                        !commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    );
                    assert_eq!(
                        library.cartridge(barcode).unwrap().partitions[1].objects,
                        original.partitions[1].objects
                    );
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_progress(&intent.request(), route)
                                .await
                                .unwrap(),
                            ActiveUploadProgress::Pending
                        );
                        assert!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        assert!(matches!(
                            c.active_upload_receipt(&intent.request(), route, 1 << 20)
                                .await
                                .unwrap(),
                            crate::managed_catalog::UploadReceiptOutcome::Unconfirmed
                        ));
                        let path =
                            pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes())
                                .unwrap();
                        assert!(
                            c.resolve_active_metadata_for_route(&serial, &path, route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        assert!(
                            c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    let root_path = pool_catalog_path(pool.id, b"/").unwrap();
                    let visible = c
                        .list_active_children_for_route(&serial, &root_path, None, 100, route)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(
                        visible
                            .items
                            .iter()
                            .all(|child| !intents.iter().any(|intent| child.name == intent.name))
                    );
                    assert!(c.reserve_active_deferred_group(&admissions).await.is_err());
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
            }
            c.register_deferred_group_with_manifest(&mut volume, &members, manifest_format)
                .await
                .unwrap();
            assert_eq!(
                c.fixture_group_manifest_version(&intents[0]).await.unwrap(),
                if matches!(case, BodyCase::Frontier | BodyCase::FrontierUnpublished) || common {
                    4
                } else if case == BodyCase::ExpandedPagedManifest {
                    3
                } else if case == BodyCase::PagedManifest {
                    2
                } else {
                    1
                },
            );
            if manifest_format == DeferredManifestFormat::Legacy {
                assert!(
                    c.fixture_paged_group_rows(&intents[0])
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
            assert!(
                c.db.create_trx()
                    .unwrap()
                    .get(&temporary_page, false)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(c.reserve_active_deferred_group(&admissions).await.is_err());
            assert!(
                c.extend_active_deferred_group(
                    &admissions[..admissions.len() - 1],
                    admissions.last().unwrap()
                )
                .await
                .is_err()
            );
            if !hot {
                let mut late = intents[0].clone();
                late.operation_id = Uuid::new_v4();
                late.file_id = Uuid::new_v4();
                late.name = b"forbidden-after-proof".to_vec();
                let admission = new_group(route, batch, &start, &late).unwrap();
                assert!(
                    c.extend_active_deferred_group(&admissions, &admission)
                        .await
                        .is_err()
                );
            }
            assert_eq!(
                device.command_log()[before..]
                    .iter()
                    .filter(|&&opcode| opcode == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                    .count(),
                1
            );
            assert_eq!(
                c.observed_active_volume_index(&serial, volume_id)
                    .await
                    .unwrap(),
                base.into()
            );
            if case == BodyCase::FrontierUnpublished {
                // The ordinary v3 group and its frontier manifest are durable,
                // but the actor lost its lane before publishing any receipt.
                for intent in &intents {
                    assert_eq!(
                        c.active_upload_progress(&intent.request(), route)
                            .await
                            .unwrap(),
                        ActiveUploadProgress::Pending
                    );
                    assert!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                let original = library.cartridge(barcode).unwrap();
                drop(volume);
                library.reset_drive(0);
                owner.claim.round += 1;
                let tr = c.db.create_trx().unwrap();
                store(
                    &tr,
                    &owner_key(namespace, &serial, &drive),
                    Record {
                        claim: owner.claim,
                        phase: Phase::Reading { volume: volume_id },
                        densities: 1,
                        write_densities: 1,
                        write_after_unix_ms: None,
                        recall_mount: None,
                        identity_wait: false,
                    },
                )
                .unwrap();
                tr.commit().await.unwrap();
                let takeover_key = owner.claim.reservation();
                device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                fence(&device, takeover_key).unwrap();
                let takeover = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                let before = device.command_log().len();
                assert!(
                    Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        epoch,
                        reservation,
                        &device,
                    ))
                    .await
                    .is_err()
                );
                assert_eq!(device.command_log().len(), before);
                let discovered = crate::daemon::media_write::discover_writer_body_recovery(
                    &c,
                    &serial,
                    route,
                    takeover,
                    volume_id,
                    takeover_key,
                )
                .await
                .unwrap();
                let crate::daemon::media_write::WriterBodyRecovery::Deferred(leader) = discovered
                else {
                    panic!("original durable group must be discovered");
                };
                assert_eq!(leader, intents[0]);
                let settled = Box::pin(c.checkpoint_published_deferred_body(
                    &leader,
                    route,
                    takeover,
                    takeover_key,
                    &device,
                ))
                .await
                .unwrap();
                assert_eq!(settled.generation, base.generation + 1);
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    settled
                );
                assert!(
                    c.pending_deferred_body(&serial, route, takeover, volume_id, takeover_key)
                        .await
                        .unwrap()
                        .is_none()
                );
                let actual = library.cartridge(barcode).unwrap();
                assert_eq!(
                    actual.partitions[1].objects[..original.partitions[1].objects.len()],
                    original.partitions[1].objects
                );
                let mounted = LtfsVolume::mount(&device).unwrap();
                for (intent, source) in intents.iter().zip(&sources) {
                    assert_eq!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    assert!(
                        matches!(c.active_upload_receipt(&intent.request(), route, 1 << 20).await.unwrap(), crate::managed_catalog::UploadReceiptOutcome::Committed(receipt) if receipt.version == 1 && receipt.receipt.file_id == intent.file_id)
                    );
                    let mut actual = Vec::new();
                    mounted
                        .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut actual)
                        .unwrap();
                    assert_eq!(&actual, source);
                }
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            if case == BodyCase::LegacyCompanion {
                let rows = c.fixture_paged_group_rows(&intents[0]).await.unwrap();
                assert_eq!(rows.len(), 5);
                let tr = c.db.create_trx().unwrap();
                for (key, _) in &rows {
                    tr.clear(key);
                }
                tr.commit().await.unwrap();
                assert_eq!(
                    c.fixture_validate_group_manifest(&intents[0])
                        .await
                        .unwrap(),
                    member_count
                );
            }
            if matches!(
                case,
                BodyCase::PagedManifest | BodyCase::ExpandedPagedManifest
            ) {
                let rows = c.fixture_paged_group_rows(&intents[0]).await.unwrap();
                assert_eq!(
                    rows.len(),
                    member_count.div_ceil(4) + 1,
                    "Each page contains at most four members"
                );
                let (root_key, root_value) = &rows[0];
                let (first_key, first_value) = &rows[1];
                let (second_key, second_value) = &rows[2];
                let mut extra = rows.last().unwrap().0.clone();
                *extra.last_mut().unwrap() += 1;
                let mut corrupt = root_value.clone();
                corrupt[0] ^= 1;
                for mutations in [
                    rows.iter().map(|(key, _)| (key.clone(), None)).collect(),
                    vec![(root_key.clone(), None)],
                    vec![(first_key.clone(), None)],
                    vec![
                        (first_key.clone(), Some(second_value.clone())),
                        (second_key.clone(), Some(first_value.clone())),
                    ],
                    vec![(extra.clone(), Some(first_value.clone()))],
                    vec![(root_key.clone(), Some(corrupt))],
                ] {
                    let tr = c.db.create_trx().unwrap();
                    for (key, value) in mutations {
                        if let Some(value) = value {
                            tr.set(&key, &value);
                        } else {
                            tr.clear(&key);
                        }
                    }
                    tr.commit().await.unwrap();
                    let commands = device.command_log();
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    assert!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0],
                            route,
                            epoch,
                            reservation,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log(), commands);
                    for intent in &intents {
                        assert!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        let path =
                            pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes())
                                .unwrap();
                        assert!(
                            c.resolve_active_metadata_for_route(&serial, &path, route)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        assert!(
                            c.resolve_active_read_source_for_drive(&serial, &path, route, &owner)
                                .await
                                .unwrap()
                                .is_none()
                        );
                    }
                    let root_path = pool_catalog_path(pool.id, b"/").unwrap();
                    let visible = c
                        .list_active_children_for_route(&serial, &root_path, None, 100, route)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(
                        visible
                            .items
                            .iter()
                            .all(|child| !intents.iter().any(|intent| child.name == intent.name))
                    );
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&extra);
                    for (key, value) in &rows {
                        tr.set(key, value);
                    }
                    tr.commit().await.unwrap();
                }
                assert_eq!(
                    c.fixture_validate_group_manifest(&intents[0])
                        .await
                        .unwrap(),
                    member_count
                );
            }
            if common {
                Box::pin(async {
                assert_eq!(
                    c.publish_deferred_group(&intents[0]).await.unwrap(),
                    vec![PublishOutcome::Applied(1); member_count]
                );
                if matches!(case, BodyCase::MixedFrontier | BodyCase::MixedWrite(_)) {
                    use crate::managed_catalog::shared_records::{
                        PackedSharedRecords, SharedRecordPlan, SharedTail,
                    };
                    let prior = c.published_deferred_group(&intents[0], route, epoch, reservation).await.unwrap();
                    let start = volume.next_deferred_body_start(&prior).unwrap();
                    let original = c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap();
                    let history = c.fixture_group_frontier(&intents[0]).await.unwrap();
                    let bodies = if case == BodyCase::MixedWrite(26) {
                        [vec![0x11; 900 << 10], vec![0x22; 400 << 10]]
                    } else {
                        [vec![0x11; 412 << 10], vec![0x22; 150 << 10]]
                    };
                    let mut shared = Vec::new();
                    for (index, body) in bodies.iter().enumerate() {
                        shared.push(c.prepare_active_upload(&serial, route, epoch, barcode, &ActiveUploadSpec {
                            pool_id: pool.id, path: format!("/mixed-shared-{index}").into_bytes(),
                            operation_id: Uuid::new_v4(), expected_version: None, size: body.len() as u64,
                            digest: ContentDigest::Sha256(Sha256::digest(body).into()),
                        }).await.unwrap());
                    }
                    let plan = SharedRecordPlan::new(route, Uuid::new_v4(), &start, &shared, SharedTail::ZeroPadded).unwrap();
                    let metadata = if mixed_metadata {
                        let original = crate::ltfs::volume::FileMetadata::replacement(vec![crate::ltfs::index::Xattr {
                            key: "user.mixed-original".into(),
                            value: "retained S3 property".into(),
                            base64: false,
                        }]);
                        c.remember_s3_upload_operation(route, epoch, &shared[0].request(), &original, [21; 32]).await.unwrap();
                        Some(c.prepare_shared_metadata(&plan).await.unwrap())
                    } else {
                        None
                    };
                    let budget = plan.storage_bytes();
                    let mut packed = PackedSharedRecords::fill(plan, bodies.iter().map(Vec::as_slice), budget).unwrap();
                    if let Some(metadata) = metadata {
                        packed.bind_metadata(metadata).unwrap();
                    }
                    if let BodyCase::MixedWrite(fault) = case {
                        c.reserve_mixed_shared_records(&volume, &prior, &packed).await.unwrap();
                        if fault == 17 {
                            let plan_key=[PREFIX,b"shared-deferred/1/mixed-plan/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes()].concat();
                            let issued_key=[PREFIX,b"shared-deferred/1/issued/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes()].concat();
                            let tr=c.db.create_trx().unwrap();
                            tr.set(&plan_key,b"orphan common plan");
                            tr.commit().await.unwrap();
                            let before=device.command_log();
                            assert!(c.cancel_mixed_shared_records(&intents[0],&packed).await.is_err());
                            assert!(c.append_mixed_shared_body(&mut volume,&prior,&packed).await.is_err());
                            assert_eq!(device.command_log(),before);
                            assert!(c.db.create_trx().unwrap().get(&issued_key,false).await.unwrap().is_none());
                            for member in intents.iter().chain(&shared) {
                                assert_eq!(c.active_file_attempt(&member.request(),route).await.unwrap(),Some(member.clone()));
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if fault >= 8 {
                            for intent in &intents {
                                assert_eq!(c.active_upload_result(&intent.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                            }
                        }
                        let old_tape = library.cartridge(barcode).unwrap();
                        let before = device.command_log().len();
                        use crate::scsi::cdb::opcode;
                        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                        let original_guard = volume.guarded_execution();
                        if matches!(fault,3|22|26) {
                            // SG has no global medium token to invalidate. A
                            // second WRITE with unknown host completion leaves
                            // the same first physical record and no body proof.
                            let unknown_sg_write = sg_epoch && fault == 22;
                            device.inject(Fault {
                                opcode: opcode::WRITE_6,
                                action: if unknown_sg_write { FaultAction::HostError(3) } else { FaultAction::InvalidateMediumEvidence },
                                after: u32::from(unknown_sg_write),
                                remaining: 1,
                            });
                        } else if fault == 4 {
                            device.inject(Fault {
                                opcode: opcode::WRITE_FILEMARKS_6,
                                action: FaultAction::GoodShort(0),
                                after: 0,
                                remaining: 1,
                            });
                        }
                        if matches!(fault,23|24) {
                            device.inject(Fault { opcode:opcode::WRITE_FILEMARKS_6,
                                action:if fault==23 {FaultAction::InvalidateMediumEvidence} else {FaultAction::HostError(3)},
                                after:0,remaining:1 });
                        }
                        let writer_key = [PREFIX, b"drive-write-owner/1/", namespace.as_bytes(), volume_id.as_bytes()].concat();
                        let tr = c.db.create_trx().unwrap();
                        let saved_writer = tr.get(&writer_key, false).await.unwrap().unwrap().to_vec();
                        drop(tr);
                        let catalog = |e: CatalogError| crate::error::TapeError::Catalog(e.to_string());
                        let result = if matches!(fault, 0 | 8..=21) {
                            c.append_mixed_shared_body(&mut volume, &prior, &packed).await
                        } else {
                            c.fixture_append_mixed_with_hooks(&mut volume, &prior, &packed, async {
                                if fault == 1 {
                                    return Err(crate::error::TapeError::Catalog("fixture lost issue reply".into()));
                                }
                                if fault == 2 {
                                    device.fixture_set_execution_guard(None);
                                }
                                if fault == 5 {
                                    let tr = c.db.create_trx().unwrap();
                                    tr.clear(&writer_key);
                                    tr.commit().await.unwrap();
                                }
                                if fault == 6 {
                                    let error = TapeMonitorError {
                                        operation: "write".into(),
                                        cdb: vec![opcode::WRITE_6, 0, 0, 0, 0, 0],
                                        observed_at: crate::ltfs::label::ltfs_time_now(),
                                        status: Some(2),
                                        sense_key: Some(3),
                                        asc: Some(0x11),
                                        ascq: Some(0),
                                        raw_sense: vec![0x72, 3, 0x11, 0, 0, 0, 0, 0],
                                        received_sense_len: 8,
                                        message: "模拟介质故障".into(),
                                    };
                                    c.record_write_isolation(&serial, route, &owner, Some(epoch), Uuid::new_v4(), crate::managed_catalog::WriteFault::Volume, &error, None).await.map_err(catalog)?;
                                }
                                Ok(())
                            }, async {
                                if fault == 25 {
                                    return Err(crate::error::TapeError::Catalog("fixture lost before body registration".into()));
                                }
                                Ok(())
                            }, || {
                                if fault == 7 {
                                    return Err(crate::error::TapeError::Catalog("fixture lost body proof reply".into()));
                                }
                                Ok(())
                            }).await
                        };
                        if fault == 5 {
                            // Prove the actual original writer row was removed
                            // before the denied issue, then restore it solely
                            // to inspect retained proof under original authority.
                            let tr = c.db.create_trx().unwrap();
                            assert!(tr.get(&writer_key, false).await.unwrap().is_none());
                            tr.set(&writer_key, &saved_writer);
                            tr.commit().await.unwrap();
                        }
                        if matches!(fault,23|24|25) {
                            assert!(result.is_err());
                            assert_eq!(device.command_log()[before..].iter().filter(|&&op|op==opcode::WRITE_6).count(),2);
                            assert_eq!(device.command_log()[before..].iter().filter(|&&op|op==opcode::WRITE_FILEMARKS_6).count(),1);
                            let group=packed.plan().group();
                            let phase=|name: &[u8]| [PREFIX,b"shared-deferred/1/",name,namespace.as_bytes(),volume_id.as_bytes(),group.as_bytes()].concat();
                            let tr=c.db.create_trx().unwrap();
                            let issue=tr.get(&phase(b"issued/"),false).await.unwrap().unwrap().to_vec();
                            assert!(tr.get(&phase(b"body/"),false).await.unwrap().is_none());
                            assert!(tr.get(&phase(b"debt/"),false).await.unwrap().is_none());
                            drop(tr);
                            let staged=volume.staged_index().clone();
                            let actual=library.cartridge(barcode).unwrap();
                            assert_eq!(actual.partitions[1].objects.len(),old_tape.partitions[1].objects.len()+2);
                            assert_eq!(actual.partitions[1].flushed,if fault!=24 {actual.partitions[1].objects.len()} else {old_tape.partitions[1].flushed});
                            drop(volume);
                            owner.claim.round+=1;
                            let tr=c.db.create_trx().unwrap();
                            store(&tr,&owner_key(namespace,&serial,&drive),Record {claim:owner.claim, phase:Phase::Reading {volume:volume_id}, densities:crate::tape::recall_density(0x5e),write_densities:crate::tape::recall_density(0x5e),write_after_unix_ms:None,recall_mount:None,identity_wait:false}).unwrap();
                            tr.commit().await.unwrap();
                            let key=owner.claim.reservation();
                            device.fixture_set_execution_guard(None);
                            let successor=library.drive_as(0,23);
                            successor.fixture_set_execution_guard(Some((owner.claim.round,43)));
                            assert!(matches!(crate::scsi::reservation::fence_expected(&successor,key,Some(reservation)).unwrap(),crate::scsi::reservation::FenceOutcome::Fenced {..}));
                            let next=c.bind_volume_writer(&serial,route,&owner).await.unwrap();
                            let reopened=ManagedCatalog::open(Some(&cluster)).unwrap();
                            if mixed_metadata {
                                let row = [phase(b"metadata-member/"), vec![0]].concat();
                                let tr = c.db.create_trx().unwrap();
                                let saved = tr.get(&row,false).await.unwrap().unwrap().to_vec();
                                tr.clear(&row);
                                tr.commit().await.unwrap();
                                let commands = successor.command_log();
                                assert!(Box::pin(reopened.recover_original_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.is_err());
                                assert_eq!(successor.command_log(),commands);
                                let tr = c.db.create_trx().unwrap();
                                tr.set(&row,&saved);
                                tr.commit().await.unwrap();
                            }
                            if fault==23 {
                                let tr=c.db.create_trx().unwrap();
                                tr.set(&phase(b"debt/"),b"orphan debt");
                                tr.commit().await.unwrap();
                                let commands=successor.command_log();
                                assert!(Box::pin(reopened.recover_unregistered_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.is_err());
                                assert_eq!(successor.command_log(),commands);
                                let tr=c.db.create_trx().unwrap();
                                tr.clear(&phase(b"debt/"));
                                let mut changed=issue.clone();
                                changed[100]^=1;
                                tr.set(&phase(b"issued/"),&changed);
                                tr.commit().await.unwrap();
                                assert!(Box::pin(reopened.recover_unregistered_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.is_err());
                                assert_eq!(successor.command_log(),commands);
                                let tr=c.db.create_trx().unwrap();
                                tr.set(&phase(b"issued/"),&issue);
                                tr.commit().await.unwrap();
                                for block in [initial_body_start,packed.plan().start_block(),packed.plan().end_block()-1] {
                                    assert!(library.with_cartridge_mut(barcode,|cart| {
                                        let LogicalObject::Record(bytes)=&mut cart.partitions[1].objects[block as usize] else {panic!("原正文")};
                                        let offset=if block==packed.plan().end_block()-1 {bytes.len()-1} else {0};
                                        bytes[offset]^=1;
                                    }));
                                    let before=successor.command_log().len();
                                    assert!(Box::pin(reopened.recover_unregistered_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.is_err());
                                    assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                    assert!(library.with_cartridge_mut(barcode,|cart| {
                                        let LogicalObject::Record(bytes)=&mut cart.partitions[1].objects[block as usize] else {panic!("原正文")};
                                        let offset=if block==packed.plan().end_block()-1 {bytes.len()-1} else {0};
                                        bytes[offset]^=1;
                                    }));
                                }
                                assert!(library.with_cartridge_mut(barcode,|cart|{cart.partitions[1].objects.pop();}));
                                let before=successor.command_log().len();
                                assert!(Box::pin(reopened.recover_unregistered_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.is_err());
                                assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                assert!(library.with_cartridge_mut(barcode,|cart|cart.partitions[1].objects.push(actual.partitions[1].objects.last().unwrap().clone())));
                                let tr=c.db.create_trx().unwrap();
                                let current_writer=tr.get(&writer_key,false).await.unwrap().unwrap().to_vec();
                                drop(tr);
                                let before=successor.command_log().len();
                                assert!(Box::pin(reopened.fixture_recover_unregistered_mixed_with_hooks(namespace,volume_id,group,route,next,key,&successor,async {
                                    let tr=c.db.create_trx().unwrap();tr.clear(&writer_key);tr.commit().await.unwrap();Ok(())
                                },async {Ok(())},||Ok(()))).await.is_err());
                                assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                let tr=c.db.create_trx().unwrap();tr.set(&writer_key,&current_writer);tr.commit().await.unwrap();
                                let before=successor.command_log().len();
                                assert!(Box::pin(reopened.fixture_recover_unregistered_mixed_with_hooks(namespace,volume_id,group,route,next,key,&successor,async {
                                    successor.fixture_set_execution_guard(None);Ok(())
                                },async {Ok(())},||Ok(()))).await.is_err());
                                assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                successor.fixture_set_execution_guard(Some((owner.claim.round,43)));
                                successor.inject(Fault {opcode:opcode::WRITE_FILEMARKS_6,action:FaultAction::GoodShort(0),after:0,remaining:1});
                                let before=successor.command_log().len();
                                assert!(Box::pin(reopened.recover_unregistered_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.is_err());
                                assert_eq!(successor.command_log()[before..].iter().filter(|&&op|op==opcode::WRITE_FILEMARKS_6).count(),1);
                                let tr=c.db.create_trx().unwrap();
                                assert!(tr.get(&phase(b"body/"),false).await.unwrap().is_none());
                                drop(tr);
                                let before=successor.command_log().len();
                                assert!(Box::pin(reopened.fixture_recover_unregistered_mixed_with_hooks(namespace,volume_id,group,route,next,key,&successor,async {Ok(())},async {
                                    let tr=c.db.create_trx().unwrap();tr.clear(&writer_key);tr.commit().await.unwrap();Ok(())
                                },||Ok(()))).await.is_err());
                                assert_eq!(successor.command_log()[before..].iter().filter(|&&op|op==opcode::WRITE_FILEMARKS_6).count(),1);
                                let tr=c.db.create_trx().unwrap();
                                assert!(tr.get(&phase(b"body/"),false).await.unwrap().is_none());
                                assert!(tr.get(&phase(b"debt/"),false).await.unwrap().is_none());
                                assert!(tr.get(&phase(b"published/"),false).await.unwrap().is_none());
                                tr.set(&writer_key,&current_writer);tr.commit().await.unwrap();
                                for member in &shared {
                                    assert!(c.active_upload_result(&member.request(),route).await.unwrap().is_none());
                                    assert_eq!(c.active_file_attempt(&member.request(),route).await.unwrap(),Some(member.clone()));
                                }
                            }
                            let before_recovery=successor.command_log().len();
                            if fault==23 {
                                assert!(Box::pin(reopened.fixture_recover_unregistered_mixed_with_hooks(namespace,volume_id,group,route,next,key,&successor,async {Ok(())},async {Ok(())},||Err(crate::error::TapeError::Catalog("fixture lost registration commit reply".into())))).await.is_err());
                                let tr=c.db.create_trx().unwrap();
                                assert!(tr.get(&phase(b"body/"),false).await.unwrap().is_some());
                                assert!(tr.get(&phase(b"debt/"),false).await.unwrap().is_some());
                                assert!(tr.get(&phase(b"published/"),false).await.unwrap().is_none());
                            }
                            assert_eq!(Box::pin(reopened.recover_original_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.unwrap(),vec![PublishOutcome::Applied(1);shared.len()]);
                            let commands=successor.command_log();
                            assert!(!commands[before_recovery..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_ATTRIBUTE)));
                            assert_eq!(commands[before_recovery..].iter().filter(|&&op|op==opcode::WRITE_FILEMARKS_6).count(),1);
                            let cart=library.cartridge(barcode).unwrap();
                            assert!(cart.partitions[1].objects==actual.partitions[1].objects);
                            assert_eq!(cart.partitions[1].flushed,cart.partitions[1].objects.len());
                            let tr=c.db.create_trx().unwrap();
                            assert_eq!(tr.get(&phase(b"issued/"),false).await.unwrap().unwrap().as_ref(),issue.as_slice());
                            assert!(tr.get(&phase(b"body/"),false).await.unwrap().is_some());
                            assert!(tr.get(&phase(b"published/"),false).await.unwrap().is_some());
                            drop(tr);
                            let commands=successor.command_log();
                            assert_eq!(Box::pin(reopened.recover_unregistered_mixed_shared_group(namespace,volume_id,group,route,next,key,&successor)).await.unwrap(),vec![PublishOutcome::AlreadyApplied(1);shared.len()]);
                            assert_eq!(successor.command_log(),commands);
                            assert_eq!(Box::pin(reopened.checkpoint_mixed_group(&packed,route,next,key,&successor)).await.unwrap().generation,base.generation+1);
                            let mounted=LtfsVolume::mount(&successor).unwrap();
                            for (member,expected) in intents.iter().zip(&sources).chain(shared.iter().zip(&bodies)) {
                                let path=member.ltfs_path().unwrap();
                                let mut bytes=Vec::new();
                                mounted.read_file_to_writer(&path,&mut bytes).unwrap();
                                assert_eq!(&bytes,expected);
                                assert_eq!(mounted.index().find_file(&path),staged.find_file(&path));
                                assert_eq!(reopened.active_upload_result(&member.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if !matches!(fault, 0 | 7..=21) {
                            device.fixture_set_execution_guard(original_guard);
                            assert!(result.is_err());
                            if fault == 6 {
                                assert!(c.mixed_shared_body_proof(&intents[0], &packed).await.is_err());
                                let tr = c.db.create_trx().unwrap();
                                let issue = [PREFIX, b"shared-deferred/1/issued/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat();
                                let body = [PREFIX, b"shared-deferred/1/body/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat();
                                assert!(tr.get(&issue, false).await.unwrap().is_some());
                                assert!(tr.get(&body, false).await.unwrap().is_none());
                            } else {
                                assert!(c.mixed_shared_body_proof(&intents[0], &packed).await.unwrap().is_none());
                            }
                            let commands = device.command_log();
                            assert_eq!(commands[before..].iter().filter(|&&op| op == opcode::WRITE_6).count(), match fault { 22 if sg_epoch => 2, 3 | 22 | 26 => 1, 4 => 2, _ => 0 });
                            assert_eq!(commands[before..].iter().filter(|&&op| op == opcode::WRITE_FILEMARKS_6).count(), usize::from(fault == 4));
                            if matches!(fault, 1 | 2 | 5 | 6) {
                                assert_eq!(commands.len(), before);
                            }
                            assert!(c.append_mixed_shared_body(&mut volume, &prior, &packed).await.is_err());
                            assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                            assert!(Box::pin(c.checkpoint_published_deferred_body(&intents[0], route, epoch, reservation, &device)).await.is_err());
                            assert_eq!(device.command_log(), commands);
                            let actual = library.cartridge(barcode).unwrap();
                            assert_eq!(actual.partitions[0].objects, old_tape.partitions[0].objects);
                            assert_eq!(actual.partitions[1].objects[..old_tape.partitions[1].objects.len()], old_tape.partitions[1].objects);
                            for intent in intents.iter().chain(&shared) {
                                assert_eq!(c.active_file_attempt(&intent.request(), route).await.unwrap(), Some(intent.clone()));
                            }
                            for intent in &shared {
                                assert!(c.active_upload_result(&intent.request(), route).await.unwrap().is_none());
                            }
                            assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                            if matches!(fault,22|26) {
                                assert_eq!(actual.partitions[1].objects.len(),old_tape.partitions[1].objects.len()+1);
                                drop(volume);
                                owner.claim.round+=1;
                                let tr=c.db.create_trx().unwrap();
                                store(&tr,&owner_key(namespace,&serial,&drive), Record {
                                    claim:owner.claim, phase:Phase::Reading { volume:volume_id },
                                    densities:crate::tape::recall_density(0x5e), write_densities:crate::tape::recall_density(0x5e),
                                    write_after_unix_ms:None, recall_mount:None, identity_wait:false,
                                }).unwrap();
                                tr.commit().await.unwrap();
                                let key=owner.claim.reservation();
                                device.fixture_set_execution_guard(None);
                                let successor=library.drive_as(0,22);
                                successor.fixture_set_execution_guard(Some((owner.claim.round,43)));
                                assert!(matches!(crate::scsi::reservation::fence_expected(&successor,key,Some(reservation)).unwrap(),crate::scsi::reservation::FenceOutcome::Fenced { .. }));
                                let next=c.bind_volume_writer(&serial,route,&owner).await.unwrap();
                                let commands=successor.command_log();
                                assert!(Box::pin(c.recover_registered_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor)).await.is_err());
                                assert_eq!(successor.command_log(),commands);
                                let before=successor.command_log().len();
                                assert!(Box::pin(c.recover_unregistered_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor)).await.is_err());
                                assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                for intent in intents.iter().chain(&shared) {
                                    assert_eq!(c.active_file_attempt(&intent.request(),route).await.unwrap(),Some(intent.clone()));
                                }
                                for intent in &shared {
                                    assert!(c.active_upload_result(&intent.request(),route).await.unwrap().is_none());
                                }
                                for intent in &intents {
                                    assert_eq!(c.active_upload_result(&intent.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                                }
                                assert!(library.cartridge(barcode).unwrap().partitions[1].objects==actual.partitions[1].objects);
                                // Positioning/read during cold inspection can
                                // flush an otherwise buffered record. A reset
                                // preserves only the simulator's actual flushed
                                // prefix; neither outcome is full registration.
                                let flushed=library.cartridge(barcode).unwrap().partitions[1].flushed;
                                library.reset_drive(0);
                                fence(&successor,key).unwrap();
                                let reset=library.cartridge(barcode).unwrap();
                                assert_eq!(reset.partitions[1].objects.len(),flushed);
                                assert!(flushed<packed.plan().end_block() as usize);
                                let commands=successor.command_log();
                                assert!(Box::pin(c.recover_registered_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor)).await.is_err());
                                assert_eq!(successor.command_log(),commands);
                                let before=successor.command_log().len();
                                assert!(Box::pin(c.recover_unregistered_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor)).await.is_err());
                                assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                assert!(library.cartridge(barcode).unwrap().partitions[1].objects==reset.partitions[1].objects);
                                let prefix = reset.partitions[1].objects.len() - old_tape.partitions[1].objects.len();
                                let suffix: Vec<_> = packed.records().skip(prefix).collect();
                                let marker=[PREFIX,b"shared-deferred/1/suffix-issued/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes()].concat();
                                if sg_epoch {
                                    // The same legal initiator possesses the original PR, but
                                    // SG's local command epoch has not qualified suffix replay.
                                    // Denial must occur before any device command or original
                                    // issue or reservation change, even with the exact input.
                                    use crate::scsi::transport::ScsiTransport;
                                    let sg_successor = library.drive_as(0,22).fixture_sg_epoch();
                                    sg_successor.fixture_set_execution_guard(Some((owner.claim.round,43)));
                                    assert!(sg_successor.has_sg_session_epoch());
                                    assert!(sg_successor.medium_change_token().is_none());
                                    let commands = sg_successor.command_log();
                                    assert!(matches!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&sg_successor,&suffix)).await, Err(crate::error::TapeError::ReadIntegrity("混合后缀恢复缺少正向介质变化证明"))));
                                    assert_eq!(sg_successor.command_log(),commands);
                                    assert_eq!(library.cartridge(barcode).unwrap().partitions[1].objects,reset.partitions[1].objects);
                                    assert!(c.db.create_trx().unwrap().get(&marker,false).await.unwrap().is_none());
                                    for intent in intents.iter().chain(&shared) {
                                        assert_eq!(c.active_file_attempt(&intent.request(),route).await.unwrap(),Some(intent.clone()));
                                    }
                                    for intent in &shared {
                                        assert!(c.active_upload_result(&intent.request(),route).await.unwrap().is_none());
                                    }
                                    for intent in &intents {
                                        assert_eq!(c.active_upload_result(&intent.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                                    }
                                }
                                let tr=c.db.create_trx().unwrap();
                                tr.set(&marker,b"invalid original suffix issue");
                                tr.commit().await.unwrap();
                                let before=successor.command_log().len();
                                assert!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor,&suffix)).await.is_err());
                                assert_eq!(successor.command_log().len(),before);
                                let tr=c.db.create_trx().unwrap();
                                tr.clear(&marker);
                                tr.commit().await.unwrap();
                                let mut bad = suffix[0].to_vec();
                                bad[0] ^= 1;
                                let mut wrong = suffix.clone();
                                wrong[0] = &bad;
                                let before = successor.command_log().len();
                                assert!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor,&wrong)).await.is_err());
                                assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                if fault == 26 {
                                    assert_eq!(suffix.len(),2);
                                    successor.inject(Fault { opcode:opcode::WRITE_6, action:FaultAction::InvalidateMediumEvidence, after:0, remaining:1 });
                                    let before=successor.command_log().len();
                                    assert!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor,&suffix)).await.is_err());
                                    assert_eq!(successor.command_log()[before..].iter().filter(|&&op|op==opcode::WRITE_6).count(),1);
                                    assert!(!successor.command_log()[before..].contains(&opcode::WRITE_FILEMARKS_6));
                                    let after=library.cartridge(barcode).unwrap();
                                    assert_eq!(after.partitions[1].objects.len(),reset.partitions[1].objects.len()+1);
                                    let before=successor.command_log().len();
                                    assert!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor,&suffix[1..])).await.is_err());
                                    assert!(!successor.command_log()[before..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                                    for intent in &shared {
                                        assert!(c.active_upload_result(&intent.request(),route).await.unwrap().is_none());
                                    }
                                    successor.fixture_set_execution_guard(None);
                                    owner.claim.round+=1;
                                    let tr=c.db.create_trx().unwrap();
                                    store(&tr,&owner_key(namespace,&serial,&drive), Record {
                                        claim:owner.claim, phase:Phase::Reading { volume:volume_id },
                                        densities:crate::tape::recall_density(0x5e), write_densities:crate::tape::recall_density(0x5e),
                                        write_after_unix_ms:None, recall_mount:None, identity_wait:false,
                                    }).unwrap();
                                    tr.commit().await.unwrap();
                                    let new_key=owner.claim.reservation();
                                    let last=library.drive_as(0,23);
                                    last.fixture_set_execution_guard(Some((owner.claim.round,44)));
                                    assert!(matches!(crate::scsi::reservation::fence_expected(&last,new_key,Some(key)).unwrap(),crate::scsi::reservation::FenceOutcome::Fenced { .. }));
                                    let new_epoch=c.bind_volume_writer(&serial,route,&owner).await.unwrap();
                                    let history=[PREFIX,b"shared-deferred/1/suffix-history/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes(),&next.to_be_bytes()].concat();
                                    let tr=c.db.create_trx().unwrap();
                                    let original_attempt=tr.get(&history,false).await.unwrap().unwrap().to_vec();
                                    assert_eq!(tr.get(&marker,false).await.unwrap().unwrap().as_ref(),original_attempt.as_slice());
                                    tr.set(&history,b"corrupt original attempt history");
                                    tr.commit().await.unwrap();
                                    let before=last.command_log().len();
                                    assert!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,new_epoch,new_key,&last,&suffix[1..])).await.is_err());
                                    assert_eq!(last.command_log().len(),before);
                                    let tr=c.db.create_trx().unwrap();
                                    tr.set(&history,&original_attempt);
                                    tr.commit().await.unwrap();
                                    let before=last.command_log().len();
                                    assert_eq!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,new_epoch,new_key,&last,&suffix[1..])).await.unwrap(),vec![PublishOutcome::Applied(1);shared.len()]);
                                    let commands=last.command_log();
                                    assert_eq!(commands[before..].iter().filter(|&&op|op==opcode::WRITE_6).count(),1);
                                    assert_eq!(commands[before..].iter().filter(|&&op|op==opcode::WRITE_FILEMARKS_6).count(),1);
                                    let tr=c.db.create_trx().unwrap();
                                    assert_eq!(tr.get(&history,false).await.unwrap().unwrap().as_ref(),original_attempt.as_slice());
                                    let new_history=[PREFIX,b"shared-deferred/1/suffix-history/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes(),&new_epoch.to_be_bytes()].concat();
                                    assert_eq!(tr.get(&marker,false).await.unwrap().unwrap().as_ref(),tr.get(&new_history,false).await.unwrap().unwrap().as_ref());
                                    drop(tr);
                                    let completed=library.cartridge(barcode).unwrap();
                                    assert_eq!(&completed.partitions[1].objects[..after.partitions[1].objects.len()],&after.partitions[1].objects);
                                    assert_eq!(&completed.partitions[1].objects[old_tape.partitions[1].objects.len()..], packed.records().map(|bytes|LogicalObject::Record(bytes.to_vec())).collect::<Vec<_>>());
                                    assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed,route,new_epoch,new_key,&last)).await.unwrap().generation,base.generation+1);
                                    let mounted=LtfsVolume::mount(&last).unwrap();
                                    for (member,expected) in intents.iter().zip(&sources).chain(shared.iter().zip(&bodies)) {
                                        let path=member.ltfs_path().unwrap();
                                        let mut bytes=Vec::new();
                                        mounted.read_file_to_writer(&path,&mut bytes).unwrap();
                                        assert_eq!(&bytes,expected);
                                        assert_eq!(c.active_upload_result(&member.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                                    }
                                    std::fs::remove_dir_all(root).unwrap();
                                    return;
                                }
                                let before = successor.command_log().len();
                                assert_eq!(Box::pin(c.resume_partial_mixed_shared_group(namespace,volume_id,packed.plan().group(),route,next,key,&successor,&suffix)).await.unwrap(),vec![PublishOutcome::Applied(1);shared.len()]);
                                let commands=successor.command_log();
                                assert_eq!(commands[before..].iter().filter(|&&op|op==opcode::WRITE_6).count(),suffix.len());
                                assert_eq!(commands[before..].iter().filter(|&&op|op==opcode::WRITE_FILEMARKS_6).count(),1);
                                let completed=library.cartridge(barcode).unwrap();
                                assert_eq!(&completed.partitions[1].objects[..reset.partitions[1].objects.len()],&reset.partitions[1].objects);
                                assert_eq!(&completed.partitions[1].objects[old_tape.partitions[1].objects.len()..], packed.records().map(|bytes|LogicalObject::Record(bytes.to_vec())).collect::<Vec<_>>());
                                for intent in &shared {
                                    assert_eq!(c.active_upload_result(&intent.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                                }

                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        let proof = if fault == 7 {
                            assert!(result.is_err());
                            // A fresh catalog handle resolves the exact
                            // durable original without another device command.
                            let commands = device.command_log();
                            let reopened = ManagedCatalog::open(Some(&cluster)).unwrap();
                            let proof = reopened.mixed_shared_body_proof(&intents[0], &packed).await.unwrap().unwrap();
                            assert_eq!(device.command_log(), commands);
                            proof
                        } else {
                            result.unwrap()
                        };
                        assert_eq!(c.mixed_shared_body_proof(&intents[0], &packed).await.unwrap(), Some(proof));
                        let actual = library.cartridge(barcode).unwrap();
                        assert_eq!(actual.partitions[0].objects, old_tape.partitions[0].objects);
                        assert_eq!(actual.partitions[1].objects[..old_tape.partitions[1].objects.len()], old_tape.partitions[1].objects);
                        let mut expected = bodies[0].clone();
                        expected.extend(&bodies[1]);
                        expected.resize(1 << 20, 0);
                        assert_eq!(&actual.partitions[1].objects[old_tape.partitions[1].objects.len()..], &[LogicalObject::Record(expected[..512 << 10].to_vec()), LogicalObject::Record(expected[512 << 10..].to_vec())]);
                        assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                        let commands = device.command_log();
                        assert_eq!(commands[before..].iter().filter(|&&op| op == opcode::WRITE_6).count(), 2);
                        assert_eq!(commands[before..].iter().filter(|&&op| op == opcode::WRITE_FILEMARKS_6).count(), 1);
                        assert!(!commands[before..].contains(&opcode::READ_6));
                        // Exact durable proof must reject changed original
                        // issue, body and debt bytes without moving media.
                        for phase in [b"issued/".as_slice(), b"body/", b"debt/"] {
                            let key = [PREFIX, b"shared-deferred/1/", phase, namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat();
                            let tr = c.db.create_trx().unwrap();
                            let saved = tr.get(&key, false).await.unwrap().unwrap().to_vec();
                            let mut corrupt = saved.clone();
                            let last = corrupt.len() - 1;
                            corrupt[last] ^= 1;
                            tr.set(&key, &corrupt);
                            tr.commit().await.unwrap();
                            assert!(c.mixed_shared_body_proof(&intents[0], &packed).await.is_err());
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&key, &saved);
                            tr.commit().await.unwrap();
                            assert!(c.mixed_shared_body_proof(&intents[0], &packed).await.unwrap().is_some());
                        }
                        assert!(c.append_mixed_shared_body(&mut volume, &prior, &packed).await.is_err());
                        assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                        assert!(Box::pin(c.checkpoint_published_deferred_body(&intents[0], route, epoch, reservation, &device)).await.is_err());
                        assert_eq!(device.command_log(), commands);
                        for intent in &shared {
                            assert!(c.active_upload_result(&intent.request(), route).await.unwrap().is_none());
                            assert_eq!(c.active_file_attempt(&intent.request(), route).await.unwrap(), Some(intent.clone()));
                        }
                        if fault == 21 {
                            drop(volume);
                            library.reset_drive(0);
                            owner.claim.round += 1;
                            let tr = c.db.create_trx().unwrap();
                            store(&tr, &owner_key(namespace, &serial, &drive), Record {
                                claim: owner.claim,
                                phase: Phase::Reading { volume: volume_id },
                                densities: crate::tape::recall_density(0x5e),
                                write_densities: crate::tape::recall_density(0x5e),
                                write_after_unix_ms: None,
                                recall_mount: None,
                                identity_wait: false,
                            }).unwrap();
                            tr.commit().await.unwrap();
                            let key=owner.claim.reservation();
                            device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                            fence(&device,key).unwrap();
                            let next=c.bind_volume_writer(&serial,route,&owner).await.unwrap();
                            assert_ne!(next,epoch);
                            let group=packed.plan().group();
                            // The stale writer cannot publish and the fresh writer
                            // discovers the registered original from FDB alone.
                            assert!(c.publish_mixed_shared_group(&packed).await.is_err());
                            let command_start=device.command_log().len();
                            let original=library.cartridge(barcode).unwrap();
                            let reopened=ManagedCatalog::open(Some(&cluster)).unwrap();
                            let phase_key=|phase: &[u8]| [PREFIX,b"shared-deferred/1/",phase,namespace.as_bytes(),volume_id.as_bytes(),group.as_bytes()].concat();
                            let tr=c.db.create_trx().unwrap();
                            let mut original_rows=Vec::new();
                            for phase in [b"issued/".as_slice(),b"body/",b"debt/"] {
                                let row=phase_key(phase);
                                let bytes=tr.get(&row,false).await.unwrap().unwrap().to_vec();
                                original_rows.push((row,bytes));
                            }
                            drop(tr);
                            // Never infer an unpublished body from a partial
                            // record or from a missing/corrupt registered proof.
                            for (row,value) in &original_rows {
                                let tr=c.db.create_trx().unwrap();
                                tr.clear(row);
                                tr.commit().await.unwrap();
                                let commands=device.command_log();
                                assert!(Box::pin(reopened.recover_registered_mixed_shared_group(namespace,volume_id,group,route,next,key,&device)).await.is_err());
                                assert_eq!(device.command_log(),commands);
                                let tr=c.db.create_trx().unwrap();
                                tr.set(row,value);
                                tr.commit().await.unwrap();
                            }
                            for block in [initial_body_start,packed.plan().start_block()] {
                                assert!(library.with_cartridge_mut(barcode,|cart| {
                                    let LogicalObject::Record(bytes)=&mut cart.partitions[1].objects[block as usize] else {panic!("原正文记录")};
                                    bytes[0]^=1;
                                }));
                                assert!(Box::pin(reopened.recover_registered_mixed_shared_group(namespace,volume_id,group,route,next,key,&device)).await.is_err());
                                assert!(library.with_cartridge_mut(barcode,|cart| {
                                    let LogicalObject::Record(bytes)=&mut cart.partitions[1].objects[block as usize] else {panic!("原正文记录")};
                                    bytes[0]^=1;
                                }));
                            }
                            assert!(library.with_cartridge_mut(barcode,|cart| {cart.partitions[1].objects.pop();}));
                            assert!(Box::pin(reopened.recover_registered_mixed_shared_group(namespace,volume_id,group,route,next,key,&device)).await.is_err());
                            assert!(library.with_cartridge_mut(barcode,|cart| cart.partitions[1].objects.push(original.partitions[1].objects.last().unwrap().clone())));
                            let tr=c.db.create_trx().unwrap();
                            let current_writer=tr.get(&writer_key,false).await.unwrap().unwrap().to_vec();
                            drop(tr);
                            // Revocation after all physical original bytes were
                            // read must still prevent the FDB visibility commit.
                            assert!(Box::pin(reopened.fixture_recover_registered_mixed_with_hook(namespace,volume_id,group,route,next,key,&device,async {
                                let tr=c.db.create_trx().unwrap();
                                tr.clear(&writer_key);
                                tr.commit().await.unwrap();
                                Ok(())
                            })).await.is_err());
                            let tr=c.db.create_trx().unwrap();
                            assert!(tr.get(&writer_key,false).await.unwrap().is_none());
                            tr.set(&writer_key,&current_writer);
                            tr.commit().await.unwrap();
                            let actual_guard=crate::scsi::transport::ScsiTransport::execution_guard(&device);
                            assert!(Box::pin(reopened.fixture_recover_registered_mixed_with_hook(namespace,volume_id,group,route,next,key,&device,async {
                                device.fixture_set_execution_guard(None);
                                Ok(())
                            })).await.is_err());
                            device.fixture_set_execution_guard(actual_guard);
                            let tr=c.db.create_trx().unwrap();
                            assert!(tr.get(&phase_key(b"published/"),false).await.unwrap().is_none());
                            for (row,raw) in &original_rows {
                                assert_eq!(tr.get(row,false).await.unwrap().unwrap().as_ref(),raw.as_slice());
                            }
                            drop(tr);
                            for intent in &shared {
                                assert_eq!(c.active_file_attempt(&intent.request(),route).await.unwrap(),Some(intent.clone()));
                                assert!(c.active_upload_result(&intent.request(),route).await.unwrap().is_none());
                            }
                            for intent in &intents {
                                assert_eq!(c.active_upload_result(&intent.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                            }
                            assert_eq!(Box::pin(reopened.recover_original_mixed_shared_group(namespace,volume_id,group,route,next,key,&device)).await.unwrap(),vec![PublishOutcome::Applied(1);shared.len()]);
                            assert!(!device.command_log()[command_start..].iter().any(|op|matches!(*op,opcode::WRITE_6|opcode::WRITE_FILEMARKS_6|opcode::WRITE_ATTRIBUTE)));
                            let after=library.cartridge(barcode).unwrap();
                            assert_eq!(after.partitions[0].objects,original.partitions[0].objects);
                            assert_eq!(after.partitions[1].objects,original.partitions[1].objects);
                            assert_eq!(c.observed_active_volume_index(&serial,volume_id).await.unwrap(),base.into());
                            let commands=device.command_log();
                            assert_eq!(Box::pin(reopened.recover_registered_mixed_shared_group(namespace,volume_id,group,route,next,key,&device)).await.unwrap(),vec![PublishOutcome::AlreadyApplied(1);shared.len()]);
                            assert_eq!(device.command_log(),commands);
                            for intent in intents.iter().chain(&shared) {
                                assert_eq!(c.active_file_attempt(&intent.request(),route).await.unwrap(),Some(intent.clone()));
                                assert_eq!(c.active_upload_result(&intent.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                                let path=pool_catalog_path(pool.id,intent.ltfs_path().unwrap().as_bytes()).unwrap();
                                assert!(c.resolve_active_read_source_for_drive(&serial,&path,route,&owner).await.unwrap().is_some());
                            }
                            let settled=Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap();
                            assert_eq!(settled.generation,base.generation+1);
                            let mounted=LtfsVolume::mount(&device).unwrap();
                            if mixed_metadata {
                                assert_eq!(mounted.index().find_file(&shared[0].ltfs_path().unwrap()).unwrap().xattr("user.mixed-original"), Some("retained S3 property"));
                            }
                            for (member,expected) in intents.iter().zip(&sources).chain(shared.iter().zip(&bodies)) {
                                let mut read=Vec::new();
                                mounted.read_file_to_writer(&member.ltfs_path().unwrap(),&mut read).unwrap();
                                assert_eq!(&read,expected);
                            }
                            std::fs::remove_dir_all(root).unwrap();
                            return;
                        }
                        if fault >= 8 {
                            // A failed sibling target prevents every member from becoming visible.
                            let last = shared.last().unwrap();
                            let child = child_key(last.namespace, last.parent, &last.name);
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&child, Uuid::new_v4().as_bytes());
                            tr.commit().await.unwrap();
                            assert!(c.publish_mixed_shared_group(&packed).await.is_err());
                            let first_path = pool_catalog_path(pool.id, shared[0].ltfs_path().unwrap().as_bytes()).unwrap();
                            assert!(c.resolve_active_metadata_for_route(&serial, &first_path, route).await.unwrap().is_none());
                            let tr = c.db.create_trx().unwrap();
                            tr.clear(&child);
                            tr.commit().await.unwrap();
                            assert!(c.publish_deferred_shared_group(&packed).await.is_err());
                            let tr = c.db.create_trx().unwrap();
                            let original_writer = tr.get(&writer_key, false).await.unwrap().unwrap().to_vec();
                            tr.clear(&writer_key);
                            tr.commit().await.unwrap();
                            assert!(c.publish_mixed_shared_group(&packed).await.is_err());
                            assert_eq!(device.command_log(), commands);
                            for member in &shared {
                                let path = pool_catalog_path(pool.id, member.ltfs_path().unwrap().as_bytes()).unwrap();
                                assert!(c.resolve_active_metadata_for_route(&serial, &path, route).await.unwrap().is_none());
                                assert!(c.active_upload_result(&member.request(), route).await.unwrap().is_none());
                            }
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&writer_key, &original_writer);
                            tr.commit().await.unwrap();
                            assert_eq!(c.publish_mixed_shared_group(&packed).await.unwrap(), vec![PublishOutcome::Applied(1); shared.len()]);
                            assert_eq!(c.publish_mixed_shared_group(&packed).await.unwrap(), vec![PublishOutcome::AlreadyApplied(1); shared.len()]);
                            assert_eq!(device.command_log(), commands);
                            for intent in intents.iter().chain(&shared) {
                                assert_eq!(c.active_upload_result(&intent.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                                let path = pool_catalog_path(pool.id, intent.ltfs_path().unwrap().as_bytes()).unwrap();
                                assert!(c.resolve_active_read_source_for_drive(&serial, &path, route, &owner).await.unwrap().is_some());
                                assert!(matches!(c.active_upload_receipt(&intent.request(), route, 1 << 20).await.unwrap(), crate::managed_catalog::UploadReceiptOutcome::Committed(original) if original.version == 1 && original.receipt.file_id == intent.file_id));
                            }
                            let pending_trace = device.command_log();
                            assert!(matches!(c.pending_writer_body(&serial, route, epoch, volume_id, reservation).await.unwrap(), crate::managed_catalog::PendingWriterBody::DeferredShared(value) if value.group == packed.plan().group() && value.mixed && value.phase == crate::managed_catalog::shared_records::SharedBodyPhase::Published));
                            assert_eq!(device.command_log(), pending_trace);
                            let shared_normal_members: Vec<_> = packed.plan().members().iter().map(|member| (
                                member.intent().request(),
                                pool_catalog_path(pool.id, member.intent().ltfs_path().unwrap().as_bytes()).unwrap(),
                                member.extents().to_vec(),
                            )).collect();
                            let mut normal_members = shared_normal_members.clone();
                            let mut block = initial_body_start;
                            for intent in &intents {
                                let extent = crate::ltfs::index::Extent {
                                    partition: shared_normal_members[0].2[0].partition,
                                    start_block: block,
                                    byte_offset: 0,
                                    byte_count: intent.expected_size,
                                    file_offset: 0,
                                };
                                block += intent.expected_size / crate::tape::commands::BATCH_RECORD_BYTES as u64;
                                normal_members.push((intent.request(), pool_catalog_path(pool.id,intent.ltfs_path().unwrap().as_bytes()).unwrap(), vec![extent]));
                            }
                            assert_eq!(block, packed.plan().start_block());
                            if fault == 10 || fault == 20 {
                                run_normal_shared_reader(&normal_members, "published");
                            }
                            // Unsupported settlement/legacy-execution evidence must
                            // never authenticate a live mixed shared publication.
                            let member = &shared[1];
                            let claim = [member.request_epoch.to_be_bytes().as_slice(), member.operation_id.as_bytes()].concat();
                            let ordinary_row = |subtype: u8| [key(BODY_LAYOUT_KIND), namespace.as_bytes().to_vec(), vec![subtype], volume_id.as_bytes().to_vec(), claim.clone()].concat();
                            for key in [
                                [PREFIX, b"shared-deferred/1/settled-original/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [PREFIX, b"shared-deferred/1/settled/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [PREFIX, b"shared-deferred/1/checkpoint/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [PREFIX, b"shared-deferred/1/checkpoint-issued/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [PREFIX, b"shared-deferred/1/mixed-original/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [PREFIX, b"shared-deferred/1/mixed-settled/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [PREFIX, b"shared-record-issued/1/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat(),
                                [key(b'I'), namespace.as_bytes().to_vec(), claim.clone()].concat(),
                                ordinary_row(11),
                                ordinary_row(12),
                                ordinary_row(15),
                            ] {
                                let tr = c.db.create_trx().unwrap();
                                tr.set(&key, b"conflicting phase");
                                tr.commit().await.unwrap();
                                assert!(c.active_upload_result(&shared[0].request(), route).await.is_err());
                                assert!(c.publish_mixed_shared_group(&packed).await.is_err());
                                assert_eq!(c.active_upload_result(&intents[0].request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                                let tr = c.db.create_trx().unwrap();
                                tr.clear(&key);
                                tr.commit().await.unwrap();
                            }
                            // Prior and shared receipts remain independently readable
                            // when the original write binding disappears.
                            let tr = c.db.create_trx().unwrap();
                            let saved = tr.get(&writer_key, false).await.unwrap().unwrap().to_vec();
                            tr.clear(&writer_key);
                            tr.commit().await.unwrap();
                            for intent in intents.iter().chain(&shared) {
                                assert_eq!(c.active_upload_result(&intent.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                            }
                            assert_eq!(c.publish_mixed_shared_group(&packed).await.unwrap(), vec![PublishOutcome::AlreadyApplied(1); shared.len()]);
                            let tr = c.db.create_trx().unwrap();
                            tr.set(&writer_key, &saved);
                            tr.commit().await.unwrap();
                            assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                            assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                            assert!(Box::pin(c.checkpoint_published_deferred_body(&intents[0], route, epoch, reservation, &device)).await.is_err());
                            assert_eq!(device.command_log(), commands);
                            drop(volume);
                            if fault >= 9 {
                                library.reset_drive(0);
                                owner.claim.round += 1;
                                let tr = c.db.create_trx().unwrap();
                                store(&tr, &owner_key(namespace, &serial, &drive), Record {
                                    claim: owner.claim,
                                    phase: Phase::Reading { volume: volume_id },
                                    densities: crate::tape::recall_density(0x5e),
                                    write_densities: crate::tape::recall_density(0x5e),
                                    write_after_unix_ms: None,
                                    recall_mount: None,
                                    identity_wait: false,
                                }).unwrap();
                                tr.commit().await.unwrap();
                                let key = owner.claim.reservation();
                                device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                                fence(&device, key).unwrap();
                                let next = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                                assert_ne!(next, epoch);
                                let original = library.cartridge(barcode).unwrap();
                                let before = device.command_log().len();
                                if matches!(fault,19|20) {
                                    if fault==20 {
                                        device.inject(Fault { opcode: opcode::WRITE_ATTRIBUTE, action: FaultAction::HostError(3), after: 0, remaining:1 });
                                        assert!(Box::pin(c.checkpoint_mixed_dp_only(&packed, route, next, key, &device)).await.is_err());
                                        assert_eq!(c.observed_active_volume_index(&serial,volume_id).await.unwrap(),base.into());
                                        for member in intents.iter().chain(&shared) {
                                            assert_eq!(c.active_file_attempt(&member.request(),route).await.unwrap(),Some(member.clone()));
                                        }
                                        let before_retry=device.command_log().len();
                                        assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                        assert!(!device.command_log()[before_retry..].iter().any(|op|matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                        assert!(Box::pin(c.checkpoint_mixed_dp_only(&packed,route,next,key,&device)).await.is_ok());
                                        assert!(!device.command_log()[before_retry..].contains(&opcode::WRITE_6));
                                    }
                                    let settled = Box::pin(c.checkpoint_mixed_dp_only(&packed, route, next, key, &device)).await.unwrap();
                                    assert_eq!(settled.generation, base.generation + 1);
                                    assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), settled);
                                    let closed = library.cartridge(barcode).unwrap();
                                    assert_eq!(closed.partitions[0].objects, original.partitions[0].objects);
                                    assert_eq!(closed.partitions[1].objects[..original.partitions[1].objects.len()], original.partitions[1].objects);
                                    assert_eq!(active_volume::deferred_ip_debt_at(&c.db.create_trx().unwrap(), volume_id).await.unwrap(), Some(settled));
                                    for member in intents.iter().chain(&shared) {
                                        assert_eq!(c.active_file_attempt(&member.request(), route).await.unwrap(), None);
                                        assert_eq!(c.active_upload_result(&member.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                                    }
                                    let commands = device.command_log();
                                    assert_eq!(Box::pin(c.checkpoint_mixed_dp_only(&packed,route,next,key,&device)).await.unwrap(),settled);
                                    assert_eq!(device.command_log(),commands);
                                    assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                    assert_eq!(device.command_log(),commands);
                                    if fault==20 {
                                        assert_eq!(Box::pin(c.checkpoint_deferred_maintenance_with_policy(&serial,route,next,volume_id,key,&device,true,||false)).await.unwrap(),None);
                                        assert_eq!(device.command_log(),commands);
                                        // Missing debt alone is not proof of a completed catch-up.
                                        let debt_key=active_volume::fixture_deferred_ip_debt_key(volume_id);
                                        let tr=c.db.create_trx().unwrap();
                                        let raw_debt=tr.get(&debt_key,false).await.unwrap().unwrap().to_vec();
                                        let observed_key=&debt_key[..debt_key.len()-1];
                                        let pending_observation=tr.get(observed_key,false).await.unwrap().unwrap().to_vec();
                                        tr.clear(&debt_key);
                                        tr.commit().await.unwrap();
                                        assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                        assert_eq!(device.command_log(),commands);
                                        let tr=c.db.create_trx().unwrap();
                                        tr.set(&debt_key,&raw_debt);
                                        tr.commit().await.unwrap();
                                        for history in [active_volume::deferred_maintenance_history_key(settled),active_volume::deferred_ip_catchup_history_key(settled)] {
                                            let tr=c.db.create_trx().unwrap();
                                            tr.set(&history,b"orphan IP history");
                                            tr.commit().await.unwrap();
                                            let no_write=device.command_log().len();
                                            assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                            assert!(!device.command_log()[no_write..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                            assert!(c.db.create_trx().unwrap().get(&active_volume::deferred_maintenance_key(volume_id),false).await.unwrap().is_none());
                                            let tr=c.db.create_trx().unwrap();
                                            tr.clear(&history);
                                            tr.commit().await.unwrap();
                                        }
                                        // Both original namespaces of physical data must be proven
                                        // before IP-only writes under a fresh witness.
                                        for block in [initial_body_start,packed.plan().start_block()] {
                                            assert!(library.with_cartridge_mut(barcode, |cart| {
                                                let LogicalObject::Record(bytes)=&mut cart.partitions[1].objects[block as usize] else {panic!("原正文记录")};
                                                bytes[0]^=1;
                                            }));
                                            let no_write=device.command_log().len();
                                            assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                            assert!(!device.command_log()[no_write..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                            assert!(c.db.create_trx().unwrap().get(&active_volume::deferred_maintenance_key(volume_id),false).await.unwrap().is_none());
                                            assert!(library.with_cartridge_mut(barcode, |cart| {
                                                let LogicalObject::Record(bytes)=&mut cart.partitions[1].objects[block as usize] else {panic!("原正文记录")};
                                                bytes[0]^=1;
                                            }));
                                        }
                                        // Actual writer revocation after the original ordinary and shared
                                        // ranges were read must prevent any maintenance issue or mutation.
                                        let tr=c.db.create_trx().unwrap();
                                        let saved=tr.get(&writer_key,false).await.unwrap().unwrap().to_vec();
                                        drop(tr);
                                        let before_revoke=device.command_log().len();
                                        assert!(Box::pin(c.fixture_checkpoint_mixed_ip_after_body(&packed,route,next,key,&device,async {
                                            let tr=c.db.create_trx().unwrap();
                                            tr.clear(&writer_key);
                                            tr.commit().await.unwrap();
                                            Ok(())
                                        })).await.is_err());
                                        assert!(!device.command_log()[before_revoke..].iter().any(|op|matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                        let tr=c.db.create_trx().unwrap();
                                        assert!(tr.get(&writer_key,false).await.unwrap().is_none());
                                        assert!(tr.get(&active_volume::deferred_maintenance_key(volume_id),false).await.unwrap().is_none());
                                        tr.set(&writer_key,&saved);
                                        tr.commit().await.unwrap();
                                        device.inject(Fault {opcode:opcode::WRITE_ATTRIBUTE,action:FaultAction::HostError(3),after:0,remaining:1});
                                        assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                        assert_eq!(active_volume::deferred_ip_debt_at(&c.db.create_trx().unwrap(),volume_id).await.unwrap(),Some(settled));
                                        let before_replay=device.command_log().len();
                                        assert_eq!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.unwrap(),Some(settled));
                                        assert!(!device.command_log()[before_replay..].contains(&opcode::WRITE_6));
                                        assert_eq!(active_volume::deferred_ip_debt_at(&c.db.create_trx().unwrap(),volume_id).await.unwrap(),None);
                                        let caught=library.cartridge(barcode).unwrap();
                                        assert_eq!(caught.partitions[1].objects,closed.partitions[1].objects);
                                        assert_ne!(caught.partitions[0].objects,closed.partitions[0].objects);
                                        let commands=device.command_log();
                                        assert_eq!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.unwrap(),None);
                                        assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap(),settled);
                                        assert_eq!(device.command_log(),commands);
                                        // A valid original catch-up receipt cannot override a
                                        // contradictory current debt or a second history slot.
                                        let primary=active_volume::deferred_maintenance_history_key(settled);
                                        let secondary=active_volume::deferred_ip_catchup_history_key(settled);
                                        let tr=c.db.create_trx().unwrap();
                                        let raw_history=tr.get(&primary,false).await.unwrap().unwrap().to_vec();
                                        assert!(tr.get(&secondary,false).await.unwrap().is_none());
                                        drop(tr);
                                        for (conflict,raw) in [(&debt_key,&raw_debt),(&secondary,&raw_history)] {
                                            let tr=c.db.create_trx().unwrap();
                                            tr.set(conflict,raw);
                                            tr.commit().await.unwrap();
                                            assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                            assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                            assert_eq!(device.command_log(),commands);
                                            let tr=c.db.create_trx().unwrap();
                                            tr.clear(conflict);
                                            tr.commit().await.unwrap();
                                        }
                                        let tr=c.db.create_trx().unwrap();
                                        let settled_observation=tr.get(observed_key,false).await.unwrap().unwrap().to_vec();
                                        tr.set(observed_key,&pending_observation);
                                        tr.set(&debt_key,&raw_debt);
                                        tr.commit().await.unwrap();
                                        assert_eq!(active_volume::deferred_ip_debt_at(&c.db.create_trx().unwrap(),volume_id).await.unwrap(),Some(settled));
                                        assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                        assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                        assert_eq!(device.command_log(),commands);
                                        let tr=c.db.create_trx().unwrap();
                                        tr.set(observed_key,&settled_observation);
                                        tr.clear(&debt_key);
                                        tr.clear(&primary);
                                        tr.set(&secondary,&raw_history);
                                        tr.commit().await.unwrap();
                                        assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                        assert!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.is_err());
                                        assert_eq!(device.command_log(),commands);
                                        let tr=c.db.create_trx().unwrap();
                                        tr.clear(&secondary);
                                        tr.set(&primary,&raw_history);
                                        tr.commit().await.unwrap();
                                        assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap(),settled);
                                        assert_eq!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.unwrap(),None);
                                        assert_eq!(device.command_log(),commands);
                                    }
                                    let mounted=LtfsVolume::mount(&device).unwrap();
                                    for (member,expected) in intents.iter().zip(&sources).chain(shared.iter().zip(&bodies)) {
                                        let mut read=Vec::new();
                                        mounted.read_file_to_writer(&member.ltfs_path().unwrap(),&mut read).unwrap();
                                        assert_eq!(&read,expected);
                                        assert_eq!(c.active_upload_result(&member.request(),route).await.unwrap(),Some(PublishOutcome::AlreadyApplied(1)));
                                    }
                                    if fault==20 {
                                        run_normal_shared_reader(&normal_members, "settled");
                                        // Advance through a genuine ordinary deferred commit
                                        // while retaining IP debt at the newer generation.
                                        let eod=mounted.append_position();
                                        c.confirm_recovered_writer(&serial,route,next,settled,eod).await.unwrap();
                                        c.record_drive_write_space(&serial,route,next,settled,8<<30,Confirmed(eod)).await.unwrap();
                                        drop(mounted);
                                        let new_body=vec![0x45;512<<10];
                                        let follow=c.prepare_active_upload(&serial,route,next,barcode,&ActiveUploadSpec {pool_id:pool.id,path:b"/after-mixed-catchup".to_vec(),operation_id:Uuid::new_v4(),expected_version:None,size:new_body.len() as u64,digest:ContentDigest::Sha256(Sha256::digest(&new_body).into())}).await.unwrap();
                                        let mut append=LtfsVolume::mount(&device).unwrap();
                                        append.set_reservation_guard(Some(key));
                                        let start=append.body_append_start().unwrap();
                                        let admission=crate::managed_catalog::BodyAppendAdmission::new_deferred_frontier_group(route,Uuid::new_v4(),&start,&follow).unwrap();
                                        c.reserve_active_deferred_group(std::slice::from_ref(&admission)).await.unwrap();
                                        let previous=append.staged_index().clone();
                                        let mut reader=crate::managed_catalog::DeferredUploadDigests::new(new_body.as_slice(),new_body.len() as u64,follow.expected_digest).unwrap();
                                        c.append_group_member(&mut append,std::slice::from_ref(&admission),&mut reader,None,8).unwrap();
                                        let digest=reader.finish().unwrap();
                                        let path=follow.ltfs_path().unwrap();
                                        let prepared=crate::managed_catalog::prepare_active_file(&append,&path,&follow).unwrap();
                                        let written=admission.require_written(&append,&path,&prepared.receipt).unwrap();
                                        let member=crate::managed_catalog::PreparedDeferredMember::capture(written,&append,&previous,digest).unwrap();
                                        c.register_deferred_group_with_manifest(&mut append,&[member],DeferredManifestFormat::Frontier).await.unwrap();
                                        assert_eq!(c.publish_deferred_group(&follow).await.unwrap(),vec![PublishOutcome::Applied(1)]);
                                        let later=Box::pin(c.checkpoint_continuous_deferred_body_policy(&follow,route,next,key,&mut append,true)).await.unwrap().0;
                                        assert_eq!(later.generation,settled.generation+1);
                                        assert_eq!(active_volume::deferred_ip_debt_at(&c.db.create_trx().unwrap(),volume_id).await.unwrap(),Some(later));
                                        let commands=device.command_log();
                                        assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap(),settled);
                                        assert_eq!(Box::pin(c.checkpoint_mixed_ip_catchup(&packed,route,next,key,&device)).await.unwrap(),None);
                                        assert_eq!(device.command_log(),commands);
                                        assert_eq!(active_volume::deferred_ip_debt_at(&c.db.create_trx().unwrap(),volume_id).await.unwrap(),Some(later));
                                    }
                                    std::fs::remove_dir_all(root).unwrap();
                                    return;
                                }
                                if fault == 18 {
                                    let locator=[PREFIX,b"mixed-checkpoint-history/1/",namespace.as_bytes(),volume_id.as_bytes(),&(base.generation+1).to_be_bytes()].concat();
                                    let common_plan=[PREFIX,b"shared-deferred/1/mixed-plan/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes()].concat();
                                    let mut conflicts=active_volume::checkpoint_target_keys(base.into()).unwrap().to_vec();
                                    conflicts.extend([
                                        locator,
                                        active_batch::batch_key(volume_id, intents[0].volume_generation),
                                        active_batch::prepared_batch_key(volume_id, intents[0].volume_generation),
                                    ]);
                                    for conflict in conflicts {
                                        let tr=c.db.create_trx().unwrap();
                                        tr.set(&conflict,Uuid::new_v4().as_bytes());
                                        tr.commit().await.unwrap();
                                        assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                        assert!(!device.command_log()[before..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                        assert!(c.db.create_trx().unwrap().get(&common_plan,false).await.unwrap().is_none());
                                        assert_eq!(c.observed_active_volume_index(&serial,volume_id).await.unwrap(),base.into());
                                        for member in intents.iter().chain(&shared) {
                                            assert_eq!(c.active_file_attempt(&member.request(),route).await.unwrap(),Some(member.clone()));
                                        }
                                        let tr=c.db.create_trx().unwrap();
                                        tr.clear(&conflict);
                                        tr.commit().await.unwrap();
                                    }
                                    std::fs::remove_dir_all(root).unwrap();
                                    return;
                                }
                                if matches!(fault, 12 | 13) {
                                    let block = if fault == 12 { initial_body_start } else { packed.plan().start_block() };
                                    assert!(library.with_cartridge_mut(barcode, |cart| {
                                        let LogicalObject::Record(bytes) = &mut cart.partitions[1].objects[block as usize] else {panic!("original body record")};
                                        bytes[0] ^= 1;
                                    }));
                                    assert!(Box::pin(c.checkpoint_mixed_group(&packed, route, next, key, &device)).await.is_err());
                                    assert!(!device.command_log()[before..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                    assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                                    for member in intents.iter().chain(&shared) {
                                        assert_eq!(c.active_file_attempt(&member.request(), route).await.unwrap(), Some(member.clone()));
                                    }
                                    let plan_key = [PREFIX,b"shared-deferred/1/mixed-plan/",namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes()].concat();
                                    assert!(c.db.create_trx().unwrap().get(&plan_key,false).await.unwrap().is_none());
                                    std::fs::remove_dir_all(root).unwrap();
                                    return;
                                }
                                if fault >= 10 {
                                    if fault == 15 {
                                        let tr=c.db.create_trx().unwrap();
                                        let saved=tr.get(&writer_key,false).await.unwrap().unwrap().to_vec();
                                        drop(tr);
                                        let failed=Box::pin(c.fixture_checkpoint_mixed_with_hooks(&packed,route,next,key,&device,async {
                                            let tr=c.db.create_trx().unwrap();
                                            tr.clear(&writer_key);
                                            tr.commit().await.unwrap();
                                            Ok(())
                                        },|| Ok(()))).await;
                                        assert!(failed.is_err());
                                        assert!(!device.command_log()[before..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                        let tr=c.db.create_trx().unwrap();
                                        assert!(tr.get(&writer_key,false).await.unwrap().is_none());
                                        tr.set(&writer_key,&saved);
                                        tr.commit().await.unwrap();
                                        let old= device.command_log().len();
                                        assert!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.is_err());
                                        assert!(!device.command_log()[old..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                        assert_eq!(c.observed_active_volume_index(&serial,volume_id).await.unwrap(),base.into());
                                        for member in intents.iter().chain(&shared) {
                                            assert_eq!(c.active_file_attempt(&member.request(),route).await.unwrap(),Some(member.clone()));
                                        }
                                        std::fs::remove_dir_all(root).unwrap();
                                        return;
                                    }
                                    if fault == 16 {
                                        assert!(Box::pin(c.fixture_checkpoint_mixed_with_hooks(&packed,route,next,key,&device,async{Ok(())},|| Err(crate::error::TapeError::Catalog("fixture lost mixed settlement response".into())))).await.is_err());
                                        let observed = c.observed_active_volume_index(&serial,volume_id).await.unwrap();
                                        assert_eq!(observed.generation,base.generation+1);
                                        let before_retry=device.command_log();
                                        let reopened=ManagedCatalog::open(Some(&cluster)).unwrap();
                                        assert_eq!(Box::pin(reopened.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap(),observed);
                                        assert_eq!(device.command_log(),before_retry);
                                    }
                                    if matches!(fault, 11 | 14) {
                                        device.inject(Fault { opcode: if fault == 11 {opcode::WRITE_ATTRIBUTE} else {opcode::WRITE_6}, action: FaultAction::HostError(3), after: 0, remaining: 1 });
                                        assert!(Box::pin(c.checkpoint_mixed_group(&packed, route, next, key, &device)).await.is_err());
                                        assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                                        for member in intents.iter().chain(&shared) {
                                            assert_eq!(c.active_file_attempt(&member.request(), route).await.unwrap(), Some(member.clone()));
                                        }
                                        let retry = device.command_log().len();
                                        let recovered = Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await;
                                        assert!(!device.command_log()[retry..].contains(&opcode::WRITE_6));
                                        if fault == 14 {
                                            assert!(recovered.is_err());
                                            assert!(!device.command_log()[retry..].contains(&opcode::WRITE_FILEMARKS_6));
                                            assert_eq!(c.observed_active_volume_index(&serial,volume_id).await.unwrap(),base.into());
                                            std::fs::remove_dir_all(root).unwrap();
                                            return;
                                        }
                                        assert!(recovered.is_ok());
                                    }
                                    let settled = Box::pin(c.checkpoint_mixed_group(&packed, route, next, key, &device)).await.unwrap();
                                    assert_eq!(settled.generation, base.generation + 1);
                                    assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), settled);
                                    let closed = library.cartridge(barcode).unwrap();
                                    assert_eq!(closed.partitions[1].objects[..original.partitions[1].objects.len()], original.partitions[1].objects);
                                    assert!(device.command_log()[before..].contains(&opcode::WRITE_ATTRIBUTE));
                                    assert!(c.pending_deferred_body(&serial, route, next, volume_id, key).await.unwrap().is_none());
                                    for member in intents.iter().chain(&shared) {
                                        assert_eq!(c.active_file_attempt(&member.request(), route).await.unwrap(), None);
                                        assert_eq!(c.active_upload_result(&member.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                                    }
                                    let commands = device.command_log().len();
                                    assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed, route, next, key, &device)).await.unwrap(), settled);
                                    assert!(!device.command_log()[commands..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                    let mounted = LtfsVolume::mount(&device).unwrap();
                                    for (member, expected) in intents.iter().zip(&sources).chain(shared.iter().zip(&bodies)) {
                                        let mut read = Vec::new();
                                        mounted.read_file_to_writer(&member.ltfs_path().unwrap(), &mut read).unwrap();
                                        assert_eq!(&read, expected);
                                    }
                                    if mixed_metadata {
                                        let file = mounted.index().find_file(&shared[0].ltfs_path().unwrap()).unwrap();
                                        assert_eq!(file.xattr("user.mixed-original"), Some("retained S3 property"));
                                    }
                                    if fault == 10 {
                                        run_normal_shared_reader(&normal_members, "settled");
                                        // Historical EOD, original envelope and any replayed
                                        // original claim must fail closed after settlement.
                                        for phase in [b"mixed-settled/".as_slice(),b"mixed-envelope/",b"mixed-plan/",b"mixed-issued/"] {
                                            let row = [PREFIX,b"shared-deferred/1/",phase,namespace.as_bytes(),volume_id.as_bytes(),packed.plan().group().as_bytes()].concat();
                                            let tr=c.db.create_trx().unwrap();
                                            let saved=tr.get(&row,false).await.unwrap().unwrap().to_vec();
                                            let mut corrupt=saved.clone();
                                            corrupt[40]^=1;
                                            tr.set(&row,&corrupt);
                                            tr.commit().await.unwrap();
                                            if phase == b"mixed-settled/" {
                                                run_normal_shared_reader(&shared_normal_members, "damaged");
                                            }
                                            assert!(c.active_upload_result(&intents[0].request(),route).await.is_err());
                                            assert!(c.active_upload_result(&shared[0].request(),route).await.is_err());
                                            let tr=c.db.create_trx().unwrap();
                                            tr.set(&row,&saved);
                                            tr.commit().await.unwrap();
                                        }
                                        for member in [&intents[0],&shared[0]] {
                                            let original_claim=[member.request_epoch.to_be_bytes().as_slice(),member.operation_id.as_bytes()].concat();
                                            let foreign_claim=[member.request_epoch.to_be_bytes().as_slice(),Uuid::new_v4().as_bytes()].concat();
                                            let path=crate::managed_catalog::reservation::path_key_for(namespace,member.parent,&member.name);
                                            let file=crate::managed_catalog::reservation::file_key_for(namespace,member.file_id);
                                            let upgraded=[crate::managed_catalog::reservation::upgraded_prefix(volume_id,member.volume_generation),original_claim.clone()].concat();
                                            let legacy=[crate::managed_catalog::key(b'I'),namespace.as_bytes().to_vec(),original_claim.clone()].concat();
                                            for (row,value) in [(path.clone(),b"bad claim".to_vec()),(path,foreign_claim),(file,original_claim),(upgraded,b"old upgrade".to_vec()),(legacy,b"old intent".to_vec())] {
                                                let tr=c.db.create_trx().unwrap();
                                                assert!(tr.get(&row,false).await.unwrap().is_none());
                                                tr.set(&row,&value);
                                                tr.commit().await.unwrap();
                                                assert!(c.active_upload_result(&intents[0].request(),route).await.is_err());
                                                assert!(c.active_upload_result(&shared[0].request(),route).await.is_err());
                                                let tr=c.db.create_trx().unwrap();
                                                tr.clear(&row);
                                                tr.commit().await.unwrap();
                                            }
                                        }
                                        let tr=c.db.create_trx().unwrap();
                                        assert!(crate::managed_catalog::requests::fixture_expire_request_window_at(&tr,namespace).await.unwrap()>=intents.len()+shared.len());
                                        tr.commit().await.unwrap();
                                        for member in intents.iter().chain(&shared) {
                                            assert!(matches!(c.active_upload_receipt(&member.request(),route,1<<20).await.unwrap(),crate::managed_catalog::UploadReceiptOutcome::Rejected(PublishOutcome::RequestExpired)));
                                            let path=pool_catalog_path(pool.id,member.ltfs_path().unwrap().as_bytes()).unwrap();
                                            assert!(c.resolve_active_read_source_for_drive(&serial,&path,route,&owner).await.unwrap().is_some());
                                        }
                                        assert_eq!(c.observed_active_volume_index(&serial,volume_id).await.unwrap(),settled);
                                        c.confirm_recovered_writer(&serial,route,next,settled,mounted.append_position()).await.unwrap();
                                        let new_body=vec![0x45;512<<10];
                                        let follow=c.prepare_active_upload(&serial,route,next,barcode,&ActiveUploadSpec {pool_id:pool.id,path:b"/after-mixed-checkpoint".to_vec(),operation_id:Uuid::new_v4(),expected_version:None,size:new_body.len() as u64,digest:ContentDigest::Sha256(Sha256::digest(&new_body).into())}).await.unwrap();
                                        assert_eq!(follow.volume_generation,settled.generation+1);
                                        let eod=mounted.append_position();
                                        drop(mounted);
                                        c.record_drive_write_space(&serial, route, next, settled, 8<<30, Confirmed(eod)).await.unwrap();
                                        // A real newer owner of the same target is valid;
                                        // old mixed history must neither reject nor clear it.
                                        let later_target=c.prepare_active_upload(&serial,route,next,barcode,&ActiveUploadSpec {
                                            pool_id:pool.id,path:shared[0].ltfs_path().unwrap().into_bytes(),operation_id:Uuid::new_v4(),expected_version:Some(1),size:new_body.len() as u64,digest:ContentDigest::Sha256(Sha256::digest(&new_body).into())
                                        }).await.unwrap();
                                        assert_eq!(c.reserve_active_file(&later_target).await.unwrap(),PublishOutcome::Registered);
                                        assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap(),settled);
                                        assert_eq!(c.active_file_attempt(&later_target.request(),route).await.unwrap(),Some(later_target.clone()));
                                        c.cancel_active_file_reservation(&later_target).await.unwrap();
                                        let mut append=LtfsVolume::mount(&device).unwrap();
                                        append.set_reservation_guard(Some(key));
                                        let start=append.body_append_start().unwrap();
                                        assert_eq!(start.block,eod);
                                        let admission=crate::managed_catalog::BodyAppendAdmission::new_deferred_frontier_group(route,Uuid::new_v4(),&start,&follow).unwrap();
                                        c.reserve_active_deferred_group(std::slice::from_ref(&admission)).await.unwrap();
                                        let previous=append.staged_index().clone();
                                        let mut reader=crate::managed_catalog::DeferredUploadDigests::new(new_body.as_slice(),new_body.len() as u64,follow.expected_digest).unwrap();
                                        c.append_group_member(&mut append,std::slice::from_ref(&admission),&mut reader,None,8).unwrap();
                                        let digest=reader.finish().unwrap();
                                        let path=follow.ltfs_path().unwrap();
                                        let prepared=crate::managed_catalog::prepare_active_file(&append,&path,&follow).unwrap();
                                        let written=admission.require_written(&append,&path,&prepared.receipt).unwrap();
                                        let member=crate::managed_catalog::PreparedDeferredMember::capture(written,&append,&previous,digest).unwrap();
                                        c.register_deferred_group_with_manifest(&mut append,&[member],DeferredManifestFormat::Frontier).await.unwrap();
                                        assert_eq!(c.publish_deferred_group(&follow).await.unwrap(),vec![PublishOutcome::Applied(1)]);
                                        drop(append);
                                        let later=Box::pin(c.checkpoint_published_deferred_body(&follow,route,next,key,&device)).await.unwrap();
                                        assert_eq!(later.generation,settled.generation+1);
                                        assert_eq!(Box::pin(c.checkpoint_mixed_group(&packed,route,next,key,&device)).await.unwrap(),settled);
                                        let current=LtfsVolume::mount(&device).unwrap();
                                        let mut read=Vec::new();
                                        current.read_file_to_writer(&path,&mut read).unwrap();
                                        assert_eq!(read,new_body);
                                        for (member,expected) in intents.iter().zip(&sources).chain(shared.iter().zip(&bodies)) {
                                            let mut bytes=Vec::new();
                                            current.read_file_to_writer(&member.ltfs_path().unwrap(),&mut bytes).unwrap();
                                            assert_eq!(&bytes,expected);
                                        }
                                    }
                                    std::fs::remove_dir_all(root).unwrap();
                                    return;
                                }
                                let prepared = Box::pin(c.prepare_mixed_checkpoint(&packed, route, next, key, &device)).await.unwrap();
                                assert_eq!(prepared.base, base);
                                assert_eq!(prepared.dp.generation, base.generation + 1);
                                assert_eq!(prepared.body_end, packed.plan().end_block());
                                assert_eq!(prepared.dp.location.start_block, packed.plan().end_block()+1);
                                assert!(prepared.updates_ip());
                                assert_eq!(library.cartridge(barcode).unwrap().partitions[0].objects, original.partitions[0].objects);
                                assert_eq!(library.cartridge(barcode).unwrap().partitions[1].objects, original.partitions[1].objects);
                                assert!(!device.command_log()[before..].iter().any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE)));
                                assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                                for member in intents.iter().chain(&shared) {
                                    assert_eq!(c.active_upload_result(&member.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                                    assert_eq!(c.active_file_attempt(&member.request(), route).await.unwrap(), Some(member.clone()));
                                }
                                std::fs::remove_dir_all(root).unwrap();
                                return;
                            }
                            Box::pin(crate::daemon::drive::fixture_http_paged_read(
                                crate::daemon::executor::DeviceCatalog {
                                    catalog: std::sync::Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap()),
                                    serial: serial.clone(),
                                    route,
                                    storage: Default::default(),
                                },
                                owner,
                                epoch,
                                pool.id,
                                crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
                                library,
                                0,
                                &shared[1].ltfs_path().unwrap(),
                                &bodies[1],
                                Some((100 * 1024 - 1, 100 * 1024 + 1)),
                                None,
                            )).await;
                        }
                        std::fs::remove_dir_all(root).unwrap();
                        return;
                    }
                    let writer_key = [PREFIX, b"drive-write-owner/1/", namespace.as_bytes(), volume_id.as_bytes()].concat();
                    let remaining = || async {
                        let tr = c.db.create_trx().unwrap();
                        let writer: serde_json::Value = serde_json::from_slice(&tr.get(&writer_key, false).await.unwrap().unwrap()).unwrap();
                        writer["space"]["remaining"].as_u64().unwrap()
                    };
                    let before_space = remaining().await;
                    let commands = device.command_log();
                    let original_guard = volume.guarded_execution();
                    device.fixture_set_execution_guard(None);
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                    device.fixture_set_execution_guard(original_guard);
                    c.fixture_toggle_deferred_digest_page(&intents[0]).await.unwrap();
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                    c.fixture_toggle_deferred_digest_page(&intents[0]).await.unwrap();
                    let payload = [0x44];
                    let mut too_many = shared.clone();
                    while intents.len() + too_many.len() <= crate::managed_catalog::MAX_DEFERRED_GROUP_FILES {
                        too_many.push(c.prepare_active_upload(&serial, route, epoch, barcode, &ActiveUploadSpec {
                            pool_id: pool.id, path: format!("/mixed-over-budget-{}", too_many.len()).into_bytes(),
                            operation_id: Uuid::new_v4(), expected_version: None, size: 1,
                            digest: ContentDigest::Sha256(Sha256::digest(payload).into()),
                        }).await.unwrap());
                    }
                    let large = SharedRecordPlan::new(route, Uuid::new_v4(), &start, &too_many, SharedTail::ZeroPadded).unwrap();
                    let large_budget = large.storage_bytes();
                    let large = PackedSharedRecords::fill(large, bodies.iter().map(Vec::as_slice).chain(std::iter::repeat_n(payload.as_slice(), too_many.len() - bodies.len())), large_budget).unwrap();
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &large).await.is_err());
                    assert_eq!(remaining().await, before_space);
                    for intent in &too_many {
                        assert!(c.active_file_attempt(&intent.request(), route).await.unwrap().is_none());
                    }
                    // Candidate preflight read the old committed count.
                    // Both groups must fit the current pool policy atomically.
                    let pool_key = crate::managed_catalog::control::pool_key(namespace, pool.id);
                    let tr = c.db.create_trx().unwrap();
                    let saved_pool = tr.get(&pool_key, false).await.unwrap().unwrap().to_vec();
                    let mut limited_pool = crate::managed_catalog::control::decode_pool(pool.id, &saved_pool).unwrap();
                    let exact_limit = active_volume::file_count_at(&tr, &serial, volume_id).await.unwrap() + (intents.len() + shared.len()) as u64;
                    limited_pool.file_limit = exact_limit - 1;
                    tr.set(&pool_key, &crate::managed_catalog::control::encode_pool(&limited_pool));
                    tr.commit().await.unwrap();
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                    assert_eq!(remaining().await, before_space);
                    let tr = c.db.create_trx().unwrap();
                    limited_pool.file_limit = exact_limit;
                    tr.set(&pool_key, &crate::managed_catalog::control::encode_pool(&limited_pool));
                    tr.commit().await.unwrap();
                    c.reserve_mixed_shared_records(&volume, &prior, &packed).await.unwrap();
                    // Lowering the limit cannot strand the exact unissued original.
                    let tr = c.db.create_trx().unwrap();
                    limited_pool.file_limit = exact_limit - 1;
                    tr.set(&pool_key, &crate::managed_catalog::control::encode_pool(&limited_pool));
                    tr.commit().await.unwrap();
                    c.reserve_mixed_shared_records(&volume, &prior, &packed).await.unwrap();
                    assert_eq!(device.command_log(), commands);
                    assert_eq!(remaining().await, before_space - (1 << 20));
                    for intent in &shared {
                        assert_eq!(c.active_file_attempt(&intent.request(), route).await.unwrap(), Some(intent.clone()));
                    }
                    let changed_plan = SharedRecordPlan::new(route, packed.plan().group(), &start, &shared, SharedTail::Short).unwrap();
                    let changed_budget = changed_plan.storage_bytes();
                    let changed = PackedSharedRecords::fill(changed_plan, bodies.iter().map(Vec::as_slice), changed_budget).unwrap();
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &changed).await.is_err());
                    assert!(c.cancel_mixed_shared_records(&intents[0], &changed).await.is_err());
                    let mixed = c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap();
                    assert_ne!(mixed, original);
                    assert_eq!(c.fixture_group_frontier(&intents[0]).await.unwrap(), history);
                    assert!(c.published_deferred_group(&intents[0], route, epoch, reservation).await.is_err());
                    assert!(c.pending_deferred_body(&serial, route, epoch, volume_id, reservation).await.is_err());
                    assert!(c.pending_deferred_shared_records(&serial, route, epoch, volume_id, reservation).await.is_err());
                    assert!(c.reserve_deferred_shared_records(&mut volume, &packed).await.is_err());
                    assert!(c.cancel_deferred_shared_records(&packed).await.is_err());
                    for intent in &shared {
                        assert!(c.cancel_active_file_reservation(intent).await.is_err());
                    }
                    assert!(c.begin_shared_execution(&packed).await.is_err());
                    assert!(c.fixture_deferred_shared_lose_issue_reply(&volume, &packed).await.is_err());
                    let next = new_group(route, Uuid::new_v4(), &start, &too_many[2]).unwrap();
                    assert!(c.reserve_active_deferred_group(std::slice::from_ref(&next)).await.is_err());
                    assert!(Box::pin(c.checkpoint_published_deferred_body(&intents[0], route, epoch, reservation, &device)).await.is_err());
                    // Either surviving exclusion must stop ordinary recovery.
                    let mut pending_key = key(BODY_LAYOUT_KIND);
                    pending_key.extend_from_slice(namespace.as_bytes());
                    pending_key.push(10);
                    pending_key.extend_from_slice(volume_id.as_bytes());
                    pending_key.extend_from_slice(packed.plan().group().as_bytes());
                    let tr = c.db.create_trx().unwrap();
                    let pending_value = tr.get(&pending_key, false).await.unwrap().unwrap().to_vec();
                    tr.clear(&pending_key);
                    tr.commit().await.unwrap();
                    assert!(c.fixture_validate_group_manifest(&intents[0]).await.is_err());
                    assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&pending_key, &pending_value);
                    tr.clear(&mixed.0);
                    tr.commit().await.unwrap();
                    assert!(c.pending_deferred_body(&serial, route, epoch, volume_id, reservation).await.is_err());
                    assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&mixed.0, &mixed.1);
                    tr.commit().await.unwrap();
                    // Canonically changed Q permit with an identical intent.
                    for intent in [&intents[0], &shared[0]] {
                        let q = [requests::epoch_prefix(b'0', namespace, intent.request_epoch), intent.operation_id.as_bytes().to_vec()].concat();
                        let tr = c.db.create_trx().unwrap();
                        let saved = tr.get(&q, false).await.unwrap().unwrap().to_vec();
                        let (_, permit) = crate::managed_catalog::reservation::decode(&saved, namespace, intent.request_epoch, intent.operation_id).unwrap();
                        let replacement = crate::managed_catalog::reservation::encode(intent, (permit + 1) % 64);
                        tr.set(&q, &replacement);
                        tr.commit().await.unwrap();
                        assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                        assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&q, &saved);
                        tr.commit().await.unwrap();
                    }
                    // A lost writer row removes authority even though every
                    // original member and physical witness is still available.
                    let tr = c.db.create_trx().unwrap();
                    let saved_writer = tr.get(&writer_key, false).await.unwrap().unwrap().to_vec();
                    tr.clear(&writer_key);
                    tr.commit().await.unwrap();
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                    assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&writer_key, &saved_writer);
                    tr.commit().await.unwrap();
                    // Unknown issue is incompatible with exact unissued rollback.
                    let issued = [PREFIX, b"shared-deferred/1/issued/", namespace.as_bytes(), volume_id.as_bytes(), packed.plan().group().as_bytes()].concat();
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&issued, b"unknown");
                    tr.commit().await.unwrap();
                    assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&issued);
                    tr.commit().await.unwrap();
                    assert_eq!(c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap(), mixed);
                    assert_eq!(remaining().await, before_space - (1 << 20));
                    c.cancel_mixed_shared_records(&intents[0], &packed).await.unwrap();
                    c.cancel_mixed_shared_records(&intents[0], &packed).await.unwrap();
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&issued, b"unknown");
                    tr.commit().await.unwrap();
                    assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&issued);
                    tr.commit().await.unwrap();
                    // A cancellation receipt cannot hide its resurrected
                    // original exclusion or a surviving original claim.
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&mixed.0, &mixed.1);
                    tr.commit().await.unwrap();
                    assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&original.0, &original.1);
                    tr.commit().await.unwrap();
                    let member = &shared[0];
                    let claim = [member.request_epoch.to_be_bytes().as_slice(), member.operation_id.as_bytes()].concat();
                    let reverse = [crate::managed_catalog::reservation::volume_prefix(volume_id, member.volume_generation), claim.clone()].concat();
                    let upgraded = [crate::managed_catalog::reservation::upgraded_prefix(volume_id, member.volume_generation), claim.clone()].concat();
                    let admission = [pending_key[..pending_key.len() - 16].to_vec(), claim.clone()].concat();
                    let publication = [key(BODY_LAYOUT_KIND), namespace.as_bytes().to_vec(), vec![14], volume_id.as_bytes().to_vec(), claim.clone()].concat();
                    let receipt = upload_receipts::record_key(namespace, member.request_epoch, member.operation_id);
                    for (key, value) in [
                        (crate::managed_catalog::reservation::path_key_for(namespace, member.parent, &member.name), claim.clone()),
                        (crate::managed_catalog::reservation::file_key_for(namespace, member.file_id), claim),
                        (reverse, namespace.as_bytes().to_vec()),
                        (upgraded, b"unknown".to_vec()),
                        (admission, b"unknown".to_vec()),
                        (publication, b"unknown".to_vec()),
                        (receipt, b"unknown".to_vec()),
                    ] {
                        let tr = c.db.create_trx().unwrap();
                        tr.set(&key, &value);
                        tr.commit().await.unwrap();
                        assert!(c.cancel_mixed_shared_records(&intents[0], &packed).await.is_err());
                        let tr = c.db.create_trx().unwrap();
                        assert_eq!(tr.get(&key, false).await.unwrap().unwrap().as_ref(), value.as_slice());
                        tr.clear(&key);
                        tr.commit().await.unwrap();
                    }
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&pool_key, &saved_pool);
                    tr.commit().await.unwrap();
                    // A later different shared original may reuse the same
                    // logical paths. The old cancellation replay is read-only.
                    let mut later_members = Vec::new();
                    for (member, body) in shared.iter().zip(&bodies) {
                        later_members.push(c.prepare_active_upload(&serial, route, epoch, barcode, &ActiveUploadSpec {
                            pool_id: pool.id, path: member.ltfs_path().unwrap().into_bytes(),
                            operation_id: Uuid::new_v4(), expected_version: None, size: body.len() as u64,
                            digest: ContentDigest::Sha256(Sha256::digest(body).into()),
                        }).await.unwrap());
                    }
                    let later = SharedRecordPlan::new(route, Uuid::new_v4(), &start, &later_members, SharedTail::ZeroPadded).unwrap();
                    let later_budget = later.storage_bytes();
                    let later = PackedSharedRecords::fill(later, bodies.iter().map(Vec::as_slice), later_budget).unwrap();
                    c.reserve_mixed_shared_records(&volume, &prior, &later).await.unwrap();
                    let later_live = c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap();
                    assert_ne!(later_live, mixed);
                    c.cancel_mixed_shared_records(&intents[0], &packed).await.unwrap();
                    assert_eq!(c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap(), later_live);
                    assert_eq!(remaining().await, before_space - (1 << 20));
                    for member in &later_members {
                        assert_eq!(c.active_file_attempt(&member.request(), route).await.unwrap(), Some(member.clone()));
                    }
                    c.cancel_mixed_shared_records(&intents[0], &later).await.unwrap();
                    assert_eq!(remaining().await, before_space);
                    for intent in &shared {
                        assert!(c.active_file_attempt(&intent.request(), route).await.unwrap().is_none());
                    }
                    assert_eq!(c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap(), original);
                    assert_eq!(c.fixture_group_frontier(&intents[0]).await.unwrap(), history);
                    assert!(c.published_deferred_group(&intents[0], route, epoch, reservation).await.is_ok());
                    assert!(c.reserve_mixed_shared_records(&volume, &prior, &packed).await.is_err());
                    assert_eq!(device.command_log(), commands);
                    drop(volume);
                    let next_index = Box::pin(c.checkpoint_published_deferred_body(&intents[0], route, epoch, reservation, &device)).await.unwrap();
                    assert_eq!(next_index.generation, base.generation + 1);
                    assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), next_index);
                    c.cancel_mixed_shared_records(&intents[0], &packed).await.unwrap();
                    for intent in &intents {
                        assert!(c.active_upload_result(&intent.request(), route).await.unwrap().is_some());
                    }
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                if case == BodyCase::CommonHot {
                    c.fixture_toggle_deferred_digest_page(&intents[0])
                        .await
                        .unwrap();
                    assert!(
                        c.published_deferred_group(&intents[0], route, epoch, reservation)
                            .await
                            .is_err()
                    );
                    c.fixture_toggle_deferred_digest_page(&intents[0])
                        .await
                        .unwrap();
                }
                if case == BodyCase::CommonInterrupted {
                    for sequence in 0..2 {
                        let prior = c.published_deferred_group(&intents[0], route, epoch, reservation).await.unwrap();
                        let start = volume.next_deferred_body_start(&prior).unwrap();
                        let payload = vec![0x9c; if sequence == 0 { 0 } else { 150 << 10 }];
                        let spec = ActiveUploadSpec {
                            pool_id: pool.id, path: format!("/prior-group-{sequence}").into_bytes(),
                            operation_id: Uuid::new_v4(), expected_version: None, size: payload.len() as u64,
                            digest: ContentDigest::Sha256(Sha256::digest(&payload).into()),
                        };
                        let intent = c.prepare_active_upload(&serial, route, epoch, barcode, &spec).await.unwrap();
                        let admission = crate::managed_catalog::BodyAppendAdmission::new_ordered_deferred_group(route, Uuid::new_v4(), &start, &intent, intents.len(), true).unwrap();
                        c.reserve_active_deferred_group(std::slice::from_ref(&admission)).await.unwrap();
                        volume.begin_next_deferred_group(&prior).unwrap();
                        let previous = volume.staged_index().clone();
                        let mut reader = crate::managed_catalog::DeferredUploadDigests::new(&payload[..], spec.size, spec.digest).unwrap();
                        c.append_group_member(&mut volume, std::slice::from_ref(&admission), &mut reader, None, 8).unwrap();
                        let digests = reader.finish().unwrap();
                        let path = intent.ltfs_path().unwrap();
                        let prepared = crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
                        let written = admission.require_written(&volume, &path, &prepared.receipt).unwrap();
                        let member = crate::managed_catalog::PreparedDeferredMember::capture(written, &volume, &previous, digests).unwrap();
                        c.register_deferred_group_with_manifest(&mut volume, &[member], DeferredManifestFormat::Frontier).await.unwrap();
                        assert_eq!(c.publish_deferred_group(&intent).await.unwrap(), vec![PublishOutcome::Applied(1)]);
                        intents.push(intent);
                        sources.push(payload);
                    }
                }
                let member_count = intents.len();
                let prior = c
                    .published_deferred_group(&intents[0], route, epoch, reservation)
                    .await
                    .unwrap();
                let session = volume.into_deferred_session().unwrap();
                let mut volume = session.resume(&device, reservation).unwrap();
                let next_start = volume.next_deferred_body_start(&prior).unwrap();
                let block = crate::tape::commands::BATCH_RECORD_BYTES;
                let payload = vec![0x99; if case == BodyCase::CommonInterrupted { 4 * block } else { block }];
                let spec = ActiveUploadSpec {
                    pool_id: pool.id,
                    path: b"/next-original-group".to_vec(),
                    operation_id: Uuid::new_v4(),
                    expected_version: None,
                    size: payload.len() as u64,
                    digest: ContentDigest::Sha256(Sha256::digest(&payload).into()),
                };
                let next = c
                    .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                    .await
                    .unwrap();
                let second = if case == BodyCase::CommonInterrupted {
                    crate::managed_catalog::BodyAppendAdmission::new_ordered_deferred_group(route, Uuid::new_v4(), &next_start, &next, intents.len(), true)
                } else { new_group(route, Uuid::new_v4(), &next_start, &next) }.unwrap();
                if case == BodyCase::CommonHot {
                    c.fixture_toggle_deferred_digest_page(&intents[0])
                        .await
                        .unwrap();
                    assert!(
                        c.reserve_active_deferred_group(std::slice::from_ref(&second))
                            .await
                            .is_err()
                    );
                    assert!(
                        c.active_file_attempt(&next.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    c.fixture_toggle_deferred_digest_page(&intents[0])
                        .await
                        .unwrap();
                }
                c.reserve_active_deferred_group(std::slice::from_ref(&second))
                    .await
                    .unwrap();
                let commands = device.command_log();
                assert!(
                    Box::pin(c.checkpoint_continuous_deferred_body(
                        &intents[0],
                        route,
                        epoch,
                        reservation,
                        &mut volume,
                    ))
                    .await
                    .is_err()
                );
                assert_eq!(device.command_log(), commands);
                volume.begin_next_deferred_group(&prior).unwrap();
                let second_commands = device.command_log().len();
                let previous = volume.staged_index().clone();
                let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
                    &payload[..],
                    spec.size,
                    spec.digest,
                )
                .unwrap();
                if case == BodyCase::CommonInterrupted {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    device.inject(Fault {
                        opcode: opcode::WRITE_6,
                        action: FaultAction::HostError(0x03),
                        after: 2,
                        remaining: 1,
                    });
                    assert!(c.append_group_member(
                        &mut volume, std::slice::from_ref(&second), &mut reader, None, 0,
                    ).is_err());
                    drop(volume);
                    let expected_end = next_start.block + 2;
                    // Model a crash with both observed records surviving,
                    // while the second original group has no body barrier.
                    library.with_cartridge_mut(barcode, |tape| {
                        let dp = &mut tape.partitions[1];
                        assert_eq!(dp.objects.len() as u64, expected_end);
                        dp.flushed = dp.objects.len();
                    });
                    library.reset_drive(0);
                    owner.claim.round += 1;
                    let tr = c.db.create_trx().unwrap();
                    store(&tr, &owner_key(namespace, &serial, &drive), Record {
                        claim: owner.claim,
                        phase: Phase::Reading { volume: volume_id },
                        densities: 1,
                        write_densities: 1,
                        write_after_unix_ms: None,
                        recall_mount: None,
                        identity_wait: false,
                    }).unwrap();
                    tr.commit().await.unwrap();
                    let key = owner.claim.reservation();
                    device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                    fence(&device, key).unwrap();
                    let takeover = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                    assert_eq!(c.pending_deferred_body(&serial, route, takeover, volume_id, key).await.unwrap(), Some(intents[0].clone()));
                    let before = device.command_log().len();
                    assert!(Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0], route, epoch, reservation, &device,
                    )).await.is_err());
                    assert_eq!(device.command_log().len(), before);
                    let before = device.command_log().len();
                    let original = library.cartridge(barcode).unwrap().partitions[1].objects.clone();
                    for leader in [&intents[0], &next] {
                        let error = Box::pin(c.checkpoint_published_deferred_body(
                            leader, route, takeover, key, &device,
                        )).await.unwrap_err();
                        let crate::error::TapeError::RecoveryRestricted { reason } = error else { panic!("{error:?}"); };
                        assert!(reason.contains(&format!("此前已发布正文完整成员摘要匹配 {member_count}/{member_count}")), "{reason}");
                        assert!(reason.contains(&format!("后续原组 EOD={expected_end}")), "{reason}");
                        assert!(reason.contains(&format!("分段证明匹配 {} 字节", 2 * block)), "{reason}");
                    }
                    assert!(device.command_log()[before..].contains(&opcode::READ_6));
                    assert_eq!(library.cartridge(barcode).unwrap().partitions[1].objects, original);
                    // A valid following-group prefix cannot hide corruption in
                    // the already published original physical range.
                    for corrupt_block in [eod, next_start.block] {
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) = &mut tape.partitions[1].objects[corrupt_block as usize] else { panic!("missing body record"); };
                            bytes[1] ^= 1;
                        });
                        let error = Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0], route, takeover, key, &device,
                        )).await.unwrap_err();
                        assert!(matches!(error, crate::error::TapeError::ReadIntegrity(_)), "{error:?}");
                        library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) = &mut tape.partitions[1].objects[corrupt_block as usize] else { panic!("missing body record"); };
                            bytes[1] ^= 1;
                        });
                    }
                    for intent in intents.iter().chain(std::iter::once(&next)) {
                        assert!(c.active_file_attempt(&intent.request(), route).await.unwrap().is_some());
                    }
                    for intent in &intents {
                        assert_eq!(c.active_upload_result(&intent.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                    }
                    assert_eq!(c.active_upload_result(&next.request(), route).await.unwrap(), None);
                    assert_eq!(c.observed_active_volume_index(&serial, volume_id).await.unwrap(), base.into());
                    let commands = device.command_log();
                    assert!(!commands[before..].contains(&opcode::WRITE_6));
                    assert!(!commands[before..].contains(&opcode::WRITE_FILEMARKS_6));
                    // The open later original has no publication. Earlier
                    // versions still resolve their original FDB layouts and
                    // can be read without settling or rewriting that tail.
                    let mounted = LtfsVolume::mount(&device).unwrap();
                    for (intent, expected) in intents.iter().zip(&sources) {
                        let path = intent.ltfs_path().unwrap();
                        let catalog_path = pool_catalog_path(pool.id, path.as_bytes()).unwrap();
                        let source = Box::pin(c.resolve_active_read_source_for_drive(
                            &serial, &catalog_path, route, &owner,
                        )).await.unwrap().unwrap();
                        let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
                        c.require_current_read_copy(&serial, route, &owner, source.layout_binding().unwrap()).await.unwrap();
                        let mut actual = Vec::new();
                        crate::ltfs::volume::read_extent_plan_to_writer(
                            &device, mounted.label(), &path, intent.expected_size,
                            layout.extents().iter().cloned().map(Ok), &mut actual,
                        ).unwrap();
                        assert_eq!(&actual, expected);
                    }
                    let commands = device.command_log();
                    assert!(!commands[before..].contains(&opcode::WRITE_6));
                    assert!(!commands[before..].contains(&opcode::WRITE_FILEMARKS_6));
                    assert_eq!(library.cartridge(barcode).unwrap().partitions[1].objects, original);
                    std::fs::remove_dir_all(root).unwrap();
                    return;
                }
                c.append_group_member(
                    &mut volume,
                    std::slice::from_ref(&second),
                    &mut reader,
                    None,
                    8,
                )
                .unwrap();
                let digests = reader.finish().unwrap();
                let path = next.ltfs_path().unwrap();
                let prepared =
                    crate::managed_catalog::prepare_active_file(&volume, &path, &next).unwrap();
                let written = second
                    .require_written(&volume, &path, &prepared.receipt)
                    .unwrap();
                let member = crate::managed_catalog::PreparedDeferredMember::capture(
                    written, &volume, &previous, digests,
                )
                .unwrap();
                c.register_deferred_group_with_manifest(
                    &mut volume,
                    &[member],
                    DeferredManifestFormat::Frontier,
                )
                .await
                .unwrap();
                assert_eq!(
                    device.command_log()[second_commands..].iter()
                        .filter(|&&opcode| opcode == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                        .count(),
                    1
                );
                if case != BodyCase::CommonCold {
                    assert_eq!(
                        c.publish_deferred_group(&next).await.unwrap(),
                        vec![PublishOutcome::Applied(1)]
                    );
                }
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    base.into()
                );
                if case == BodyCase::CommonHot {
                    // Neither a third original group nor an altered prior proof
                    // can be hidden by a valid final group's working view.
                    let third = ActiveUploadSpec {
                        path: b"/third-original-group".to_vec(),
                        operation_id: Uuid::new_v4(),
                        ..spec.clone()
                    };
                    let third_intent = c
                        .prepare_active_upload(&serial, route, epoch, barcode, &third)
                        .await
                        .unwrap();
                    let third_start = crate::ltfs::volume::BodyBatchStart {
                        block: second.end_block(),
                        ..next_start
                    };
                    let third_admission =
                        new_group(route, Uuid::new_v4(), &third_start, &third_intent).unwrap();
                    assert!(
                        c.reserve_active_deferred_group(&[third_admission])
                            .await
                            .is_err()
                    );
                    c.fixture_toggle_deferred_digest_page(&intents[0])
                        .await
                        .unwrap();
                    let commands = device.command_log();
                    assert!(
                        Box::pin(c.checkpoint_continuous_deferred_body(
                            &next,
                            route,
                            epoch,
                            reservation,
                            &mut volume,
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log(), commands);
                    c.fixture_toggle_deferred_digest_page(&intents[0])
                        .await
                        .unwrap();
                }
                let settled = if matches!(case, BodyCase::CommonHot | BodyCase::CommonDpFull) {
                    let before = device.command_log().len();
                    let old_ip = library.cartridge(barcode).unwrap().partitions[0].objects.clone();
                    let result = Box::pin(c.checkpoint_continuous_deferred_body_policy(
                        &next,
                        route,
                        epoch,
                        reservation,
                        &mut volume,
                        true,
                    ))
                    .await
                    .unwrap()
                    .0;
                    assert!(
                        !device.command_log()[before..].contains(&crate::scsi::cdb::opcode::READ_6)
                    );
                    assert_eq!(result.incremental, case == BodyCase::CommonHot);
                    assert_eq!(library.cartridge(barcode).unwrap().partitions[0].objects, old_ip);
                    drop(volume);
                    result
                } else {
                    drop(volume);
                    library.power_cut();
                    fence(&device, reservation).unwrap();
                    if case == BodyCase::CommonLostReply {
                        device.inject(crate::scsi::onboarding_test_fixture::Fault {
                            opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                            action:
                                crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                                    sense_key: 6,
                                    asc: 0x29,
                                    ascq: 0,
                                },
                            after: 0,
                            remaining: 1,
                        });
                        assert!(
                            Box::pin(c.checkpoint_published_deferred_body(
                                &next,
                                route,
                                epoch,
                                reservation,
                                &device,
                            ))
                            .await
                            .is_err()
                        );
                        assert_eq!(
                            c.observed_active_volume_index(&serial, volume_id)
                                .await
                                .unwrap(),
                            base.into()
                        );
                        for intent in intents.iter().chain(std::iter::once(&next)) {
                            assert!(
                                c.active_file_attempt(&intent.request(), route)
                                    .await
                                    .unwrap()
                                    .is_some()
                            );
                        }
                    }
                    let original = library.cartridge(barcode).unwrap();
                    let result = Box::pin(c.checkpoint_published_deferred_body(
                        &intents[0],
                        route,
                        epoch,
                        reservation,
                        &device,
                    ))
                    .await
                    .unwrap();
                    let actual = library.cartridge(barcode).unwrap();
                    assert_eq!(
                        actual.partitions[1].objects[..original.partitions[1].objects.len()],
                        original.partitions[1].objects
                    );
                    if case == BodyCase::CommonLostReply {
                        assert_eq!(actual.partitions[1].objects, original.partitions[1].objects);
                    }
                    result
                };
                assert_eq!(settled.generation, base.generation + 1);
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    settled
                );
                assert_eq!(
                    c.active_volume_file_count(&serial, route, epoch, volume_id)
                        .await
                        .unwrap(),
                    member_count as u64 + 1
                );
                let dp = library.cartridge(barcode).unwrap().partitions[1]
                    .objects
                    .clone();
                for intent in intents.iter().chain(std::iter::once(&next)) {
                    assert!(
                        c.active_file_attempt(&intent.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    assert_eq!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    assert!(
                        matches!(c.active_upload_receipt(&intent.request(), route, 1 << 20).await.unwrap(),
                        crate::managed_catalog::UploadReceiptOutcome::Committed(original) if original.version == 1)
                    );
                }
                for (leader, count) in [(&intents[0], member_count), (&next, 1)] {
                    assert_eq!(
                        c.publish_deferred_group(leader).await.unwrap(),
                        vec![PublishOutcome::AlreadyApplied(1); count],
                    );
                    assert_eq!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            leader,
                            route,
                            epoch,
                            reservation,
                            &device,
                        ))
                        .await
                        .unwrap(),
                        settled
                    );
                    assert_eq!(
                        library.cartridge(barcode).unwrap().partitions[1].objects,
                        dp
                    );
                }
                assert!(
                    c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                        .await
                        .unwrap()
                        .is_none()
                );
                if case == BodyCase::CommonHot {
                    use crate::scsi::cdb::opcode;
                    device.start_timing(std::time::Instant::now());
                    let full = Box::pin(c.checkpoint_deferred_ip_maintenance(
                        &serial, route, epoch, volume_id, reservation, &device,
                    )).await.unwrap().unwrap();
                    assert_eq!(full.generation, settled.generation + 1);
                    assert!(!full.incremental);
                    let trace = device.finish_timing();
                    let mut partition = None;
                    let mut writes = [None; 2];
                    let mut reads = [Vec::new(), Vec::new()];
                    for command in &trace {
                        match command.cdb[0] {
                            opcode::LOCATE_16 => partition = Some(command.cdb[3] as usize),
                            opcode::WRITE_6 => {
                                writes[partition.unwrap()] = Some(command.requested_bytes);
                                reads.iter_mut().for_each(Vec::clear);
                            }
                            opcode::READ_6 if writes.iter().all(Option::is_some) => {
                                // Filemarks and short variable records both return CHECK
                                // CONDITION. The strict reader validated their sense above.
                                reads[partition.unwrap()].push(command.transferred_bytes.unwrap());
                            }
                            _ => {}
                        }
                    }
                    for (records, written) in reads.iter().zip(writes) {
                        assert_eq!(records, &[0, written.unwrap(), 0]);
                    }
                }
                if case == BodyCase::CommonDpFull {
                    let tr = c.db.create_trx().unwrap();
                    assert_eq!(active_volume::deferred_ip_debt_at(&tr, volume_id).await.unwrap(), Some(settled));
                    assert!(volume_write_binding::require_settled_eviction(&tr, &serial, volume_id, settled).await.is_err());
                    drop(tr);
                    let caught_up = Box::pin(c.checkpoint_deferred_ip_maintenance(&serial, route, epoch, volume_id, reservation, &device)).await.unwrap().unwrap();
                    assert_eq!(caught_up, settled);
                    assert_eq!(library.cartridge(barcode).unwrap().partitions[1].objects, dp);
                    let tr = c.db.create_trx().unwrap();
                    assert!(active_volume::deferred_ip_debt_at(&tr, volume_id).await.unwrap().is_none());
                    volume_write_binding::require_settled_eviction(&tr, &serial, volume_id, settled).await.unwrap();
                    drop(tr);
                    for intent in intents.iter().chain(std::iter::once(&next)) {
                        assert_eq!(c.active_upload_result(&intent.request(), route).await.unwrap(), Some(PublishOutcome::AlreadyApplied(1)));
                    }
                }
                let mounted = LtfsVolume::mount(&device).unwrap();
                for (intent, source) in intents
                    .iter()
                    .zip(&sources)
                    .chain(std::iter::once((&next, &payload)))
                {
                    let mut actual = Vec::new();
                    mounted
                        .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut actual)
                        .unwrap();
                    assert_eq!(&actual, source);
                }
                std::fs::remove_dir_all(root).unwrap();
                }).await;
                continue;
            }
            let settled = if hot {
                let conflict = child_key(namespace, intents[1].parent, &intents[1].name);
                let tr = c.db.create_trx().unwrap();
                tr.set(&conflict, Uuid::new_v4().as_bytes());
                tr.commit().await.unwrap();
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                assert!(
                    c.active_upload_result(&intents[0].request(), route)
                        .await
                        .unwrap()
                        .is_none()
                );
                let tr = c.db.create_trx().unwrap();
                tr.clear(&conflict);
                tr.commit().await.unwrap();
                let before_publication = device.command_log();
                assert_eq!(
                    c.publish_deferred_group(&intents[0]).await.unwrap(),
                    vec![PublishOutcome::Applied(1); member_count]
                );
                if case == BodyCase::Frontier {
                    let mut next = intents[0].clone();
                    next.file_id = Uuid::new_v4();
                    next.operation_id = Uuid::new_v4();
                    next.name = b"next-original-group".to_vec();
                    let next_start = crate::ltfs::volume::BodyBatchStart {
                        block: volume.append_position(),
                        ..start.clone()
                    };
                    let next_admission =
                        new_group(route, Uuid::new_v4(), &next_start, &next).unwrap();
                    assert!(
                        c.reserve_active_deferred_group(&[next_admission])
                            .await
                            .is_err()
                    );
                    assert!(
                        c.active_file_attempt(&next.request(), route)
                            .await
                            .unwrap()
                            .is_none()
                    );
                    let (key, value) = c.fixture_live_frontier(&intents[0]).await.unwrap().unwrap();
                    let tr = c.db.create_trx().unwrap();
                    tr.clear(&key);
                    tr.commit().await.unwrap();
                    assert!(
                        c.active_upload_result(&intents[0].request(), route)
                            .await
                            .is_err()
                    );
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    assert!(
                        Box::pin(c.checkpoint_continuous_deferred_body(
                            &intents[0],
                            route,
                            epoch,
                            reservation,
                            &mut volume
                        ))
                        .await
                        .is_err()
                    );
                    assert!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intents[0],
                            route,
                            epoch,
                            reservation,
                            &device
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log(), before_publication);
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&key, &value);
                    tr.commit().await.unwrap();
                    assert_eq!(
                        c.publish_deferred_group(&intents[0]).await.unwrap(),
                        vec![PublishOutcome::AlreadyApplied(1); member_count]
                    );
                }
                if matches!(
                    case,
                    BodyCase::PagedManifest | BodyCase::ExpandedPagedManifest
                ) {
                    let rows = c.fixture_paged_group_rows(&intents[0]).await.unwrap();
                    let tr = c.db.create_trx().unwrap();
                    for (key, _) in &rows {
                        tr.clear(key);
                    }
                    tr.commit().await.unwrap();
                    assert!(
                        c.active_upload_result(&intents[0].request(), route)
                            .await
                            .is_err()
                    );
                    assert!(
                        c.active_upload_receipt(&intents[0].request(), route, 1 << 20)
                            .await
                            .is_err()
                    );
                    assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                    let tr = c.db.create_trx().unwrap();
                    for (key, value) in &rows {
                        tr.set(key, value);
                    }
                    tr.commit().await.unwrap();
                    assert_eq!(
                        c.publish_deferred_group(&intents[0]).await.unwrap(),
                        vec![PublishOutcome::AlreadyApplied(1); member_count]
                    );
                    assert_eq!(device.command_log(), before_publication);
                }
                let sibling = &intents[1];
                let tr = c.db.create_trx().unwrap();
                let copy_id = reservation::receipt_stub(sibling).copy_id;
                let binding = body_layouts::binding_at(&tr, namespace, sibling.file_id, copy_id)
                    .await
                    .unwrap()
                    .unwrap();
                drop(tr);
                let [layout, progress] = binding.fixture_plan_proof_keys();
                use GroupFault::{Missing, WrongKind};
                let terminal = |member: &ActiveFileIntent| {
                    op_key(namespace, member.request_epoch, member.operation_id)
                };
                for damage in [
                    Missing(terminal(sibling)),
                    WrongKind(terminal(sibling)),
                    Missing(upload_receipts::record_key(
                        namespace,
                        sibling.request_epoch,
                        sibling.operation_id,
                    )),
                    Missing(layout),
                    Missing(progress),
                    Missing(binding.layout_chunk_key(0)),
                    Missing(binding.fixture_required_copy_key()),
                    Missing(reservation::file_key_for(namespace, sibling.file_id)),
                    Missing(node_key(namespace, sibling.file_id)),
                    Missing(volume_key(
                        volume_id,
                        sibling.volume_scan_id,
                        namespace,
                        sibling.file_id,
                        copy_id,
                    )),
                    Missing(head_key(namespace, sibling.file_id)),
                    WrongKind(terminal(&intents[0])),
                ] {
                    reject_damaged_group_receipt(
                        &c,
                        &intents[0],
                        route,
                        damage,
                        Some((epoch, reservation, &device)),
                    )
                    .await;
                }
                // The original single extent must have exactly one chunk,
                // even if chunk zero and the completed progress marker agree.
                let extra = binding.layout_chunk_key(1);
                let tr = c.db.create_trx().unwrap();
                assert!(tr.get(&extra, false).await.unwrap().is_none());
                tr.set(&extra, b"extra");
                tr.commit().await.unwrap();
                assert!(
                    c.active_upload_result(&intents[0].request(), route)
                        .await
                        .is_err()
                );
                assert!(c.publish_deferred_group(&intents[0]).await.is_err());
                let tr = c.db.create_trx().unwrap();
                tr.clear(&extra);
                tr.commit().await.unwrap();
                // A lost upload reply must be resolved against the entire
                // original publication. The first member's terminal row is
                // intact, but the second member's digest page no longer agrees.
                c.fixture_toggle_deferred_digest_page(&intents[1])
                    .await
                    .unwrap();
                let request = intents[0].request();
                assert!(c.active_upload_result(&request, route).await.is_err());
                assert!(c.active_upload_progress(&request, route).await.is_err());
                assert!(
                    c.active_upload_receipt(&request, route, 1 << 20)
                        .await
                        .is_err()
                );
                c.fixture_toggle_deferred_digest_page(&intents[1])
                    .await
                    .unwrap();
                assert!(
                    matches!(c.active_upload_receipt(&request, route, 1 << 20).await.unwrap(),
                        crate::managed_catalog::UploadReceiptOutcome::Committed(original)
                        if original.version == 1 && original.receipt.file_id == request.file_id
                    )
                );
                // Replay publication using the original group and reservations.
                assert_eq!(
                    c.publish_deferred_group(&intents[0]).await.unwrap(),
                    vec![PublishOutcome::AlreadyApplied(1); member_count]
                );
                assert_eq!(device.command_log(), before_publication);
                for intent in &intents {
                    assert_eq!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                }
                let session = volume.into_deferred_session().unwrap();
                let mut volume = session.resume(&device, reservation).unwrap();
                let before = device.command_log().len();
                let (settled, _) = Box::pin(c.checkpoint_continuous_deferred_body(
                    &intents[0],
                    route,
                    epoch,
                    reservation,
                    &mut volume,
                ))
                .await
                .unwrap();
                assert!(
                    !device.command_log()[before..].contains(&crate::scsi::cdb::opcode::READ_6)
                );
                settled
            } else {
                drop(volume);
                library.power_cut();
                fence(&device, reservation).unwrap();
                let original = library.cartridge(barcode).unwrap();
                let settled = Box::pin(c.checkpoint_published_deferred_body(
                    &intents[0],
                    route,
                    epoch,
                    reservation,
                    &device,
                ))
                .await
                .unwrap();
                let actual = library.cartridge(barcode).unwrap();
                assert_eq!(
                    actual.partitions[1].objects[..original.partitions[1].objects.len()],
                    original.partitions[1].objects
                );
                settled
            };
            if case == BodyCase::Frontier {
                assert!(
                    c.fixture_live_frontier(&intents[0])
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            assert_eq!(settled.generation, base.generation + 1);
            assert_eq!(
                c.observed_active_volume_index(&serial, volume_id)
                    .await
                    .unwrap(),
                settled
            );
            assert_eq!(
                c.active_volume_file_count(&serial, route, epoch, volume_id)
                    .await
                    .unwrap(),
                member_count as u64
            );
            assert!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap()
                    .is_none()
            );
            if case == BodyCase::PagedManifest {
                let rows = c.fixture_paged_group_rows(&intents[0]).await.unwrap();
                let tr = c.db.create_trx().unwrap();
                for (key, _) in &rows {
                    tr.clear(key);
                }
                tr.commit().await.unwrap();
                // A retained response after settlement still depends on the
                // original required pages, even without live reservations.
                for intent in &intents {
                    assert!(
                        c.active_upload_result(&intent.request(), route)
                            .await
                            .is_err()
                    );
                }
                let tr = c.db.create_trx().unwrap();
                for (key, value) in &rows {
                    tr.set(key, value);
                }
                tr.commit().await.unwrap();
            }
            reject_damaged_group_receipt(
                &c,
                &intents[0],
                route,
                GroupFault::WrongKind(op_key(
                    namespace,
                    intents[0].request_epoch,
                    intents[0].operation_id,
                )),
                None,
            )
            .await;
            let mounted = LtfsVolume::mount(&device).unwrap();
            for (source, intent) in sources.iter().zip(&intents) {
                assert_eq!(
                    c.active_upload_result(&intent.request(), route)
                        .await
                        .unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
                let mut actual = Vec::new();
                mounted
                    .read_file_to_writer(&intent.ltfs_path().unwrap(), &mut actual)
                    .unwrap();
                assert_eq!(actual, *source);
            }
            if case == BodyCase::Frontier {
                drop(mounted);
                Box::pin(async {
                    let mut second = LtfsVolume::mount(&device).unwrap();
                    assert_eq!(
                        ActiveIndexIdentity::from(second.committed_index_construct()),
                        settled
                    );
                    second.set_reservation_guard(Some(reservation));
                    c.record_drive_write_space(
                        &serial,
                        route,
                        epoch,
                        settled,
                        8 << 30,
                        Mounted(second.append_position()),
                    )
                    .await
                    .unwrap();
                    let payload = vec![0x99; crate::tape::commands::BATCH_RECORD_BYTES];
                    let spec = ActiveUploadSpec {
                        pool_id: pool.id,
                        path: b"/second-frontier-group".to_vec(),
                        operation_id: Uuid::new_v4(),
                        expected_version: None,
                        size: payload.len() as u64,
                        digest: ContentDigest::Sha256(Sha256::digest(&payload).into()),
                    };
                    let next = c
                        .prepare_active_upload(&serial, route, epoch, barcode, &spec)
                        .await
                        .unwrap();
                    let admission = new_group(
                        route,
                        Uuid::new_v4(),
                        &second.body_append_start().unwrap(),
                        &next,
                    )
                    .unwrap();
                    c.reserve_active_deferred_group(std::slice::from_ref(&admission))
                        .await
                        .unwrap();
                    let previous = second.index().clone();
                    let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
                        &payload[..],
                        spec.size,
                        spec.digest,
                    )
                    .unwrap();
                    c.append_group_member(
                        &mut second,
                        std::slice::from_ref(&admission),
                        &mut reader,
                        None,
                        8,
                    )
                    .unwrap();
                    let digests = reader.finish().unwrap();
                    let path = next.ltfs_path().unwrap();
                    let prepared =
                        crate::managed_catalog::prepare_active_file(&second, &path, &next).unwrap();
                    let written = admission
                        .require_written(&second, &path, &prepared.receipt)
                        .unwrap();
                    let member = crate::managed_catalog::PreparedDeferredMember::capture(
                        written, &second, &previous, digests,
                    )
                    .unwrap();
                    c.register_deferred_group_with_manifest(
                        &mut second,
                        &[member],
                        DeferredManifestFormat::Frontier,
                    )
                    .await
                    .unwrap();
                    assert_eq!(
                        c.publish_deferred_group(&next).await.unwrap(),
                        vec![PublishOutcome::Applied(1)]
                    );
                    let first_frontier = c
                        .fixture_group_frontier(&intents[0])
                        .await
                        .unwrap()
                        .unwrap();
                    let second_frontier = c.fixture_group_frontier(&next).await.unwrap().unwrap();
                    assert_ne!(first_frontier, second_frontier);
                    for intent in &intents {
                        assert_eq!(
                            c.active_upload_result(&intent.request(), route)
                                .await
                                .unwrap(),
                            Some(PublishOutcome::AlreadyApplied(1))
                        );
                    }
                    let next_settled = Box::pin(c.checkpoint_continuous_deferred_body(
                        &next,
                        route,
                        epoch,
                        reservation,
                        &mut second,
                    ))
                    .await
                    .unwrap()
                    .0;
                    assert_eq!(next_settled.generation, settled.generation + 1);
                    assert_eq!(
                        c.fixture_group_frontier(&intents[0]).await.unwrap(),
                        Some(first_frontier)
                    );
                    assert_eq!(
                        c.fixture_group_frontier(&next).await.unwrap(),
                        Some(second_frontier)
                    );
                    assert!(c.fixture_live_frontier(&next).await.unwrap().is_none());
                    assert_eq!(
                        c.active_upload_result(&next.request(), route)
                            .await
                            .unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    let mut actual = Vec::new();
                    second.read_file_to_writer(&path, &mut actual).unwrap();
                    assert_eq!(actual, payload);
                })
                .await;
            }
            std::fs::remove_dir_all(root).unwrap();
            continue;
        }
        let data = vec![0x5a; 8 << 20];
        let spec = ActiveUploadSpec {
            pool_id: pool.id,
            path: b"/deferred-body".to_vec(),
            operation_id: Uuid::new_v4(),
            expected_version: None,
            size: data.len() as u64,
            digest: ContentDigest::Sha256(Sha256::digest(&data).into()),
        };
        let intent = c
            .prepare_active_upload(&serial, route, epoch, barcode, &spec)
            .await
            .unwrap();
        let before = device.command_log();
        assert!(crate::daemon::executor::fixture_cancelled_direct_prime().is_err());
        assert_eq!(before, device.command_log());
        assert!(
            c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                .await
                .unwrap()
                .is_none()
        );
        let abort_after_write: Option<Box<dyn Fn() -> bool + Send>> = if partial_abort {
            let library = library.clone();
            let original_blocks = library.cartridge(barcode).unwrap().partitions[1]
                .objects
                .len();
            Some(Box::new(move || {
                library.cartridge(barcode).unwrap().partitions[1]
                    .objects
                    .len()
                    > original_blocks
            }))
        } else {
            None
        };
        let (source, producer) = if case == BodyCase::RangeAbort {
            crate::daemon::http::catalog::fixture_range_reader_with_abort(
                data.clone(),
                abort_after_write.unwrap(),
            )
        } else {
            crate::daemon::executor::fixture_direct_reader(data.clone(), abort_after_write)
        };
        let metadata =
            crate::ltfs::volume::FileMetadata::replacement(vec![crate::ltfs::index::Xattr {
                key: "tapers.s3.headers".into(),
                value: "eyJ4LWFtei1tZXRhLXRlc3QiOiJkaXJlY3QifQ==".into(),
                base64: true,
            }]);
        c.remember_s3_upload_metadata(route, epoch, &intent.request(), &metadata)
            .await
            .unwrap();
        volume.set_hash_policy(crate::ltfs::volume::HashPolicy {
            md5: true,
            sha256: true,
        });
        let start = volume.body_append_start().unwrap();
        let batch = Uuid::new_v4();
        let admission = if registration_fault == CatalogUnavailable {
            // The runtime admits direct bodies as a group of one.
            let admission =
                BodyAppendAdmission::new_deferred_group(route, batch, &start, &intent).unwrap();
            c.reserve_active_deferred_group(std::slice::from_ref(&admission))
                .await
                .unwrap();
            admission
        } else {
            let admission =
                BodyAppendAdmission::new_deferred(route, batch, &start, &intent).unwrap();
            assert_eq!(
                c.reserve_active_body_file(&intent, &admission)
                    .await
                    .unwrap(),
                PublishOutcome::Registered
            );
            admission
        };
        // Durable protocol selection exists before the first body WRITE.
        // Both the generic empty-tail recovery fence and ordinary cancellation
        // must refuse it even before any durable evidence is available.
        assert!(
            c.begin_active_volume_recovery(&serial, epoch, base.into())
                .await
                .is_err()
        );
        assert!(c.cancel_active_file_reservation(&intent).await.is_err());
        {
            let tr = c.db.create_trx().unwrap();
            assert!(
                crate::managed_catalog::reservation::require_no_deferred_at(
                    &tr, namespace, volume_id
                )
                .await
                .is_err()
            );
        }
        let path = intent.ltfs_path().unwrap();
        let mut reader = crate::managed_catalog::body_layouts::DeferredUploadDigests::new(
            source,
            spec.size,
            spec.digest,
        )
        .unwrap();
        let before_append = device.command_log().len();
        let append = volume.append_deferred_managed_file(
            &path,
            &mut reader,
            Some(&metadata),
            spec.size,
            if partial_abort { 0 } else { 8 },
            reservation,
        );
        if partial_abort {
            assert!(append.is_err());
            producer.join().unwrap();
            assert!(
                device.command_log()[before_append..].contains(&crate::scsi::cdb::opcode::WRITE_6)
            );
            assert_eq!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap(),
                Some(intent.clone())
            );
            assert!(c.publish_registered_deferred_body(&intent).await.is_err());
            assert_eq!(
                c.observed_active_volume_index(&serial, volume_id)
                    .await
                    .unwrap(),
                base.into()
            );
            let before = device.command_log();
            assert!(!volume.writable());
            assert!(volume.sync().is_err());
            assert!(volume.unmount().is_err());
            assert_eq!(before, device.command_log());
            std::fs::remove_dir_all(root).unwrap();
            continue;
        }
        append.unwrap();
        let digests = reader.finish().unwrap();
        producer.join().unwrap();
        assert!(
            volume
                .staged_index()
                .find_file(&path)
                .unwrap()
                .xattrs
                .iter()
                .any(|attr| attr.key == crate::ltfs::index::XATTR_MD5
                    && attr.value == format!("{:x}", md5::Md5::digest(&data)))
        );
        assert!(
            volume
                .staged_index()
                .find_file(&path)
                .unwrap()
                .xattrs
                .iter()
                .any(|attr| attr == &metadata.xattrs[0])
        );
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
        let ordinary_proof = admission
            .require_written(&volume, &path, &prepared.receipt)
            .unwrap();
        assert!(
            c.complete_active_body_file(ordinary_proof, digests.hashes())
                .await
                .is_err()
        );
        let ordinary_batch = Uuid::new_v4();
        assert!(
            c.stage_active_batch(ordinary_batch, std::slice::from_ref(&prepared.receipt))
                .await
                .is_err()
        );
        assert!(
            c.active_batch_status(&serial, volume_id, base.generation + 1)
                .await
                .unwrap()
                .is_none()
        );
        let next = ActiveIndexIdentity {
            generation: base.generation + 1,
            location: crate::ltfs::index::IndexLocation {
                partition: base.location.partition,
                start_block: start.block + 17,
            },
            sha256: [0x71; 32],
            ..base.into()
        };
        assert!(
            c.record_active_volume_index(
                &serial,
                epoch,
                volume_id,
                ordinary_batch,
                base.into(),
                next,
                1
            )
            .await
            .is_err()
        );
        let written = admission
            .require_written(&volume, &path, &prepared.receipt)
            .unwrap();
        if registration_fault == CatalogUnavailable {
            let member = crate::managed_catalog::PreparedDeferredMember::capture(
                written,
                &volume,
                volume.index(),
                digests,
            )
            .unwrap();
            // Reserve a loopback port with no FDB server. Only the registration
            // client takes this route, so the original reservation remains
            // available to the verifier without pausing a shared FDB process.
            let unreachable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let cluster_file = root.join("unavailable.cluster");
            std::fs::write(
                &cluster_file,
                format!(
                    "unavailable:{}@{}\n",
                    Uuid::new_v4().simple(),
                    unreachable.local_addr().unwrap()
                ),
            )
            .unwrap();
            let unavailable = ManagedCatalog::open(cluster_file.to_str()).unwrap();
            unavailable
                .db
                .set_option(foundationdb::options::DatabaseOption::TransactionTimeout(
                    1000,
                ))
                .unwrap();
            let before = device.command_log();
            assert!(before[before_append..].contains(&crate::scsi::cdb::opcode::WRITE_6));
            assert!(matches!(
                unavailable
                    .register_deferred_group(&mut volume, &[member])
                    .await,
                Err(crate::error::TapeError::Catalog(_))
            ));
            assert!(volume.sync().is_err());
            assert!(volume.unmount().is_err());
            assert_eq!(device.command_log(), before);
            assert_eq!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap(),
                Some(intent.clone())
            );
            assert!(
                c.active_upload_result(&intent.request(), route)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(c.publish_deferred_group(&intent).await.is_err());
            std::fs::remove_dir_all(root).unwrap();
            continue;
        }
        if registration_fault == LostAuthority {
            let mut key = requests::epoch_prefix(b'0', intent.namespace, intent.request_epoch);
            key.extend_from_slice(intent.operation_id.as_bytes());
            let tr = c.db.create_trx().unwrap();
            tr.clear(&key);
            tr.commit().await.unwrap();
            let before = device.command_log();
            assert!(
                c.register_deferred_body(written, &mut volume, &digests)
                    .await
                    .is_err()
            );
            assert_eq!(device.command_log(), before);
            assert!(volume.sync().is_err());
            assert!(volume.unmount().is_err());
            assert!(c.publish_registered_deferred_body(&intent).await.is_err());
            std::fs::remove_dir_all(root).unwrap();
            continue;
        }
        c.register_deferred_body(written, &mut volume, &digests)
            .await
            .unwrap();
        if hot {
            assert_eq!(
                c.publish_registered_deferred_body(&intent).await.unwrap(),
                PublishOutcome::Applied(1)
            );
            let old_ip = library.cartridge(barcode).unwrap();
            let session = volume.into_deferred_session().unwrap();
            let before = device.command_log().len();
            let mut volume = session.resume(&device, reservation).unwrap();
            if hot_fault {
                device.inject(crate::scsi::onboarding_test_fixture::Fault {
                    opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                    action: crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x29,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
            }
            let result = Box::pin(c.checkpoint_continuous_deferred_body_policy(
                &intent,
                route,
                epoch,
                reservation,
                &mut volume,
                dp_only_full,
            ))
            .await;
            let commands = device.command_log();
            assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::READ_6));
            let continuous_report = if hot_fault {
                None
            } else {
                assert!(volume.writable());
                assert_eq!(
                    volume.recovery().append_position,
                    Some(volume.append_position())
                );
                Some(volume.recovery().clone())
            };
            if let Ok((_, Some(witness))) = &result {
                #[cfg(feature = "hardware-fault-tests")]
                {
                    let session = volume.into_clean_deferred_session(*witness).unwrap();
                    assert!(session.is_clean_deferred());
                    assert!(session.matches_deferred_device(&device, reservation));
                    device.fixture_set_execution_guard(Some((102, 42)));
                    assert!(!session.matches_deferred_device(&device, reservation));
                    device.fixture_set_execution_guard(Some((101, 42)));
                    let before = device.command_log().len();
                    let mut resumed = session.resume_deferred(&device, reservation).unwrap();
                    let start = resumed.body_append_start().unwrap();
                    assert_eq!(start.index, resumed.committed_index_construct());
                    assert_eq!(start.block, resumed.append_position());
                    assert!(
                        !device.command_log()[before..].contains(&crate::scsi::cdb::opcode::READ_6)
                    );
                    drop(resumed);
                }
                #[cfg(not(feature = "hardware-fault-tests"))]
                drop(volume);
            } else {
                drop(volume);
            }
            let settled = if hot_fault {
                assert!(result.is_err());
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    base.into()
                );
                let written = library.cartridge(barcode).unwrap();
                let settled = Box::pin(c.checkpoint_published_deferred_body(
                    &intent,
                    route,
                    epoch,
                    reservation,
                    &device,
                ))
                .await
                .unwrap();
                assert_eq!(
                    library.cartridge(barcode).unwrap().partitions[1].objects,
                    written.partitions[1].objects
                );
                settled
            } else {
                result.unwrap().0
            };
            assert_eq!(settled.generation, base.generation + 1);
            assert_eq!(settled.incremental, !aged_ip);
            assert_eq!(
                library.cartridge(barcode).unwrap().partitions[0].objects
                    == old_ip.partitions[0].objects,
                !aged_ip || dp_only_full
            );
            assert_eq!(
                c.observed_active_volume_index(&serial, volume_id)
                    .await
                    .unwrap(),
                settled
            );
            let after = library.cartridge(barcode).unwrap();
            if (settled.incremental || dp_only_full) && !hot_fault {
                for (partition, block) in [
                    (0, after.partitions[0].objects.len() - 2),
                    (1, base.location.start_block as usize),
                ] {
                    assert!(library.with_cartridge_mut(barcode, |cart| {
                        let LogicalObject::Record(raw) =
                            &mut cart.partitions[partition].objects[block]
                        else {
                            panic!("原索引记录")
                        };
                        let mut index = crate::ltfs::index::LtfsIndex::parse(raw).unwrap();
                        index.comment = Some("valid XML but altered original index".into());
                        *raw = index.to_xml().unwrap().to_vec();
                    }));
                    assert!(
                        Box::pin(c.checkpoint_published_deferred_body(
                            &intent,
                            route,
                            epoch,
                            reservation,
                            &device
                        ))
                        .await
                        .is_err()
                    );
                    assert!(library.with_cartridge_mut(barcode, |cart| *cart = after.clone()));
                }
            }
            assert_eq!(
                Box::pin(c.checkpoint_published_deferred_body(
                    &intent,
                    route,
                    epoch,
                    reservation,
                    &device
                ))
                .await
                .unwrap(),
                settled
            );
            let replayed = library.cartridge(barcode).unwrap();
            assert_eq!(replayed.partitions[0].objects, after.partitions[0].objects);
            assert_eq!(replayed.partitions[1].objects, after.partitions[1].objects);

            let mounted = LtfsVolume::mount(&device).unwrap();
            assert_eq!(
                ActiveIndexIdentity::from(mounted.committed_index_construct()),
                settled
            );
            if let Some(report) = continuous_report {
                let recovered = mounted.recovery();
                for (warm, cold) in [(&report.dp, &recovered.dp), (&report.ip, &recovered.ip)] {
                    assert_eq!(warm.eod, cold.eod);
                    assert_eq!(warm.tail, cold.tail);
                    let warm = warm.last_index.as_ref().unwrap();
                    let cold = cold.last_index.as_ref().unwrap();
                    assert_eq!(warm.start_block, cold.start_block);
                    assert_eq!(warm.end_block, cold.end_block);
                    assert_eq!(warm.construct_sha256, cold.construct_sha256);
                    assert_eq!(warm.index.generation, cold.index.generation);
                    assert_eq!(warm.index.self_location, cold.index.self_location);
                }
                assert_eq!(report.incremental_depth, recovered.incremental_depth);
                assert_eq!(report.last_dp_full_time, recovered.last_dp_full_time);
                assert_eq!(report.ip_debt, recovered.ip_debt);
                assert_eq!(report.append_position, recovered.append_position);
            }
            if dp_only_full {
                use crate::ltfs::mam::{Mam, vcr_matches};
                let current_vcr = Mam::with_partition(&device, 0)
                    .read_vcr_deferred()
                    .unwrap()
                    .unwrap();
                let old = mounted.recovery().ip.last_index.as_ref().unwrap();
                for (partition, generation, block) in [
                    (0, old.index.generation, old.start_block),
                    (1, settled.generation, settled.location.start_block),
                ] {
                    let vci = Mam::with_partition(&device, partition)
                        .read_vci_deferred()
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        (vci.generation, vci.block, vci.volume_uuid),
                        (generation, block, volume_id)
                    );
                    assert!(vcr_matches(&vci.vcr, &current_vcr));
                }
            }
            let mut actual = Vec::new();
            mounted.read_file_to_writer(&path, &mut actual).unwrap();
            assert_eq!(actual, data);
            drop(mounted);
            if unsealed_release {
                let operation = Uuid::new_v4();
                c.begin_drive_ha_release(&serial, route, operation)
                    .await
                    .unwrap();
                let trace = device.fixture_command_log_handle();
                let count = trace.lock().unwrap().len();
                assert!(matches!(
                    c.require_maintenance_writer(&serial, route, epoch, volume_id, reservation)
                        .await,
                    Err(CatalogError::PoolBusy)
                ));
                assert!(
                    !c.writer_ip_recovery_ready(&serial, route, epoch, volume_id, reservation)
                        .await
                        .unwrap()
                );
                assert!(
                    !c.deferred_ip_maintenance_due_policy(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        false,
                        false
                    )
                    .await
                    .unwrap()
                );
                assert!(matches!(
                    c.deferred_ip_maintenance_due(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        true
                    )
                    .await,
                    Err(CatalogError::PoolBusy)
                ));
                let pending = active_volume::deferred_maintenance_key(volume_id);
                let tr = c.db.create_trx().unwrap();
                tr.set(&pending, b"sealed");
                assert!(matches!(
                    volume_write_binding::require_write_execution_for_route(
                        &tr, &serial, route, epoch, volume_id
                    )
                    .await,
                    Err(CatalogError::OwnerFenced)
                ));
                drop(tr);
                let result = Box::pin(c.checkpoint_deferred_ip_maintenance(
                    &serial,
                    route,
                    epoch,
                    volume_id,
                    reservation,
                    &device,
                ))
                .await;
                assert!(
                    result.is_err(),
                    "out-of-scope forced checkpoint must not report a clean volume: {result:?}"
                );
                assert_eq!(trace.lock().unwrap().len(), count);
                let tr = c.db.create_trx().unwrap();
                assert_eq!(
                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                        .await
                        .unwrap(),
                    Some(settled)
                );
                assert!(
                    c.library_handoff(&serial, route, Some(operation))
                        .await
                        .unwrap()
                        .is_some()
                );
                return;
            }
            if matches!(case, BodyCase::DpOnlyChain | BodyCase::IdleDpFull) {
                let mut current = settled;
                let mut first_full_time = None;
                for member in 0..if case == BodyCase::IdleDpFull { 1 } else { 6 } {
                    let mut mounted = LtfsVolume::mount(&device).unwrap();
                    assert_eq!(
                        ActiveIndexIdentity::from(mounted.committed_index_construct()),
                        current
                    );
                    let full_time = mounted.recovery().last_dp_full_time.clone().unwrap();
                    assert_eq!(mounted.recovery().incremental_depth, member);
                    if let Some(first) = &first_full_time {
                        assert_eq!(&full_time, first);
                    } else {
                        first_full_time = Some(full_time);
                    }
                    mounted.set_reservation_guard(Some(reservation));
                    c.record_drive_write_space(
                        &serial,
                        route,
                        epoch,
                        current,
                        8 << 30,
                        Mounted(mounted.append_position()),
                    )
                    .await
                    .unwrap();
                    let payload = vec![member as u8; crate::tape::commands::BATCH_RECORD_BYTES];
                    let next_spec = ActiveUploadSpec {
                        path: format!("/dp-group-{member}").into_bytes(),
                        operation_id: Uuid::new_v4(),
                        size: payload.len() as u64,
                        digest: ContentDigest::Sha256(Sha256::digest(&payload).into()),
                        ..spec.clone()
                    };
                    let next = c
                        .prepare_active_upload(&serial, route, epoch, barcode, &next_spec)
                        .await
                        .unwrap();
                    let admission = BodyAppendAdmission::new_deferred(
                        route,
                        Uuid::new_v4(),
                        &mounted.body_append_start().unwrap(),
                        &next,
                    )
                    .unwrap();
                    assert_eq!(
                        c.reserve_active_body_file(&next, &admission).await.unwrap(),
                        PublishOutcome::Registered
                    );
                    let next_path = next.ltfs_path().unwrap();
                    let mut reader =
                        crate::managed_catalog::body_layouts::DeferredUploadDigests::new(
                            &payload[..],
                            next_spec.size,
                            next_spec.digest,
                        )
                        .unwrap();
                    mounted
                        .append_managed_file(&next_path, &mut reader, None, next_spec.size, 8)
                        .unwrap();
                    let hashes = reader.finish().unwrap();
                    let prepared =
                        crate::managed_catalog::prepare_active_file(&mounted, &next_path, &next)
                            .unwrap();
                    let written = admission
                        .require_written(&mounted, &next_path, &prepared.receipt)
                        .unwrap();
                    c.register_deferred_body(written, &mut mounted, &hashes)
                        .await
                        .unwrap();
                    assert_eq!(
                        c.publish_registered_deferred_body(&next).await.unwrap(),
                        PublishOutcome::Applied(1)
                    );
                    let session = mounted.into_deferred_session().unwrap();
                    let mut mounted = session.resume(&device, reservation).unwrap();
                    let checkpoint = Box::pin(c.checkpoint_continuous_deferred_body_policy(
                        &next,
                        route,
                        epoch,
                        reservation,
                        &mut mounted,
                        true,
                    ))
                    .await
                    .unwrap()
                    .0;
                    assert_eq!(checkpoint.generation, current.generation + 1);
                    assert_eq!(checkpoint.incremental, member < 5);
                    assert_eq!(
                        library.cartridge(barcode).unwrap().partitions[0].objects,
                        old_ip.partitions[0].objects
                    );
                    let tr = c.db.create_trx().unwrap();
                    assert_eq!(
                        active_volume::deferred_ip_debt_at(&tr, volume_id)
                            .await
                            .unwrap(),
                        Some(checkpoint)
                    );
                    assert!(
                        volume_write_binding::require_settled_eviction(
                            &tr, &serial, volume_id, checkpoint
                        )
                        .await
                        .is_err()
                    );
                    drop(tr);
                    let mut actual = Vec::new();
                    mounted
                        .read_file_to_writer(&next_path, &mut actual)
                        .unwrap();
                    assert_eq!(actual, payload);
                    current = checkpoint;
                }
                if case == BodyCase::IdleDpFull {
                    let future = chrono::Utc::now() + chrono::Duration::seconds(301);
                    assert!(current.incremental);
                    let before = library.cartridge(barcode).unwrap();
                    // An independently advanced physical Full cannot be treated as
                    // recent maintenance of the recorded incremental cursor.
                    {
                        let mut unrecorded = LtfsVolume::mount(&device).unwrap();
                        unrecorded.set_reservation_guard(Some(reservation));
                        unrecorded.create_directory("/unrecorded-full").unwrap();
                        unrecorded.sync().unwrap();
                        assert!(
                            unrecorded.committed_index_construct().generation > current.generation
                        );
                    }
                    let command_start = device.command_log().len();
                    assert!(matches!(
                        Box::pin(c.checkpoint_deferred_maintenance_at(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                            false,
                            || true,
                            chrono::Utc::now(),
                        ))
                        .await,
                        Err(crate::error::TapeError::ReadIntegrity(
                            "周期 DP Full 原物理索引与 FDB 不同"
                        ))
                    ));
                    assert!(
                        !device.command_log()[command_start..]
                            .contains(&crate::scsi::cdb::opcode::WRITE_6)
                    );
                    assert!(library.with_cartridge_mut(barcode, |cart| *cart = before.clone()));

                    // The latest incremental identity remains unchanged when its
                    // physical Full predecessor has an unusable update timestamp.
                    let full_block = settled.location.start_block as usize;
                    for invalid in ["", "invalid-full-time"] {
                        assert!(library.with_cartridge_mut(barcode, |cart| {
                            let LogicalObject::Record(raw) =
                                &mut cart.partitions[1].objects[full_block]
                            else {
                                panic!("原 DP Full 记录")
                            };
                            let mut index = crate::ltfs::index::LtfsIndex::parse(raw).unwrap();
                            index.update_time = invalid.into();
                            *raw = index.to_xml().unwrap().to_vec();
                        }));
                        let mounted =
                            LtfsVolume::mount_for_deferred_recovery(&device, reservation).unwrap();
                        assert_eq!(
                            ActiveIndexIdentity::from(
                                mounted
                                    .verified_deferred_recovery_index_construct()
                                    .unwrap()
                            ),
                            current
                        );
                        assert_eq!(
                            mounted.recovery().last_dp_full_time.as_deref(),
                            if invalid.is_empty() {
                                None
                            } else {
                                Some(invalid)
                            }
                        );
                        drop(mounted);
                        let command_start = device.command_log().len();
                        assert!(matches!(
                            Box::pin(c.checkpoint_deferred_maintenance_at(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                &device,
                                false,
                                || true,
                                chrono::Utc::now(),
                            ))
                            .await,
                            Err(crate::error::TapeError::ReadIntegrity(
                                "周期 DP Full 原物理时间缺失或无效"
                            ))
                        ));
                        assert!(
                            !device.command_log()[command_start..]
                                .contains(&crate::scsi::cdb::opcode::WRITE_6)
                        );
                        assert!(library.with_cartridge_mut(barcode, |cart| *cart = before.clone()));
                    }
                    let command_start = device.command_log().len();
                    // No Full is due while the last DP Full is still recent.
                    assert_eq!(
                        Box::pin(c.checkpoint_deferred_maintenance_at(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                            false,
                            || true,
                            chrono::Utc::now(),
                        ))
                        .await
                        .unwrap(),
                        None,
                    );
                    // A foreground request that arrived during FDB preparation
                    // must win before the first physical command of optional maintenance.
                    let (sender, queued) = std::sync::mpsc::channel();
                    let (reply, _response) = std::sync::mpsc::channel();
                    sender
                        .send(crate::daemon::executor::ExecRequest::ReadLoadedDrive {
                            admission: None,
                            round: reservation.round(),
                            volume: volume_id,
                            target: crate::daemon::executor::LoadedRead::File {
                                path: "pending-get".into(),
                                pool: uuid::Uuid::nil(),
                                object: None,
                            },
                            reply,
                        })
                        .unwrap();
                    let mut deferred = None;
                    let queued_command_start = device.command_log().len();
                    assert_eq!(
                        Box::pin(c.checkpoint_deferred_maintenance_at(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                            false,
                            || {
                                deferred = queued.try_recv().ok();
                                deferred.is_none()
                            },
                            future,
                        ))
                        .await
                        .unwrap(),
                        None,
                    );
                    assert!(
                        matches!(deferred, Some(crate::daemon::executor::ExecRequest::ReadLoadedDrive { volume, .. }) if volume == volume_id)
                    );
                    assert_eq!(device.command_log().len(), queued_command_start);
                    assert!(
                        !device.command_log()[command_start..]
                            .contains(&crate::scsi::cdb::opcode::WRITE_6)
                    );
                    device.inject(crate::scsi::onboarding_test_fixture::Fault {
                        opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                        action: crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                            sense_key: 6,
                            asc: 0x29,
                            ascq: 0,
                        },
                        after: 0,
                        remaining: 1,
                    });
                    assert!(
                        Box::pin(c.checkpoint_deferred_maintenance_at(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                            false,
                            || true,
                            future,
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(
                        c.observed_active_volume_index(&serial, volume_id)
                            .await
                            .unwrap(),
                        current
                    );
                    let dp_written = library.cartridge(barcode).unwrap();
                    let release = Uuid::new_v4();
                    assert!(matches!(
                        c.begin_drive_ha_release(&serial, route, release).await,
                        Err(error) if matches!(error.domain(), CatalogError::PoolBusy)
                    ));
                    assert!(
                        c.library_handoff(&serial, route, Some(release))
                            .await
                            .unwrap()
                            .is_none()
                    );
                    c.drive_ha_admitting(&serial, route).await.unwrap();
                    let settled = Box::pin(c.checkpoint_deferred_maintenance_at(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        &device,
                        false,
                        || false,
                        future,
                    ))
                    .await
                    .unwrap()
                    .unwrap();
                    assert_eq!(settled.generation, current.generation + 1);
                    assert!(!settled.incremental);
                    let after = library.cartridge(barcode).unwrap();
                    assert_eq!(
                        dp_written.partitions[1].objects,
                        after.partitions[1].objects
                    );
                    assert_eq!(before.partitions[0].objects, after.partitions[0].objects);
                    let tr = c.db.create_trx().unwrap();
                    assert_eq!(
                        active_volume::deferred_ip_debt_at(&tr, volume_id)
                            .await
                            .unwrap(),
                        Some(settled)
                    );
                    assert!(
                        volume_write_binding::require_settled_eviction(
                            &tr, &serial, volume_id, settled,
                        )
                        .await
                        .is_err()
                    );
                    drop(tr);
                    assert!(
                        !c.deferred_ip_maintenance_due_policy(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            false,
                            false,
                        )
                        .await
                        .unwrap()
                    );
                    // Preserve the actually written Full and finish only IP before release.
                    current = settled;
                }
                assert!(!current.incremental);
                let before_catchup = library.cartridge(barcode).unwrap();
                let settled = Box::pin(c.checkpoint_deferred_ip_maintenance(
                    &serial,
                    route,
                    epoch,
                    volume_id,
                    reservation,
                    &device,
                ))
                .await
                .unwrap()
                .unwrap();
                assert_eq!(settled, current);
                assert_eq!(
                    before_catchup.partitions[1].objects,
                    library.cartridge(barcode).unwrap().partitions[1].objects
                );
                let tr = c.db.create_trx().unwrap();
                assert!(
                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                        .await
                        .unwrap()
                        .is_none()
                );
                volume_write_binding::require_settled_eviction(&tr, &serial, volume_id, settled)
                    .await
                    .unwrap();
                assert_eq!(
                    c.reader_unload_boundary(&serial, volume_id).await.unwrap(),
                    (settled, true)
                );
                let ns = route.route.namespace;
                unload::require_export_at(&tr, ns, &serial, volume_id)
                    .await
                    .unwrap();
                // Returning from external custody invalidates both an actual
                // unload and the independently settled pair, even with no head change.
                let returned = c.db.create_trx().unwrap();
                let operation = Uuid::new_v4();
                unload::prepare_at(&returned, &serial, volume_id, operation, Some(settled))
                    .await
                    .unwrap();
                unload::confirm_at(&returned, volume_id, operation, UnloadEvidence::CommandGood)
                    .await
                    .unwrap();
                assert_eq!(
                    unload::fixture_confirmed(&returned, volume_id).await,
                    Some(operation)
                );
                unload::forget_custody(&returned, volume_id);
                assert_eq!(unload::fixture_confirmed(&returned, volume_id).await, None);
                assert!(matches!(
                    unload::require_export_at(&returned, ns, &serial, volume_id).await,
                    Err(CatalogError::Incomplete)
                ));
                drop(returned);
                // Same barcode, UUID and head with a different handoff is
                // insufficient even if the old IP history remains intact.
                c.begin_drive_ha_release(&serial, route, Uuid::new_v4())
                    .await
                    .unwrap();
                assert_eq!(
                    c.reader_unload_boundary(&serial, volume_id).await.unwrap(),
                    (settled, false)
                );
                assert!(matches!(
                    unload::require_export_at(&c.db.create_trx().unwrap(), ns, &serial, volume_id)
                        .await,
                    Err(CatalogError::Incomplete)
                ));
                std::fs::remove_dir_all(root).unwrap();
                return;
            }
            if settled.incremental || dp_only_full {
                let debt_key = active_volume::fixture_deferred_ip_debt_key(volume_id);
                let tr = c.db.create_trx().unwrap();
                let saved = tr.get(&debt_key, false).await.unwrap().unwrap().to_vec();
                tr.clear(&debt_key);
                tr.commit().await.unwrap();
                let tr = c.db.create_trx().unwrap();
                assert!(
                    active_volume::deferred_ip_debt_at(&tr, volume_id)
                        .await
                        .is_err()
                );
                assert!(
                    crate::managed_catalog::reservation::require_no_deferred_at(
                        &tr, namespace, volume_id
                    )
                    .await
                    .is_err()
                );
                assert!(
                    volume_write_binding::require_settled_eviction(
                        &tr, &serial, volume_id, settled
                    )
                    .await
                    .is_err()
                );
                assert!(
                    c.deferred_ip_maintenance_due(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        true
                    )
                    .await
                    .is_err()
                );
                tr.set(&debt_key, &saved);
                tr.commit().await.unwrap();
                let before_count = {
                    let tr = c.db.create_trx().unwrap();
                    assert!(
                        crate::managed_catalog::reservation::require_no_deferred_at(
                            &tr, namespace, volume_id
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        management::handoff::require_loaded_deferred_ip_drained_at(
                            &tr,
                            namespace,
                            &serial,
                            std::slice::from_ref(&drive)
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        native_device::require_volume_quiescent_at(&tr, namespace, volume_id)
                            .await
                            .is_err()
                    );
                    active_volume::file_count_at(&tr, &serial, volume_id)
                        .await
                        .unwrap()
                };
                assert!(
                    !c.deferred_ip_maintenance_due_policy(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        false,
                        !dp_only_full
                    )
                    .await
                    .unwrap()
                );
                assert!(
                    c.deferred_ip_maintenance_due(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        true
                    )
                    .await
                    .unwrap()
                );
                if dp_only_full {
                    let before_restart = library.cartridge(barcode).unwrap();
                    library.reset_drive(0);
                    owner.claim.round += 1;
                    let tr = c.db.create_trx().unwrap();
                    store(
                        &tr,
                        &owner_key(namespace, &serial, &drive),
                        Record {
                            claim: owner.claim,
                            phase: Phase::Reading { volume: volume_id },
                            densities: 1,
                            write_densities: 1,
                            write_after_unix_ms: None,
                            recall_mount: None,
                            identity_wait: false,
                        },
                    )
                    .unwrap();
                    tr.commit().await.unwrap();
                    reservation = owner.claim.reservation();
                    device.fixture_set_execution_guard(Some((owner.claim.round, 43)));
                    fence(&device, reservation).unwrap();
                    epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
                    let before = device.command_log().len();
                    let recovered = Box::pin(c.recover_clean_deferred_dp_full(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        &device,
                    ))
                    .await
                    .unwrap()
                    .expect("clean DP Full retains IP debt on restart");
                    let recovered_tail = recovered.append_position();
                    assert_eq!(
                        recovered_tail,
                        before_restart.partitions[1].objects.len() as u64
                    );
                    assert!(recovered.into_session().is_some());
                    c.confirm_recovered_writer(&serial, route, epoch, settled, recovered_tail)
                        .await
                        .unwrap();
                    let commands = device.command_log();
                    for opcode in [
                        crate::scsi::cdb::opcode::WRITE_6,
                        crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                        crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
                    ] {
                        assert!(!commands[before..].contains(&opcode));
                    }
                    let after_restart = library.cartridge(barcode).unwrap();
                    for partition in [0, 1] {
                        assert_eq!(
                            before_restart.partitions[partition].objects,
                            after_restart.partitions[partition].objects
                        );
                    }
                    let tr = c.db.create_trx().unwrap();
                    assert_eq!(
                        active_volume::deferred_ip_debt_at(&tr, volume_id)
                            .await
                            .unwrap(),
                        Some(settled)
                    );
                    assert!(
                        volume_write_binding::require_settled_eviction(
                            &tr, &serial, volume_id, settled
                        )
                        .await
                        .is_err()
                    );

                    let mut key = key(BODY_LAYOUT_KIND);
                    key.extend_from_slice(namespace.as_bytes());
                    key.push(17);
                    key.extend_from_slice(volume_id.as_bytes());
                    let tr = c.db.create_trx().unwrap();
                    tr.set(&key, b"orphan live frontier during IP debt");
                    tr.commit().await.unwrap();
                    let commands = device.command_log();
                    assert!(
                        Box::pin(c.recover_clean_deferred_dp_full(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    for force_ip in [false, true] {
                        assert!(
                            Box::pin(c.checkpoint_deferred_maintenance_with_policy(
                                &serial,
                                route,
                                epoch,
                                volume_id,
                                reservation,
                                &device,
                                force_ip,
                                || true
                            ))
                            .await
                            .is_err()
                        );
                    }
                    assert!(
                        Box::pin(c.checkpoint_deferred_ip_maintenance(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device
                        ))
                        .await
                        .is_err()
                    );
                    assert_eq!(device.command_log(), commands);
                    let tr = c.db.create_trx().unwrap();
                    assert_eq!(
                        active_volume::deferred_ip_debt_at(&tr, volume_id)
                            .await
                            .unwrap(),
                        Some(settled)
                    );
                    tr.clear(&key);
                    tr.commit().await.unwrap();
                }
                // A foreground request observed just before sealing must leave
                // the prior index and IP debt unchanged, without physical WRITE.
                let before = device.command_log().len();
                assert_eq!(
                    Box::pin(c.checkpoint_deferred_ip_maintenance_with_admission(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        &device,
                        || false,
                    ))
                    .await
                    .unwrap(),
                    None
                );
                assert!(
                    !device.command_log()[before..].contains(&crate::scsi::cdb::opcode::WRITE_6)
                );
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    settled
                );
                assert!(
                    c.deferred_ip_maintenance_due(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        true
                    )
                    .await
                    .unwrap()
                );
                if dp_only_full {
                    let original = library.cartridge(barcode).unwrap();
                    let block = original.partitions[0].objects.len() - 2;
                    assert!(library.with_cartridge_mut(barcode, |cart| {
                        let LogicalObject::Record(raw) = &mut cart.partitions[0].objects[block]
                        else {
                            panic!("原 IP Full 记录")
                        };
                        let mut index = crate::ltfs::index::LtfsIndex::parse(raw).unwrap();
                        index.comment = Some("altered old IP before catchup".into());
                        *raw = index.to_xml().unwrap().to_vec();
                    }));
                    let before = device.command_log().len();
                    assert!(
                        Box::pin(c.recover_clean_deferred_dp_full(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    assert!(
                        Box::pin(c.checkpoint_deferred_ip_maintenance(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                        ))
                        .await
                        .is_err()
                    );
                    assert!(
                        !device.command_log()[before..]
                            .contains(&crate::scsi::cdb::opcode::WRITE_6)
                    );
                    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original));
                }
                device.inject(crate::scsi::onboarding_test_fixture::Fault {
                    opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
                    action: crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x29,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
                assert!(
                    Box::pin(c.checkpoint_deferred_ip_maintenance(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        &device
                    ))
                    .await
                    .is_err()
                );
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    settled
                );
                let written = library.cartridge(barcode).unwrap();
                if dp_only_full {
                    let before = device.command_log().len();
                    assert!(
                        Box::pin(c.recover_clean_deferred_dp_full(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                        ))
                        .await
                        .unwrap()
                        .is_none()
                    );
                    assert_eq!(device.command_log().len(), before);
                }
                let full = Box::pin(c.checkpoint_deferred_ip_maintenance(
                    &serial,
                    route,
                    epoch,
                    volume_id,
                    reservation,
                    &device,
                ))
                .await
                .unwrap()
                .unwrap();
                assert_eq!(
                    full.generation,
                    settled.generation + u64::from(!dp_only_full)
                );
                if dp_only_full {
                    assert_eq!(full, settled);
                    assert_eq!(written.partitions[1].objects, after.partitions[1].objects);
                    let before_retry = device.command_log().len();
                    assert_eq!(
                        Box::pin(c.checkpoint_deferred_ip_maintenance(
                            &serial,
                            route,
                            epoch,
                            volume_id,
                            reservation,
                            &device,
                        ))
                        .await
                        .unwrap(),
                        None
                    );
                    assert!(
                        !device.command_log()[before_retry..]
                            .contains(&crate::scsi::cdb::opcode::WRITE_6)
                    );
                    let key = active_volume::deferred_maintenance_history_key(full);
                    let tr = c.db.create_trx().unwrap();
                    let saved = tr.get(&key, false).await.unwrap().unwrap().to_vec();
                    tr.clear(&key);
                    tr.commit().await.unwrap();
                    let tr = c.db.create_trx().unwrap();
                    assert!(
                        active_volume::deferred_ip_debt_at(&tr, volume_id)
                            .await
                            .is_err()
                    );
                    assert!(
                        volume_write_binding::require_settled_eviction(
                            &tr, &serial, volume_id, full,
                        )
                        .await
                        .is_err()
                    );
                    assert!(
                        c.observed_active_volume_generation(&serial, volume_id, full.generation)
                            .await
                            .is_err()
                    );
                    assert!(
                        c.observed_active_volume_generation(&serial, volume_id, base.generation)
                            .await
                            .is_err()
                    );
                    tr.set(&key, &saved);
                    tr.commit().await.unwrap();
                    assert_eq!(
                        c.observed_active_volume_generation(&serial, volume_id, full.generation)
                            .await
                            .unwrap(),
                        Some(full)
                    );
                    assert_eq!(
                        c.observed_active_volume_generation(&serial, volume_id, base.generation)
                            .await
                            .unwrap(),
                        Some(base.into())
                    );
                }
                assert!(!full.incremental);
                assert_eq!(
                    c.observed_active_volume_index(&serial, volume_id)
                        .await
                        .unwrap(),
                    full
                );
                assert_eq!(
                    library.cartridge(barcode).unwrap().partitions[1].objects,
                    written.partitions[1].objects
                );
                assert!(
                    !c.deferred_ip_maintenance_due(
                        &serial,
                        route,
                        epoch,
                        volume_id,
                        reservation,
                        true
                    )
                    .await
                    .unwrap()
                );
                let tr = c.db.create_trx().unwrap();
                assert_eq!(
                    active_volume::file_count_at(&tr, &serial, volume_id)
                        .await
                        .unwrap(),
                    before_count
                );
                crate::managed_catalog::reservation::require_no_deferred_at(
                    &tr, namespace, volume_id,
                )
                .await
                .unwrap();
                management::handoff::require_loaded_deferred_ip_drained_at(
                    &tr,
                    namespace,
                    &serial,
                    std::slice::from_ref(&drive),
                )
                .await
                .unwrap();
                let marker = active_volume::deferred_maintenance_key(volume_id);
                tr.set(&marker, b"orphaned test marker");
                assert!(
                    management::handoff::require_loaded_deferred_ip_drained_at(
                        &tr,
                        namespace,
                        &serial,
                        std::slice::from_ref(&drive)
                    )
                    .await
                    .is_err()
                );
                tr.clear(&marker);
                drop(tr);
                let mut mounted = LtfsVolume::mount(&device).unwrap();
                assert_eq!(
                    ActiveIndexIdentity::from(mounted.committed_index_construct()),
                    full
                );
                assert!(!mounted.needs_checkpoint());
                let mut actual = Vec::new();
                mounted.read_file_to_writer(&path, &mut actual).unwrap();
                assert_eq!(actual, data);
                // A no-file Full maintenance generation is a valid physical
                // baseline for the next deferred body, but not a new copy source.
                mounted.set_reservation_guard(Some(reservation));
                c.record_drive_write_space(
                    &serial,
                    route,
                    epoch,
                    full,
                    8 << 30,
                    Mounted(mounted.append_position()),
                )
                .await
                .unwrap();
                let next_spec = ActiveUploadSpec {
                    path: b"/after-maintenance".to_vec(),
                    operation_id: Uuid::new_v4(),
                    ..spec.clone()
                };
                let next_intent = c
                    .prepare_active_upload(&serial, route, epoch, barcode, &next_spec)
                    .await
                    .unwrap();
                let next_admission = BodyAppendAdmission::new_deferred(
                    route,
                    Uuid::new_v4(),
                    &mounted.body_append_start().unwrap(),
                    &next_intent,
                )
                .unwrap();
                assert_eq!(
                    c.reserve_active_body_file(&next_intent, &next_admission)
                        .await
                        .unwrap(),
                    PublishOutcome::Registered
                );
                let next_path = next_intent.ltfs_path().unwrap();
                let mut next_reader =
                    crate::managed_catalog::body_layouts::DeferredUploadDigests::new(
                        &data[..],
                        next_spec.size,
                        next_spec.digest,
                    )
                    .unwrap();
                mounted
                    .append_managed_file(&next_path, &mut next_reader, None, next_spec.size, 8)
                    .unwrap();
                let next_digests = next_reader.finish().unwrap();
                let next_prepared =
                    crate::managed_catalog::prepare_active_file(&mounted, &next_path, &next_intent)
                        .unwrap();
                let next_written = next_admission
                    .require_written(&mounted, &next_path, &next_prepared.receipt)
                    .unwrap();
                Box::pin(c.register_deferred_body(next_written, &mut mounted, &next_digests))
                    .await
                    .unwrap();
                assert_eq!(
                    c.publish_registered_deferred_body(&next_intent)
                        .await
                        .unwrap(),
                    PublishOutcome::Applied(1)
                );
                let next_catalog_path = pool_catalog_path(pool.id, &next_spec.path).unwrap();
                assert!(
                    Box::pin(c.resolve_active_read_source_for_drive(
                        &serial,
                        &next_catalog_path,
                        route,
                        &owner
                    ))
                    .await
                    .unwrap()
                    .is_some()
                );
                drop(mounted);
                let next = Box::pin(c.checkpoint_published_deferred_body(
                    &next_intent,
                    route,
                    epoch,
                    reservation,
                    &device,
                ))
                .await
                .unwrap();
                assert_eq!(next.generation, full.generation + 1);
                let mounted = LtfsVolume::mount(&device).unwrap();
                let mut actual = Vec::new();
                mounted
                    .read_file_to_writer(&next_path, &mut actual)
                    .unwrap();
                assert_eq!(actual, data);
            }
            std::fs::remove_dir_all(root).unwrap();
            continue;
        }

        assert!(volume.sync().is_err());
        assert!(volume.unmount().is_err());
        let catalog_path = pool_catalog_path(pool.id, &spec.path).unwrap();
        assert!(
            c.resolve_active_read_source_for_drive(&serial, &catalog_path, route, &owner)
                .await
                .unwrap()
                .is_none()
        );
        if !lost_publication {
            assert_eq!(
                c.publish_registered_deferred_body(&intent).await.unwrap(),
                PublishOutcome::Applied(1)
            );
            assert_eq!(
                c.publish_registered_deferred_body(&intent).await.unwrap(),
                PublishOutcome::AlreadyApplied(1)
            );
            assert_eq!(
                c.active_upload_result(&intent.request(), route)
                    .await
                    .unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
        }
        assert_eq!(
            c.observed_active_volume_index(&serial, volume_id)
                .await
                .unwrap(),
            base.into()
        );
        let source = if !lost_publication {
            let source = c
                .resolve_active_read_source_for_drive(&serial, &catalog_path, route, &owner)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                source.copy().origin,
                CopyOrigin::DeferredBody { .. }
            ));
            let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
            assert_eq!(layout.extents()[0].start_block, start.block);
            Some((source, layout))
        } else {
            None
        };
        // The logical object is already published while the old index remains on
        // media. A simulated power cut forces fresh media recovery and re-read.
        library.power_cut();
        let before = LtfsVolume::mount(&device).unwrap();
        assert_eq!(before.committed_index_construct(), base);
        assert!(before.index().find_file(&path).is_none());
        if let Some((source, layout)) = source {
            let label = before.label().clone();
            let binding = source.layout_binding().unwrap();
            c.require_current_read_copy(&serial, route, &owner, binding)
                .await
                .unwrap();
            let mut published_body = Vec::new();
            crate::ltfs::volume::read_extent_plan_to_writer(
                &device,
                &label,
                &path,
                spec.size,
                layout.extents().iter().cloned().map(Ok),
                &mut published_body,
            )
            .unwrap();
            assert_eq!(published_body, data);
        }
        drop(before);
        let takeover = DriveReadOwner {
            drive: drive.clone(),
            claim: DeviceClaim {
                node: 2,
                round: 102,
            },
            volume: volume_id,
        };
        let tr = c.db.create_trx().unwrap();
        store(
            &tr,
            &owner_key(namespace, &serial, &drive),
            Record {
                claim: takeover.claim,
                phase: Phase::Reading { volume: volume_id },
                densities: 1,
                write_densities: 1,
                write_after_unix_ms: None,
                recall_mount: None,
                identity_wait: false,
            },
        )
        .unwrap();
        tr.commit().await.unwrap();
        let next_epoch = c
            .bind_volume_writer(&serial, route, &takeover)
            .await
            .unwrap();
        assert_ne!(next_epoch, epoch);
        assert!(
            Box::pin(c.checkpoint_published_deferred_body(
                &intent,
                route,
                epoch,
                reservation,
                &device
            ))
            .await
            .is_err()
        );
        let reservation = takeover.claim.reservation();
        fence(&device, reservation).unwrap();
        let epoch = next_epoch;
        if !lost_publication {
            let before = device.command_log().len();
            let mut idle_checks = 0;
            assert_eq!(
                Box::pin(c.checkpoint_published_deferred_body_with_admission(
                    &intent,
                    route,
                    epoch,
                    reservation,
                    &device,
                    true,
                    || {
                        idle_checks += 1;
                        idle_checks == 1
                    },
                ))
                .await
                .unwrap(),
                None
            );
            assert_eq!(idle_checks, 2);
            let commands = device.command_log();
            assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
            assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6));
            assert_eq!(
                c.pending_deferred_body(&serial, route, epoch, volume_id, reservation)
                    .await
                    .unwrap(),
                Some(intent.clone())
            );
        }
        // The physical DP/IP write completes but the VCI response fails. FDB
        // must retain the original plan, and recovery must not append DP again.
        device.inject(crate::scsi::onboarding_test_fixture::Fault {
            opcode: crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
            action: crate::scsi::onboarding_test_fixture::FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x29,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        assert!(
            Box::pin(c.checkpoint_published_deferred_body(
                &intent,
                route,
                epoch,
                reservation,
                &device
            ))
            .await
            .is_err()
        );
        assert_eq!(
            c.observed_active_volume_index(&serial, volume_id)
                .await
                .unwrap(),
            base.into()
        );
        assert_eq!(
            c.active_upload_result(&intent.request(), route)
                .await
                .unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
        let original_dp = library.cartridge(barcode).unwrap();
        let settled = Box::pin(c.checkpoint_published_deferred_body(
            &intent,
            route,
            epoch,
            reservation,
            &device,
        ))
        .await
        .unwrap();
        assert_eq!(settled.generation, base.generation + 1);
        assert_eq!(
            library.cartridge(barcode).unwrap().partitions[1].objects,
            original_dp.partitions[1].objects
        );
        let after = library.cartridge(barcode).unwrap();
        assert_eq!(
            Box::pin(c.checkpoint_published_deferred_body(
                &intent,
                route,
                epoch,
                reservation,
                &device
            ))
            .await
            .unwrap(),
            settled
        );
        assert_eq!(
            library.cartridge(barcode).unwrap().partitions[1].objects,
            after.partitions[1].objects
        );
        {
            let tr = c.db.create_trx().unwrap();
            crate::managed_catalog::reservation::require_no_deferred_at(&tr, namespace, volume_id)
                .await
                .unwrap();
        }
        let mounted = LtfsVolume::mount(&device).unwrap();
        assert_eq!(
            ActiveIndexIdentity::from(mounted.committed_index_construct()),
            settled
        );
        let mut actual = Vec::new();
        mounted.read_file_to_writer(&path, &mut actual).unwrap();
        assert_eq!(actual, data);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；双成员原归档及模拟介质"]
fn direct_replica_members_publish_parent_only_after_both_and_recover_deferred_indexes() {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(run_direct_replica_members(false, false, false)))
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[ignore = "isolated FDB and actual native/S3 replica PUT on simulated drives"]
fn ordinary_replica_http_and_s3_publish_only_original_member_proofs() {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(run_direct_replica_members(true, false, false)))
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[ignore = "isolated FDB; synthetic large member proof pages"]
fn large_replica_parent_requires_complete_original_digest_pages() {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(run_direct_replica_members(false, true, false)))
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
#[ignore = "isolated FDB, public HTTP/S3 and two simulated drive actors"]
fn ordinary_http_write_fault_leaves_independent_drive_writable() {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(run_direct_replica_members(true, false, true)))
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn run_direct_replica_members(api: bool, large: bool, independent_fault: bool) {
    use crate::ltfs::{
        mkltfs::{MkltfsOptions, mkltfs},
        volume::LtfsVolume,
    };
    use crate::managed_catalog::drive_ownership::{
        DriveReadOwner, Phase, Record, owner_key, store,
    };
    use crate::replicated_pool::{CreateReplicatedPool, ReplicatedArchive, ReplicatedPoolMember};
    use crate::scsi::onboarding_test_fixture::{LogicalObject, SimCartridge, SimLibrary};
    use crate::scsi::reservation::fence;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let parent = Uuid::new_v4();
    let mut members = Vec::new();
    let mut media = Vec::new();
    let mut routes = std::collections::BTreeMap::new();
    let root = std::env::temp_dir().join(format!("replica-direct-{parent}"));
    std::fs::create_dir(&root).unwrap();
    for member in 0..2 {
        let (serial, route, pool) = fixture(&c).await;
        let ns = route.route.namespace;
        let drive = format!("DRV-{ns}");
        let library = SimLibrary::new(1, 2, 1);
        let barcode = if member == 0 { "DR0001L8" } else { "DR0002L8" };
        library
            .insert_cartridge(SimCartridge::blank(barcode, 8 << 30), 0)
            .unwrap();
        library.load_into_drive(barcode, 0).unwrap();
        let device = if api {
            library.drive_as(0, 1)
        } else {
            library.drive(0)
        };
        device.fixture_set_execution_guard(Some((101, 42)));
        let volume_id = mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let owner = DriveReadOwner {
            drive: drive.clone(),
            claim: DeviceClaim {
                node: 1,
                round: 101,
            },
            volume: volume_id,
        };
        let reservation = owner.claim.reservation();
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let base = volume.verified_committed_index_construct().unwrap();
        let last = volume.recovery().dp.last_index.as_ref().unwrap();
        let cartridge = library.cartridge(barcode).unwrap();
        let xml = cartridge.partitions[1].objects
            [last.start_block as usize..last.end_block as usize]
            .iter()
            .flat_map(|object| {
                let LogicalObject::Record(bytes) = object else {
                    panic!("index record")
                };
                bytes.iter().copied()
            })
            .collect::<Vec<_>>();
        let expected = ExpectedIndex {
            volume_uuid: volume_id,
            generation: base.generation,
            location: base.location,
            sha256: base.sha256,
        };
        let path = root.join(format!("index-{member}.sqlite"));
        ImportSpool::build(&xml[..], &path, expected).unwrap();
        let spool = ImportSpool::open(&path, expected).unwrap();
        let proof = TapeImportSource {
            identity: spool.identity().clone(),
            files: 0,
            paths: spool.candidate_stats().entries,
        };
        let import = start_target(&c, &serial, route, pool.id, 100, barcode, ("/", true)).await;
        project(&c, &import, 100, &spool, &proof).await;
        c.finish_tape_import(&import, 100, &proof).await.unwrap();
        let tr = c.db.create_trx().unwrap();
        let mut devices = vec![serial.clone(), drive.clone()];
        devices.sort();
        crate::managed_catalog::control::management::handoff::drive::publish_native_activation_at(
            &tr, ns, &serial, &devices,
        )
        .unwrap();
        let mut active = routing::encode_active(route);
        active[0] = routing::DRIVE_ROUTE_VERSION;
        tr.set(&routing::active_key(&serial), &active);
        store(
            &tr,
            &owner_key(ns, &serial, &drive),
            Record {
                claim: owner.claim,
                phase: Phase::Reading { volume: volume_id },
                densities: if api {
                    crate::tape::recall_density(0x5e)
                } else {
                    1
                },
                write_densities: if api {
                    crate::tape::recall_density(0x5e)
                } else {
                    1
                },
                write_after_unix_ms: None,
                recall_mount: None,
                identity_wait: false,
            },
        )
        .unwrap();
        tr.commit().await.unwrap();
        let epoch = c.bind_volume_writer(&serial, route, &owner).await.unwrap();
        c.record_drive_write_space(
            &serial,
            route,
            epoch,
            base.into(),
            if large { 128 << 30 } else { 8 << 30 },
            Mounted(volume.append_position()),
        )
        .await
        .unwrap();
        drop(volume);
        members.push(ReplicatedPoolMember {
            library_serial: serial.clone(),
            namespace: ns,
            logical_library: None,
            pool_id: pool.id,
            name: format!("direct-{member}"),
            tapes: vec![],
            confirm_format: false,
        });
        routes.insert(serial.clone(), route);
        media.push((serial, route, pool.id, library, owner, epoch, barcode, base));
    }
    if !independent_fault {
        c.fixture_attach_replica_members(CreateReplicatedPool {
            version: 1,
            id: parent,
            name: format!("direct-{parent}"),
            created_at_millis: 1,
            members,
        })
        .await;
    }
    if api {
        let catalog = std::sync::Arc::new(c);
        let mut fixtures = Vec::new();
        for (serial, route, pool, library, owner, epoch, _barcode, base) in media {
            let eod = LtfsVolume::mount(&library.drive_as(0, 1))
                .unwrap()
                .append_position();
            catalog
                .confirm_recovered_writer(&serial, route, epoch, base.into(), eod)
                .await
                .unwrap();
            fixtures.push((
                crate::daemon::executor::DeviceCatalog {
                    catalog: catalog.clone(),
                    serial,
                    route,
                    storage: Default::default(),
                },
                owner,
                epoch,
                pool,
                library,
                base.generation,
            ));
        }
        crate::daemon::drive::fixture_multi_drive_http(
            catalog,
            (!independent_fault).then_some(parent),
            routes,
            fixtures,
            root.clone(),
        )
        .await;
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    if large {
        let operation = Uuid::new_v4();
        let archive = ReplicatedArchive {
            operation,
            path: "/large".into(),
            previous: None,
            size: MAX_UPLOAD_DIGEST_BYTES + crate::tape::commands::BATCH_RECORD_BYTES as u64,
            sha256: [0xa5; 32],
        };
        c.admit_replica_archive(parent, &archive, &routes)
            .await
            .unwrap();
        let mut originals = Vec::new();
        let mut first_copy = None;
        for (serial, route, pool, library, owner, epoch, barcode, _) in &media {
            let original = c
                .replica_upload(parent, operation, *pool, &routes)
                .await
                .unwrap()
                .unwrap();
            let intent = c
                .prepare_active_upload(serial, *route, *epoch, barcode, &original.spec)
                .await
                .unwrap();
            c.pin_drive_replica_upload(parent, operation, &intent, *route)
                .await
                .unwrap();
            let device = library.drive(0);
            let mut volume = LtfsVolume::mount(&device).unwrap();
            volume.set_reservation_guard(Some(owner.claim.reservation()));
            let start = volume.body_append_start().unwrap();
            let admission =
                BodyAppendAdmission::new_deferred(*route, Uuid::new_v4(), &start, &intent).unwrap();
            c.reserve_active_body_file(&intent, &admission)
                .await
                .unwrap();
            c.fixture_register_durable_body_debt(&admission)
                .await
                .unwrap();
            assert_eq!(
                c.fixture_publish_deferred_body(&intent).await.unwrap(),
                PublishOutcome::Applied(1)
            );
            originals.push(intent);
            if originals.len() == 1 {
                let job = c
                    .replica_archive_status(parent, operation, false, &routes)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(job["status"], "waiting");
                let commit = job["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|member| member["commit"].as_object())
                    .unwrap();
                first_copy = Some(Uuid::parse_str(commit["copy_id"].as_str().unwrap()).unwrap());
            }
        }
        let first_copy = first_copy.unwrap();
        let key = copy_key(originals[0].namespace, originals[0].file_id, first_copy);
        let tr = c.db.create_trx().unwrap();
        let saved = tr.get(&key, false).await.unwrap().unwrap();
        let mut changed = decode_copy(&saved).unwrap();
        changed.origin = CopyOrigin::FileRequest {
            request_epoch: originals[0].request_epoch,
        };
        changed.volume_generation = originals[0].volume_generation;
        tr.set(&key, &encode_physical_copy(&changed).unwrap());
        tr.commit().await.unwrap();
        assert!(
            c.replica_archive_status(parent, operation, false, &routes)
                .await
                .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        tr.set(&key, &saved);
        tr.commit().await.unwrap();
        // Both body receipts exist. Damage to the first, already acknowledged,
        // immutable digest leaf must still prevent the parent publication.
        c.fixture_toggle_deferred_digest_page(&originals[0])
            .await
            .unwrap();
        assert!(
            c.replica_archive_status(parent, operation, false, &routes)
                .await
                .is_err()
        );
        assert!(
            c.replica_file(parent, &archive.path, Some(&routes))
                .await
                .unwrap()
                .is_none()
        );
        c.fixture_toggle_deferred_digest_page(&originals[0])
            .await
            .unwrap();
        let job = c
            .replica_archive_status(parent, operation, false, &routes)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(job["status"], "committed");
        assert_eq!(
            c.replica_archive_status(parent, operation, false, &routes)
                .await
                .unwrap()
                .unwrap(),
            job
        );
        c.fixture_remove_deferred_digest_page(&originals[1])
            .await
            .unwrap();
        // The original terminal parent receipt is immutable after publication.
        assert_eq!(
            c.replica_archive_status(parent, operation, false, &routes)
                .await
                .unwrap()
                .unwrap(),
            job
        );
        std::fs::remove_dir_all(root).unwrap();
        return;
    }
    let operation = Uuid::new_v4();
    let data = vec![0x56; 8 << 20];
    let archive = ReplicatedArchive {
        operation,
        path: "/body".into(),
        previous: None,
        size: data.len() as u64,
        sha256: Sha256::digest(&data).into(),
    };
    let job = c
        .admit_replica_archive(parent, &archive, &routes)
        .await
        .unwrap();
    assert_eq!(job["status"], "waiting");
    let mut intents = Vec::new();
    for (serial, route, pool, library, owner, epoch, barcode, base) in &media {
        let device = library.drive(0);
        let reservation = owner.claim.reservation();
        let upload = c
            .replica_upload(parent, operation, *pool, &routes)
            .await
            .unwrap()
            .unwrap();
        let intent = c
            .prepare_active_upload(serial, *route, *epoch, barcode, &upload.spec)
            .await
            .unwrap();
        c.pin_drive_replica_upload(parent, operation, &intent, *route)
            .await
            .unwrap();
        assert_eq!(
            c.check_active_write_group(serial, *route, *epoch, std::slice::from_ref(&intent))
                .await
                .unwrap(),
            vec![false],
        );
        let mut other_request = intent.clone();
        other_request.expected_digest = ContentDigest::Sha256([0xAB; 32]);
        assert!(
            c.check_active_write_group(serial, *route, *epoch, &[intent.clone(), other_request])
                .await
                .is_err(),
        );
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        volume.set_hash_policy(crate::ltfs::volume::HashPolicy {
            md5: true,
            sha256: true,
        });
        let start = volume.body_append_start().unwrap();
        let admission =
            BodyAppendAdmission::new_deferred_group(*route, Uuid::new_v4(), &start, &intent)
                .unwrap();
        c.reserve_active_deferred_group(std::slice::from_ref(&admission))
            .await
            .unwrap();
        let (source, producer) = crate::daemon::executor::fixture_direct_reader(data.clone(), None);
        let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
            source,
            archive.size,
            ContentDigest::Sha256(archive.sha256),
        )
        .unwrap();
        let path = intent.ltfs_path().unwrap();
        volume
            .append_deferred_managed_file(&path, &mut reader, None, archive.size, 8, reservation)
            .unwrap();
        let digests = reader.finish().unwrap();
        producer.join().unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, &path, &intent).unwrap();
        let written = admission
            .require_written(&volume, &path, &prepared.receipt)
            .unwrap();
        let member = crate::managed_catalog::PreparedDeferredMember::capture(
            written,
            &volume,
            volume.index(),
            digests,
        )
        .unwrap();
        c.register_deferred_group(&mut volume, &[member])
            .await
            .unwrap();
        assert_eq!(
            c.publish_deferred_group(&intent).await.unwrap(),
            vec![PublishOutcome::Applied(1)]
        );
        assert_eq!(
            c.observed_active_volume_index(serial, owner.volume)
                .await
                .unwrap(),
            (*base).into()
        );
        if intents.is_empty() {
            c.fixture_toggle_group_manifest(&intent).await.unwrap();
            assert!(
                c.replica_archive_status(parent, operation, false, &routes)
                    .await
                    .is_err()
            );
            assert!(
                c.replica_file(parent, "/body", Some(&routes))
                    .await
                    .unwrap()
                    .is_none()
            );
            c.fixture_toggle_group_manifest(&intent).await.unwrap();
            let key = head_key(intent.namespace, intent.file_id);
            let tr = c.db.create_trx().unwrap();
            let saved_head = tr.get(&key, false).await.unwrap().unwrap().to_vec();
            tr.clear(&key);
            tr.commit().await.unwrap();
            assert!(
                c.replica_archive_status(parent, operation, false, &routes)
                    .await
                    .is_err()
            );
            let tr = c.db.create_trx().unwrap();
            tr.set(&key, &saved_head);
            tr.commit().await.unwrap();
            // Parent first observes this member only after its exact checkpoint
            // has settled; the second member still uses live registered debt.
            drop(volume);
            library.power_cut();
            fence(&device, reservation).unwrap();
            Box::pin(c.checkpoint_published_deferred_body(
                &intent,
                *route,
                *epoch,
                reservation,
                &device,
            ))
            .await
            .unwrap();
        } else {
            drop(volume);
            library.power_cut();
            fence(&device, reservation).unwrap();
        }
        let job = c
            .replica_archive_status(parent, operation, false, &routes)
            .await
            .unwrap()
            .unwrap();
        intents.push(intent);
        if intents.len() == 1 {
            assert_eq!(job["status"], "waiting");
            assert!(
                c.replica_file(parent, "/body", Some(&routes))
                    .await
                    .unwrap()
                    .is_none()
            );
        } else {
            assert_eq!(job["status"], "committed");
            assert_eq!(
                job["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|row| !row["commit"].is_null())
                    .count(),
                2
            );
        }
    }
    let parent_file = c
        .replica_file(parent, "/body", Some(&routes))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parent_file.copies.len(), 2);
    for ((serial, route, _, library, owner, epoch, _, base), intent) in media.iter().zip(&intents) {
        let device = library.drive(0);
        let reservation = owner.claim.reservation();
        let selected = parent_file
            .copies
            .iter()
            .find(|copy| copy.serial == *serial)
            .unwrap();
        let source = c
            .resolve_replica_read_on_drive(selected, *route, owner)
            .await
            .unwrap();
        assert!(matches!(
            source.copy().origin,
            CopyOrigin::DeferredBody { .. }
        ));
        let layout = source.body_layout(&c, 1 << 20).await.unwrap().unwrap();
        let mounted = LtfsVolume::mount(&device).unwrap();
        let mut actual = Vec::new();
        crate::ltfs::volume::read_extent_plan_to_writer(
            &device,
            mounted.label(),
            &intent.ltfs_path().unwrap(),
            archive.size,
            layout.extents().iter().cloned().map(Ok),
            &mut actual,
        )
        .unwrap();
        assert_eq!(actual, data);
        drop(mounted);
        let settled = Box::pin(c.checkpoint_published_deferred_body(
            intent,
            *route,
            *epoch,
            reservation,
            &device,
        ))
        .await
        .unwrap();
        assert_eq!(settled.generation, base.generation + 1);
        assert!(
            c.pending_deferred_body(serial, *route, *epoch, owner.volume, reservation)
                .await
                .unwrap()
                .is_none()
        );
    }
    // A malformed or disconnected direct member may already have written a
    // prefix. Parent cancellation retains its exact Q and cannot complete.
    let cancelled = ReplicatedArchive {
        operation: Uuid::new_v4(),
        path: "/cancelled".into(),
        ..archive.clone()
    };
    c.admit_replica_archive(parent, &cancelled, &routes)
        .await
        .unwrap();
    let (serial, route, pool, library, owner, epoch, barcode, _) = &media[0];
    let device = library.drive(0);
    let reservation = owner.claim.reservation();
    let upload = c
        .replica_upload(parent, cancelled.operation, *pool, &routes)
        .await
        .unwrap()
        .unwrap();
    let intent = c
        .prepare_active_upload(serial, *route, *epoch, barcode, &upload.spec)
        .await
        .unwrap();
    c.pin_drive_replica_upload(parent, cancelled.operation, &intent, *route)
        .await
        .unwrap();
    let mut volume = LtfsVolume::mount(&device).unwrap();
    volume.set_reservation_guard(Some(reservation));
    let start = volume.body_append_start().unwrap();
    c.record_drive_write_space(
        serial,
        *route,
        *epoch,
        start.index.into(),
        8 << 30,
        Mounted(start.block),
    )
    .await
    .unwrap();
    let admission =
        BodyAppendAdmission::new_deferred_group(*route, Uuid::new_v4(), &start, &intent).unwrap();
    c.reserve_active_deferred_group(std::slice::from_ref(&admission))
        .await
        .unwrap();
    let original_blocks = library.cartridge(barcode).unwrap().partitions[1]
        .objects
        .len();
    let witness = library.clone();
    let barcode = (*barcode).to_owned();
    let (source, producer) = crate::daemon::executor::fixture_direct_reader(
        data.clone(),
        Some(Box::new(move || {
            witness.cartridge(&barcode).unwrap().partitions[1]
                .objects
                .len()
                > original_blocks
        })),
    );
    let mut reader = crate::managed_catalog::DeferredUploadDigests::new(
        source,
        cancelled.size,
        ContentDigest::Sha256(cancelled.sha256),
    )
    .unwrap();
    let path = intent.ltfs_path().unwrap();
    let before = device.command_log().len();
    assert!(
        volume
            .append_deferred_managed_file(&path, &mut reader, None, cancelled.size, 0, reservation)
            .is_err()
    );
    producer.join().unwrap();
    assert!(device.command_log()[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
    let status = c
        .replica_archive_status(parent, cancelled.operation, true, &routes)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status["status"], "cancelling");
    assert!(
        status["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|member| member["commit"].is_null())
    );
    assert!(
        c.replica_file(parent, "/cancelled", Some(&routes))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        c.pending_deferred_body(serial, *route, *epoch, owner.volume, reservation)
            .await
            .unwrap(),
        Some(intent)
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；写驱接管后的迟到隔离证据，无设备访问"]
async fn late_fault_from_original_writer_after_rebind() {
    use crate::managed_catalog::WriteFault;
    use crate::managed_catalog::drive_ownership::{
        DriveReadOwner, Phase, Record, owner_key, store,
    };
    use crate::managed_catalog::write_isolation::{WriteRecoveryEvidence, WriteRestrictionScope};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let c = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, route, pool) = fixture(&c).await;
    let ns = route.route.namespace;
    let drive = format!("DRV-{ns}");
    let other_drive = format!("ALT-{ns}");
    let volume = Uuid::new_v4();
    let root = std::env::temp_dir().join(format!("late-write-fault-{ns}"));
    std::fs::create_dir(&root).unwrap();
    let (spool, proof) = source_at(&root, volume, 1, &[]);
    let import = start_target(&c, &serial, route, pool.id, 100, "LATE01L8", ("/", true)).await;
    project(&c, &import, 100, &spool, &proof).await;
    c.finish_tape_import(&import, 100, &proof).await.unwrap();
    let original = DriveReadOwner {
        drive: drive.clone(),
        claim: DeviceClaim {
            node: 1,
            round: 101,
        },
        volume,
    };
    let successor = DriveReadOwner {
        claim: DeviceClaim {
            node: 2,
            round: 102,
        },
        ..original.clone()
    };
    let record = |claim| Record {
        claim,
        phase: Phase::Reading { volume },
        densities: 1,
        write_densities: 1,
        write_after_unix_ms: None,
        recall_mount: None,
        identity_wait: false,
    };
    let tr = c.db.create_trx().unwrap();
    let mut devices = vec![serial.clone(), drive.clone(), other_drive.clone()];
    devices.sort();
    crate::managed_catalog::control::management::handoff::drive::publish_native_activation_at(
        &tr, ns, &serial, &devices,
    )
    .unwrap();
    let mut active = routing::encode_active(route);
    active[0] = routing::DRIVE_ROUTE_VERSION;
    tr.set(&routing::active_key(&serial), &active);
    store(&tr, &owner_key(ns, &serial, &drive), record(original.claim)).unwrap();
    tr.commit().await.unwrap();
    let original_epoch = c
        .bind_volume_writer(&serial, route, &original)
        .await
        .unwrap();
    let tr = c.db.create_trx().unwrap();
    store(
        &tr,
        &owner_key(ns, &serial, &drive),
        record(successor.claim),
    )
    .unwrap();
    tr.commit().await.unwrap();
    // A rejected admission must leave the original writer and epoch counter
    // intact even when a durable history record cannot be decoded.
    let counter = [PREFIX, b"drive-write-epoch/1/", ns.as_bytes()].concat();
    let writer = [
        PREFIX,
        b"drive-write-owner/1/",
        ns.as_bytes(),
        volume.as_bytes(),
    ]
    .concat();
    let history = [
        PREFIX,
        b"drive-write-fault-authority/1/",
        ns.as_bytes(),
        volume.as_bytes(),
    ]
    .concat();
    let tr = c.db.create_trx().unwrap();
    let original_counter = tr.get(&counter, false).await.unwrap().unwrap().to_vec();
    let original_writer = tr.get(&writer, false).await.unwrap().unwrap().to_vec();
    let original_history = tr.get(&history, false).await.unwrap().unwrap().to_vec();
    tr.set(&history, b"malformed history");
    tr.commit().await.unwrap();
    assert!(
        c.bind_volume_writer(&serial, route, &successor)
            .await
            .is_err()
    );
    let tr = c.db.create_trx().unwrap();
    assert_eq!(
        tr.get(&counter, false).await.unwrap().unwrap().as_ref(),
        original_counter
    );
    assert_eq!(
        tr.get(&writer, false).await.unwrap().unwrap().as_ref(),
        original_writer
    );
    assert_eq!(
        tr.get(&history, false).await.unwrap().unwrap().as_ref(),
        b"malformed history"
    );
    tr.set(&history, &original_history);
    tr.commit().await.unwrap();
    let successor_epoch = c
        .bind_volume_writer(&serial, route, &successor)
        .await
        .unwrap();
    assert_ne!(original_epoch, successor_epoch);
    let error = TapeMonitorError {
        operation: "write".into(),
        cdb: vec![10, 0, 0, 0, 0, 0],
        observed_at: crate::ltfs::label::ltfs_time_now(),
        status: Some(2),
        sense_key: Some(4),
        asc: Some(0x44),
        ascq: Some(0),
        raw_sense: vec![0x72, 4, 0x44, 0, 0, 0, 0, 0],
        received_sense_len: 8,
        message: "模拟硬件错误".into(),
    };
    let report = |owner: &DriveReadOwner, epoch, event, fault| {
        // Returned futures own the exact issuing identity rather than
        // re-reading the current drive assignment.
        let owner = owner.clone();
        let c = &c;
        let serial = &serial;
        let error = &error;
        async move {
            c.record_write_isolation(
                serial,
                route,
                &owner,
                Some(epoch),
                event,
                fault,
                error,
                None,
            )
            .await
        }
    };
    let wrong_owner = [
        DriveReadOwner {
            volume: Uuid::new_v4(),
            ..original.clone()
        },
        DriveReadOwner {
            drive: other_drive.clone(),
            ..original.clone()
        },
        DriveReadOwner {
            claim: DeviceClaim {
                node: 2,
                round: original.claim.round,
            },
            ..original.clone()
        },
        DriveReadOwner {
            claim: DeviceClaim {
                node: 1,
                round: original.claim.round - 1,
            },
            ..original.clone()
        },
    ];
    for wrong in &wrong_owner {
        assert!(
            report(wrong, original_epoch, Uuid::new_v4(), WriteFault::Drive)
                .await
                .is_err()
        );
    }
    assert!(
        report(
            &original,
            successor_epoch,
            Uuid::new_v4(),
            WriteFault::Drive
        )
        .await
        .is_err()
    );
    assert!(
        c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );

    // Late path evidence restricts the old node only, after the newer writer
    // is already durably installed. It never delegates authority to the old lane.
    report(&original, original_epoch, Uuid::new_v4(), WriteFault::Path)
        .await
        .unwrap();
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 1)
            .await
            .unwrap()
    );
    assert!(
        c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    assert!(
        c.require_volume_writer(&serial, route, original_epoch, volume)
            .await
            .is_err()
    );

    let old_event = Uuid::new_v4();
    report(&original, original_epoch, old_event, WriteFault::Drive)
        .await
        .unwrap();
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    assert!(
        c.drive_path_write_eligible(&serial, route, &other_drive, 2)
            .await
            .unwrap()
    );

    let new_event = Uuid::new_v4();
    report(&successor, successor_epoch, new_event, WriteFault::Drive)
        .await
        .unwrap();
    let scope = WriteRestrictionScope::Drive(drive.clone());
    let current = c.active_write_restriction(&scope).await.unwrap().unwrap();
    report(&original, original_epoch, old_event, WriteFault::Drive)
        .await
        .unwrap();
    assert_eq!(
        c.active_write_restriction(&scope).await.unwrap().unwrap(),
        current
    );
    let mut oversized = error.clone();
    oversized.message = "x".repeat(16_384);
    assert!(
        c.record_write_isolation(
            &serial,
            route,
            &original,
            Some(original_epoch),
            Uuid::new_v4(),
            WriteFault::Drive,
            &oversized,
            None,
        )
        .await
        .is_err()
    );
    assert_eq!(
        c.active_write_restriction(&scope).await.unwrap().unwrap(),
        current
    );
    let delayed_event = Uuid::new_v4();
    report(&original, original_epoch, delayed_event, WriteFault::Drive)
        .await
        .unwrap();
    let view = c
        .active_drive_write_restrictions(&serial, route, &drive)
        .await
        .unwrap();
    assert_eq!(view["device"]["event"], new_event.to_string());
    assert_eq!(view["device"]["review_revision"], delayed_event.to_string());
    let recovery = WriteRecoveryEvidence {
        claim: successor.claim,
        drive: drive.clone(),
        volume,
        diagnostic: "模拟原命令已核实".into(),
        volume_tail: None,
        pr: crate::scsi::reservation::PrStatus {
            generation: 12,
            keys: vec![successor.claim.reservation().0],
            holder: Some((
                successor.claim.reservation().0,
                crate::scsi::reservation::PR_TYPE_EXCLUSIVE_ACCESS,
            )),
        },
    };
    assert!(
        c.reenter_write_resource(&serial, route, &successor, &current, &recovery)
            .await
            .is_err()
    );
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    let reviewed = c.active_write_restriction(&scope).await.unwrap().unwrap();
    c.reenter_write_resource(&serial, route, &successor, &reviewed, &recovery)
        .await
        .unwrap();
    assert!(
        c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 1)
            .await
            .unwrap()
    );
    report(&original, original_epoch, delayed_event, WriteFault::Drive)
        .await
        .unwrap();
    assert!(
        c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );

    // Repeated valid rebinds keep bounded provenance. Once the original
    // binding ages out, an unproven old claim cannot change any eligibility.
    let mut recent = Vec::new();
    for round in 103..=120 {
        let later = DriveReadOwner {
            claim: DeviceClaim { node: 2, round },
            ..successor.clone()
        };
        let tr = c.db.create_trx().unwrap();
        store(&tr, &owner_key(ns, &serial, &drive), record(later.claim)).unwrap();
        tr.commit().await.unwrap();
        let epoch = c.bind_volume_writer(&serial, route, &later).await.unwrap();
        if round >= 119 {
            recent.push((later, epoch));
        }
    }
    assert!(
        report(&original, original_epoch, Uuid::new_v4(), WriteFault::Drive)
            .await
            .is_err()
    );
    assert!(
        c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    // An accepted maximum-length active event must still admit an older
    // distinct report and invalidate its outstanding review.
    let (older, older_epoch) = &recent[0];
    let (latest, latest_epoch) = &recent[1];
    report(latest, *latest_epoch, Uuid::new_v4(), WriteFault::Drive)
        .await
        .unwrap();
    let small = c
        .active_drive_write_restrictions(&serial, route, &drive)
        .await
        .unwrap();
    let mut maximum = error.clone();
    maximum
        .message
        .push_str(&"x".repeat(16_384 - serde_json::to_vec(&small["device"]).unwrap().len()));
    let maximum_event = Uuid::new_v4();
    c.record_write_isolation(
        &serial,
        route,
        latest,
        Some(*latest_epoch),
        maximum_event,
        WriteFault::Drive,
        &maximum,
        None,
    )
    .await
    .unwrap();
    let maximal = c
        .active_drive_write_restrictions(&serial, route, &drive)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_vec(&maximal["device"]).unwrap().len(),
        16_384
    );
    let maximal_review = c.active_write_restriction(&scope).await.unwrap().unwrap();
    let later_fault = Uuid::new_v4();
    report(older, *older_epoch, later_fault, WriteFault::Drive)
        .await
        .unwrap();
    let revised = c
        .active_drive_write_restrictions(&serial, route, &drive)
        .await
        .unwrap();
    assert_eq!(revised["device"]["event"], maximum_event.to_string());
    assert_eq!(
        revised["device"]["review_revision"],
        later_fault.to_string()
    );
    assert_ne!(
        c.active_write_restriction(&scope).await.unwrap().unwrap(),
        maximal_review
    );
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    // The maximum accepted original diagnostic must still be reviewable.
    // Exercise the maximum diagnostic length with JSON escaping as well as
    // the extra revision retained after a delayed fault.
    let recovery = WriteRecoveryEvidence {
        claim: latest.claim,
        pr: crate::scsi::reservation::PrStatus {
            generation: 13,
            keys: vec![latest.claim.reservation().0],
            holder: Some((
                latest.claim.reservation().0,
                crate::scsi::reservation::PR_TYPE_EXCLUSIVE_ACCESS,
            )),
        },
        diagnostic: format!("review {}", "\u{0000}".repeat(2041)),
        ..recovery
    };
    assert!(
        c.reenter_write_resource(&serial, route, latest, &maximal_review, &recovery)
            .await
            .is_err()
    );
    let review = c.active_write_restriction(&scope).await.unwrap().unwrap();
    c.reenter_write_resource(&serial, route, latest, &review, &recovery)
        .await
        .unwrap();
    // Lost response replay must return the same success, preserving all raw
    // fault evidence, the late review revision, and the separate node path.
    c.reenter_write_resource(&serial, route, latest, &review, &recovery)
        .await
        .unwrap();
    let resolved = c
        .active_drive_write_restrictions(&serial, route, &drive)
        .await
        .unwrap();
    assert_eq!(
        resolved["device"]["evidence"],
        revised["device"]["evidence"]
    );
    assert_eq!(
        resolved["device"]["review_revision"],
        later_fault.to_string()
    );
    assert_eq!(
        resolved["device"]["resolution"]["diagnostic"],
        recovery.diagnostic
    );
    assert!(
        c.drive_path_write_eligible(&serial, route, &drive, 2)
            .await
            .unwrap()
    );
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 1)
            .await
            .unwrap()
    );
    // A controlled volume review must agree with the FDB's previously
    // confirmed physical append tail, even for the exact same index identity.
    let tr = c.db.create_trx().unwrap();
    let (_, head) = active_volume::observed_at(&tr, &serial, volume)
        .await
        .unwrap();
    let eod = head.location.start_block + 2;
    c.confirm_recovered_writer(&serial, route, *latest_epoch, head, eod)
        .await
        .unwrap();
    report(latest, *latest_epoch, Uuid::new_v4(), WriteFault::Volume)
        .await
        .unwrap();
    let medium = WriteRestrictionScope::Volume(volume);
    let review = c.active_write_restriction(&medium).await.unwrap().unwrap();
    let mut index = Vec::new();
    active_volume::encode_index(&mut index, head);
    let mut volume_recovery = WriteRecoveryEvidence {
        diagnostic: "模拟物理卷尾复核".into(),
        volume_tail: Some((index.clone(), eod + 1)),
        ..recovery
    };
    assert!(
        c.reenter_write_resource(&serial, route, latest, &review, &volume_recovery)
            .await
            .is_err()
    );
    assert_eq!(
        c.active_write_restriction(&medium).await.unwrap().unwrap(),
        review
    );
    volume_recovery.volume_tail = Some((index, eod));
    c.reenter_write_resource(&serial, route, latest, &review, &volume_recovery)
        .await
        .unwrap();
    c.verify_append_tail(&serial, route, *latest_epoch, head, eod)
        .await
        .unwrap();
    assert!(
        !c.drive_path_write_eligible(&serial, route, &drive, 1)
            .await
            .unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(feature = "hardware-fault-tests")]
struct PerfDigest(Sha256, u64);

#[cfg(feature = "hardware-fault-tests")]
impl std::io::Write for PerfDigest {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        self.1 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
