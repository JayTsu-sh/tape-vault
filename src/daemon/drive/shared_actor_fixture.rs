//! Drive actor exercise through the actual verified direct-input queue.
use super::*;
use crate::daemon::executor::write_queue::{UploadWindow, WriteArrival, WriteBody};
use crate::managed_catalog::{ActiveUploadSpec, ContentDigest, PublishOutcome};
use axum::body::Body;
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use sha2::{Digest, Sha256};

pub(crate) async fn fixture_queued_shared_actor(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    files: Arc<FileService>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    barcode: &str,
    retain_metadata: bool,
) {
    use crate::scsi::cdb::opcode;
    use crate::scsi::onboarding_test_fixture::LogicalObject;
    let (events, _received) = mpsc::channel();
    let (send, requests) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    let raw = library.drive_as(0, u32::from(owner.claim.node));
    let trace = raw.fixture_command_log_handle();
    let local_node = u64::from(owner.claim.node);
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
        context: context.clone(),
    };
    let catalog = control.catalog.clone();
    let serial = control.serial.clone();
    let route = control.route;
    let initial = catalog
        .observed_active_volume_index(&serial, owner.volume)
        .await
        .unwrap();
    let before_body = library.cartridge(barcode).unwrap().partitions[1]
        .objects
        .len();
    let mut inputs = [vec![0x11; 412 << 10], vec![0x22; 150 << 10], vec![0x33; 99]];
    inputs[1][100 << 10..].fill(0x44);
    #[cfg(feature = "hardware-fault-tests")]
    crate::daemon::write_perf_fixture::start();
    let mut replies = Vec::new();
    let subsequent = vec![0x44; 512 << 10];
    for (ordinal, payload) in inputs
        .iter()
        .chain((!retain_metadata).then_some(&subsequent))
        .enumerate()
    {
        let digest = Sha256::digest(payload).into();
        let request = catalog
            .prepare_active_upload(
                &serial,
                route,
                epoch,
                barcode,
                &ActiveUploadSpec {
                    pool_id: pool,
                    path: format!("/shared-packed-{ordinal}").into_bytes(),
                    operation_id: uuid::Uuid::new_v4(),
                    expected_version: None,
                    size: payload.len() as u64,
                    digest: ContentDigest::Sha256(digest),
                },
            )
            .await
            .unwrap()
            .request();
        if retain_metadata && ordinal != 2 {
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            let metadata = crate::ltfs::volume::FileMetadata::replacement(if ordinal == 0 {
                vec![]
            } else {
                vec![crate::ltfs::index::Xattr {
                    key: "tapers.s3.headers".into(),
                    value: STANDARD.encode(
                        serde_json::to_vec(
                            &serde_json::json!({"x-amz-meta-format": "shared-original"}),
                        )
                        .unwrap(),
                    ),
                    base64: true,
                }]
            });
            catalog
                .remember_s3_upload_operation(route, epoch, &request, &metadata, digest)
                .await
                .unwrap();
        }
        let (body, producer) = WriteBody::stream_with_window(UploadWindow::acquire(0).unwrap());
        crate::daemon::http::receive_stream(
            Body::from(payload.clone()),
            producer,
            payload.len() as u64,
            digest,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        let (reply, received) = mpsc::channel();
        send.send(ExecRequest::WriteLoadedDrive {
            round: owner.claim.round,
            epoch,
            intent: Box::new(request.clone()),
            body,
            queue: WriteArrival {
                independent: true,
                parent_plan_free: true,
                at: Instant::now(),
            },
            reply,
        })
        .unwrap();
        replies.push((request, received));
    }
    // All verified bodies precede dispatch. No timing-dependent sleeps.
    let worker_owner = owner.clone();
    let worker_files = files.clone();
    let observed_library = library.clone();
    let worker = std::thread::Builder::new()
        .name("shared-ready-actor".into())
        .stack_size(32 << 20)
        .spawn(move || {
            let permit = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(600);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permit.renew(worker_owner.claim.round, phase, deadline));
            }
            let node = worker_owner.claim.node;
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                Ok(Box::new(library.drive_as(0, u32::from(node))))
            });
            let device =
                GuardedTransport::new(Box::new(raw), permit.clone(), worker_owner.claim.round);
            reservation::verify_holder(&device, worker_owner.claim.reservation()).unwrap();
            let mut active = Worker::fenced_drive(worker_owner.claim, None, device);
            active.writer = Some(epoch);
            active.owner = Some(worker_owner.clone());
            active.onboarding_confirmed = true;
            active.shared_records_qualified = true;
            Worker {
                control,
                drive: worker_owner.drive,
                node,
                files: worker_files,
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
    let originals = replies
        .iter()
        .map(|(request, _)| request.clone())
        .collect::<Vec<_>>();
    for (ordinal, (request, reply)) in replies.into_iter().enumerate() {
        let outcome = reply.recv_timeout(Duration::from_secs(120)).unwrap();
        if ordinal == inputs.len() {
            // The next ordinary group arrived before terminal shared commit.
            // It remains unissued until idle maintenance or another volume.
            assert!(matches!(outcome, Err(ReadError::Busy(_))), "{outcome:?}");
            assert_eq!(
                catalog.active_upload_result(&request, route).await.unwrap(),
                None
            );
        } else {
            assert_eq!(outcome.unwrap(), 1);
            assert_eq!(
                catalog.active_upload_result(&request, route).await.unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
        }
    }
    #[cfg(feature = "hardware-fault-tests")]
    {
        let counts = crate::daemon::write_perf_fixture::finish();
        println!("SHARED_COPY_AUDIT {counts}");
        {
            assert_eq!(counts["receive_overflow_copy"]["bytes"], 0);
            assert_eq!(
                counts["direct_reader_copy"]["bytes"],
                inputs.iter().map(Vec::len).sum::<usize>()
            );
            assert_eq!(counts["prefetch_swap"]["bytes"], 0);
        }
    }
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap(),
        initial
    );
    {
        let commands = trace.lock().unwrap();
        assert_eq!(
            commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
            2
        );
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                .count(),
            1
        );
        assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
    }
    let cartridge = observed_library.cartridge(barcode).unwrap();
    let actual = &cartridge.partitions[1].objects[before_body..];
    {
        assert_eq!(actual.len(), 2);
        let LogicalObject::Record(first) = &actual[0] else {
            panic!("first shared record")
        };
        let LogicalObject::Record(second) = &actual[1] else {
            panic!("second shared record")
        };
        assert_eq!(first.len(), 512 << 10);
        assert_eq!(&first[..412 << 10], inputs[0]);
        assert_eq!(&first[412 << 10..], &inputs[1][..100 << 10]);
        assert_eq!(&second[..50 << 10], &inputs[1][100 << 10..]);
        assert_eq!(&second[50 << 10..], inputs[2]);
    }
    let s3 = TowerToHyperService::new(super::super::http::s3::drive_write_router(
        catalog.clone(),
        std::collections::BTreeMap::from([(serial.clone(), route)]),
        context,
        Default::default(),
        vec![drive],
        Default::default(),
    ));
    let bucket = super::super::http::s3::bucket_name(&serial, &pool.to_string());
    for (ordinal, payload) in inputs.iter().enumerate() {
        let response = s3
            .call(
                axum::http::Request::builder()
                    .method("GET")
                    .uri(format!("/{bucket}/shared-packed-{ordinal}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        if retain_metadata && ordinal == 1 {
            assert_eq!(response.headers()["x-amz-meta-format"], "shared-original");
        }
        assert_eq!(
            axum::body::to_bytes(response.into_body(), payload.len())
                .await
                .unwrap(),
            payload.as_slice()
        );
    }
    let response = s3
        .call(
            axum::http::Request::builder()
                .method("GET")
                .uri(format!("/{bucket}/shared-packed-1"))
                .header("range", "bytes=102399-102400")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 2).await.unwrap(),
        &inputs[1][102399..102401]
    );
    // Let the actual actor observe continuous inactivity after this last
    // foreground read. It may now settle the exact original DP-only Full.
    let settled = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let index = catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap();
            if index != initial {
                break index;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(settled.generation, initial.generation + 1);
    assert!(!settled.incremental);
    for (ordinal, request) in originals.iter().enumerate() {
        let original = catalog.active_upload_result(request, route).await.unwrap();
        assert_eq!(
            original,
            if ordinal == inputs.len() {
                None
            } else {
                Some(PublishOutcome::AlreadyApplied(1))
            }
        );
    }
    if retain_metadata {
        let response = s3
            .call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/{bucket}/shared-packed-1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-amz-meta-format"], "shared-original");
        let response = s3
            .call(
                axum::http::Request::builder()
                    .method("GET")
                    .uri(format!("/{bucket}/shared-packed-1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-amz-meta-format"], "shared-original");
        assert_eq!(
            axum::body::to_bytes(response.into_body(), inputs[1].len())
                .await
                .unwrap(),
            inputs[1]
        );
    }
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    worker.join().unwrap();
}
