use super::*;
use crate::managed_catalog::UnloadEvidence;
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
            return Ok(false);
        };
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        // No cached dispatch right survives a failed final holder check.
        if work.command.is_some() {
            if observed_media_unthreaded(&TapeDrive::new(&active.device))? {
                catalog
                    .confirm_device_unassign_unload(
                        &work.task,
                        work.owner,
                        UnloadEvidence::Observed,
                    )
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let mount = catalog
            .maintenance_mount(&control.serial, control.route, &self.drive, claim)
            .await
            .map_err(super::catalog)?;
        let index = self
            .verify_unload_source(active, permit, work.volume, work.writer, mount)
            .await?;
        let command = Uuid::new_v4();
        if !catalog
            .start_device_unassign_unload(&work.task, work.owner, command, index)
            .await
            .map_err(super::catalog)?
        {
            return Ok(true);
        }
        active.owner = None;
        active.session = None;
        active.read_session = None;
        active.recalled_at = None;
        active.yielded = active.writer.take().map(|epoch| (epoch, work.volume));
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        verify_identity(&active.device, mount)?;
        TapeDrive::new(&active.device).set_threaded_once(false)?;
        catalog
            .confirm_device_unassign_unload(&work.task, work.owner, UnloadEvidence::CommandGood)
            .await
            .map_err(super::catalog)?;
        Ok(true)
    }
}
