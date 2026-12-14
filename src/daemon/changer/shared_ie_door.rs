//! Consume only the original durable permit, then observe the device's door cycle.
use super::*;
use crate::managed_catalog::DoorPhase;

impl Worker {
    pub(super) async fn poll_ie_door(&self, active: &Active, permit: &Permission) -> Result<bool> {
        let Some(config) = self.shared_ie.as_ref() else {
            return Ok(false);
        };
        let control = &self.control;
        let claim = active.claim;
        let Some(task) = control
            .catalog
            .ie_door_work(control.route, &control.serial, claim)
            .await
            .map_err(catalog)?
        else {
            return Ok(false);
        };
        let device = &active.device;
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
        match task.phase {
            DoorPhase::Pending => {
                let revision = device.ie_door_revision();
                let mut approved = false;
                if revision.is_some()
                    && task.started_by(claim)
                    && device.ie_door_scope().as_ref() == Some(&task.scope.ie_slots)
                {
                    let sample = crate::daemon::executor::management::capture_changer(
                        device,
                        &control.serial,
                        &self.drives,
                        claim.node,
                        claim.round,
                    )?;
                    let target = sample.at(task.target)?;
                    let current = target.volume_tag.as_deref().filter(|_| target.full);
                    approved = Snapshot::enabled(target, true).is_ok()
                        && target.element_type == ElementType::ImportExport
                        && current == task.barcode.as_deref()
                        && if task.request.case.is_some() {
                            target.full == task.barcode.is_some()
                                && target.export_enabled == Some(true)
                        } else if let Some(generation) = task.target_generation {
                            target.export_enabled == Some(true)
                                && target.is_data_medium()
                                && device.ie_slot_generation(task.target) == Some(generation)
                        } else {
                            target.import_enabled == Some(true) && !target.full
                        }
                        && config
                            .authorize_door(task.principal, task.action(), &task.scope)
                            .await?;
                }
                if approved && task.request.case.is_some() {
                    approved = config
                        .authorize_door(task.principal, "pickup", &task.scope)
                        .await?;
                }
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                if control
                    .catalog
                    .issue_ie_door(
                        control.route,
                        claim,
                        &task,
                        approved && device.ie_door_revision() == revision,
                        revision,
                    )
                    .await
                    .map_err(catalog)?
                {
                    device.open_ie_door(
                        &task.scope.ie_slots,
                        task.request.request_id,
                        claim.reservation(),
                    )?;
                }
            }
            DoorPhase::Issued => {
                let Some(cycle) = device.ie_door_cycle(task.request.request_id)? else {
                    if let Some(revision) = task.issue_revision
                        && device.revoke_unused_ie_door(
                            task.request.request_id,
                            revision,
                            claim.reservation(),
                        )?
                    {
                        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                        control
                            .catalog
                            .settle_unused_ie_door(control.route, claim, &task)
                            .await
                            .map_err(catalog)?;
                    }
                    return Ok(true);
                };
                if cycle.open {
                    return Ok(true);
                }
                if device.ie_door_scope().as_ref() != Some(&task.scope.ie_slots) {
                    return Ok(true);
                }
                let sample = crate::daemon::executor::management::capture_changer(
                    device,
                    &control.serial,
                    &self.drives,
                    claim.node,
                    claim.round,
                )?;
                let placement = device.ie_slot_generation(task.target);
                if device.ie_door_cycle(task.request.request_id)?.as_ref() != Some(&cycle) {
                    return Ok(true);
                }
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                control
                    .catalog
                    .settle_ie_door(
                        control.route,
                        claim,
                        &task,
                        &cycle,
                        &sample.observation,
                        placement,
                        sample.element_placements.as_ref().map(|proof| &proof.slots),
                    )
                    .await
                    .map_err(catalog)?;
            }
            _ => return Err(unavailable("未结清门周期状态无效")),
        }
        Ok(true)
    }
}
