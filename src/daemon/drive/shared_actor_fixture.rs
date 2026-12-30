//! Drive actor exercise through the actual verified direct-input queue.
use super::*;
use crate::daemon::executor::write_queue::{UploadWindow, WriteArrival, WriteBody};
use crate::ltfs::volume::LtfsVolume;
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
    format_time: String,
    retain_metadata: bool,
    mixed: bool,
    hetero: bool,
    initial_short: bool,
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
        read_control: Some(control.clone()),
    };
    let catalog = control.catalog.clone();
    let serial = control.serial.clone();
    let route = control.route;
    // This evidence exists only in the isolated fixture's FDB. Normal
    // actor admission must consume it instead of manually assigning flags.
    let evidence = crate::managed_catalog::PhysicalWriteEvidence {
        report_sha256: "ab".repeat(32),
        ltfs_report_sha256: Some("cd".repeat(32)),
    };
    let qualification = crate::managed_catalog::DriveWriteQualification {
        scope: crate::managed_catalog::PhysicalWriteScope {
            library_serial: serial.clone(),
            drive_serial: owner.drive.clone(),
            vendor: "SIM".into(),
            product: "TAPE-RS DRIVE".into(),
            firmware: "0001".into(),
            volume_uuid: owner.volume,
            format_time,
            profile: crate::managed_catalog::WRITE_QUALIFICATION_PROFILE.into(),
        },
        paged_fixed: hetero.then_some(evidence.clone()),
        shared_records: Some(evidence),
    };
    // Exercise the operator's pre-acceptance path in the fault build. In
    // the normal build all three scenarios require both approved reports.
    let trial = cfg!(feature = "hardware-fault-tests") && initial_short;
    let mut paged_only = qualification.clone();
    paged_only.shared_records = None;
    let expected_approval = if trial { &paged_only } else { &qualification }.clone();
    let initial = catalog
        .observed_active_volume_index(&serial, owner.volume)
        .await
        .unwrap();
    let before_body = library.cartridge(barcode).unwrap().partitions[1]
        .objects
        .len();
    let mut shared = [vec![0x11; 412 << 10], vec![0x22; 150 << 10], vec![0x33; 99]];
    shared[1][100 << 10..].fill(0x44);
    let ordinary = vec![0x55; if hetero { 8 << 20 } else { 512 << 10 }];
    let shared_first = hetero && !mixed;
    assert!(!initial_short || shared_first);
    let offset = if initial_short {
        1
    } else if hetero && !shared_first {
        17
    } else {
        usize::from(mixed)
    };
    let subsequent = vec![0x44; if hetero { 8 << 20 } else { 512 << 10 }];
    let initial_record = vec![0x66; 89];
    let mut inputs = if initial_short {
        vec![&initial_record]
    } else {
        vec![&ordinary; offset]
    };
    inputs.extend(shared.iter());
    if hetero {
        inputs.push(&subsequent);
    }
    let short = vec![0x77; 131];
    if shared_first {
        inputs.push(&short);
    }
    let shared_operations: [_; 3] = std::array::from_fn(|_| uuid::Uuid::new_v4());
    #[cfg(feature = "hardware-fault-tests")]
    {
        crate::daemon::write_perf_fixture::start();
        crate::shared_copy_audit::start(shared_operations, shared.iter().map(Vec::len).sum());
    }
    let mut replies = Vec::new();
    let mut producers = Vec::new();
    let mut next_arrivals = Vec::new();
    for (ordinal, payload) in inputs
        .iter()
        .copied()
        .chain((!hetero && (!retain_metadata || mixed)).then_some(&subsequent))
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
                    operation_id: if (offset..offset + shared.len()).contains(&ordinal) {
                        shared_operations[ordinal - offset]
                    } else {
                        uuid::Uuid::new_v4()
                    },
                    expected_version: None,
                    size: payload.len() as u64,
                    digest: ContentDigest::Sha256(digest),
                },
            )
            .await
            .unwrap()
            .request();
        if retain_metadata && (offset..offset + 2).contains(&ordinal) {
            use base64::{Engine as _, engine::general_purpose::STANDARD};
            let metadata = crate::ltfs::volume::FileMetadata::replacement(if ordinal == offset {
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
        let size = payload.len() as u64;
        let receive = crate::daemon::http::receive_stream(
            Body::from(payload.clone()),
            producer,
            size,
            digest,
            Duration::from_secs(180),
        );
        if hetero && size >= (8 << 20) {
            producers.push(tokio::spawn(receive));
            tokio::time::timeout(Duration::from_secs(10), async {
                while !body.ready_for(size) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        } else {
            receive.await.unwrap();
        }
        let (reply, received) = mpsc::channel();
        let message = ExecRequest::WriteLoadedDrive {
            round: owner.claim.round,
            epoch,
            intent: Box::new(request.clone()),
            body,
            queue: WriteArrival {
                independent: hetero || !mixed || ordinal != 0,
                parent_plan_free: true,
                at: Instant::now(),
            },
            reply,
        };
        if hetero
            && ordinal
                >= if initial_short {
                    1
                } else if shared_first {
                    offset + 3
                } else {
                    offset
                }
        {
            next_arrivals.push(message);
        } else {
            send.send(message).unwrap();
        }
        replies.push((request, received));
    }
    // The first cohort is ready before dispatch. The next cohort arrives
    // as soon as the first durable PUT returns, before any idle maintenance.
    let worker_owner = owner.clone();
    let worker_files = files.clone();
    let observed_library = library.clone();
    let qualification_trace = trace.clone();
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
            let qualification_device = library.drive_as(0, u32::from(node));
            let qualification_fault_devices = [
                library.drive_as(0, u32::from(node)),
                library.drive_as(0, u32::from(node)),
                library.drive_as(0, u32::from(node)),
                library.drive_as(0, u32::from(node)),
            ];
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
            let worker = Worker {
                control,
                drive: worker_owner.drive.clone(),
                node,
                files: worker_files,
                events,
                writable: true,
                shared_ie: None,
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            if hetero {
                // An absent qualification and stale firmware/format must
                // leave the actual writer claim usable only for ordinary PUT.
                let claim = |drive: &mut ActiveDrive| {
                    runtime.block_on(worker.claim_writer(
                        drive,
                        &permit,
                        worker_owner.claim.round,
                        worker_owner.volume,
                    ))
                };
                let catalog = &worker.control.catalog;
                let record = |approval: &_| {
                    runtime.block_on(catalog.record_drive_write_qualification(approval))
                };
                // Shared evidence alone cannot authorize either layout.
                let mut shared_only = qualification.clone();
                shared_only.paged_fixed = None;
                for approval in [None, Some(&shared_only)] {
                    if let Some(approval) = approval {
                        record(approval).unwrap();
                        active.clear_write_qualification();
                    }
                    let before = qualification_trace.lock().unwrap().len();
                    assert_eq!(claim(&mut active).unwrap(), epoch);
                    assert!(
                        !active.paged_continuation_qualified && !active.shared_records_qualified
                    );
                    let trace = qualification_trace.lock().unwrap();
                    let issued = &trace[before..];
                    assert!(
                        !issued.iter().any(|op| matches!(
                            *op,
                            opcode::INQUIRY | opcode::LOCATE_16 | opcode::READ_6
                        )),
                        "unqualified writer probed the mount: {issued:x?}"
                    );
                }
                for stale in [
                    {
                        let mut r = qualification.clone();
                        r.scope.firmware = "0002".into();
                        r
                    },
                    {
                        let mut r = qualification.clone();
                        r.scope.format_time = "different-format".into();
                        r
                    },
                ] {
                    record(&stale).unwrap();
                    // A fresh guarded writer ownership boundary, with the same
                    // physically retained PR in this isolated simulator.
                    active.clear_write_qualification();
                    assert_eq!(claim(&mut active).unwrap(), epoch);
                    assert!(
                        !active.paged_continuation_qualified && !active.shared_records_qualified
                    );
                }
                // FDB evidence never authorizes a different volume or a writer
                // whose actual PR has been lost.
                assert!(
                    runtime
                        .block_on(worker.claim_writer(
                            &mut active,
                            &permit,
                            worker_owner.claim.round,
                            uuid::Uuid::new_v4()
                        ))
                        .is_err()
                );
                reservation::release_and_unregister(
                    &qualification_device,
                    worker_owner.claim.reservation(),
                )
                .unwrap();
                assert!(matches!(claim(&mut active), Err(ReadError::Lost(_))));
                assert!(matches!(
                    reservation::fence(&qualification_device, worker_owner.claim.reservation())
                        .unwrap(),
                    FenceOutcome::Fenced { .. }
                ));
                active.clear_write_qualification();
                record(&paged_only).unwrap();
                assert_eq!(claim(&mut active).unwrap(), epoch);
                assert!(active.paged_continuation_qualified);
                assert!(!active.shared_records_qualified);
                let mut missing_ltfs = qualification.clone();
                missing_ltfs
                    .shared_records
                    .as_mut()
                    .unwrap()
                    .ltfs_report_sha256 = None;
                assert!(record(&missing_ltfs).is_err());
                active.clear_write_qualification();
                if trial {
                    #[cfg(feature = "hardware-fault-tests")]
                    {
                        let candidate = serde_json::json!({
                            "scope": qualification.scope,
                            "paged_fixed": true,
                            "shared_records": true,
                        });
                        let stale_scopes = [
                            ("format_time", ""),
                            ("format_time", "different-format"),
                            ("firmware", "0002"),
                            ("drive_serial", "other-drive"),
                            ("volume_uuid", "00000000-0000-0000-0000-000000000001"),
                        ]
                        .map(|(field, stale)| {
                            let mut other = candidate.clone();
                            other["scope"][field] = stale.into();
                            other.to_string()
                        });
                        // A broken global trial cannot revoke an independently
                        // reviewed grant or confer a new one.
                        let mut invalid_flags = candidate.clone();
                        invalid_flags["paged_fixed"] = false.into();
                        let mut other_flags = invalid_flags.clone();
                        other_flags["scope"]["drive_serial"] = "other-drive".into();
                        let mut unknown_profile = candidate.clone();
                        unknown_profile["scope"]["drive_serial"] = "other-drive".into();
                        unknown_profile["scope"]["profile"] = "unknown".into();
                        for invalid in stale_scopes.into_iter().chain([
                            unknown_profile.to_string(),
                            other_flags.to_string(),
                            invalid_flags.to_string(),
                            "{".to_owned(),
                        ]) {
                            write_qualification::TEST_VALIDATION_SCOPE
                                .replace(Some(invalid.into()));
                            assert_eq!(claim(&mut active).unwrap(), epoch);
                            assert!(active.paged_continuation_qualified);
                            assert!(!active.shared_records_qualified);
                            active.clear_write_qualification();
                        }
                        write_qualification::TEST_VALIDATION_SCOPE
                            .replace(Some(candidate.to_string().into()));
                        // A failed lookup cannot stand in for a clean,
                        // unqualified volume even with an exact lab scope.
                        let mut unknown = paged_only.clone();
                        unknown.scope.profile = "unrecognized".into();
                        let mut wrong_drive = paged_only.clone();
                        wrong_drive.scope.drive_serial = "other-drive".into();
                        let mut admitted = Vec::new();
                        for value in [
                            vec![0xff],
                            serde_json::to_vec(&unknown).unwrap(),
                            serde_json::to_vec(&wrong_drive).unwrap(),
                        ] {
                            runtime.block_on(
                                catalog.fixture_replace_qualification(&qualification.scope, &value),
                            );
                            assert_eq!(claim(&mut active).unwrap(), epoch);
                            admitted.push((
                                active.paged_continuation_qualified,
                                active.shared_records_qualified,
                            ));
                            active.clear_write_qualification();
                        }
                        assert_eq!(admitted, [(false, false); 3]);
                        record(&paged_only).unwrap();
                    }
                } else {
                    record(&qualification).unwrap();
                }
                // Preemption and an unconfirmed LOCATE both end the original
                // qualification observation before a later READ or PR query.
                use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                for (fault_device, (sense_key, asc, ascq)) in qualification_fault_devices
                    .into_iter()
                    .zip([(6, 0x2a, 0x03), (0, 0, 0), (3, 0x11, 0), (4, 0x44, 0)])
                {
                    fault_device.inject(Fault {
                        opcode: opcode::LOCATE_16,
                        action: FaultAction::CheckCondition {
                            sense_key,
                            asc,
                            ascq,
                        },
                        after: 0,
                        remaining: 1,
                    });
                    let fault_trace = fault_device.fixture_command_log_handle();
                    // Each injected operation exercises a separate simulated
                    // local dispatcher. Sharing its Permission would also
                    // revoke the successful fixture's guarded handle proof.
                    let fault_permit = Arc::new(Permission::default());
                    for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                        assert!(fault_permit.renew(worker_owner.claim.round, phase, deadline));
                    }
                    let fault_transport = GuardedTransport::new(
                        Box::new(fault_device),
                        fault_permit.clone(),
                        worker_owner.claim.round,
                    );
                    let mut fault_active =
                        Worker::fenced_drive(worker_owner.claim, None, fault_transport);
                    fault_active.owner = Some(worker_owner.clone());
                    fault_active.writer = Some(epoch);
                    let result = runtime.block_on(worker.claim_writer(
                        &mut fault_active,
                        &fault_permit,
                        worker_owner.claim.round,
                        worker_owner.volume,
                    ));
                    assert!(
                        matches!(result, Err(ReadError::Lost(_))),
                        "sense={sense_key}/{asc}/{ascq} {result:?}"
                    );
                    assert_eq!(fault_trace.lock().unwrap().last(), Some(&opcode::LOCATE_16));
                    assert!(
                        !fault_active.paged_continuation_qualified
                            && !fault_active.shared_records_qualified
                    );
                }
                // The injected responses did not change simulated PR or media;
                // the ordinary successful fixture uses its separate handle.
                assert_eq!(claim(&mut active).unwrap(), epoch);
                assert!(active.paged_continuation_qualified && active.shared_records_qualified);
            } else {
                // Historical isolated terminal-shared protocol exercises.
                // Production qualification requires continuous paged capability.
                active.shared_records_qualified = true;
            }
            drop(runtime);
            worker.run(open, requests, ready, Some((permit, active)));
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
        let outcome = if hetero {
            tokio::task::spawn_blocking(move || reply.recv_timeout(Duration::from_secs(120)))
                .await
                .unwrap()
                .unwrap()
        } else {
            reply.recv_timeout(Duration::from_secs(120)).unwrap()
        };
        if hetero && ordinal == 0 {
            assert!(outcome.is_ok(), "{outcome:?}");
            if shared_first {
                let policy = catalog
                    .active_pool_for_route(&serial, route, pool)
                    .await
                    .unwrap()
                    .unwrap();
                let selected = catalog
                    .loaded_write_candidate(&serial, route, &owner.drive, &policy)
                    .await
                    .unwrap()
                    .expect("shared first current exact route");
                assert_eq!(selected.paged_continuation, Some(true));
            }
            for mut message in next_arrivals.drain(..) {
                if let ExecRequest::WriteLoadedDrive { queue, .. } = &mut message {
                    queue.at = Instant::now();
                }
                send.send(message).unwrap();
            }
        }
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
    for producer in producers {
        producer.await.unwrap().unwrap();
    }
    #[cfg(feature = "hardware-fault-tests")]
    {
        let mut counts = crate::daemon::write_perf_fixture::finish();
        counts["shared_slice_identity"] = crate::shared_copy_audit::finish();
        println!("SHARED_COPY_AUDIT {counts}");
        {
            assert_eq!(counts["receive_overflow_copy"]["bytes"], 0);
            let shared_bytes = shared.iter().map(Vec::len).sum::<usize>();
            let identity = &counts["shared_slice_identity"];
            assert_eq!(identity["reader_bytes"], shared_bytes);
            assert_eq!(identity["member_digest_bytes"], shared_bytes);
            assert_eq!(identity["ltfs_digest_bytes"], shared_bytes);
            assert_eq!(identity["submitted_bytes"], shared_bytes);
            assert_eq!(identity["commands"], 2);
            if hetero { /* ordinary payloads may use fixed direct windows */
            } else if mixed {
                let copied = counts["direct_reader_copy"]["bytes"].as_u64().unwrap() as usize;
                assert!((shared_bytes..=shared_bytes + ordinary.len()).contains(&copied));
            } else {
                assert_eq!(counts["direct_reader_copy"]["bytes"], shared_bytes);
                assert_eq!(counts["prefetch_swap"]["bytes"], 0);
            }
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
            if hetero {
                4 * (if initial_short { 1 } else { offset + 1 })
                    + 2
                    + usize::from(shared_first)
                    + usize::from(initial_short)
            } else {
                2 + offset
            }
        );
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                .count(),
            if shared_first {
                3 + usize::from(initial_short)
            } else if hetero {
                3
            } else {
                1 + offset
            }
        );
        assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
        let first_write = commands
            .iter()
            .position(|&op| op == opcode::WRITE_6)
            .unwrap();
        let last_write = commands
            .iter()
            .rposition(|&op| op == opcode::WRITE_6)
            .unwrap();
        assert!(!commands[first_write..=last_write].contains(&opcode::INQUIRY));
        if (mixed || hetero) && !shared_first {
            let first_barrier = commands
                .iter()
                .position(|&op| op == opcode::WRITE_FILEMARKS_6)
                .unwrap();
            let shared_write = commands
                .iter()
                .enumerate()
                .filter(|(_, op)| **op == opcode::WRITE_6)
                .nth(if hetero { 4 * offset } else { offset })
                .unwrap()
                .0;
            assert!(first_barrier < shared_write);
            assert!(!commands[first_barrier + 1..shared_write].contains(&opcode::READ_6));
            assert!(!commands[first_barrier + 1..shared_write].contains(&opcode::LOCATE_16));
        }
    }
    let cartridge = observed_library.cartridge(barcode).unwrap();
    let actual = &cartridge.partitions[1].objects[before_body..];
    {
        let shared_start = if initial_short {
            1
        } else if hetero {
            16 * offset
        } else {
            offset
        };
        assert_eq!(
            actual.len(),
            shared_start + 2 + if hetero { 16 } else { 0 } + usize::from(shared_first)
        );
        if initial_short {
            assert_eq!(actual[0], LogicalObject::Record(initial_record.clone()));
        } else {
            for record in &actual[..shared_start] {
                assert_eq!(*record, LogicalObject::Record(vec![0x55; 512 << 10]));
            }
        }
        if hetero {
            for record in &actual[shared_start + 2..shared_start + 18] {
                assert_eq!(*record, LogicalObject::Record(vec![0x44; 512 << 10]));
            }
        }
        if shared_first {
            assert_eq!(
                actual.last().unwrap(),
                &LogicalObject::Record(short.clone())
            );
        }
        let LogicalObject::Record(first) = &actual[shared_start] else {
            panic!("first shared record")
        };
        let LogicalObject::Record(second) = &actual[shared_start + 1] else {
            panic!("second shared record")
        };
        assert_eq!(first.len(), 512 << 10);
        assert_eq!(&first[..412 << 10], shared[0]);
        assert_eq!(&first[412 << 10..], &shared[1][..100 << 10]);
        assert_eq!(&second[..50 << 10], &shared[1][100 << 10..]);
        assert_eq!(&second[50 << 10..], shared[2]);
    }
    if hetero {
        catalog
            .fixture_paged_shared_body_leaf_mismatch(&originals[offset], owner.volume)
            .await;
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
        if retain_metadata && ordinal == offset + 1 {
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
                .uri(format!("/{bucket}/shared-packed-{}", offset + 1))
                .header("range", "bytes=102399-102400")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 2).await.unwrap(),
        &shared[1][102399..102401]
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
    if hetero {
        catalog
            .fixture_paged_shared_body_leaf_mismatch(&originals[offset], owner.volume)
            .await;
    }
    if retain_metadata {
        let response = s3
            .call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/{bucket}/shared-packed-{}", offset + 1))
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
                    .uri(format!("/{bucket}/shared-packed-{}", offset + 1))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["x-amz-meta-format"], "shared-original");
        assert_eq!(
            axum::body::to_bytes(response.into_body(), shared[1].len())
                .await
                .unwrap(),
            shared[1]
        );
    }
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    worker.join().unwrap();
    if hetero {
        assert_eq!(
            catalog
                .drive_write_qualification(&serial, &owner.drive, owner.volume)
                .await
                .unwrap(),
            Some(expected_approval)
        );
    }
    if mixed || hetero {
        let permit = Arc::new(Permission::default());
        let deadline = Instant::now() + Duration::from_secs(120);
        for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
            assert!(permit.renew(owner.claim.round, phase, deadline));
        }
        let device = GuardedTransport::new(
            Box::new(observed_library.drive_as(0, u32::from(owner.claim.node))),
            permit,
            owner.claim.round,
        );
        let key = owner.claim.reservation();
        let checked =
            crate::daemon::executor::operation_guard::Guard::new_bracketed_read(&device, || {
                futures_executor::block_on(catalog.require_volume_writer(
                    &serial,
                    route,
                    epoch,
                    owner.volume,
                ))
                .map_err(super::catalog)?;
                reservation::verify_holder_without_ua_retry(&device, key)
            });
        let settled_ip = catalog
            .checkpoint_deferred_ip_maintenance(&serial, route, epoch, owner.volume, key, &checked)
            .await
            .unwrap();
        assert_eq!(settled_ip, Some(settled));
        let mounted = LtfsVolume::mount(&device).unwrap();
        for (ordinal, payload) in inputs.iter().enumerate() {
            let mut actual = Vec::new();
            mounted
                .read_file_to_writer(&format!("/shared-packed-{ordinal}"), &mut actual)
                .unwrap();
            assert_eq!(&actual, *payload);
            assert_eq!(
                catalog
                    .active_upload_result(&originals[ordinal], route)
                    .await
                    .unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
        }
    }
}
