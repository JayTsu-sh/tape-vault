//! 单台驱动器的执行器、接管和 I/O 调度。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Result, TapeError};
use crate::ltfs::volume::{VolumeSession, read_label_only};
use crate::managed_catalog::{
    DeviceClaim, DriveMoveRecovery, DriveReadOwner, ONBOARD_CHECK_WINDOW, RecallMount, RecallPhase,
};
use crate::scsi::reservation::{self, FenceOutcome};
use crate::scsi::transport::{ScsiTransport, retry_unit_attention};
use crate::tape::commands::TapeDrive;

use super::executor::{DeviceCatalog, ExecEvent, ExecRequest, LoadedRead, ReadError, read_queue};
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
#[cfg(feature = "fdb")]
mod write_qualification;
use mount::{SuspendedMount, verify_identity};
mod move_source;
mod nodes;
#[cfg(test)]
pub(crate) mod offline_return;
pub(super) mod probe;
mod reclaim;
pub use reclaim::BorrowedReclaimDrive;
pub use reclaim::spawn_local_reclaim;
mod renames;
mod unassign;
mod validate;

#[cfg(feature = "fdb")]
mod checkpoint_read;
mod writing;
#[cfg(all(test, feature = "fdb"))]
pub(crate) use writing::{
    AfterDp, AutomaticPaged, HomeReturnCase, IncrementalHome, ReadHopFixture,
    fixture_incremental_gap, fixture_paged_worker_cohort,
};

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

/// Check the actor mailbox immediately before optional work. Leave the
/// first arrival in the existing slot for the next dispatch turn.
fn background_queue_idle(
    requests: &mpsc::Receiver<ExecRequest>,
    deferred: &mut Option<ExecRequest>,
) -> bool {
    if deferred.is_some() {
        return false;
    }
    match requests.try_recv() {
        Ok(request) => {
            *deferred = Some(request);
            false
        }
        Err(mpsc::TryRecvError::Empty) => true,
        Err(mpsc::TryRecvError::Disconnected) => false,
    }
}

const RELEASE_POLL_TIMEOUT: Duration = Duration::from_secs(2);

/// 已配置驱动器的请求入口和运行状态。
#[derive(Clone)]
pub struct DriveHandle {
    pub(super) library: String,
    pub(super) drive: String,
    pub(super) context: Arc<RuntimeContext>,
    pub(super) read_control: Option<DeviceCatalog>,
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
    let (runtime, reader, _) =
        spawn_drive_actor_with_handle(control, drive, node, files, events, options, open)?;
    Ok((runtime, reader))
}

/// 同 [`spawn_drive_actor`]，额外返回执行器线程句柄，供失败回滚时先停机并 `join` 再释放设备锁。
pub fn spawn_drive_actor_with_handle(
    control: DeviceCatalog,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
    options: DriveActorOptions,
    open: impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<(LibraryRuntime, DriveHandle, std::thread::JoinHandle<()>)> {
    spawn_drive_actor_with_probe(control, drive, node, files, events, options, (None, open))
}

pub(super) fn spawn_drive_actor_with_probe(
    control: DeviceCatalog,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
    options: DriveActorOptions,
    (periodic, open): (
        Option<super::discovery::PeriodicDriveProbe>,
        impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
    ),
) -> Result<(LibraryRuntime, DriveHandle, std::thread::JoinHandle<()>)> {
    let scope = scope(&control.serial, &drive)?;
    let scoped = scoped_sender(scope.clone(), events)?;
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
        read_control: Some(control.clone()),
    };
    let runtime = LibraryRuntime {
        id: scope.clone(),
        group: scope,
        drives: 1,
        directory_file: None,
        exec,
        status: context.status.clone(),
    };
    let (ready, initialized) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("ltfsd-drive-{drive}"))
        // The device worker polls nested catalog and media futures directly.
        // Keep a bounded, explicit stack budget for those execution frames.
        .stack_size(8 * 1024 * 1024)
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
            .run_with_probe(
                Arc::new(open),
                periodic,
                requests,
                ready,
                #[cfg(test)]
                None,
            )
        })?;
    super::multilib::wait_actor_ready(initialized, handle).map(|handle| (runtime, reader, handle))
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

impl ActiveDrive {
    fn ordinary_io_blocked(&self) -> bool {
        #[cfg(feature = "fdb")]
        if self.range_resume.is_some() {
            return true;
        }
        self.reclaim_borrowed()
    }

    fn finish_catalog_read(
        &mut self,
        saved: Option<super::media_read::ReadSession>,
        start: Option<u64>,
        route: crate::managed_catalog::ActiveLibraryRoute,
        success: bool,
    ) {
        if let Some(writer) = self.session.as_mut()
            && writer.confirmed_eod().is_some()
            && (!success
                || !saved
                    .as_ref()
                    .is_some_and(|read| read.retain_append(writer, &self.device, start, route)))
        {
            self.session = None;
        }
        self.read_session = saved;
    }

    #[cfg(feature = "fdb")]
    fn finish_checkpoint_read(
        &mut self,
        route: crate::managed_catalog::ActiveLibraryRoute,
        observed_epoch: Option<u64>,
        success: bool,
    ) {
        if self
            .checkpoint_read_session
            .as_mut()
            .is_some_and(|session| {
                !success
                    || !self.read_session.as_ref().is_some_and(|read| {
                        session.finish_read(&self.device, read, route, observed_epoch)
                    })
            })
        {
            self.checkpoint_read_session = None;
        }
    }
}

struct ActiveDrive {
    #[cfg(all(test, feature = "fdb"))]
    before_unload_capture: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(all(test, feature = "fdb"))]
    before_unload_dispatch: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(all(test, feature = "fdb"))]
    lost_unload_admission_reply:
        Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
    #[cfg(all(test, feature = "fdb"))]
    before_unload_receipt: Option<tokio::sync::oneshot::Sender<()>>,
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
    #[cfg(feature = "fdb")]
    deferred_session: Option<Box<crate::ltfs::volume::DeferredVolumeSession>>,
    #[cfg(feature = "fdb")]
    pending_deferred_volume: Option<uuid::Uuid>,
    #[cfg(feature = "fdb")]
    checkpoint_read_session: Option<checkpoint_read::CheckpointReadSession>,
    // Shared physical records require qualification of terminal maintenance
    // and SG recovery in addition to the normal deferred execution guard.
    #[cfg(feature = "fdb")]
    shared_records_qualified: bool,
    #[cfg(feature = "fdb")]
    paged_continuation_qualified: bool,
    #[cfg(feature = "fdb")]
    paged_route_advertised: bool,
    #[cfg(feature = "fdb")]
    write_qualification: Option<write_qualification::WriteQualificationScope>,
    #[cfg(feature = "fdb")]
    range_predecessor: Option<reservation::ReservationKey>,
    #[cfg(feature = "fdb")]
    range_resume: Option<crate::managed_catalog::RangeResumeTarget>,
    read_session: Option<super::media_read::ReadSession>,
    recalled_label: Option<super::media_read::MountedReadLabel>,
    yielded: Option<(u64, uuid::Uuid)>,
    recalled_at: Option<Instant>,
    move_command: Option<(uuid::Uuid, uuid::Uuid)>,
    // This drive instance is scoped to one claim. The aborted command may
    // only reset its original FDB intent, never authorize device dispatch.
    #[cfg(feature = "fdb")]
    unsent_home: Option<(uuid::Uuid, uuid::Uuid)>,
    rejected_unload: Option<(uuid::Uuid, uuid::Uuid, Vec<u8>)>,
    refused_unload: Option<(uuid::Uuid, uuid::Uuid)>,
    validation_command: Option<(uuid::Uuid, uuid::Uuid)>,
    validation_proof: Option<(uuid::Uuid, validate::ValidationProof)>,
    assign_command: Option<(uuid::Uuid, crate::managed_catalog::AssignPhase, uuid::Uuid)>,
    reclaim_due: Instant,
    reclaim_loan: Option<Arc<AtomicBool>>,
    tape_poll: monitor::TapePoll,
    onboarding_confirmed: bool,
    onboard_proof: Option<uuid::Uuid>,
}

pub(super) fn catalog(error: crate::managed_catalog::CatalogError) -> TapeError {
    if matches!(
        error.domain(),
        crate::managed_catalog::CatalogError::OnboardPaused
    ) {
        return TapeError::OnboardPaused;
    }
    TapeError::Catalog(error.to_string())
}

pub(super) fn unavailable(reason: impl Into<String>) -> TapeError {
    TapeError::NotReady(reason.into())
}

pub(super) async fn stop_with_quiescence(
    control: &DeviceCatalog,
    serial: &str,
    claim: DeviceClaim,
    device: &GuardedTransport,
    permit: &Permission,
    clean_stop: bool,
) {
    let key = claim.reservation();
    let stopped = clean_stop
        && !permit.device_busy(claim.round)
        && device.commands_confirmed()
        && permit.allows(claim.round, Phase::Serving)
        && reservation::read_handoff_status(device).is_ok_and(|status| {
            status.keys == [key.0]
                && status.holder == Some((key.0, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
        })
        && device.commands_confirmed()
        && permit.allows(claim.round, Phase::Serving);
    permit.close(claim.round);
    if stopped
        && let Ok(Err(error)) = tokio::time::timeout(
            Duration::from_millis(500),
            control
                .catalog
                .record_quiesced_device(&control.serial, control.route, serial, claim),
        )
        .await
    {
        log::debug!("设备 {serial} 停机证明未写入：{error}");
    }
}

#[test]
fn guard_read_fault_does_not_prove_supersession() {
    let library = crate::scsi::onboarding_test_fixture::SimLibrary::new(1, 1, 1);
    let io = library.drive_as(0, 1);
    let guard = super::executor::operation_guard::Guard::new(&io, || {
        Err(TapeError::NotReady("PR IN failed".into()))
    });
    let error = TapeDrive::new(&guard)
        .restore_variable_blocks()
        .unwrap_err();
    assert!(matches!(error, TapeError::OwnershipLost { .. }));
    assert!(guard.commands_resolved(), "前置核验失败时未发出原设备命令");
    assert!(!is_superseded_round_error(&error, true));
    assert!(is_superseded_round_error(&error, false));
}

fn is_superseded_round_error(error: &TapeError, current_recovery: bool) -> bool {
    match error {
        // The guard also latches a transient PR IN error. During recovery,
        // a live local permit and the FDB claim check allow reporting it.
        TapeError::OwnershipLost { .. } => !current_recovery,
        TapeError::Catalog(msg) => {
            msg.contains("已由新的执行轮次接管") || msg.contains("OwnerFenced")
        }
        _ => false,
    }
}

fn verify_onboard_holder(
    device: &GuardedTransport,
    claim: DeviceClaim,
    permit: &Permission,
) -> Result<bool> {
    let has_window = || {
        permit
            .deadline(claim.round, Phase::Serving)
            .is_some_and(|deadline| {
                deadline.saturating_duration_since(Instant::now()) >= ONBOARD_CHECK_WINDOW
            })
    };
    if !permit.allows(claim.round, Phase::Serving) {
        return Ok(false);
    }
    reservation::verify_initial_online_holder(device, claim.reservation(), device.fence_nexus)?;
    // PR verification may span a renewal of this same continuously valid round.
    Ok(has_window())
}

impl Worker {
    fn event(&self, event: ExecEvent) {
        let _ = self.events.send(NodeInput::Exec(event));
    }

    async fn check_onboard_device(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<()> {
        if active.onboarding_confirmed {
            return Ok(());
        }
        let serial = &self.control.serial;
        let catalog = &self.control.catalog;
        let Ok(Ok((pending, check))) = tokio::time::timeout(
            Duration::from_millis(250),
            catalog.current_onboard_check(serial),
        )
        .await
        else {
            return Ok(());
        };
        active.onboarding_confirmed = !pending;
        let Some(check) = check else {
            return Ok(());
        };
        match verify_onboard_holder(&active.device, active.claim, permit) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => {
                if reservation::ownership_lost(&error) {
                    permit.close(active.claim.round);
                }
                self.clear_onboard_proof(active).await;
                active.onboard_proof = None;
                return Err(error);
            }
        }
        if active.onboard_proof != Some(check.id)
            && let Ok(Ok(true)) = tokio::time::timeout(
                Duration::from_millis(250),
                catalog.publish_onboard_drive_proof(serial, &self.drive, active.claim, check),
            )
            .await
        {
            active.onboard_proof = Some(check.id);
        }
        Ok(())
    }

    async fn clear_onboard_proof(&self, drive: &ActiveDrive) {
        #[cfg(feature = "fdb")]
        if drive.paged_route_advertised
            && let (Some(epoch), Some(owner)) = (drive.writer, drive.owner.as_ref())
        {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                self.control.catalog.clear_qualified_paged_route(
                    &self.control.serial,
                    self.control.route,
                    epoch,
                    owner.volume,
                ),
            )
            .await;
        }
        if !drive.onboarding_confirmed {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                self.control.catalog.clear_onboard_proof(
                    &self.control.serial,
                    &self.drive,
                    drive.claim,
                ),
            )
            .await;
        }
    }

    async fn read_drive<'a>(
        &self,
        active: Option<&'a mut ActiveDrive>,
        round: u64,
        volume: uuid::Uuid,
        release_checked_at: Option<&mut Instant>,
    ) -> std::result::Result<&'a mut ActiveDrive, ReadError> {
        let busy = |error: &dyn std::fmt::Display| ReadError::Busy(error.to_string());
        let admitting = self
            .control
            .catalog
            .drive_ha_admitting(&self.control.serial, self.control.route);
        if let Some(checked_at) = release_checked_at {
            // Successful admission has verified the online handoff state in
            // a fresh transaction. This turn needs no separate device poll.
            let started = Instant::now();
            tokio::time::timeout(RELEASE_POLL_TIMEOUT, admitting)
                .await
                .map_err(|error| busy(&error))?
                .map_err(|error| busy(&error))?;
            *checked_at = started;
            log::debug!("驱动器 {} 读取准入已核对交还状态", self.drive);
        } else {
            admitting.await.map_err(|error| busy(&error))?;
        }
        let drive = active.ok_or_else(|| ReadError::Busy("目标驱动器已停止".into()))?;
        self.refresh_reclaim_owner(drive)
            .await
            .map_err(|error| busy(&error))?;
        if drive.ordinary_io_blocked()
            || drive
                .owner
                .as_ref()
                .is_none_or(|owner| owner.claim.round != round || owner.volume != volume)
        {
            return Err(ReadError::Busy("目标驱动器 owner 已变化".into()));
        }
        let mount = self
            .require_current_mount(drive)
            .await
            .map_err(|error| busy(&error))?;
        #[cfg(feature = "fdb")]
        if let Some(super::media_read::MountedReadLabel::Checkpoint {
            mount: expected,
            owner,
            writer,
            route,
            ..
        }) = &drive.recalled_label
            && (*expected != mount
                || drive.owner.as_ref() != Some(owner)
                || drive.writer != Some(*writer)
                || self.control.route != *route)
        {
            drive.recalled_label = None;
        }
        #[cfg(feature = "fdb")]
        if drive
            .session
            .as_ref()
            .is_some_and(VolumeSession::is_clean_deferred)
        {
            drive.session = None;
        }
        // A catalog read can move the tape. Keep the original FDB debt but
        // invalidate its position-dependent continuous write session.
        #[cfg(feature = "fdb")]
        {
            self.clear_paged_route(drive)
                .await
                .map_err(|error| ReadError::Lost(error.to_string()))?;
            if let Some(session) = drive.deferred_session.take() {
                drive.checkpoint_read_session = checkpoint_read::CheckpointReadSession::begin(
                    session,
                    &drive.device,
                    drive.claim.reservation(),
                );
            }
        }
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
        super::device_handoff::require_onboarding_probe(&self.control, &self.drive).await?;
        let mut device = GuardedTransport::new(open()?, permission.clone(), round);
        let control = &self.control;
        let scope =
            super::device_handoff::reconcile_onboarding_pr(control, &self.drive, &device, claim)
                .await?;
        super::device_handoff::require_onboarding_progress(control, &self.drive).await?;
        let reload =
            super::device_handoff::acquire_with_nexus(control, &self.drive, &device, claim).await?;
        let reload = reload.map(|(operation, nexus)| {
            device.fence_nexus = nexus;
            operation
        });
        #[cfg(feature = "fdb")]
        let mut range_predecessor = None;
        if reload.is_none() {
            // A predecessor may have fenced the LUN and lost its FDB receipt.
            // Verify the exact holder before accepting a successor intent.
            let observed = reservation::read_handoff_status(&device)?;
            let plan = control
                .catalog
                .begin_drive_read_fence_on_target(
                    &control.serial,
                    control.route,
                    &self.drive,
                    claim,
                    &observed,
                    match scope {
                        Some(path) if path.is_bound_to(&device)? => Some(path),
                        _ => None,
                    },
                )
                .await
                .map_err(catalog)?;
            #[cfg(feature = "fdb")]
            let predecessor = match &plan {
                crate::managed_catalog::DeviceFencePlan::Existing(Some(prior))
                    if observed
                        .holder
                        .is_some_and(|(holder, _)| holder == prior.reservation().0) =>
                {
                    Some(prior.reservation())
                }
                _ => None,
            };
            let (outcome, nexus) = super::device_handoff::fence_with_dispatch_nexus(
                control,
                &self.drive,
                &device,
                claim,
                plan,
                &observed,
            )?;
            match outcome {
                FenceOutcome::Fenced { before, .. } => {
                    #[cfg(feature = "fdb")]
                    if let Some(prior) = predecessor
                        && before.holder.is_some_and(|(holder, _)| holder == prior.0)
                        && prior != claim.reservation()
                    {
                        // The exact Known fence path either completed the
                        // original PREEMPT AND ABORT or proved a drained rekey.
                        range_predecessor = Some(prior);
                    }
                    device.fence_nexus = nexus;
                }
                FenceOutcome::Unconfirmed { reason, .. } => return Err(unavailable(reason)),
                _ => return Err(unavailable("驱动器持久预留未确认")),
            }
        }
        let mut active = Self::fenced_drive(claim, reload, device);
        #[cfg(feature = "fdb")]
        {
            active.range_predecessor = range_predecessor;
        }
        Ok(active)
    }

    fn fenced_drive(
        claim: DeviceClaim,
        reload: Option<uuid::Uuid>,
        device: GuardedTransport,
    ) -> ActiveDrive {
        ActiveDrive {
            #[cfg(all(test, feature = "fdb"))]
            before_unload_capture: None,
            #[cfg(all(test, feature = "fdb"))]
            before_unload_dispatch: None,
            #[cfg(all(test, feature = "fdb"))]
            lost_unload_admission_reply: None,
            #[cfg(all(test, feature = "fdb"))]
            before_unload_receipt: None,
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
            #[cfg(feature = "fdb")]
            deferred_session: None,
            #[cfg(feature = "fdb")]
            checkpoint_read_session: None,
            #[cfg(feature = "fdb")]
            pending_deferred_volume: None,
            #[cfg(feature = "fdb")]
            shared_records_qualified: false,
            #[cfg(feature = "fdb")]
            paged_continuation_qualified: false,
            #[cfg(feature = "fdb")]
            paged_route_advertised: false,
            #[cfg(feature = "fdb")]
            write_qualification: None,
            #[cfg(feature = "fdb")]
            range_predecessor: None,
            #[cfg(feature = "fdb")]
            range_resume: None,
            read_session: None,
            recalled_label: None,
            yielded: None,
            recalled_at: None,
            move_command: None,
            refused_unload: None,
            #[cfg(feature = "fdb")]
            unsent_home: None,
            rejected_unload: None,
            assign_command: None,
            reclaim_due: Instant::now(),
            reclaim_loan: None,
            validation_command: None,
            validation_proof: None,
            tape_poll: monitor::TapePoll::new(),
            onboarding_confirmed: false,
            onboard_proof: None,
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
        super::device_handoff::require_onboarding_progress(&self.control, &self.drive).await?;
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
        // PR IN is read-only. Keep the initial isolation evidence until it
        // succeeds so a failed read can be retried in a new fencing round.
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        let fence = control
            .catalog
            .begin_drive_read_recovery(&control.serial, control.route, &self.drive, active.claim)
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
        let not_ready = drive_not_ready(&checked)?;
        let empty = not_ready == Some((0x3a, 0));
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
        if fence.may_retain_unassigned
            && !fence.reclaim
            && recall_mount.is_none()
            && prior_volume.is_none()
            && recovery == DriveMoveRecovery::Normal
        {
            if !matches!(not_ready, None | Some((0x04, 0x02))) {
                return Err(unavailable("无法确认驱动器内的介质状态"));
            }
            checked.verify_proof()?;
            control
                .catalog
                .confirm_unassigned_loaded_drive(
                    &control.serial,
                    control.route,
                    &self.drive,
                    active.claim,
                    mask?,
                )
                .await
                .map_err(catalog)?;
            return Ok(DriveRecovery::LoadedWithoutOwner);
        }
        let label = read_label_only(&checked)?;
        #[cfg(feature = "fdb")]
        let label_handle = active.device.guarded_handle_id();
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
        drop(checked);
        let mut captured = None;
        self.recover_writer(
            active,
            permission,
            &owner,
            recall_mount,
            matches!(recovery, DriveMoveRecovery::Normal).then_some(&mut captured),
        )
        .await?;
        #[cfg(feature = "fdb")]
        if active.range_resume.is_some() {
            // The original unindexed tail has affirmative, fenced durability
            // evidence. Serve only its restricted continuation until resolved.
            verify_identity(&active.device, recall_mount)?;
            reservation::verify_holder_without_ua_retry(
                &active.device,
                active.claim.reservation(),
            )?;
            return Ok(DriveRecovery::Volume(owner));
        }
        let key = active.claim.reservation();
        let check = || {
            verify_identity(&active.device, recall_mount)?;
            reservation::verify_holder_without_ua_retry(&active.device, key)
        };
        let session = active
            .session
            .take()
            .filter(|_| active.writer.is_some() && matches!(recovery, DriveMoveRecovery::Normal));
        let checked = if session.is_some() {
            super::executor::operation_guard::Guard::new_bracketed_read(&active.device, check)
        } else {
            super::executor::operation_guard::Guard::new(&active.device, check)
        };
        let candidate = match session {
            Some(session) => session.begin_append_verification(&checked, key, &label)?,
            None => None,
        };
        let records = match (&candidate, &captured) {
            (Some(candidate), Some(captured)) => candidate.predecessor_records(captured)?,
            _ => None,
        };
        let (index, proof) = self
            .reader_on(&checked, active.claim, permission)
            .verify_loaded_drive(
                &owner,
                &placement.barcode,
                &label,
                self.files.spool_dir(),
                recovery,
                records,
            )
            .await?;
        checked.verify_proof()?;
        if let Some(epoch) = active.writer {
            let session = candidate
                .map(|candidate| {
                    let head = candidate.head();
                    if crate::managed_catalog::ActiveIndexIdentity::from(head) != index {
                        return Err(TapeError::ReadIntegrity("接管恢复的索引与 FDB 不一致"));
                    }
                    candidate.finish(&checked, key, head, &proof)
                })
                .transpose()?;
            checked.verify_proof()?;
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
                .confirm_recovered_writer(
                    &control.serial,
                    control.route,
                    epoch,
                    index,
                    proof.dp_eod,
                )
                .await
                .map_err(catalog)?;
            active.session = session;
        }
        checked.verify_proof()?;
        #[cfg(feature = "fdb")]
        if let Some(epoch) = active.writer {
            drop(checked);
            self.refresh_write_qualification(
                active,
                &owner,
                epoch,
                Some((&label, recall_mount, label_handle)),
            )
            .await?;
        }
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
        // Even an empty offer and an unthreading check issue PR and TUR.
        let _activity = permit.begin_device_activity(active.claim.round)?;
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
                    .verify_unload_source(
                        active,
                        permit,
                        eviction.volume,
                        eviction.writer_epoch,
                        mount,
                    )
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
                    if let Err(error) = reservation::verify_holder_without_ua_retry(
                        &active.device,
                        active.claim.reservation(),
                    )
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
                        .record_recall_unload_good(
                            &control.serial,
                            control.route,
                            active.claim,
                            &intent,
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

    #[cfg(test)]
    fn run(
        self,
        open: Arc<OpenDrive>,
        requests: mpsc::Receiver<ExecRequest>,
        ready: mpsc::Sender<std::io::Result<()>>,
        #[cfg(test)] initial: Option<(Arc<Permission>, ActiveDrive)>,
    ) {
        self.run_with_probe(open, None, requests, ready, initial)
    }

    fn run_with_probe(
        self,
        open: Arc<OpenDrive>,
        mut periodic: Option<super::discovery::PeriodicDriveProbe>,
        requests: mpsc::Receiver<ExecRequest>,
        ready: mpsc::Sender<std::io::Result<()>>,
        #[cfg(test)] initial: Option<(Arc<Permission>, ActiveDrive)>,
    ) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let schedule = Arc::new(probe::Schedule::default());
        let probe =
            super::multilib::DeviceProbe::spawn(format!("ltfsd-drive-probe-{}", self.drive), {
                let open = open.clone();
                let events = self.events.clone();
                let schedule = schedule.clone();
                let control = self.control.clone();
                let drive = self.drive.clone();
                let node = self.node;
                move |stop| {
                    let allowed = move || {
                        if !futures_executor::block_on(control.catalog.drive_path_write_eligible(
                            &control.serial,
                            control.route,
                            &drive,
                            node,
                        ))
                        .map_err(catalog)?
                        {
                            return Err(unavailable("驱动器或当前节点路径处于写入故障隔离状态"));
                        }
                        Ok(())
                    };
                    let eligible_open = move |busy| match periodic.as_mut() {
                        Some(probe) => probe(busy),
                        None => open().map(|_| super::discovery::DriveProbeKind::Full),
                    };
                    schedule.run(&stop, allowed, eligible_open, &events)
                }
            });
        let probe = match probe {
            Ok(probe) => probe,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        let mut permission: Option<Arc<Permission>> = None;
        let mut active: Option<ActiveDrive> = None;
        #[cfg(test)]
        if let Some((permit, drive)) = initial {
            self.files.set_permission(permit.clone());
            permission = Some(permit);
            active = Some(drive);
        }
        let mut shutdown = None;
        let mut deferred = None;
        #[cfg(feature = "fdb")]
        let mut adaptive = super::executor::write_queue::AdaptiveQueue::default();
        let mut pending_reads = std::collections::VecDeque::new();
        let mut read_overflow = std::collections::VecDeque::new();
        let mut stopped_writer = None;
        let mut last_spool_sweep = Instant::now();
        #[cfg(feature = "fdb")]
        let mut last_ip_maintenance = Instant::now();
        #[cfg(feature = "fdb")]
        let mut quiet_since = None;
        let mut node_cursor = None;
        let mut last_release_check = Instant::now();
        let mut poll_after_read = false;
        let mut spools = super::drive_upload_spool::SpoolSweep::default();
        loop {
            let release_due = last_release_check.elapsed() >= Duration::from_secs(1)
                && active
                    .as_ref()
                    .is_none_or(|drive| !drive.ordinary_io_blocked());
            let read_checks_release = release_due
                && !poll_after_read
                && deferred.is_none()
                && active
                    .as_ref()
                    .zip(permission.as_deref())
                    .is_some_and(|(drive, permit)| {
                        drive.writer.is_none()
                            && permit.allows(drive.claim.round, Phase::Serving)
                            && drive.owner.as_ref().zip(pending_reads.front()).is_some_and(
                                |(owner, request)| read_queue::is_live_whole_read(request, owner),
                            )
                    });
            // Cancellation or failed admission leaves the poll due. The next
            // turn then runs the device poll before another queued request.
            poll_after_read = read_checks_release;
            if release_due && !read_checks_release {
                last_release_check = Instant::now();
                #[cfg(feature = "fdb")]
                if let Some((drive, permit)) = active.as_mut().zip(permission.as_deref())
                    && let Some(owner) = drive.owner.as_ref()
                    && drive.writer.is_some()
                    && permit.allows(drive.claim.round, Phase::Serving)
                    && runtime
                        .block_on(self.control.catalog.release_media_needs_checkpoint(
                            &self.control.serial,
                            self.control.route,
                            owner,
                        ))
                        .unwrap_or(false)
                    && let Err(error) = runtime.block_on(Box::pin(
                        self.checkpoint_ip_maintenance_if_due(drive, permit, true, || true),
                    ))
                {
                    if reservation::ownership_lost(&error) {
                        let round = drive.claim.round;
                        permit.close(round);
                        runtime.block_on(self.clear_onboard_proof(drive));
                        active = None;
                        self.event(ExecEvent::Lost {
                            round,
                            reason: error.to_string(),
                        });
                    } else {
                        log::debug!("驱动器 {} 交还前 IP 检查点等待：{error}", self.drive);
                    }
                    continue;
                }
                let held = active
                    .as_ref()
                    .zip(permission.as_deref())
                    .filter(|(a, _)| !a.ordinary_io_blocked())
                    .and_then(|(a, permit)| {
                        permit
                            .allows(a.claim.round, Phase::Serving)
                            .then_some((a.claim, &a.device as &dyn ScsiTransport))
                    });
                match runtime.block_on(super::device_handoff::poll_release(
                    &self.control,
                    &self.drive,
                    held,
                    Some(self.files.spool_dir()),
                    open.as_ref(),
                )) {
                    Ok(true) => {
                        if let Some((a, permit)) = active.take().zip(permission.as_deref()) {
                            permit.close(a.claim.round);
                            runtime.block_on(self.clear_onboard_proof(&a));
                            self.event(ExecEvent::Lost {
                                round: a.claim.round,
                                reason: "驱动器已确认交还".into(),
                            });
                        }
                    }
                    Err(error) if reservation::ownership_lost(&error) => {
                        if let Some((a, permit)) = active.take().zip(permission.as_deref()) {
                            permit.close(a.claim.round);
                            runtime.block_on(self.clear_onboard_proof(&a));
                            self.event(ExecEvent::Lost {
                                round: a.claim.round,
                                reason: error.to_string(),
                            });
                        }
                    }
                    Err(error) => log::debug!("驱动器 {} 交还等待核验：{error}", self.drive),
                    Ok(false) => {}
                }
            }
            let from_read_prefix = !pending_reads.is_empty();
            let incoming = pending_reads
                .pop_front()
                .or_else(|| read_overflow.pop_front());
            #[cfg(feature = "fdb")]
            let incoming = incoming.or_else(|| adaptive.pop_front());
            let incoming = incoming
                .or_else(|| deferred.take())
                .map(Ok)
                .unwrap_or_else(|| requests.recv_timeout(Duration::from_millis(250)));
            let request = match incoming {
                Ok(request) => {
                    #[cfg(feature = "fdb")]
                    {
                        quiet_since = None;
                    }
                    request
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    #[cfg(feature = "fdb")]
                    let quiet = quiet_since.get_or_insert_with(Instant::now).elapsed();
                    if let (Some(drive), Some(permit)) = (active.as_mut(), permission.as_deref())
                        && !drive.ordinary_io_blocked()
                        && permit.allows(drive.claim.round, Phase::Serving)
                        && let Err(error) =
                            runtime.block_on(self.check_onboard_device(drive, permit))
                        && reservation::ownership_lost(&error)
                    {
                        let round = drive.claim.round;
                        permit.close(round);
                        runtime.block_on(self.clear_onboard_proof(drive));
                        active = None;
                        self.event(ExecEvent::Lost {
                            round,
                            reason: error.to_string(),
                        });
                    }
                    if active
                        .as_ref()
                        .is_some_and(|drive| !drive.onboarding_confirmed)
                    {
                        continue;
                    }
                    if let (Some(drive), Some(permit)) = (active.as_mut(), permission.as_deref())
                        && !drive.ordinary_io_blocked()
                        && permit.allows(drive.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.recall(drive, permit))
                    {
                        if reservation::ownership_lost(&error) {
                            let round = drive.claim.round;
                            permit.close(round);
                            runtime.block_on(self.clear_onboard_proof(drive));
                            active = None;
                            self.event(ExecEvent::Lost {
                                round,
                                reason: error.to_string(),
                            });
                            continue;
                        }
                        log::debug!("驱动器 {} 冷读检查未完成：{error}", self.drive);
                    }
                    #[cfg(feature = "fdb")]
                    // Sequential GET clients may submit the next request only
                    // after receiving the prior response. Wait for continuous
                    // inactivity before starting a slow optional tape scan.
                    if self.writable
                        && quiet >= Duration::from_secs(5)
                        && last_ip_maintenance.elapsed() >= Duration::from_secs(5)
                    {
                        last_ip_maintenance = Instant::now();
                        if let Some((drive, permit)) = active.as_mut().zip(permission.as_deref())
                            && !drive.ordinary_io_blocked()
                            && permit.allows(drive.claim.round, Phase::Serving)
                            && let Err(error) = runtime.block_on(Box::pin(
                                self.checkpoint_ip_maintenance_if_due(drive, permit, false, || {
                                    background_queue_idle(&requests, &mut deferred)
                                }),
                            ))
                        {
                            if reservation::ownership_lost(&error) {
                                let round = drive.claim.round;
                                permit.close(round);
                                runtime.block_on(self.clear_onboard_proof(drive));
                                active = None;
                                self.event(ExecEvent::Lost {
                                    round,
                                    reason: error.to_string(),
                                });
                                continue;
                            }
                            log::debug!("驱动器 {} 周期 IP 检查点等待：{error}", self.drive);
                        }
                    }
                    if deferred.is_some() {
                        continue;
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
                            && !drive.ordinary_io_blocked()
                            && permit.allows(drive.claim.round, Phase::Serving)
                        {
                            let round = drive.claim.round;
                            match runtime.block_on(self.resume_deferred(drive, permit, queued)) {
                                Ok(()) => {}
                                Err(ReadError::Lost(reason)) => {
                                    permit.close(round);
                                    runtime.block_on(self.clear_onboard_proof(drive));
                                    active = None;
                                    self.event(ExecEvent::Lost { round, reason });
                                }
                                Err(error) => {
                                    log::debug!("驱动器 {} 延后写入：{error}", self.drive)
                                }
                            }
                        }
                        if let Some((drive, permit)) = active.as_mut().zip(permission.as_deref())
                            && !drive.ordinary_io_blocked()
                            && permit.allows(drive.claim.round, Phase::Serving)
                        {
                            let round = drive.claim.round;
                            match runtime.block_on(self.advance_node(
                                drive,
                                permit,
                                &mut node_cursor,
                            )) {
                                Err(ReadError::Lost(reason)) => {
                                    permit.close(round);
                                    runtime.block_on(self.clear_onboard_proof(drive));
                                    active = None;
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
                        && !drive.ordinary_io_blocked()
                        && permit.allows(drive.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.poll_tape(drive, permit, || {
                            background_queue_idle(&requests, &mut deferred)
                        }))
                    {
                        log::debug!("驱动器 {} 磁带监控待核验：{error}", self.drive);
                    }
                    continue;
                }
            };
            match request {
                ExecRequest::AttachPermission { permission: permit } if permission.is_none() => {
                    let _ = permit.device_probe.set(schedule.clone());
                    self.files.set_permission(permit.clone());
                    permission = Some(permit);
                }
                ExecRequest::Takeover { round } => {
                    if active.as_ref().is_some_and(|a| a.claim.round >= round) {
                        continue;
                    }
                    if let Some(old) = active.take() {
                        runtime.block_on(self.clear_onboard_proof(&old));
                    }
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
                            log::warn!(
                                "带库 {} 驱动器 {} 第 {} 轮隔离失败：{error}",
                                self.control.serial,
                                self.drive,
                                round
                            );
                            if !is_superseded_round_error(&error, false)
                                && !matches!(error, crate::error::TapeError::OnboardPaused)
                                && let Err(fdb_err) = runtime.block_on(
                                    self.control.catalog.mark_device_onboard_blocked(
                                        &self.control.serial,
                                        self.control.route,
                                        &self.drive,
                                        DeviceClaim {
                                            node: self.node,
                                            round,
                                        },
                                        &format!("drive_fence_failed({}): {error}", self.drive),
                                    ),
                                )
                            {
                                log::warn!(
                                    "带库 {} 驱动器 {} 在阶段 drive_fence 写入 blocked 状态失败（原错误：{error}；FDB 错误：{fdb_err}）",
                                    self.control.serial,
                                    self.drive
                                );
                            }
                            if let Some(permit) = permission.as_ref() {
                                permit.close(round);
                            }
                            self.event(ExecEvent::FenceFailed {
                                auto_fc_resume: false,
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
                            log::warn!(
                                "带库 {} 驱动器 {} 第 {} 轮恢复失败：{error}",
                                self.control.serial,
                                self.drive,
                                round
                            );
                            if !is_superseded_round_error(
                                &error,
                                permit.allows(round, Phase::Execution),
                            ) && !matches!(error, crate::error::TapeError::OnboardPaused)
                                && let Err(fdb_err) = runtime.block_on(
                                    self.control.catalog.mark_device_onboard_blocked(
                                        &self.control.serial,
                                        self.control.route,
                                        &self.drive,
                                        DeviceClaim {
                                            node: self.node,
                                            round,
                                        },
                                        &format!("drive_recover_failed({}): {error}", self.drive),
                                    ),
                                )
                            {
                                log::warn!(
                                    "带库 {} 驱动器 {} 在阶段 drive_recover 写入 blocked 状态失败（原错误：{error}；FDB 错误：{fdb_err}）",
                                    self.control.serial,
                                    self.drive
                                );
                            }
                            if let Some(old) = active.take() {
                                runtime.block_on(self.clear_onboard_proof(&old));
                            }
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
                        (Some(drive), Some(permit)) if !drive.ordinary_io_blocked() => runtime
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
                        if let Some(old) = active.take() {
                            runtime.block_on(self.clear_onboard_proof(&old));
                        }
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
                            if drive.claim.round == round && !drive.ordinary_io_blocked() =>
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
                #[cfg(feature = "fdb")]
                ExecRequest::ResumeRange {
                    mut admission,
                    target,
                    body,
                    reply,
                } => {
                    let Some((drive, permit)) =
                        active
                            .as_mut()
                            .zip(permission.as_deref())
                            .filter(|(drive, permit)| {
                                self.writable
                                    && drive.range_resume.as_ref() == Some(&*target)
                                    && permit.allows(drive.claim.round, Phase::Serving)
                            })
                    else {
                        let _ = reply.send(Err(ReadError::Busy("原区间续传执行者已改变".into())));
                        continue;
                    };
                    let round = drive.claim.round;
                    admission.set_commands_confirmed(false);
                    let result = runtime.block_on(Box::pin(
                        self.resume_original_range(drive, permit, &target, body),
                    ));
                    // Successful receipt is independent of the mandatory
                    // post-takeover index closure and writer activation.
                    let succeeded = result.is_ok();
                    let lost = result.as_ref().err().map(ToString::to_string);
                    let _ = reply.send(result);
                    let closure = if succeeded {
                        runtime
                            .block_on(Box::pin(
                                self.finish_original_range_recovery(drive, permit, &target),
                            ))
                            .err()
                            .map(|error| error.to_string())
                    } else {
                        lost
                    };
                    admission.set_commands_confirmed(drive.device.commands_confirmed());
                    if let Some(reason) = closure {
                        permit.close(round);
                        runtime.block_on(self.clear_onboard_proof(drive));
                        active = None;
                        self.event(ExecEvent::Lost { round, reason });
                    }
                }
                ExecRequest::WriteLoadedDrive {
                    round,
                    epoch,
                    intent,
                    body,
                    queue,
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
                                !drive.ordinary_io_blocked()
                                    && drive.claim.round == round
                                    && permit.allows(round, Phase::Serving)
                            })
                    else {
                        let result = match stopped_writer {
                            Some((old_round, old_epoch, volume))
                                if (old_round, old_epoch) == (round, epoch) =>
                            {
                                self.defer_upload(&intent, volume, &body)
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
                                |(_, volume)| self.defer_upload(&intent, volume, &body),
                            );
                        let _ = reply.send(Err(result));
                        continue;
                    }
                    use super::executor::write_queue::{QueuedWrite, RollingWriteQueue};
                    let first = QueuedWrite {
                        request: *intent,
                        body,
                        queue,
                        reply,
                    };
                    #[cfg(feature = "fdb")]
                    let adaptive_enabled = drive.owner.is_some()
                        && writing::deferred_request_selected(&first.request)
                        && first.queue.independent;
                    #[cfg(feature = "fdb")]
                    let writes = if adaptive_enabled {
                        vec![
                            adaptive.select_initial(first, &requests, (round, epoch), |request| {
                                writing::deferred_request_selected(request)
                            }),
                        ]
                    } else {
                        vec![first]
                    };
                    #[cfg(not(feature = "fdb"))]
                    let writes = vec![first];
                    let binding = drive
                        .owner
                        .as_ref()
                        .map(|owner| (round, epoch, owner.volume));
                    #[cfg(feature = "fdb")]
                    let mut rolling = adaptive_enabled.then(|| {
                        RollingWriteQueue::new(
                            &requests,
                            &mut adaptive,
                            self.files.policy(),
                            (round, epoch),
                        )
                    });
                    #[cfg(not(feature = "fdb"))]
                    let mut rolling = None;
                    if let Some(reason) = runtime.block_on(Box::pin(self.write_loaded(
                        drive,
                        permit,
                        writes,
                        rolling.as_mut(),
                    ))) {
                        stopped_writer = binding;
                        permit.close(round);
                        if let Some(old) = active.take() {
                            runtime.block_on(self.clear_onboard_proof(&old));
                        }
                        self.event(ExecEvent::Lost { round, reason });
                    }
                }
                ExecRequest::FdbStreamLoaded {
                    mut admission,
                    target,
                    owner,
                    request,
                    prepared,
                    output,
                } => {
                    let mut following_outcomes = std::array::from_fn(|_| None);
                    let follower_command_started = std::cell::Cell::new(false);
                    let result = (|| {
                        output
                            .check_live()
                            .map_err(|error| ReadError::Failed(error.to_string()))?;
                        let (round, volume) = owner;
                        let drive = runtime.block_on(self.read_drive(
                            active.as_mut(),
                            round,
                            volume,
                            read_checks_release.then_some(&mut last_release_check),
                        ))?;
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        let expected = drive.owner.clone().expect("verified owner");
                        if admission.is_none() {
                            admission = Some(
                                runtime
                                    .block_on(super::executor::DeviceActivityAdmission::begin(
                                        &self.control,
                                        &expected,
                                    ))
                                    .map_err(|error| ReadError::Busy(error.to_string()))?,
                            );
                        }
                        let active_admission = admission.as_mut().expect("admitted read");
                        active_admission.set_commands_confirmed(false);
                        let read_start = drive.device.session_epoch();
                        let mut saved = drive.read_session.take();
                        let label = drive.recalled_label.take();
                        #[cfg(feature = "fdb")]
                        let mut observed_epoch = None;
                        let result = runtime.block_on(async {
                            #[cfg(feature = "fdb")]
                            let observer = drive
                                .checkpoint_read_session
                                .as_ref()
                                .and_then(|session| session.observe(&drive.device));
                            #[cfg(feature = "fdb")]
                            if observer.is_some()
                                && let Some(saved) = saved.as_mut()
                            {
                                saved.clear_checkpoint_read_proof();
                            }
                            #[cfg(feature = "fdb")]
                            let read_device: &dyn ScsiTransport = observer
                                .as_ref()
                                .map_or(&drive.device, |observer| observer as &dyn ScsiTransport);
                            #[cfg(not(feature = "fdb"))]
                            let read_device = &drive.device;
                            let tracked =
                                super::executor::monitor::Tracked::new(read_device, "read");
                            let result = self
                                .reader_on(&tracked, drive.claim, permit)
                                .stream_loaded_with_session(
                                    &target,
                                    &expected,
                                    self.files.spool_dir(),
                                    (&mut saved, label),
                                    (request, &output),
                                    prepared.map(|value| *value),
                                    Some(super::media_read::FollowingRead {
                                        requests: &mut pending_reads,
                                        command_started: &follower_command_started,
                                        arrivals: &requests,
                                        deferred: &mut deferred,
                                        overflow: &mut read_overflow,
                                        head: (!from_read_prefix)
                                            .then(|| {
                                                read_queue::Demand::new(&target, request, &output)
                                            })
                                            .flatten()
                                            .map(|head| (&self.control, head)),
                                        outcomes: &mut following_outcomes,
                                    }),
                                )
                                .await;
                            // A failed shared turn may have left command or
                            // position state uncertain. Completed reads only
                            // record FDB access and do not issue monitoring CDBs.
                            if !follower_command_started.get() || matches!(result, Ok(true)) {
                                self.note_catalog_read(
                                    &expected,
                                    permit,
                                    &drive.device,
                                    &tracked,
                                    matches!(result, Ok(true)),
                                )
                                .await;
                            }
                            #[cfg(feature = "fdb")]
                            {
                                observed_epoch = observer
                                    .as_ref()
                                    .and_then(|observer| observer.observed_epoch());
                            }
                            result
                        });
                        drive.finish_catalog_read(
                            saved,
                            read_start,
                            self.control.route,
                            matches!(&result, Ok(true)),
                        );
                        #[cfg(feature = "fdb")]
                        drive.finish_checkpoint_read(
                            self.control.route,
                            observed_epoch,
                            matches!(&result, Ok(true)),
                        );
                        active_admission.set_commands_confirmed(drive.device.commands_confirmed());
                        drop(admission.take());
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
                    let mut following_loss = None;
                    for (index, outcome) in following_outcomes.into_iter().enumerate().rev() {
                        let Some(outcome) = outcome else {
                            continue;
                        };
                        let Some(ExecRequest::FdbStreamLoaded { output, .. }) =
                            pending_reads.remove(index)
                        else {
                            unreachable!("verified adjacent request left the FIFO");
                        };
                        match outcome {
                            Err(error) => {
                                // Once a physical follower has failed, retain no
                                // reusable device proof from this turn.
                                following_loss = Some(error.to_string());
                                output.complete(Err(error));
                            }
                            Ok(super::media_read::FollowerDelivery::PrefixInterrupted) => {
                                output.complete(Err(ReadError::Failed(
                                    "连续读已交付前缀，末帧未获安全证明".into(),
                                )));
                            }
                            Ok(_) => {}
                        }
                    }
                    let lost_reason = match &result {
                        Err(ReadError::Lost(reason)) => Some(reason.clone()),
                        _ => following_loss,
                    };
                    if let Some(reason) = lost_reason
                        && let Some(drive) = active.take()
                    {
                        let round = drive.claim.round;
                        if let Some(permit) = permission.as_ref() {
                            permit.close(round);
                        }
                        runtime.block_on(self.clear_onboard_proof(&drive));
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
                    mut admission,
                    round,
                    volume,
                    target,
                    reply,
                } => {
                    let result = (|| {
                        let drive = runtime.block_on(self.read_drive(
                            active.as_mut(),
                            round,
                            volume,
                            None,
                        ))?;
                        let owner = drive.owner.clone().expect("verified owner");
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        if admission.is_none() {
                            admission = Some(
                                runtime
                                    .block_on(super::executor::DeviceActivityAdmission::begin(
                                        &self.control,
                                        &owner,
                                    ))
                                    .map_err(|error| ReadError::Busy(error.to_string()))?,
                            );
                        }
                        let active_admission = admission.as_mut().expect("admitted read");
                        active_admission.set_commands_confirmed(false);
                        let read_start = drive.device.session_epoch();
                        let mut saved = drive.read_session.take();
                        let label = drive.recalled_label.take();
                        #[cfg(feature = "fdb")]
                        let mut observed_epoch = None;
                        let result = runtime.block_on(async {
                            #[cfg(feature = "fdb")]
                            let observer = drive
                                .checkpoint_read_session
                                .as_ref()
                                .and_then(|session| session.observe(&drive.device));
                            #[cfg(feature = "fdb")]
                            if observer.is_some()
                                && let Some(saved) = saved.as_mut()
                            {
                                saved.clear_checkpoint_read_proof();
                            }
                            #[cfg(feature = "fdb")]
                            let read_device: &dyn ScsiTransport = observer
                                .as_ref()
                                .map_or(&drive.device, |observer| observer as &dyn ScsiTransport);
                            #[cfg(not(feature = "fdb"))]
                            let read_device = &drive.device;
                            let tracked =
                                super::executor::monitor::Tracked::new(read_device, "read");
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
                                &drive.device,
                                &tracked,
                                matches!(result, Ok(Some(_))),
                            )
                            .await;
                            #[cfg(feature = "fdb")]
                            {
                                observed_epoch = observer
                                    .as_ref()
                                    .and_then(|observer| observer.observed_epoch());
                            }
                            result
                        });
                        drive.finish_catalog_read(
                            saved,
                            read_start,
                            self.control.route,
                            matches!(&result, Ok(Some(_))),
                        );
                        #[cfg(feature = "fdb")]
                        drive.finish_checkpoint_read(
                            self.control.route,
                            observed_epoch,
                            matches!(&result, Ok(Some(_))),
                        );
                        active_admission.set_commands_confirmed(drive.device.commands_confirmed());
                        drop(admission.take());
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
                        if let Some(old) = active.take() {
                            runtime.block_on(self.clear_onboard_proof(&old));
                        }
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
                            .zip(drive.owner.as_ref().map(|o| o.volume))
                            .or(drive.yielded)
                        {
                            stopped_writer = Some((drive.claim.round, epoch, volume));
                        }
                        runtime.block_on(stop_with_quiescence(
                            &self.control,
                            &self.drive,
                            drive.claim,
                            &drive.device,
                            permit,
                            round.is_none()
                                && (!drive.ordinary_io_blocked()
                                    && drive.writer.is_none()
                                    && drive.yielded.is_none()),
                        ));
                        runtime.block_on(self.clear_onboard_proof(&drive));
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
            runtime.block_on(stop_with_quiescence(
                &self.control,
                &self.drive,
                drive.claim,
                &drive.device,
                permit,
                shutdown.is_some()
                    && (!drive.ordinary_io_blocked()
                        && drive.writer.is_none()
                        && drive.yielded.is_none()),
            ));
            runtime.block_on(self.clear_onboard_proof(&drive));
        }
        drop(probe);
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

fn current_not_ready(result: Result<()>) -> Result<Option<(u8, u8)>> {
    match result {
        Ok(()) => Ok(None),
        Err(TapeError::ScsiCommand {
            status: crate::scsi::sg_io::SCSI_STATUS_CHECK_CONDITION,
            sense_key: 2,
            asc,
            ascq,
            sense: Some(sense),
        }) if sense.current_condition() == Some((2, asc, ascq)) => Ok(Some((asc, ascq))),
        Err(error) => Err(error),
    }
}

pub(super) fn no_medium(device: &dyn ScsiTransport) -> Result<bool> {
    Ok(drive_not_ready(device)? == Some((0x3a, 0)))
}

fn drive_not_ready(device: &dyn ScsiTransport) -> Result<Option<(u8, u8)>> {
    // A reset invalidates this acquisition even when the next TUR succeeds.
    let tape = TapeDrive::new(device);
    let result = crate::scsi::transport::retry_unit_attention_if(
        "驱动器介质探测",
        |error| {
            super::executor::operation_guard::confirmed_response(
                &crate::scsi::cdb::test_unit_ready(),
                error,
            )
        },
        || tape.test_unit_ready_once(),
    );
    current_not_ready(result)
}

fn observed_media_unthreaded(tape: &TapeDrive<'_>) -> Result<bool> {
    // IBM LTO reports 04/02 with a cartridge parked for the robot.
    // MOVE still requires the original cartridge identity and Access.
    Ok(matches!(
        current_not_ready(tape.test_unit_ready_once())?,
        Some((0x04, 0x02) | (0x3a, 0))
    ))
}

#[cfg(test)]
mod onboard_proof_tests {
    use super::*;
    use crate::scsi::{
        cdb::opcode,
        device::ScsiResult,
        onboarding_test_fixture::{SimLibrary, SimTransport},
    };

    #[test]
    fn drive_onboard_proof_requires_a_complete_exclusive_pr_snapshot() {
        use crate::scsi::reservation::onboard_pr_fixture::{PrRead, ReadFault};

        let claim = DeviceClaim { node: 1, round: 10 };
        let simulated = SimLibrary::new(1, 1, 1).drive_as(0, 1);
        reservation::reserve_for_reload(&simulated, claim.reservation()).unwrap();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(
            claim.round,
            Phase::Serving,
            Instant::now() + Duration::from_secs(5)
        ));
        let pending = Arc::new(Mutex::new(None));
        let mut device = GuardedTransport::new(
            Box::new(PrRead(simulated, pending.clone())),
            permit.clone(),
            claim.round,
        );
        assert!(
            verify_onboard_holder(&device, claim, &permit).is_err(),
            "不能用当前路径替代缺失的发令路径"
        );
        let nexus = reservation::FcPrNexus::read(&device).unwrap();
        device.fence_nexus = Some(reservation::FcPrNexus {
            initiator: nexus.initiator + 1,
            ..nexus
        });
        assert!(verify_onboard_holder(&device, claim, &permit).is_err());
        device.fence_nexus = Some(nexus);
        {
            let tracked = crate::daemon::executor::monitor::Tracked::new(&device, "read");
            *pending.lock().unwrap() = Some(ReadFault::ForeignInitiator);
            assert!(
                matches!(reservation::ReadHolderCheck::default().verify(&tracked,claim.reservation(),||Ok(())),Err(ref e) if reservation::ownership_lost(e)),
                "监控包装不能丢失原发令端"
            );
        }
        *pending.lock().unwrap() = Some(ReadFault::ForeignInitiator);
        assert!(
            matches!(reservation::verify_holder(&device,claim.reservation()),Err(ref e) if reservation::ownership_lost(e)),
            "接管恢复必须核验原发令端"
        );
        *pending.lock().unwrap() = Some(ReadFault::LostUa);
        assert!(
            matches!(reservation::verify_holder(&device,claim.reservation()),Err(ref e) if reservation::ownership_lost(e))
        );
        for notice in [ReadFault::MediaChanged, ReadFault::ModeChanged] {
            *pending.lock().unwrap() = Some(notice);
            assert!(
                reservation::verify_holder_without_ua_retry(&device, claim.reservation()).is_err()
            );
            *pending.lock().unwrap() = Some(notice);
            reservation::verify_holder(&device, claim.reservation()).unwrap();
        }
        let mut missed = Vec::new();
        for fault in [
            ReadFault::EmptyThenFailure,
            ReadFault::LostInquiry,
            ReadFault::EmptyKeys,
            ReadFault::ForeignTarget,
        ] {
            *pending.lock().unwrap() = Some(fault);
            let result = verify_onboard_holder(&device, claim, &permit);
            if !matches!(result,Err(ref e) if reservation::ownership_lost(e)) {
                missed.push((fault, result));
            }
        }
        assert!(missed.is_empty(), "{missed:?}");
        let mut accepted = Vec::new();
        for fault in [
            ReadFault::ForeignInitiator,
            ReadFault::LostUa,
            ReadFault::TrailingKeys,
            ReadFault::TruncatedKeys,
            ReadFault::ChangedGeneration,
            ReadFault::ExtraRegistration,
            ReadFault::NonLuScope,
        ] {
            *pending.lock().unwrap() = Some(fault);
            if verify_onboard_holder(&device, claim, &permit).is_ok() {
                accepted.push(fault);
            }
        }
        assert!(accepted.is_empty(), "{accepted:?}");
        assert!(verify_onboard_holder(&device, claim, &permit).unwrap());
    }

    #[derive(Clone, Copy)]
    enum DuringRead {
        Renew,
        NoRenewal,
        Close,
        Replace,
    }

    struct DelayedStatus {
        simulated: SimTransport,
        permit: Arc<Permission>,
        round: u64,
        action: DuringRead,
    }

    impl ScsiTransport for DelayedStatus {
        fn identity(&self) -> &str {
            self.simulated.identity()
        }

        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!("纳管就绪核验只读")
        }

        fn execute_read(&self, cdb: &[u8], output: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], opcode::PERSISTENT_RESERVE_IN);
            if cdb[1] & 0x1f == 0 {
                std::thread::sleep(Duration::from_millis(120));
                let renewal = Instant::now() + Duration::from_secs(1);
                match self.action {
                    DuringRead::Renew => {
                        assert!(self.permit.renew(self.round, Phase::Serving, renewal))
                    }
                    DuringRead::NoRenewal => {}
                    DuringRead::Close => self.permit.close(self.round),
                    DuringRead::Replace => {
                        assert!(self.permit.renew(self.round + 1, Phase::Serving, renewal))
                    }
                }
            }
            self.simulated.execute_read(cdb, output, timeout)
        }

        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!("纳管就绪核验只读")
        }
    }

    #[test]
    fn onboard_drive_proof_uses_renewed_deadline_only_for_the_same_serving_round() {
        let claim = DeviceClaim { node: 1, round: 10 };
        for action in [
            DuringRead::Renew,
            DuringRead::NoRenewal,
            DuringRead::Close,
            DuringRead::Replace,
        ] {
            let drive = SimLibrary::new(1, 1, 1).drive_as(0, 1);
            reservation::reserve_for_reload(&drive, claim.reservation()).unwrap();
            let permit = Arc::new(Permission::default());
            let original_deadline = Instant::now() + Duration::from_millis(700);
            assert!(permit.renew(claim.round, Phase::Serving, original_deadline));
            let guard = GuardedTransport::new(
                Box::new(DelayedStatus {
                    simulated: drive,
                    permit: permit.clone(),
                    round: claim.round,
                    action,
                }),
                permit.clone(),
                claim.round,
            );
            let proof = verify_onboard_holder(&guard, claim, &permit);
            assert!(
                original_deadline.saturating_duration_since(Instant::now()) < ONBOARD_CHECK_WINDOW
            );
            match action {
                DuringRead::Renew => assert!(proof.unwrap()),
                DuringRead::NoRenewal => assert!(!proof.unwrap()),
                DuringRead::Close | DuringRead::Replace => {
                    assert!(matches!(proof, Err(TapeError::OwnershipLost { .. })));
                }
            }
        }
    }
}

/// Drive one original recall through its normal worker turn on simulated media.
#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_capacity_recall_worker(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    epoch: u64,
    files: Arc<FileService>,
    raw: crate::scsi::onboarding_test_fixture::SimTransport,
) -> Result<()> {
    let permit = Arc::new(Permission::default());
    let deadline = Instant::now() + Duration::from_secs(60);
    for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
        assert!(permit.renew(owner.claim.round, phase, deadline));
    }
    let device = GuardedTransport::new(Box::new(raw), permit.clone(), owner.claim.round);
    let mut active = Worker::fenced_drive(owner.claim, None, device);
    active.writer = Some(epoch);
    active.owner = Some(owner.clone());
    active.onboarding_confirmed = true;
    Worker {
        control,
        drive: owner.drive,
        node: owner.claim.node,
        files,
        events: mpsc::channel().0,
        writable: true,
        shared_ie: None,
    }
    .recall(&mut active, &permit)
    .await
}

/// Recover a physically retained original prefix through the writer's
/// takeover logic, then negotiate only the missing native Range interval.
#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_http_cold_range_resume(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    predecessor: reservation::ReservationKey,
    original: crate::managed_catalog::ActiveFileIntent,
    pool: uuid::Uuid,
    files: Arc<FileService>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    parts: Vec<crate::managed_catalog::OriginalRangePart>,
    data: &[u8],
    start: u64,
) {
    use axum::body::Body;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;
    use sha2::{Digest, Sha256};
    let (events, received) = mpsc::channel();
    let (send, requests) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    let node = owner.claim.node;
    let round = owner.claim.round;
    let raw = library.drive_as(0, u32::from(node));
    let trace = raw.fixture_command_log_handle();
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: u64::from(node),
            executor: Some(super::state::Executor {
                node: u64::from(node),
                term: 1,
                round,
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
    let worker_owner = owner.clone();
    let worker_files = files.clone();
    let span = parts[0].end as usize;
    let worker = std::thread::Builder::new()
        .name("http-cold-range-fixture".into())
        .stack_size(32 << 20)
        .spawn(move || {
            let permit = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(600);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permit.renew(round, phase, deadline));
            }
            let device = GuardedTransport::new(Box::new(raw), permit.clone(), round);
            let mut active = Worker::fenced_drive(worker_owner.claim, None, device);
            active.owner = Some(worker_owner.clone());
            active.range_predecessor = Some(predecessor);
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
            runtime
                .block_on(Box::pin(worker.recover_writer(
                    &mut active,
                    &permit,
                    &worker_owner,
                    None,
                    None,
                )))
                .unwrap();
            assert_eq!(active.range_resume.as_ref().unwrap().length, span as u64);
            drop(runtime);
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                Ok(Box::new(library.drive_as(0, u32::from(node))))
            });
            worker.run(open, requests, ready, Some((permit, active)));
        })
        .unwrap();
    initialized
        .recv_timeout(Duration::from_secs(20))
        .unwrap()
        .unwrap();
    let target = catalog
        .range_resume_target(route, &original.request())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(target.length, span as u64);
    assert_eq!(
        catalog
            .active_file_attempt(&original.request(), route)
            .await
            .unwrap(),
        Some(original.clone())
    );
    assert!(
        catalog
            .active_upload_result(&original.request(), route)
            .await
            .unwrap()
            .is_none()
    );

    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let native = TowerToHyperService::new(
        super::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            routes.clone(),
            Default::default(),
            Default::default(),
            vec![drive.clone()],
            Default::default(),
        )
        .unwrap(),
    );
    let s3 = TowerToHyperService::new(super::http::s3::drive_write_router(
        catalog.clone(),
        routes,
        context,
        Default::default(),
        vec![drive],
        Default::default(),
    ));
    let path = original.ltfs_path().unwrap();
    let query = format!("pool={pool}&path={}", URL_SAFE_NO_PAD.encode(&path));
    let range_url = format!("/v1/fdb/range-uploads/{serial}?{query}");
    let metadata = URL_SAFE_NO_PAD.encode(serde_json::json!({
        "version":2, "namespace":original.namespace.to_string(), "operation":original.operation_id.to_string(),
        "epoch":original.request_epoch, "parent":original.parent.to_string(), "file":original.file_id.to_string(),
        "previous":original.expected_version, "barcode":original.barcode_constraint,
        "size":original.expected_size, "sha256":format!("{:x}", Sha256::digest(data)),
    }).to_string());
    let wire_plan = parts.iter().map(|part| serde_json::json!({
        "start":part.start,"end":part.end,"sha256":part.digest.iter().map(|b| format!("{b:02x}")).collect::<String>(),
    })).collect::<Vec<_>>();
    let wire_plan = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&wire_plan).unwrap());
    let negotiate = || {
        axum::http::Request::builder()
            .method("POST")
            .uri(&range_url)
            .header("x-tapers-fdb-write", &metadata)
            .header("x-tapers-range-mode", "concurrent-v1")
            .header("x-tapers-range-plan", &wire_plan)
            .header("content-length", 0)
            .body(Body::empty())
            .unwrap()
    };
    let response = native.call(negotiate()).await.unwrap();
    let status = response.status();
    let raw = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 202, "{}", String::from_utf8_lossy(&raw));
    let session: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(session["durable_prefix"], span as u64);
    let session = session["session"].as_str().unwrap();
    let status = native
        .call(
            axum::http::Request::builder()
                .uri(&range_url)
                .header("x-tapers-fdb-write", &metadata)
                .header("x-tapers-range-mode", "concurrent-v1")
                .header("x-tapers-range-session", session)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(status.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status["parts"][0]["status"], "durable");
    assert_eq!(status["parts"][0]["retry_allowed"], false);
    assert_eq!(status["parts"][1]["status"], "awaiting");

    let send_part = |index: usize| {
        let part = &parts[index];
        let frames = data[part.start as usize..part.end as usize]
            .chunks(crate::tape::commands::BATCH_RECORD_BYTES)
            .map(|block| Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(block)))
            .collect::<Vec<_>>();
        axum::http::Request::builder()
            .method("PUT")
            .uri(&range_url)
            .header("x-tapers-fdb-write", &metadata)
            .header("x-tapers-range-mode", "concurrent-v1")
            .header("x-tapers-range-session", session)
            .header(
                "content-range",
                format!("bytes {}-{}/{}", part.start, part.end - 1, data.len()),
            )
            .header("content-length", part.end - part.start)
            .body(Body::from_stream(futures_util::stream::iter(frames)))
            .unwrap()
    };
    let before = trace.lock().unwrap().len();
    assert!(
        !native
            .call(send_part(0))
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_eq!(native.call(send_part(1)).await.unwrap().status(), 202);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if catalog
                .active_upload_result(&original.request(), route)
                .await
                .unwrap()
                == Some(crate::managed_catalog::PublishOutcome::AlreadyApplied(1))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut commands = trace.lock().unwrap()[before..].to_vec();
    commands.truncate(
        commands
            .iter()
            .position(|op| *op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
            .unwrap(),
    );
    assert_eq!(
        commands
            .iter()
            .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
            .count(),
        (data.len() - span).div_ceil(crate::tape::commands::BATCH_RECORD_BYTES)
    );
    let replay = native.call(negotiate()).await.unwrap();
    assert_eq!(replay.status(), 200);
    let replay: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(replay.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replay["version"], 1);
    let bucket = super::http::s3::bucket_name(&serial, &pool.to_string());
    let uri = format!("/{bucket}{path}");
    // Post-takeover index closure may be executing after the original
    // response. Wait until this original writer is again readable.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let response = s3
                .call(
                    axum::http::Request::builder()
                        .uri(&uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            if response.status() == 200 {
                let actual = axum::body::to_bytes(response.into_body(), data.len())
                    .await
                    .unwrap();
                assert_eq!(actual.as_ref(), data);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    let source = catalog
        .resolve_active_read_source_for_drive(
            &serial,
            &crate::managed_catalog::pool_catalog_path(pool, path.as_bytes()).unwrap(),
            route,
            &owner,
        )
        .await
        .unwrap()
        .unwrap();
    let layout = source
        .body_layout(&catalog, 1 << 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(layout.extents()[0].start_block, start);
    assert_eq!(layout.extents()[0].byte_count, data.len() as u64);
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    worker.join().unwrap();
    assert_eq!(std::fs::read_dir(files.spool_dir()).unwrap().count(), 0);
    for event in received.try_iter() {
        assert!(
            !matches!(event, NodeInput::Exec(ExecEvent::Lost { .. })),
            "{event:?}"
        );
    }
}

/// Execute a cold S3 GET through the real changer and drive workers against a
/// settled canonical copy, observing its exact physical positioning commands.
#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_http_typed_cold_recall(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    changer: DeviceClaim,
    pool: uuid::Uuid,
    files: Arc<FileService>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    path: &str,
    expected: &[u8],
    first_block: u64,
) {
    use axum::body::Body;
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;
    let (events, received) = mpsc::channel();
    let (send, requests) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    let node = owner.claim.node;
    let round = owner.claim.round;
    let raw = library.drive(0);
    raw.start_timing(Instant::now());
    let timing = raw.fixture_timing_handle();
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: u64::from(node),
            executor: Some(super::state::Executor {
                node: u64::from(node),
                term: 1,
                round,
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
    let serial = control.serial.clone();
    let route = control.route;
    let catalog = control.catalog.clone();
    let drive = DriveHandle {
        library: serial.clone(),
        drive: owner.drive.clone(),
        context: context.clone(),
        read_control: Some(control.clone()),
    };
    let return_control = control.clone();
    let read_owner = owner.clone();
    let changer_control = control.clone();
    let changer_drive = owner.drive.clone();
    let before_moves = library.move_commands();
    let worker_library = library.clone();
    let worker_files = files.clone();
    let worker = std::thread::Builder::new()
        .name("typed-cold-read-fixture".into())
        .stack_size(32 << 20)
        .spawn(move || {
            let permit = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(240);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permit.renew(round, phase, deadline));
            }
            let device = GuardedTransport::new(Box::new(raw), permit.clone(), round);
            reservation::verify_holder(&device, owner.claim.reservation()).unwrap();
            let mut active = Worker::fenced_drive(owner.claim, None, device);
            active.onboarding_confirmed = true;
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                Ok(Box::new(worker_library.drive(0)))
            });
            Worker {
                control,
                drive: owner.drive,
                node,
                files: worker_files,
                events,
                writable: false,
                shared_ie: None,
            }
            .run(open, requests, ready, Some((permit, active)));
        })
        .unwrap();
    initialized
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let recalls = std::collections::BTreeSet::from([serial.clone()]);
    let s3 = TowerToHyperService::new(super::http::s3::drive_recall_router(
        catalog.clone(),
        routes,
        context,
        Default::default(),
        vec![drive],
        recalls,
    ));
    let bucket = super::http::s3::bucket_name(&serial, &pool.to_string());
    // The second recall must resolve from the completed return's FDB
    // state. Keep both workers and the published object unchanged.
    for cycle in 0..2 {
        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
        let request = axum::http::Request::builder()
            .uri(format!("/{bucket}/{}", path.trim_start_matches('/')))
            .body(Body::empty())
            .unwrap();
        let (response, _) = tokio::try_join!(
            async {
                let response = s3.call(request).await.unwrap();
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), expected.len() + 4096)
                    .await
                    .unwrap();
                assert_eq!(
                    status,
                    200,
                    "cold GET {status} {}",
                    String::from_utf8_lossy(&body)
                );
                Ok::<_, crate::error::TapeError>(body)
            },
            Box::pin(super::changer::fixture_cold_recall(
                changer_control.clone(),
                changer_drive.clone(),
                changer,
                library.changer()
            )),
        )
        .unwrap();
        assert_eq!(response.as_ref(), expected);
        assert_eq!(library.move_commands(), before_moves + cycle * 2 + 1);
        let commands = timing.lock().unwrap().take().unwrap().1;
        let loads = commands
            .iter()
            .filter(|command| {
                command.cdb[0] == crate::scsi::cdb::opcode::LOAD_UNLOAD && command.cdb[4] & 1 != 0
            })
            .count();
        assert_eq!(
            loads, 1,
            "cold GET must thread the mechanically loaded cartridge exactly once"
        );
        let reads = commands
            .iter()
            .filter(|command| command.cdb[0] == crate::scsi::cdb::opcode::READ_6)
            .count();
        let mut positions = Vec::new();
        for command in &commands {
            match command.cdb[0] {
                crate::scsi::cdb::opcode::LOCATE_16 => positions.push((
                    command.cdb[3],
                    u64::from_be_bytes(command.cdb[4..12].try_into().unwrap()),
                )),
                crate::scsi::cdb::opcode::SPACE_6
                | crate::scsi::cdb::opcode::WRITE_6
                | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE => {
                    panic!("unexpected cold GET command {:?}", command.cdb)
                }
                _ => {}
            }
        }
        // This fixture reads one fixed record for the original body. There
        // must be no unpositioned sequential reads beyond label and body.
        assert_eq!(
            reads,
            positions.len(),
            "cold GET read outside the located label and body records"
        );
        assert_eq!(
            positions.iter().filter(|&&p| p == (1, first_block)).count(),
            1
        );
        assert!(
            positions
                .iter()
                .all(|&position| position == (0, 2) || position == (1, first_block)),
            "cold GET positioned outside label and original body: {positions:?}"
        );
        assert_eq!(std::fs::read_dir(files.spool_dir()).unwrap().count(), 0);
        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
        Box::pin(super::changer::fixture_reader_home(
            return_control.clone(),
            read_owner.clone(),
            changer,
            pool,
            &library,
        ))
        .await;
        let returned = timing.lock().unwrap().take().unwrap().1;
        use crate::scsi::cdb::opcode;
        assert_eq!(
            returned
                .iter()
                .filter(|c| c.cdb[0] == opcode::LOAD_UNLOAD && c.cdb[4] & 1 == 0)
                .count(),
            1
        );
        // This simulator retains the IP label read by this very GET under the
        // same load and scope. A real SG without this proof must read it again.
        assert!(!returned.iter().any(|c| matches!(
            c.cdb[0],
            opcode::WRITE_6
                | opcode::WRITE_ATTRIBUTE
                | opcode::WRITE_FILEMARKS_6
                | opcode::LOCATE_16
                | opcode::READ_6
        )));
    }
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    worker.join().unwrap();
    for event in received.try_iter() {
        assert!(
            !matches!(event, NodeInput::Exec(ExecEvent::Lost { .. })),
            "{event:?}"
        );
    }
}

/// Exercise both public routers with a real simulator drive worker while the
/// original paged group is published and still holds its index obligation.
#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_http_paged_read(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    files: Arc<FileService>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    initiator: u32,
    path: &str,
    expected: &[u8],
    range: Option<(usize, usize)>,
    lifecycle: Option<(
        &crate::managed_catalog::ActiveFileRequest,
        &crate::managed_catalog::ActiveFileRequest,
        &crate::managed_catalog::ActiveFileRequest,
        &[u8],
    )>,
) {
    use axum::body::Body;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;

    let (events, received) = mpsc::channel();
    let (send, requests) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    let checkpoint_owner = owner.clone();
    let node = owner.claim.node;
    let round = owner.claim.round;
    let raw = library.drive_as(0, initiator);
    let trace = raw.fixture_command_log_handle();
    let writable = lifecycle.is_some();
    let observed_library = library.clone();
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: u64::from(node),
            executor: Some(super::state::Executor {
                node: u64::from(node),
                term: 1,
                round,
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
    let serial = control.serial.clone();
    let drive_name = owner.drive.clone();
    let route = control.route;
    let catalog = control.catalog.clone();
    let drive = DriveHandle {
        library: serial.clone(),
        drive: drive_name.clone(),
        context: context.clone(),
        read_control: Some(control.clone()),
    };
    let worker_files = files.clone();
    let worker = std::thread::Builder::new()
        .name("http-paged-read-fixture".into())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let permit = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(600);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permit.renew(round, phase, deadline));
            }
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                Ok(Box::new(library.drive_as(0, initiator)))
            });
            let device = GuardedTransport::new(Box::new(raw), permit.clone(), round);
            reservation::verify_holder(&device, owner.claim.reservation()).unwrap();
            let mut active = Worker::fenced_drive(owner.claim, None, device);
            // Preserve the unresolved original writer identity through worker
            // shutdown; this read-only worker cannot checkpoint the group.
            active.writer = Some(epoch);
            active.owner = Some(owner);
            active.onboarding_confirmed = true;
            Worker {
                control,
                drive: drive_name,
                node,
                files: worker_files,
                events,
                writable,
                shared_ie: None,
            }
            .run(open, requests, ready, Some((permit, active)));
        })
        .unwrap();
    initialized
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let native = TowerToHyperService::new(
        super::http::catalog::drive_ha_router(
            catalog.clone(),
            routes.clone(),
            Default::default(),
            writable.then(Default::default),
            vec![drive.clone()],
            Default::default(),
        )
        .unwrap(),
    );
    let s3 = TowerToHyperService::new(if writable {
        super::http::s3::drive_write_router(
            catalog.clone(),
            routes,
            context,
            Default::default(),
            vec![drive],
            Default::default(),
        )
    } else {
        super::http::s3::loaded_drive_router(
            catalog.clone(),
            routes,
            context,
            Default::default(),
            vec![drive],
        )
    });
    let bucket = super::http::s3::bucket_name(&serial, &pool.to_string());
    let key = path.trim_start_matches('/');
    let request = |uri: String| {
        axum::http::Request::builder()
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    };
    let native_url = format!(
        "/v1/fdb/files/{serial}?pool={pool}&path={}",
        URL_SAFE_NO_PAD.encode(path)
    );
    let mut outcomes = Vec::new();
    let s3_url = format!("/{bucket}/{key}");
    for (router, uri) in [(&native, native_url), (&s3, s3_url.clone())] {
        let response = router.call(request(uri)).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), expected.len() + 4096).await;
        outcomes.push((status, body));
    }
    let range_outcome = if let Some((start, end)) = range {
        let request = axum::http::Request::builder()
            .uri(s3_url)
            .header("range", format!("bytes={start}-{}", end - 1))
            .body(Body::empty())
            .unwrap();
        let response = s3.call(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), expected.len() + 4096).await;
        Some((status, body, start, end))
    } else {
        None
    };
    let lifecycle_result = Box::pin(async {
        if let Some((original, deleted, sibling, sibling_bytes)) = lifecycle {
            use crate::managed_catalog::{PublishOutcome, UploadReceiptOutcome};
            use sha2::{Digest, Sha256};
            let original_receipt = |request: &crate::managed_catalog::ActiveFileRequest| {
                let catalog = catalog.clone();
                let request = request.clone();
                async move {
                    assert_eq!(
                        catalog.active_upload_result(&request, route).await.unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    let UploadReceiptOutcome::Committed(receipt) = catalog
                        .active_upload_receipt(&request, route, 1 << 20)
                        .await
                        .unwrap()
                    else {
                        panic!("expected immutable migrated receipt");
                    };
                    assert_eq!(receipt.version, 1);
                    receipt.receipt
                }
            };
            let wait_for_checkpoint = async |prior_generation: u64| {
                // A deferred body copy may refer to the prior observed index
                // generation. Poll the original writer's actual pending
                // group and require the physical index to advance.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
                loop {
                    for input in received.try_iter() {
                        if let NodeInput::Exec(ExecEvent::Lost { reason, .. }) = input {
                            panic!("typed lifecycle idle checkpoint lost authority: {reason}");
                        }
                    }
                    let epoch = catalog
                        .current_volume_writer(&serial, route, &checkpoint_owner)
                        .await
                        .unwrap()
                        .expect("worker retains exact writer during checkpoint");
                    if catalog
                        .pending_deferred_body(
                            &serial,
                            route,
                            epoch,
                            checkpoint_owner.volume,
                            checkpoint_owner.claim.reservation(),
                        )
                        .await
                        .unwrap()
                        .is_none()
                    {
                        assert!(
                            catalog
                                .observed_active_volume_index(&serial, checkpoint_owner.volume)
                                .await
                                .unwrap()
                                .generation
                                > prior_generation
                        );
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "ordinary idle checkpoint did not settle published group"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            };
            let before = original_receipt(original).await;
            let sibling_before = original_receipt(sibling).await;
            let deleted_before = original_receipt(deleted).await;
            let deleted_key = deleted.ltfs_path().unwrap();
            let deleted_url = format!("/{bucket}/{}", deleted_key.trim_start_matches('/'));
            let renamed_key = "typed-renamed";
            let renamed_url = format!("/{bucket}/{renamed_key}");
            let sibling_key = sibling.ltfs_path().unwrap();
            let sibling_url = format!("/{bucket}/{}", sibling_key.trim_start_matches('/'));
            let rename_token = uuid::Uuid::new_v4().to_string();
            let response = tokio::select! {
                response = Box::pin(s3.call(
                    axum::http::Request::builder()
                        .method("PUT")
                        .uri(format!("{renamed_url}?renameObject"))
                        .header("x-amz-rename-source", format!("{bucket}/{key}"))
                        .header("x-amz-client-token", &rename_token)
                        .header("content-length", 0)
                        .body(Body::empty())
                        .unwrap()
                )) => response.unwrap(),
                reason = Box::pin(async {
                    loop {
                        for input in received.try_iter() {
                            if let NodeInput::Exec(ExecEvent::Lost { reason, .. }) = input {
                                return reason;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }) => panic!("typed lifecycle worker lost authority: {reason}"),
            };
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            assert_eq!(
                status,
                200,
                "rename {status} {}",
                String::from_utf8_lossy(&body)
            );
            assert_eq!(original_receipt(original).await, before);
            assert_eq!(
                Box::pin(s3.call(request(format!("/{bucket}/{key}"))))
                    .await
                    .unwrap()
                    .status(),
                404
            );
            let response = Box::pin(s3.call(request(renamed_url.clone())))
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), expected.len())
                    .await
                    .unwrap(),
                expected
            );
            // Metadata changes require original claims to have settled. Test
            // canonical deletion before admitting newer deferred PUTs.
            let response = Box::pin(
                s3.call(
                    axum::http::Request::builder()
                        .method("DELETE")
                        .uri(&deleted_url)
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .await
            .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            assert_eq!(
                status,
                204,
                "delete {status} {}",
                String::from_utf8_lossy(&body)
            );
            assert_eq!(original_receipt(deleted).await, deleted_before);
            assert_eq!(
                Box::pin(s3.call(request(deleted_url.clone())))
                    .await
                    .unwrap()
                    .status(),
                404
            );
            let head = Box::pin(
                s3.call(
                    axum::http::Request::builder()
                        .method("HEAD")
                        .uri(&renamed_url)
                        .body(Body::empty())
                        .unwrap(),
                ),
            )
            .await
            .unwrap();
            assert_eq!(head.status(), 200);
            let etag = head.headers()["etag"].clone();
            let replacement = vec![0x91; 4097];
            let put = |url: &str, data: Vec<u8>, condition: (&str, &str)| {
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(url)
                    .header("content-length", data.len())
                    .header(
                        "x-amz-content-sha256",
                        format!("{:x}", Sha256::digest(&data)),
                    )
                    .header(condition.0, condition.1)
                    .body(Body::from(data))
                    .unwrap()
            };
            let before_replacement = catalog
                .observed_active_volume_index(&serial, checkpoint_owner.volume)
                .await
                .unwrap()
                .generation;
            let put_response = Box::pin(s3.call(put(
                &renamed_url,
                replacement.clone(),
                ("if-match", etag.to_str().unwrap()),
            )))
            .await
            .unwrap();
            let status = put_response.status();
            let body = axum::body::to_bytes(put_response.into_body(), 8192)
                .await
                .unwrap();
            assert_eq!(
                status,
                200,
                "overwrite {status} {}",
                String::from_utf8_lossy(&body)
            );
            assert_eq!(original_receipt(original).await, before);
            let response = Box::pin(s3.call(request(renamed_url.clone())))
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), replacement.len())
                    .await
                    .unwrap(),
                replacement
            );
            // This ordinary short-record group retains its claim until the
            // normal idle worker publishes a checkpoint. Wait on its actual
            // index generation before sending the next independent PUT.
            wait_for_checkpoint(before_replacement).await;
            let before_recreation = catalog
                .observed_active_volume_index(&serial, checkpoint_owner.volume)
                .await
                .unwrap()
                .generation;
            let recreated = vec![0x98; 2307];
            let response =
                Box::pin(s3.call(put(&deleted_url, recreated.clone(), ("if-none-match", "*"))))
                    .await
                    .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            assert_eq!(
                status,
                200,
                "recreate {status} {}",
                String::from_utf8_lossy(&body)
            );
            let response = Box::pin(s3.call(request(deleted_url))).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), recreated.len())
                    .await
                    .unwrap(),
                recreated
            );
            let response = Box::pin(s3.call(request(sibling_url))).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), sibling_bytes.len())
                    .await
                    .unwrap(),
                sibling_bytes
            );
            assert_eq!(original_receipt(original).await, before);
            assert_eq!(original_receipt(sibling).await, sibling_before);
            assert_eq!(original_receipt(deleted).await, deleted_before);
            assert_eq!(std::fs::read_dir(files.spool_dir()).unwrap().count(), 0);
            wait_for_checkpoint(before_recreation).await;
            assert_eq!(original_receipt(original).await, before);
            assert_eq!(original_receipt(sibling).await, sibling_before);
            assert_eq!(original_receipt(deleted).await, deleted_before);
            Some((
                renamed_key,
                replacement,
                deleted_key,
                recreated,
                sibling_key,
                sibling_bytes,
            ))
        } else {
            None
        }
    })
    .await;
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    worker.join().unwrap();
    for (status, body) in outcomes {
        let body = body.unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        assert_eq!(body.as_ref(), expected);
    }
    if let Some((status, body, start, end)) = range_outcome {
        let body = body.unwrap();
        assert_eq!(status, 206, "{}", String::from_utf8_lossy(&body));
        assert_eq!(body.as_ref(), &expected[start..end]);
    }
    if let Some((renamed, contents, deleted, recreated, sibling, sibling_bytes)) = lifecycle_result
    {
        let raw = observed_library.drive(0);
        let mounted = crate::ltfs::volume::LtfsVolume::mount(&raw).unwrap();
        assert!(mounted.index().find_file(path).is_none());
        let mut actual = Vec::new();
        mounted.read_file_to_writer(renamed, &mut actual).unwrap();
        assert_eq!(actual, contents);
        actual.clear();
        mounted.read_file_to_writer(&deleted, &mut actual).unwrap();
        assert_eq!(actual, recreated);
        actual.clear();
        mounted.read_file_to_writer(&sibling, &mut actual).unwrap();
        assert_eq!(actual, sibling_bytes);
        return;
    }
    assert!(!trace.lock().unwrap().iter().any(|&op| matches!(
        op,
        crate::scsi::cdb::opcode::WRITE_6
            | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
            | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
    )));
}

/// Exercise the actual native and S3 routers against a fenced simulated
/// writer, including the checked publication and subsequent catalog reads.
#[cfg(test)]
pub(crate) async fn fixture_http_deferred_singleton(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    files: Arc<FileService>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    size: usize,
    conditions: bool,
    range_mode: bool,
    rename_mode: bool,
    recreate: bool,
    shared_lifecycle: bool,
    shared_deferred_published: bool,
    copy_frame_bytes: Option<usize>,
) {
    use axum::body::Body;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use http_body_util::BodyExt;
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;
    use sha2::{Digest, Sha256};

    let (events, received) = mpsc::channel();
    let (send, requests) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    let raw = library.drive_as(0, u32::from(owner.claim.node));
    let raw = if range_mode {
        raw.fixture_without_medium_token()
    } else {
        raw
    };
    let trace = raw.fixture_command_log_handle();
    raw.start_timing(Instant::now());
    let timing = raw.fixture_timing_handle();
    let local_node = u64::from(owner.claim.node);
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: local_node,
            executor: Some(super::state::Executor {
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
    let observed_library = library.clone();
    let worker_owner = owner.clone();
    let worker_files = files.clone();
    let worker = std::thread::Builder::new()
        .name("http-deferred-fixture".into())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let permit = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(600);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permit.renew(worker_owner.claim.round, phase, deadline));
            }
            let node = worker_owner.claim.node;
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                let device = library.drive_as(0, u32::from(node));
                Ok(Box::new(if range_mode {
                    device.fixture_without_medium_token()
                } else {
                    device
                }))
            });
            let device =
                GuardedTransport::new(Box::new(raw), permit.clone(), worker_owner.claim.round);
            reservation::verify_holder(&device, worker_owner.claim.reservation()).unwrap();
            let mut active = Worker::fenced_drive(worker_owner.claim, None, device);
            active.writer = Some(epoch);
            active.owner = Some(worker_owner.clone());
            active.onboarding_confirmed = true;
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
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let native = TowerToHyperService::new(
        super::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            routes.clone(),
            Default::default(),
            Default::default(),
            vec![drive.clone()],
            Default::default(),
        )
        .unwrap(),
    );
    let s3 = TowerToHyperService::new(super::http::s3::drive_write_router(
        catalog.clone(),
        routes,
        context,
        Default::default(),
        vec![drive],
        Default::default(),
    ));
    let bucket = super::http::s3::bucket_name(&serial, &pool.to_string());
    if shared_lifecycle || shared_deferred_published {
        let initial_shared_index = catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap();
        let request = |method, key: &str| {
            axum::http::Request::builder()
                .method(method)
                .uri(format!("/{bucket}/{key}"))
                .body(Body::empty())
                .unwrap()
        };
        let expect_file = |key: &str, size: usize, byte: u8| {
            let s3 = s3.clone();
            let head = request("HEAD", key);
            let get = request("GET", key);
            let mut expected = vec![byte; size];
            if key == "shared-1" {
                expected[100 << 10..].fill(0x44);
            }
            async move {
                let response = s3.call(head).await.unwrap();
                assert_eq!(response.status(), 200);
                assert_eq!(response.headers()["content-length"], size.to_string());
                let response = s3.call(get).await.unwrap();
                assert_eq!(response.status(), 200);
                assert_eq!(
                    axum::body::to_bytes(response.into_body(), size)
                        .await
                        .unwrap(),
                    expected
                );
            }
        };
        let expect_siblings = || async {
            expect_file("shared-1", 150 << 10, 0x22).await;
            expect_file("shared-2", 99, 0x33).await;
            expect_file("shared-3", 0, 0).await;
            let range = axum::http::Request::builder()
                .uri(format!("/{bucket}/shared-1"))
                .header("range", "bytes=102399-102400")
                .body(Body::empty())
                .unwrap();
            let response = s3.call(range).await.unwrap();
            assert_eq!(response.status(), 206);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 2).await.unwrap(),
                &[0x22, 0x44][..]
            );
        };
        expect_file("shared-0", (512 - 100) << 10, 0x11).await;
        expect_siblings().await;
        if shared_deferred_published {
            let response = s3
                .call(
                    axum::http::Request::builder()
                        .uri(format!("/{bucket}?list-type=2"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let data = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let list = String::from_utf8_lossy(&data);
            for key in ["shared-0", "shared-1", "shared-2", "shared-3"] {
                assert!(list.contains(&format!("<Key>{key}</Key>")));
            }
            let (done, stopped) = mpsc::channel();
            send.send(ExecRequest::Shutdown { done: Some(done) })
                .unwrap();
            stopped.recv_timeout(Duration::from_secs(120)).unwrap();
            worker.join().unwrap();
            assert_eq!(
                catalog
                    .observed_active_volume_index(&serial, owner.volume)
                    .await
                    .unwrap(),
                initial_shared_index
            );
            let commands = trace.lock().unwrap();
            assert!(!commands.iter().any(|&op| matches!(
                op,
                crate::scsi::cdb::opcode::WRITE_6
                    | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                    | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
            )));
            return;
        }
        let replacement = vec![0x44; 4096];
        let response = s3
            .call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("/{bucket}/shared-0"))
                    .header("content-length", replacement.len())
                    .header(
                        "x-amz-content-sha256",
                        format!("{:x}", Sha256::digest(&replacement)),
                    )
                    .body(Body::from(replacement))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
        expect_file("shared-0", 4096, 0x44).await;
        expect_siblings().await;
        let response = s3.call(request("DELETE", "shared-1")).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 204, "{}", String::from_utf8_lossy(&body));
        assert_eq!(
            s3.call(request("HEAD", "shared-1")).await.unwrap().status(),
            404
        );
        expect_file("shared-0", 4096, 0x44).await;
        expect_file("shared-2", 99, 0x33).await;
        expect_file("shared-3", 0, 0).await;
        let response = s3
            .call(
                axum::http::Request::builder()
                    .uri(format!("/{bucket}?list-type=2"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let list = String::from_utf8_lossy(&body);
        assert!(list.contains("<Key>shared-0</Key>") && list.contains("<Key>shared-2</Key>"));
        assert!(!list.contains("<Key>shared-1</Key>"));
        let (done, stopped) = mpsc::channel();
        send.send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(120)).unwrap();
        worker.join().unwrap();
        let device = observed_library.drive_as(0, u32::from(owner.claim.node));
        let mounted = crate::ltfs::volume::LtfsVolume::mount(&device).unwrap();
        for (key, expected) in [
            ("shared-0", vec![0x44; 4096]),
            ("shared-2", vec![0x33; 99]),
            ("shared-3", vec![]),
        ] {
            let mut actual = Vec::new();
            mounted.read_file_to_writer(key, &mut actual).unwrap();
            assert_eq!(actual, expected);
        }
        assert!(mounted.index().find_file("shared-1").is_none());
        return;
    }
    let path = "/native-aligned";
    let query = format!("pool={pool}&path={}", URL_SAFE_NO_PAD.encode(path));
    let native_url = format!("/v1/fdb/files/{serial}?{query}");
    let prepare_url = format!("/v1/fdb/uploads/{serial}/prepare?{query}");
    let s3_url = format!("/{bucket}/s3-aligned");

    // Repeated immutable records exercise the existing bounded 8 MiB batching
    // over 256 MiB without allocating a separate entire HTTP request body.
    let record_bytes = crate::tape::commands::BATCH_RECORD_BYTES;
    let record = if copy_frame_bytes.is_some() {
        // Two distinguishable physical records and non-uniform content catch
        // both within-record corruption and a skipped/repeated primed record.
        bytes::Bytes::from(
            (0..2 * record_bytes)
                .map(|i| ((i % 251) ^ (i / record_bytes)) as u8)
                .collect::<Vec<_>>(),
        )
    } else {
        bytes::Bytes::from(vec![0x6b; record_bytes])
    };
    let records = size / record.len();
    let tail = size % record.len();
    let mut sha = Sha256::new();
    for _ in 0..records {
        sha.update(&record);
    }
    sha.update(&record[..tail]);
    let digest = format!("{:x}", sha.finalize());
    let frame_bytes = copy_frame_bytes.unwrap_or(record.len());
    // Keep frames borrowing the original test allocation, including frames
    // that cross a physical-record (or repeated-pattern) boundary.
    let frames = if copy_frame_bytes.is_some() {
        bytes::Bytes::from([record.as_ref(), record.as_ref()].concat())
    } else {
        record.clone()
    };
    let body = || {
        let frames = frames.clone();
        let pattern = record.len();
        Body::from_stream(futures_util::stream::iter(
            (0..size).step_by(frame_bytes).map(move |offset| {
                let start = offset % pattern;
                Ok::<_, std::io::Error>(frames.slice(start..start + frame_bytes.min(size - offset)))
            }),
        ))
    };
    #[cfg(feature = "hardware-fault-tests")]
    let assert_copy_budget = |label: &str| {
        if copy_frame_bytes.is_some() {
            let counts = crate::daemon::write_perf_fixture::finish();
            println!("COPY_AUDIT {label} frames={frame_bytes} size={size} {counts}");
            assert_eq!(
                counts["receive_overflow_copy"]["bytes"].as_u64().unwrap()
                    + counts["direct_reader_copy"]["bytes"].as_u64().unwrap(),
                size as u64,
                "one application payload copy for {label}"
            );
        }
    };
    let prepare = |sha: Option<&str>| {
        let mut value = serde_json::json!({
            "operation":uuid::Uuid::new_v4(), "size":size, "previous":null, "barcode":null
        });
        if let Some(sha) = sha {
            value["sha256"] = serde_json::json!(sha);
        }
        axum::http::Request::builder()
            .method("POST")
            .uri(&prepare_url)
            .body(Body::from(value.to_string()))
            .unwrap()
    };
    for sha in [None, Some("bad")] {
        assert_eq!(native.call(prepare(sha)).await.unwrap().status(), 400);
    }
    if size == 0 {
        let wrong_sha = "00".repeat(32);
        assert_eq!(
            native
                .call(prepare(Some(&wrong_sha)))
                .await
                .unwrap()
                .status(),
            400
        );
        let wrong = axum::http::Request::builder()
            .method("PUT")
            .uri(&s3_url)
            .header("content-length", 0)
            .header("x-amz-content-sha256", &wrong_sha)
            .body(Body::empty())
            .unwrap();
        assert_eq!(s3.call(wrong).await.unwrap().status(), 400);
    }
    let response = native.call(prepare(Some(&digest))).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    let prepared: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let metadata = prepared["metadata"].as_str().unwrap();
    let put_native_with = |data| {
        axum::http::Request::builder()
            .method("PUT")
            .uri(&native_url)
            .header("content-length", size)
            .header("x-tapers-fdb-write", metadata)
            .body(data)
            .unwrap()
    };
    let put_native = || put_native_with(body());
    if size == 150 << 10 {
        let before = trace.lock().unwrap().len();
        let rejected = native
            .call(put_native_with(Body::from(vec![0x5a; size])))
            .await
            .unwrap();
        assert!(!rejected.status().is_success());
        let wrong = axum::http::Request::builder()
            .method("PUT")
            .uri(&s3_url)
            .header("content-length", size)
            .header("x-amz-content-sha256", &digest)
            .body(Body::from(vec![0x5a; size]))
            .unwrap();
        let rejected = s3.call(wrong).await.unwrap();
        assert!(!rejected.status().is_success());
        let commands = trace.lock().unwrap();
        assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_6));
        assert!(!commands[before..].contains(&crate::scsi::cdb::opcode::WRITE_FILEMARKS_6));
    }
    let initial_index = catalog
        .observed_active_volume_index(&serial, owner.volume)
        .await
        .unwrap();
    let barrier_base = trace
        .lock()
        .unwrap()
        .iter()
        .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
        .count();
    let trace_start = || timing.lock().unwrap().as_ref().unwrap().1.len();
    let assert_body_commands = |start| {
        use crate::scsi::cdb::{self, opcode};
        let guard = timing.lock().unwrap();
        let commands = &guard.as_ref().unwrap().1[start..];
        let writes: Vec<_> = commands
            .iter()
            .filter(|c| c.cdb[0] == opcode::WRITE_6)
            .collect();
        assert_eq!(
            writes.iter().map(|c| c.requested_bytes).sum::<usize>(),
            size
        );
        assert!(writes.iter().all(|c| {
            c.status == Some(0)
                && c.transferred_bytes == Some(c.requested_bytes)
                && c.requested_bytes <= 8 << 20
        }));
        let barriers: Vec<_> = commands
            .iter()
            .filter(|c| c.cdb[0] == opcode::WRITE_FILEMARKS_6)
            .collect();
        assert_eq!(barriers.len(), usize::from(size != 0));
        assert!(barriers.iter().all(|c| c.cdb == cdb::write_filemarks(0)));
        assert!(!commands.iter().any(|c| c.cdb[0] == opcode::WRITE_ATTRIBUTE));
        println!(
            "foreground PUT size={size}, writes={}, barriers={}",
            writes.len(),
            barriers.len()
        );
    };
    let native_start = trace_start();
    if range_mode {
        let range_url = format!("/v1/fdb/range-uploads/{serial}?{query}");
        let span = size / 3;
        let mut part_sha = Sha256::new();
        for _ in 0..span / record.len() {
            part_sha.update(&record);
        }
        let part_sha = format!("{:x}", part_sha.finalize());
        let plan: Vec<_> = (0..3)
            .map(|index| {
                serde_json::json!({
                    "start": index * span, "end": (index + 1) * span, "sha256":part_sha,
                })
            })
            .collect();
        let response = native
            .call(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(&range_url)
                    .header("x-tapers-fdb-write", metadata)
                    .header("x-tapers-range-mode", "concurrent-v1")
                    .header(
                        "x-tapers-range-plan",
                        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&plan).unwrap()),
                    )
                    .header("content-length", 0)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let raw = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 202, "{}", String::from_utf8_lossy(&raw));
        let session: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let session = session["session"].as_str().unwrap();
        let part = |index| {
            let record = record.clone();
            let frames = span / record.len();
            axum::http::Request::builder()
                .method("PUT")
                .uri(&range_url)
                .header("x-tapers-fdb-write", metadata)
                .header("x-tapers-range-mode", "concurrent-v1")
                .header("x-tapers-range-session", session)
                .header(
                    "content-range",
                    format!("bytes {}-{}/{size}", index * span, (index + 1) * span - 1),
                )
                .header("content-length", span)
                .body(Body::from_stream(futures_util::stream::iter(
                    (0..frames).map(move |_| Ok::<_, std::io::Error>(record.clone())),
                )))
                .unwrap()
        };
        let head = || {
            axum::http::Request::builder()
                .method("HEAD")
                .uri(format!("/{bucket}/native-aligned"))
                .body(Body::empty())
                .unwrap()
        };
        let write_count = || {
            trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                .count()
        };
        let before = write_count();
        #[cfg(feature = "hardware-fault-tests")]
        crate::daemon::write_perf_fixture::start();
        let second = tokio::spawn(native.call(part(1)));
        let status_request = || {
            axum::http::Request::builder()
                .method("GET")
                .uri(&range_url)
                .header("x-tapers-fdb-write", metadata)
                .header("x-tapers-range-mode", "concurrent-v1")
                .header("x-tapers-range-session", session)
                .body(Body::empty())
                .unwrap()
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let response = native.call(status_request()).await.unwrap();
                let data = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                let status: serde_json::Value = serde_json::from_slice(&data).unwrap();
                if status["parts"][1]["status"] == "receiving" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(write_count(), before);
        assert_eq!(s3.call(head()).await.unwrap().status(), 404);
        let first = tokio::spawn(native.call(part(0)));
        assert_eq!(first.await.unwrap().unwrap().status(), 202);
        assert_eq!(second.await.unwrap().unwrap().status(), 202);
        tokio::time::timeout(Duration::from_secs(10), async {
            while write_count() == before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // Queue an ordinary short PUT while the Range object is waiting for
        // its final part. Both must preserve independent logical versions.
        assert_eq!(s3.call(head()).await.unwrap().status(), 404);
        let ready_bytes = bytes::Bytes::from(vec![0x71; 150 << 10]);
        let short_sha = format!("{:x}", Sha256::digest(&ready_bytes));
        let (sent, received) = tokio::sync::oneshot::channel();
        let mut chunks = [Some(Ok::<_, std::io::Error>(ready_bytes.clone())), None].into_iter();
        let mut sent = Some(sent);
        let body =
            Body::from_stream(futures_util::stream::iter(std::iter::from_fn(
                move || match chunks.next() {
                    Some(Some(chunk)) => Some(chunk),
                    _ => {
                        if let Some(sent) = sent.take() {
                            let _ = sent.send(());
                        }
                        None
                    }
                },
            )));
        let ordinary = tokio::spawn(
            s3.call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("/{bucket}/mixed-short"))
                    .header("content-length", ready_bytes.len())
                    .header("x-amz-content-sha256", &short_sha)
                    .body(body)
                    .unwrap(),
            ),
        );
        tokio::time::timeout(Duration::from_secs(5), received)
            .await
            .unwrap()
            .unwrap();
        // The producer has delivered the complete object while Range still
        // owns the actor. The final lane permits the group to finish.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(native.call(part(2)).await.unwrap().status(), 202);
        let response = ordinary.await.unwrap().unwrap();
        let status = response.status();
        let data = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status} {}",
            String::from_utf8_lossy(&data)
        );
        assert_eq!(
            trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                .count(),
            barrier_base + 1
        );
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if s3.call(head()).await.unwrap().status() == 200 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        // Count only this mixed group, before any following PUTs. Each
        // range frame fits one record and the short PUT fits one frame.
        #[cfg(feature = "hardware-fault-tests")]
        {
            let counts = crate::daemon::write_perf_fixture::finish();
            let bytes = size + ready_bytes.len();
            println!("MIXED_COPY_AUDIT size={bytes} {counts}");
            assert_eq!(counts["receive_overflow_copy"]["bytes"], 0);
            assert_eq!(counts["direct_reader_copy"]["bytes"], bytes);
        }
    } else {
        #[cfg(feature = "hardware-fault-tests")]
        if copy_frame_bytes.is_some() {
            crate::daemon::write_perf_fixture::start();
        }
        let response = native.call(put_native()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status} {}",
            String::from_utf8_lossy(&bytes)
        );
        #[cfg(feature = "hardware-fault-tests")]
        assert_copy_budget("native");
    }
    if !range_mode {
        assert_body_commands(native_start);
    }
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap(),
        initial_index
    );
    if range_mode || size == 256 << 20 {
        let followers = if range_mode {
            vec![0, 0, 150 << 10, 8 << 20]
        } else {
            vec![crate::tape::commands::BATCH_RECORD_BYTES]
        };
        let prior_barriers = trace
            .lock()
            .unwrap()
            .iter()
            .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
            .count();
        let mut body_groups = 0;
        for (index, size) in followers.into_iter().enumerate() {
            let second = bytes::Bytes::from(vec![0x71; size]);
            body_groups += usize::from(size != 0);
            let request = axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/{bucket}/continuous-{index}"))
                .header("content-length", second.len())
                .header(
                    "x-amz-content-sha256",
                    format!("{:x}", Sha256::digest(&second)),
                )
                .body(Body::from(second))
                .unwrap();
            let response = s3.call(request).await.unwrap();
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            assert!(
                status.is_success(),
                "{status} {}",
                String::from_utf8_lossy(&bytes)
            );
            assert_eq!(
                catalog
                    .observed_active_volume_index(&serial, owner.volume)
                    .await
                    .unwrap(),
                initial_index
            );
        }
        if range_mode {
            // The Range+ordinary group and four following originals
            // occupy six of the sixteen live member slots.
            for index in 6..crate::managed_catalog::MAX_DEFERRED_GROUP_FILES {
                let request = axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("/{bucket}/bounded-{index}"))
                    .header("content-length", 0)
                    .header("x-amz-content-sha256", format!("{:x}", Sha256::digest([])))
                    .body(Body::empty())
                    .unwrap();
                let response = s3.call(request).await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                assert!(
                    status.is_success(),
                    "{status} {}",
                    String::from_utf8_lossy(&bytes)
                );
            }
            let before = trace.lock().unwrap().len();
            let data = bytes::Bytes::from_static(b"new original exceeds the live member budget");
            let request = axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/{bucket}/over-budget"))
                .header("content-length", data.len())
                .header(
                    "x-amz-content-sha256",
                    format!("{:x}", Sha256::digest(&data)),
                )
                .body(Body::from(data))
                .unwrap();
            assert_eq!(s3.call(request).await.unwrap().status(), 503);
            let commands = trace.lock().unwrap();
            assert!(!commands[before..].iter().any(|&op| matches!(
                op,
                crate::scsi::cdb::opcode::WRITE_6
                    | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                    | crate::scsi::cdb::opcode::WRITE_ATTRIBUTE
            )));
        }
        let commands = trace.lock().unwrap();
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)
                .count(),
            prior_barriers + body_groups
        );
        assert!(!commands.contains(&crate::scsi::cdb::opcode::WRITE_ATTRIBUTE));
    }
    if size == 256 << 20 {
        // Continuously requested catalog reads must not start ordinary index or MAM work.
        let until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < until {
            let request = axum::http::Request::builder()
                .method("GET")
                .uri(format!("/{bucket}/native-aligned"))
                .header("range", "bytes=0-1023")
                .body(Body::empty())
                .unwrap();
            let response = s3.call(request).await.unwrap();
            assert_eq!(response.status(), 206);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .len(),
                1024
            );
            assert_eq!(
                catalog
                    .observed_active_volume_index(&serial, owner.volume)
                    .await
                    .unwrap(),
                initial_index
            );
            assert!(
                !trace
                    .lock()
                    .unwrap()
                    .contains(&crate::scsi::cdb::opcode::WRITE_ATTRIBUTE)
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let settled = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let index = catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap();
            if index != initial_index {
                break index;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(settled.generation, initial_index.generation + 1);
    assert!(settled.incremental);
    assert!(
        trace
            .lock()
            .unwrap()
            .contains(&crate::scsi::cdb::opcode::WRITE_ATTRIBUTE)
    );
    let mut crc32 = crc32fast::Hasher::new();
    for _ in 0..records {
        crc32.update(&record);
    }
    crc32.update(&record[..tail]);
    let crc32 = base64::engine::general_purpose::STANDARD.encode(crc32.finalize().to_be_bytes());
    let before_invalid = trace.lock().unwrap().clone();
    let s3_operation = uuid::Uuid::new_v4().to_string();
    let put_s3 = |sha: Option<&str>| {
        let mut req = axum::http::Request::builder()
            .method("PUT")
            .uri(&s3_url)
            .header("content-length", size)
            .header("x-tapers-operation", &s3_operation)
            .header("if-none-match", "*")
            .header("x-amz-checksum-crc32", &crc32)
            .header("x-amz-sdk-checksum-algorithm", "CRC32");
        if let Some(sha) = sha {
            req = req.header("x-amz-content-sha256", sha);
        }
        req.body(body()).unwrap()
    };
    for sha in [None, Some("UNSIGNED-PAYLOAD"), Some("bad")] {
        assert_eq!(s3.call(put_s3(sha)).await.unwrap().status(), 400);
    }
    for opcode in [
        crate::scsi::cdb::opcode::WRITE_6,
        crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
    ] {
        assert_eq!(
            trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == opcode)
                .count(),
            before_invalid.iter().filter(|&&op| op == opcode).count()
        );
    }
    let s3_start = trace_start();
    #[cfg(feature = "hardware-fault-tests")]
    if copy_frame_bytes.is_some() {
        crate::daemon::write_perf_fixture::start();
    }
    let response = s3.call(put_s3(Some(&digest))).await.unwrap();
    let original_etag = response.headers()["etag"].clone();
    let original_identity = response.headers()["x-tapers-fdb-write"].clone();
    assert_eq!(response.headers()["x-amz-checksum-crc32"], crc32);
    assert_eq!(response.headers()["x-tapers-operation"], s3_operation);
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    #[cfg(feature = "hardware-fault-tests")]
    assert_copy_budget("s3");

    assert_body_commands(s3_start);
    // The retry knows only the client-generated operation. It uses the
    // original If-None-Match after the initial response has been discarded.
    let before_replay = trace.lock().unwrap().clone();
    let replay = s3.call(put_s3(Some(&digest))).await.unwrap();
    assert_eq!(replay.status(), 200);
    assert_eq!(replay.headers()["etag"], original_etag);
    assert_eq!(replay.headers()["x-tapers-fdb-write"], original_identity);
    assert_eq!(replay.headers()["x-amz-checksum-crc32"], crc32);
    let mut wrong_condition = put_s3(Some(&digest));
    wrong_condition.headers_mut().remove("if-none-match");
    assert_eq!(s3.call(wrong_condition).await.unwrap().status(), 409);
    let mut wrong_path = put_s3(Some(&digest));
    *wrong_path.uri_mut() = format!("/{bucket}/wrong-operation-path").parse().unwrap();
    assert_eq!(s3.call(wrong_path).await.unwrap().status(), 409);
    let mut wrong_metadata = put_s3(Some(&digest));
    wrong_metadata
        .headers_mut()
        .insert("x-amz-meta-replay", "changed".parse().unwrap());
    assert_eq!(s3.call(wrong_metadata).await.unwrap().status(), 409);
    assert_eq!(trace.lock().unwrap().as_slice(), before_replay.as_slice());

    for key in ["native-aligned", "s3-aligned"] {
        let uri = format!("/{bucket}/{key}");
        let request = |method| {
            axum::http::Request::builder()
                .method(method)
                .uri(&uri)
                .body(Body::empty())
                .unwrap()
        };
        let head = s3.call(request("HEAD")).await.unwrap();
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers()["content-length"], size.to_string());
        let response = s3.call(request("GET")).await.unwrap();
        assert_eq!(response.status(), 200);
        let mut data = response.into_body();
        let mut read_sha = Sha256::new();
        let mut read_bytes = 0;
        while let Some(frame) = data.frame().await {
            let bytes = frame.unwrap().into_data().unwrap();
            read_bytes += bytes.len();
            read_sha.update(bytes);
        }
        assert_eq!(read_bytes, size);
        assert_eq!(format!("{:x}", read_sha.finalize()), digest);
        let catalog_path =
            crate::managed_catalog::pool_catalog_path(pool, format!("/{key}").as_bytes()).unwrap();
        let source = catalog
            .resolve_active_read_source_for_drive(&serial, &catalog_path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            source.copy().origin,
            crate::managed_catalog::CopyOrigin::DeferredBody { .. }
        ));
        assert_eq!(source.metadata().head.version, 1);
    }
    if range_mode || size == 256 << 20 {
        let checks = if range_mode {
            vec![
                ("mixed-short", 150 << 10),
                ("continuous-0", 0),
                ("continuous-1", 0),
                ("continuous-2", 150 << 10),
                ("continuous-3", 8 << 20),
            ]
        } else {
            vec![("continuous-0", crate::tape::commands::BATCH_RECORD_BYTES)]
        };
        for (key, size) in checks {
            let response = s3
                .call(
                    axum::http::Request::builder()
                        .uri(format!("/{bucket}/{key}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), size)
                    .await
                    .unwrap(),
                vec![0x71; size]
            );
        }
    }
    let list = s3
        .call(
            axum::http::Request::builder()
                .uri(format!("/{bucket}?list-type=2"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), 200);
    let list = axum::body::to_bytes(list.into_body(), 65536).await.unwrap();
    let list = String::from_utf8_lossy(&list);
    assert!(list.contains("<Key>native-aligned</Key>") && list.contains("<Key>s3-aligned</Key>"));
    if range_mode {
        assert!(
            list.contains("<Key>mixed-short</Key>") && list.contains("<Key>continuous-2</Key>")
        );
    }
    if size == 256 << 20 {
        assert!(list.contains("<Key>continuous-0</Key>"));
    }
    let replay = native.call(put_native()).await.unwrap();
    assert!(replay.status().is_success());

    // Each subsequent original in the conditions fixture waits for ordinary
    // idle maintenance. It never induces a synchronous index checkpoint.
    let await_idle = |generation| {
        let catalog = catalog.clone();
        let serial = serial.clone();
        let volume = owner.volume;
        async move {
            tokio::time::timeout(Duration::from_secs(120), async {
                loop {
                    let index = catalog
                        .observed_active_volume_index(&serial, volume)
                        .await
                        .unwrap();
                    if index.generation >= generation {
                        assert_eq!(index.generation, generation);
                        break index;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    if conditions {
        await_idle(settled.generation + 1).await;
        // The same ordinary-build actor must handle overwrite, conditional
        // rejection and private implicit parent plans through deferred publication.
        let replacement = bytes::Bytes::from(vec![0x38; crate::tape::commands::BATCH_RECORD_BYTES]);
        let replacement_sha = format!("{:x}", Sha256::digest(&replacement));
        let head = s3
            .call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(&s3_url)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let etag = head.headers()["etag"].to_str().unwrap().to_owned();
        let put = |url: &str, condition: Option<(&str, &str)>| {
            let mut builder = axum::http::Request::builder()
                .method("PUT")
                .uri(url)
                .header("content-length", replacement.len())
                .header("x-amz-content-sha256", &replacement_sha);
            if let Some((name, value)) = condition {
                builder = builder.header(name, value);
            }
            builder.body(Body::from(replacement.clone())).unwrap()
        };
        for condition in [("if-none-match", "*"), ("if-match", "\"does-not-match\"")] {
            let before = trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                .count();
            let response = s3.call(put(&s3_url, Some(condition))).await.unwrap();
            assert_eq!(response.status(), 412);
            let after = trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                .count();
            assert_eq!(before, after);
        }
        let response = s3
            .call(put(&s3_url, Some(("if-match", &etag))))
            .await
            .unwrap();
        let replacement_etag = response.headers()["etag"].clone();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        // The replacement removes its previous physical file in the staged
        // directory; its published debt occupies zero additional file slots.
        assert_eq!(
            catalog
                .fixture_occupied_files(&serial, route, owner.volume)
                .await
                .unwrap(),
            2
        );
        let before = trace
            .lock()
            .unwrap()
            .iter()
            .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
            .count();
        let original_replay = s3.call(put_s3(Some(&digest))).await.unwrap();
        assert_eq!(original_replay.status(), 200);
        assert_eq!(original_replay.headers()["etag"], original_etag);
        assert_eq!(
            original_replay.headers()["x-tapers-fdb-write"],
            original_identity
        );
        assert_eq!(
            trace
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == crate::scsi::cdb::opcode::WRITE_6)
                .count(),
            before
        );
        let current = s3
            .call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(&s3_url)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(current.headers()["etag"], replacement_etag);
        await_idle(settled.generation + 2).await;
        let failed_url = format!("/{bucket}/unpublished/parent/aligned");
        let failed = s3
            .call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(&failed_url)
                    .header("content-length", replacement.len())
                    .header("x-amz-content-sha256", &replacement_sha)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!failed.status().is_success());
        for path in [
            "/unpublished",
            "/unpublished/parent",
            "/unpublished/parent/aligned",
        ] {
            let catalog_path =
                crate::managed_catalog::pool_catalog_path(pool, path.as_bytes()).unwrap();
            assert!(
                catalog
                    .resolve_active_attributes_for_route(&serial, &catalog_path, route, 1 << 20)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        let nested_url = format!("/{bucket}/implicit/parent/aligned");
        let response = s3
            .call(put(&nested_url, Some(("if-none-match", "*"))))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        for (key, url, version) in [
            ("s3-aligned", s3_url.as_str(), 2),
            ("implicit/parent/aligned", nested_url.as_str(), 1),
        ] {
            let response = s3
                .call(
                    axum::http::Request::builder()
                        .uri(url)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let actual = axum::body::to_bytes(response.into_body(), replacement.len())
                .await
                .unwrap();
            assert_eq!(actual, replacement);
            let catalog_path =
                crate::managed_catalog::pool_catalog_path(pool, format!("/{key}").as_bytes())
                    .unwrap();
            let source = catalog
                .resolve_active_read_source_for_drive(&serial, &catalog_path, route, &owner)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(source.metadata().head.version, version);
            assert!(matches!(
                source.copy().origin,
                crate::managed_catalog::CopyOrigin::DeferredBody { .. }
            ));
        }
        await_idle(settled.generation + 3).await;
        let prepare_replacement = native.call(axum::http::Request::builder()
        .method("POST").uri(&prepare_url)
        .body(Body::from(serde_json::json!({
            "operation":uuid::Uuid::new_v4(), "size":replacement.len() * 2,
            "previous":1, "barcode":null,
            "sha256":format!("{:x}", Sha256::new().chain_update(&replacement).chain_update(&replacement).finalize()),
        }).to_string())).unwrap()).await.unwrap();
        assert_eq!(prepare_replacement.status(), 200);
        let prepared: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(prepare_replacement.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        let replacement_metadata = prepared["metadata"].as_str().unwrap();
        let identity: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(replacement_metadata).unwrap()).unwrap();
        let request_identity = crate::managed_catalog::ActiveFileRequest {
            namespace: identity["namespace"].as_str().unwrap().parse().unwrap(),
            parent: identity["parent"].as_str().unwrap().parse().unwrap(),
            parent_path: b"/".to_vec(),
            name: b"native-aligned".to_vec(),
            file_id: identity["file"].as_str().unwrap().parse().unwrap(),
            expected_version: Some(1),
            operation_id: identity["operation"].as_str().unwrap().parse().unwrap(),
            request_epoch: identity["epoch"].as_u64().unwrap(),
            library_serial: serial.clone(),
            pool_id: Some(pool),
            barcode: None,
            expected_size: (replacement.len() * 2) as u64,
            expected_digest: crate::managed_catalog::ContentDigest::Sha256(
                Sha256::new()
                    .chain_update(&replacement)
                    .chain_update(&replacement)
                    .finalize()
                    .into(),
            ),
        };
        let (release, wait) = tokio::sync::oneshot::channel();
        use futures_util::StreamExt;
        let second_record = replacement.clone();
        let stream = futures_util::stream::iter([Ok::<_, std::io::Error>(replacement.clone())])
            .chain(futures_util::stream::once(async move {
                wait.await.unwrap();
                Ok::<_, std::io::Error>(second_record)
            }));
        let request = axum::http::Request::builder()
            .method("PUT")
            .uri(&native_url)
            .header("content-length", replacement.len() * 2)
            .header("x-tapers-fdb-write", replacement_metadata)
            .body(Body::from_stream(stream))
            .unwrap();
        let old_path = crate::managed_catalog::pool_catalog_path(pool, path.as_bytes()).unwrap();
        let before = catalog
            .resolve_active_read_source_for_drive(&serial, &old_path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        let check_old = async {
            // Hold the final record until FDB confirms the replacement's original
            // reservation. The old appearance is still authoritative at this point.
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    if catalog
                        .active_file_attempt(&request_identity, route)
                        .await
                        .unwrap()
                        .is_some()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let during = catalog
                .resolve_active_read_source_for_drive(&serial, &old_path, route, &owner)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(during.metadata().head, before.metadata().head);
            release.send(()).unwrap();
        };
        let (response, ()) = tokio::join!(native.call(request), check_old);
        let response = response.unwrap();
        let status = response.status();
        let response_body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 201, "{}", String::from_utf8_lossy(&response_body));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&response_body).unwrap()["version"],
            2
        );
        let after = catalog
            .resolve_active_read_source_for_drive(&serial, &old_path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.metadata().head.version, 2);
        let original_replay = native.call(put_native()).await.unwrap();
        let original_status = original_replay.status();
        let original_body = axum::body::to_bytes(original_replay.into_body(), 8192)
            .await
            .unwrap();
        assert!(
            original_status.is_success(),
            "{original_status} {}",
            String::from_utf8_lossy(&original_body)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&original_body).unwrap()["version"],
            1
        );
        assert_eq!(
            catalog
                .resolve_active_read_source_for_drive(&serial, &old_path, route, &owner)
                .await
                .unwrap()
                .unwrap()
                .metadata()
                .head,
            after.metadata().head
        );
    }
    if rename_mode {
        let source_path =
            crate::managed_catalog::pool_catalog_path(pool, b"/native-aligned").unwrap();
        let target_path = crate::managed_catalog::pool_catalog_path(pool, b"/renamed").unwrap();
        let original = catalog
            .resolve_active_read_source_for_drive(&serial, &source_path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        // Distinguish actual body records from DP/IP XML writes. Metadata
        // operations may append indexes but never duplicate the original data.
        let body_records = || {
            use crate::scsi::onboarding_test_fixture::LogicalObject;
            observed_library
                .cartridge(&original.placement().barcode)
                .unwrap()
                .partitions
                .iter()
                .flat_map(|part| &part.objects)
                .filter(|object| {
                    matches!(object, LogicalObject::Record(bytes)
                    if bytes.len() == size && bytes.iter().all(|&byte| byte == 0x6b))
                })
                .count()
        };
        let body_records_before = body_records();
        assert_eq!(body_records_before, 2);
        let receipt_url = format!("/v1/fdb/upload-receipts/{serial}?{query}");
        let original_receipt = || {
            let request = axum::http::Request::builder()
                .uri(&receipt_url)
                .header("x-tapers-fdb-write", metadata)
                .body(Body::empty())
                .unwrap();
            let response = native.call(request);
            async move {
                let response = response.await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
                bytes
            }
        };
        let receipt_before = original_receipt().await;
        let token = uuid::Uuid::new_v4().to_string();
        let rename = |token: &str, condition: Option<&str>| {
            let mut request = axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/{bucket}/renamed?renameObject"))
                .header("x-amz-rename-source", format!("{bucket}/native-aligned"))
                .header("x-amz-client-token", token)
                .header("content-length", 0);
            if let Some(condition) = condition {
                request = request.header("x-amz-rename-source-if-match", condition);
            }
            request.body(Body::empty()).unwrap()
        };
        let rejected = s3
            .call(rename(
                &uuid::Uuid::new_v4().to_string(),
                Some("\"invalid\""),
            ))
            .await
            .unwrap();
        assert_eq!(rejected.status(), 412);
        assert_eq!(
            catalog
                .resolve_active_read_source_for_drive(&serial, &source_path, route, &owner)
                .await
                .unwrap()
                .unwrap()
                .metadata()
                .head,
            original.metadata().head
        );
        assert!(
            catalog
                .resolve_active_read_source_for_drive(&serial, &target_path, route, &owner)
                .await
                .unwrap()
                .is_none()
        );
        crate::managed_catalog::ManagedCatalog::fixture_arm_rename_publication_failure(
            route.route.namespace,
        );
        let response = s3.call(rename(&token, None)).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        assert!(
            crate::managed_catalog::ManagedCatalog::fixture_rename_publication_failure_fired(
                route.route.namespace
            )
        );
        assert_eq!(s3.call(rename(&token, None)).await.unwrap().status(), 200);
        assert_eq!(
            s3.call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/{bucket}/native-aligned"))
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
            404
        );
        let target = catalog
            .resolve_active_read_source_for_drive(&serial, &target_path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        let mut expected = original.copy().clone();
        expected.version += 1;
        assert_eq!(target.copy(), &expected);
        assert_eq!(target.metadata().id, original.metadata().id);
        assert_ne!(
            target.metadata().head.copy_id,
            original.metadata().head.copy_id
        );
        assert_eq!(target.source, original.source);
        let response = s3
            .call(
                axum::http::Request::builder()
                    .method("HEAD")
                    .uri(format!("/{bucket}/renamed"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-length"], size.to_string());
        for (range, start, end) in [(None, 0, size), (Some("bytes=1-15"), 1, 16)] {
            let mut request = axum::http::Request::builder().uri(format!("/{bucket}/renamed"));
            if let Some(range) = range {
                request = request.header("range", range);
            }
            let response = s3.call(request.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), if range.is_some() { 206 } else { 200 });
            let bytes = axum::body::to_bytes(response.into_body(), size)
                .await
                .unwrap();
            assert_eq!(bytes.as_ref(), vec![0x6b; end - start]);
        }
        let response = s3
            .call(
                axum::http::Request::builder()
                    .uri(format!("/{bucket}?list-type=2"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let list = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let list = String::from_utf8_lossy(&list);
        assert!(list.contains("<Key>renamed</Key>") && !list.contains("<Key>native-aligned</Key>"));
        let replay = native.call(put_native()).await.unwrap();
        let status = replay.status();
        let bytes = axum::body::to_bytes(replay.into_body(), 8192)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status} {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["version"],
            1
        );

        // A second metadata publication through the native API inherits the
        // very same original body. Lose the first admission reply and resend
        // the exact canonical native request.
        let root = crate::managed_catalog::pool_catalog_path(pool, b"/").unwrap();
        let crate::managed_catalog::ResolvedPath::Directory { id, version, .. } = catalog
            .resolve_active_path_for_route(&serial, &root, route)
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("pool root must be a directory")
        };
        let revision = |inode, version| {
            serde_json::json!({
                "namespace":route.route.namespace, "inode":inode, "version":version
            })
        };
        let operation = uuid::Uuid::new_v4();
        let input = serde_json::json!({
            "version":1, "pool":pool, "operation":operation,
            "from":"/renamed", "to":"/native-renamed",
            "source":revision(target.metadata().id, target.metadata().head.version),
            "source_parent":revision(id, version), "destination_parent":revision(id, version),
            "target":null, "no_replace":true,
            "time":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
        });
        let namespace = route.route.namespace.to_string();
        let rename_base = format!("/v1/fdb/renames/{serial}");
        let response = native
            .call(
                axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("{rename_base}/prepare"))
                    .header("x-tapers-catalog-namespace", &namespace)
                    .body(Body::from(input.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let prepared: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let request = prepared["request"].to_string();
        let epoch = prepared["request"]["request_epoch"].as_u64().unwrap();
        let admit = || {
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("{rename_base}/requests"))
                .header("x-tapers-catalog-namespace", &namespace)
                .body(Body::from(request.clone()))
                .unwrap()
        };
        drop(native.call(admit()).await.unwrap());
        let response = native.call(admit()).await.unwrap();
        assert!(matches!(response.status().as_u16(), 200 | 202));
        let completed = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let response = native
                    .call(
                        axum::http::Request::builder()
                            .uri(format!("{rename_base}/requests/{epoch}/{operation}"))
                            .header("x-tapers-catalog-namespace", &namespace)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                match value["status"].as_str().unwrap() {
                    "completed" => break value,
                    "queued" | "prepared" | "writing" => {}
                    state => panic!("rename ended in {state}: {value}"),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(completed["result"]["source"]["version"], 3);
        let path = crate::managed_catalog::pool_catalog_path(pool, b"/native-renamed").unwrap();
        let renamed = catalog
            .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        expected.version += 1;
        assert_eq!(renamed.copy(), &expected);
        let response = s3
            .call(
                axum::http::Request::builder()
                    .uri(format!("/{bucket}/native-renamed"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), size)
                .await
                .unwrap()
                .as_ref(),
            vec![0x6b; size]
        );
        // The single-node metadata publication shares the same inheritance
        // preparation contract with rename.
        let operation = uuid::Uuid::new_v4();
        let node_base = format!("/v1/fdb/nodes/{serial}");
        let node_request = |suffix: &str, data: Body| {
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("{node_base}/{suffix}"))
                .header("x-tapers-catalog-namespace", &namespace)
                .body(data)
                .unwrap()
        };
        let input = serde_json::json!({
            "version":1, "pool":pool, "operation":operation,
            "path":"/native-renamed", "expected_version":3,
            "time":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            "mutation":{"kind":"change-metadata","readonly":true,"access_time":null,"modify_time":null}
        });
        let response = native
            .call(node_request("prepare", Body::from(input.to_string())))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let prepared: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let response = native
            .call(node_request(
                "requests",
                Body::from(prepared["request"].to_string()),
            ))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status} {}",
            String::from_utf8_lossy(&bytes)
        );
        let accepted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let epoch = accepted["epoch"].as_u64().unwrap();
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let response = native
                    .call(
                        axum::http::Request::builder()
                            .uri(format!("{node_base}/requests/{epoch}/{operation}"))
                            .header("x-tapers-catalog-namespace", &namespace)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                match value["status"].as_str().unwrap() {
                    "completed" => {
                        assert_eq!(value["result"]["version"], 4);
                        break;
                    }
                    "queued" | "prepared" | "writing" => {}
                    state => panic!("node change ended in {state}: {value}"),
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        expected.version += 1;
        let changed = catalog
            .resolve_active_read_source_for_drive(&serial, &path, route, &owner)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(changed.copy(), &expected);
        let response = s3
            .call(
                axum::http::Request::builder()
                    .uri(format!("/{bucket}/native-renamed"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), size)
                .await
                .unwrap()
                .as_ref(),
            vec![0x6b; size]
        );
        assert_eq!(body_records(), body_records_before);
        assert_eq!(original_receipt().await, receipt_before);
    }
    assert_eq!(std::fs::read_dir(files.spool_dir()).unwrap().count(), 0);
    let mut final_index = if rename_mode {
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap()
    } else {
        await_idle(settled.generation + if conditions { 4 } else { 1 }).await
    };
    if recreate {
        let receipt_url = format!("/v1/fdb/upload-receipts/{serial}?{query}");
        let original_receipt = || {
            let request = axum::http::Request::builder()
                .uri(&receipt_url)
                .header("x-tapers-fdb-write", metadata)
                .body(Body::empty())
                .unwrap();
            let response = native.call(request);
            async move {
                let response = response.await.unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
                bytes
            }
        };
        let original = original_receipt().await;
        let native_object = format!("/{bucket}/native-aligned");
        let namespace = route.route.namespace.to_string();
        let operation = uuid::Uuid::new_v4();
        let node_request = |uri: String, body: Body| {
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("x-tapers-catalog-namespace", &namespace)
                .body(body)
                .unwrap()
        };
        let prepare_unlink = native
            .call(node_request(
                format!("/v1/fdb/nodes/{serial}/prepare"),
                Body::from(serde_json::json!({
                    "version":1, "pool":pool, "operation":operation,
                    "path":path, "expected_version":1,
                    "time":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos,true),
                    "mutation":{"kind":"unlink"},
                }).to_string()),
            ))
            .await.unwrap();
        let status = prepare_unlink.status();
        let bytes = axum::body::to_bytes(prepare_unlink.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
        let prepared: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let accepted = native
            .call(node_request(
                format!("/v1/fdb/nodes/{serial}/requests"),
                Body::from(prepared["request"].to_string()),
            ))
            .await
            .unwrap();
        let status = accepted.status();
        let bytes = axum::body::to_bytes(accepted.into_body(), 8192)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status} {}",
            String::from_utf8_lossy(&bytes)
        );
        let accepted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let epoch = accepted["epoch"].as_u64().unwrap();
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                let response = native
                    .call(
                        axum::http::Request::builder()
                            .uri(format!(
                                "/v1/fdb/nodes/{serial}/requests/{epoch}/{operation}"
                            ))
                            .header("x-tapers-catalog-namespace", &namespace)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap();
                let receipt: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if receipt["status"] == "completed" {
                    assert_eq!(receipt["result"]["deleted"], true);
                    break;
                }
                assert_ne!(receipt["status"], "rejected", "{receipt}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();

        let object_request = |method: &str, uri: &str| {
            axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            s3.call(object_request("DELETE", &s3_url))
                .await
                .unwrap()
                .status(),
            204
        );
        for uri in [&native_object, &s3_url] {
            assert_eq!(
                s3.call(object_request("HEAD", uri)).await.unwrap().status(),
                404
            );
            assert_eq!(
                s3.call(object_request("GET", uri)).await.unwrap().status(),
                404
            );
        }
        let assert_listed = |expected: bool| {
            let s3 = s3.clone();
            let uri = format!("/{bucket}?list-type=2");
            async move {
                let response = s3
                    .call(
                        axum::http::Request::builder()
                            .uri(uri)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .unwrap();
                let list = String::from_utf8_lossy(&bytes);
                for key in ["native-aligned", "s3-aligned"] {
                    assert_eq!(
                        list.contains(&format!("<Key>{key}</Key>")),
                        expected,
                        "{list}"
                    );
                }
            }
        };
        assert_listed(false).await;
        assert_eq!(original_receipt().await, original);
        let replay = native.call(put_native()).await.unwrap();
        let status = replay.status();
        let bytes = axum::body::to_bytes(replay.into_body(), 8192)
            .await
            .unwrap();
        assert!(
            status.is_success(),
            "{status} {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["version"],
            1
        );
        assert_eq!(
            s3.call(object_request("HEAD", &native_object))
                .await
                .unwrap()
                .status(),
            404
        );

        let deletion_index = catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap();
        assert!(deletion_index.generation > final_index.generation);
        let replacement = bytes::Bytes::from_static(b"new appearance after unlink");
        let replacement_sha = format!("{:x}", Sha256::digest(&replacement));
        let prepare_recreate = |previous: Option<u64>| {
            axum::http::Request::builder()
                .method("POST")
                .uri(&prepare_url)
                .body(Body::from(
                    serde_json::json!({
                        "operation":uuid::Uuid::new_v4(), "size":replacement.len(),
                        "previous":previous, "barcode":null, "sha256":replacement_sha,
                    })
                    .to_string(),
                ))
                .unwrap()
        };
        assert!(
            !native
                .call(prepare_recreate(Some(1)))
                .await
                .unwrap()
                .status()
                .is_success()
        );
        let response = native.call(prepare_recreate(None)).await.unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let prepared: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            s3.call(object_request("HEAD", &native_object))
                .await
                .unwrap()
                .status(),
            404
        );
        let response = native
            .call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(&native_url)
                    .header("content-length", replacement.len())
                    .header("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap())
                    .body(Body::from(replacement.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, 201, "{}", String::from_utf8_lossy(&bytes));
        let first_recreate = await_idle(deletion_index.generation + 1).await;
        let s3_put = |name: &str, value: &str| {
            axum::http::Request::builder()
                .method("PUT")
                .uri(&s3_url)
                .header("content-length", replacement.len())
                .header("x-amz-content-sha256", &replacement_sha)
                .header(name, value)
                .body(Body::from(replacement.clone()))
                .unwrap()
        };
        assert_eq!(
            s3.call(s3_put("if-match", "*")).await.unwrap().status(),
            412
        );
        assert_eq!(
            s3.call(s3_put("if-none-match", "*"))
                .await
                .unwrap()
                .status(),
            200
        );
        let replay = native.call(put_native()).await.unwrap();
        assert!(replay.status().is_success());
        for uri in [&native_object, &s3_url] {
            let response = s3.call(object_request("HEAD", uri)).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.headers()["content-length"],
                replacement.len().to_string()
            );
            let response = s3.call(object_request("GET", uri)).await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), replacement.len())
                    .await
                    .unwrap(),
                replacement
            );
        }
        assert_listed(true).await;
        assert_eq!(original_receipt().await, original);
        final_index = await_idle(first_recreate.generation + 1).await;
    }

    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    worker.join().unwrap();
    let device = observed_library.drive_as(0, u32::from(owner.claim.node));
    let mounted = crate::ltfs::volume::LtfsVolume::mount(&device).unwrap();
    assert_eq!(
        crate::managed_catalog::ActiveIndexIdentity::from(mounted.committed_index_construct()),
        final_index
    );
    let old_ip = mounted.recovery().ip.last_index.as_ref().unwrap();
    if rename_mode || recreate {
        assert!(old_ip.index.generation > initial_index.generation);
        assert!(old_ip.index.generation < final_index.generation);
    } else {
        assert_eq!(old_ip.index.generation, initial_index.generation);
    }
    use crate::ltfs::mam::{Mam, vcr_matches};
    let vcr = Mam::with_partition(&device, 0)
        .read_vcr_deferred()
        .unwrap()
        .unwrap();
    for (partition, generation, block) in [
        (0, old_ip.index.generation, old_ip.start_block),
        (1, final_index.generation, final_index.location.start_block),
    ] {
        let vci = Mam::with_partition(&device, partition)
            .read_vci_deferred()
            .unwrap()
            .unwrap();
        assert_eq!(
            (vci.generation, vci.block, vci.volume_uuid),
            (generation, block, owner.volume)
        );
        assert!(vcr_matches(&vci.vcr, &vcr));
    }
    // A 256 MiB body at the default 8 MiB maximum requires exactly
    // 32 contiguous fixed WRITE commands. Index writes are separated by
    // the original body barrier. Any interleaved device command breaks
    // the run, including PR IN, MODE SENSE/SELECT and READ POSITION.
    let commands = trace.lock().unwrap();
    let write_runs: Vec<_> = commands
        .split(|&op| op != crate::scsi::cdb::opcode::WRITE_6)
        .filter(|run| !run.is_empty())
        .map(<[u8]>::len)
        .collect();
    if size == 256 << 20 {
        assert_eq!(
            write_runs
                .iter()
                .filter(|&&count| count == size / (8 << 20))
                .count(),
            2,
            "expected both original continuous fixed WRITE windows: {write_runs:?}"
        );
    }
    println!("simulated HTTP/S3 WRITE run lengths: {write_runs:?}");
    drop(commands);
    for event in received.try_iter() {
        assert!(
            !matches!(event, NodeInput::Exec(ExecEvent::Lost { .. })),
            "{event:?}"
        );
    }
}

#[cfg(all(test, feature = "fdb"))]
mod replica_fixture;
#[cfg(all(test, feature = "fdb"))]
pub(crate) use replica_fixture::fixture_multi_drive_http;

#[cfg(all(test, feature = "fdb"))]
mod shared_actor_fixture;
#[cfg(all(test, feature = "fdb"))]
pub(crate) use shared_actor_fixture::fixture_queued_shared_actor;
