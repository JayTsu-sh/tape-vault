//! Device side of authenticated shared-slot export.
use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::managed_catalog::{
    CleanupReason, DispatchPhase, ExportDispatch, ExportWork, MovePlan, SharedIeObservation,
};
use crate::scsi::transport::IeLockState;
use uuid::Uuid;

fn export_blocker(row: &ElementStatus, robot_only: bool) -> Option<&'static str> {
    if row.full {
        Some("ie_full")
    } else if row.element_type != ElementType::ImportExport
        || Snapshot::enabled(row, true).is_err()
        || row.operator_inserted != Some(false)
    {
        Some("ie_inaccessible")
    } else if row.export_enabled != Some(true) || robot_only && row.import_enabled != Some(true) {
        Some("ie_direction_unverified")
    } else {
        None
    }
}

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
            ExportWork::Waiting(jobs) => jobs,
            ExportWork::Pending(job) => {
                self.step_shared_export(active, permit, &job).await?;
                return Ok(true);
            }
        };
        // Expiry must not depend on the authorization service being reachable.
        let now = chrono::Utc::now().timestamp();
        let (expired, mut jobs): (Vec<_>, Vec<_>) =
            jobs.into_iter().partition(|job| job.queue_deadline <= now);
        for job in expired {
            catalog_db
                .arm_shared_export(control.route, claim, &job, Err("queue_deadline_exceeded"))
                .await
                .map_err(catalog)?;
        }
        resume_queue(&mut jobs, active.last_export_attempt, |job| job.operation());
        let mut inventory = None;
        for job in jobs {
            let mut wait = "source_unavailable";
            let mut plan = if job.return_home.is_none() && job.targets.is_empty() {
                wait = if job.returning {
                    "storage_unavailable"
                } else {
                    "ie_reserved"
                };
                // Still check queue expiry and stale source evidence below.
                None
            } else {
                let snapshot: &Snapshot = match &inventory {
                    Some(snapshot) => snapshot,
                    None => inventory.insert(self.capture_inventory(active, permit)?),
                };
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
                    if ie.is_some() {
                        wait = "storage_unavailable";
                    }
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
                        wait = "ie_full";
                        for &address in &job.targets {
                            let row = snapshot.at(address)?;
                            if let Some(reason) = export_blocker(row, job.robot_only) {
                                if reason != "ie_full" {
                                    wait = reason;
                                }
                                continue;
                            }
                            if !job.robot_only
                                && active.device.ie_lock_state(address, job.operation())?
                                    != IeLockState::Available
                            {
                                wait = "ie_inaccessible";
                                continue;
                            }
                            found = Some(row);
                            break;
                        }
                        found
                    } else {
                        None
                    };
                    (source, target)
                };
                source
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
                    .transpose()?
            };
            // One authorization candidate per poll. Advance before awaiting so
            // an outer timeout cannot restart the next poll at the same head.
            let attempted = plan.is_some();
            if attempted {
                active.last_export_attempt = Some(job.operation());
                match config.authorize_move(job.principal(), &job.scope).await {
                    Ok(true) => {}
                    Ok(false) => {
                        wait = "authorization_revoked";
                        plan = None;
                    }
                    Err(error) => {
                        log::warn!("共享出库 {} 授权暂不可用：{error}", job.operation());
                        wait = "authorization_unavailable";
                        plan = None;
                    }
                }
            }
            match catalog_db
                .arm_shared_export(control.route, claim, &job, plan.as_ref().ok_or(wait))
                .await
            {
                Ok(Some(gate)) => {
                    self.step_shared_export(active, permit, &gate).await?;
                    return Ok(true);
                }
                Ok(None) => {}
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => {}
                Err(error) => return Err(catalog(error)),
            }
            if attempted {
                active.shared_export_due = Instant::now() + Duration::from_secs(1);
                return Ok(false);
            }
        }
        active.last_export_attempt = None;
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
                if !gate.robot_only
                    && !matches!(
                        device.ie_lock_state(target, operation)?,
                        IeLockState::Locked(_)
                    )
                {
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
                let submitted = std::cell::Cell::new(false);
                let mark_move = |cdb: &[u8]| {
                    if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM) {
                        submitted.set(true);
                    }
                    Ok(())
                };
                let issue = || -> Result<()> {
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
                    })
                    .with_preflight(&mark_move);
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
                    robot.move_medium_once(from, to)
                };
                if let Err(error) = issue() {
                    // Return loss to the actor synchronously. A fenced issuer
                    // cannot attest non-submission, even if FDB is reachable.
                    if !submitted.get()
                        && !reservation::ownership_lost(&error)
                        && let Err(write_error) = control
                            .catalog
                            .record_unissued_export(control.route, claim, gate, command)
                            .await
                    {
                        log::warn!(
                            "共享出库 {operation} 命令 {command} 未发令（{error}），未能记录证明：{write_error}"
                        );
                    }
                    return Err(error);
                }
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            DispatchPhase::NotIssued { .. } => {
                self.clean_shared_export(active, gate, CleanupReason::NotIssued)
                    .await?;
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            DispatchPhase::Moving { .. } | DispatchPhase::VerifiedArrival { .. } => {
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
                let snapshot = crate::daemon::executor::management::capture_arrival(
                    &arrived,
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
        let observed = if reason == CleanupReason::NotIssued {
            Some(SharedIeObservation::capture_move(
                &active.device,
                target,
                gate.binding.plan.source.address,
                gate.robot_only,
            )?)
        } else {
            None
        };
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        self.control
            .catalog
            .begin_shared_export_cleanup(
                self.control.route,
                claim,
                gate,
                lock,
                reason,
                observed.as_ref(),
            )
            .await
            .map_err(catalog)
    }
}

#[test]
fn wait_reason_tracks_export_slot_evidence() {
    let sim = crate::scsi::sim::SimLibrary::new(1, 2, 1);
    let dev = sim.changer_as(1);
    let mut robot = MediumChanger::new(&dev);
    robot.load_address_map().unwrap();
    let mut row = robot
        .read_all_status()
        .unwrap()
        .into_iter()
        .find(|row| row.element_type == ElementType::ImportExport)
        .unwrap();
    assert_eq!(export_blocker(&row, true), None);
    row.full = true;
    assert_eq!(export_blocker(&row, true), Some("ie_full"));
    row.full = false;
    row.disabled = true;
    assert_eq!(export_blocker(&row, true), Some("ie_inaccessible"));
    row.disabled = false;
    row.export_enabled = None;
    assert_eq!(export_blocker(&row, false), Some("ie_direction_unverified"));
    row.export_enabled = Some(true);
    row.import_enabled = None;
    assert_eq!(export_blocker(&row, true), Some("ie_direction_unverified"));
    assert_eq!(export_blocker(&row, false), None);
}

fn resume_queue<T>(jobs: &mut [T], last: Option<Uuid>, id: impl Fn(&T) -> Uuid) {
    if let Some(previous) = last
        && let Some(index) = jobs.iter().position(|j| id(j) == previous)
    {
        jobs.rotate_left(index + 1);
    }
}

#[test]
fn slow_denials_do_not_restart_each_poll_at_the_head() {
    let queue: Vec<_> = (1..=7).map(Uuid::from_u128).collect();
    let mut last = None;
    for expected in &queue {
        let mut snapshot = queue.clone();
        resume_queue(&mut snapshot, last, |id| *id);
        assert_eq!(snapshot[0], *expected);
        last = Some(snapshot[0]);
    }
    let mut remaining = queue[..6].to_vec();
    resume_queue(&mut remaining, last, |id| *id);
    assert_eq!(remaining, queue[..6]);
}
