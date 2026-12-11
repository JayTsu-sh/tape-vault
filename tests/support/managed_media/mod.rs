//! Isolated FDB + two simulated drives. No physical device path is accepted.
use super::*;

const BARCODES: [&str; 4] = ["READA0L8", "READA1L8", "READB0L8", "READA2L9"];

struct Fixture {
    root: std::path::PathBuf,
    library: SimLibrary,
    catalog: Arc<ManagedCatalog>,
    serial: String,
    route: ActiveLibraryRoute,
    pools: [Uuid; 2],
}

async fn fixture_with_objects(cluster: &str, objects: &[String]) -> Fixture {
    fixture_with_extra_pool(cluster, objects, None).await
}

async fn fixture_with_extra_pool(
    cluster: &str,
    objects: &[String],
    empty_pool: Option<Uuid>,
) -> Fixture {
    fixture_with_pool_layout(cluster, objects, empty_pool, 1, 64 << 10).await
}

async fn fixture_with_pool_layout(
    cluster: &str,
    objects: &[String],
    empty_pool: Option<Uuid>,
    third_tape_pool: usize,
    block_size: u32,
) -> Fixture {
    let catalog = ManagedCatalog::open(Some(cluster)).unwrap();
    let namespace = Uuid::new_v4();
    let pools = [Uuid::new_v4(), Uuid::new_v4()];
    let serial = format!("SIM-SCHEDULE-{namespace}");
    let root = std::env::temp_dir().join(format!("tape-rs-fdb-scheduling-{namespace}"));
    fs::create_dir(&root).unwrap();
    eprintln!("fdb_schedule_fixture_workspace={}", root.display());
    let library = SimLibrary::new(2, 8, 1);
    library.enable_changer_pr();
    let snapshot = root.join("snapshot.db");
    let db = rusqlite::Connection::open(&snapshot).unwrap();
    db.execute_batch(
        "CREATE TABLE meta(k TEXT PRIMARY KEY,v INTEGER NOT NULL);
         CREATE TABLE pools(uuid TEXT PRIMARY KEY,name TEXT NOT NULL,file_limit INTEGER NOT NULL);
         CREATE TABLE tapes(barcode TEXT PRIMARY KEY,pool_uuid TEXT NOT NULL,
           volume_uuid TEXT NOT NULL,generation INTEGER NOT NULL,
           files INTEGER NOT NULL DEFAULT 0,bytes_used INTEGER NOT NULL DEFAULT 0,
           bytes_written INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE files(pool_uuid TEXT NOT NULL,path TEXT NOT NULL,barcode TEXT NOT NULL,
           generation INTEGER NOT NULL,length INTEGER NOT NULL,sha256 TEXT NOT NULL,
           ver_round INTEGER NOT NULL,ver_seq INTEGER NOT NULL,deleted INTEGER NOT NULL,
           metadata TEXT NOT NULL,PRIMARY KEY(pool_uuid,path));
         CREATE TABLE staging(barcode TEXT NOT NULL);
         CREATE TABLE file_tasks(pool_uuid TEXT NOT NULL,task INTEGER NOT NULL,
           round INTEGER NOT NULL,path TEXT NOT NULL,status TEXT NOT NULL,
           generation INTEGER,reason TEXT NOT NULL DEFAULT '');
         INSERT INTO meta(k,v) VALUES('applied_index',92),('catalog_frozen_index',90);",
    )
    .unwrap();

    assert!(catalog.begin_managed_import(namespace).await.unwrap());
    assert_eq!(
        catalog
            .register_physical_library(namespace, &serial)
            .await
            .unwrap(),
        ControlOutcome::Created
    );
    assert!(catalog.advance_owner_epoch(&serial, 10).await.unwrap());
    for (i, pool) in pools.iter().chain(empty_pool.iter()).enumerate() {
        let name = format!("pool-{i}");
        db.execute(
            "INSERT INTO pools(uuid,name,file_limit) VALUES(?1,?2,1000000)",
            rusqlite::params![pool.to_string(), name],
        )
        .unwrap();
        assert_eq!(
            catalog
                .create_pool(
                    namespace,
                    &PoolRecord {
                        created_at_millis: 1_793_405_000_123,
                        library_serial: serial.clone(),
                        id: *pool,
                        name,
                        file_limit: 1_000_000,
                        policy: PoolPolicy::default(),
                        revision: 1
                    }
                )
                .await
                .unwrap(),
            ControlOutcome::Created
        );
    }
    let mut entries = Vec::new();
    for (i, barcode) in BARCODES.into_iter().enumerate() {
        let pool = pools[if i == 2 { third_tape_pool } else { 0 }];
        library
            .insert_cartridge(SimCartridge::blank(barcode, 128 << 20), i)
            .unwrap();
        library.load_into_drive(barcode, 0).unwrap();
        let drive = library.drive(0);
        mkltfs(
            &drive,
            &MkltfsOptions {
                volume_id: format!("READ{i:02}"),
                block_size,
                ..Default::default()
            },
        )
        .unwrap();
        let mut volume = LtfsVolume::mount(&drive).unwrap();
        if i == 0 && !objects.is_empty() {
            for path in objects {
                let content = path
                    .strip_prefix("/file-")
                    .map(|id| format!("content-{id}").into_bytes())
                    .unwrap_or_else(|| b"object".to_vec());
                if path == "/k0000" {
                    let padding = "x".repeat(2_000_000);
                    volume.append_file_with_xattrs(path, &mut content.as_slice(), &[
                        ("tapers.s3.headers", r#"{"content-type":"text/plain","cache-control":"max-age=60","x-amz-meta-origin":"fdb-test"}"#),
                        ("unrelated-large-attribute", &padding),
                    ]).unwrap();
                } else {
                    volume.append_file(path, &mut content.as_slice()).unwrap();
                }
            }
            volume.commit().unwrap();
        }
        let baseline = ActiveIndexIdentity::from(volume.committed_index_construct());
        let xml = volume.index().to_xml().unwrap();
        if i == 0 && !objects.is_empty() {
            for record in tape_rs::ltfs::index_projection::project_volume_index(volume.index()).0 {
                db.execute("INSERT INTO files(pool_uuid,path,barcode,generation,length,sha256,ver_round,ver_seq,deleted,metadata) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)", rusqlite::params![pool.to_string(), record.path, barcode, baseline.generation as i64, record.length as i64, record.sha256, record.version.0 as i64, record.version.1 as i64, i64::from(record.deleted), record.metadata.to_string()]).unwrap();
            }
        }
        let source = ExpectedIndex {
            volume_uuid: baseline.volume_uuid,
            generation: baseline.generation,
            location: baseline.location,
            sha256: Sha256::digest(&xml).into(),
        };
        assert_eq!(baseline.sha256, source.sha256);
        drop(volume);

        let spool_path = root.join(format!("import-{i}.db"));
        ImportSpool::build(&xml[..], &spool_path, source).unwrap();
        let spool = ImportSpool::open(&spool_path, source).unwrap();

        db.execute(
            "INSERT INTO tapes(barcode,pool_uuid,volume_uuid,generation) VALUES(?1,?2,?3,?4)",
            rusqlite::params![
                barcode,
                pool.to_string(),
                baseline.volume_uuid.to_string(),
                baseline.generation as i64
            ],
        )
        .unwrap();
        assert_eq!(
            catalog
                .assign_tape(namespace, pool, &serial, barcode)
                .await
                .unwrap(),
            ControlOutcome::Created
        );
        let placement = VolumePlacement {
            volume_id: baseline.volume_uuid,
            namespace,
            pool_id: pool,
            library_serial: serial.clone(),
            barcode: barcode.into(),
        };
        assert_eq!(
            catalog
                .register_volume_placement(&placement, 10)
                .await
                .unwrap(),
            ControlOutcome::Created
        );
        let scan = VolumeScan {
            generation: baseline.generation,
            id: Uuid::new_v4(),
        };
        assert_eq!(
            catalog
                .begin_volume_reconcile(&serial, 10, baseline.volume_uuid, scan)
                .await
                .unwrap(),
            VolumeOutcome::Reconciling
        );
        let cache_path = root.join(format!("baseline-{i}.extent.db"));
        VolumeExtentCache::build(&xml[..], &cache_path, source).unwrap();
        assert_eq!(
            catalog
                .record_volume_source(
                    &serial,
                    10,
                    baseline.volume_uuid,
                    scan,
                    source,
                    LocalVolumeSources {
                        extent_cache: &cache_path,
                        import_spool: &spool_path,
                    },
                )
                .await
                .unwrap(),
            SourceOutcome::Recorded
        );
        let empty = ScanDigest::new(baseline.volume_uuid, scan)
            .unwrap()
            .summary();
        assert_eq!(
            catalog
                .freeze_volume_scan(&serial, 10, baseline.volume_uuid, scan, empty)
                .await
                .unwrap(),
            VerificationOutcome::Frozen
        );
        assert_eq!(
            catalog
                .verify_volume_scan_page_with_cache(
                    &serial,
                    10,
                    baseline.volume_uuid,
                    scan,
                    100,
                    &cache_path,
                )
                .await
                .unwrap(),
            VerificationOutcome::Verified(empty)
        );
        assert_eq!(
            catalog
                .mark_volume_ready(&serial, 10, baseline.volume_uuid, scan)
                .await
                .unwrap(),
            VolumeOutcome::Ready
        );
        let binding = ImportSourceBinding {
            placement: placement.clone(),
            scan,
            source,
        };

        entries.push((binding, spool));
        fixture_return_to_storage(&library, 0);
    }
    let volumes = entries
        .iter()
        .map(|(b, spool)| ImportVolume {
            pool_id: b.placement.pool_id,
            barcode: b.placement.barcode.clone(),
            volume_id: b.placement.volume_id,
            generation: b.source.generation,
            spool,
        })
        .collect();
    let bindings: Vec<_> = entries.iter().map(|(b, _)| b.clone()).collect();
    let staged = catalog
        .stage_audited_reconcile(namespace, &snapshot, &root, volumes, &bindings)
        .await
        .unwrap();
    if objects.is_empty() {
        assert_eq!(staged.paths, 0);
    } else {
        assert!(staged.paths >= objects.len() as u64);
    }
    catalog
        .confirm_bound_staged_import(namespace)
        .await
        .unwrap();
    while !catalog
        .materialize_bound_import_page(namespace, 100)
        .await
        .unwrap()
        .complete()
    {}
    assert_eq!(
        catalog.freeze_bound_staged_import(namespace).await.unwrap(),
        NamespaceVerificationOutcome::Frozen
    );
    loop {
        match catalog.verify_namespace_page(namespace, 100).await.unwrap() {
            NamespaceVerificationOutcome::Progress { .. } => continue,
            NamespaceVerificationOutcome::Verified(_) => break,
            other => panic!("空目录核验失败：{other:?}"),
        }
    }
    let verified = catalog.verify_bound_import_copies(namespace).await.unwrap();
    if objects.is_empty() {
        assert_eq!(verified, 0);
    } else {
        assert!(verified >= objects.len() as u64);
    }
    catalog
        .inspect_bound_import_copy_fence(namespace)
        .await
        .unwrap();
    assert!(catalog.seal_bound_staged_import(namespace).await.unwrap());
    let route = match catalog
        .prepare_library_route(&serial, namespace, None)
        .await
        .unwrap()
    {
        PrepareRouteOutcome::Prepared(route) => route,
        other => panic!("准备路由失败：{other:?}"),
    };
    let proof = |node, path: &std::path::Path| {
        let identity = inspect_frozen_snapshot(path).unwrap();
        verify_node_export(
            path,
            node,
            identity.applied_index,
            identity.frozen_index,
            identity.snapshot_sha256,
        )
        .unwrap()
    };
    let node72 = root.join("node72.db");
    let node73 = root.join("node73.db");
    for (path, applied) in [(&node72, 93), (&node73, 94)] {
        fs::copy(&snapshot, path).unwrap();
        rusqlite::Connection::open(path)
            .unwrap()
            .execute("UPDATE meta SET v=?1 WHERE k='applied_index'", [applied])
            .unwrap();
    }
    let evidence = [proof(71, &snapshot), proof(72, &node72), proof(73, &node73)];
    assert!(
        catalog
            .certify_prepared_cutover(&serial, route, 71, evidence)
            .await
            .unwrap()
    );
    let certificate = catalog
        .certified_prepared_cutover(&serial)
        .await
        .unwrap()
        .unwrap();
    let active = catalog
        .activate_prepared_cutover(&serial, certificate)
        .await
        .unwrap();

    let mut pool_roots = [Uuid::nil(); 2];
    for (i, pool) in pools.iter().enumerate() {
        let Some(ResolvedPath::Directory { id, .. }) = catalog
            .resolve_active_path(&serial, format!("/{pool}").as_bytes())
            .await
            .unwrap()
        else {
            panic!("missing pool root");
        };
        pool_roots[i] = id;
    }
    // Seed four published files via the real media/FDB commit path before starting drive actors.
    let key = ReservationKey::new(71, 11);
    for (i, (binding, _)) in entries.iter().enumerate() {
        library
            .load_into_drive(&binding.placement.barcode, 0)
            .unwrap();
        let drive = library.drive(0);
        fence(&drive, key).unwrap();
        let mut volume = LtfsVolume::mount(&drive).unwrap();
        volume.set_reservation_guard(Some(key));
        let bytes = format!("content-{i}").into_bytes();
        let path = root.join(format!("upload-{i}"));
        fs::write(&path, &bytes).unwrap();
        let intent = ActiveFileIntent {
            barcode_constraint: None,
            namespace,
            parent: pool_roots[if i == 2 { third_tape_pool } else { 0 }],
            parent_path: b"/".to_vec(),
            name: format!("file-{i}").into_bytes(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            library_serial: serial.clone(),
            pool_id: Some(binding.placement.pool_id),
            owner_epoch: 11,
            volume_id: binding.source.volume_uuid,
            volume_generation: binding.source.generation + 1,
            volume_scan_id: binding.scan.id,
            expected_size: bytes.len() as u64,
            expected_digest: ContentDigest::Sha256(Sha256::digest(&bytes).into()),
        };
        let committed = commit_active_media_batch(
            &catalog,
            volume,
            Uuid::new_v4(),
            &[ActiveMediaUpload {
                intent,
                spool: path,
            }],
            64 << 20,
        )
        .await
        .unwrap();
        drop(
            publish_active_media_batch(&catalog, committed)
                .await
                .unwrap(),
        );
        fixture_return_to_storage(&library, 0);
        tape_rs::scsi::reservation::release_and_unregister(&drive, key).unwrap();
    }
    drop(entries);
    drop(db);
    Fixture {
        root,
        library,
        catalog: Arc::new(catalog),
        serial,
        route: active,
        pools,
    }
}

mod drive_ha;
mod library_bootstrap;
mod pool_queries;
