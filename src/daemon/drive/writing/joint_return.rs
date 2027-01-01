//! Test-only successor on the original simulated drive and FDB return task.
use super::*;
use crate::ltfs::index::Extent;
use crate::ltfs::volume::DeferredCheckpointDescription;
use crate::scsi::onboarding_test_fixture::{
    FaultAction, SimCartridge, SimCommandTiming, SimLibrary, SimTimingHandle, SimTransport,
};

pub(super) struct JointReadFault {
    pub(super) action: FaultAction,
    pub(super) unknown: bool,
    blocked: Option<CatalogError>,
}

impl HomeReturnCase {
    pub(super) fn joint_read_fault(self) -> Option<JointReadFault> {
        match self {
            Self::SgJointReadFault => Some(JointReadFault {
                action: FaultAction::HostError(3),
                unknown: true,
                blocked: Some(CatalogError::OwnerFenced),
            }),
            Self::SgJointMediumError => Some(JointReadFault {
                action: FaultAction::CheckCondition {
                    sense_key: 3,
                    asc: 0x11,
                    ascq: 0,
                },
                unknown: false,
                blocked: Some(CatalogError::MediaUnavailable),
            }),
            Self::SgJointRefused => Some(JointReadFault {
                action: FaultAction::CheckCondition {
                    sense_key: 5,
                    asc: 0x24,
                    ascq: 0,
                },
                unknown: false,
                blocked: None,
            }),
            _ => None,
        }
    }
}

fn require_original_joint_reads(
    commands: &[SimCommandTiming],
    positions: &[(u8, usize)],
    cartridge: &SimCartridge,
    plan: &DeferredCheckpointDescription,
) {
    use crate::ltfs::mam::{ATTR_VCI, ATTR_VCR};
    use crate::scsi::cdb::opcode;
    use crate::scsi::onboarding_test_fixture::LogicalObject;
    use sha2::{Digest, Sha256};

    let unload = commands
        .iter()
        .position(|c| c.cdb[0] == opcode::LOAD_UNLOAD)
        .unwrap();
    let before = &commands[..unload];
    let reads = before.iter().filter(|c| c.cdb[0] == opcode::READ_6);
    assert_eq!(reads.clone().count(), positions.len());
    let attribute = |id: u16, partition: u8| {
        before.iter().any(|c| {
            c.cdb[0] == opcode::READ_ATTRIBUTE
                && c.cdb[7] == partition
                && c.cdb[8..10] == id.to_be_bytes()
                && c.status == Some(0)
                && c.transferred_bytes.is_some_and(|n| n > 4)
        })
    };
    assert!(attribute(ATTR_VCR, 0), "missing VCR");
    for (part, block, digest) in [
        (
            0,
            crate::ltfs::volume::FIRST_INDEX_BLOCK as usize,
            plan.ip_sha256,
        ),
        (1, plan.dp.location.start_block as usize, plan.dp.sha256),
    ] {
        let partition = &cartridge.partitions[part as usize];
        assert!(partition.flushed > block);
        let LogicalObject::Record(xml) = &partition.objects[block] else {
            panic!("expected a sealed index at {part}/{block}")
        };
        assert_eq!(<[u8; 32]>::from(Sha256::digest(xml)), digest);
        assert!(
            reads
                .clone()
                .zip(positions)
                .any(|(cmd, &position)| position == (part, block)
                    && cmd.transferred_bytes == Some(xml.len())),
            "missing index read at {part}/{block}, saw {positions:?}"
        );
        assert!(attribute(ATTR_VCI, part), "missing VCI on partition {part}");
    }
}

pub(super) async fn takeover(
    worker: &Worker,
    library: &SimLibrary,
    owner: &DriveReadOwner,
    fault: Option<JointReadFault>,
    plan: &DeferredCheckpointDescription,
) -> Option<ActiveDrive> {
    use crate::managed_catalog::WriteRestrictionScope;
    use crate::scsi::cdb::opcode;

    let unknown = fault.as_ref().is_some_and(|f| f.unknown);
    let blocked = fault.and_then(|f| f.blocked);
    let catalog = &worker.control.catalog;
    let volume = WriteRestrictionScope::Volume(owner.volume);
    let drive = WriteRestrictionScope::Drive(owner.drive.clone());
    let original_volume = catalog.active_write_restriction(&volume).await.unwrap();
    let original_drive = catalog.active_write_restriction(&drive).await.unwrap();
    assert_eq!(original_volume.is_some(), blocked.is_some());
    assert_eq!(original_drive.is_some(), unknown);

    let Successor {
        worker: successor,
        mut active,
        next,
        timing,
        positions,
    } = fence_successor(worker, library, owner).await;
    let round = active.claim.round;
    let deadline = Instant::now() + Duration::from_secs(300);
    let recovery = Box::pin(successor.recover(&mut active, &next)).await;
    if let Some(expected) = blocked {
        let error = recovery.err().expect("isolation survives the new PR");
        assert!(
            matches!(&error, TapeError::Catalog(reason) if reason == &expected.to_string()),
            "{error:?}"
        );
        assert_eq!(
            catalog.active_write_restriction(&volume).await.unwrap(),
            original_volume
        );
        assert_eq!(
            catalog.active_write_restriction(&drive).await.unwrap(),
            original_drive
        );
        let timing = timing.lock().unwrap();
        let commands = &timing.as_ref().unwrap().1;
        assert!(!commands.iter().any(|c| matches!(
            c.cdb[0],
            opcode::WRITE_6
                | opcode::WRITE_FILEMARKS_6
                | opcode::WRITE_ATTRIBUTE
                | opcode::LOAD_UNLOAD
        )));
        return None;
    }
    active.owner = recovery.unwrap().serving().0;
    assert_eq!(active.owner.as_ref().unwrap().volume, owner.volume);
    assert!(next.renew(round, Phase::Serving, deadline));
    Box::pin(successor.recall(&mut active, &next))
        .await
        .unwrap();
    let timing = timing.lock().unwrap();
    let commands = &timing.as_ref().unwrap().1;
    let cartridge = library
        .cartridge(&library.loaded_barcode(0).unwrap())
        .unwrap();
    require_original_joint_reads(commands, &positions.lock().unwrap(), &cartridge, plan);
    require_no_rewrites(commands);
    assert_eq!(
        commands
            .iter()
            .filter(|c| c.cdb[0] == opcode::LOAD_UNLOAD)
            .count(),
        1
    );
    Some(active)
}

fn require_no_rewrites(commands: &[SimCommandTiming]) {
    use crate::scsi::cdb::opcode;
    for command in commands {
        match command.cdb[0] {
            opcode::WRITE_6 | opcode::WRITE_ATTRIBUTE => {
                panic!("recovery rewrote a sealed index or MAM")
            }
            opcode::WRITE_FILEMARKS_6 => {
                assert_eq!(command.cdb[2..5], [0; 3], "only a barrier is allowed")
            }
            _ => {}
        }
    }
}

struct Successor {
    worker: Worker,
    active: ActiveDrive,
    next: Arc<Permission>,
    timing: SimTimingHandle,
    positions: ReadPositions,
}

type ReadPositions = Arc<std::sync::Mutex<Vec<(u8, usize)>>>;

fn observe_reads(raw: &mut SimTransport, library: &SimLibrary) -> ReadPositions {
    use crate::scsi::cdb::opcode;
    let positions = ReadPositions::default();
    let observed = positions.clone();
    let observer = library.clone();
    raw.before_command = Some(Box::new(move |cdb| {
        if cdb[0] == opcode::READ_6 {
            observed
                .lock()
                .unwrap()
                .push(observer.fixture_read_position(0));
        }
    }));
    positions
}

async fn fence_successor(
    worker: &Worker,
    library: &SimLibrary,
    owner: &DriveReadOwner,
) -> Successor {
    let round = owner.claim.round + 1;
    let next = Arc::new(Permission::default());
    let deadline = Instant::now() + Duration::from_secs(300);
    assert!(next.renew(round, Phase::Fencing, deadline));
    let successor = Worker {
        control: worker.control.clone(),
        drive: owner.drive.clone(),
        node: if owner.claim.node == 1 { 2 } else { 1 },
        files: worker.files.clone(),
        events: worker.events.clone(),
        writable: true,
        shared_ie: None,
    };
    let mut raw = library
        .drive_as(0, u32::from(successor.node))
        .fixture_sg_epoch();
    let positions = observe_reads(&mut raw, library);
    raw.start_timing(Instant::now());
    let timing = raw.fixture_timing_handle();
    let slot = std::sync::Mutex::new(Some(raw));
    let open = move || -> Result<Box<dyn ScsiTransport + Send>> {
        Ok(Box::new(slot.lock().unwrap().take().unwrap()))
    };
    let active = Box::pin(successor.fence(round, &next, &open))
        .await
        .unwrap();
    assert!(next.renew(round, Phase::Execution, deadline));

    Successor {
        worker: successor,
        active,
        next,
        timing,
        positions,
    }
}

pub(super) async fn recover_unload(
    worker: &Worker,
    library: &SimLibrary,
    owner: &DriveReadOwner,
) -> ActiveDrive {
    use crate::scsi::cdb::opcode;
    let Successor {
        worker,
        mut active,
        next,
        timing,
        ..
    } = fence_successor(worker, library, owner).await;
    let recovery = Box::pin(worker.recover(&mut active, &next)).await.unwrap();
    assert!(matches!(recovery, DriveRecovery::Pending));
    assert!(next.renew(
        active.claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(300)
    ));
    assert!(worker.unload_for_move(&mut active, &next).await.unwrap());
    let log = timing.lock().unwrap();
    let commands = &log.as_ref().unwrap().1;
    assert!(commands.iter().any(|c| c.cdb[0] == opcode::TEST_UNIT_READY));
    assert!(!commands.iter().any(|c| matches!(
        c.cdb[0],
        opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE | opcode::LOAD_UNLOAD
    )));
    active
}

pub(super) async fn home_plan(
    worker: &Worker,
    owner: &DriveReadOwner,
    library: &SimLibrary,
    pool: uuid::Uuid,
    barcode: &str,
) -> (
    DeviceClaim,
    crate::managed_catalog::ManagementRequest,
    crate::managed_catalog::MovePlan,
) {
    let catalog = &worker.control.catalog;
    let serial = worker.control.serial.clone();
    let route = worker.control.route;
    use crate::managed_catalog::{ManagementRequest, MoveLocation, MoveLocationKind, MovePlan};
    use serde_json::json;
    let changer = DeviceClaim {
        node: 2,
        round: 103,
    };
    catalog
        .fence_test_changer(&serial, route, changer)
        .await
        .unwrap();
    let assignment = catalog
        .tape_assignment(&serial, barcode)
        .await
        .unwrap()
        .unwrap();
    let request = ManagementRequest::parse(json!({
            "version":1,"library":serial,"namespace":route.route.namespace,"epoch":1,
            "operation":uuid::Uuid::new_v4(),"change":{"kind":"media-move","pool": pool,
            "volume":owner.volume,"revision":assignment.revision,"barcode":barcode,"destination":"homeslot"}
        })).unwrap();
    let robot = library.changer();
    let map = crate::changer::commands::MediumChanger::new(&robot)
        .load_address_map()
        .unwrap()
        .clone();
    let plan = MovePlan {
        version: 1,
        barcode: barcode.into(),
        captured_at: crate::ltfs::label::ltfs_time_now(),
        source: MoveLocation {
            address: map.dt_start,
            kind: MoveLocationKind::Drive,
            drive_serial: Some(owner.drive.clone()),
        },
        destination: MoveLocation {
            address: map.storage_start,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        home_address: Some(map.storage_start),
        map,
    };

    (changer, request, plan)
}

pub(super) async fn retry_busy_ip(
    worker: &Worker,
    active: &mut ActiveDrive,
    permit: &Permission,
    owner: &DriveReadOwner,
    library: &SimLibrary,
    pool: uuid::Uuid,
    barcode: &str,
    trace: &std::sync::Mutex<Vec<u8>>,
) {
    use crate::scsi::cdb::opcode;
    let control = &worker.control;
    let catalog = &control.catalog;
    let serial = &control.serial;
    let route = control.route;
    let (changer, request, plan) = home_plan(worker, owner, library, pool, barcode).await;
    catalog
        .admit_changer_move(serial, route, &request)
        .await
        .unwrap();
    catalog
        .prepare_changer_move(serial, route, changer, &request, &plan)
        .await
        .unwrap();
    // Resume the exact DP after its VCI interruption, then lose the
    // transaction race before the first IP write.
    catalog.fixture_conflict_ip_seal(owner.volume);
    trace.lock().unwrap().clear();
    let busy = worker.unload_for_move(active, permit).await.unwrap_err();
    assert!(
        matches!(&busy, TapeError::MaintenanceBusy { library } if library == serial),
        "{busy:?}"
    );
    assert!(!reservation::ownership_lost(&busy));
    assert!(
        !trace
            .lock()
            .unwrap()
            .iter()
            .any(|op| matches!(*op, opcode::WRITE_6 | opcode::LOAD_UNLOAD))
    );
    let pending = catalog
        .pending_drive_unload(serial, route, &owner.drive, owner.claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.request.operation(), request.operation());
    assert!(pending.ordinary_managed_home());
    assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);

    // Wait out the normal initial identity recheck delay and jitter.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    worker.resume_mount(active, permit).await.unwrap();
    assert!(worker.unload_for_move(active, permit).await.unwrap());
    assert_eq!(
        catalog.fixture_confirmed_unload(owner.volume).await,
        Some(request.operation())
    );
    let commands = trace.lock().unwrap();
    for opcode in [opcode::WRITE_6, opcode::LOAD_UNLOAD] {
        assert_eq!(commands.iter().filter(|&&op| op == opcode).count(), 1);
    }
}

pub(super) async fn require_home_arrival(
    worker: &Worker,
    library: &SimLibrary,
    changer: DeviceClaim,
    barcode: &str,
    request: &crate::managed_catalog::ManagementRequest,
    plan: &crate::managed_catalog::MovePlan,
    commands: &[u8],
) {
    use crate::scsi::cdb::opcode;
    let catalog = &worker.control.catalog;
    let serial = &worker.control.serial;
    let route = worker.control.route;
    assert_eq!(
        commands
            .iter()
            .filter(|&&op| op == opcode::MOVE_MEDIUM)
            .count(),
        1
    );
    let movement = commands
        .iter()
        .position(|&op| op == opcode::MOVE_MEDIUM)
        .unwrap();
    assert!(commands[..movement].contains(&opcode::READ_ELEMENT_STATUS));
    assert!(commands[movement + 1..].contains(&opcode::READ_ELEMENT_STATUS));
    let task = catalog
        .management_task(serial, route, request.epoch(), request.operation())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(task["status"], "succeeded");
    let result = &task["result"];
    assert_eq!(result["barcode"], barcode);
    assert_eq!(result["from"], plan.source.address);
    assert_eq!(result["to"], plan.destination.address);
    assert_eq!(result["home_address"], plan.destination.address);
    assert!(library.loaded_barcode(0).is_none());
    let raw = library.changer_as(u32::from(changer.node));
    let mut inventory = crate::changer::commands::MediumChanger::new(&raw);
    inventory.load_address_map().unwrap();
    let elements = inventory.read_all_status().unwrap();
    assert!(
        elements
            .iter()
            .any(|e| e.address == plan.source.address && !e.full)
    );
    assert!(
        elements
            .iter()
            .any(|e| e.address == plan.destination.address
                && e.full
                && e.volume_tag.as_deref() == Some(barcode))
    );
    assert!(
        catalog
            .next_changer_move(serial, route, changer)
            .await
            .unwrap()
            .is_none()
    );
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum IncrementalHome {
    Return,
    HiddenTail,
    RecoveredWriter,
    AfterV7,
    InterruptedV7,
}

fn incremental_drive(
    owner: &DriveReadOwner,
    epoch: u64,
    library: &SimLibrary,
    barcode: &str,
    hidden_tail: bool,
    seen: Arc<std::sync::atomic::AtomicUsize>,
) -> (ActiveDrive, Arc<Permission>, SimTimingHandle) {
    use crate::scsi::cdb::{locate_eod_16, opcode};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut raw = library.drive(0).fixture_sg_epoch();
    let attributes = AtomicUsize::new(0);
    let other = library.drive(0);
    let media = library.clone();
    let id = barcode.to_owned();
    library.set_quirks(crate::scsi::onboarding_test_fixture::SimQuirks {
        vcr_never_changes: true,
        ..Default::default()
    });
    raw.before_command = Some(Box::new(move |cmd| {
        if cmd[0] == opcode::WRITE_ATTRIBUTE {
            attributes.fetch_add(1, Ordering::SeqCst);
        }
        // The first DP EOD follows the actual new DP closing mark. Interfere
        // only at the worker's final physical check after FDB settlement.
        if attributes.load(Ordering::SeqCst) == 2
            && (cmd == locate_eod_16(1) || cmd == crate::scsi::cdb::space(3, 0))
            && seen.fetch_add(1, Ordering::SeqCst) == 1
        {
            assert_eq!(cmd, crate::scsi::cdb::space(3, 0));
            if !hidden_tail {
                return;
            }
            let before = media.cartridge(&id).unwrap();
            let eod = before.partitions[1].objects.len() as u64;
            let tape = TapeDrive::new(&other);
            tape.deferred_position(1, eod).unwrap();
            tape.deferred_write_record(b"new tail").unwrap();
            tape.deferred_body_barrier().unwrap();
            tape.deferred_locate(1, Some(eod)).unwrap();
            tape.deferred_position(1, eod).unwrap();
            assert_eq!(media.cartridge(&id).unwrap().vcr, before.vcr);
        }
    }));
    serving_writer(raw, owner, epoch)
}

fn serving_writer(
    raw: SimTransport,
    owner: &DriveReadOwner,
    epoch: u64,
) -> (ActiveDrive, Arc<Permission>, SimTimingHandle) {
    raw.start_timing(Instant::now());
    let timing = raw.fixture_timing_handle();
    let permit = Arc::new(Permission::default());
    let deadline = Instant::now() + Duration::from_secs(120);
    for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
        assert!(permit.renew(owner.claim.round, phase, deadline));
    }
    let device = GuardedTransport::new(Box::new(raw), permit.clone(), owner.claim.round);
    let mut active = Worker::fenced_drive(owner.claim, None, device);
    active.writer = Some(epoch);
    active.owner = Some(owner.clone());
    active.onboarding_confirmed = true;
    (active, permit, timing)
}

fn require_clean_writer_home(commands: &[SimCommandTiming], partition: u8) {
    use crate::scsi::cdb::opcode;
    let mut path = vec![partition];
    let mut reads = [false; 2];
    for command in commands {
        match command.cdb[0] {
            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE => {
                panic!("settled writer issued a write during home: {command:?}")
            }
            opcode::LOCATE_16 if command.cdb[1] & 2 != 0 => {
                assert_eq!(command.status, Some(0));
                path.push(command.cdb[3]);
            }
            opcode::READ_6 if command.transferred_bytes.is_some_and(|n| n > 0) => {
                reads[*path.last().unwrap() as usize] = true;
            }
            _ => {}
        }
    }
    path.dedup();
    assert_eq!(reads, [true; 2], "SG writer must verify both partitions");
    assert!(
        path.len() <= 3,
        "more than two crossings during home: {path:?}"
    );
    log::info!(
        "settled writer home: partitions={path:?}, commands={}",
        commands.len()
    );
}

async fn append_and_read(
    worker: &Worker,
    active: &mut ActiveDrive,
    permit: &Permission,
    pool: uuid::Uuid,
    barcode: &str,
    (timing, positions): (&SimTimingHandle, &ReadPositions),
) -> (ActiveIndexIdentity, ActiveFileRequest, Extent) {
    use crate::daemon::executor::write_queue::WriteArrival;
    use crate::managed_catalog::{ContentDigest, UploadReceiptOutcome};
    use crate::scsi::cdb::opcode;
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let owner = active.owner.clone().unwrap();
    let control = &worker.control;
    let catalog = &control.catalog;
    let route = control.route;
    let data = vec![0x57; 512 << 10];
    let digest = Sha256::digest(&data).into();
    let spec = ActiveUploadSpec {
        pool_id: pool,
        path: b"/after-v7".to_vec(),
        operation_id: uuid::Uuid::new_v4(),
        expected_version: None,
        size: data.len() as u64,
        digest: ContentDigest::Sha256(digest),
    };
    let request = catalog
        .prepare_active_upload(
            &control.serial,
            route,
            active.writer.unwrap(),
            barcode,
            &spec,
        )
        .await
        .unwrap()
        .request();
    let (body, sender) = WriteBody::try_stream().unwrap();
    crate::daemon::http::receive_stream(
        axum::body::Body::from(data.clone()),
        sender,
        spec.size,
        digest,
        Duration::from_secs(30),
    )
    .await
    .unwrap();
    let (reply, received) = mpsc::channel();
    let write = QueuedWrite {
        request: request.clone(),
        queue: WriteArrival {
            independent: true,
            parent_plan_free: true,
            at: Instant::now(),
        },
        body,
        reply,
    };
    let lost = Box::pin(worker.write_loaded(active, permit, vec![write], None)).await;
    assert_eq!(lost, None);
    let version = received.try_recv().unwrap().unwrap();
    assert_eq!(version, 1);
    let UploadReceiptOutcome::Committed(original) = catalog
        .active_upload_receipt(&request, route, 1 << 20)
        .await
        .unwrap()
    else {
        panic!("追加缺少原发布回执")
    };
    assert_eq!(
        (original.receipt.file_id, original.version),
        (request.file_id, version)
    );
    assert_eq!(original.receipt.volume_id, owner.volume);
    assert_eq!(original.receipt.operation_id, spec.operation_id);
    assert_eq!(original.receipt.content_digest, spec.digest);
    assert_eq!(original.receipt.size, spec.size);
    assert!(
        Box::pin(worker.checkpoint_pending_deferred_body(active, permit, || true))
            .await
            .unwrap()
    );
    let full = catalog
        .observed_active_volume_index(&control.serial, owner.volume)
        .await
        .unwrap();
    assert!(!full.incremental, "周期维护须生成新的 DP Full");
    assert_eq!(full.generation, original.receipt.volume_generation);

    let path = crate::managed_catalog::pool_catalog_path(pool, &spec.path).unwrap();
    let source = catalog
        .resolve_active_read_source_for_drive(&control.serial, &path, route, &owner)
        .await
        .unwrap()
        .unwrap();
    let meta = source.metadata();
    assert_eq!((meta.id, meta.head.version), (request.file_id, version));
    let layout = source.body_layout(catalog, 1 << 20).await.unwrap().unwrap();
    let [extent] = layout.extents() else {
        panic!("追加正文应在单一 extent 内")
    };
    assert_eq!(extent.partition, full.location.partition);
    assert_eq!(extent.byte_count, spec.size);

    let get_start = timing.lock().unwrap().as_ref().unwrap().1.len();
    let read_start = positions.lock().unwrap().len();
    worker
        .read_drive(Some(active), owner.claim.round, owner.volume, None)
        .await
        .unwrap();
    let _activity = permit.begin_device_activity(active.claim.round).unwrap();
    let start = active.device.session_epoch();
    let tracked = crate::daemon::executor::monitor::Tracked::new(&active.device, "read");
    let mut saved = active.read_session.take();
    let mut file = worker
        .reader_on(&tracked, active.claim, permit)
        .read_loaded_with_session(
            &owner,
            &path,
            pool,
            worker.files.spool_dir(),
            (&mut saved, active.recalled_label.take()),
            Some((request.file_id, version)),
        )
        .await
        .unwrap()
        .unwrap();
    worker
        .note_catalog_read(&owner, permit, &active.device, &tracked, true)
        .await;
    active.finish_catalog_read(saved, start, route, true);
    active.finish_checkpoint_read(route, None, true);
    let mut actual = Vec::new();
    file.read_to_end(&mut actual).unwrap();
    assert_eq!(actual.as_slice(), data.as_slice());
    // Pair each READ with the simulator's actual position, including cold label reads.
    let log = timing.lock().unwrap();
    let get = &log.as_ref().unwrap().1[get_start..];
    let reads = get.iter().filter(|cmd| cmd.cdb[0] == opcode::READ_6);
    let positions = &positions.lock().unwrap()[read_start..];
    assert_eq!(reads.clone().count(), positions.len());
    let mut labels = std::collections::BTreeSet::new();
    let mut body = Vec::new();
    for (cmd, &(partition, block)) in reads.zip(positions) {
        let bytes = cmd.transferred_bytes.unwrap();
        if block as u64 == crate::ltfs::volume::LABEL_BLOCK {
            assert!(bytes > 0 && labels.insert(partition));
        } else {
            assert_eq!(cmd.status, Some(0));
            body.push((partition, block as u64, bytes as u64));
        }
    }
    assert_eq!(
        body,
        [(1, extent.start_block, extent.byte_count)],
        "GET 只能按 FDB 布局读取正文与必要卷标"
    );
    (full, request, extent.clone())
}

async fn resume_v7(
    worker: &Worker,
    mut active: ActiveDrive,
    permit: &Permission,
    timing: &SimTimingHandle,
    library: &SimLibrary,
    operation: uuid::Uuid,
    original: &ActiveFileIntent,
) -> Successor {
    use crate::scsi::cdb::opcode;
    let owner = active.owner.clone().unwrap();
    let epoch = active.writer.unwrap();
    let catalog = &worker.control.catalog;
    let serial = &worker.control.serial;
    let route = worker.control.route;
    let barcode = &library.loaded_barcode(0).unwrap();
    let moves = library.move_commands();
    let full = catalog
        .observed_active_volume_index(serial, owner.volume)
        .await
        .unwrap();
    let before = library.cartridge(barcode).unwrap();
    let eod = before.partitions[1].objects.len() as u64;
    catalog
        .verify_append_tail(serial, route, epoch, full, eod)
        .await
        .unwrap();
    assert_eq!(original.owner_epoch, epoch);
    assert_eq!(original.volume_id, owner.volume);
    // Device I/O and both final readbacks run synchronously. Stop at
    // the first FDB yield after MAM, then verify the full trace below.
    use std::task::Poll;
    let mut unload = Box::pin(worker.unload_for_move(&mut active, permit));
    std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = unload.as_mut().poll(cx) {
            panic!("实读完成后未等到 FDB 结清停点 {result:?}");
        }
        let trace = timing.lock().unwrap();
        if trace
            .as_ref()
            .unwrap()
            .1
            .iter()
            .any(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
        {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    drop(unload);
    permit.close(owner.claim.round);
    drop(active);
    let mut log = timing.lock().unwrap().take().unwrap().1;
    log.retain(|cmd| cmd.cdb[0] != opcode::PERSISTENT_RESERVE_IN);
    let after = library.cartridge(barcode).unwrap();
    let sealed = catalog
        .fixture_interrupted_v7(full, original, &log, &before, &after)
        .await;
    let require_prepared = async |claim, writer| {
        let pending = catalog
            .pending_drive_unload(serial, route, &owner.drive, claim)
            .await
            .unwrap()
            .unwrap();
        assert!(pending.ordinary_managed_home());
        assert_eq!(pending.request.operation(), operation);
        assert_eq!(pending.volume, Some(owner.volume));
        assert_eq!(pending.writer_epoch, Some(writer));
        assert!(!pending.settled && pending.unload_command.is_none());
        assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
        assert_eq!(moves, library.move_commands());
    };
    require_prepared(owner.claim, epoch).await;
    assert!(
        catalog
            .verify_settled_writer_boundary(serial, route, epoch, full, eod)
            .await
            .is_err()
    );

    let mut successor = fence_successor(worker, library, &owner).await;
    let Successor {
        worker,
        active,
        next,
        timing,
        positions,
    } = &mut successor;
    let recovered = Box::pin(worker.recover(active, next)).await.unwrap();
    active.owner = recovered.serving().0;
    assert_eq!(active.owner.as_ref().unwrap().volume, owner.volume);
    let writer = active.writer.unwrap();
    assert!(writer > epoch);
    catalog
        .verify_settled_writer_boundary(serial, route, writer, full, eod)
        .await
        .unwrap();
    catalog.fixture_settled_v7(full, &sealed).await;
    require_prepared(active.claim, writer).await;
    let recovered = library.cartridge(barcode).unwrap();
    for part in [0, 1] {
        assert!(recovered.partitions[part].objects == after.partitions[part].objects);
    }
    assert_eq!(recovered.mam, after.mam);
    {
        let log = timing.lock().unwrap();
        let commands = &log.as_ref().unwrap().1;
        assert!(!commands.iter().any(|cmd| cmd.cdb[0] == opcode::LOAD_UNLOAD));
        let positions = positions.lock().unwrap();
        for (part, block) in [
            (0, crate::ltfs::volume::P0_INDEX_BLOCK),
            (1, full.location.start_block),
        ] {
            for record in [crate::ltfs::volume::LABEL_BLOCK, block, block + 1] {
                assert!(
                    positions.contains(&(part, record as usize)),
                    "接管漏读分区 {part} 的第 {record} 块"
                );
            }
        }
    }
    assert!(next.renew(
        active.claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(120)
    ));
    successor
}

async fn read_after_home(
    successor: &mut Successor,
    library: &SimLibrary,
    changer: DeviceClaim,
    pool: uuid::Uuid,
    original: &ActiveFileIntent,
) {
    use crate::managed_catalog::{ContentDigest, RecallRequest};
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let Successor {
        worker,
        active,
        next,
        ..
    } = successor;
    let control = &worker.control;
    let catalog = &control.catalog;
    let volume = original.volume_id;
    let path =
        crate::managed_catalog::pool_catalog_path(pool, original.ltfs_path().unwrap().as_bytes())
            .unwrap();
    let stat = async || {
        let Some(crate::managed_catalog::ResolvedPath::File { id, head, copy, .. }) = catalog
            .resolve_active_metadata_for_route(&control.serial, &path, control.route)
            .await
            .unwrap()
        else {
            panic!("归槽后缺少原文件")
        };
        assert_eq!(
            (id, head.version, head.size),
            (original.file_id, 1, original.expected_size)
        );
        assert_eq!(copy.content_digest, original.expected_digest);
        (head, copy)
    };
    let published = stat().await;
    let request = RecallRequest {
        id: uuid::Uuid::new_v4(),
        volume,
        pool,
        timeout: Duration::from_secs(30),
        yield_after: None,
        write: None,
    };
    let moves = library.move_commands();
    let recall = catalog
        .request_drive_recall(&control.serial, control.route, &request, &[&worker.drive])
        .await
        .unwrap()
        .unwrap();
    let robot = crate::daemon::changer::fixture_cold_recall(
        control.clone(),
        worker.drive.clone(),
        changer,
        library.changer_as(u32::from(changer.node)),
    );
    let drive = async {
        while active.owner.is_none() {
            Box::pin(worker.recall(active, next)).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, TapeError>(())
    };
    tokio::time::timeout(request.timeout, async {
        tokio::try_join!(Box::pin(robot), Box::pin(drive))
    })
    .await
    .unwrap()
    .unwrap();
    catalog
        .release_read_recall_waiter(&control.serial, control.route, recall.id, request.id)
        .await
        .unwrap();
    assert_eq!(library.move_commands(), moves + 1);
    let round = active.claim.round;
    worker
        .read_drive(Some(active), round, volume, None)
        .await
        .unwrap();
    let owner = active.owner.clone().unwrap();
    let _activity = next.begin_device_activity(active.claim.round).unwrap();
    let label = active.recalled_label.take();
    let mut file = worker
        .reader(active, next)
        .read_loaded_with_session(
            &owner,
            &path,
            pool,
            worker.files.spool_dir(),
            (&mut None, label),
            Some((original.file_id, 1)),
        )
        .await
        .unwrap()
        .unwrap();
    let mut actual = Vec::new();
    file.read_to_end(&mut actual).unwrap();
    assert_eq!(actual.len() as u64, original.expected_size);
    assert_eq!(
        ContentDigest::Sha256(Sha256::digest(&actual).into()),
        original.expected_digest
    );
    assert_eq!(stat().await, published);
}

pub(crate) async fn fixture_incremental_gap(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    barcode: &str,
    files: Arc<FileService>,
    library: &SimLibrary,
    scenario: IncrementalHome,
    original: &ActiveFileIntent,
) {
    use crate::scsi::cdb::opcode;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (events, _received) = mpsc::channel();
    let worker = Worker {
        control,
        drive: owner.drive.clone(),
        node: owner.claim.node,
        files,
        events,
        writable: true,
        shared_ie: None,
    };
    let hidden_tail = scenario == IncrementalHome::HiddenTail;
    let moves = library.move_commands();
    let end_checks = Arc::new(AtomicUsize::new(0));
    let mut positions = None;
    let (worker, mut active, permit, timing) = if scenario == IncrementalHome::RecoveredWriter {
        // No home request yet. The next serving writer must settle the
        // incremental head during ordinary recovery of the loaded cartridge.
        let Successor {
            worker,
            mut active,
            next,
            timing,
            ..
        } = fence_successor(&worker, library, &owner).await;
        let recovery = Box::pin(worker.recover(&mut active, &next)).await.unwrap();
        active.owner = recovery.serving().0;
        assert_eq!(active.owner.as_ref().unwrap().volume, owner.volume);
        assert!(next.renew(
            active.claim.round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(120)
        ));
        let writer = active.writer.expect("loaded writer was not recovered");
        let control = &worker.control;
        assert!(
            matches!(
                control
                    .catalog
                    .writer_return_plan(
                        &control.serial,
                        control.route,
                        writer,
                        owner.volume,
                        active.claim.reservation()
                    )
                    .await
                    .unwrap(),
                crate::managed_catalog::WriterReturnPlan::Settled
            ),
            "writer still owes an index before home admission"
        );
        let recovered = timing.lock().unwrap();
        let commands = &recovered.as_ref().unwrap().1;
        log::info!(
            "writer recovered before home: commands={} writer={writer}",
            commands.len()
        );
        assert!(!commands.iter().any(|c| c.cdb[0] == opcode::LOAD_UNLOAD));
        assert_eq!(
            commands
                .iter()
                .filter(|c| c.cdb[0] == opcode::WRITE_6)
                .count(),
            2
        );
        drop(recovered);
        (worker, active, next, timing)
    } else if scenario == IncrementalHome::InterruptedV7 {
        let raw = library
            .drive_as(0, u32::from(owner.claim.node))
            .fixture_sg_epoch();
        let (active, permit, timing) = serving_writer(raw, &owner, epoch);
        (worker, active, permit, timing)
    } else if scenario == IncrementalHome::AfterV7 {
        let mut raw = library.drive(0).fixture_sg_epoch();
        positions = Some(observe_reads(&mut raw, library));
        let (active, permit, timing) = serving_writer(raw, &owner, epoch);
        (worker, active, permit, timing)
    } else {
        let (active, permit, timing) = incremental_drive(
            &owner,
            epoch,
            library,
            barcode,
            hidden_tail,
            end_checks.clone(),
        );
        (worker, active, permit, timing)
    };
    let owner = active.owner.clone().unwrap();
    let catalog = &worker.control.catalog;
    let serial = &worker.control.serial;
    let route = worker.control.route;
    assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
    let follow = if let Some(positions) = positions {
        let (full, request, extent) = Box::pin(append_and_read(
            &worker,
            &mut active,
            &permit,
            pool,
            barcode,
            (&timing, &positions),
        ))
        .await;
        let before = library.cartridge(barcode).unwrap();
        let eod = before.partitions[1].objects.len() as u64;
        catalog
            .verify_append_tail(serial, route, epoch, full, eod)
            .await
            .unwrap();
        assert!(matches!(
            catalog
                .writer_return_plan(
                    serial,
                    route,
                    epoch,
                    owner.volume,
                    owner.claim.reservation()
                )
                .await
                .unwrap(),
            crate::managed_catalog::WriterReturnPlan::IpOnly
        ));
        Some((full, request, extent, before))
    } else {
        None
    };
    let home_start = timing.lock().unwrap().as_ref().unwrap().1.len();
    let partition = library.fixture_read_position(0).0;
    let (changer, request, plan) = home_plan(&worker, &owner, library, pool, barcode).await;
    catalog
        .admit_changer_move(serial, route, &request)
        .await
        .unwrap();
    catalog
        .prepare_changer_move(serial, route, changer, &request, &plan)
        .await
        .unwrap();
    let wake = if hidden_tail {
        None
    } else {
        library.enable_changer_pr();
        let robot = library.changer_as(u32::from(changer.node));
        crate::scsi::reservation::fence(&robot, changer.reservation()).unwrap();
        Some(
            crate::daemon::changer::FixtureHomeWait::begin(
                worker.control.clone(),
                owner.drive.clone(),
                changer,
                robot,
            )
            .await
            .unwrap(),
        )
    };
    let pending = catalog
        .pending_drive_unload(serial, route, &owner.drive, owner.claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.request.operation(), request.operation());
    assert!(pending.ordinary_managed_home());
    assert_eq!(pending.writer_epoch, active.writer);
    let mut successor = None;
    let (result, claim, mut log) = if scenario == IncrementalHome::InterruptedV7 {
        let mut recovered = Box::pin(resume_v7(
            &worker,
            active,
            &permit,
            &timing,
            library,
            request.operation(),
            original,
        ))
        .await;
        let result = Box::pin(
            recovered
                .worker
                .recall(&mut recovered.active, &recovered.next),
        )
        .await;
        let claim = recovered.active.claim;
        let log = recovered.timing.lock().unwrap().take().unwrap().1;
        successor = Some(recovered);
        (result, claim, log)
    } else {
        let result = Box::pin(worker.unload_for_move(&mut active, &permit)).await;
        let (_, log) = timing.lock().unwrap().take().unwrap();
        (result.map(|handled| assert!(handled)), owner.claim, log)
    };
    let mut home = if successor.is_some() {
        log
    } else {
        log.split_off(home_start)
    };
    if follow.is_some() {
        // SPACE and the last READ POSITION are bracketed by PR checks.
        // After VCR, keep its closing check, the writer boundary proof and
        // the independent pre-UNLOAD check. Earlier pairs cannot stand in.
        for (op, pairs) in [(opcode::READ_POSITION, 2), (opcode::LOAD_UNLOAD, 3)] {
            let at = home.iter().rposition(|cmd| cmd.cdb[0] == op).unwrap();
            let checks: Vec<_> = home[at - 2 * pairs..at]
                .iter()
                .map(|cmd| {
                    assert_eq!(cmd.cdb[0], opcode::PERSISTENT_RESERVE_IN);
                    assert_eq!(cmd.status, Some(0));
                    (cmd.cdb[1], cmd.transferred_bytes.unwrap())
                })
                .collect();
            // READ KEYS (one key) and READ RESERVATION (one holder).
            assert_eq!(checks, [(0, 16), (1, 24)].repeat(pairs));
        }
        home.retain(|cmd| {
            if cmd.cdb[0] != opcode::PERSISTENT_RESERVE_IN {
                return true;
            }
            assert_eq!(cmd.status, Some(0));
            false
        });
        // The worker also confirms the SG EOD and VCR after settlement.
        // Check that extra read at the unload boundary before comparing
        // the full remaining command stream to the bare A2 checkpoint.
        let last = home
            .iter()
            .rposition(|cmd| cmd.cdb[0] == opcode::READ_ATTRIBUTE)
            .unwrap();
        let vcr = home.remove(last);
        assert_eq!(vcr.status, Some(0));
        assert_eq!(vcr.cdb[7], 0);
        assert_eq!(vcr.cdb[8..10], crate::ltfs::mam::ATTR_VCR.to_be_bytes());
        assert_eq!(home[last - 2].cdb, crate::scsi::cdb::space(3, 0));
        assert_eq!(home[last - 1].cdb[0], opcode::READ_POSITION);
        assert!(
            home[last..]
                .iter()
                .any(|cmd| cmd.cdb[0] == opcode::LOAD_UNLOAD)
        );
    }
    let commands = home.as_slice();
    if successor.is_some() {
        assert!(result.is_ok(), "{result:?}");
        require_no_rewrites(commands);
    } else if scenario == IncrementalHome::RecoveredWriter {
        assert!(result.is_ok(), "{result:?}");
        require_clean_writer_home(commands, partition);
    } else if let Some((full, request, extent, before)) = follow {
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(partition, 1);
        crate::managed_catalog::ManagedCatalog::fixture_assert_ordinary_home(
            commands,
            full,
            &request,
            &extent,
            &before,
            &library.cartridge(barcode).unwrap(),
        );
        assert_eq!(
            catalog.active_upload_result(&request, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    } else {
        assert_eq!(end_checks.load(Ordering::SeqCst), 2, "{result:?}");
    }
    if let Some(wake) = wake {
        result.unwrap();
        if scenario == IncrementalHome::Return {
            assert_eq!(
                commands
                    .iter()
                    .filter(|c| c.cdb[0] == opcode::SPACE_6)
                    .count(),
                2
            );
        }
        let mut unload = commands.iter().filter(|c| c.cdb[0] == opcode::LOAD_UNLOAD);
        let command = unload.next().unwrap();
        assert_eq!(command.cdb, crate::scsi::cdb::load_unload(false));
        assert_eq!(command.status, Some(0));
        assert!(unload.next().is_none());
        let pending = catalog
            .pending_drive_unload(serial, route, &owner.drive, claim)
            .await
            .unwrap()
            .unwrap();
        assert!(pending.settled);
        assert_eq!(pending.request.operation(), request.operation());
        assert_eq!(
            catalog.fixture_confirmed_unload(owner.volume).await,
            Some(request.operation())
        );
        let issued = Box::pin(wake.confirm_arrival()).await.unwrap();
        Box::pin(require_home_arrival(
            &worker, library, changer, barcode, &request, &plan, &issued,
        ))
        .await;
        assert_eq!(library.move_commands(), moves + 1);
        assert_eq!(
            catalog.fixture_confirmed_unload(owner.volume).await,
            Some(request.operation())
        );
        assert!(
            catalog
                .pending_drive_unload(serial, route, &owner.drive, claim)
                .await
                .unwrap()
                .is_none()
        );
        if let Some(mut successor) = successor {
            Box::pin(read_after_home(
                &mut successor,
                library,
                changer,
                pool,
                original,
            ))
            .await;
        }
        return;
    }
    assert!(
        matches!(
            &result,
            Err(TapeError::ReadIntegrity("延迟正文恢复实际带位不同"))
        ),
        "{result:?}"
    );
    assert!(!commands.iter().any(|c| c.cdb[0] == opcode::LOAD_UNLOAD));
    assert_eq!(moves, library.move_commands());
    let pending = catalog
        .pending_drive_unload(serial, route, &owner.drive, claim)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.request.operation(), request.operation());
    assert!(!pending.settled && pending.unload_command.is_none());
    assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
}
