//! The source drive unthreads a cartridge under its own permit and PR.
use super::*;
use crate::managed_catalog::UnloadEvidence;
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

    #[cfg(feature = "fdb")]
    async fn restore_unsent_home(
        &self,
        claim: DeviceClaim,
        pending: &mut Option<(Uuid, Uuid)>,
    ) -> Result<()> {
        if let Some(identity) = *pending {
            let control = &self.control;
            let outcome = control
                .catalog
                .start_drive_unload(
                    &control.serial,
                    control.route,
                    (&self.drive, claim),
                    identity,
                    UnloadAdmission::RecheckManagedHome,
                    None,
                )
                .await
                .map_err(catalog)?;
            if !matches!(outcome, UnloadAdmissionOutcome::HomeResetBlocked) {
                *pending = None;
            }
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
        #[cfg(feature = "fdb")]
        if active.unsent_home.is_some() {
            // Finish the original conditional reset in isolation. Even a lost
            // commit reply cannot turn this retry into a new dispatch.
            self.restore_unsent_home(claim, &mut active.unsent_home)
                .await?;
            return Ok(true);
        }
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
        // Consume the local nomination before any fallible recheck. Only an
        // explicit wait for the changer may grant it back. In particular a
        // late medium-change notification leaves observation-only recovery.
        active.move_command = None;
        let _activity = permit.begin_device_activity(claim.round)?;
        // Qualify before collecting evidence. A different local dispatcher
        // during the physical checks must not become the new baseline.
        #[cfg(feature = "fdb")]
        let sg_lane = if work.ordinary_managed_home() && active.device.has_sg_session_epoch() {
            Some(
                active
                    .device
                    .qualify_guarded_lane()?
                    .ok_or(TapeError::ReadIntegrity("受管归槽缺少原 SG 执行通道"))?,
            )
        } else {
            None
        };
        #[cfg(feature = "fdb")]
        let home_checks = sg_lane
            .map(|lane| active.device.begin_sg_home(lane))
            .transpose()?;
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
                        UnloadEvidence::Observed,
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
                        UnloadEvidence::Observed,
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
        let ordinary_home = !already_unthreaded && work.ordinary_managed_home();
        #[cfg(feature = "fdb")]
        let sg_lane = sg_lane.filter(|_| ordinary_home);
        let mut source = None;
        if work.phase == MovePhase::Prepared
            && !nominating
            && let Some(volume) = work.volume
        {
            source = match self
                .verify_unload_for(
                    active,
                    permit,
                    volume,
                    work.writer_epoch,
                    work.recall_mount,
                    if ordinary_home {
                        super::mount::ReturnPurpose::Home(operation)
                    } else {
                        super::mount::ReturnPurpose::Other
                    },
                )
                .await
            {
                Ok(verified) => verified,
                Err(error) => {
                    self.suspend_mount(active, work.recall_mount).await;
                    return Err(error);
                }
            };
        }
        // Hold the same local lane across FDB admission, final PR/identity
        // checks and synchronous UNLOAD. This does not exclude another process
        // or initiator and never permits skipping the physical DP readback.
        #[cfg(feature = "fdb")]
        let sg_home = if let Some(lane) = sg_lane {
            let pin = active.device.pin_sg_home(lane)?;
            let epoch = active
                .device
                .session_epoch()
                .ok_or(TapeError::ReadIntegrity("受管归槽缺少原 SG 会话代次"))?;
            Some((pin, epoch))
        } else {
            None
        };
        let unload_started = std::time::Instant::now();
        let outcome = if work.phase == MovePhase::Unloading
            && owns_prepared_intent
            && work.drive_return.is_some()
        {
            UnloadAdmissionOutcome::Accepted
        } else {
            // FDB may commit Unloading and then retry into a refusal or
            // error. Until admission returns a grant, even cancellation
            // leaves this exact command known to be unsent.
            #[cfg(feature = "fdb")]
            if ordinary_home {
                active.unsent_home = Some((operation, command));
            }
            let generation = mount(active);
            let admit = || {
                control.catalog.start_drive_unload(
                    serial,
                    route,
                    (&self.drive, claim),
                    (operation, command),
                    if nominating {
                        UnloadAdmission::Nominate
                    } else {
                        UnloadAdmission::Checked {
                            index: source.as_ref().map(|s| s.index),
                            writer: work.writer_epoch,
                            writer_dp_eod: source.as_ref().and_then(|s| s.writer_dp_eod),
                            needs_settled_scope: source
                                .as_ref()
                                .is_some_and(|s| s.needs_settled_scope),
                        }
                    },
                    generation,
                )
            };
            #[cfg(all(test, feature = "fdb"))]
            if let Some(interrupt) = active.lost_unload_admission_reply.take() {
                // Commit for real, lose the reply and retry the same checked command.
                assert!(matches!(
                    admit().await,
                    Ok(UnloadAdmissionOutcome::Accepted)
                ));
                interrupt.await;
            }
            admit().await.map_err(catalog)?
        };
        if !matches!(
            outcome,
            UnloadAdmissionOutcome::Accepted | UnloadAdmissionOutcome::UnassignedFreshFor(_)
        ) {
            // Keep the proposed command while the changer verifies this
            // exact request. A new owner must propose its own command.
            if work.phase == MovePhase::Prepared && work.requires_preflight {
                active.move_command = Some((operation, command));
            }
            return Ok(true);
        }

        // Consume the proof before final device checks. From here on only
        // an explicit pre-dispatch rejection can establish it again.
        #[cfg(feature = "fdb")]
        if ordinary_home {
            active.unsent_home = None;
        }
        #[cfg(all(test, feature = "fdb"))]
        if let Some(interrupt) = active.before_unload_dispatch.take() {
            interrupt();
        }
        // A reset requires positive evidence that this exact command
        // never executed. Transport errors and ambiguous completion stay
        // observation-only under the original operation.
        #[cfg(feature = "fdb")]
        let recheck_home = async |pending: &mut Option<(Uuid, Uuid)>| {
            *pending = Some((operation, command));
            self.restore_unsent_home(claim, pending).await
        };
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
                    Ok(_) => {
                        active.move_command = Some((operation, command));
                        return Ok(true);
                    }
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
                #[cfg(feature = "fdb")]
                drop((sg_home, home_checks));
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
            if let Err(error) =
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())
            {
                #[cfg(feature = "fdb")]
                if sg_home.is_some()
                    && (home_checks
                        .as_ref()
                        .is_some_and(|guard| guard.registration_changed())
                        || matches!(
                            error,
                            TapeError::SgPathRecheckedBeforeDispatch {
                                opcode: cdb::opcode::PERSISTENT_RESERVE_IN
                            }
                        ))
                {
                    drop(sg_home);
                    drop(home_checks);
                    recheck_home(&mut active.unsent_home).await?;
                }
                return Err(error);
            }
            if let Err(error) = verify_identity(&active.device, work.recall_mount) {
                #[cfg(feature = "fdb")]
                drop((sg_home, home_checks));
                self.suspend_mount(active, work.recall_mount).await;
                return Err(error);
            }
        }
        #[cfg(feature = "fdb")]
        if sg_home.as_ref().is_some_and(|(_, epoch)| {
            active.device.session_epoch() != Some(*epoch)
                || active.device.guarded_handle_id() != sg_lane
        }) {
            recheck_home(&mut active.unsent_home).await?;
            return Err(TapeError::ReadIntegrity("退带前 SG 设备会话已改变"));
        }
        #[cfg(feature = "fdb")]
        let dispatch_pin = if let Some(end) = source.as_ref().and_then(|s| s.end.as_ref()) {
            match end.check_dispatch(&active.device, claim.reservation()) {
                Ok(pin) => Some(pin),
                Err(error) => {
                    recheck_home(&mut active.unsent_home).await?;
                    return Err(error);
                }
            }
        } else {
            None
        };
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
        #[cfg(feature = "fdb")]
        {
            let unissued = (sg_home.is_some()
                && matches!(
                    submitted,
                    Err(TapeError::SgPathRecheckedBeforeDispatch {
                        opcode: cdb::opcode::LOAD_UNLOAD
                    })
                ))
                || (dispatch_pin.is_some()
                    && matches!(submitted, Err(TapeError::UnloadNotDispatched)));
            drop(sg_home);
            drop(home_checks);
            if unissued {
                drop(dispatch_pin);
                drop(source);
                recheck_home(&mut active.unsent_home).await?;
                return submitted.map(|_| true);
            }
        }
        #[cfg(feature = "fdb")]
        drop(dispatch_pin);
        #[cfg(feature = "fdb")]
        drop(source);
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
                .record_drive_unload(
                    serial,
                    route,
                    &self.drive,
                    claim,
                    operation,
                    Err(&detail),
                    UnloadEvidence::Observed,
                )
                .await
                .map_err(catalog)?;
            return Ok(true);
        }
        #[cfg(all(test, feature = "fdb"))]
        if let Some(reached) = active.before_unload_receipt.take() {
            assert!(!already_unthreaded);
            reached.send(()).unwrap();
            std::future::pending::<()>().await;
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
                if already_unthreaded {
                    UnloadEvidence::Observed
                } else {
                    UnloadEvidence::CommandGood
                },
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
