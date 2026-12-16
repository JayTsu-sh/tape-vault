//! 单台驱动器的执行器、接管和 I/O 调度。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Result, TapeError};
use crate::ltfs::volume::{VolumeSession, read_label_only};
use crate::managed_catalog::{
    DeviceClaim, DriveMoveRecovery, DriveReadOwner, RecallMount, RecallPhase,
};
use crate::scsi::reservation::{self, FenceOutcome};
use crate::scsi::transport::{ScsiTransport, retry_unit_attention};
use crate::tape::commands::TapeDrive;

use super::executor::{DeviceCatalog, ExecEvent, ExecRequest, LoadedRead, ReadError};
use super::file_service::FileService;
use super::media_read::ActiveMediaReader;
use super::multilib::{LibraryRuntime, scoped_sender};
use super::net::NodeInput;
use super::node::RaftNodeStatus;
use super::permission::{GuardedTransport, Permission, Phase};
use super::runtime::RuntimeContext;

mod routing;
pub(super) use routing::{DriveAccessError, DriveRouting};

mod assign;
mod intake;
mod monitor;
mod mount;
use mount::{SuspendedMount, verify_identity};
mod move_source;
mod nodes;
#[cfg(test)]
mod offline_return;
mod reclaim;
pub use reclaim::BorrowedReclaimDrive;
pub use reclaim::spawn_local_reclaim;
mod renames;
mod unassign;
mod validate;

mod writing;

pub(super) fn scope(library: &str, drive: &str) -> Result<String> {
    if [library, drive].iter().any(|id| {
        id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) {
        return Err(TapeError::NotReady("无效的驱动器读取作用域".into()));
    }
    Ok(format!("@drive/{library}/{drive}"))
}

type OpenDrive = dyn Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync;

/// 已配置驱动器的请求入口和运行状态。
#[derive(Clone)]
pub struct DriveHandle {
    pub(super) library: String,
    pub(super) drive: String,
    pub(super) context: Arc<RuntimeContext>,
}

/// `open` 只打开本节点经核验的目标驱动器 LUN。
pub fn spawn_drive_actor(
    control: DeviceCatalog,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    open: impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<(LibraryRuntime, DriveHandle)> {
    spawn_drive_actor_with_shared_ie(
        control,
        drive,
        node,
        files,
        events,
        DriveActorOptions {
            writable,
            shared_ie: None,
        },
        open,
    )
}

pub struct DriveActorOptions {
    pub writable: bool,
    pub shared_ie: Option<super::http::shared_ie_gateway::SharedIeGatewayConfig>,
}

pub fn spawn_drive_actor_with_shared_ie(
    control: DeviceCatalog,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
    options: DriveActorOptions,
    open: impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<(LibraryRuntime, DriveHandle)> {
    let scope = scope(&control.serial, &drive)?;
    let scoped = scoped_sender(scope.clone(), events);
    let (exec, requests) = mpsc::channel();
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus::default())),
        files: files.clone(),
        exec: Mutex::new(exec.clone()),
        node: Mutex::new(scoped.clone()),
        client_addrs: Default::default(),
        wait_timeout: Duration::from_secs(600),
    });
    let reader = DriveHandle {
        library: control.serial.clone(),
        drive: drive.clone(),
        context: context.clone(),
    };
    let runtime = LibraryRuntime {
        id: scope.clone(),
        group: scope,
        drives: 1,
        directory_file: None,
        exec,
        status: context.status.clone(),
    };
    std::thread::Builder::new()
        .name(format!("ltfsd-drive-{drive}"))
        .spawn(move || {
            Worker {
                control,
                drive,
                node,
                files,
                events: scoped,
                writable: options.writable,
                shared_ie: options.shared_ie,
            }
            .run(Arc::new(open), requests)
        })?;
    Ok((runtime, reader))
}

struct Worker {
    control: DeviceCatalog,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    shared_ie: Option<super::http::shared_ie_gateway::SharedIeGatewayConfig>,
}

// Serving reports what recovery proved, independently of read ownership.
enum DriveRecovery {
    Empty,
    Volume(DriveReadOwner),
    LoadedWithoutOwner,
    Pending,
}

impl DriveRecovery {
    fn pending_move(empty: bool, observed_mount: bool) -> Self {
        if !empty && observed_mount {
            Self::LoadedWithoutOwner
        } else {
            Self::Pending
        }
    }

    fn serving(self) -> (Option<DriveReadOwner>, &'static str) {
        match self {
            Self::Empty => (None, "已核验空驱动器"),
            Self::Volume(owner) => (Some(owner), "已装卷核验完成"),
            Self::LoadedWithoutOwner => (None, "驱动器仍有介质，未建立卷读会话"),
            Self::Pending => (None, "接续原驱动器任务，介质状态待核对"),
        }
    }
}

struct ActiveDrive {
    suspended: Option<SuspendedMount>,
    unsent_recall: Option<crate::managed_catalog::DriveRecall>,
    rejection_check: Instant,
    rejected_recall: Option<(crate::managed_catalog::DriveRecall, Vec<u8>)>,
    claim: DeviceClaim,
    reload: Option<uuid::Uuid>,
    device: GuardedTransport,
    owner: Option<DriveReadOwner>,
    writer: Option<u64>,
    session: Option<VolumeSession>,
    read_session: Option<super::media_read::ReadSession>,
    recalled_label: Option<super::media_read::MountedReadLabel>,
    yielded: Option<(u64, uuid::Uuid)>,
    recalled_at: Option<Instant>,
    move_command: Option<(uuid::Uuid, uuid::Uuid)>,
    rejected_unload: Option<(uuid::Uuid, uuid::Uuid, Vec<u8>)>,
    refused_unload: Option<(uuid::Uuid, uuid::Uuid)>,
    validation_command: Option<(uuid::Uuid, uuid::Uuid)>,
    validation_proof: Option<(uuid::Uuid, validate::ValidationProof)>,
    unassign_command: Option<(uuid::Uuid, uuid::Uuid)>,
    assign_command: Option<(uuid::Uuid, crate::managed_catalog::AssignPhase, uuid::Uuid)>,
    intake_unload: Option<(uuid::Uuid, uuid::Uuid)>,
    reclaim_due: Instant,
    reclaim_loan: Option<Arc<AtomicBool>>,
    tape_poll: monitor::TapePoll,
}

pub(super) fn catalog(error: crate::managed_catalog::CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

pub(super) fn unavailable(reason: impl Into<String>) -> TapeError {
    TapeError::NotReady(reason.into())
}

impl Worker {
    fn event(&self, event: ExecEvent) {
        let _ = self.events.send(NodeInput::Exec(event));
    }

    async fn read_drive<'a>(
        &self,
        active: Option<&'a mut ActiveDrive>,
        round: u64,
        volume: uuid::Uuid,
    ) -> std::result::Result<&'a mut ActiveDrive, ReadError> {
        let busy = |error: &dyn std::fmt::Display| ReadError::Busy(error.to_string());
        self.control
            .catalog
            .drive_ha_admitting(&self.control.serial, self.control.route)
            .await
            .map_err(|error| busy(&error))?;
        let drive = active.ok_or_else(|| ReadError::Busy("目标驱动器已停止".into()))?;
        self.refresh_reclaim_owner(drive)
            .await
            .map_err(|error| busy(&error))?;
        if drive.reclaim_borrowed()
            || drive
                .owner
                .as_ref()
                .is_none_or(|owner| owner.claim.round != round || owner.volume != volume)
        {
            return Err(ReadError::Busy("目标驱动器 owner 已变化".into()));
        }
        self.require_current_mount(drive)
            .await
            .map_err(|error| busy(&error))?;
        Ok(drive)
    }

    async fn fence(
        &self,
        round: u64,
        permission: &Arc<Permission>,
        open: &OpenDrive,
    ) -> Result<ActiveDrive> {
        let claim = DeviceClaim {
            node: self.node,
            round,
        };
        if !permission.allows(round, Phase::Fencing) {
            return Err(unavailable("驱动器缺少本轮隔离许可"));
        }
        let device = GuardedTransport::new(open()?, permission.clone(), round);
        let control = &self.control;
        let reload =
            super::device_handoff::fence_acquire(control, &self.drive, &device, claim).await?;
        if reload.is_none() {
            // A predecessor may have fenced the LUN and lost its FDB receipt.
            // Verify the exact holder before accepting a successor intent.
            let observed = reservation::read_handoff_status(&device)?;
            let prior = control
                .catalog
                .begin_drive_read_fence(
                    &control.serial,
                    control.route,
                    &self.drive,
                    claim,
                    &observed,
                )
                .await
                .map_err(catalog)?;
            match reservation::fence_expected(
                &device,
                claim.reservation(),
                prior.map(|p| p.reservation()),
            )? {
                FenceOutcome::Fenced { .. } => {}
                FenceOutcome::Unconfirmed { reason, .. } => return Err(unavailable(reason)),
                _ => return Err(unavailable("驱动器持久预留未确认")),
            }
        }
        Ok(Self::fenced_drive(claim, reload, device))
    }

    fn fenced_drive(
        claim: DeviceClaim,
        reload: Option<uuid::Uuid>,
        device: GuardedTransport,
    ) -> ActiveDrive {
        ActiveDrive {
            suspended: None,
            unsent_recall: None,
            rejection_check: Instant::now(),
            rejected_recall: None,
            claim,
            reload,
            device,
            owner: None,
            writer: None,
            session: None,
            read_session: None,
            recalled_label: None,
            yielded: None,
            recalled_at: None,
            move_command: None,
            refused_unload: None,
            rejected_unload: None,
            assign_command: None,
            intake_unload: None,
            reclaim_due: Instant::now(),
            reclaim_loan: None,
            validation_command: None,
            validation_proof: None,
            unassign_command: None,
            tape_poll: monitor::TapePoll::new(),
        }
    }

    fn reader<'a>(
        &'a self,
        active: &'a ActiveDrive,
        permission: &'a Permission,
    ) -> ActiveMediaReader<'a> {
        self.reader_on(&active.device, active.claim, permission)
    }

    fn reader_on<'a>(
        &'a self,
        device: &'a dyn ScsiTransport,
        claim: DeviceClaim,
        permission: &'a Permission,
    ) -> ActiveMediaReader<'a> {
        ActiveMediaReader {
            reclaim: None,
            catalog: &self.control.catalog,
            device,
            serial: &self.control.serial,
            route: self.control.route,
            key: claim.reservation(),
            permission,
            storage: self.control.storage,
        }
    }

    async fn recover(
        &self,
        active: &mut ActiveDrive,
        permission: &Permission,
    ) -> Result<DriveRecovery> {
        let control = &self.control;
        if !permission.allows(active.claim.round, Phase::Execution) {
            return Err(unavailable("驱动器缺少本轮恢复许可"));
        }
        if let Some(operation) = active.reload {
            let claim = active.claim;
            let checked = super::executor::operation_guard::Guard::new(&active.device, || {
                futures_executor::block_on(control.catalog.require_device_acquire_issue(
                    &control.serial,
                    control.route,
                    &self.drive,
                    operation,
                    claim,
                ))
                .map_err(catalog)?;
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())
            });
            let _activity = permission.begin_device_activity(claim.round)?;
            TapeDrive::new(&checked).restore_variable_blocks()?;
            let densities = self.densities(&checked)?;
            let empty = no_medium(&checked)?;
            let volume = if empty {
                None
            } else {
                let label = read_label_only(&checked)?;
                control
                    .catalog
                    .volume_placement(label.volume_uuid)
                    .await
                    .map_err(catalog)?
                    .filter(|p| {
                        p.library_serial == control.serial
                            && p.namespace == control.route.route.namespace
                    })
                    .map(|p| p.volume_id)
            };
            checked.verify_proof()?;
            control
                .catalog
                .confirm_device_acquire(
                    &control.serial,
                    control.route,
                    &self.drive,
                    operation,
                    claim,
                    &crate::managed_catalog::DeviceAcquireEvidence::Drive { volume, densities },
                )
                .await
                .map_err(catalog)?;
            active.reload = None;
            return Ok(match volume {
                Some(volume) => DriveRecovery::Volume(DriveReadOwner {
                    drive: self.drive.clone(),
                    claim,
                    volume,
                }),
                None if empty => DriveRecovery::Empty,
                None => DriveRecovery::LoadedWithoutOwner,
            });
        }
        let fence = control
            .catalog
            .require_drive_read_fence(&control.serial, control.route, &self.drive, active.claim)
            .await
            .map_err(catalog)?;
        let checked = super::executor::operation_guard::Guard::new(&active.device, || {
            reservation::verify_holder_without_ua_retry(&active.device, active.claim.reservation())
        });
        TapeDrive::new(&checked).restore_variable_blocks()?;
        let mask = self.densities(&checked);
        checked.verify_proof()?;
        // A reclaim layout blocks ordinary recall lookups. Resolve its binding first.
        let recall_mount = fence.mount;
        let prior_volume = fence.prior_volume;
        if fence.reclaim {
            reclaim::verify_reclaim_mount(&active.device, recall_mount, fence.returning_source)?;
            checked.verify_proof()?;
        }
        let verified_pause = if fence.reclaim && fence.paused {
            let volume = read_label_only(&checked)?.volume_uuid;
            checked.verify_proof()?;
            verify_identity(&active.device, recall_mount)?;
            Some(volume)
        } else {
            None
        };
        if fence.reclaim
            && control
                .catalog
                .recover_reclaim_drive(
                    &control.serial,
                    control.route,
                    &self.drive,
                    active.claim,
                    verified_pause,
                    mask.as_ref().copied().unwrap_or_default(),
                )
                .await
                .map_err(catalog)?
        {
            return Ok(DriveRecovery::Pending);
        }
        if let Some(operation) = control
            .catalog
            .recover_moved_read_recall(
                &control.serial,
                control.route,
                &self.drive,
                active.claim,
                mask.as_ref().copied().unwrap_or_default(),
            )
            .await
            .map_err(catalog)?
        {
            log::info!("驱动器 {} 接续已搬带的原召回 {operation}", self.drive);
            return Ok(DriveRecovery::Pending);
        }
        let empty = no_medium(&checked)?;
        checked.verify_proof()?;
        if control
            .catalog
            .recover_device_unassign(
                &control.serial,
                control.route,
                &self.drive,
                active.claim,
                empty,
                mask.as_ref().copied().unwrap_or_default(),
            )
            .await
            .map_err(catalog)?
        {
            return Ok(DriveRecovery::Pending);
        }
        if control
            .catalog
            .recover_device_validation(
                &control.serial,
                control.route,
                &self.drive,
                active.claim,
                mask.as_ref().copied().unwrap_or_default(),
            )
            .await
            .map_err(catalog)?
        {
            return Ok(DriveRecovery::Pending);
        }
        if control
            .catalog
            .recover_drive_assign(
                &control.serial,
                control.route,
                &self.drive,
                active.claim,
                mask.as_ref().copied().unwrap_or_default(),
            )
            .await
            .map_err(catalog)?
        {
            return Ok(DriveRecovery::Pending);
        }
        if control
            .catalog
            .recover_drive_intake(
                &control.serial,
                control.route,
                &self.drive,
                active.claim,
                mask.as_ref().copied().unwrap_or_default(),
            )
            .await
            .map_err(catalog)?
        {
            return Ok(DriveRecovery::Pending);
        }
        let recovered_move = control
            .catalog
            .drive_return_recovery_address(&control.serial, control.route, &self.drive)
            .await
            .map_err(catalog)?
            .and_then(|address| {
                active
                    .device
                    .drive_mount_generation(address)
                    .and_then(|token| {
                        active
                            .device
                            .element_media_identity(address)
                            .map(|identity| (address, token, identity))
                    })
            });
        checked.verify_proof()?;
        let recovery = control
            .catalog
            .recover_drive_move(
                &control.serial,
                control.route,
                (&self.drive, active.claim),
                empty,
                mask.as_ref().copied().unwrap_or_default(),
                recovered_move,
            )
            .await
            .map_err(catalog)?;
        if recovery == DriveMoveRecovery::Pending {
            return Ok(DriveRecovery::pending_move(empty, recovered_move.is_some()));
        }
        let verify_recall_mount = || verify_identity(&active.device, recall_mount);
        verify_recall_mount()?;
        if empty && (recall_mount.is_some() || prior_volume.is_some()) {
            return Err(unavailable("原装载尚未结清，不能确认为空驱动器"));
        }
        if empty {
            let mask = mask?;
            control
                .catalog
                .confirm_idle_read_drive(
                    &control.serial,
                    control.route,
                    &self.drive,
                    active.claim,
                    mask,
                )
                .await
                .map_err(catalog)?;
            return Ok(DriveRecovery::Empty);
        }
        let label = read_label_only(&checked)?;
        verify_recall_mount()?;
        if prior_volume.is_some_and(|v| v != label.volume_uuid)
            || recall_mount.is_some_and(|mount| mount.volume != label.volume_uuid)
        {
            return Err(unavailable("接管驱动器时原卷标与实际磁带不符"));
        }
        if let DriveMoveRecovery::RejectedUnload(expected) = recovery
            && expected != label.volume_uuid
        {
            return Err(unavailable("原拒绝命令的卷与驱动器卷标不符"));
        }
        let placement = control
            .catalog
            .volume_placement(label.volume_uuid)
            .await
            .map_err(catalog)?
            .filter(|p| {
                p.library_serial == control.serial && p.namespace == control.route.route.namespace
            })
            .ok_or_else(|| unavailable("已装卷没有匹配的 FDB 放置记录"))?;
        let owner = DriveReadOwner {
            drive: self.drive.clone(),
            claim: active.claim,
            volume: label.volume_uuid,
        };
        // The changer must have sampled this drive claim. Its previous
        // confirmation is withdrawn while a new inventory is in progress.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut delay = Duration::from_millis(100);
        loop {
            checked.verify_proof()?;
            verify_identity(&active.device, recall_mount)?;
            match control
                .catalog
                .confirm_drive_read_owner(
                    &control.serial,
                    control.route,
                    &owner,
                    mask.as_ref().copied().unwrap_or_default(),
                )
                .await
            {
                Err(error)
                    if matches!(
                        error.domain(),
                        crate::managed_catalog::CatalogError::PoolBusy
                    ) && Instant::now() < deadline
                        && permission.allows(active.claim.round, Phase::Execution) =>
                {
                    let jitter =
                        Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]));
                    tokio::time::sleep(delay + jitter).await;
                    delay = (delay * 2).min(Duration::from_secs(1));
                }
                result => break result.map_err(catalog)?,
            }
        }
        verify_identity(&active.device, recall_mount)?;
        self.recover_writer(active, permission, &owner, recall_mount)
            .await?;
        let checked = super::executor::operation_guard::Guard::new(&active.device, || {
            verify_identity(&active.device, recall_mount)?;
            reservation::verify_holder_without_ua_retry(&active.device, active.claim.reservation())
        });
        let index = self
            .reader_on(&checked, active.claim, permission)
            .verify_loaded_drive(
                &owner,
                &placement.barcode,
                &label,
                self.files.spool_dir(),
                recovery,
            )
            .await?;
        checked.verify_proof()?;
        if let Some(epoch) = active.writer {
            control
                .catalog
                .record_loaded_tape_monitor(
                    &control.serial,
                    control.route,
                    &owner,
                    &placement.barcode,
                    None,
                    None,
                    Some(index),
                )
                .await
                .map_err(catalog)?;
            control
                .catalog
                .confirm_recovered_writer(&control.serial, control.route, epoch, owner.volume)
                .await
                .map_err(catalog)?;
        }
        checked.verify_proof()?;
        Ok(DriveRecovery::Volume(owner))
    }

    fn densities(&self, device: &dyn ScsiTransport) -> Result<(u16, u16)> {
        let raw = retry_unit_attention("读取驱动器密度能力", || {
            TapeDrive::new(device).report_density_support(false)
        })?;
        let densities = super::scheduling::densities(&raw)
            .ok_or_else(|| unavailable("无法核实驱动器读密度能力"))?;
        Ok(densities
            .into_iter()
            .fold((0, 0), |(read, write), (density, writable)| {
                let bit = recall_density(density);
                (read | bit, if writable { write | bit } else { write })
            }))
    }

    async fn restore_unsent_recall(&self, active: &mut ActiveDrive) -> Result<()> {
        if let Some(intent) = &active.unsent_recall {
            self.control
                .catalog
                .restore_unsent_recall(
                    &self.control.serial,
                    self.control.route,
                    active.claim,
                    intent,
                )
                .await
                .map_err(catalog)?;
            active.unsent_recall = None;
        }
        Ok(())
    }

    async fn recall(&self, active: &mut ActiveDrive, permit: &Permission) -> Result<()> {
        if active.unsent_recall.is_some() {
            return self.restore_unsent_recall(active).await;
        }
        if active.rejected_recall.is_some() {
            self.persist_recall_rejection(active).await?;
        }
        if active.suspended.is_some() {
            if self.unload_for_move(active, permit).await? {
                return Ok(());
            }
            self.resume_mount(active, permit).await?;
        }
        if self.writable && self.poll_reclaim_drive(active, permit).await? {
            return Ok(());
        }
        if self.unload_for_move(active, permit).await? {
            return Ok(());
        }
        if self.writable
            && (self.unassign_media(active, permit).await?
                || self.validate_media(active, permit).await?)
        {
            return Ok(());
        }
        if self.assign_media(active, permit).await? {
            return Ok(());
        }
        if self.writable
            && (self.evict_for_intake(active, permit).await?
                || self.import_media(active, permit).await?)
        {
            return Ok(());
        }
        let control = &self.control;
        let Some(recall) = control
            .catalog
            .pending_drive_recall(&control.serial, control.route)
            .await
            .map_err(catalog)?
        else {
            return Ok(());
        };
        let Some(plan) = recall
            .phase
            .plan()
            .filter(|plan| plan.drive == self.drive && plan.claim == active.claim)
        else {
            return Ok(());
        };
        if !matches!(
            recall.phase,
            RecallPhase::Offered { .. }
                | RecallPhase::Unthreading { .. }
                | RecallPhase::Moved { .. }
                | RecallPhase::Threading { .. }
        ) {
            return Ok(());
        }
        if let Some(proof) = &recall.unload_rejection {
            if proof.inventory.is_none() || Instant::now() < active.rejection_check {
                return Ok(());
            }
            active.rejection_check = Instant::now() + Duration::from_secs(3);
        }
        let _activity = if matches!(
            recall.phase,
            RecallPhase::Moved { .. } | RecallPhase::Threading { .. }
        ) || matches!(recall.phase, RecallPhase::Offered { .. })
            && plan.eviction.is_some()
        {
            Some(permit.begin_device_activity(active.claim.round)?)
        } else {
            None
        };
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        match &recall.phase {
            RecallPhase::Offered { .. } if plan.eviction.is_some() => {
                let eviction = plan.eviction.as_ref().expect("归槽计划");
                let mount = Some(RecallMount {
                    address: plan.destination,
                    identity: eviction.media_identity,
                    volume: eviction.volume,
                });
                let index = match self
                    .verify_unload_source(active, eviction.volume, eviction.writer_epoch, mount)
                    .await
                {
                    Ok(index) => index,
                    Err(error) => {
                        self.suspend_mount(active, mount).await;
                        return Err(error);
                    }
                };
                let next = RecallPhase::Unthreading { plan: plan.clone() };
                if let Some(intent) = control
                    .catalog
                    .start_recall_unthreading(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &next,
                        index,
                    )
                    .await
                    .map_err(catalog)?
                {
                    // Admission may have retried after losing a commit reply.
                    // Only this caller can prove the command has not been sent.
                    if let Err(error) =
                        reservation::verify_holder(&active.device, active.claim.reservation())
                            .and_then(|()| verify_identity(&active.device, mount))
                    {
                        active.unsent_recall = Some(intent);
                        self.suspend_mount(active, mount).await;
                        if let Err(failure) = self.restore_unsent_recall(active).await {
                            log::warn!("召回 {} 未发令，恢复原计划失败 {failure}", recall.id);
                        }
                        return Err(error);
                    }
                    active.owner = None;
                    active.session = None;
                    active.read_session = None;
                    active.recalled_label = None;
                    active.yielded = active.writer.take().map(|epoch| (epoch, eviction.volume));
                    if let Err(error) = TapeDrive::new(&active.device).set_threaded_once(false) {
                        if let Some(sense) =
                            super::executor::operation_guard::current_device_rejection(&error)
                        {
                            active.rejected_recall = Some((intent, sense.to_vec()));
                            if let Err(failure) = self.persist_recall_rejection(active).await {
                                log::warn!("召回 {} 退带拒绝未能持久化 {failure}", recall.id);
                            }
                        }
                        return Err(error);
                    }
                    control
                        .catalog
                        .advance_drive_recall(
                            &control.serial,
                            control.route,
                            active.claim,
                            &intent,
                            &RecallPhase::Unthreaded { plan: plan.clone() },
                        )
                        .await
                        .map_err(catalog)?;
                }
            }
            RecallPhase::Unthreading { .. } if recall.unload_rejection.is_some() => {
                let old = plan.eviction.as_ref().expect("已核验拒绝的召回");
                let mount = Some(RecallMount {
                    address: plan.destination,
                    identity: old.media_identity,
                    volume: old.volume,
                });
                let _activity = permit.begin_device_activity(active.claim.round)?;
                verify_identity(&active.device, mount)?;
                TapeDrive::new(&active.device).test_unit_ready_once()?;
                if read_label_only(&active.device)?.volume_uuid != old.volume {
                    return Err(unavailable("退带拒绝后原装载卷标不匹配"));
                }
                reservation::verify_holder_without_ua_retry(
                    &active.device,
                    active.claim.reservation(),
                )?;
                verify_identity(&active.device, mount)?;
                let owner = DriveReadOwner {
                    claim: active.claim,
                    drive: self.drive.clone(),
                    volume: old.volume,
                };
                control
                    .catalog
                    .settle_recall_rejection(&control.serial, control.route, &owner)
                    .await
                    .map_err(catalog)?;
                active.owner = Some(owner);
                active.writer = old.writer_epoch;
                active.yielded = None;
            }
            RecallPhase::Unthreading { .. }
                if plan.eviction.as_ref().is_some_and(|old| {
                    old.media_identity.is_none_or(|id| {
                        active.device.element_media_identity(plan.destination) == Some(id)
                    })
                }) && observed_media_unthreaded(&TapeDrive::new(&active.device))? =>
            {
                control
                    .catalog
                    .advance_drive_recall(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &RecallPhase::Unthreaded { plan: plan.clone() },
                    )
                    .await
                    .map_err(catalog)?;
                active.owner = None;
            }
            RecallPhase::Offered { .. } if no_medium(&active.device)? => {
                control
                    .catalog
                    .advance_drive_recall(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &RecallPhase::Accepted { plan: plan.clone() },
                    )
                    .await
                    .map_err(catalog)?;
            }
            RecallPhase::Moved { changer, .. } | RecallPhase::Threading { changer, .. } => {
                let owner = DriveReadOwner {
                    drive: self.drive.clone(),
                    claim: active.claim,
                    volume: recall.volume,
                };
                control
                    .catalog
                    .require_recalled_drive(&control.serial, control.route, &owner)
                    .await
                    .map_err(catalog)?;
                let drive = TapeDrive::new(&active.device);
                if !drive.test_unit_ready()? {
                    let next = RecallPhase::Threading {
                        plan: plan.clone(),
                        changer: *changer,
                    };
                    if matches!(recall.phase, RecallPhase::Moved { .. })
                        && control
                            .catalog
                            .advance_drive_recall(
                                &control.serial,
                                control.route,
                                active.claim,
                                &recall,
                                &next,
                            )
                            .await
                            .map_err(catalog)?
                    {
                        reservation::verify_holder(&active.device, active.claim.reservation())?;
                        let started = Instant::now();
                        drive.set_threaded_once(true)?;
                        log::info!(
                            "冷召回 LOAD 完成 operation={} drive={} barcode={} load_us={}",
                            recall.id,
                            self.drive,
                            recall.barcode,
                            started.elapsed().as_micros(),
                        );
                    }
                    // A subsequent pass proves readiness and identity. If LOAD returned
                    // an error, the original threading intent is kept.
                    return Ok(());
                }
                let label = read_label_only(&active.device)?;
                if label.volume_uuid != recall.volume {
                    return Err(unavailable("实际 LTFS 卷身份与原冷读不符"));
                }
                self.reader(active, permit)
                    .check_recalled_volume(&owner, &recall.barcode, &label)
                    .await?;
                if !permit.allows(active.claim.round, Phase::Serving) {
                    return Err(unavailable("装带核验后驱动器许可已失效"));
                }
                control
                    .catalog
                    .publish_recalled_drive(&control.serial, control.route, &owner)
                    .await
                    .map_err(catalog)?;
                active.owner = Some(owner);
                active.recalled_at = Some(Instant::now());
                active.recalled_label =
                    super::media_read::MountedReadLabel::witnessed(label, &active.device);
            }
            _ => {}
        }
        Ok(())
    }

    fn run(self, open: Arc<OpenDrive>, requests: mpsc::Receiver<ExecRequest>) {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let stop_probe = Arc::new(AtomicBool::new(false));
        let probe = std::thread::spawn({
            let stop = stop_probe.clone();
            let open = open.clone();
            let events = self.events.clone();
            move || {
                while !stop.load(Ordering::Acquire) {
                    let eligible = open().is_ok();
                    if events
                        .send(NodeInput::Exec(ExecEvent::Capability {
                            drives: usize::from(eligible),
                            eligible,
                        }))
                        .is_err()
                    {
                        break;
                    }
                    std::thread::park_timeout(Duration::from_millis(100));
                }
            }
        });
        let mut permission: Option<Arc<Permission>> = None;
        let mut active: Option<ActiveDrive> = None;
        let mut shutdown = None;
        let mut deferred = None;
        let mut stopped_writer = None;
        let mut last_spool_sweep = Instant::now();
        let mut node_cursor = None;
        let mut last_release_check = Instant::now();
        let mut spools = super::drive_upload_spool::SpoolSweep::default();
        loop {
            if last_release_check.elapsed() >= Duration::from_secs(1)
                && active
                    .as_ref()
                    .is_none_or(|drive| !drive.reclaim_borrowed())
            {
                last_release_check = Instant::now();
                let held = active
                    .as_ref()
                    .zip(permission.as_deref())
                    .filter(|(a, _)| !a.reclaim_borrowed())
                    .and_then(|(a, permit)| {
                        permit
                            .allows(a.claim.round, Phase::Serving)
                            .then_some((a.claim, &a.device as &dyn ScsiTransport))
                    });
                match runtime.block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        super::device_handoff::poll_release(
                            &self.control,
                            &self.drive,
                            held,
                            open.as_ref(),
                        ),
                    )
                    .await
                }) {
                    Ok(Ok(true)) => {
                        if let Some((a, permit)) = active.take().zip(permission.as_deref()) {
                            permit.close(a.claim.round);
                            self.event(ExecEvent::Lost {
                                round: a.claim.round,
                                reason: "驱动器已确认交还".into(),
                            });
                        }
                    }
                    Ok(Err(error)) => log::debug!("驱动器 {} 交还等待核验：{error}", self.drive),
                    _ => {}
                }
            }
            let incoming = deferred
                .take()
                .map(Ok)
                .unwrap_or_else(|| requests.recv_timeout(Duration::from_millis(250)));
            let request = match incoming {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let (Some(drive), Some(permit)) = (active.as_mut(), permission.as_deref())
                        && !drive.reclaim_borrowed()
                        && permit.allows(drive.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.recall(drive, permit))
                    {
                        if reservation::ownership_lost(&error) {
                            let round = drive.claim.round;
                            permit.close(round);
                            active = None;
                            self.event(ExecEvent::Lost {
                                round,
                                reason: error.to_string(),
                            });
                            continue;
                        }
                        log::debug!("驱动器 {} 冷读检查未完成：{error}", self.drive);
                    }
                    if self.writable && last_spool_sweep.elapsed() >= Duration::from_secs(1) {
                        last_spool_sweep = Instant::now();
                        let queued = runtime.block_on(async {
                            tokio::time::timeout(
                                Duration::from_millis(200),
                                spools.scan(
                                    &self.control.catalog,
                                    self.control.route,
                                    self.files.spool_dir(),
                                ),
                            )
                            .await
                            .ok()
                            .flatten()
                        });
                        if let Some(((drive, permit), queued)) =
                            active.as_mut().zip(permission.as_deref()).zip(queued)
                            && !drive.reclaim_borrowed()
                            && permit.allows(drive.claim.round, Phase::Serving)
                        {
                            let round = drive.claim.round;
                            match runtime.block_on(self.resume_deferred(drive, permit, queued)) {
                                Ok(()) => {}
                                Err(ReadError::Lost(reason)) => {
                                    active = None;
                                    permit.close(round);
                                    self.event(ExecEvent::Lost { round, reason });
                                }
                                Err(error) => {
                                    log::debug!("驱动器 {} 延后写入：{error}", self.drive)
                                }
                            }
                        }
                        if let Some((drive, permit)) = active.as_mut().zip(permission.as_deref())
                            && !drive.reclaim_borrowed()
                            && permit.allows(drive.claim.round, Phase::Serving)
                        {
                            let round = drive.claim.round;
                            match runtime.block_on(self.advance_node(
                                drive,
                                permit,
                                &mut node_cursor,
                            )) {
                                Err(ReadError::Lost(reason)) => {
                                    active = None;
                                    permit.close(round);
                                    self.event(ExecEvent::Lost { round, reason });
                                }
                                Err(error) => {
                                    log::debug!("驱动器 {} 节点任务等待：{error}", self.drive)
                                }
                                Ok(()) => {}
                            }
                        }
                    }
                    if let Some((drive, permit)) = active.as_mut().zip(permission.as_deref())
                        && !drive.reclaim_borrowed()
                        && permit.allows(drive.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.poll_tape(drive, permit))
                    {
                        log::debug!("驱动器 {} 磁带监控待核验：{error}", self.drive);
                    }
                    continue;
                }
            };
            match request {
                ExecRequest::AttachPermission { permission: permit } if permission.is_none() => {
                    self.files.set_permission(permit.clone());
                    permission = Some(permit);
                }
                ExecRequest::Takeover { round } => {
                    if active.as_ref().is_some_and(|a| a.claim.round >= round) {
                        continue;
                    }
                    active = None;
                    node_cursor = None;
                    let result = permission
                        .as_ref()
                        .ok_or_else(|| unavailable("驱动器缺少执行许可"))
                        .and_then(|permit| {
                            runtime.block_on(self.fence(round, permit, open.as_ref()))
                        });
                    match result {
                        Ok(drive) => {
                            active = Some(drive);
                            self.event(ExecEvent::Fenced { round });
                        }
                        Err(error) => {
                            if let Some(permit) = permission.as_ref() {
                                permit.close(round);
                            }
                            self.event(ExecEvent::FenceFailed {
                                round,
                                reason: error.to_string(),
                            });
                        }
                    }
                }
                ExecRequest::Recover { round } => {
                    let Some(drive) = active
                        .as_mut()
                        .filter(|a| a.claim.round == round && a.owner.is_none())
                    else {
                        continue;
                    };
                    let Some(permit) = permission.as_deref() else {
                        continue;
                    };
                    match runtime.block_on(self.recover(drive, permit)) {
                        Ok(recovered) => {
                            let (owner, summary) = recovered.serving();
                            drive.owner = owner;
                            self.event(ExecEvent::Serving {
                                round,
                                summary: summary.into(),
                            });
                        }
                        Err(error) => {
                            active = None;
                            permit.close(round);
                            self.event(ExecEvent::Lost {
                                round,
                                reason: error.to_string(),
                            });
                        }
                    }
                }
                ExecRequest::ClaimLoadedWriter {
                    round,
                    volume,
                    reply,
                } => {
                    if !self.writable {
                        let _ = reply.send(Err(ReadError::Failed("驱动器运行于只读模式".into())));
                        continue;
                    }
                    let result = match (active.as_mut(), permission.as_deref()) {
                        (Some(drive), Some(permit)) if !drive.reclaim_borrowed() => runtime
                            .block_on(async {
                                self.refresh_reclaim_owner(drive)
                                    .await
                                    .map_err(|error| ReadError::Busy(error.to_string()))?;
                                self.claim_writer(drive, permit, round, volume).await
                            }),
                        _ => Err(ReadError::Busy("驱动器没有多数派许可".into())),
                    };
                    if let Err(ReadError::Lost(reason)) = &result
                        && let Some(permit) = &permission
                    {
                        active = None;
                        permit.close(round);
                        self.event(ExecEvent::Lost {
                            round,
                            reason: reason.clone(),
                        });
                    }
                    let _ = reply.send(result);
                }
                ExecRequest::BorrowReclaimDrive {
                    parent,
                    epoch,
                    round,
                    reply,
                } => {
                    if !self.writable {
                        let _ = reply.send(Err(ReadError::Failed("只读驱动器不执行回收".into())));
                        continue;
                    }
                    let result = match (active.as_mut(), permission.as_ref()) {
                        (Some(drive), Some(permit))
                            if drive.claim.round == round && !drive.reclaim_borrowed() =>
                        {
                            runtime.block_on(self.borrow_reclaim_drive(
                                drive,
                                permit,
                                open.as_ref(),
                                &parent,
                                epoch,
                            ))
                        }
                        _ => Err(ReadError::Busy("回收驱动器当前不可出借".into())),
                    };
                    let _ = reply.send(result);
                }
                ExecRequest::WriteLoadedDrive {
                    round,
                    epoch,
                    intent,
                    file,
                    reply,
                } => {
                    if !self.writable {
                        let _ = reply.send(Err(ReadError::Failed("驱动器运行于只读模式".into())));
                        continue;
                    }
                    let Some((drive, permit)) =
                        active
                            .as_mut()
                            .zip(permission.as_deref())
                            .filter(|(drive, permit)| {
                                !drive.reclaim_borrowed()
                                    && drive.claim.round == round
                                    && permit.allows(round, Phase::Serving)
                            })
                    else {
                        let result = match stopped_writer {
                            Some((old_round, old_epoch, volume))
                                if (old_round, old_epoch) == (round, epoch) =>
                            {
                                self.defer_upload(&intent, volume)
                            }
                            _ => ReadError::Busy("写驱的目标或许可已改变".into()),
                        };
                        let _ = reply.send(Err(result));
                        continue;
                    };
                    if drive.writer != Some(epoch) {
                        let result = drive
                            .yielded
                            .filter(|(prior, _)| *prior == epoch)
                            .map_or_else(
                                || ReadError::Busy("写驱的目标或许可已改变".into()),
                                |(_, volume)| self.defer_upload(&intent, volume),
                            );
                        let _ = reply.send(Err(result));
                        continue;
                    }
                    use super::executor::write_queue::{QueuedWrite, collect_for};
                    let writes = collect_for(
                        QueuedWrite {
                            request: *intent,
                            file,
                            reply,
                        },
                        &requests,
                        &mut deferred,
                        self.files.policy(),
                        (round, epoch),
                    );
                    let binding = drive
                        .owner
                        .as_ref()
                        .map(|owner| (round, epoch, owner.volume));
                    if let Some(reason) = runtime.block_on(self.write_loaded(drive, permit, writes))
                    {
                        stopped_writer = binding;
                        permit.close(round);
                        active = None;
                        self.event(ExecEvent::Lost { round, reason });
                    }
                }
                ExecRequest::FdbStreamLoaded {
                    target,
                    owner,
                    request,
                    prepared,
                    output,
                } => {
                    let result = (|| {
                        output
                            .check_live()
                            .map_err(|error| ReadError::Failed(error.to_string()))?;
                        let (round, volume) = owner;
                        let drive =
                            runtime.block_on(self.read_drive(active.as_mut(), round, volume))?;
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        let expected = drive.owner.clone().expect("verified owner");
                        let mut saved = drive.read_session.take();
                        let label = drive.recalled_label.take();
                        let result = runtime.block_on(async {
                            let tracked =
                                super::executor::monitor::Tracked::new(&drive.device, "read");
                            let result = self
                                .reader_on(&tracked, drive.claim, permit)
                                .stream_loaded_with_session(
                                    &target,
                                    &expected,
                                    self.files.spool_dir(),
                                    (&mut saved, label),
                                    (request, &output),
                                    prepared.map(|value| *value),
                                )
                                .await;
                            self.note_catalog_read(
                                &expected,
                                permit,
                                &tracked,
                                matches!(result, Ok(true)),
                            )
                            .await;
                            result
                        });
                        drive.read_session = saved;
                        result.map_err(|error| match error {
                            TapeError::Io(ref e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                                ReadError::Failed(error.to_string())
                            }
                            TapeError::ReadIntegrity(_) => ReadError::Failed(error.to_string()),
                            TapeError::LocalCapacity { .. } | TapeError::LocalSpace { .. } => {
                                ReadError::Busy(error.to_string())
                            }
                            _ => ReadError::Lost(error.to_string()),
                        })
                    })();
                    if let Err(ReadError::Lost(reason)) = &result
                        && let Some(drive) = active.take()
                    {
                        let round = drive.claim.round;
                        if let Some(permit) = permission.as_ref() {
                            permit.close(round);
                        }
                        self.event(ExecEvent::Lost {
                            round,
                            reason: reason.clone(),
                        });
                    }
                    match result {
                        Ok(true) => {}
                        Ok(false) => output.complete(Ok(None)),
                        Err(error) => output.complete(Err(error)),
                    }
                }
                ExecRequest::ReadLoadedDrive {
                    round,
                    volume,
                    target,
                    reply,
                } => {
                    let result = (|| {
                        let drive =
                            runtime.block_on(self.read_drive(active.as_mut(), round, volume))?;
                        let owner = drive.owner.clone().expect("verified owner");
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        let mut saved = drive.read_session.take();
                        let label = drive.recalled_label.take();
                        let result = runtime.block_on(async {
                            let tracked =
                                super::executor::monitor::Tracked::new(&drive.device, "read");
                            let reader = self.reader_on(&tracked, drive.claim, permit);
                            let spool = self.files.spool_dir();
                            let result = match &target {
                                LoadedRead::File { path, pool, object } => {
                                    reader
                                        .read_loaded_with_session(
                                            &owner,
                                            path.as_bytes(),
                                            *pool,
                                            spool,
                                            (&mut saved, label),
                                            *object,
                                        )
                                        .await
                                }
                                LoadedRead::Replica(selection) => {
                                    reader.read_loaded_replica(&owner, selection, spool).await
                                }
                            };
                            self.note_catalog_read(
                                &owner,
                                permit,
                                &tracked,
                                matches!(result, Ok(Some(_))),
                            )
                            .await;
                            result
                        });
                        drive.read_session = saved;
                        result
                            .map_err(|error| match error {
                                TapeError::LocalCapacity { .. } | TapeError::LocalSpace { .. } => {
                                    ReadError::Busy(error.to_string())
                                }
                                TapeError::ReadIntegrity(_) => ReadError::Failed(error.to_string()),
                                error => ReadError::Lost(error.to_string()),
                            })?
                            .ok_or_else(|| ReadError::Failed("FDB 文件在读带前消失".into()))
                    })();
                    if let Err(ReadError::Lost(reason)) = &result {
                        active = None;
                        if let Some(permit) = permission.as_ref() {
                            permit.close(round);
                        }
                        self.event(ExecEvent::Lost {
                            round,
                            reason: reason.clone(),
                        });
                    }
                    let _ = reply.send(result);
                }
                ExecRequest::Stop { round, .. } => {
                    if active
                        .as_ref()
                        .is_some_and(|a| round.is_none_or(|r| r == a.claim.round))
                        && let (Some(permit), Some(drive)) = (&permission, active.take())
                    {
                        if let Some((epoch, volume)) = drive
                            .writer
                            .zip(drive.owner.map(|o| o.volume))
                            .or(drive.yielded)
                        {
                            stopped_writer = Some((drive.claim.round, epoch, volume));
                        }
                        permit.close(drive.claim.round);
                    }
                }
                ExecRequest::Shutdown { done } => {
                    shutdown = done;
                    break;
                }
                _ => {}
            }
        }
        if let (Some(permit), Some(drive)) = (&permission, active.take()) {
            permit.close(drive.claim.round);
        }
        stop_probe.store(true, Ordering::Release);
        probe.thread().unpark();
        let _ = probe.join();
        if let Some(done) = shutdown {
            let _ = done.send(());
        }
    }
}

pub(super) use crate::tape::recall_density;

#[test]
fn recovery_summary_never_infers_an_empty_drive_from_a_missing_owner() {
    let (owner, summary) = DriveRecovery::pending_move(false, true).serving();
    assert!(owner.is_none());
    assert!(summary.contains("仍有介质"));
    for (empty, mounted) in [(true, true), (true, false), (false, false)] {
        assert!(
            DriveRecovery::pending_move(empty, mounted)
                .serving()
                .1
                .contains("待核对")
        );
    }
    assert_eq!(DriveRecovery::Empty.serving().1, "已核验空驱动器");
    let owner = DriveReadOwner {
        drive: "SIMDRV0000".into(),
        claim: DeviceClaim { node: 1, round: 7 },
        volume: uuid::Uuid::new_v4(),
    };
    let (owner, summary) = DriveRecovery::Volume(owner).serving();
    assert!(owner.is_some());
    assert_eq!(summary, "已装卷核验完成");
}

#[test]
fn recovery_probe_stops_on_reset_even_when_ready_on_the_next_call() {
    use crate::scsi::{
        cdb::opcode,
        sim::{Fault, FaultAction, SimCartridge, SimLibrary},
    };
    let sim = SimLibrary::new(1, 1, 1);
    sim.insert_cartridge(SimCartridge::blank("RST01L8", 1 << 20), 0)
        .unwrap();
    sim.load_into_drive("RST01L8", 0).unwrap();
    let drive = sim.drive(0);
    for (asc, ascq) in [(0x29, 0), (0x29, 2), (0x2a, 3)] {
        drive.inject(Fault {
            opcode: opcode::TEST_UNIT_READY,
            after: 0,
            remaining: 1,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc,
                ascq,
            },
        });
        let before = drive.command_log().len();
        assert!(reservation::ownership_lost(&no_medium(&drive).unwrap_err()));
        assert_eq!(drive.command_log().len(), before + 1);
        assert!(!no_medium(&drive).unwrap());
    }
    for (asc, ascq) in [(0x28, 0), (0x2a, 1)] {
        drive.inject(Fault {
            opcode: opcode::TEST_UNIT_READY,
            after: 0,
            remaining: 1,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc,
                ascq,
            },
        });
        let before = drive.command_log().len();
        assert!(!no_medium(&drive).unwrap());
        assert_eq!(drive.command_log().len(), before + 2);
    }
    drive.inject(Fault {
        opcode: opcode::LOCATE_16,
        after: 0,
        remaining: 1,
        action: FaultAction::CheckCondition {
            sense_key: 6,
            asc: 0x29,
            ascq: 0,
        },
    });
    let checked = super::executor::operation_guard::Guard::new(&drive, || Ok(()));
    let before = drive.command_log().len();
    let err = read_label_only(&checked).unwrap_err();
    assert!(reservation::ownership_lost(&err), "{err}");
    assert!(checked.verify_proof().is_err());
    assert_eq!(&drive.command_log()[before..], &[opcode::LOCATE_16]);
}

fn no_medium(device: &dyn ScsiTransport) -> Result<bool> {
    // A reset invalidates this acquisition even when the next TUR succeeds.
    let tape = TapeDrive::new(device);
    match crate::scsi::transport::retry_unit_attention_if(
        "驱动器介质探测",
        |error| {
            super::executor::operation_guard::confirmed_response(
                &crate::scsi::cdb::test_unit_ready(),
                error,
            )
        },
        || tape.test_unit_ready_once(),
    ) {
        Err(TapeError::ScsiCommand {
            sense_key: 2,
            asc: 0x3a,
            ascq: 0,
            ..
        }) => Ok(true),
        Err(TapeError::ScsiCommand { sense_key: 2, .. }) | Ok(_) => Ok(false),
        Err(error) => Err(error),
    }
}

fn observed_media_unthreaded(tape: &TapeDrive<'_>) -> Result<bool> {
    match tape.test_unit_ready_once() {
        // IBM LTO reports 04/02 with a cartridge parked for the robot.
        // Callers use this to settle an issued UNLOAD. A MOVE also requires
        // the changer to verify the original cartridge identity and Access.
        Err(TapeError::ScsiCommand {
            sense_key: 2,
            asc: 0x04,
            ascq: 0x02,
            ..
        })
        | Err(TapeError::ScsiCommand {
            sense_key: 2,
            asc: 0x3a,
            ascq: 0,
            ..
        }) => Ok(true),
        Err(TapeError::ScsiCommand { sense_key: 2, .. }) | Ok(()) => Ok(false),
        Err(error) => Err(error),
    }
}
