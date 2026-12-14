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
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        let tape = TapeDrive::new(&active.device);

        let mount = || {
            work.drive_return
                .as_ref()
                .and_then(|binding| active.device.drive_mount_generation(binding.address()))
        };
        let verify_original = || {
            work.drive_return
                .as_ref()
                .is_none_or(|binding| mount() == Some(binding.generation()))
        };
        let verify_after = || match &work.drive_return {
            Some(binding) => mount()
                .filter(|token| token.after_unload(binding.generation()))
                .map(Some)
                .ok_or("卸载后无法证明原装载连续性"),
            None => Ok(None),
        };
        if work.phase == MovePhase::Unloading && !owns_prepared_intent {
            if let (Some(command), Some(binding)) = (work.unissued, &work.drive_return) {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                if verify_original() {
                    control
                        .catalog
                        .reject_unissued_unload(
                            serial,
                            route,
                            (&self.drive, claim),
                            (operation, command),
                            binding.generation(),
                            false,
                        )
                        .await
                        .map_err(catalog)?;
                }
                return Ok(true);
            }
            if observed_media_unthreaded(&tape)? {
                control
                    .catalog
                    .record_drive_unload(
                        serial,
                        route,
                        &self.drive,
                        claim,
                        operation,
                        verify_after(),
                    )
                    .await
                    .map_err(catalog)?;
            }
            return Ok(true);
        }

        if work.phase == MovePhase::Prepared
            && let Some(binding) = &work.drive_return
        {
            let Some(config) = &self.shared_ie else {
                return Ok(true);
            };
            if config.management_domain() != binding.domain
                || !config
                    .authorize_move(binding.principal, &binding.scope)
                    .await?
                || !verify_original()
            {
                return Ok(true);
            }
        }
        let already_unthreaded = if work.drive_return.is_some() {
            observed_media_unthreaded(&tape)?
        } else {
            no_medium(&active.device)?
        };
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
        if !(work.phase == MovePhase::Unloading
            && owns_prepared_intent
            && work.drive_return.is_some())
            && !control
                .catalog
                .start_drive_unload(
                    serial,
                    route,
                    (&self.drive, claim),
                    (operation, command),
                    index,
                    mount(),
                )
                .await
                .map_err(catalog)?
        {
            active.move_command = None;
            return Ok(true);
        }

        if let Some(binding) = &work.drive_return {
            let refused = active.refused_unload == Some((operation, command))
                || match &self.shared_ie {
                    Some(config) if config.management_domain() == binding.domain => {
                        !config
                            .authorize_move(binding.principal, &binding.scope)
                            .await?
                    }
                    _ => true,
                };
            // Authorization can wait on an external service. Revalidate the
            // staged intent and identity after it, before unthreading.
            if !verify_original() {
                return Ok(true);
            }
            if !refused {
                match control
                    .catalog
                    .start_drive_unload(
                        serial,
                        route,
                        (&self.drive, claim),
                        (operation, command),
                        None,
                        mount(),
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(true),
                    Err(error)
                        if matches!(
                            error.domain(),
                            crate::managed_catalog::CatalogError::Invalid(_)
                        ) =>
                    {
                        log::warn!(
                            "保留原归槽意图，任务 {operation}，未下发 UNLOAD {command}，{error}"
                        );
                        reservation::verify_holder_without_ua_retry(
                            &active.device,
                            claim.reservation(),
                        )?;
                        if verify_original() {
                            control
                                .catalog
                                .reject_unissued_unload(
                                    serial,
                                    route,
                                    (&self.drive, claim),
                                    (operation, command),
                                    binding.generation(),
                                    true,
                                )
                                .await
                                .map_err(catalog)?;
                        }
                        return Ok(true);
                    }
                    Err(error) => return Err(catalog(error)),
                }
            }
            if refused {
                active.refused_unload = Some((operation, command));
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                if verify_original() {
                    control
                        .catalog
                        .reject_unissued_unload(
                            serial,
                            route,
                            (&self.drive, claim),
                            (operation, command),
                            binding.generation(),
                            false,
                        )
                        .await
                        .map_err(catalog)?;
                    active.move_command = None;
                    active.refused_unload = None;
                }
                return Ok(true);
            }
            if !verify_original() {
                return Ok(true);
            }
        }
        active.owner = None;
        active.session = None;
        active.read_session = None;
        active.recalled_at = None;
        active.yielded = active.writer.take().zip(work.volume);
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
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
            .record_drive_unload(serial, route, &self.drive, claim, operation, verify_after())
            .await
            .map_err(catalog)?;
        Ok(true)
    }
}
