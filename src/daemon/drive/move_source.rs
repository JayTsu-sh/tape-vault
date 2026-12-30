//! The source drive unthreads a cartridge under its own permit and PR.
use super::*;
use crate::managed_catalog::{
    MovePhase, RejectedUnload, UnloadAdmission, UnloadAdmissionOutcome, UnloadHold,
};
use crate::scsi::cdb;
use crate::tape::commands::UNLOAD_TIMEOUT_MS;
use uuid::Uuid;

impl Worker {
    async fn persist_unload_rejection(&self, active: &mut ActiveDrive) -> Result<()> {
        let control = &self.control;
        let claim = active.claim;
        if let Some((operation, command, sense)) = &active.rejected_unload {
            control
                .catalog
                .rejected_drive_unload(
                    &control.serial,
                    control.route,
                    (&self.drive, claim),
                    (*operation, *command),
                    RejectedUnload::DeviceResponse(sense),
                )
                .await
                .map_err(catalog)?;
            active.rejected_unload = None;
        }
        Ok(())
    }

    pub(super) async fn unload_for_move(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let claim = active.claim;
        self.persist_unload_rejection(active).await?;
        let Some(work) = control
            .catalog
            .pending_drive_unload(serial, route, &self.drive, claim)
            .await
            .map_err(catalog)?
        else {
            active.move_command = None;
            return Ok(false);
        };
        if !work.recheck_required && (work.settled || work.phase == MovePhase::Moving) {
            active.move_command = None;
            return Ok(true);
        }

        let operation = work.request.operation();
        let command = active
            .move_command
            .filter(|(id, _)| *id == operation)
            .map_or_else(Uuid::new_v4, |(_, id)| id);
        let owns_prepared_intent = active.move_command == Some((operation, command));
        if work.stop_preflight {
            if let Some(command) = work.nominated {
                let _activity = permit.begin_device_activity(claim.round)?;
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                control
                    .catalog
                    .start_drive_unload(
                        serial,
                        route,
                        (&self.drive, claim),
                        (operation, command),
                        UnloadAdmission::AcknowledgePreflightExit,
                        None,
                    )
                    .await
                    .map_err(catalog)?;
            }
            active.move_command = None;
            return Ok(true);
        }
        // A stopped preflight requires only the original reservation and
        // command. All other device work waits for mount recovery.
        if active.suspended.is_some() {
            return Ok(false);
        }
        if (work.nominated == Some(command) && !work.verified)
            || (owns_prepared_intent && work.waiting_for_home)
        {
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        if let Err(error) = verify_identity(&active.device, work.recall_mount) {
            self.suspend_mount(active, work.recall_mount).await;
            return Err(error);
        }

        let mount = |active: &ActiveDrive| {
            work.drive_return
                .as_ref()
                .and_then(|binding| active.device.drive_mount_generation(binding.address()))
        };
        let identity_matches = |active: &ActiveDrive| {
            work.drive_return.as_ref().is_none_or(|binding| {
                active.device.element_media_identity(binding.address())
                    == Some(binding.media_identity())
            })
        };
        let verify_original = |active: &ActiveDrive| {
            work.drive_return
                .as_ref()
                .is_none_or(|binding| binding.confirms_original_mount(&active.device))
        };
        let verify_after = |active: &ActiveDrive| match &work.drive_return {
            Some(binding) => mount(active)
                .filter(|token| {
                    identity_matches(active) && token.after_unload(binding.generation())
                })
                .map(Some)
                .ok_or("卸载后无法证明原装载连续性"),
            None => Ok(None),
        };
        if let Some(command) = work.rejected {
            active.move_command = None;
            let Some(binding) = &work.drive_return else {
                return Ok(true);
            };
            if !verify_original(active) {
                self.suspend_mount(active, work.recall_mount).await;
                return Err(unavailable("退带拒绝后原装载待核验"));
            }
            if work.volume.is_none_or(|volume| {
                active
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.volume == volume && owner.claim == claim)
            }) && work.writer_epoch == active.writer
            {
                TapeDrive::new(&active.device).test_unit_ready_once()?;
                if !verify_original(active)
                    || verify_identity(&active.device, work.recall_mount).is_err()
                {
                    self.suspend_mount(active, work.recall_mount).await;
                    return Err(unavailable("退带拒绝后原装载待核验"));
                }
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                control
                    .catalog
                    .rejected_drive_unload(
                        serial,
                        route,
                        (&self.drive, claim),
                        (operation, command),
                        RejectedUnload::OriginalMountVerified(binding.generation()),
                    )
                    .await
                    .map_err(catalog)?;
            }
            return Ok(true);
        }
        if work.recheck_required {
            // Observation only. Never replay UNLOAD or replace its generation.
            active.move_command = None;
            if observed_media_unthreaded(&TapeDrive::new(&active.device))?
                && let Ok(Some(generation)) = verify_after(active)
            {
                control
                    .catalog
                    .record_drive_unload(
                        serial,
                        route,
                        &self.drive,
                        claim,
                        operation,
                        Ok(Some(generation)),
                    )
                    .await
                    .map_err(catalog)?;
            }
            return Ok(true);
        }
        if work.phase == MovePhase::Unloading && !owns_prepared_intent {
            if let (Some(command), Some(binding)) = (work.unissued, &work.drive_return) {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                if verify_original(active) {
                    control
                        .catalog
                        .reject_unissued_unload(
                            serial,
                            route,
                            (&self.drive, claim),
                            (operation, command),
                            binding.generation(),
                            None,
                        )
                        .await
                        .map_err(catalog)?;
                }
                return Ok(true);
            }
            if observed_media_unthreaded(&TapeDrive::new(&active.device))? {
                control
                    .catalog
                    .record_drive_unload(
                        serial,
                        route,
                        &self.drive,
                        claim,
                        operation,
                        verify_after(active),
                    )
                    .await
                    .map_err(catalog)?;
            }
            return Ok(true);
        }

        if work.phase == MovePhase::Prepared
            && let Some(binding) = &work.drive_return
        {
            // A failed drive-side recheck discards the local nomination.
            // Recovery will require a fresh command and changer check.
            active.move_command = None;
            let Some(config) = &self.shared_ie else {
                return Ok(true);
            };
            if config.management_domain() != binding.domain
                || !verify_original(active)
                || !config
                    .authorize_move(binding.principal, &binding.scope)
                    .await?
                || !verify_original(active)
            {
                return Ok(true);
            }
        }
        // Nomination only binds the mount. Do not position or read tape
        // until the changer has confirmed this exact command.
        let nominating = work.phase == MovePhase::Prepared
            && work.requires_preflight
            && work.nominated != Some(command);
        if work.phase == MovePhase::Prepared && work.nominated == Some(command) {
            // Authorization can block. A cancellation now must stop here,
            // before positioning or reading the tape.
            let next = control
                .catalog
                .pending_drive_unload(serial, route, &self.drive, claim)
                .await
                .map_err(catalog)?;
            if !next.is_some_and(|next| {
                next.request.operation() == operation
                    && next.nominated == Some(command)
                    && next.verified
                    && !next.stop_preflight
            }) {
                active.move_command = Some((operation, command));
                return Ok(true);
            }
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            if !verify_original(active) {
                return Ok(true);
            }
        }
        let already_unthreaded = if nominating {
            false
        } else if work.requires_preflight {
            observed_media_unthreaded(&TapeDrive::new(&active.device))?
        } else {
            no_medium(&active.device)?
        };
        let mut admission = UnloadAdmission::Checked(None);
        let mut read_proof = None;
        if work.phase == MovePhase::Prepared
            && !nominating
            && let Some(volume) = work.volume
        {
            // Only an ordinary, read-only home return can reuse the label.
            // No proof crosses a handle, writer transition or recovery attempt.
            let checked = async {
                let read_home = !already_unthreaded
                    && work.drive_return.is_none()
                    && work.writer_epoch.is_none()
                    && active.writer.is_none()
                    && !work.requires_preflight
                    && work.request.value()["change"]["destination"] == "homeslot";
                if read_home && !active.device.commands_confirmed() {
                    return Err(unavailable("归槽前存在未确认的设备命令"));
                }
                if read_home
                    && active.owner.as_ref().is_some_and(|owner| {
                        owner.volume == volume && owner.claim == claim && owner.drive == self.drive
                    })
                    && let Some(revision) = work.request.value()["change"]["revision"].as_u64()
                    // Do not retry a stale witness on the next poll.
                    && let Some(read) = active.read_session.take()
                    && let Some((head, proof)) = read.home_head(
                        &active.device, route, claim.reservation(), volume, revision,
                    )?
                {
                    verify_identity(&active.device, work.recall_mount)?;
                    read_proof = Some(proof);
                    return Ok(UnloadAdmission::ReadSession(head));
                }
                self.verify_unload_source(
                    active,
                    permit,
                    volume,
                    work.writer_epoch,
                    work.recall_mount,
                )
                .await
                .map(UnloadAdmission::Checked)
            }
            .await;
            admission = match checked {
                Ok(admission) => admission,
                Err(error) => {
                    self.suspend_mount(active, work.recall_mount).await;
                    return Err(error);
                }
            };
        }
        // Do not allow another dispatcher to break the read witness while
        // committing the intent. No new invocation may replay this proof.
        let read_lane = read_proof
            .as_ref()
            .map(|proof| proof.pin(&active.device))
            .transpose()?;
        active.move_command = read_lane.is_none().then_some((operation, command));
        let unload_started = std::time::Instant::now();
        let outcome = if work.phase == MovePhase::Unloading
            && owns_prepared_intent
            && work.drive_return.is_some()
        {
            UnloadAdmissionOutcome::Accepted
        } else {
            control
                .catalog
                .start_drive_unload(
                    serial,
                    route,
                    (&self.drive, claim),
                    (operation, command),
                    if nominating {
                        UnloadAdmission::Nominate
                    } else {
                        admission
                    },
                    mount(active),
                )
                .await
                .map_err(catalog)?
        };
        #[cfg(test)]
        if matches!(admission, UnloadAdmission::ReadSession(_))
            && matches!(outcome, UnloadAdmissionOutcome::Accepted)
        {
            // Model a lost commit reply while the original worker still
            // holds the unsent command. No successor may inherit dispatch.
            let retry = |owner, id| {
                control.catalog.start_drive_unload(
                    serial,
                    route,
                    (&self.drive, owner),
                    (operation, id),
                    admission,
                    None,
                )
            };
            assert!(matches!(
                retry(claim, Uuid::new_v4()).await,
                Ok(UnloadAdmissionOutcome::Pending)
            ));
            let successor = DeviceClaim {
                round: claim.round + 1,
                ..claim
            };
            assert!(matches!(
                retry(successor, command).await,
                Ok(UnloadAdmissionOutcome::Pending)
            ));
            assert!(matches!(
                retry(claim, command).await,
                Ok(UnloadAdmissionOutcome::Accepted)
            ));
        }
        if matches!(outcome, UnloadAdmissionOutcome::Pending) {
            // Keep the proposed command while the changer verifies this
            // exact request. A new owner must propose its own command.
            if work.phase != MovePhase::Prepared || !work.requires_preflight {
                active.move_command = None;
            }
            return Ok(true);
        }

        if let Some(binding) = &work.drive_return {
            let dispatch = work.phase == MovePhase::Unloading && work.nominated == Some(command);
            let refused = work.refused
                || active.refused_unload == Some((operation, command))
                || !dispatch
                    && match &self.shared_ie {
                        Some(config) if config.management_domain() == binding.domain => {
                            !config
                                .authorize_move(binding.principal, &binding.scope)
                                .await?
                        }
                        _ => true,
                    };
            if refused {
                // Keep the refusal even if a missing UUID delays cleanup.
                active.refused_unload = Some((operation, command));
            }
            // Authorization can wait on an external service. Revalidate the
            // staged intent and identity after it, before unthreading.
            let hold_unissued = async |reason: UnloadHold| -> Result<()> {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                if mount(active) == Some(binding.generation()) {
                    control
                        .catalog
                        .reject_unissued_unload(
                            serial,
                            route,
                            (&self.drive, claim),
                            (operation, command),
                            binding.generation(),
                            Some(reason),
                        )
                        .await
                        .map_err(catalog)?;
                }
                Ok(())
            };
            if !verify_original(active) {
                hold_unissued(UnloadHold::IdentityUnverified).await?;
                return Ok(true);
            }
            let dispatch_started = std::time::Instant::now();
            if !refused {
                match control
                    .catalog
                    .start_drive_unload(
                        serial,
                        route,
                        (&self.drive, claim),
                        (operation, command),
                        if dispatch {
                            UnloadAdmission::Dispatch
                        } else {
                            UnloadAdmission::RequestDispatch
                        },
                        mount(active),
                    )
                    .await
                {
                    Ok(UnloadAdmissionOutcome::Accepted) => {}
                    Ok(_) => return Ok(true),
                    Err(error)
                        if matches!(
                            error.domain(),
                            crate::managed_catalog::CatalogError::Invalid(_)
                        ) =>
                    {
                        log::warn!(
                            "保留原归槽意图，任务 {operation}，未下发 UNLOAD {command}，{error}"
                        );
                        hold_unissued(UnloadHold::IdentityUnverified).await?;
                        return Ok(true);
                    }
                    Err(error) => return Err(catalog(error)),
                }
            }
            if refused {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                if verify_original(active) {
                    control
                        .catalog
                        .reject_unissued_unload(
                            serial,
                            route,
                            (&self.drive, claim),
                            (operation, command),
                            binding.generation(),
                            None,
                        )
                        .await
                        .map_err(catalog)?;
                    active.move_command = None;
                    active.refused_unload = None;
                } else {
                    hold_unissued(UnloadHold::IdentityUnverified).await?;
                }
                return Ok(true);
            }
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            if !verify_original(active) {
                hold_unissued(UnloadHold::IdentityUnverified).await?;
                return Ok(true);
            }
            if let Err(error) = verify_identity(&active.device, work.recall_mount) {
                hold_unissued(UnloadHold::IdentityUnverified).await?;
                drop(read_lane);
                self.suspend_mount(active, work.recall_mount).await;
                return Err(error);
            }
            if dispatch_started.elapsed() >= std::time::Duration::from_secs(1) {
                // A slow or retried FDB commit cannot authorize a late device
                // call. Prove non-submission before requesting a fresh check.
                hold_unissued(UnloadHold::DispatchExpired).await?;
                return Ok(true);
            }
        } else {
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            if let Err(error) = verify_identity(&active.device, work.recall_mount) {
                drop(read_lane);
                self.suspend_mount(active, work.recall_mount).await;
                return Err(error);
            }
        }
        if let Some(proof) = read_proof {
            if !matches!(outcome, UnloadAdmissionOutcome::Accepted)
                || !active.device.commands_confirmed()
            {
                return Err(unavailable("归槽前读执行通道已失效"));
            }
            proof.verify_dispatch(&active.device)?;
        }
        // Do not block on logging or release sessions between the final
        // dispatch check and submission to the transport.
        active.move_command = None;
        let submitted = if already_unthreaded {
            Ok(())
        } else if let UnloadAdmissionOutcome::UnassignedFreshFor(remaining) = outcome {
            // Charge everything since the first transaction attempt, including
            // commit retries, the final PR check and any device-path wait.
            match active.device.execute_no_data_before(
                &cdb::load_unload(false),
                UNLOAD_TIMEOUT_MS,
                unload_started + remaining,
            ) {
                Ok(Some(response)) => response.require_good(),
                Err(error) => Err(error),
                Ok(None) => {
                    // Only explicit pre-dispatch expiry proves there was no CDB.
                    active.move_command = Some((operation, command));
                    if matches!(
                        control
                            .catalog
                            .start_drive_unload(
                                serial,
                                route,
                                (&self.drive, claim),
                                (operation, command),
                                UnloadAdmission::RecheckUnassigned,
                                None,
                            )
                            .await
                            .map_err(catalog)?,
                        UnloadAdmissionOutcome::Pending
                    ) {
                        active.move_command = None;
                    }
                    return Ok(true);
                }
            }
        } else {
            TapeDrive::new(&active.device).set_threaded_once(false)
        };
        drop(read_lane);
        if work.drive_return.is_some()
            && let Err(error) = &submitted
            && let Some(sense) =
                crate::daemon::executor::operation_guard::current_device_rejection(error)
        {
            // Keep the loaded sessions and the exact proof across FDB retries.
            active.rejected_unload = Some((operation, command, sense.to_vec()));
            self.persist_unload_rejection(active).await?;
            return Ok(true);
        }
        active.owner = None;
        active.session = None;
        active.read_session = None;
        active.recalled_at = None;
        active.yielded = active.writer.take().zip(work.volume);
        if let Err(error) = submitted {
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
        control
            .catalog
            .record_drive_unload(
                serial,
                route,
                &self.drive,
                claim,
                operation,
                verify_after(active),
            )
            .await
            .map_err(catalog)?;
        if !already_unthreaded {
            log::info!(
                "驱动器 {} 的原搬带任务 {} 已收到卸载命令回执",
                self.drive,
                operation
            );
        }
        Ok(true)
    }
}
