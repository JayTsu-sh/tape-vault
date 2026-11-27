//! Raft-coordinated, already-loaded S3 reads for a single data LUN.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use crate::error::{Result, TapeError};
use crate::ltfs::volume::read_label_only;
use crate::managed_catalog::{DriveReadClaim, DriveReadOwner};
use crate::scsi::reservation::{self, FenceOutcome};
use crate::scsi::transport::TapeTransport;

use super::executor::{ExecEvent, ExecRequest, FdbOwnerControl, ReadError};
use super::fdb_read::ActiveMediaReader;
use super::files::FileService;
use super::http::HttpContext;
use super::multilib::{LibraryRuntime, scoped_sender};
use super::net::NodeInput;
use super::node::NodeStatus;
use super::permission::{GuardedTransport, Permission, Phase};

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
}

fn catalog(error: crate::managed_catalog::CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

fn unavailable(reason: impl Into<String>) -> TapeError {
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
        active: &ActiveDrive,
        permission: &Permission,
    ) -> Result<DriveReadOwner> {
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
            .confirm_drive_read_owner(&control.serial, control.route, &owner)
            .await
            .map_err(catalog)?;
        self.reader(active, permission)
            .verify_loaded_drive(&owner, &placement.barcode, &label, self.files.spool_dir())
            .await?;
        Ok(owner)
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
        for request in requests {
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
                            drive.owner = Some(owner);
                            self.event(ExecEvent::Serving {
                                round,
                                summary: "已装卷核验完成".into(),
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
                ExecRequest::ReadLoadedDrive {
                    round,
                    volume,
                    pool,
                    path,
                    reply,
                } => {
                    let result = (|| {
                        let (drive, owner) = active
                            .as_ref()
                            .and_then(|a| a.owner.as_ref().map(|o| (a, o)))
                            .filter(|(_, o)| o.claim.round == round && o.volume == volume)
                            .ok_or_else(|| ReadError::Busy("目标驱动器 owner 已变化".into()))?;
                        let permit = permission
                            .as_deref()
                            .filter(|p| p.allows(round, Phase::Serving))
                            .ok_or_else(|| ReadError::Busy("目标驱动器不在服务阶段".into()))?;
                        let _activity = permit
                            .begin_device_activity(round)
                            .map_err(|e| ReadError::Busy(e.to_string()))?;
                        let result =
                            runtime.block_on(self.reader(drive, permit).read_loaded_drive(
                                owner,
                                path.as_bytes(),
                                pool,
                                self.files.spool_dir(),
                            ));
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
