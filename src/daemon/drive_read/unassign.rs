use super::*;
use uuid::Uuid;

impl Worker {
    pub(super) async fn unassign_media(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        let control = &self.control;
        let catalog = &control.catalog;
        let claim = active.claim;
        let Some(work) = catalog
            .drive_unassign_work(&control.serial, control.route, &self.drive, claim)
            .await
            .map_err(super::catalog)?
        else {
            active.unassign_command = None;
            return Ok(false);
        };
        let operation = work.task.request().operation();
        let local = active
            .unassign_command
            .filter(|(id, _)| *id == operation)
            .map(|(_, command)| command);
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder(&active.device, claim.reservation())?;
        if work.command.is_some() && local != work.command {
            if observed_media_unthreaded(&TapeDrive::new(&active.device))? {
                catalog
                    .confirm_device_unassign_unload(&work.task, work.owner)
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let index = if work.command.is_none() {
            if active
                .owner
                .as_ref()
                .is_none_or(|owner| owner.volume != work.volume)
                || read_label_only(&active.device)?.volume_uuid != work.volume
            {
                return Err(unavailable("解绑前原卷身份不符"));
            }
            if let Some(epoch) = work.writer {
                if active.writer != Some(epoch) {
                    return Err(unavailable("原解绑写驱尚未恢复"));
                }
                Some(
                    self.verify_writer_boundary(active, epoch, work.volume)
                        .await?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let command = local.unwrap_or_else(Uuid::new_v4);
        active.unassign_command = Some((operation, command));
        if !catalog
            .start_device_unassign_unload(&work.task, work.owner, command, index)
            .await
            .map_err(super::catalog)?
        {
            active.unassign_command = None;
            return Ok(true);
        }
        active.owner = None;
        active.session = None;
        active.read_session = None;
        active.recalled_at = None;
        active.yielded = active.writer.take().map(|epoch| (epoch, work.volume));
        reservation::verify_holder(&active.device, claim.reservation())?;
        active.unassign_command = None;
        TapeDrive::new(&active.device).set_threaded_once(false)?;
        catalog
            .confirm_device_unassign_unload(&work.task, work.owner)
            .await
            .map_err(super::catalog)?;
        Ok(true)
    }
}
