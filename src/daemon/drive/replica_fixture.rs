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

type ObservedMember = (
    Uuid,
    String,
    Uuid,
    u64,
    Arc<Mutex<Vec<u8>>>,
    Arc<FileService>,
);

pub(crate) async fn fixture_multi_drive_http(
    catalog: Arc<ManagedCatalog>,
    parent: Option<Uuid>,
    routes: BTreeMap<String, crate::managed_catalog::ActiveLibraryRoute>,
    fixtures: Vec<Fixture>,
    root: PathBuf,
) {
    let _ = env_logger::try_init();
    let mut drives = Vec::new();
    let mut workers = Vec::new();
    let mut members: Vec<ObservedMember> = Vec::new();
    let mut observed_media = Vec::new();
    for (control, owner, epoch, pool, library, generation) in fixtures {
        let (events, _received) = mpsc::channel();
        let (send, requests) = mpsc::channel();
        let (ready, initialized) = mpsc::channel();
        let raw = library.drive_as(0, u32::from(owner.claim.node));
        if parent.is_none() && observed_media.is_empty() {
            use crate::scsi::{
                cdb::opcode,
                onboarding_test_fixture::{Fault, FaultAction},
            };
            raw.inject(Fault {
                opcode: opcode::WRITE_6,
                action: FaultAction::CheckCondition {
                    sense_key: 3,
                    asc: 12,
                    ascq: 0,
                },
                after: 1,
                remaining: 1,
            });
        }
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
            read_control: Some(control.clone()),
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
    let first_drive = drives[0].drive.clone();
    let s3 = TowerToHyperService::new(super::super::http::s3::drive_write_router(
        catalog.clone(),
        routes.clone(),
        drives[0].context.clone(),
        Default::default(),
        drives,
        Default::default(),
    ));
    let Some(parent) = parent else {
        verify_independent_worker_fault(
            &native,
            &s3,
            &catalog,
            &routes,
            &first_drive,
            &members,
            &observed_media,
        )
        .await;
        for (send, worker, _received) in workers {
            let (done, stopped) = mpsc::channel();
            send.send(ExecRequest::Shutdown { done: Some(done) })
                .unwrap();
            stopped.recv_timeout(Duration::from_secs(120)).unwrap();
            worker.join().unwrap();
        }
        return;
    };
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

// Public logical requests on two independent pools, using the same router
// and real drive actors. The simulator reports current medium error on the
// second modifying CDB of file 2. FDB owns the original upload result.
async fn verify_independent_worker_fault(
    native: &TowerToHyperService<axum::Router>,
    s3: &TowerToHyperService<axum::Router>,
    catalog: &ManagedCatalog,
    routes: &BTreeMap<String, crate::managed_catalog::ActiveLibraryRoute>,
    failed_drive: &str,
    members: &[ObservedMember],
    media: &[crate::scsi::onboarding_test_fixture::SimLibrary],
) {
    use crate::scsi::cdb::opcode;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let (failed_pool, failed_serial, failed_volume, failed_base, failed_trace, _) = &members[0];
    let (healthy_pool, healthy_serial, _, _, healthy_trace, _) = &members[1];
    let data = vec![0x3a; 1 << 20];
    let previous = vec![0x5a; data.len()];
    let independent = vec![0x6b; data.len()];
    let sha = format!("{:x}", Sha256::digest(&data));
    let bucket = super::super::http::s3::bucket_name(healthy_serial, &healthy_pool.to_string());
    let s3_put = |name: &str, content: &[u8]| {
        axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/{bucket}/{name}"))
            .header("content-length", content.len())
            .header(
                "x-amz-content-sha256",
                format!("{:x}", Sha256::digest(content)),
            )
            .body(Body::from(content.to_vec()))
            .unwrap()
    };
    let healthy_before = healthy_trace.lock().unwrap().len();
    assert_eq!(
        s3.call(s3_put("file-1", &previous)).await.unwrap().status(),
        200
    );
    let query = |name: &str| {
        format!(
            "pool={failed_pool}&path={}",
            URL_SAFE_NO_PAD.encode(format!("/{name}"))
        )
    };
    let prepare = |name: &str| {
        axum::http::Request::builder()
            .method("POST")
            .uri(format!(
                "/v1/fdb/uploads/{failed_serial}/prepare?{}",
                query(name)
            ))
            .body(Body::from(
                serde_json::json!({
                    "operation":Uuid::new_v4(), "size":data.len(), "previous":null,
                    "barcode":null, "sha256":sha,
                })
                .to_string(),
            ))
            .unwrap()
    };
    let mut originals = Vec::new();
    // File 5 depends on file 2's path. Both conditions are fixed before
    // file 2 reaches the device; file 3 is independent but still unbound.
    for name in ["file-2", "file-3", "file-2"] {
        let response = native.call(prepare(name)).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let prepared: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        originals.push((name, prepared["metadata"].as_str().unwrap().to_owned()));
    }
    let put = |(name, metadata): &(&str, String)| {
        axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/v1/fdb/files/{failed_serial}?{}", query(name)))
            .header("content-length", data.len())
            .header("x-tapers-fdb-write", metadata)
            .body(Body::from(data.clone()))
            .unwrap()
    };
    let progress_request = |(name, metadata): &(&str, String)| {
        axum::http::Request::builder()
            .uri(format!("/v1/fdb/uploads/{failed_serial}?{}", query(name)))
            .header("x-tapers-fdb-write", metadata)
            .body(Body::empty())
            .unwrap()
    };
    let before = failed_trace.lock().unwrap().len();
    use futures_util::StreamExt;
    let (release, withheld) = tokio::sync::oneshot::channel();
    let first = bytes::Bytes::copy_from_slice(&data[..512 << 10]);
    let last = bytes::Bytes::copy_from_slice(&data[512 << 10..]);
    let mut request = put(&originals[0]);
    *request.body_mut() = Body::from_stream(
        futures_util::stream::once(async { Ok::<_, std::io::Error>(first) }).chain(
            futures_util::stream::once(async {
                withheld.await.unwrap();
                Ok(last)
            }),
        ),
    );
    let predecessor = native.call(request);
    tokio::pin!(predecessor);
    // Wait for the original FDB reservation while leaving its second record
    // unavailable. No successful receipt or completed predecessor can exist.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                _ = &mut predecessor => panic!("predecessor completed before its final record"),
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            let response = native.call(progress_request(&originals[0])).await.unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let progress: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if progress["phase"] == "pending" {
                break;
            }
        }
    })
    .await
    .unwrap();
    let (intake, accepted) = tokio::sync::oneshot::channel();
    let dependent_bytes = bytes::Bytes::copy_from_slice(&data);
    let mut request = put(&originals[2]);
    *request.body_mut() = Body::from_stream(futures_util::stream::once(async {
        intake.send(()).unwrap();
        Ok::<_, std::io::Error>(dependent_bytes)
    }));
    let dependent = native.call(request);
    tokio::pin!(dependent);
    tokio::select! {
        result = &mut dependent => panic!("dependent finished before predecessor settled: {:?}", result.unwrap().status()),
        result = tokio::time::timeout(Duration::from_secs(10), accepted) => result.unwrap().unwrap(),
    }
    // Healthy independent work publishes while both predecessor and same-key
    // dependent are still outstanding. The dependent cannot write or publish.
    let independent_before = healthy_trace.lock().unwrap().len();
    assert!(
        healthy_trace.lock().unwrap()[healthy_before..independent_before]
            .iter()
            .filter(|&&op| op == opcode::WRITE_6)
            .count()
            >= 2
    );
    tokio::select! {
        _ = &mut predecessor => panic!("predecessor completed without its suffix"),
        _ = &mut dependent => panic!("dependent completed before predecessor settled"),
        result = s3.call(s3_put("file-4", &independent)) => assert_eq!(result.unwrap().status(), 200),
    }
    assert!(
        healthy_trace.lock().unwrap()[independent_before..]
            .iter()
            .filter(|&&op| op == opcode::WRITE_6)
            .count()
            >= 2
    );
    let response = native.call(progress_request(&originals[2])).await.unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    let progress: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(progress["phase"], "ready");
    release.send(()).unwrap();
    let (failure, dependent_failure) = tokio::join!(predecessor, dependent);
    let failure = failure.unwrap();
    assert!(!dependent_failure.unwrap().status().is_success());
    assert!(!failure.status().is_success());
    let response = native.call(progress_request(&originals[0])).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 202, "{}", String::from_utf8_lossy(&bytes));
    let progress: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(progress["phase"], "pending");
    assert_eq!(progress["retry_allowed"], false);
    // Failed-volume requests and original replay cannot reissue media CDBs.
    let failed_commands = failed_trace.lock().unwrap().clone();
    for original in &originals {
        assert!(
            !native
                .call(put(original))
                .await
                .unwrap()
                .status()
                .is_success()
        );
    }
    assert_eq!(*failed_trace.lock().unwrap(), failed_commands);
    for (original, expected_phase) in originals.iter().zip(["pending", "ready", "ready"]) {
        let response = native.call(progress_request(original)).await.unwrap();
        assert_eq!(response.status(), 202);
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let progress: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(progress["phase"], expected_phase);
        assert_eq!(progress["retry_allowed"], expected_phase == "ready");
    }
    for (name, expected) in [("file-1", &previous), ("file-4", &independent)] {
        let response = s3
            .call(
                axum::http::Request::builder()
                    .uri(format!("/{bucket}/{name}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), data.len())
                .await
                .unwrap()
                .as_ref(),
            expected.as_slice()
        );
    }
    let failed_bucket =
        super::super::http::s3::bucket_name(failed_serial, &failed_pool.to_string());
    for name in ["file-2", "file-3"] {
        assert_eq!(
            s3.call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/{failed_bucket}/{name}"))
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
            404
        );
    }
    assert_eq!(
        catalog
            .observed_active_volume_index(failed_serial, *failed_volume)
            .await
            .unwrap()
            .generation,
        *failed_base
    );
    let route = routes[failed_serial];
    assert!(
        catalog
            .active_drive_read_owner(failed_serial, route, failed_drive)
            .await
            .unwrap()
            .is_none()
    );
    let resident = catalog
        .drive_read_status(failed_serial, route, failed_drive)
        .await
        .unwrap()
        .owner
        .unwrap();
    assert_eq!(resident.volume, *failed_volume);
    let original_claim = DeviceClaim {
        node: 1,
        round: 101,
    };
    assert_eq!(resident.claim, original_claim);
    for node in [1, 2] {
        assert!(
            catalog
                .drive_path_write_eligible(failed_serial, route, failed_drive, node)
                .await
                .unwrap()
        );
    }
    assert_eq!(media[0].loaded_barcode(0).as_deref(), Some("DR0001L8"));
    assert_eq!(*failed_trace.lock().unwrap(), failed_commands);
    let key = original_claim.reservation();
    reservation::verify_holder(&media[0].drive_as(0, 1), key).unwrap();
    let commands = failed_trace.lock().unwrap();
    let commands = &commands[before..];
    assert_eq!(
        commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
        2
    );
    assert!(!commands.contains(&opcode::WRITE_FILEMARKS_6));
    assert!(!commands.contains(&opcode::LOAD_UNLOAD));
    assert!(!commands.contains(&opcode::PERSISTENT_RESERVE_OUT));
}
