//! Device side of authenticated shared-slot export.
use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::managed_catalog::{
    CleanupReason, DispatchPhase, ExportDispatch, ExportWork, MovePlan, SharedIeObservation,
};
use crate::scsi::transport::IeLockState;
use uuid::Uuid;

impl Worker {
    pub(super) async fn poll_shared_export(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        let Some(config) = self.shared_ie.as_ref() else {
            return Ok(false);
        };
        if Instant::now() < active.shared_export_due {
            return Ok(false);
        }
        active.shared_export_due = Instant::now() + Duration::from_secs(1);
        let control = &self.control;
        let catalog_db = &control.catalog;
        let claim = active.claim;
        let work = catalog_db
            .shared_export_work(
                &control.serial,
                control.route,
                claim,
                config.management_domain(),
            )
            .await
            .map_err(catalog)?;
        let jobs = match work {
            ExportWork::Waiting(jobs) if jobs.is_empty() => return Ok(false),
            ExportWork::Waiting(jobs) => jobs,
            ExportWork::Pending(job) => {
                self.step_shared_export(active, permit, &job).await?;
                return Ok(true);
            }
        };
        let snapshot = self.capture_inventory(active, permit)?;
        for job in jobs {
            let source = snapshot.barcode(&job.barcode).ok().filter(|row| {
                row.address == job.source_address
                    && row.is_data_medium()
                    && Snapshot::enabled(row, true).is_ok()
            });
            // The durable plan always describes the reserved home and I/E pair.
            let (source, target) = if let Some(home) = job.return_home {
                let ie = source.filter(|row| {
                    row.element_type == ElementType::ImportExport
                        && row.operator_inserted == Some(false)
                        && row.import_enabled == Some(true)
                });
                let storage = snapshot.at(home)?;
                (
                    Some(storage).filter(|row| {
                        row.element_type == ElementType::Storage
                            && !row.full
                            && Snapshot::enabled(row, true).is_ok()
                    }),
                    ie,
                )
            } else {
                let source = source.filter(|row| {
                    row.element_type == ElementType::Storage
                        && active.device.storage_placement(row.address) == job.source_generation
                });
                let target = if source.is_some() {
                    let mut found = None;
                    for &address in &job.targets {
                        let row = snapshot.at(address)?;
                        if export_candidate(row, job.robot_only)
                            && (job.robot_only
                                || active.device.ie_lock_state(address, job.operation())?
                                    == IeLockState::Available)
                        {
                            found = Some(row);
                            break;
                        }
                    }
                    found
                } else {
                    None
                };
                (source, target)
            };
            let mut plan = source
                .zip(target)
                .map(|(source, target)| {
                    Ok::<_, crate::error::TapeError>(MovePlan {
                        version: 1,
                        barcode: job.barcode.clone(),
                        captured_at: snapshot.observation["observed_at"]
                            .as_str()
                            .expect("inventory time")
                            .to_owned(),
                        map: snapshot.map.clone(),
                        source: Snapshot::location(source)?,
                        destination: Snapshot::location(target)?,
                        home_address: Some(source.address),
                    })
                })
                .transpose()?;
            if plan.is_some() && !config.authorize_move(job.principal(), &job.scope).await? {
                plan = None;
            }
            match catalog_db
                .arm_shared_export(control.route, claim, &job, plan.as_ref())
                .await
            {
                Ok(Some(gate)) => {
                    self.step_shared_export(active, permit, &gate).await?;
                    return Ok(true);
                }
                Ok(None) => {}
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => continue,
                Err(error) => return Err(catalog(error)),
            }
        }
        Ok(false)
    }

    async fn step_shared_export(
        &self,
        active: &mut Active,
        permit: &Permission,
        gate: &ExportDispatch,
    ) -> Result<()> {
        let control = &self.control;
        let claim = active.claim;
        let device = &active.device;
        let plan = &gate.binding.plan;
        let (source, target) = (plan.source.address, plan.destination.address);
        let operation = gate.name();
        let returning = gate.returning.is_some();
        let capture = || SharedIeObservation::capture_move(device, target, source, gate.robot_only);
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
        match gate.phase {
            DispatchPhase::Locking if !gate.cancel_requested && gate.started_by(claim) => {
                let config = self.shared_ie.as_ref().expect("shared I/E authorizer");
                if !config
                    .authorize_move(gate.binding.principal, &gate.scope)
                    .await?
                {
                    return self
                        .clean_shared_export(active, gate, CleanupReason::AuthorizationRevoked)
                        .await;
                }
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                if !gate.robot_only {
                    device.acquire_ie_lock(target, operation, claim.reservation())?;
                }
                let before = capture()?;
                if !before.confirms(&gate.binding, returning) {
                    return self
                        .clean_shared_export(active, gate, CleanupReason::OriginalSourceChanged)
                        .await;
                }
                // Revocation while obtaining the interlock cannot result in a MOVE.
                if !config
                    .authorize_move(gate.binding.principal, &gate.scope)
                    .await?
                {
                    return self
                        .clean_shared_export(active, gate, CleanupReason::AuthorizationRevoked)
                        .await;
                }
                let command = Uuid::new_v4();
                match control
                    .catalog
                    .begin_shared_export_command(control.route, claim, gate, command, &before)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(()),
                    Err(error) if matches!(error.domain(), CatalogError::Incomplete) => {
                        return self
                            .clean_shared_export(active, gate, CleanupReason::OriginalSourceChanged)
                            .await;
                    }
                    Err(error) => return Err(catalog(error)),
                }
                let checked = Guard::new(device, || {
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                    futures_executor::block_on(control.catalog.require_shared_export_command(
                        control.route,
                        claim,
                        &control.serial,
                        operation,
                        command,
                    ))
                    .map_err(catalog)
                });
                let mut robot = MediumChanger::new(&checked);
                if robot.load_address_map()? != &plan.map
                    || !before.confirms(&gate.binding, returning)
                    || gate.robot_only && !capture()?.confirms(&gate.binding, returning)
                {
                    return Err(unavailable("共享出库原源、目标或站锁已变化"));
                }
                let (from, to) = if returning {
                    (target, source)
                } else {
                    (source, target)
                };
                log::info!("共享搬带 {operation}，条码 {}，{from} → {to}", plan.barcode);
                robot.move_medium_once(from, to)?;
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            DispatchPhase::Moving { .. } => {
                if !gate.robot_only
                    && !matches!(
                        device.ie_lock_state(target, operation)?,
                        IeLockState::Locked(_)
                    )
                {
                    return Ok(());
                }
                let arrived = capture()?;
                if !arrived.confirms(&gate.binding, !returning) {
                    return Ok(());
                }
                let snapshot = crate::daemon::executor::management::capture_changer(
                    device,
                    &control.serial,
                    &self.drives,
                    claim.node,
                    claim.round,
                )?;
                if gate.robot_only && !arrived.matches_inventory(&snapshot.map, &snapshot.rows) {
                    return Ok(());
                }
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                control
                    .catalog
                    .confirm_shared_export_command(
                        control.route,
                        claim,
                        gate,
                        &arrived,
                        &snapshot.observation,
                        snapshot
                            .element_placements
                            .as_ref()
                            .map(|proof| &proof.slots),
                    )
                    .await
                    .map_err(catalog)?;
            }
            DispatchPhase::Unlocking { .. } | DispatchPhase::Cleaning { .. } => {
                let token = match gate.phase {
                    DispatchPhase::Unlocking { token } => Some(token),
                    DispatchPhase::Cleaning { token, .. } => token,
                    _ => unreachable!("cleanup phase"),
                };
                match (token, device.ie_lock_state(target, operation)?) {
                    (Some(token), IeLockState::Locked(original)) if original == token => {
                        device.release_ie_lock(target, operation, token, claim.reservation())?
                    }
                    (Some(token), IeLockState::Released(original)) if original == token => {}
                    (None, IeLockState::Available) => {}
                    _ => return Ok(()),
                }
                let released = device.ie_lock_state(target, operation)?;
                reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                control
                    .catalog
                    .finish_shared_export(control.route, claim, gate, released)
                    .await
                    .map_err(catalog)?;
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            DispatchPhase::Locking => {
                self.clean_shared_export(active, gate, CleanupReason::OriginalOwnerChanged)
                    .await?;
            }
        }
        Ok(())
    }

    async fn clean_shared_export(
        &self,
        active: &Active,
        gate: &ExportDispatch,
        reason: CleanupReason,
    ) -> Result<()> {
        let claim = active.claim;
        let target = gate.binding.plan.destination.address;
        let lock = if gate.robot_only {
            None
        } else {
            Some(active.device.ie_lock_state(target, gate.name())?)
        };
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        self.control
            .catalog
            .begin_shared_export_cleanup(self.control.route, claim, gate, lock, reason)
            .await
            .map_err(catalog)
    }
}

fn export_candidate(row: &ElementStatus, robot_only: bool) -> bool {
    row.element_type == ElementType::ImportExport
        && !row.full
        && Snapshot::enabled(row, true).is_ok()
        && row.export_enabled == Some(true)
        && (!robot_only || row.import_enabled == Some(true))
        && row.operator_inserted == Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changer::test_data::{IE_START, element};
    #[test]
    fn mechanical_export_must_also_allow_return() {
        let mut slot = element(ElementType::ImportExport, IE_START, None);
        assert!(export_candidate(&slot, true));
        for direction in [None, Some(false)] {
            slot.import_enabled = direction;
            assert!(export_candidate(&slot, false));
            assert!(!export_candidate(&slot, true));
        }
    }

    #[test]
    fn export_rejects_occupied_disabled_and_unverified_slots() {
        let invalid: [fn(&mut ElementStatus); 10] = [
            |e| e.full = true,
            |e| e.disabled = true,
            |e| e.exception = true,
            |e| e.accessible = None,
            |e| e.accessible = Some(false),
            |e| e.export_enabled = None,
            |e| e.export_enabled = Some(false),
            |e| e.operator_inserted = None,
            |e| e.operator_inserted = Some(true),
            |e| e.element_type = ElementType::Storage,
        ];
        for change in invalid {
            let mut slot = element(ElementType::ImportExport, IE_START, None);
            change(&mut slot);
            for robot_only in [true, false] {
                assert!(!export_candidate(&slot, robot_only), "{slot:?}");
            }
        }
    }
}
