use super::*;
use crate::managed_catalog::{
    CatalogError, DriveReclaimWork, ReclaimMediaAction, ReclaimReservation,
};

pub(super) fn verify_reclaim_mount(
    device: &dyn ScsiTransport,
    mount: Option<RecallMount>,
    returning_source: bool,
) -> Result<()> {
    if returning_source
        && let Some(expected) = mount
        && device.element_media_identity(expected.address).is_none()
        && no_medium(device)?
    {
        return Ok(());
    }
    verify_identity(device, mount)
}

pub struct BorrowedReclaimDrive {
    pub(in crate::daemon) device: GuardedTransport,
    pub(in crate::daemon) permission: Arc<Permission>,
    pub(in crate::daemon) claim: DeviceClaim,
    release: Arc<AtomicBool>,
}

impl ScsiTransport for BorrowedReclaimDrive {
    crate::scsi::transport::forward_fc_path!(device);
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<crate::scsi::device::ScsiResult> {
        self.device.execute_no_data(cdb, timeout)
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        buf: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.device.execute_read(cdb, buf, timeout)
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.device.execute_write(cdb, buf, timeout)
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.device.execution_guard()
    }
    fn session_epoch(&self) -> Option<u64> {
        self.device.session_epoch()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.device.medium_change_token()
    }
}

impl Drop for BorrowedReclaimDrive {
    fn drop(&mut self) {
        self.release.store(false, Ordering::Release);
    }
}

impl ActiveDrive {
    pub(super) fn reclaim_borrowed(&self) -> bool {
        self.reclaim_loan
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

fn borrow(
    reader: &DriveHandle,
    work: &DriveReclaimWork,
    epoch: u64,
    claim: DeviceClaim,
) -> std::result::Result<BorrowedReclaimDrive, ReadError> {
    let (reply, receive) = mpsc::channel();
    reader
        .context
        .exec
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send(ExecRequest::BorrowReclaimDrive {
            parent: Box::new(work.reservation.clone()),
            epoch,
            round: claim.round,
            reply,
        })
        .map_err(|error| ReadError::Busy(error.to_string()))?;
    receive
        .recv_timeout(Duration::from_secs(5))
        .map_err(|error| ReadError::Busy(error.to_string()))?
}

pub fn spawn_local_reclaim(
    control: DeviceCatalog,
    node: u8,
    drives: Vec<DriveHandle>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    std::thread::Builder::new()
        .name(format!("ltfsd-reclaim-{}", control.serial))
        .spawn(move || {
            while !drives.iter().any(|drive| {
                drive
                    .context
                    .status
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .shutting_down
            }) {
                let result = runtime.block_on(stage_reclaim(&control, node, &drives));
                if let Err(error) = result {
                    log::debug!("带库 {} 回收双驱等待：{error:?}", control.serial);
                }
                std::thread::park_timeout(Duration::from_secs(1));
            }
        })?;
    Ok(())
}

async fn stage_reclaim(
    control: &DeviceCatalog,
    node: u8,
    drives: &[DriveHandle],
) -> std::result::Result<(), ReadError> {
    let catalog = &control.catalog;
    let Some(work) = catalog
        .colocated_reclaim_work(&control.serial, control.route, node)
        .await
        .map_err(|error| ReadError::Busy(error.to_string()))?
    else {
        return Ok(());
    };
    let epoch = catalog
        .claim_reclaim_drive_pair(&work.reservation, work.claim)
        .await
        .map_err(|error| ReadError::Busy(error.to_string()))?;
    let status = catalog
        .reserved_reclaim_status(&work.reservation, epoch)
        .await
        .map_err(|error| ReadError::Busy(error.to_string()))?;
    if !matches!(
        status["phase"].as_str(),
        Some("reserved" | "copying" | "reformatting")
    ) || catalog
        .reclaim_media_pending(&work.reservation, epoch)
        .await
        .map_err(|error| ReadError::Busy(error.to_string()))?
        .is_some()
    {
        return Ok(());
    }
    if status["phase"] == "reformatting"
        && work.reservation.spec().unassign()
        && catalog
            .reclaim_formatted_for_home(&work.reservation, epoch)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?
            .is_some()
    {
        return Ok(());
    }
    let source = drives
        .iter()
        .find(|drive| drive.drive == work.layout.source.drive_serial)
        .ok_or_else(|| ReadError::Busy("本节点缺少原回收源驱动器".into()))?;
    let destination = drives
        .iter()
        .find(|drive| drive.drive == work.layout.destination.drive_serial)
        .ok_or_else(|| ReadError::Busy("本节点缺少原回收目的驱动器".into()))?;
    let source_io = borrow(source, &work, epoch, work.claim.source)?;
    let target_io = borrow(destination, &work, epoch, work.claim.destination)?;
    let result = Box::pin(crate::daemon::executor::drive_pair_copy_step(
        control,
        source.context.files.clone(),
        &work.reservation,
        &work.layout,
        epoch,
        source_io,
        target_io,
    ))
    .await;
    if let Err(error) = &result {
        let mut reason: String = error.to_string().chars().take(480).collect();
        while reason.len() > 1800 {
            reason.pop();
        }
        catalog
            .record_reclaim_failure(&work.reservation, epoch, &reason)
            .await
            .map_err(|failure| ReadError::Lost(format!("{error}；回收状态保存失败：{failure}")))?;
    }
    result
}

impl Worker {
    pub(super) async fn refresh_reclaim_owner(&self, active: &mut ActiveDrive) -> Result<()> {
        if active.reclaim_loan.is_none() || active.reclaim_borrowed() {
            return Ok(());
        }
        let control = &self.control;
        let owner = control
            .catalog
            .active_drive_read_owner(&control.serial, control.route, &self.drive)
            .await
            .map_err(super::catalog)?;
        active.owner = owner.filter(|owner| owner.claim == active.claim);
        active.writer = None;
        active.reclaim_loan = None;
        Ok(())
    }

    pub(super) async fn borrow_reclaim_drive(
        &self,
        active: &mut ActiveDrive,
        permit: &Arc<Permission>,
        open: &OpenDrive,
        parent: &ReclaimReservation,
        epoch: u64,
    ) -> std::result::Result<BorrowedReclaimDrive, ReadError> {
        if active.suspended.is_some() {
            return Err(ReadError::Busy("原装载尚待补证".into()));
        }
        let claim = active.claim;
        let busy = |error: TapeError| ReadError::Busy(error.to_string());
        if !permit.allows(claim.round, Phase::Serving) {
            return Err(ReadError::Busy("回收驱动器多数派许可已变化".into()));
        }
        let mount = self
            .control
            .catalog
            .reclaim_actor_mount(parent, epoch, &self.drive, claim)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?;
        let device = active.device.for_same_device(open().map_err(busy)?);
        reservation::verify_holder(&device, claim.reservation()).map_err(busy)?;
        verify_identity(&device, mount).map_err(busy)?;
        active.session = None;
        active.read_session = None;
        let release = Arc::new(AtomicBool::new(true));
        active.reclaim_loan = Some(release.clone());
        Ok(BorrowedReclaimDrive {
            device,
            permission: permit.clone(),
            claim,
            release,
        })
    }

    pub(super) async fn poll_reclaim_drive(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        if Instant::now() < active.reclaim_due {
            return Ok(false);
        }
        active.reclaim_due = Instant::now() + Duration::from_secs(1);
        let control = &self.control;
        let catalog = &control.catalog;
        let Some(DriveReclaimWork {
            reservation: parent,
            layout,
            claim: pair,
        }) = catalog
            .colocated_reclaim_work(&control.serial, control.route, self.node)
            .await
            .map_err(super::catalog)?
        else {
            self.refresh_reclaim_owner(active).await?;
            return Ok(false);
        };
        let claim = active.claim;
        if (layout.source.drive_serial != self.drive || pair.source != claim)
            && (layout.destination.drive_serial != self.drive || pair.destination != claim)
        {
            return Ok(false);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder(&active.device, claim.reservation())?;
        let epoch = catalog
            .claim_reclaim_drive_pair(&parent, pair)
            .await
            .map_err(super::catalog)?;
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        let ready = catalog
            .confirm_reclaim_drive_permission(&parent, epoch, &self.drive, claim)
            .await
            .map_err(super::catalog)?;
        if !ready {
            return Ok(true);
        }
        let status = catalog
            .reserved_reclaim_status(&parent, epoch)
            .await
            .map_err(super::catalog)?;
        let phase = status["phase"].as_str();
        let binding = if layout.source.drive_serial == self.drive {
            &layout.source
        } else {
            &layout.destination
        };
        let action = match phase {
            Some("reserved" | "copying") => ReclaimMediaAction::Load,
            Some("reformatting") if binding == &layout.source && parent.spec().unassign() => {
                ReclaimMediaAction::Unload
            }
            _ => return Ok(true),
        };
        let formatted = if action == ReclaimMediaAction::Unload {
            let Some((plan, _)) = catalog
                .reclaim_formatted_for_home(&parent, epoch)
                .await
                .map_err(super::catalog)?
            else {
                return Ok(true);
            };
            Some(plan.output())
        } else {
            None
        };
        let plan = layout.plan(binding, action);
        let tape = TapeDrive::new(&active.device);
        if let Some(command) = catalog
            .reclaim_media_pending(&parent, epoch)
            .await
            .map_err(super::catalog)?
        {
            if command.plan() != &plan {
                return Ok(true);
            }
            let settled = match action {
                ReclaimMediaAction::Load => tape.test_unit_ready()?,
                ReclaimMediaAction::Unload => observed_media_unthreaded(&tape)?,
                ReclaimMediaAction::Move => unreachable!("drive command"),
            };
            if settled {
                let volume = if action == ReclaimMediaAction::Load {
                    Some(read_label_only(&active.device)?.volume_uuid)
                } else {
                    None
                };
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                catalog
                    .confirm_reclaim_drive_command(&parent, epoch, claim, &command, volume)
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        if action == ReclaimMediaAction::Load && tape.test_unit_ready()? {
            if !catalog
                .reclaim_drive_loaded(&parent, epoch, &self.drive, claim, binding.volume)
                .await
                .map_err(super::catalog)?
            {
                let label = read_label_only(&active.device)?;
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                catalog
                    .confirm_reclaim_already_loaded(&parent, epoch, claim, &plan, label.volume_uuid)
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let can_issue = match action {
            ReclaimMediaAction::Load => no_medium(&active.device)?,
            ReclaimMediaAction::Unload => tape.test_unit_ready()?,
            ReclaimMediaAction::Move => unreachable!("drive command"),
        };
        if !can_issue {
            return Ok(true);
        }
        if let Some(volume) = formatted
            && read_label_only(&active.device)?.volume_uuid != volume
        {
            return Err(unavailable("归位前源驱的实际标签与原回收输出卷不同"));
        }
        let mount = catalog
            .reclaim_actor_mount(&parent, epoch, &self.drive, claim)
            .await
            .map_err(super::catalog)?;
        verify_identity(&active.device, mount)?;
        let (command, issued) = match catalog
            .issue_reclaim_drive_command(&parent, epoch, claim, &plan)
            .await
        {
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::Incomplete | CatalogError::PoolBusy | CatalogError::OwnerFenced
                ) =>
            {
                return Ok(true);
            }
            result => result.map_err(super::catalog)?,
        };
        if issued {
            let checked =
                crate::daemon::executor::operation_guard::Guard::new(&active.device, || {
                    futures_executor::block_on(async {
                        catalog
                            .require_reclaim_drive_claim(&parent, epoch, &self.drive, claim)
                            .await?;
                        catalog.verify_reclaim_media(&parent, epoch, &command).await
                    })
                    .map_err(super::catalog)?;
                    reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())
                });
            TapeDrive::new(&checked).set_threaded_once(action == ReclaimMediaAction::Load)?;
        }
        Ok(true)
    }
}

#[cfg(test)]
impl BorrowedReclaimDrive {
    pub(crate) async fn fixture_pair_step(
        control: &DeviceCatalog,
        files: Arc<FileService>,
        work: &DriveReclaimWork,
        epoch: u64,
        library: &crate::scsi::onboarding_test_fixture::SimLibrary,
    ) {
        let loan = |index, claim: DeviceClaim| {
            let permission = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(600);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permission.renew(claim.round, phase, deadline));
            }
            let raw = library.drive_as(index, u32::from(claim.node));
            let device = GuardedTransport::new(Box::new(raw), permission.clone(), claim.round);
            reservation::verify_holder(&device, claim.reservation()).unwrap();
            Self {
                device,
                permission,
                claim,
                release: Arc::new(AtomicBool::new(true)),
            }
        };
        crate::daemon::executor::drive_pair_copy_step(
            control,
            files,
            &work.reservation,
            &work.layout,
            epoch,
            loan(0, work.claim.source),
            loan(1, work.claim.destination),
        )
        .await
        .unwrap();
    }
}
