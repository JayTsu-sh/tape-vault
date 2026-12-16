//! A pinned drive mount outlives the recall that selected it.
use super::*;
use uuid::Uuid;

pub(super) struct SuspendedMount {
    expected: Option<RecallMount>,
    owner: DriveReadOwner,
    writer: Option<u64>,
    retry_at: Instant,
    delay: Duration,
}

impl SuspendedMount {
    fn defer(&mut self) {
        let jitter = Duration::from_millis(u64::from(Uuid::new_v4().as_bytes()[0]));
        self.retry_at = Instant::now() + (self.delay + jitter).min(Duration::from_secs(30));
        self.delay = (self.delay * 2).min(Duration::from_secs(29));
    }
}

pub(super) fn verify_identity(
    device: &dyn ScsiTransport,
    mount: Option<RecallMount>,
) -> Result<()> {
    if let Some(mount) = mount
        && let Some(id) = mount.identity
        && device.element_media_identity(mount.address) != Some(id)
    {
        return Err(unavailable("无法确认驱动器内原磁带实物 UUID"));
    }
    Ok(())
}

impl ActiveDrive {
    pub(super) fn suspend_mount(&mut self, expected: Option<RecallMount>) {
        if let Some(owner) = self.owner.take() {
            log::warn!(
                "驱动器 {} 暂停业务，等待原卷 {} 身份补证",
                owner.drive,
                owner.volume
            );
            let mut mount = SuspendedMount {
                expected,
                owner,
                writer: self.writer.take(),
                retry_at: Instant::now(),
                delay: Duration::from_secs(1),
            };
            mount.defer();
            self.suspended = Some(mount);
        }
        self.session = None;
        self.read_session = None;
        self.recalled_label = None;
    }

    pub(super) fn require_identity(&mut self, mount: Option<RecallMount>) -> Result<()> {
        verify_identity(&self.device, mount).inspect_err(|_| self.suspend_mount(mount))
    }
}

impl Worker {
    pub(super) async fn require_current_mount(&self, active: &mut ActiveDrive) -> Result<()> {
        let owner = active
            .owner
            .as_ref()
            .ok_or_else(|| unavailable("驱动器尚未核实原卷"))?;
        let mount = self
            .control
            .catalog
            .current_recall_mount(&self.control.serial, self.control.route, owner)
            .await
            .map_err(catalog)?;
        active.require_identity(mount)
    }

    pub(super) async fn resume_mount(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<()> {
        let Some(mount) = &mut active.suspended else {
            return Ok(());
        };
        if Instant::now() < mount.retry_at {
            return Err(unavailable("暂停业务，等待原磁带身份补证"));
        }
        mount.defer();
        let _activity = permit.begin_device_activity(active.claim.round)?;
        verify_identity(&active.device, mount.expected)?;
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        if read_label_only(&active.device)?.volume_uuid != mount.owner.volume {
            return Err(unavailable("原磁带 LTFS 卷身份仍待核验"));
        }
        let control = &self.control;
        // A final pre-CDB check may have failed after draining. Resume
        // only this worker’s exact command; business admission still needs Reading.
        let expected = if let Some((operation, command)) = active.move_command
            && let Some(job) = control
                .catalog
                .pending_drive_unload(&control.serial, control.route, &self.drive, active.claim)
                .await
                .map_err(catalog)?
            && job.phase == crate::managed_catalog::MovePhase::Unloading
            && job.request.operation() == operation
            && job.unload_command == Some(command)
            && job.volume == Some(mount.owner.volume)
            && job.writer_epoch == mount.writer
            && !job.settled
        {
            job.recall_mount
        } else {
            control
                .catalog
                .current_recall_mount(&control.serial, control.route, &mount.owner)
                .await
                .map_err(catalog)?
        };
        verify_identity(&active.device, expected)?;
        if expected != mount.expected {
            return Err(unavailable("原驱动器的装载约束已改变"));
        }
        active.owner = Some(mount.owner.clone());
        active.writer = mount.writer;
        active.suspended = None;
        Ok(())
    }

    pub(super) async fn verify_unload_source(
        &self,
        active: &ActiveDrive,
        volume: Uuid,
        writer: Option<u64>,
        mount: Option<RecallMount>,
    ) -> Result<Option<crate::managed_catalog::ActiveIndexIdentity>> {
        if active
            .owner
            .as_ref()
            .is_none_or(|o| o.volume != volume || o.claim != active.claim)
        {
            return Err(unavailable("归槽前原驱动器会话不匹配"));
        }
        verify_identity(&active.device, mount)?;
        let checked = async {
            if read_label_only(&active.device)?.volume_uuid != volume {
                return Err(unavailable("退带前实际 LTFS 卷身份不匹配"));
            }
            match writer {
                Some(epoch) if active.writer == Some(epoch) => self
                    .verify_writer_boundary(active, epoch, volume)
                    .await
                    .map(Some),
                Some(_) => Err(unavailable("写驱尚未恢复原会话")),
                None => Ok(None),
            }
        }
        .await;
        // Recheck even on an early label or writer error. The caller
        // suspends the session and reports the original diagnostic.
        let identity = verify_identity(&active.device, mount);
        let index = checked?;
        identity?;
        Ok(index)
    }

    pub(super) async fn persist_recall_rejection(&self, active: &mut ActiveDrive) -> Result<()> {
        if let Some((intent, sense)) = &active.rejected_recall {
            self.control
                .catalog
                .record_recall_rejection(&self.control.serial, self.control.route, intent, sense)
                .await
                .map_err(catalog)?;
            active.rejected_recall = None;
        }
        Ok(())
    }
}
