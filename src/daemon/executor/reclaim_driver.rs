//! Parent scheduling over the original FDB task, fixed physical layout and
//! independent migration/initialization receipts. No state is reconstructed
//! from a newer logical path after a takeover.
use super::*;
#[path = "reclaim_checkpoint.rs"]
mod checkpoint;
#[path = "reclaim_copy.rs"]
mod copying;
#[path = "reclaim_parallel.rs"]
mod parallel;
#[path = "reclaim_qualification.rs"]
mod qualification;
#[cfg(test)]
pub(in crate::daemon::executor) use checkpoint::arm_original_probe_seal_for_test;
#[cfg(test)]
pub(in crate::daemon::executor) use checkpoint::probe_original as probe_original_for_test;
pub(in crate::daemon) use checkpoint::{
    FreshReclaimGroupIo, ObserveReclaimGroupIo, OriginalAttemptProbeIo,
};
#[cfg(test)]
pub(in crate::daemon::executor) use checkpoint::{
    OriginalS4StopFacts, arm_original_checkpoint_s4_stop_for_test,
};
#[cfg(test)]
pub(in crate::daemon::executor) use checkpoint::{
    ReadbackSealMode, arm_readback_seal_for_test, observe_group_read_for_test,
};
#[path = "reclaim_metadata.rs"]
mod metadata;
#[path = "reclaim_upload_recovery.rs"]
mod upload_recovery;
use crate::daemon::drive_read::BorrowedReclaimDrive;
use crate::daemon::media_read::ActiveMediaReader;
use crate::ltfs::recovery::{CapturedIndexSource, RecoveryBudget};
use crate::managed_catalog::{ReclaimDriveBinding, ReclaimLayout, ReclaimReservation};
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Clone)]
struct ReclaimDeviceLease {
    permission: Arc<Permission>,
    claim: crate::managed_catalog::DriveReadClaim,
}

struct ReclaimPair {
    files: Arc<FileService>,
    round: u64,
    devices: [ManagedDevice; 2],
    leases: [ReclaimDeviceLease; 2],
    fdb_reclaim_format_source: Option<Box<PreparedReclaimFormatSource>>,
}

/// The two loans remain independent. A command needs live authority over both,
/// including when only the other drive will be changed by the command.
struct PairTransport {
    drives: Arc<[Mutex<BorrowedReclaimDrive>; 2]>,
    leases: [ReclaimDeviceLease; 2],
    slot: usize,
    identity: String,
}

impl PairTransport {
    fn check_permits(&self) -> Result<()> {
        for lease in &self.leases {
            let round = lease.claim.round;
            if !(lease
                .permission
                .allows(round, crate::daemon::permission::Phase::Serving)
                || lease
                    .permission
                    .allows(round, crate::daemon::permission::Phase::Execution))
            {
                return Err(TapeError::OwnershipLost {
                    device: self.identity().into(),
                    detail: format!("双驱回收的轮次 {round} 执行许可已变化"),
                });
            }
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        self.check_permits()?;
        for drive in self.drives.iter() {
            let drive = drive.lock().unwrap_or_else(|error| error.into_inner());
            reservation::verify_holder_without_ua_retry(&*drive, drive.claim.reservation())?;
        }
        self.check_permits()
    }

    fn selected(&self) -> std::sync::MutexGuard<'_, BorrowedReclaimDrive> {
        self.drives[self.slot]
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn execute(
        &self,
        command: impl FnOnce(&BorrowedReclaimDrive) -> Result<crate::scsi::device::ScsiResult>,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.check()?;
        let result = {
            let drive = self.selected();
            self.check_permits()?;
            command(&drive)
        };
        let authority = self.check();
        result.and_then(|value| authority.map(|()| value))
    }
}

impl TapeTransport for PairTransport {
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<crate::scsi::device::ScsiResult> {
        self.execute(|drive| drive.execute_no_data(cdb, timeout))
    }

    fn execute_read(
        &self,
        cdb: &[u8],
        data: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.execute(|drive| drive.execute_read(cdb, data, timeout))
    }

    fn execute_write(
        &self,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.execute(|drive| drive.execute_write(cdb, data, timeout))
    }

    fn identity(&self) -> &str {
        &self.identity
    }

    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.selected().execution_guard()
    }

    fn session_epoch(&self) -> Option<u64> {
        self.selected().session_epoch()
    }

    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.selected().medium_change_token()
    }
}

fn pair_device(
    serial: &str,
    drives: &Arc<[Mutex<BorrowedReclaimDrive>; 2]>,
    slot: usize,
) -> (ManagedDevice, ReclaimDeviceLease) {
    let leases = std::array::from_fn(|index| {
        let loan = drives[index]
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        ReclaimDeviceLease {
            permission: loan.permission.clone(),
            claim: loan.claim,
        }
    });
    let identity = drives[slot]
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .identity()
        .into();
    let lease = leases[slot].clone();
    let device = ManagedDevice {
        serial: serial.into(),
        name: serial.into(),
        kind: DeviceKind::Drive,
        dev: Box::new(PairTransport {
            drives: drives.clone(),
            leases,
            slot,
            identity,
        }),
    };
    (device, lease)
}

pub(in crate::daemon) fn drive_pair_copy_step<'a>(
    control: &'a DeviceCatalog,
    files: Arc<FileService>,
    parent: &'a ReclaimReservation,
    layout: &'a ReclaimLayout,
    epoch: u64,
    source: BorrowedReclaimDrive,
    destination: BorrowedReclaimDrive,
) -> std::pin::Pin<Box<impl std::future::Future<Output = std::result::Result<(), ReadError>> + 'a>>
{
    Box::pin(async move {
        let target_permit = destination.permission.clone();
        let source_permit = source.permission.clone();
        let target_key = destination.claim.reservation();
        let source_round = source.claim.round;
        let _source_activity = source_permit
            .begin_device_activity(source_round)
            .map_err(lost)?;
        let _target_activity = target_permit
            .begin_device_activity(target_key.round())
            .map_err(lost)?;
        let drives = Arc::new([Mutex::new(source), Mutex::new(destination)]);
        let (source, src_lease) = pair_device(&layout.source.drive_serial, &drives, 0);
        let (target, dst_lease) = pair_device(&layout.destination.drive_serial, &drives, 1);
        drop(drives);
        let mut owner = ReclaimPair {
            fdb_reclaim_format_source: None,
            files,
            round: epoch,
            devices: [source, target],
            leases: [src_lease, dst_lease],
        };
        if control
            .catalog
            .reclaim_media_pending(parent, epoch)
            .await
            .map_err(parent_error)?
            .is_some()
        {
            return Ok(());
        }
        match control
            .catalog
            .classify_reclaim_execution(parent, epoch)
            .await
            .map_err(parent_error)?
        {
            crate::managed_catalog::ReclaimExecutionGate::Fresh => {}
            crate::managed_catalog::ReclaimExecutionGate::Blocked { reason } => {
                return Err(ReadError::Busy(reason));
            }
            crate::managed_catalog::ReclaimExecutionGate::KnownFullCandidate { group } => {
                return Box::pin(resume_full_group(&owner, control, parent, layout, group)).await;
            }
        }
        let progress = control
            .catalog
            .reserved_reclaim_status(parent, epoch)
            .await
            .map_err(parent_error)?;
        if progress["phase"] != "reformatting"
            && !control
                .catalog
                .reclaim_pair_loaded(parent, epoch)
                .await
                .map_err(parent_error)?
        {
            return Ok(());
        }
        control
            .catalog
            .reap_reclaim_parent_history_pins(parent, epoch)
            .await
            .map_err(parent_error)?;
        let dependency = control
            .catalog
            .reclaim_dependency_snapshot(parent, epoch)
            .await
            .map_err(parent_error)?;
        if let PreCopyOutcome::Handled = advance_existing_format_or_obsolete(
            &mut owner,
            control,
            parent,
            layout,
            dependency.as_ref().map(|(_, _, token)| token),
        )
        .await?
        {
            return Ok(());
        }
        let source = device(&owner, &layout.source.drive_serial)?;
        let session = Box::pin(
            reader(&owner, control, source).capture_reclaim_source_session(
                parent,
                owner.files.spool_dir(),
                None,
            ),
        )
        .await
        .map_err(lost)?;
        let captured = session.captured();
        let inventory = crate::managed_catalog::ReclaimSourceInventory::from_captured(captured)
            .map_err(parent_error)?;
        let progress = control
            .catalog
            .seal_reclaim_source_inventory_page(parent, epoch, &inventory)
            .await
            .map_err(parent_error)?;
        if progress.complete() {
            qualification::prepare(&owner, control, parent, &inventory).await?;
            copying::step(
                &mut owner,
                control,
                parent,
                layout,
                (captured, &inventory),
                None,
            )
            .await?;
        }
        Ok(())
    })
}

async fn resume_full_group(
    owner: &ReclaimPair,
    control: &DeviceCatalog,
    parent: &ReclaimReservation,
    layout: &ReclaimLayout,
    group: Uuid,
) -> std::result::Result<(), ReadError> {
    let observation = control
        .catalog
        .begin_original_reclaim_observation(parent, owner.round, group)
        .await
        .map_err(parent_error)?;
    let result = async {
        let completed =
            checkpoint::resume_original(owner, control, parent, layout, group, Some(&observation))
                .await?;
        for readback in &completed.readbacks {
            let member = readback.context();
            control
                .catalog
                .settle_reclaim_group_member(
                    parent,
                    owner.round,
                    member.group_id(),
                    member.attempt_id(),
                    member.ordinal(),
                    readback,
                )
                .await
                .map_err(parent_error)?;
        }
        control
            .catalog
            .close_reclaim_copy_group(parent, owner.round, group)
            .await
            .map_err(parent_error)?;
        control
            .catalog
            .finish_original_reclaim_observation(&observation)
            .await
            .map_err(parent_error)?;
        Ok::<(), ReadError>(())
    }
    .await;
    if let Err(error) = &result {
        // A failed state write leaves the one-shot observation closed to replay.
        let _ = control
            .catalog
            .block_original_reclaim_observation(&observation, &error.to_string())
            .await;
    }
    result
}

fn device_permission<'a>(owner: &'a ReclaimPair, drive: usize) -> &'a Arc<Permission> {
    &owner.leases[drive].permission
}

fn device_authority<'a>(
    owner: &'a ReclaimPair,
    drive: usize,
) -> (
    &'a Permission,
    ReservationKey,
    crate::daemon::media_read::ReclaimDriveRead<'a>,
) {
    let lease = &owner.leases[drive];
    let read = crate::daemon::media_read::ReclaimDriveRead {
        epoch: owner.round,
        serial: &owner.devices[drive].serial,
        claim: lease.claim,
    };
    (&lease.permission, lease.claim.reservation(), read)
}

fn device_guard<'a, F: Fn() -> Result<()> + 'a>(
    owner: &'a ReclaimPair,
    control: &'a DeviceCatalog,
    parent: &'a ReclaimReservation,
    drive: usize,
    original: F,
) -> fdb_operation_guard::Guard<'a, impl Fn() -> Result<()> + 'a> {
    let (permission, key, scope) = device_authority(owner, drive);
    let device = owner.devices[drive].dev.as_ref();
    fdb_operation_guard::Guard::new(device, move || {
        let round = key.round();
        if !(permission.allows(round, crate::daemon::permission::Phase::Serving)
            || permission.allows(round, crate::daemon::permission::Phase::Execution))
        {
            return Err(TapeError::OwnershipLost {
                device: device.identity().into(),
                detail: "回收驱动器执行许可已变化".into(),
            });
        }
        futures_executor::block_on(control.catalog.require_reclaim_drive_claim(
            parent,
            scope.epoch,
            scope.serial,
            scope.claim,
        ))
        .map_err(|error| TapeError::Catalog(error.to_string()))?;
        reservation::verify_holder(device, key)?;
        original()
    })
}

fn lost(error: impl std::fmt::Display) -> ReadError {
    ReadError::Lost(format!("原生 reclaim 继续执行需核实原状态: {error}"))
}
fn parent_error(error: crate::managed_catalog::CatalogError) -> ReadError {
    use crate::managed_catalog::CatalogError;
    match error.domain() {
        CatalogError::PoolBusy | CatalogError::PoolImporting | CatalogError::MediaUnavailable => {
            ReadError::Busy(error.to_string())
        }
        _ => lost(error),
    }
}
fn device(owner: &ReclaimPair, serial: &str) -> std::result::Result<usize, ReadError> {
    let matches: Vec<_> = owner
        .devices
        .iter()
        .enumerate()
        .filter(|(_, d)| d.kind == DeviceKind::Drive && d.serial == serial)
        .map(|(i, _)| i)
        .collect();
    if matches.len() != 1 {
        return Err(lost("原固定驱动器不能唯一匹配"));
    }
    Ok(matches[0])
}
fn reader<'a>(
    owner: &'a ReclaimPair,
    control: &'a DeviceCatalog,
    drive: usize,
) -> ActiveMediaReader<'a> {
    let (permission, key, reclaim) = device_authority(owner, drive);
    ActiveMediaReader {
        reclaim: Some(reclaim),
        catalog: &control.catalog,
        device: owner.devices[drive].dev.as_ref(),
        serial: &control.serial,
        route: control.route,
        key,
        permission,
        storage: control.storage,
    }
}

/// An observed original source, retained across the next parent tick only.
/// This does not replace the format admission or its fresh physical check.
pub(in crate::daemon::executor) struct PreparedReclaimFormatSource {
    pub(super) proof: crate::managed_catalog::ReclaimFormatSourceEvidence,
    pub(super) parent: serde_json::Value,
    pub(super) round: u64,
    pub(super) source: ReclaimDriveBinding,
    pub(super) device: String,
    pub(super) device_epoch: u64,
}

impl PreparedReclaimFormatSource {
    fn matches_loaded_source(
        &self,
        owner: &ReclaimPair,
        parent: &ReclaimReservation,
        layout: &ReclaimLayout,
        drive: usize,
    ) -> bool {
        let device = &owner.devices[drive];
        self.parent == *parent.intent()
            && self.round == owner.round
            && self.source == layout.source
            && device.serial == self.source.drive_serial
            && self.device == device.dev.identity()
            && device.dev.session_epoch() == Some(self.device_epoch)
    }
}

fn budget(owner: &ReclaimPair, control: &DeviceCatalog) -> RecoveryBudget {
    let mut budget = RecoveryBudget::default().with_complete_full_history();
    budget.max_index_bytes = budget
        .max_index_bytes
        .min(usize::try_from(control.storage.index_bytes).unwrap_or(usize::MAX));
    budget.index_scratch.directory = owner.files.spool_dir().into();
    budget.index_scratch.max_bytes = control.storage.index_bytes;
    budget.index_scratch.headroom_bytes = control.storage.headroom_bytes;
    budget
}
// This context is a readonly, parent-bound catalog snapshot. It is not
// metadata admission and does not replace the original prepare transaction.
fn capture_destination_with_history_context<'a>(
    owner: &'a ReclaimPair,
    control: &'a DeviceCatalog,
    parent: &'a ReclaimReservation,
    layout: &'a ReclaimLayout,
    context: &'a crate::managed_catalog::DestinationHistoryContext,
) -> std::pin::Pin<
    Box<
        impl std::future::Future<Output = std::result::Result<CapturedIndexSource, ReadError>> + 'a,
    >,
> {
    Box::pin(async move {
        let drive = device(owner, &layout.destination.drive_serial)?;
        let budget = budget(owner, control);
        let hint = control
            .catalog
            .load_reclaim_destination_history_hint(
                parent,
                owner.round,
                context,
                &budget.index_scratch,
            )
            .await
            .map_err(parent_error)?;
        let checked = device_guard(owner, control, parent, drive, || {
            futures_executor::block_on(control.catalog.require_reclaim_destination_history_context(
                parent,
                owner.round,
                context,
            ))
            .map_err(|error| TapeError::Catalog(error.to_string()))
        });
        let label = crate::ltfs::volume::read_label_only(&checked).map_err(lost)?;
        if label.volume_uuid != layout.destination.volume {
            return Err(lost("原目的标签改变"));
        }
        let captured = crate::ltfs::recovery::capture_complete_index_source_with_history_hint(
            &TapeDrive::new(&checked),
            &label,
            &budget,
            hint,
        )
        .map_err(lost)?;
        checked.verify_proof().map_err(lost)?;
        if control
            .catalog
            .publish_reclaim_destination_history_hint(parent, owner.round, context, &captured)
            .await
            .map_err(parent_error)?
        {
            control
                .catalog
                .collect_reclaim_destination_history(parent, owner.round, context)
                .await
                .map_err(parent_error)?;
        }
        Ok(captured)
    })
}

async fn verify_destination_for_format(
    owner: &ReclaimPair,
    control: &DeviceCatalog,
    parent: &ReclaimReservation,
    layout: &ReclaimLayout,
) -> std::result::Result<(), ReadError> {
    let target = &layout.destination;
    let head = control
        .catalog
        .observed_active_volume_index(&control.serial, target.volume)
        .await
        .map_err(parent_error)?;
    if control
        .catalog
        .active_tape_monitor(&control.serial, control.route, &target.barcode)
        .await
        .map_err(parent_error)?
        .is_some_and(|record| {
            record.volume == target.volume && record.verified_generation == Some(head.generation)
        })
    {
        return Ok(());
    }
    let slot = device(owner, &target.drive_serial)?;
    let index = reader(owner, control, slot)
        .verify_reclaim_destination_head(parent, target, owner.files.spool_dir())
        .await
        .map_err(lost)?;
    fdb_monitor::index_state(owner.round, control, &target.barcode, index, false).await
}

enum PreCopyOutcome {
    ContinueCopy,
    Handled,
}

// Keep mutually exclusive FORMAT/obsolete work out of normal copying's frame.
fn advance_existing_format_or_obsolete<'a>(
    owner: &'a mut ReclaimPair,
    control: &'a DeviceCatalog,
    parent: &'a ReclaimReservation,
    layout: &'a ReclaimLayout,
    previous_token: Option<&'a [u8; 32]>,
) -> std::pin::Pin<
    Box<impl std::future::Future<Output = std::result::Result<PreCopyOutcome, ReadError>> + 'a>,
> {
    Box::pin(async move {
        if !control
            .catalog
            .reclaim_group_only_precopy_ready(parent, owner.round)
            .await
            .map_err(parent_error)?
        {
            if control
                .catalog
                .reclaim_format_plan(parent, owner.round)
                .await
                .map_err(parent_error)?
                .is_some()
            {
                return Err(lost(
                    "group-only源format检查点缺少原Ready资格，禁止恢复格式化",
                ));
            }
            return Ok(PreCopyOutcome::ContinueCopy);
        }
        if let Some(plan) = control
            .catalog
            .reclaim_format_plan(parent, owner.round)
            .await
            .map_err(parent_error)?
        {
            finish(owner, control, parent, layout, plan).await?;
            return Ok(PreCopyOutcome::Handled);
        }
        if let Some(progress) = control
            .catalog
            .step_reclaim_obsolete_copies(parent, owner.round)
            .await
            .map_err(parent_error)?
        {
            if !progress.complete() {
                return Ok(PreCopyOutcome::Handled);
            }
            if control
                .catalog
                .reclaim_source_has_retained_references(parent, owner.round)
                .await
                .map_err(parent_error)?
            {
                control.catalog.set_reclaim_dependency(parent, owner.round, Some("源卷仍有历史版本、扫描或其他命名空间引用，等待按原保留策略合法释放；不会清除未知 V 或初始化介质")).await.map_err(parent_error)?;
                return Ok(PreCopyOutcome::Handled);
            }
            if let Some(token) = previous_token {
                control
                    .catalog
                    .clear_reclaim_dependency_if_unchanged(parent, owner.round, *token)
                    .await
                    .map_err(parent_error)?;
            }
            verify_destination_for_format(owner, control, parent, layout).await?;
            let drive = device(owner, &layout.source.drive_serial)?;
            let proof = reader(owner, control, drive)
                .read_reclaim_format_source(parent, owner.files.spool_dir())
                .await
                .map_err(lost)?;
            control
                .catalog
                .prepare_reclaim_format(parent, owner.round, uuid::Uuid::new_v4(), &proof)
                .await
                .map_err(parent_error)?;
            return Ok(PreCopyOutcome::Handled);
        }
        Ok(PreCopyOutcome::ContinueCopy)
    })
}

async fn finish(
    owner: &mut ReclaimPair,
    control: &DeviceCatalog,
    parent: &ReclaimReservation,
    layout: &ReclaimLayout,
    plan: crate::managed_catalog::ReclaimFormatPlan,
) -> std::result::Result<(), ReadError> {
    if parent.spec().unassign()
        && control
            .catalog
            .reclaim_formatted_for_home(parent, owner.round)
            .await
            .map_err(parent_error)?
            .is_some()
    {
        return Ok(());
    }
    let source = device(owner, &layout.source.drive_serial)?;
    let (physical, key, authority) = device_authority(owner, source);
    let admission = control
        .catalog
        .admit_reclaim_format(parent, owner.round, &plan)
        .await
        .map_err(parent_error)?;
    let plan = admission.plan().clone();
    let budget = budget(owner, control);
    let mut formatter = crate::daemon::reclaim_format::ReclaimFormatter {
        catalog: &control.catalog,
        device: owner.devices[source].dev.as_ref(),
        route: control.route,
        key,
        permission: physical,
        write_drive: authority,
        budget: &budget,
    };
    let proof = match formatter.execute(parent, admission).await.map_err(lost)? {
        crate::daemon::reclaim_format::ReclaimFormatOutcome::Committed(proof) => proof,
        crate::daemon::reclaim_format::ReclaimFormatOutcome::Retry(proof) => {
            control
                .catalog
                .rearm_reclaim_format(parent, owner.round, &plan, &proof)
                .await
                .map_err(parent_error)?;
            return Ok(());
        }
    };
    if parent.spec().unassign() {
        control
            .catalog
            .seal_reclaim_formatted_for_home(parent, owner.round, &plan, &proof)
            .await
            .map_err(parent_error)?;
        return Ok(());
    }
    // The format proof is sealed and no device command follows. Return both
    // local handles while the FDB layout still excludes ordinary I/O so a read
    // admitted by the terminal commit can use the restored drive right away.
    for device in &mut owner.devices {
        drop(std::mem::replace(
            &mut device.dev,
            Box::new(ClosedTransport),
        ));
    }
    control
        .catalog
        .complete_reclaim_format(parent, owner.round, &plan, &proof, None)
        .await
        .map_err(parent_error)?;
    Ok(())
}

#[cfg(test)]
mod paired_authority_tests {
    use super::*;
    use crate::daemon::permission::Phase;
    use crate::managed_catalog::DriveReadClaim;
    use crate::scsi::{cdb::opcode, device::ScsiResult, sim::SimLibrary};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FormatProbe<D> {
        drive: D,
        format_commands: Arc<AtomicUsize>,
        cancel_peer_on_pr: Option<(Arc<AtomicBool>, Arc<Permission>, u64)>,
    }

    impl<D: TapeTransport> TapeTransport for FormatProbe<D> {
        fn identity(&self) -> &str {
            self.drive.identity()
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            if cdb[0] == opcode::PERSISTENT_RESERVE_IN
                && let Some((armed, peer, round)) = &self.cancel_peer_on_pr
                && armed.swap(false, Ordering::AcqRel)
            {
                peer.close(*round);
            }
            self.drive.execute_read(cdb, data, timeout)
        }

        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.drive.execute_write(cdb, data, timeout)
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            if cdb[0] == opcode::WRITE_FILEMARKS_6 {
                self.format_commands.fetch_add(1, Ordering::Relaxed);
            }
            self.drive.execute_no_data(cdb, timeout)
        }
    }

    #[test]
    fn peer_authority_loss_blocks_source_format_cdb() {
        for lose_permit in [false, true] {
            let sim = SimLibrary::new(2, 2, 0);
            let source = sim.drive_as(0, 1);
            let destination = sim.drive_as(1, 1);
            let source_claim = DriveReadClaim { node: 1, round: 11 };
            let target_claim = DriveReadClaim { node: 1, round: 12 };
            reservation::reserve_for_reload(&source, source_claim.reservation()).unwrap();
            reservation::reserve_for_reload(&destination, target_claim.reservation()).unwrap();
            let source_permit = Arc::new(Permission::default());
            let target_permit = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(60);
            assert!(source_permit.renew(source_claim.round, Phase::Serving, deadline));
            assert!(target_permit.renew(target_claim.round, Phase::Serving, deadline));
            let format_commands = Arc::new(AtomicUsize::new(0));
            let drives = Arc::new([
                Mutex::new(BorrowedReclaimDrive::simulated(
                    Box::new(FormatProbe {
                        drive: source,
                        format_commands: format_commands.clone(),
                        cancel_peer_on_pr: None,
                    }),
                    source_permit,
                    source_claim,
                )),
                Mutex::new(BorrowedReclaimDrive::simulated(
                    Box::new(destination),
                    target_permit.clone(),
                    target_claim,
                )),
            ]);
            let (source, _) = pair_device("SIMDRV0000", &drives, 0);
            let _ = TapeDrive::new(source.dev.as_ref()).write_filemark(1);
            assert_eq!(format_commands.load(Ordering::Relaxed), 1);
            if lose_permit {
                target_permit.close(target_claim.round);
            } else {
                let external = sim.drive_as(1, 2);
                reservation::fence(&external, ReservationKey::new(2, 13)).unwrap();
            }
            let error = TapeDrive::new(source.dev.as_ref())
                .write_filemark(1)
                .unwrap_err();
            assert!(reservation::ownership_lost(&error), "{error}");
            assert_eq!(format_commands.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn a_permit_lost_during_peer_reservation_read_blocks_destination_cdb() {
        let sim = SimLibrary::new(2, 2, 0);
        let source = sim.drive_as(0, 1);
        let destination = sim.drive_as(1, 1);
        let source_claim = DriveReadClaim { node: 1, round: 11 };
        let target_claim = DriveReadClaim { node: 1, round: 12 };
        reservation::reserve_for_reload(&source, source_claim.reservation()).unwrap();
        reservation::reserve_for_reload(&destination, target_claim.reservation()).unwrap();
        let source_permit = Arc::new(Permission::default());
        let target_permit = Arc::new(Permission::default());
        let deadline = Instant::now() + Duration::from_secs(60);
        assert!(source_permit.renew(source_claim.round, Phase::Serving, deadline));
        assert!(target_permit.renew(target_claim.round, Phase::Serving, deadline));
        let armed = Arc::new(AtomicBool::new(true));
        let format_commands = Arc::new(AtomicUsize::new(0));
        let drives = Arc::new([
            Mutex::new(BorrowedReclaimDrive::simulated(
                Box::new(source),
                source_permit.clone(),
                source_claim,
            )),
            Mutex::new(BorrowedReclaimDrive::simulated(
                Box::new(FormatProbe {
                    drive: destination,
                    format_commands: format_commands.clone(),
                    cancel_peer_on_pr: Some((armed.clone(), source_permit, source_claim.round)),
                }),
                target_permit,
                target_claim,
            )),
        ]);
        let (device, _) = pair_device("SIMDRV0001", &drives, 1);
        let error = TapeDrive::new(device.dev.as_ref())
            .write_filemark(1)
            .unwrap_err();
        assert!(reservation::ownership_lost(&error), "{error}");
        assert!(!armed.load(Ordering::Acquire));
        assert_eq!(format_commands.load(Ordering::Relaxed), 0);
    }
}
