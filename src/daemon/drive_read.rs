//! Raft-coordinated, already-loaded S3 reads for a single data LUN.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Result, TapeError};
use crate::ltfs::volume::{VolumeSession, read_label_only};
use crate::managed_catalog::{DriveReadClaim, DriveReadOwner, RecallPhase};
use crate::scsi::reservation::{self, FenceOutcome};
use crate::scsi::transport::{TapeTransport, retry_unit_attention};
use crate::tape::commands::TapeDrive;

use super::executor::{ExecEvent, ExecRequest, FdbOwnerControl, LoadedRead, ReadError};
use super::fdb_read::ActiveMediaReader;
use super::files::FileService;
use super::http::HttpContext;
use super::multilib::{LibraryRuntime, scoped_sender};
use super::net::NodeInput;
use super::node::NodeStatus;
use super::permission::{GuardedTransport, Permission, Phase};

#[path = "drive_write.rs"]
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

type OpenDrive = dyn Fn() -> Result<Box<dyn TapeTransport + Send>> + Send + Sync;

/// One configured drive's runtime and S3 request context. `open` must open
/// only the verified data LUN for `drive` and this node's distinct initiator.
/// The first implementation is for an isolated cluster with preloaded media.
#[derive(Clone)]
pub struct LoadedDriveReader {
    pub(super) library: String,
    pub(super) drive: String,
    pub(super) context: Arc<HttpContext>,
}

pub fn spawn_loaded_drive_reader(
    control: FdbOwnerControl,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
    open: impl Fn() -> Result<Box<dyn TapeTransport + Send>> + Send + Sync + 'static,
) -> Result<(LibraryRuntime, LoadedDriveReader)> {
    let scope = scope(&control.serial, &drive)?;
    let scoped = scoped_sender(scope.clone(), events);
    let (exec, requests) = mpsc::channel();
    let context = Arc::new(HttpContext {
        status: Arc::new(Mutex::new(NodeStatus::default())),
        files: files.clone(),
        exec: Mutex::new(exec.clone()),
        node: Mutex::new(scoped.clone()),
        client_addrs: Default::default(),
        wait_timeout: Duration::from_secs(600),
    });
    let reader = LoadedDriveReader {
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
        files: files.clone(),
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
            }
            .run(Arc::new(open), requests)
        })?;
    Ok((runtime, reader))
}

struct Worker {
    control: FdbOwnerControl,
    drive: String,
    node: u8,
    files: Arc<FileService>,
    events: mpsc::Sender<NodeInput>,
}

struct ActiveDrive {
    claim: DriveReadClaim,
    device: GuardedTransport,
    owner: Option<DriveReadOwner>,
    writer: Option<u64>,
    session: Option<VolumeSession>,
    read_session: Option<super::fdb_read::ReadSession>,
    yielded: Option<(u64, uuid::Uuid)>,
    recalled_at: Option<Instant>,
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

    async fn fence(
        &self,
        round: u64,
        permission: &Arc<Permission>,
        open: &OpenDrive,
    ) -> Result<ActiveDrive> {
        let claim = DriveReadClaim {
            node: self.node,
            round,
        };
        if !permission.allows(round, Phase::Fencing) {
            return Err(unavailable("驱动器缺少本轮隔离许可"));
        }
        let device = GuardedTransport::new(open()?, permission.clone(), round);
        let control = &self.control;
        let prior = control
            .catalog
            .begin_drive_read_fence(&control.serial, control.route, &self.drive, claim)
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
        Ok(ActiveDrive {
            claim,
            device,
            owner: None,
            writer: None,
            session: None,
            read_session: None,
            yielded: None,
            recalled_at: None,
        })
    }

    fn reader<'a>(
        &'a self,
        active: &'a ActiveDrive,
        permission: &'a Permission,
    ) -> ActiveMediaReader<'a> {
        ActiveMediaReader {
            catalog: &self.control.catalog,
            device: &active.device,
            serial: &self.control.serial,
            route: self.control.route,
            key: active.claim.reservation(),
            permission,
            storage: self.control.storage,
        }
    }

    async fn recover(
        &self,
        active: &mut ActiveDrive,
        permission: &Permission,
    ) -> Result<Option<DriveReadOwner>> {
        let control = &self.control;
        if !permission.allows(active.claim.round, Phase::Execution) {
            return Err(unavailable("驱动器缺少本轮恢复许可"));
        }
        control
            .catalog
            .require_drive_read_fence(&control.serial, control.route, &self.drive, active.claim)
            .await
            .map_err(catalog)?;
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        TapeDrive::new(&active.device).restore_variable_blocks()?;
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        let mask = self.densities(&active.device);
        if no_medium(&active.device)? {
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
            return Ok(None);
        }
        let label = read_label_only(&active.device)?;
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
        control
            .catalog
            .confirm_drive_read_owner(
                &control.serial,
                control.route,
                &owner,
                mask.unwrap_or_default(),
            )
            .await
            .map_err(catalog)?;
        self.recover_writer(active, permission, &owner).await?;
        self.reader(active, permission)
            .verify_loaded_drive(
                &owner,
                &placement.barcode,
                &label,
                self.files.spool_dir(),
                false,
            )
            .await?;
        if let Some(epoch) = active.writer {
            control
                .catalog
                .confirm_recovered_writer(&control.serial, control.route, epoch, owner.volume)
                .await
                .map_err(catalog)?;
        }
        Ok(Some(owner))
    }

    fn densities(&self, device: &dyn TapeTransport) -> Result<(u16, u16)> {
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

    async fn recall(&self, active: &mut ActiveDrive, permit: &Permission) -> Result<()> {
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
                let owner = active
                    .owner
                    .as_ref()
                    .filter(|owner| owner.volume == eviction.volume)
                    .ok_or_else(|| unavailable("归槽前原驱动器会话不匹配"))?;
                if read_label_only(&active.device)?.volume_uuid != owner.volume {
                    return Err(unavailable("退带前实际 LTFS 卷身份不匹配"));
                }
                let index = match eviction.writer_epoch {
                    Some(epoch) if active.writer == Some(epoch) => Some(
                        self.verify_writer_boundary(active, epoch, owner.volume)
                            .await?,
                    ),
                    Some(_) => return Err(unavailable("写驱尚未恢复原会话")),
                    None => None,
                };
                let next = RecallPhase::Unthreading { plan: plan.clone() };
                if control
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
                    // The drive worker serializes reads and this checkpoint excludes new ones.
                    active.owner = None;
                    active.session = None;
                    active.yielded = active.writer.take().map(|epoch| (epoch, eviction.volume));
                    reservation::verify_holder(&active.device, active.claim.reservation())?;
                    TapeDrive::new(&active.device).set_threaded_once(false)?;
                    if let Some(persisted) = control
                        .catalog
                        .pending_drive_recall(&control.serial, control.route)
                        .await
                        .map_err(catalog)?
                        .filter(|r| r.id == recall.id && r.phase == next)
                    {
                        control
                            .catalog
                            .advance_drive_recall(
                                &control.serial,
                                control.route,
                                active.claim,
                                &persisted,
                                &RecallPhase::Unthreaded { plan: plan.clone() },
                            )
                            .await
                            .map_err(catalog)?;
                    }
                }
            }
            RecallPhase::Unthreading { .. } if no_medium(&active.device)? => {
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
                        drive.set_threaded_once(true)?;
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
                    .verify_loaded_drive(
                        &owner,
                        &recall.barcode,
                        &label,
                        self.files.spool_dir(),
                        true,
                    )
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
        let mut last_release_check = Instant::now();
        let mut spools = super::drive_upload_spool::SpoolSweep::default();
        loop {
            if last_release_check.elapsed() >= Duration::from_secs(1) {
                last_release_check = Instant::now();
                let held = active
                    .as_ref()
                    .zip(permission.as_deref())
                    .and_then(|(a, permit)| {
                        permit
                            .allows(a.claim.round, Phase::Serving)
                            .then_some((a.claim, &a.device as &dyn TapeTransport))
                    });
                match runtime.block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        super::drive_handoff::poll(&self.control, &self.drive, held, open.as_ref()),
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
                        && permit.allows(drive.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.recall(drive, permit))
                    {
                        log::debug!("驱动器 {} 冷读检查未完成：{error}", self.drive);
                    }
                    if last_spool_sweep.elapsed() >= Duration::from_secs(1) {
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
                        Ok(owner) => {
                            let summary = if owner.is_some() {
                                "已装卷核验完成"
                            } else {
                                "已核验空驱动器"
                            };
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
                    let result = match (active.as_mut(), permission.as_deref()) {
                        (Some(drive), Some(permit)) => {
                            runtime.block_on(self.claim_writer(drive, permit, round, volume))
                        }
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
                ExecRequest::WriteLoadedDrive {
                    round,
                    epoch,
                    intent,
                    file,
                    reply,
                } => {
                    let Some((drive, permit)) =
                        active
                            .as_mut()
                            .zip(permission.as_deref())
                            .filter(|(drive, permit)| {
                                drive.claim.round == round && permit.allows(round, Phase::Serving)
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
                    use super::executor::fdb_write_queue::{QueuedWrite, collect_for};
                    let writes = collect_for(
                        QueuedWrite {
                            request: *intent,
                            file,
                            reply,
                        },
                        &requests,
                        &mut deferred,
                        self.files.policy(),
                        Some((round, epoch)),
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
                ExecRequest::FdbReadRange {
                    path,
                    pool,
                    owner,
                    request,
                    output,
                } => {
                    let result = (|| {
                        output
                            .check_live()
                            .map_err(|error| ReadError::Failed(error.to_string()))?;
                        runtime
                            .block_on(
                                self.control
                                    .catalog
                                    .drive_ha_admitting(&self.control.serial, self.control.route),
                            )
                            .map_err(|error| ReadError::Busy(error.to_string()))?;
                        let (round, volume) = owner
                            .ok_or_else(|| ReadError::Busy("范围读取缺少驱动器 owner".into()))?;
                        let drive = active
                            .as_mut()
                            .filter(|drive| {
                                drive.owner.as_ref().is_some_and(|owner| {
                                    owner.claim.round == round && owner.volume == volume
                                })
                            })
                            .ok_or_else(|| {
                                ReadError::Busy("范围读取的驱动器 owner 已变化".into())
                            })?;
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        let expected = drive.owner.clone().expect("verified owner");
                        let mut saved = drive.read_session.take();
                        let result =
                            runtime.block_on(self.reader(drive, permit).read_range_with_session(
                                path.as_bytes(),
                                pool,
                                Some(&expected),
                                self.files.spool_dir(),
                                (&mut saved, None),
                                (request, &output),
                            ));
                        drive.read_session = saved;
                        result
                            .map(|value| value.map(|(_, bytes)| bytes))
                            .map_err(|error| match error {
                                TapeError::Io(ref e)
                                    if e.kind() == std::io::ErrorKind::BrokenPipe =>
                                {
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
                    output.complete(result);
                }
                ExecRequest::ReadLoadedDrive {
                    round,
                    volume,
                    target,
                    reply,
                } => {
                    let result = (|| {
                        runtime
                            .block_on(
                                self.control
                                    .catalog
                                    .drive_ha_admitting(&self.control.serial, self.control.route),
                            )
                            .map_err(|error| ReadError::Busy(error.to_string()))?;
                        let drive = active
                            .as_mut()
                            .filter(|drive| {
                                drive.owner.as_ref().is_some_and(|owner| {
                                    owner.claim.round == round && owner.volume == volume
                                })
                            })
                            .ok_or_else(|| ReadError::Busy("目标驱动器 owner 已变化".into()))?;
                        let owner = drive.owner.clone().expect("verified owner");
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        let mut saved = drive.read_session.take();
                        let result = runtime.block_on(async {
                            let reader = self.reader(drive, permit);
                            let spool = self.files.spool_dir();
                            match &target {
                                LoadedRead::File { path, pool } => {
                                    reader
                                        .read_loaded_with_session(
                                            &owner,
                                            path.as_bytes(),
                                            *pool,
                                            spool,
                                            &mut saved,
                                        )
                                        .await
                                }
                                LoadedRead::Replica(selection) => {
                                    reader.read_loaded_replica(&owner, selection, spool).await
                                }
                            }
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
                            .map(|r| r.file)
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

pub(super) fn recall_density(code: u8) -> u16 {
    code.checked_sub(0x58)
        .and_then(|bit| 1u16.checked_shl(bit.into()))
        .unwrap_or(0)
}

fn no_medium(device: &dyn TapeTransport) -> Result<bool> {
    let cdb = crate::scsi::cdb::test_unit_ready();
    match retry_unit_attention("确认空驱动器", || {
        device.execute_no_data(&cdb, 10_000)
    }) {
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
