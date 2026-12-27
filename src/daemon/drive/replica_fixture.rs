use super::*;
use crate::managed_catalog::ManagedCatalog;
use axum::body::Body;
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf};
use uuid::Uuid;

type Fixture = (
    DeviceCatalog,
    DriveReadOwner,
    u64,
    Uuid,
    crate::scsi::onboarding_test_fixture::SimLibrary,
    u64,
);

pub(crate) async fn fixture_replica_http(
    catalog: Arc<ManagedCatalog>,
    parent: Uuid,
    routes: BTreeMap<String, crate::managed_catalog::ActiveLibraryRoute>,
    fixtures: Vec<Fixture>,
    root: PathBuf,
) {
    let _ = env_logger::try_init();
    let mut drives = Vec::new();
    let mut workers = Vec::new();
    let mut members = Vec::new();
    let mut observed_media = Vec::new();
    for (control, owner, epoch, pool, library, generation) in fixtures {
        let (events, _received) = mpsc::channel();
        let (send, requests) = mpsc::channel();
        let (ready, initialized) = mpsc::channel();
        let raw = library.drive_as(0, u32::from(owner.claim.node));
        observed_media.push(library.clone());
        let trace = raw.fixture_command_log_handle();
        let local_node = u64::from(owner.claim.node);
        let files = FileService::new(root.join(format!("spool-{pool}"))).unwrap();
        let context = Arc::new(RuntimeContext {
            status: Arc::new(Mutex::new(RaftNodeStatus {
                id: local_node,
                executor: Some(super::super::state::Executor {
                    node: local_node,
                    term: 1,
                    round: owner.claim.round,
                    fenced: true,
                }),
                executor_ready: true,
                ..Default::default()
            })),
            files: files.clone(),
            exec: Mutex::new(send.clone()),
            node: Mutex::new(events.clone()),
            client_addrs: Default::default(),
            wait_timeout: Duration::from_secs(120),
        });
        let drive = DriveHandle {
            library: control.serial.clone(),
            drive: owner.drive.clone(),
            context,
        };
        members.push((
            pool,
            control.serial.clone(),
            owner.volume,
            generation,
            trace,
            files.clone(),
        ));
        let worker = std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(move || {
                let permit = Arc::new(Permission::default());
                let deadline = Instant::now() + Duration::from_secs(600);
                for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                    assert!(permit.renew(owner.claim.round, phase, deadline));
                }
                let node = owner.claim.node;
                let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                    Ok(Box::new(library.drive_as(0, u32::from(node))))
                });
                let device =
                    GuardedTransport::new(Box::new(raw), permit.clone(), owner.claim.round);
                reservation::verify_holder(&device, owner.claim.reservation()).unwrap();
                let mut active = Worker::fenced_drive(owner.claim, None, device);
                active.writer = Some(epoch);
                active.owner = Some(owner.clone());
                active.onboarding_confirmed = true;
                Worker {
                    control,
                    drive: owner.drive,
                    node,
                    files,
                    events,
                    writable: true,
                    shared_ie: None,
                }
                .run(open, requests, ready, Some((permit, active)));
            })
            .unwrap();
        initialized
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        drives.push(drive);
        workers.push((send, worker, _received));
    }
    let native = TowerToHyperService::new(
        super::super::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            routes.clone(),
            Default::default(),
            Default::default(),
            drives.clone(),
            Default::default(),
        )
        .unwrap(),
    );
    let s3 = TowerToHyperService::new(super::super::http::s3::drive_write_router(
        catalog.clone(),
        routes.clone(),
        drives[0].context.clone(),
        Default::default(),
        drives,
        Default::default(),
    ));
    let url = format!("/replica-{parent}/s3");
    let data = vec![0x5a; 150 << 10];
    let sha = format!("{:x}", Sha256::digest(&data));
    let operation = Uuid::new_v4();
    let put = || {
        axum::http::Request::builder()
            .method("PUT")
            .uri(&url)
            .header("content-length", data.len())
            .header("x-amz-content-sha256", &sha)
            .header("x-tapers-operation", operation.to_string())
            .body(Body::from(data.clone()))
            .unwrap()
    };
    let response = s3.call(put()).await.unwrap();
    let status = response.status();
    let tag = response.headers().get("etag").cloned();
    let response = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    if status != 200 {
        eprintln!(
            "job={:?}",
            catalog
                .replica_archive_status(parent, operation, false, &routes)
                .await
        );
        for (_, serial, _, _, trace, _) in &members {
            eprintln!("{serial} commands={}", trace.lock().unwrap().len());
        }
    }
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&response));
    let tag = tag.unwrap();
    let receipt = catalog
        .replica_archive_status(parent, operation, false, &routes)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt["status"], "committed");
    for (_, serial, volume, base, trace, _) in &members {
        let index = catalog
            .observed_active_volume_index(serial, *volume)
            .await
            .unwrap();
        assert_eq!(index.generation, *base);
        let commands = trace.lock().unwrap();
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                .count(),
            1
        );
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                .count(),
            1
        );
    }
    for (index, library) in observed_media.iter().enumerate() {
        let barcode = format!("DR{:04}L8", index + 1);
        let cartridge = library.cartridge(&barcode).unwrap();
        assert!(cartridge.partitions[1].objects.iter().any(|object| {
            matches!(object, crate::scsi::onboarding_test_fixture::LogicalObject::Record(bytes)
                if bytes == &data)
        }));
    }
    assert_eq!(s3.call(put()).await.unwrap().status(), 200);
    assert_eq!(
        catalog
            .replica_archive_status(parent, operation, false, &routes)
            .await
            .unwrap()
            .unwrap(),
        receipt
    );
    for (_, _, _, _, trace, _) in &members {
        assert_eq!(
            trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                .count(),
            1
        );
    }
    let get = || {
        axum::http::Request::builder()
            .uri(&url)
            .body(Body::empty())
            .unwrap()
    };
    let response = s3.call(get()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), data.len())
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(bytes.as_ref(), data);
    let wait_idle = |advance| {
        let catalog = catalog.clone();
        let volumes: Vec<_> = members
            .iter()
            .map(|(_, serial, volume, base, _, _)| (serial.clone(), *volume, *base))
            .collect();
        async move {
            tokio::time::timeout(Duration::from_secs(150), async {
                loop {
                    let mut settled = true;
                    for (serial, volume, base) in &volumes {
                        let index = catalog
                            .observed_active_volume_index(serial, *volume)
                            .await
                            .unwrap();
                        settled &= index.generation == base + advance;
                    }
                    if settled {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    wait_idle(1).await;
    let empty_sha = format!("{:x}", Sha256::digest([]));
    let zero = |condition: axum::http::HeaderValue| {
        axum::http::Request::builder()
            .method("PUT")
            .uri(&url)
            .header("content-length", 0)
            .header("x-amz-content-sha256", &empty_sha)
            .header("if-match", condition)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        s3.call(zero("\"wrong\"".parse().unwrap()))
            .await
            .unwrap()
            .status(),
        412
    );
    let baseline: Vec<_> = members
        .iter()
        .map(|(_, _, _, _, trace, _)| trace.lock().unwrap().len())
        .collect();
    let response = s3.call(zero(tag.clone())).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    for ((_, _, _, _, trace, _), start) in members.iter().zip(baseline) {
        let commands = trace.lock().unwrap();
        assert!(!commands[start..].contains(&crate::scsi::cdb::opcode::WRITE_6));
        assert!(!commands[start..].contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6));
    }
    let response = s3.call(get()).await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap()
            .is_empty()
    );
    let replay = s3.call(put()).await.unwrap();
    assert_eq!(replay.status(), 200);
    assert_eq!(replay.headers()["etag"], tag);
    assert_eq!(
        catalog
            .replica_archive_status(parent, operation, false, &routes)
            .await
            .unwrap()
            .unwrap(),
        receipt
    );
    wait_idle(2).await;

    let operation = Uuid::new_v4();
    let base = format!("/v1/fdb/replicated-pools/{parent}/archives");
    let archive = crate::replicated_pool::ReplicatedArchive {
        operation,
        path: "/native".into(),
        previous: None,
        size: data.len() as u64,
        sha256: Sha256::digest(&data).into(),
    };
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(&base)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&archive).unwrap()))
        .unwrap();
    let response = native.call(request).await.unwrap();
    assert_eq!(response.status(), 202);
    let upload = |pool, content: Vec<u8>| {
        axum::http::Request::builder()
            .method("PUT")
            .uri(format!("{base}/{operation}/members/{pool}"))
            .header("content-length", content.len())
            .body(Body::from(content))
            .unwrap()
    };
    let parent_url = format!("/replica-{parent}/native");
    let head = || {
        axum::http::Request::builder()
            .method("HEAD")
            .uri(&parent_url)
            .body(Body::empty())
            .unwrap()
    };
    let list = || {
        axum::http::Request::builder()
            .uri(format!("/replica-{parent}?list-type=2"))
            .body(Body::empty())
            .unwrap()
    };
    let first = native
        .call(upload(members[0].0, data.clone()))
        .await
        .unwrap();
    let status = first.status();
    let body = axum::body::to_bytes(first.into_body(), 8192).await.unwrap();
    assert_eq!(status, 202, "{}", String::from_utf8_lossy(&body));
    assert_eq!(s3.call(head()).await.unwrap().status(), 404);
    let response = s3.call(list()).await.unwrap();
    assert_eq!(response.status(), 200);
    let xml = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&xml).contains("<Key>native</Key>"));
    let invalid = native
        .call(upload(members[1].0, vec![0; data.len()]))
        .await
        .unwrap();
    assert!(!invalid.status().is_success());
    assert_eq!(s3.call(head()).await.unwrap().status(), 404);
    let second = native
        .call(upload(members[1].0, data.clone()))
        .await
        .unwrap();
    let status = second.status();
    let body = axum::body::to_bytes(second.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    assert_eq!(s3.call(head()).await.unwrap().status(), 200);
    let response = s3
        .call(
            axum::http::Request::builder()
                .uri(&parent_url)
                .header("range", "bytes=11-31")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 21)
            .await
            .unwrap()
            .as_ref(),
        &data[11..32]
    );
    let response = s3.call(list()).await.unwrap();
    assert_eq!(response.status(), 200);
    let xml = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&xml).contains("<Key>native</Key>"));
    assert!(String::from_utf8_lossy(&xml).contains("<Key>s3</Key>"));
    wait_idle(3).await;
    for (_, _, _, _, _, files) in &members {
        assert_eq!(std::fs::read_dir(files.spool_dir()).unwrap().count(), 0);
    }
    for (send, worker, _received) in workers {
        let (done, stopped) = mpsc::channel();
        send.send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(120)).unwrap();
        worker.join().unwrap();
    }
}
