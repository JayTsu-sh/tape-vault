//! The source drive unthreads a cartridge under its own permit and PR.
use super::*;
use crate::managed_catalog::MovePhase;
use uuid::Uuid;

impl Worker {
    pub(super) async fn unload_for_move(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let claim = active.claim;
        let Some(work) = control
            .catalog
            .pending_drive_unload(serial, route, &self.drive, claim)
            .await
            .map_err(catalog)?
        else {
            active.move_command = None;
            return Ok(false);
        };
        if work.settled || work.phase == MovePhase::Moving {
            active.move_command = None;
            return Ok(true);
        }

        let operation = work.request.operation();
        let command = active
            .move_command
            .filter(|(id, _)| *id == operation)
            .map_or_else(Uuid::new_v4, |(_, id)| id);
        let owns_prepared_intent = active.move_command == Some((operation, command));
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder(&active.device, claim.reservation())?;
        let tape = TapeDrive::new(&active.device);

        if work.phase == MovePhase::Unloading && !owns_prepared_intent {
            if observed_media_unthreaded(&tape)? {
                control
                    .catalog
                    .record_drive_unload(serial, route, &self.drive, claim, operation, Ok(()))
                    .await
                    .map_err(catalog)?;
            }
            return Ok(true);
        }

        let already_unthreaded = no_medium(&active.device)?;
        let mut index = None;
        if work.phase == MovePhase::Prepared
            && let Some(volume) = work.volume
        {
            if active
                .owner
                .as_ref()
                .is_none_or(|owner| owner.volume != volume)
                || read_label_only(&active.device)?.volume_uuid != volume
            {
                return Err(unavailable("卸载前的实际 LTFS 卷与原搬带请求不符"));
            }
            if let Some(epoch) = work.writer_epoch {
                if active.writer != Some(epoch) {
                    return Err(unavailable("写驱尚未恢复原搬带会话"));
                }
                index = Some(self.verify_writer_boundary(active, epoch, volume).await?);
            }
        }
        active.move_command = Some((operation, command));
        if !control
            .catalog
            .start_drive_unload(
                serial,
                route,
                &self.drive,
                claim,
                (operation, command),
                index,
            )
            .await
            .map_err(catalog)?
        {
            active.move_command = None;
            return Ok(true);
        }

        active.owner = None;
        active.session = None;
        active.read_session = None;
        active.recalled_at = None;
        active.yielded = active.writer.take().zip(work.volume);
        reservation::verify_holder(&active.device, claim.reservation())?;
        active.move_command = None;
        if !already_unthreaded {
            log::info!("驱动器 {} 执行原搬带任务 {} 的卸载", self.drive, operation);
            if let Err(error) = tape.set_threaded_once(false) {
                if reservation::ownership_lost(&error) {
                    return Err(error);
                }
                let mut detail = error.to_string();
                detail.truncate(detail.floor_char_boundary(2048));
                control
                    .catalog
                    .record_drive_unload(serial, route, &self.drive, claim, operation, Err(&detail))
                    .await
                    .map_err(catalog)?;
                return Ok(true);
            }
        }
        control
            .catalog
            .record_drive_unload(serial, route, &self.drive, claim, operation, Ok(()))
            .await
            .map_err(catalog)?;
        Ok(true)
    }
}
