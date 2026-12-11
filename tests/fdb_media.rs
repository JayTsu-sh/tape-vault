#![cfg(feature = "fdb")]

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, channel};
use std::time::{Duration, Instant};

use raft::eraftpb::Message;
use serde_json::json;
use sha2::{Digest, Sha256};
use tape_rs::catalog::volume_extents::{ExpectedIndex, VolumeExtentCache};
use tape_rs::daemon::executor::{DeviceCatalog, ExecEvent, ExecRequest, ReadError};
use tape_rs::daemon::files::FileService;
use tape_rs::daemon::media_read::ActiveMediaReader;
use tape_rs::daemon::media_write::{
    ActiveMediaUpload, commit_active_media_batch, establish_active_media_owner,
    publish_active_media_batch, reconcile_active_media_on_takeover, recover_active_media_tail,
    recover_sealed_active_media_batch, resume_observed_active_media_batch,
};
use tape_rs::daemon::multilib::{self, GATEWAY, LibrariesConfig, LibraryRuntime};
use tape_rs::daemon::net::{Network, NodeInput};
use tape_rs::daemon::node::{CoordinationConfig, NodeConfig, NodeStatus};
use tape_rs::daemon::permission::{GuardedTransport, Permission, Phase};
use tape_rs::daemon::state::ControlState;
use tape_rs::daemon::store::{RaftStore, SnapshotPolicy};
use tape_rs::ltfs::mkltfs::{MkltfsOptions, mkltfs};
use tape_rs::ltfs::recovery::{RecoveryBudget, TailKind};
use tape_rs::ltfs::volume::{LtfsVolume, TailPolicy};
use tape_rs::managed_catalog::{
    ActiveBatchOutcome, ActiveBatchPhase, ActiveFileIntent, ActiveFinalizationOutcome,
    ActiveIndexIdentity, ActiveLibraryRoute, ActiveMaterializationOutcome, ActiveOwnerOutcome,
    ActivePreparationOutcome, ActivePublicationOutcome, CatalogError, ContentDigest,
    ControlOutcome, ImportSourceBinding, ImportSpool, ImportVolume, LocalVolumeSources,
    ManagedCatalog, NamespaceVerificationOutcome, PoolPolicy, PoolRecord, PrepareRouteOutcome,
    PublishOutcome, ResolvedPath, ScanDigest, SourceOutcome, VerificationOutcome, VolumeOutcome,
    VolumePlacement, VolumeScan, inspect_frozen_snapshot, prepare_active_file, verify_node_export,
};
use tape_rs::scsi::reservation::{ReservationKey, fence};
use tape_rs::scsi::sim::{LogicalObject, SimCartridge, SimLibrary};
use tape_rs::scsi::transport::TapeTransport;
use tape_rs::tape::commands::TapeDrive;
use uuid::Uuid;

struct RevokeOnContent {
    inner: Box<dyn TapeTransport + Send>,
    permission: Arc<Permission>,
    content: Vec<u8>,
    round: u64,
}

impl TapeTransport for RevokeOnContent {
    fn execute_no_data(
        &self,
        cdb: &[u8],
        timeout: u32,
    ) -> tape_rs::error::Result<tape_rs::scsi::device::ScsiResult> {
        self.inner.execute_no_data(cdb, timeout)
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        buf: &mut [u8],
        timeout: u32,
    ) -> tape_rs::error::Result<tape_rs::scsi::device::ScsiResult> {
        let result = self.inner.execute_read(cdb, buf, timeout)?;
        if cdb.first() == Some(&0x08) && buf[..result.transferred].starts_with(&self.content) {
            self.permission.close(self.round);
        }
        Ok(result)
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout: u32,
    ) -> tape_rs::error::Result<tape_rs::scsi::device::ScsiResult> {
        self.inner.execute_write(cdb, buf, timeout)
    }
    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }
    fn identity(&self) -> &str {
        self.inner.identity()
    }
}

struct ReadHttpServer {
    address: String,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ReadHttpServer {
    fn start(router: axum::Router) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        Self::start_on(listener, router)
    }

    fn start_on(listener: std::net::TcpListener, router: axum::Router) -> Self {
        let address = listener.local_addr().unwrap().to_string();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let finished = stop.clone();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                while !finished.load(Ordering::SeqCst) {
                    if let Ok(Ok((stream, _))) =
                        tokio::time::timeout(Duration::from_millis(100), listener.accept()).await
                    {
                        let router = router.clone();
                        tokio::spawn(async move {
                            hyper::server::conn::http1::Builder::new()
                                .serve_connection(
                                    hyper_util::rt::TokioIo::new(stream),
                                    hyper_util::service::TowerToHyperService::new(router),
                                )
                                .await
                                .unwrap_or_else(|error| {
                                    // SSE clients may disconnect, and a range reader
                                    // can reject the final chunk after headers were sent.
                                    assert!(
                                        error.is_incomplete_message()
                                            || error.is_closed()
                                            || (error.is_user()
                                                && error.to_string()
                                                    == "error from user's Body stream"),
                                        "{error}"
                                    );
                                });
                        });
                    }
                }
            });
        });
        Self {
            address,
            stop,
            thread: Some(thread),
        }
    }

    fn request(&self, method: &str, path: &str, extra: Option<&str>) -> (u16, String, Vec<u8>) {
        self.request_body(method, path, extra, &[])
    }
    fn request_body(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        let (code, headers, bytes) = self.request_body_raw_headers(method, path, extra, body);
        (code, headers.to_ascii_lowercase(), bytes)
    }

    fn request_body_raw_headers(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        self.request_body_with_timeout(method, path, extra, body, Duration::from_secs(15))
    }

    fn request_body_with_timeout(
        &self,
        method: &str,
        path: &str,
        extra: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> (u16, String, Vec<u8>) {
        let mut stream = std::net::TcpStream::connect(&self.address).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{}\r\n",
            extra.unwrap_or("")
        )
        .unwrap();
        stream.write_all(body).unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let split = bytes
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let headers = String::from_utf8(bytes[..split].to_vec()).unwrap();
        let code = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, headers, bytes[split + 4..].to_vec())
    }
}

impl Drop for ReadHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
fn fixture_return_to_storage(library: &SimLibrary, node: u32) {
    use tape_rs::changer::{commands::MediumChanger, element::ElementType};
    let changer = library.changer_as(node);
    let mut changer = MediumChanger::new(&changer);
    changer.load_address_map().unwrap();
    let elements = changer.read_all_status().unwrap();
    let drive = elements
        .iter()
        .find(|element| element.element_type == ElementType::DataTransfer && element.full)
        .unwrap();
    let slot = elements
        .iter()
        .find(|element| element.element_type == ElementType::Storage && !element.full)
        .unwrap();
    TapeDrive::new(&library.drive_as(0, node)).unload().unwrap();
    changer.move_medium(drive.address, slot.address).unwrap();
}
#[test]
#[ignore = "需要 FDB_TEST_CLUSTER 指向隔离 FDB；仅写入内存模拟磁带和随机合成目录"]
fn simulated_media_commit_records_real_s4_index() {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(simulated_media_commit());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn simulated_media_commit() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").expect("FDB_TEST_CLUSTER");
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let namespace = Uuid::new_v4();
    let pool = Uuid::new_v4();
    let serial = format!("SIM-MEDIA-{namespace}");
    let barcode = "SIMFDB1L8";
    let root = std::env::temp_dir().join(format!("tape-rs-fdb-media-{namespace}"));
    fs::create_dir(&root).unwrap();

    let library = SimLibrary::new(1, 4, 1);
    library.enable_changer_pr();
    library
        .insert_cartridge(SimCartridge::blank(barcode, 128 << 20), 0)
        .unwrap();
    library.load_into_drive(barcode, 0).unwrap();
    let drive = library.drive(0);
    mkltfs(
        &drive,
        &MkltfsOptions {
            volume_id: "SFDB01".into(),
            block_size: 64 * 1024,
            ..Default::default()
        },
    )
    .unwrap();
    let volume = LtfsVolume::mount(&drive).unwrap();
    let baseline_view = volume.index().clone();
    let baseline = ActiveIndexIdentity::from(volume.committed_index_construct());
    let xml = volume.index().to_xml().unwrap();
    let source = ExpectedIndex {
        volume_uuid: baseline.volume_uuid,
        generation: baseline.generation,
        location: baseline.location,
        sha256: Sha256::digest(&xml).into(),
    };
    assert_eq!(baseline.sha256, source.sha256);
    drop(volume);

    let spool_path = root.join("import.db");
    ImportSpool::build(&xml[..], &spool_path, source).unwrap();
    let spool = ImportSpool::open(&spool_path, source).unwrap();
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
    db.execute(
        "INSERT INTO pools(uuid,name,file_limit) VALUES(?1,'sim-media',1000000)",
        [pool.to_string()],
    )
    .unwrap();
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

    assert!(catalog.begin_managed_import(namespace).await.unwrap());
    assert_eq!(
        catalog
            .register_physical_library(namespace, &serial)
            .await
            .unwrap(),
        ControlOutcome::Created
    );
    assert_eq!(
        catalog
            .create_pool(
                namespace,
                &PoolRecord {
                    created_at_millis: 1_793_405_000_123,
                    library_serial: serial.clone(),
                    id: pool,
                    name: "sim-media".into(),
                    file_limit: 1_000_000,
                    policy: PoolPolicy::default(),
                    revision: 1,
                },
            )
            .await
            .unwrap(),
        ControlOutcome::Created
    );
    assert!(catalog.advance_owner_epoch(&serial, 10).await.unwrap());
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
    let cache_path = root.join("baseline.extent.db");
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
    let volumes = || {
        vec![ImportVolume {
            pool_id: pool,
            barcode: barcode.into(),
            volume_id: baseline.volume_uuid,
            generation: baseline.generation,
            spool: &spool,
        }]
    };
    let staged = catalog
        .stage_audited_reconcile(namespace, &snapshot, &root, volumes(), &[binding])
        .await
        .unwrap();
    assert_eq!(staged.paths, 0);
    catalog
        .confirm_bound_staged_import(namespace)
        .await
        .unwrap();
    assert!(
        catalog
            .materialize_bound_import_page(namespace, 100)
            .await
            .unwrap()
            .complete()
    );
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
    assert_eq!(
        catalog.verify_bound_import_copies(namespace).await.unwrap(),
        0
    );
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
    assert_eq!(active.initial_owner_epoch, 11);
    let loaded_head = catalog
        .active_loaded_volume_head(&serial, barcode, active, 11)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded_head.volume_id, baseline.volume_uuid);
    assert_eq!(loaded_head.pool_id, pool);
    assert_eq!(loaded_head.index, baseline);
    assert!(
        catalog
            .active_loaded_volume_head(&serial, "UNASSIGNEDL8", active, 11)
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        catalog
            .active_loaded_volume_head(&serial, barcode, active, 10)
            .await,
        Err(CatalogError::OwnerFenced)
    ));
    let mut wrong_route = active;
    wrong_route.route.revision += 1;
    assert!(
        catalog
            .active_loaded_volume_head(&serial, barcode, wrong_route, 11)
            .await
            .is_err()
    );
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, baseline.volume_uuid)
            .await
            .unwrap(),
        baseline
    );

    let key = ReservationKey::new(71, 11);
    fence(&drive, key).unwrap();
    let permission = Arc::new(Permission::default());
    assert!(permission.renew(
        11,
        Phase::Execution,
        Instant::now() + Duration::from_secs(120)
    ));
    let unguarded = LtfsVolume::mount(&drive).unwrap();
    assert!(
        establish_active_media_owner(&catalog, unguarded, &serial, key, &permission, 4 << 20)
            .await
            .is_err()
    );
    let guarded_drive = GuardedTransport::new(Box::new(library.drive(0)), permission.clone(), 11);
    let volume = LtfsVolume::mount(&guarded_drive).unwrap();
    let ready = establish_active_media_owner(&catalog, volume, &serial, key, &permission, 4 << 20)
        .await
        .unwrap();
    assert_eq!(ready.index(), baseline);
    assert_eq!(
        catalog.claim_active_owner_epoch(&serial, 10).await.unwrap(),
        ActiveOwnerOutcome::Stale
    );
    drop(ready);
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let bytes = b"actual FDB media batch";
    let data_path = root.join("upload.bin");
    let mut file = fs::File::create(&data_path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let intent = ActiveFileIntent {
        barcode_constraint: None,
        namespace,
        parent: match catalog
            .resolve_active_path(&serial, format!("/{pool}").as_bytes())
            .await
            .unwrap()
            .unwrap()
        {
            ResolvedPath::Directory { id, .. } => id,
            _ => panic!("pool root must be a directory"),
        },
        parent_path: b"/".to_vec(),
        name: b"actual".to_vec(),
        file_id: Uuid::new_v4(),
        expected_version: None,
        operation_id: Uuid::new_v4(),
        request_epoch: 1,
        library_serial: serial.clone(),
        pool_id: Some(pool),
        owner_epoch: 11,
        volume_id: baseline.volume_uuid,
        volume_generation: baseline.generation + 1,
        volume_scan_id: scan.id,
        expected_size: bytes.len() as u64,
        expected_digest: ContentDigest::Sha256(Sha256::digest(bytes).into()),
    };
    let batch_id = Uuid::new_v4();
    let committed = commit_active_media_batch(
        &catalog,
        volume,
        batch_id,
        &[ActiveMediaUpload {
            intent: intent.clone(),
            spool: data_path.clone(),
        }],
        64 << 20,
    )
    .await
    .unwrap();
    assert_eq!(committed.previous_index(), baseline);
    assert_eq!(
        committed.current_index().generation,
        baseline.generation + 1
    );
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, baseline.volume_uuid)
            .await
            .unwrap(),
        committed.current_index()
    );
    assert_eq!(committed.files().len(), 1);
    assert_eq!(
        committed.files()[0].receipt.ltfs_file_uid,
        committed.files()[0].attributes.meta().unwrap().file_uid
    );
    let expected_uid = committed.files()[0].receipt.ltfs_file_uid;
    let mut current = committed.current_index();
    let committed = publish_active_media_batch(&catalog, committed)
        .await
        .unwrap();
    assert!(matches!(
        catalog.resolve_active_path(&serial, format!("/{pool}/actual").as_bytes()).await.unwrap(),
        Some(ResolvedPath::File { copy, .. }) if copy.ltfs_file_uid == expected_uid
    ));
    assert!(
        catalog
            .active_batch_status(&serial, baseline.volume_uuid, current.generation)
            .await
            .unwrap()
            .unwrap()
            .completed
    );
    let committed_xml = if current.incremental {
        committed
            .volume()
            .index()
            .incremental_since(&baseline_view)
            .unwrap()
            .to_xml()
            .unwrap()
    } else {
        committed.volume().index().to_xml().unwrap()
    };
    let expected_current = ExpectedIndex {
        volume_uuid: current.volume_uuid,
        generation: current.generation,
        location: current.location,
        sha256: current.sha256,
    };
    let committed_digest: [u8; 32] = Sha256::digest(&committed_xml).into();
    assert_eq!(committed_digest, current.sha256);
    let source_lookup = catalog
        .resolve_active_read_source_for_owner(
            &serial,
            format!("/{pool}/actual").as_bytes(),
            active,
            11,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source_lookup.source, current);
    assert!(
        source_lookup
            .clone()
            .plan_read(&root.join("absent-cache.db"))
            .is_err()
    );
    assert!(matches!(
        catalog
            .resolve_active_read_source_for_owner(&serial, b"/missing", active, 10)
            .await,
        Err(CatalogError::OwnerFenced)
    ));
    let current_cache = root.join("current.extent.db");
    if current.incremental {
        VolumeExtentCache::build_incremental(&committed_xml[..], &current_cache, expected_current)
            .unwrap();
    } else {
        VolumeExtentCache::build(&committed_xml[..], &current_cache, expected_current).unwrap();
    }
    let read = catalog
        .resolve_active_read(
            &serial,
            format!("/{pool}/actual").as_bytes(),
            &current_cache,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.physical.length, bytes.len() as u64);
    let mut actual = Vec::new();
    committed
        .volume()
        .read_file_to_writer("/actual", &mut actual)
        .unwrap();
    assert_eq!(actual, bytes);
    let label = committed.volume().label().clone();
    drop(committed);
    let media_cache = root.join("current-from-media.extent.db");
    VolumeExtentCache::build_verified_latest_from_media(
        &TapeDrive::new(&drive),
        &label,
        &RecoveryBudget::default(),
        &media_cache,
        expected_current,
        current.incremental,
    )
    .unwrap();
    let media_read = catalog
        .resolve_active_read(&serial, format!("/{pool}/actual").as_bytes(), &media_cache)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(media_read, read);
    let owner_read = catalog
        .resolve_active_read_for_owner(
            &serial,
            format!("/{pool}/actual").as_bytes(),
            &media_cache,
            active,
            11,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner_read.read, media_read);
    assert_eq!(owner_read.source, current);
    assert_eq!(source_lookup.plan_read(&media_cache).unwrap(), owner_read);
    let read_spool = root.join("read-spool");
    fs::create_dir(&read_spool).unwrap();
    let reader = ActiveMediaReader {
        reclaim: None,
        catalog: &catalog,
        device: &guarded_drive,
        serial: &serial,
        route: active,
        key,
        permission: &permission,
        storage: Default::default(),
    };
    // Pool scope is mandatory even for absent files. No namespace-root fallback.
    assert!(
        reader
            .read(b"/missing", &media_cache, &read_spool)
            .await
            .is_err()
    );
    assert!(
        reader
            .read(
                format!("/{pool}/missing").as_bytes(),
                &media_cache,
                &read_spool
            )
            .await
            .unwrap()
            .is_none()
    );
    let denied = ActiveMediaReader {
        storage: tape_rs::daemon::media_read::ReadStorageBudget {
            download_bytes: 0,
            ..reader.storage
        },
        ..reader
    };
    let reads_before = library
        .drive(0)
        .command_log()
        .iter()
        .filter(|op| **op == tape_rs::scsi::cdb::opcode::READ_6)
        .count();
    assert!(matches!(
        denied
            .read(
                format!("/{pool}/actual").as_bytes(),
                &media_cache,
                &read_spool
            )
            .await,
        Err(tape_rs::error::TapeError::LocalCapacity { .. })
    ));
    let reads_after = library
        .drive(0)
        .command_log()
        .iter()
        .filter(|op| **op == tape_rs::scsi::cdb::opcode::READ_6)
        .count();
    assert_eq!(
        reads_after, reads_before,
        "download admission precedes tape reads"
    );
    assert_eq!(fs::read_dir(&read_spool).unwrap().count(), 0);
    let mut verified_read = reader
        .read(
            format!("/{pool}/actual").as_bytes(),
            &media_cache,
            &read_spool,
        )
        .await
        .unwrap()
        .unwrap();
    let mut verified_bytes = Vec::new();
    verified_read.file.read_to_end(&mut verified_bytes).unwrap();
    assert_eq!(verified_bytes, bytes);
    assert_eq!(
        verified_read.metadata,
        tape_rs::managed_catalog::ReadMetadata::from(&media_read)
    );
    assert_eq!(verified_read.physical.path(), media_read.physical.path);
    assert_eq!(
        verified_read
            .physical
            .extents()
            .collect::<tape_rs::error::Result<Vec<_>>>()
            .unwrap(),
        media_read.physical.extents
    );
    assert_eq!(fs::read_dir(&read_spool).unwrap().count(), 0);
    assert!(!current.incremental, "冷读夹具首先覆盖 Full 索引");
    let automatic_cache = root.join("automatic-extents");
    assert!(
        reader
            .read_with_cache(
                format!("/{pool}/missing").as_bytes(),
                &automatic_cache,
                &read_spool
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(!automatic_cache.exists());
    let mut cold_read = reader
        .read_with_cache(
            format!("/{pool}/actual").as_bytes(),
            &automatic_cache,
            &read_spool,
        )
        .await
        .unwrap()
        .unwrap();
    let mut cold_bytes = Vec::new();
    cold_read.file.read_to_end(&mut cold_bytes).unwrap();
    assert_eq!(cold_bytes, bytes);
    assert!(
        !automatic_cache.exists(),
        "managed reads must not create an extent business mirror"
    );
    fs::create_dir(&automatic_cache).unwrap();
    let cached_path = automatic_cache.join(format!("extent-{}.sqlite", "0".repeat(64)));
    fs::write(&cached_path, b"invalid cached SQLite").unwrap();
    let cached_inode = fs::metadata(&cached_path).unwrap().ino();
    assert!(
        reader
            .read_with_cache(
                format!("/{pool}/actual").as_bytes(),
                &automatic_cache,
                &read_spool
            )
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(fs::metadata(&cached_path).unwrap().ino(), cached_inode);
    fs::write(&cached_path, b"invalid cached SQLite").unwrap();
    assert!(
        reader
            .read_with_cache(
                format!("/{pool}/actual").as_bytes(),
                &automatic_cache,
                &read_spool
            )
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(fs::read(&cached_path).unwrap(), b"invalid cached SQLite");
    fs::remove_file(&cached_path).unwrap();
    assert!(
        reader
            .read_with_cache(
                format!("/{pool}/actual").as_bytes(),
                &automatic_cache,
                &read_spool
            )
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        ActiveMediaReader {
            device: &drive,
            ..reader
        }
        .read(
            format!("/{pool}/actual").as_bytes(),
            &media_cache,
            &read_spool
        )
        .await
        .is_err()
    );

    let data_block = media_read.physical.extents[0].start_block as usize;
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        let LogicalObject::Record(record) = &mut cartridge.partitions[1].objects[data_block] else {
            panic!("expected file data");
        };
        record[0] ^= 1;
    }));
    let digest_error = reader
        .read(
            format!("/{pool}/actual").as_bytes(),
            &media_cache,
            &read_spool,
        )
        .await
        .err()
        .unwrap();
    assert!(
        digest_error.to_string().contains("摘要不符"),
        "{digest_error}"
    );
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        let LogicalObject::Record(record) = &mut cartridge.partitions[1].objects[data_block] else {
            panic!("expected file data");
        };
        record[0] ^= 1;
    }));
    let revoked_permission = Arc::new(Permission::default());
    assert!(revoked_permission.renew(
        11,
        Phase::Execution,
        Instant::now() + Duration::from_secs(120)
    ));
    let revoking_drive = GuardedTransport::new(
        Box::new(RevokeOnContent {
            inner: Box::new(library.drive(0)),
            permission: revoked_permission.clone(),
            content: bytes.to_vec(),
            round: 11,
        }),
        revoked_permission.clone(),
        11,
    );
    assert!(
        ActiveMediaReader {
            device: &revoking_drive,
            permission: &revoked_permission,
            ..reader
        }
        .read(
            format!("/{pool}/actual").as_bytes(),
            &media_cache,
            &read_spool
        )
        .await
        .is_err()
    );
    fence(&library.drive_as(0, 72), ReservationKey::new(72, 11)).unwrap();
    assert!(
        reader
            .read(
                format!("/{pool}/actual").as_bytes(),
                &media_cache,
                &read_spool
            )
            .await
            .is_err()
    );
    fence(&drive, key).unwrap();
    assert_eq!(fs::read_dir(&read_spool).unwrap().count(), 0);
    assert!(matches!(
        catalog
            .resolve_active_read_for_owner(
                &serial,
                format!("/{pool}/actual").as_bytes(),
                &media_cache,
                active,
                10
            )
            .await,
        Err(CatalogError::OwnerFenced)
    ));
    assert!(
        catalog
            .resolve_active_read_for_owner(
                &serial,
                format!("/{pool}/actual").as_bytes(),
                &media_cache,
                ActiveLibraryRoute {
                    frozen_index: active.frozen_index + 1,
                    ..active
                },
                11,
            )
            .await
            .is_err()
    );
    let bad_cache = root.join("bad-current.extent.db");
    let mut bad_index = expected_current;
    bad_index.sha256 = [0; 32];
    assert!(
        VolumeExtentCache::build_verified_latest_from_media(
            &TapeDrive::new(&drive),
            &label,
            &RecoveryBudget::default(),
            &bad_cache,
            bad_index,
            current.incremental,
        )
        .is_err()
    );
    assert!(!bad_cache.exists());

    // Make the committed Full index larger than one tape block so the next
    // one-file S4 is an actual incremental construct with an auditable delta.
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let padding: Vec<_> = (0..256)
        .map(|number| ActiveMediaUpload {
            intent: ActiveFileIntent {
                name: format!("pad-{number:03}").into_bytes(),
                file_id: Uuid::new_v4(),
                operation_id: Uuid::new_v4(),
                volume_generation: current.generation + 1,
                ..intent.clone()
            },
            spool: data_path.clone(),
        })
        .collect();
    let padded = commit_active_media_batch(&catalog, volume, Uuid::new_v4(), &padding, 64 << 20)
        .await
        .unwrap();
    current = padded.current_index();
    let mut ordered = padded.files().to_vec();
    ordered.sort_by_key(|file| (file.receipt.request_epoch, file.receipt.operation_id));
    let padded_batch = catalog
        .active_batch_status(&serial, baseline.volume_uuid, current.generation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(padded_batch.pages, 2);
    assert!(!padded_batch.published);
    for file in &ordered {
        assert_eq!(
            catalog
                .prepare_observed_active_file(
                    &serial,
                    11,
                    padded_batch.batch_id,
                    &file.receipt,
                    &file.attributes,
                )
                .await
                .unwrap(),
            ActivePreparationOutcome::Prepared
        );
    }
    for page in 0..padded_batch.pages {
        assert_eq!(
            catalog
                .mark_observed_active_batch_page_prepared(
                    &serial,
                    11,
                    baseline.volume_uuid,
                    current.generation,
                    padded_batch.batch_id,
                    page,
                )
                .await
                .unwrap(),
            ActivePreparationOutcome::Prepared
        );
    }
    assert_eq!(
        catalog
            .seal_observed_active_preparation(
                &serial,
                11,
                baseline.volume_uuid,
                current.generation,
                padded_batch.batch_id,
            )
            .await
            .unwrap(),
        ActivePreparationOutcome::Prepared
    );
    assert_eq!(
        catalog
            .publish_observed_active_batch(
                &serial,
                11,
                baseline.volume_uuid,
                current.generation,
                padded_batch.batch_id,
            )
            .await
            .unwrap(),
        ActivePublicationOutcome::Published
    );
    assert!(
        catalog
            .active_batch_status(&serial, baseline.volume_uuid, current.generation)
            .await
            .unwrap()
            .unwrap()
            .published
    );
    assert_eq!(
        catalog
            .finalize_published_active_batch_page(
                &serial,
                11,
                baseline.volume_uuid,
                current.generation,
                padded_batch.batch_id,
                0,
            )
            .await
            .unwrap(),
        ActiveFinalizationOutcome::Finalized
    );
    assert_eq!(
        catalog
            .materialize_published_active_file(
                &serial,
                11,
                padded_batch.batch_id,
                0,
                &ordered[0].receipt,
            )
            .await
            .unwrap(),
        ActiveMaterializationOutcome::Materialized
    );
    drop(padded);
    library.power_cut();
    let mut wrong_guard = LtfsVolume::mount(&drive).unwrap();
    wrong_guard.set_reservation_guard(Some(ReservationKey::new(99, 11)));
    assert!(
        resume_observed_active_media_batch(&catalog, wrong_guard, &serial, 11)
            .await
            .is_err()
    );
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    drop(
        reconcile_active_media_on_takeover(&catalog, volume, &serial, 11)
            .await
            .unwrap(),
    );
    let recovered_status = catalog
        .active_batch_status(&serial, baseline.volume_uuid, current.generation)
        .await
        .unwrap()
        .unwrap();
    assert!(recovered_status.completed);
    assert!(!recovered_status.published);
    assert!(matches!(
        catalog
            .resolve_active_path(&serial, format!("/{pool}/pad-255").as_bytes())
            .await
            .unwrap(),
        Some(ResolvedPath::File { .. })
    ));
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    drop(
        resume_observed_active_media_batch(&catalog, volume, &serial, 11)
            .await
            .unwrap(),
    );

    // A sealed S4 can reach tape before FDB observes it. Rebuild the exact
    // manifest from the committed incremental index and retry the observation
    // before publishing, without appending the file a second time.
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let sealed_intent = ActiveFileIntent {
        name: b"sealed-recovery".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        volume_generation: current.generation + 1,
        ..intent.clone()
    };
    assert_eq!(
        catalog.reserve_active_file(&sealed_intent).await.unwrap(),
        PublishOutcome::Registered
    );
    volume
        .append_file("/sealed-recovery", &mut Cursor::new(bytes))
        .unwrap();
    let sealed_receipt = prepare_active_file(&volume, "/sealed-recovery", &sealed_intent)
        .unwrap()
        .receipt;
    assert_eq!(
        catalog.complete_active_file(&sealed_receipt).await.unwrap(),
        PublishOutcome::Registered
    );
    let sealed_batch = Uuid::new_v4();
    assert_eq!(
        catalog
            .stage_active_batch(sealed_batch, &[sealed_receipt])
            .await
            .unwrap(),
        ActiveBatchOutcome::Staged
    );
    volume.sync_batch().unwrap();
    drop(volume);
    library.power_cut();
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, baseline.volume_uuid)
            .await
            .unwrap(),
        current
    );
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let sealed_commit = recover_sealed_active_media_batch(&catalog, volume, &serial, 11)
        .await
        .unwrap();
    assert!(sealed_commit.current_index().incremental);
    drop(sealed_commit);
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let sealed_commit = recover_sealed_active_media_batch(&catalog, volume, &serial, 11)
        .await
        .unwrap();
    current = sealed_commit.current_index();
    drop(sealed_commit);
    assert!(
        !catalog
            .active_batch_status(&serial, baseline.volume_uuid, current.generation)
            .await
            .unwrap()
            .unwrap()
            .published
    );
    let mut wrong_guard = LtfsVolume::mount(&drive).unwrap();
    wrong_guard.set_reservation_guard(Some(ReservationKey::new(99, 11)));
    assert!(
        resume_observed_active_media_batch(&catalog, wrong_guard, &serial, 11)
            .await
            .is_err()
    );
    assert!(
        !catalog
            .active_batch_status(&serial, baseline.volume_uuid, current.generation)
            .await
            .unwrap()
            .unwrap()
            .published
    );
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    drop(
        resume_observed_active_media_batch(&catalog, volume, &serial, 11)
            .await
            .unwrap(),
    );
    assert!(matches!(
        catalog
            .resolve_active_path(&serial, format!("/{pool}/sealed-recovery").as_bytes())
            .await
            .unwrap(),
        Some(ResolvedPath::File { .. })
    ));
    assert!(current.incremental);
    let incremental_cache = root.join("incremental-from-media.extent.db");
    VolumeExtentCache::build_verified_latest_from_media(
        &TapeDrive::new(&drive),
        &label,
        &RecoveryBudget::default(),
        &incremental_cache,
        ExpectedIndex {
            volume_uuid: current.volume_uuid,
            generation: current.generation,
            location: current.location,
            sha256: current.sha256,
        },
        true,
    )
    .unwrap();
    assert_eq!(
        catalog
            .resolve_active_read(
                &serial,
                format!("/{pool}/sealed-recovery").as_bytes(),
                &incremental_cache
            )
            .await
            .unwrap()
            .unwrap()
            .physical
            .length,
        bytes.len() as u64
    );
    let mut predecessors = Vec::new();
    for generation in (baseline.generation..current.generation).rev() {
        let source = catalog
            .observed_active_volume_generation(&serial, baseline.volume_uuid, generation)
            .await
            .unwrap()
            .unwrap();
        predecessors.push(source);
        if !source.incremental {
            break;
        }
    }
    assert!(!predecessors.is_empty());
    catalog
        .verify_active_index_predecessors(&serial, active, 11, current, &predecessors)
        .await
        .unwrap();
    let mut wrong_predecessors = predecessors.clone();
    wrong_predecessors[0].sha256[0] ^= 1;
    assert!(
        catalog
            .verify_active_index_predecessors(&serial, active, 11, current, &wrong_predecessors)
            .await
            .is_err()
    );
    assert!(
        catalog
            .verify_active_index_predecessors(&serial, active, 11, current, &[])
            .await
            .is_err()
    );
    assert!(matches!(
        catalog
            .verify_active_index_predecessors(&serial, active, 10, current, &predecessors)
            .await,
        Err(CatalogError::OwnerFenced)
    ));
    let mut delta_read = reader
        .read_with_cache(
            format!("/{pool}/sealed-recovery").as_bytes(),
            &automatic_cache,
            &read_spool,
        )
        .await
        .unwrap()
        .unwrap();
    let mut delta_bytes = Vec::new();
    delta_read.file.read_to_end(&mut delta_bytes).unwrap();
    assert_eq!(delta_bytes, bytes);
    // A predecessor can still be a valid XML construct after corruption.
    // The current delta's digest and the selected file bytes remain unchanged;
    // its old Full must nevertheless match FDB before any handle is returned.
    let full_block = predecessors.last().unwrap().location.start_block as usize;
    let mut saved = Vec::new();
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        let LogicalObject::Record(record) = &mut cartridge.partitions[1].objects[full_block] else {
            panic!("expected Full predecessor record");
        };
        saved = record.clone();
        let text = std::str::from_utf8(record).unwrap();
        assert!(text.contains("<readonly>false</readonly>"));
        *record = text
            .replacen("<readonly>false</readonly>", "<readonly>true</readonly>", 1)
            .into_bytes();
    }));
    let error = reader
        .read_with_cache(
            format!("/{pool}/sealed-recovery").as_bytes(),
            &automatic_cache,
            &read_spool,
        )
        .await
        .err()
        .expect("前驱变化不得返回内容句柄");
    assert!(error.to_string().contains("前驱"), "{error}");
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        cartridge.partitions[1].objects[full_block] = LogicalObject::Record(saved);
    }));

    // A new S4 generation can exist on tape while FDB still points to its
    // predecessor; the single takeover entry must both observe and publish it.
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let orchestrated = ActiveFileIntent {
        name: b"orchestrated".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        volume_generation: current.generation + 1,
        ..intent.clone()
    };
    assert_eq!(
        catalog.reserve_active_file(&orchestrated).await.unwrap(),
        PublishOutcome::Registered
    );
    volume
        .append_file("/orchestrated", &mut Cursor::new(bytes))
        .unwrap();
    let receipt = prepare_active_file(&volume, "/orchestrated", &orchestrated)
        .unwrap()
        .receipt;
    assert_eq!(
        catalog.complete_active_file(&receipt).await.unwrap(),
        PublishOutcome::Registered
    );
    assert_eq!(
        catalog
            .stage_active_batch(Uuid::new_v4(), &[receipt])
            .await
            .unwrap(),
        ActiveBatchOutcome::Staged
    );
    assert!(current.incremental);
    volume.sync().unwrap();
    assert!(!volume.committed_index_construct().incremental);
    drop(volume);
    library.power_cut();
    let stale_cache = root.join("stale-index-from-media.extent.db");
    let stale_result = VolumeExtentCache::build_verified_latest_from_media(
        &TapeDrive::new(&drive),
        &label,
        &RecoveryBudget::default(),
        &stale_cache,
        ExpectedIndex {
            volume_uuid: current.volume_uuid,
            generation: current.generation,
            location: current.location,
            sha256: current.sha256,
        },
        true,
    );
    assert!(stale_result.is_err(), "旧索引不能冒充介质的当前索引");
    assert!(!stale_cache.exists());
    let unknown_head_cache = root.join("unknown-head-cache");
    assert!(
        reader
            .read_with_cache(
                format!("/{pool}/actual").as_bytes(),
                &unknown_head_cache,
                &read_spool
            )
            .await
            .is_err()
    );
    assert!(!unknown_head_cache.exists());
    assert!(
        reader
            .read(
                format!("/{pool}/actual").as_bytes(),
                &media_cache,
                &read_spool
            )
            .await
            .is_err(),
        "介质已有 FDB 未观察 S4 时不能返回文件内容"
    );
    let historical_cache = root.join("historical-index-from-media.extent.db");
    VolumeExtentCache::build_verified_from_media(
        &TapeDrive::new(&drive),
        &label,
        &RecoveryBudget::default(),
        &historical_cache,
        ExpectedIndex {
            volume_uuid: current.volume_uuid,
            generation: current.generation,
            location: current.location,
            sha256: current.sha256,
        },
        true,
    )
    .unwrap();
    let historical_source = current;
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let reconciled = reconcile_active_media_on_takeover(&catalog, volume, &serial, 11)
        .await
        .unwrap();
    current = reconciled.index();
    drop(reconciled);
    assert_eq!(
        catalog
            .resolve_active_read(
                &serial,
                format!("/{pool}/sealed-recovery").as_bytes(),
                &historical_cache
            )
            .await
            .unwrap()
            .unwrap()
            .physical
            .length,
        bytes.len() as u64
    );
    let historical_read = catalog
        .resolve_active_read_for_owner(
            &serial,
            format!("/{pool}/sealed-recovery").as_bytes(),
            &historical_cache,
            active,
            11,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(historical_read.source, historical_source);
    let mut historical_content = reader
        .read(
            format!("/{pool}/sealed-recovery").as_bytes(),
            &historical_cache,
            &read_spool,
        )
        .await
        .unwrap()
        .unwrap();
    let mut historical_bytes = Vec::new();
    historical_content
        .file
        .read_to_end(&mut historical_bytes)
        .unwrap();
    assert_eq!(historical_bytes, bytes);
    let historical_source_lookup = catalog
        .resolve_active_read_source_for_owner(
            &serial,
            format!("/{pool}/sealed-recovery").as_bytes(),
            active,
            11,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(historical_source_lookup.source, historical_source);
    assert!(historical_source.incremental);
    let mut cold_history = reader
        .read_with_cache(
            format!("/{pool}/sealed-recovery").as_bytes(),
            &automatic_cache,
            &read_spool,
        )
        .await
        .unwrap()
        .unwrap();
    let mut cold_history_bytes = Vec::new();
    cold_history
        .file
        .read_to_end(&mut cold_history_bytes)
        .unwrap();
    assert_eq!(cold_history_bytes, bytes);
    assert_eq!(
        fs::read_dir(&automatic_cache)
            .unwrap()
            .filter(|entry| entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|extension| extension == "sqlite"))
            .count(),
        0
    );
    assert!(matches!(
        catalog
            .resolve_active_path(&serial, format!("/{pool}/orchestrated").as_bytes())
            .await
            .unwrap(),
        Some(ResolvedPath::File { .. })
    ));

    // A wrong upload digest is discovered after a real append. The failed
    // path must never write S4; after a simulated power cut loses the
    // unflushed tail, the next fenced owner can cancel the Q reservation.
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(key));
    let failed_intent = ActiveFileIntent {
        name: b"rejected".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        volume_generation: current.generation + 1,
        expected_digest: ContentDigest::Sha256([0; 32]),
        ..intent
    };
    let failure = commit_active_media_batch(
        &catalog,
        volume,
        Uuid::new_v4(),
        &[ActiveMediaUpload {
            intent: failed_intent.clone(),
            spool: data_path,
        }],
        64 << 20,
    )
    .await;
    assert!(failure.is_err());
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, baseline.volume_uuid)
            .await
            .unwrap(),
        current
    );
    assert!(
        catalog
            .pending_active_file_reservations(namespace, None, 10)
            .await
            .unwrap()
            .items
            .contains(&failed_intent)
    );
    library.power_cut();
    let takeover_key = ReservationKey::new(72, 12);
    fence(&drive, takeover_key).unwrap();
    let mut recovered = LtfsVolume::mount(&drive).unwrap();
    recovered.set_reservation_guard(Some(takeover_key));
    assert_eq!(
        ActiveIndexIdentity::from(recovered.verified_committed_index_construct().unwrap()),
        current
    );
    assert!(
        establish_active_media_owner(
            &catalog,
            recovered,
            &serial,
            takeover_key,
            &permission,
            4 << 20
        )
        .await
        .is_err()
    );
    assert_eq!(
        catalog.claim_active_owner_epoch(&serial, 11).await.unwrap(),
        ActiveOwnerOutcome::AlreadyCurrent
    );
    assert!(permission.renew(
        12,
        Phase::Execution,
        Instant::now() + Duration::from_secs(120)
    ));
    let unguarded = LtfsVolume::mount(&drive).unwrap();
    assert!(
        establish_active_media_owner(
            &catalog,
            unguarded,
            &serial,
            takeover_key,
            &permission,
            4 << 20
        )
        .await
        .is_err()
    );
    assert_eq!(
        catalog.claim_active_owner_epoch(&serial, 11).await.unwrap(),
        ActiveOwnerOutcome::AlreadyCurrent
    );
    let guarded_drive_12 =
        GuardedTransport::new(Box::new(library.drive(0)), permission.clone(), 12);
    let detached = Permission::default();
    assert!(detached.renew(
        12,
        Phase::Execution,
        Instant::now() + Duration::from_secs(120)
    ));
    let wrong_permission = LtfsVolume::mount(&guarded_drive_12).unwrap();
    assert!(
        establish_active_media_owner(
            &catalog,
            wrong_permission,
            &serial,
            takeover_key,
            &detached,
            4 << 20
        )
        .await
        .is_err()
    );
    assert_eq!(
        catalog.claim_active_owner_epoch(&serial, 11).await.unwrap(),
        ActiveOwnerOutcome::AlreadyCurrent
    );
    let wrong_pr = LtfsVolume::mount(&guarded_drive_12).unwrap();
    assert!(
        establish_active_media_owner(
            &catalog,
            wrong_pr,
            &serial,
            ReservationKey::new(99, 12),
            &permission,
            4 << 20
        )
        .await
        .is_err()
    );
    assert_eq!(
        catalog.claim_active_owner_epoch(&serial, 11).await.unwrap(),
        ActiveOwnerOutcome::AlreadyCurrent
    );
    let recovered = LtfsVolume::mount(&guarded_drive_12).unwrap();
    let recovered = establish_active_media_owner(
        &catalog,
        recovered,
        &serial,
        takeover_key,
        &permission,
        4 << 20,
    )
    .await
    .unwrap();
    assert_eq!(
        catalog
            .cancel_active_file_reservation(&failed_intent)
            .await
            .unwrap(),
        PublishOutcome::StaleOwner
    );
    let takeover_intent = ActiveFileIntent {
        owner_epoch: 12,
        ..failed_intent
    };
    assert_eq!(recovered.index(), current);
    assert!(
        catalog
            .pending_active_file_reservations(namespace, None, 10)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    drop(recovered);

    // This time the unindexed data really reached the medium. The new owner
    // must close it into an empty generation before releasing Q/I claims.
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(takeover_key));
    let persistent_intent = ActiveFileIntent {
        name: b"persistent-tail".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        ..takeover_intent
    };
    assert!(
        commit_active_media_batch(
            &catalog,
            volume,
            Uuid::new_v4(),
            &[ActiveMediaUpload {
                intent: persistent_intent.clone(),
                spool: root.join("upload.bin"),
            }],
            64 << 20,
        )
        .await
        .is_err()
    );
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        let partition = &mut cartridge.partitions[1];
        partition.flushed = partition.objects.len();
    }));
    library.power_cut();
    let final_key = ReservationKey::new(73, 13);
    fence(&drive, final_key).unwrap();
    assert!(permission.renew(
        13,
        Phase::Execution,
        Instant::now() + Duration::from_secs(120)
    ));
    let guarded_drive_13 =
        GuardedTransport::new(Box::new(library.drive(0)), permission.clone(), 13);
    let volume = LtfsVolume::mount(&guarded_drive_13).unwrap();
    assert!(matches!(
        volume.recovery().dp.tail,
        TailKind::UnindexedData | TailKind::TruncatedIndex
    ));
    let recovered =
        establish_active_media_owner(&catalog, volume, &serial, final_key, &permission, 4 << 20)
            .await
            .unwrap();
    assert_eq!(recovered.index().generation, current.generation + 1);
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, baseline.volume_uuid)
            .await
            .unwrap(),
        recovered.index()
    );
    assert!(
        catalog
            .pending_active_volume_reservations(
                &serial,
                baseline.volume_uuid,
                current.generation + 1,
                None,
                10,
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert!(
        catalog
            .resolve_active_path(&serial, format!("/{pool}/persistent-tail").as_bytes())
            .await
            .unwrap()
            .is_none()
    );
    let recovery_index = recovered.index();
    drop(recovered);

    // An upgraded I receipt can also be stranded before batch sealing. Crash
    // after close_tail S4 but before FDB observation, then let owner 15 resume.
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(final_key));
    let upgraded_intent = ActiveFileIntent {
        name: b"upgraded-tail".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        owner_epoch: 13,
        volume_generation: recovery_index.generation + 1,
        expected_digest: ContentDigest::Sha256(Sha256::digest(bytes).into()),
        ..persistent_intent
    };
    assert_eq!(
        catalog.reserve_active_file(&upgraded_intent).await.unwrap(),
        PublishOutcome::Registered
    );
    volume
        .append_file("/upgraded-tail", &mut Cursor::new(bytes))
        .unwrap();
    let prepared = prepare_active_file(&volume, "/upgraded-tail", &upgraded_intent).unwrap();
    assert_eq!(
        catalog
            .complete_active_file(&prepared.receipt)
            .await
            .unwrap(),
        PublishOutcome::Registered
    );
    drop(volume);
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        let partition = &mut cartridge.partitions[1];
        partition.flushed = partition.objects.len();
    }));
    library.power_cut();
    assert!(catalog.advance_owner_epoch(&serial, 14).await.unwrap());
    let crash_key = ReservationKey::new(74, 14);
    fence(&drive, crash_key).unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(crash_key));
    assert!(matches!(
        catalog
            .begin_active_volume_recovery(&serial, 14, recovery_index)
            .await
            .unwrap(),
        tape_rs::managed_catalog::ActiveRecoveryOutcome::Begun
    ));
    let blocked = ActiveFileIntent {
        name: b"blocked-during-recovery".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        owner_epoch: 14,
        ..upgraded_intent.clone()
    };
    assert_eq!(
        catalog.reserve_active_file(&blocked).await.unwrap(),
        PublishOutcome::VolumeNotReady
    );
    volume.close_tail(TailPolicy::Discard).unwrap();
    drop(volume);
    library.power_cut();
    assert!(catalog.advance_owner_epoch(&serial, 15).await.unwrap());
    let resume_key = ReservationKey::new(75, 15);
    fence(&drive, resume_key).unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    assert_eq!(volume.recovery().dp.tail, TailKind::Complete);
    volume.set_reservation_guard(Some(resume_key));
    let recovered = recover_active_media_tail(&catalog, volume, &serial, 15)
        .await
        .unwrap();
    assert_eq!(recovered.index().generation, recovery_index.generation + 1);
    assert!(
        catalog
            .pending_active_volume_reservations(
                &serial,
                baseline.volume_uuid,
                recovered.index().generation,
                None,
                10
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert!(
        catalog
            .resolve_active_path(&serial, format!("/{pool}/upgraded-tail").as_bytes())
            .await
            .unwrap()
            .is_none()
    );
    drop(recovered);

    // Model a crash after the Open batch page moved Q into batch claims but
    // before the final Sealed header transaction. The I reverse index must
    // survive that page so the new owner can abort and release its permit.
    let open_previous = catalog
        .observed_active_volume_index(&serial, baseline.volume_uuid)
        .await
        .unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(resume_key));
    let open_intent = ActiveFileIntent {
        name: b"open-tail".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        owner_epoch: 15,
        volume_generation: open_previous.generation + 1,
        ..upgraded_intent
    };
    assert_eq!(
        catalog.reserve_active_file(&open_intent).await.unwrap(),
        PublishOutcome::Registered
    );
    volume
        .append_file("/open-tail", &mut Cursor::new(bytes))
        .unwrap();
    let open_receipt = prepare_active_file(&volume, "/open-tail", &open_intent)
        .unwrap()
        .receipt;
    assert_eq!(
        catalog.complete_active_file(&open_receipt).await.unwrap(),
        PublishOutcome::Registered
    );
    let open_batch = Uuid::new_v4();
    assert_eq!(
        catalog
            .stage_active_batch(open_batch, &[open_receipt])
            .await
            .unwrap(),
        ActiveBatchOutcome::Staged
    );
    assert!(
        catalog
            .pending_active_volume_reservations(
                &serial,
                baseline.volume_uuid,
                open_intent.volume_generation,
                None,
                10
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        catalog
            .pending_active_volume_upgrades(
                &serial,
                baseline.volume_uuid,
                open_intent.volume_generation,
                None,
                10
            )
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    let mut header_key = b"tape-rs/catalog/22/p/b/".to_vec();
    header_key.extend_from_slice(baseline.volume_uuid.as_bytes());
    header_key.extend_from_slice(&open_intent.volume_generation.to_be_bytes());
    let direct = foundationdb::Database::new(Some(&cluster)).unwrap();
    let tr = direct.create_trx().unwrap();
    let mut header = tr.get(&header_key, false).await.unwrap().unwrap().to_vec();
    assert_eq!(header[1], ActiveBatchPhase::Sealed as u8);
    header[1] = ActiveBatchPhase::Open as u8;
    tr.set(&header_key, &header);
    tr.commit().await.unwrap();
    assert_eq!(
        catalog
            .active_batch_status(&serial, baseline.volume_uuid, open_intent.volume_generation)
            .await
            .unwrap()
            .unwrap()
            .phase,
        ActiveBatchPhase::Open
    );
    drop(volume);
    assert!(library.with_cartridge_mut(barcode, |cartridge| {
        let partition = &mut cartridge.partitions[1];
        partition.flushed = partition.objects.len();
    }));
    library.power_cut();
    assert!(catalog.advance_owner_epoch(&serial, 16).await.unwrap());
    let open_key = ReservationKey::new(76, 16);
    fence(&drive, open_key).unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    assert_eq!(volume.recovery().dp.tail, TailKind::UnindexedData);
    volume.set_reservation_guard(Some(open_key));
    let recovered = recover_active_media_tail(&catalog, volume, &serial, 16)
        .await
        .unwrap();
    assert_eq!(recovered.index().generation, open_previous.generation + 1);
    assert!(
        catalog
            .active_batch_status(&serial, baseline.volume_uuid, open_intent.volume_generation)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        catalog
            .pending_active_volume_upgrades(
                &serial,
                baseline.volume_uuid,
                open_intent.volume_generation,
                None,
                10
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    drop(recovered);

    // A Full S4 may be durable while FDB still observes the preceding
    // generation. The new owner must prove that its complete file difference
    // is exactly the sealed batch before recording the generation.
    let before_full = catalog
        .observed_active_volume_index(&serial, baseline.volume_uuid)
        .await
        .unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(open_key));
    let full_intent = ActiveFileIntent {
        name: b"full-recovery".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        owner_epoch: 16,
        volume_generation: before_full.generation + 1,
        ..open_intent.clone()
    };
    assert_eq!(
        catalog.reserve_active_file(&full_intent).await.unwrap(),
        PublishOutcome::Registered
    );
    volume
        .append_file("/full-recovery", &mut Cursor::new(bytes))
        .unwrap();
    let full_receipt = prepare_active_file(&volume, "/full-recovery", &full_intent)
        .unwrap()
        .receipt;
    assert_eq!(
        catalog.complete_active_file(&full_receipt).await.unwrap(),
        PublishOutcome::Registered
    );
    let full_batch = Uuid::new_v4();
    assert_eq!(
        catalog
            .stage_active_batch(full_batch, &[full_receipt])
            .await
            .unwrap(),
        ActiveBatchOutcome::Staged
    );
    volume.sync().unwrap();
    assert!(!volume.committed_index_construct().incremental);
    drop(volume);
    library.power_cut();
    assert!(catalog.advance_owner_epoch(&serial, 17).await.unwrap());
    let full_key = ReservationKey::new(77, 17);
    fence(&drive, full_key).unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(full_key));
    let full_commit = recover_sealed_active_media_batch(&catalog, volume, &serial, 17)
        .await
        .unwrap();
    assert!(!full_commit.current_index().incremental);
    let full_commit = publish_active_media_batch(&catalog, full_commit)
        .await
        .unwrap();
    assert!(matches!(
        catalog
            .resolve_active_path(&serial, format!("/{pool}/full-recovery").as_bytes())
            .await
            .unwrap(),
        Some(ResolvedPath::File { .. })
    ));
    drop(full_commit);

    // A committed generation with a file and no matching empty-recovery
    // marker remains unknown to FDB and must never be silently discarded.
    let observed_before_unknown = catalog
        .observed_active_volume_index(&serial, baseline.volume_uuid)
        .await
        .unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(full_key));
    let hidden_intent = ActiveFileIntent {
        name: b"sealed-with-hidden".to_vec(),
        file_id: Uuid::new_v4(),
        operation_id: Uuid::new_v4(),
        owner_epoch: 17,
        volume_generation: observed_before_unknown.generation + 1,
        ..full_intent.clone()
    };
    assert_eq!(
        catalog.reserve_active_file(&hidden_intent).await.unwrap(),
        PublishOutcome::Registered
    );
    volume
        .append_file("/sealed-with-hidden", &mut Cursor::new(bytes))
        .unwrap();
    let hidden_receipt = prepare_active_file(&volume, "/sealed-with-hidden", &hidden_intent)
        .unwrap()
        .receipt;
    assert_eq!(
        catalog.complete_active_file(&hidden_receipt).await.unwrap(),
        PublishOutcome::Registered
    );
    assert_eq!(
        catalog
            .stage_active_batch(Uuid::new_v4(), &[hidden_receipt])
            .await
            .unwrap(),
        ActiveBatchOutcome::Staged
    );
    volume
        .append_file("/unknown-s4", &mut Cursor::new(bytes))
        .unwrap();
    volume.sync().unwrap();
    drop(volume);
    library.power_cut();
    assert!(catalog.advance_owner_epoch(&serial, 18).await.unwrap());
    let unknown_key = ReservationKey::new(78, 18);
    fence(&drive, unknown_key).unwrap();
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(unknown_key));
    let error = match recover_sealed_active_media_batch(&catalog, volume, &serial, 18).await {
        Ok(_) => panic!("额外介质文件不得登记为封存批次"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("封存批次与介质文件差异不一致"),
        "{error}"
    );
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    volume.set_reservation_guard(Some(unknown_key));
    assert!(
        recover_active_media_tail(&catalog, volume, &serial, 18)
            .await
            .is_err()
    );
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, baseline.volume_uuid)
            .await
            .unwrap(),
        observed_before_unknown
    );

    drop(db);
    drop(spool);
    fs::remove_dir_all(root).unwrap();
}

#[path = "support/fdb_owner_scheduling.rs"]
mod owner_scheduling;
