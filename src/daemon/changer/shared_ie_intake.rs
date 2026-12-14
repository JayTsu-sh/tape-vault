//! Move an explicitly claimed, verified historical deposit to its original home.
use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::managed_catalog::{CleanupReason, IntakePhase, IntakeProof, SharedIeObservation};
use crate::scsi::transport::IeLockState;
use uuid::Uuid;

impl Worker {
    pub(super) async fn poll_ie_intake(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        let Some(config) = self.shared_ie.as_ref() else {
            return Ok(false);
        };
        let control = &self.control;
        let serial = &control.serial;
        let claim = active.claim;
        let Some(task) = control
            .catalog
            .ie_intake_work(control.route, serial, claim)
            .await
            .map_err(catalog)?
        else {
            return Ok(false);
        };
        let device = &active.device;
        let plan = &task.plan;
        let source = plan.source.address;
        let target = plan.destination.address;
        let operation = task.request.request_id;
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
        let stopped = active
            .stopped_intake
            .filter(|(id, _, _)| task.phase == IntakePhase::Locking && *id == operation);
        let read = || device.ie_lock_state(source, operation);
        let lock = match stopped {
            Some((_, previous, _)) => shared_ie::cleanup_lock(previous, read)?,
            None => read()?,
        };
        let record_unissued = async |command, original| {
            reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
            if read()? != IeLockState::Locked(original) {
                return Err(unavailable("共享入库未发令证明的原站锁已变化"));
            }
            let mut moving = task.clone();
            moving.phase = IntakePhase::Moving {
                command,
                lock: original,
            };
            control
                .catalog
                .update_ie_intake(control.route, claim, &moving, IntakeProof::NotIssued)
                .await
                .map_err(catalog)
        };
        if let Some(proof) = active.unissued_intake {
            if proof != (operation, task.phase) {
                active.unissued_intake = None;
            } else if let IntakePhase::Moving {
                command,
                lock: original,
            } = task.phase
                && task.started_by(claim)
                && lock == IeLockState::Locked(original)
            {
                record_unissued(command, original).await?;
                active.unissued_intake = None;
                return Ok(true);
            }
        }
        match task.phase {
            IntakePhase::Locking => {
                if task.cancel_requested
                    || !task.started_by(claim)
                    || control
                        .catalog
                        .intake_deadline_passed(&task)
                        .await
                        .map_err(catalog)?
                {
                    control
                        .catalog
                        .update_ie_intake(
                            control.route,
                            claim,
                            &task,
                            IntakeProof::Abandon(lock, None),
                        )
                        .await
                        .map_err(catalog)?;
                    return Ok(true);
                }
                let locked = matches!(lock, IeLockState::Locked(_));
                let observed = if locked && stopped.is_none() {
                    Some(SharedIeObservation::capture(device, source, target)?)
                } else {
                    None
                };
                let mut refusal = stopped.map(|(_, _, reason)| reason);
                if let Some(observed) = &observed {
                    if !observed.confirms_intake(plan, false, !task.is_return())
                        || device
                            .ie_slot_generation(source)
                            .is_some_and(|g| g != task.placement)
                    {
                        refusal = Some(CleanupReason::OriginalSourceChanged);
                    } else {
                        refusal = match shared_ie::authorize_or_stop(
                            &mut active.stopped_intake,
                            (operation, lock, CleanupReason::IssuanceUnavailable),
                            config.verify_issuance(task.principal, task.issuance_scope()),
                        )
                        .await
                        {
                            Ok(true) => None,
                            Ok(false) => Some(CleanupReason::IssuanceRevoked),
                            Err(error) => {
                                log::warn!("共享入库 {operation} 发行核验失败：{error}");
                                Some(CleanupReason::IssuanceUnavailable)
                            }
                        };
                    }
                }
                if refusal.is_none() {
                    refusal = match shared_ie::authorize_or_stop(
                        &mut active.stopped_intake,
                        (operation, lock, CleanupReason::AuthorizationUnavailable),
                        config.authorize_media(task.action(), task.principal, &task.scope),
                    )
                    .await
                    {
                        Ok(true) => None,
                        Ok(false) => Some(CleanupReason::AuthorizationRevoked),
                        Err(error) => {
                            log::warn!("共享入库 {operation} 授权失败：{error}");
                            Some(CleanupReason::AuthorizationUnavailable)
                        }
                    };
                }
                if let Some(reason) = refusal {
                    active.stopped_intake = Some((operation, lock, reason));
                    control
                        .catalog
                        .update_ie_intake(
                            control.route,
                            claim,
                            &task,
                            IntakeProof::Abandon(lock, Some(reason)),
                        )
                        .await
                        .map_err(catalog)?;
                    active.stopped_intake = None;
                    return Ok(true);
                }
                let Some(observed) = observed else {
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                    device.acquire_ie_lock(source, operation, claim.reservation())?;
                    return Ok(true);
                };
                let command = Uuid::new_v4();
                match Box::pin(control.catalog.begin_ie_intake_move(
                    control.route,
                    claim,
                    &task,
                    &observed,
                    command,
                ))
                .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(true),
                    Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => {
                        active.pending_inventory = None;
                        active.inventory_due = Instant::now();
                        Box::pin(self.refresh_inventory(active, permit)).await?;
                        return Ok(true);
                    }
                    Err(error)
                        if matches!(
                            error.domain(),
                            CatalogError::Incomplete
                                | CatalogError::Invalid(_)
                                | CatalogError::IntakeLibraryMismatch
                        ) =>
                    {
                        active.stopped_intake =
                            Some((operation, lock, CleanupReason::OriginalSourceChanged));
                        control
                            .catalog
                            .update_ie_intake(
                                control.route,
                                claim,
                                &task,
                                IntakeProof::Abandon(
                                    lock,
                                    Some(CleanupReason::OriginalSourceChanged),
                                ),
                            )
                            .await
                            .map_err(catalog)?;
                        active.stopped_intake = None;
                        return Ok(true);
                    }
                    Err(error) => return Err(catalog(error)),
                }
                let submission = shared_ie::MovePreflight::default();
                let mark_move = |cdb: &[u8]| submission.check(cdb);
                let issue = || -> Result<()> {
                    let guarded = Guard::new(device, || {
                        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                        let allowed =
                            futures_executor::block_on(control.catalog.ie_intake_move_allowed(
                                control.route,
                                claim,
                                serial,
                                operation,
                                command,
                            ))
                            .map_err(catalog)?;
                        submission.record_policy(allowed);
                        Ok(())
                    })
                    .with_preflight(&mark_move);
                    let mut robot = MediumChanger::new(&guarded);
                    if robot.load_address_map()? != &plan.map
                        || !observed.confirms_intake(plan, false, !task.is_return())
                    {
                        return Err(unavailable("intake 原 I/E、归槽位置或安全锁已变化"));
                    }
                    robot.move_medium_once(source, target)
                };
                if let Err(error) = issue() {
                    if submission.unissued(&error)
                        && let IeLockState::Locked(original) = lock
                    {
                        active.unissued_intake = Some((
                            operation,
                            IntakePhase::Moving {
                                command,
                                lock: original,
                            },
                        ));
                        #[cfg(test)]
                        tokio::task::yield_now().await;
                        if let Err(write_error) = record_unissued(command, original).await {
                            log::warn!(
                                "共享入库 {operation} 命令 {command} 未发令（{error}），未能记录证明：{write_error}"
                            );
                            if reservation::ownership_lost(&write_error) {
                                return Err(write_error);
                            }
                        } else {
                            active.unissued_intake = None;
                        }
                    }
                    return Err(error);
                }
            }
            IntakePhase::Moving { lock: original, .. }
            | IntakePhase::NotIssued { lock: original, .. }
                if lock == IeLockState::Locked(original) =>
            {
                let observed = SharedIeObservation::capture(device, source, target)?;
                let arrived = matches!(task.phase, IntakePhase::Moving { .. });
                if observed.confirms_intake(plan, arrived, !task.is_return()) {
                    let inventory = crate::daemon::executor::management::capture_arrival(
                        &observed,
                        serial,
                        &self.drives,
                        claim.node,
                        claim.round,
                    )?;
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                    control
                        .catalog
                        .update_ie_intake(
                            control.route,
                            claim,
                            &task,
                            IntakeProof::Position {
                                observed: &observed,
                                inventory: &inventory.observation,
                                storage: inventory
                                    .element_placements
                                    .as_ref()
                                    .map(|proof| &proof.slots),
                            },
                        )
                        .await
                        .map_err(catalog)?;
                }
            }
            IntakePhase::Unlocking { lock: original, .. } => {
                if lock == IeLockState::Locked(original) {
                    device.release_ie_lock(source, operation, original, claim.reservation())?;
                }
                let released = device.ie_lock_state(source, operation)?;
                if released == IeLockState::Released(original) {
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                    control
                        .catalog
                        .update_ie_intake(
                            control.route,
                            claim,
                            &task,
                            IntakeProof::Released(released),
                        )
                        .await
                        .map_err(catalog)?;
                }
            }
            IntakePhase::Moving { .. } | IntakePhase::NotIssued { .. } => {
                // No reliable lock continuity. Only refresh evidence for reconciliation.
                self.refresh_inventory(active, permit).await?;
            }
            _ => {}
        }
        Ok(true)
    }
}
