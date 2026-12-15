//! Device side of authenticated shared-slot export.
use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::managed_catalog::StationTask;
use crate::managed_catalog::{
    CleanupReason, DispatchPhase, ExportDispatch, ExportWork, MovePlan, QueuedMove,
    SharedIeObservation,
};
use crate::scsi::transport::IeLockState;
use uuid::Uuid;

// An outer lease deadline can drop the future without returning an error.
// Preserve the refusal in this execution round until an explicit grant.
pub(super) async fn authorize_or_stop<T>(
    stopped: &mut Option<T>,
    refusal: T,
    check: impl Future<Output = Result<bool>>,
) -> Result<bool> {
    *stopped = Some(refusal);
    let approved = check.await?;
    if approved {
        *stopped = None;
    }
    Ok(approved)
}

async fn lock_authorization_failure(
    config: &SharedIeGatewayConfig,
    gate: &ExportDispatch,
    stopped: &mut Option<(Uuid, Option<IeLockState>, CleanupReason)>,
    lock: Option<IeLockState>,
) -> Option<CleanupReason> {
    match authorize_or_stop(
        stopped,
        (gate.name(), lock, CleanupReason::AuthorizationUnavailable),
        config.authorize_move(gate.binding.principal, &gate.scope),
    )
    .await
    {
        Ok(true) => None,
        Ok(false) => Some(CleanupReason::AuthorizationRevoked),
        Err(error) => {
            log::warn!("共享出库 {} 锁站阶段授权失败：{error}", gate.name());
            Some(CleanupReason::AuthorizationUnavailable)
        }
    }
}

// Retry only the missing evidence. Never replace an acquired operation token.
pub(super) fn cleanup_lock(
    previous: IeLockState,
    read: impl FnOnce() -> Result<IeLockState>,
) -> Result<IeLockState> {
    match previous {
        IeLockState::Locked(_) => Ok(previous),
        _ => read(),
    }
}

// The transport validates the reservation atomically with submission. Run
// the fallible PR read before consuming the durable permission, never after.
pub(super) async fn claim_station_command(
    control: &DeviceCatalog,
    device: &GuardedTransport,
    claim: DeviceClaim,
    task: StationTask<'_>,
) -> Result<bool> {
    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
    control
        .catalog
        .claim_station_command(control.route, claim, task)
        .await
        .map_err(catalog)
}

#[test]
fn cleanup_rechecks_after_door_closes_but_preserves_acquired_token() {
    use crate::scsi::transport::ScsiTransport;
    let sim = crate::scsi::sim::SimLibrary::new(1, 2, 1);
    let dev = sim.changer_as(1);
    let mut robot = MediumChanger::new(&dev);
    robot.load_address_map().unwrap();
    let address = robot
        .read_all_status()
        .unwrap()
        .into_iter()
        .find(|row| row.element_type == ElementType::ImportExport)
        .unwrap()
        .address;
    let operation = Uuid::new_v4();
    let read = || dev.ie_lock_state(address, operation);
    sim.set_ie_station_open(true).unwrap();
    let previous = read().unwrap();
    assert_eq!(previous, IeLockState::Unavailable);
    sim.set_ie_station_open(false).unwrap();
    assert_eq!(
        cleanup_lock(previous, read).unwrap(),
        IeLockState::Available
    );
    let held = IeLockState::Locked([1; 24]);
    assert_eq!(
        cleanup_lock(IeLockState::Available, || Ok(held)).unwrap(),
        held
    );
    assert_eq!(
        cleanup_lock(held, || panic!("must keep token")).unwrap(),
        held
    );
}

fn filter_deferred<T>(
    jobs: &mut Vec<T>,
    deferred: &mut std::collections::BTreeSet<Uuid>,
    operation: impl Fn(&T) -> Uuid,
) {
    deferred.retain(|id| jobs.iter().any(|job| operation(job) == *id));
    jobs.retain(|job| !deferred.contains(&operation(job)));
}

// Register before awaiting so a cancelled authorization is also deferred.
// A later reservation conflict must never change an authorized job's priority.
async fn authorize_candidate(
    deferred: &mut std::collections::BTreeSet<Uuid>,
    operation: Uuid,
    check: impl Future<Output = Result<bool>>,
) -> Result<bool> {
    deferred.insert(operation);
    let allowed = check.await?;
    if allowed {
        deferred.remove(&operation);
    }
    Ok(allowed)
}

#[tokio::test]
async fn renewal_does_not_reauthorize_a_cancelled_lock_check() {
    let permit = Permission::default();
    let end = Instant::now() + Duration::from_millis(50);
    assert!(permit.renew(1, Phase::Serving, end));
    let deadline = permit.deadline(1, Phase::Serving).unwrap();
    let mut stopped = None;
    let token = IeLockState::Locked([9; 24]);
    let operation = Uuid::new_v4();
    let refusal = (operation, token, CleanupReason::AuthorizationUnavailable);
    let check = async {
        assert!(permit.renew(1, Phase::Serving, end + Duration::from_secs(10)));
        std::future::pending().await
    };
    assert!(
        tokio::time::timeout_at(
            deadline.into(),
            authorize_or_stop(&mut stopped, refusal, check)
        )
        .await
        .is_err()
    );
    assert!(permit.allows(1, Phase::Serving));
    assert!(stopped == Some(refusal));
}

#[tokio::test]
async fn recovered_source_keeps_fifo_priority_after_another_authorization_fails() {
    let [a, b, c] = [1, 2, 3].map(Uuid::from_u128);
    // A had no source on the first poll. Only B failed authorization.
    let mut deferred = std::collections::BTreeSet::new();
    assert!(
        !authorize_candidate(&mut deferred, b, async { Ok(false) })
            .await
            .unwrap()
    );
    let mut jobs = vec![a, b, c];
    filter_deferred(&mut jobs, &mut deferred, |id| *id);
    assert_eq!(jobs, [a, c]);
    // A now passes authorization but loses the reservation race. It must
    // still precede C when the conflict clears on the following poll.
    assert!(
        authorize_candidate(&mut deferred, a, async { Ok(true) })
            .await
            .unwrap()
    );
    let mut jobs = vec![a, c];
    filter_deferred(&mut jobs, &mut deferred, |id| *id);
    assert!(deferred.is_empty());
    assert_eq!(jobs, [a, c]);
}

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
        // All batch types share one physical FIFO. Recheck each selected
        // index in its own admission transaction after any device reads.
        let mut jobs = jobs;
        filter_deferred(
            &mut jobs,
            &mut active.deferred_exports,
            QueuedMove::operation,
        );
        let mut inventory = None;
        for candidate in jobs {
            let job = match candidate {
                QueuedMove::Intake { order, operation } => {
                    if catalog_db
                        .try_arm_queued_return(
                            control.route,
                            &control.serial,
                            claim,
                            order,
                            operation,
                        )
                        .await
                        .map_err(catalog)?
                        .is_some()
                    {
                        active.deferred_exports.clear();
                        return Ok(true);
                    }
                    continue;
                }
                QueuedMove::Drive { order, operation } => {
                    if catalog_db
                        .try_queue_drive_return(
                            control.route,
                            &control.serial,
                            claim,
                            order,
                            operation,
                        )
                        .await
                        .map_err(catalog)?
                    {
                        active.deferred_exports.clear();
                        // Let the ordinary MOVE actor pick up the child now.
                        return Ok(false);
                    }
                    continue;
                }
                QueuedMove::Export(job) => job,
            };
            if job.queue_deadline <= chrono::Utc::now().timestamp() {
                catalog_db
                    .arm_shared_export(control.route, claim, &job, Err("queue_deadline_exceeded"))
                    .await
                    .map_err(catalog)?;
                continue;
            }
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
                        && (job.source_identity.is_none()
                            || active.device.element_media_identity(row.address).is_some())
                        && row.is_data_medium()
                        && Snapshot::enabled(row, true).is_ok()
                });
                // The durable plan always describes the reserved home and I/E pair.
                let (source, target) = if let Some(home) = job.return_home {
                    let ie = source.filter(|row| {
                        row.element_type == ElementType::ImportExport
                            && (job.source_generation.is_none()
                                || active.device.ie_slot_generation(row.address).is_some())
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
            // Defer only this candidate for the rest of the sweep, including
            // when the outer deadline interrupts the authorization call.
            let attempted = plan.is_some();
            if attempted {
                match authorize_candidate(
                    &mut active.deferred_exports,
                    job.operation(),
                    config.authorize_move(job.principal(), &job.scope),
                )
                .await
                {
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
                    active.deferred_exports.clear();
                    self.step_shared_export(active, permit, &gate).await?;
                    return Ok(true);
                }
                Ok(None) => {}
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => continue,
                Err(error) => return Err(catalog(error)),
            }
            if attempted && plan.is_none() {
                active.shared_export_due = Instant::now() + Duration::from_secs(1);
                return Ok(false);
            }
        }
        active.deferred_exports.clear();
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
                if let Some((id, lock, reason)) = active.stopped_export
                    && id == operation
                {
                    let lock = lock
                        .map(|state| {
                            cleanup_lock(state, || device.ie_lock_state(target, operation))
                        })
                        .transpose()?;
                    return self.stop_export(active, gate, lock, reason).await;
                }
                let config = self.shared_ie.as_ref().expect("shared I/E authorizer");
                let mut lock = if gate.robot_only {
                    None
                } else {
                    Some(device.ie_lock_state(target, operation)?)
                };
                if chrono::Utc::now().timestamp() >= gate.queue_deadline {
                    return self
                        .stop_export(active, gate, lock, CleanupReason::QueueDeadlineExceeded)
                        .await;
                }
                if let Some(reason) =
                    lock_authorization_failure(config, gate, &mut active.stopped_export, lock).await
                {
                    return self.stop_export(active, gate, lock, reason).await;
                }
                if lock.is_some() && !matches!(lock, Some(IeLockState::Locked(_))) {
                    if lock != Some(IeLockState::Available) {
                        return Ok(());
                    }
                    if !claim_station_command(control, device, claim, StationTask::Export(gate))
                        .await?
                    {
                        return Ok(());
                    }
                    lock = Some(IeLockState::Locked(device.acquire_ie_lock(
                        target,
                        operation,
                        claim.reservation(),
                    )?));
                } else {
                    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
                }
                let before = capture()?;
                if !before.confirms(&gate.binding, returning) {
                    return self
                        .stop_export(active, gate, lock, CleanupReason::OriginalSourceChanged)
                        .await;
                }
                if let Some(reason) =
                    lock_authorization_failure(config, gate, &mut active.stopped_export, lock).await
                {
                    return self.stop_export(active, gate, lock, reason).await;
                }
                let command = Uuid::new_v4();
                match control
                    .catalog
                    .begin_shared_export_command(control.route, claim, gate, command, &before)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(()),
                    Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => {
                        // Locking owns the worker tick. Refresh missing or expired
                        // FDB evidence here before attempting the original gate again.
                        active.pending_inventory = None;
                        active.inventory_due = Instant::now();
                        return Box::pin(self.refresh_inventory(active, permit)).await;
                    }
                    Err(error) if matches!(error.domain(), CatalogError::HomeConflict) => {
                        return self
                            .stop_export(active, gate, lock, CleanupReason::HomeConflict)
                            .await;
                    }
                    Err(error)
                        if matches!(
                            error.domain(),
                            CatalogError::Incomplete | CatalogError::Invalid(_)
                        ) =>
                    {
                        return self
                            .stop_export(active, gate, lock, CleanupReason::OriginalSourceChanged)
                            .await;
                    }
                    Err(error) => return Err(catalog(error)),
                }
                issue_shared_export(
                    control,
                    claim,
                    gate,
                    command,
                    &before,
                    &mut active.stopped_export_move,
                )
                .await?;
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            DispatchPhase::DeviceRejected { .. } | DispatchPhase::NotIssued { .. } => {
                active.stopped_export_move = None;
                let reason = if matches!(gate.phase, DispatchPhase::DeviceRejected { .. }) {
                    CleanupReason::DeviceRejected
                } else {
                    CleanupReason::NotIssued
                };
                self.clean_shared_export(active, gate, reason).await?;
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            DispatchPhase::Moving { command }
                if let Some(proof) = &active.stopped_export_move
                    && proof.operation == operation
                    && proof.phase == command =>
            {
                // Only this issuer observed the original response.
                control
                    .catalog
                    .record_stopped_export(
                        control.route,
                        claim,
                        gate,
                        command,
                        proof.rejection.as_deref(),
                    )
                    .await
                    .map_err(catalog)?;
                active.stopped_export_move = None;
            }
            DispatchPhase::Moving { .. } | DispatchPhase::VerifiedArrival { .. } => {
                if !gate.robot_only
                    && !matches!(
                        device.ie_lock_state(target, operation)?,
                        IeLockState::Locked(_)
                    )
                {
                    drop(_activity);
                    return self.refresh_inventory(active, permit).await;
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
                        if !claim_station_command(control, device, claim, StationTask::Export(gate))
                            .await?
                        {
                            return Ok(());
                        }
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

    async fn stop_export(
        &self,
        active: &mut Active,
        gate: &ExportDispatch,
        lock: Option<IeLockState>,
        reason: CleanupReason,
    ) -> Result<()> {
        // Use the acquisition token, never a new read between refusal and
        // recording Cleaning. Only Cleaning may verify and release the lock.
        active.stopped_export = Some((gate.name(), lock, reason));
        self.control
            .catalog
            .begin_shared_export_cleanup(self.control.route, active.claim, gate, lock, reason, None)
            .await
            .map_err(catalog)?;
        active.stopped_export = None;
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
        let observed = if matches!(
            reason,
            CleanupReason::NotIssued | CleanupReason::DeviceRejected
        ) {
            Some(SharedIeObservation::capture_move(
                &active.device,
                target,
                gate.binding.plan.source.address,
                gate.robot_only,
            )?)
        } else {
            None
        };
        let snapshot = if let Some(observed) = &observed {
            let snapshot = crate::daemon::executor::management::capture_arrival(
                observed,
                &self.control.serial,
                &self.drives,
                claim.node,
                claim.round,
            )?;
            snapshot.robot()?;
            if !observed.matches_inventory(&snapshot.map, &snapshot.rows) {
                return Ok(());
            }
            Some(snapshot)
        } else {
            None
        };
        let evidence = observed
            .as_ref()
            .zip(snapshot.as_ref())
            .map(
                |(observed, sample)| crate::managed_catalog::ExportCleanupEvidence {
                    observed,
                    inventory: &sample.observation,
                    placements: sample.element_placements.as_ref().map(|p| &p.slots),
                },
            );
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        self.control
            .catalog
            .begin_shared_export_cleanup(self.control.route, claim, gate, lock, reason, evidence)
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

// Retain the original response until the catalog records this stopped command.
#[derive(Debug, PartialEq)]
pub(in crate::daemon) struct StoppedMove<T> {
    pub operation: Uuid,
    pub phase: T,
    pub rejection: Option<Vec<u8>>,
}

// Do not forward another command after policy denial.
#[derive(Default)]
pub(super) struct MovePreflight {
    policy_denied: std::cell::Cell<bool>,
    submitted: std::cell::Cell<bool>,
}

impl MovePreflight {
    pub(super) fn record_policy(&self, allowed: bool) {
        if !allowed {
            self.policy_denied.set(true);
        }
    }
    pub(super) fn check(&self, cdb: &[u8]) -> Result<()> {
        if self.policy_denied.get() {
            return Err(unavailable("共享搬带实物身份或争议修订已变化"));
        }
        if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM) {
            self.submitted.set(true);
        }
        Ok(())
    }
    pub(super) fn stopped<T>(
        &self,
        operation: Uuid,
        phase: T,
        error: &crate::error::TapeError,
    ) -> Option<StoppedMove<T>> {
        let rejection = if self.unissued(error) {
            None
        } else {
            // A hardware/medium error can mean partial transport. Only a current
            // ILLEGAL REQUEST proves the device rejected this submitted MOVE.
            if !self.submitted.get()
                || reservation::ownership_lost(error)
                || !crate::daemon::executor::operation_guard::confirmed_device_failure(error)
            {
                return None;
            }
            let crate::error::TapeError::ScsiCommand {
                sense_key: 5,
                sense: Some(sense),
                ..
            } = error
            else {
                return None;
            };
            Some(sense.raw_bytes().to_vec())
        };
        Some(StoppedMove {
            operation,
            phase,
            rejection,
        })
    }
    pub(super) fn unissued(&self, error: &crate::error::TapeError) -> bool {
        !self.submitted.get() && !reservation::ownership_lost(error)
    }
}

#[test]
fn only_complete_current_illegal_request_proves_submitted_move_rejection() {
    use crate::error::TapeError;
    let submission = MovePreflight::default();
    let operation = Uuid::new_v4();
    submission
        .check(&[crate::scsi::cdb::opcode::MOVE_MEDIUM])
        .unwrap();
    for (response, key, len) in [
        (0x70, 5, 18),
        (0x70, 5, 14),
        (0x71, 5, 18),
        (0x70, 4, 18),
        (0x70, 6, 18),
        (0x70, 2, 18),
        (0x70, 11, 18),
    ] {
        let mut raw = vec![0; len];
        raw[0] = response;
        raw[2] = key;
        raw[7] = 10;
        raw[12] = 0x24;
        let error = TapeError::ScsiCommand {
            status: 2,
            sense_key: key,
            asc: 0x24,
            ascq: 0,
            sense: Some(Box::new(crate::scsi::sense::SenseInfo::from_bytes(&raw))),
        };
        let proof = submission.stopped(operation, (), &error);
        assert_eq!(
            proof.and_then(|p| p.rejection),
            ((response, key, len) == (0x70, 5, 18)).then_some(raw)
        );
    }
    for error in [
        TapeError::Io(std::io::ErrorKind::TimedOut.into()),
        TapeError::OwnershipLost {
            device: "sim".into(),
            detail: "fenced".into(),
        },
    ] {
        assert!(submission.stopped(operation, (), &error).is_none());
    }
}

#[test]
fn policy_denial_stops_submission_without_fencing_the_holder() {
    let check = MovePreflight::default();
    check.record_policy(false);
    check.record_policy(true);
    let error = check
        .check(&[crate::scsi::cdb::opcode::MOVE_MEDIUM])
        .unwrap_err();
    assert!(check.unissued(&error));
    let fresh = MovePreflight::default();
    fresh
        .check(&[crate::scsi::cdb::opcode::MOVE_MEDIUM])
        .unwrap();
    assert!(!fresh.unissued(&error));
}

pub(in crate::daemon) async fn issue_shared_export(
    control: &DeviceCatalog,
    claim: DeviceClaim,
    gate: &ExportDispatch,
    command: Uuid,
    before: &SharedIeObservation<'_>,
    stopped: &mut Option<StoppedMove<Uuid>>,
) -> Result<()> {
    let device = before.device();
    let operation = gate.name();
    let plan = &gate.binding.plan;
    let (source, target) = (plan.source.address, plan.destination.address);
    let returning = gate.returning.is_some();
    let submission = MovePreflight::default();
    let mark_move = |cdb: &[u8]| submission.check(cdb);
    let issue = || -> Result<()> {
        let checked = Guard::new(device, || {
            reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
            let allowed =
                futures_executor::block_on(control.catalog.shared_export_command_allowed(
                    control.route,
                    claim,
                    &control.serial,
                    operation,
                    command,
                ))
                .map_err(catalog)?;
            submission.record_policy(allowed);
            Ok(())
        })
        .with_preflight(&mark_move);
        let mut robot = MediumChanger::new(&checked);
        if robot.load_address_map()? != &plan.map
            || !before.confirms(&gate.binding, returning)
            || gate.robot_only && {
                let current = SharedIeObservation::capture_move(device, target, source, true)?;
                !before.same_move_evidence(&current) || !current.confirms(&gate.binding, returning)
            }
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
        let Some(proof) = submission.stopped(operation, command, &error) else {
            return Err(error);
        };
        let proof = stopped.insert(proof);
        #[cfg(test)]
        tokio::task::yield_now().await;
        reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
        if let Err(write_error) = control
            .catalog
            .record_stopped_export(
                control.route,
                claim,
                gate,
                command,
                proof.rejection.as_deref(),
            )
            .await
        {
            log::warn!(
                "共享出库 {operation} 命令 {command} 已停止（{error}），未能记录证明：{write_error}"
            );
        } else {
            *stopped = None;
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::daemon) async fn recover_export_fixture(
    control: &DeviceCatalog,
    claim: DeviceClaim,
    drives: &[String],
    sim: &crate::scsi::sim::SimLibrary,
    gate: &ExportDispatch,
    proof: Option<StoppedMove<Uuid>>,
) {
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(30)
    ));
    let dev = GuardedTransport::new(
        Box::new(sim.changer_as(u32::from(claim.node))),
        permit.clone(),
        claim.round,
    );
    let mut active = Active::new(claim, None, dev);
    active.stopped_export_move = proof;
    let worker = Worker {
        control: control.clone(),
        drives: drives.to_vec(),
        node: claim.node,
        events: mpsc::channel().0,
        writable: true,
        shared_ie: None,
    };
    worker
        .step_shared_export(&mut active, &permit, gate)
        .await
        .unwrap();
    assert!(active.stopped_export_move.is_none());
}
