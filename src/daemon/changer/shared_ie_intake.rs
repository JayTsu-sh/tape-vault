//! Move an explicitly claimed, verified historical deposit to its original home.
use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::managed_catalog::{IntakePhase, IntakeProof, SharedIeObservation};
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
        let lock = device.ie_lock_state(source, operation)?;
        match task.phase {
            IntakePhase::Locking => {
                if task.cancel_requested
                    || !task.started_by(claim)
                    || !matches!(lock, IeLockState::Locked(_))
                        && !config
                            .authorize_media(task.action(), task.principal, &task.scope)
                            .await?
                {
                    control
                        .catalog
                        .update_ie_intake(control.route, claim, &task, IntakeProof::Abandon(lock))
                        .await
                        .map_err(catalog)?;
                    return Ok(true);
                }
                if !matches!(lock, IeLockState::Locked(_)) {
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                    device.acquire_ie_lock(source, operation, claim.reservation())?;
                    return Ok(true);
                }
                let observed = SharedIeObservation::capture(device, source, target)?;
                if !observed.confirms_intake(plan, false, !task.is_return())
                    || device.ie_slot_generation(source) != Some(task.placement)
                    || !config
                        .verify_issuance(task.principal, task.issuance_scope())
                        .await?
                    || !config
                        .authorize_media(task.action(), task.principal, &task.scope)
                        .await?
                {
                    let lock = device.ie_lock_state(source, operation)?;
                    control
                        .catalog
                        .update_ie_intake(control.route, claim, &task, IntakeProof::Abandon(lock))
                        .await
                        .map_err(catalog)?;
                    return Ok(true);
                }
                let command = Uuid::new_v4();
                match control
                    .catalog
                    .begin_ie_intake_move(control.route, claim, &task, &observed, command)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(true),
                    Err(error)
                        if matches!(
                            error.domain(),
                            CatalogError::Incomplete | CatalogError::Invalid(_)
                        ) =>
                    {
                        let lock = device.ie_lock_state(source, operation)?;
                        control
                            .catalog
                            .update_ie_intake(
                                control.route,
                                claim,
                                &task,
                                IntakeProof::Abandon(lock),
                            )
                            .await
                            .map_err(catalog)?;
                        return Ok(true);
                    }
                    Err(error) => return Err(catalog(error)),
                }
                let submitted = std::cell::Cell::new(false);
                let mark_move = |cdb: &[u8]| {
                    if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM) {
                        submitted.set(true);
                    }
                    Ok(())
                };
                let issue = || -> Result<()> {
                    let guarded = Guard::new(device, || {
                        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                        futures_executor::block_on(control.catalog.require_ie_intake_move(
                            control.route,
                            claim,
                            serial,
                            operation,
                            command,
                        ))
                        .map_err(catalog)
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
                    if !submitted.get()
                        && !reservation::ownership_lost(&error)
                        && let IeLockState::Locked(original) = lock
                    {
                        let mut moving = task.clone();
                        moving.phase = IntakePhase::Moving {
                            command,
                            lock: original,
                        };
                        if let Err(write_error) = control
                            .catalog
                            .update_ie_intake(control.route, claim, &moving, IntakeProof::NotIssued)
                            .await
                        {
                            log::warn!(
                                "共享入库 {operation} 命令 {command} 未发令（{error}），未能记录证明：{write_error}"
                            );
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
