//! Explicit slot moves use the changer's claim and the original mechanical gate.
use super::*;
use crate::daemon::executor::management::changer_snapshot::ElementPlacementSample;
use crate::managed_catalog::{ChangerMove, MoveLocationKind, MovePhase, UnloadObservation};
use serde_json::Value;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct MoveProgress {
    due: Option<Instant>,
    home_change: Option<futures_util::future::BoxFuture<'static, bool>>,
    // Matches the intent of this process. Clear before entering the device call.
    // A successor can confirm placement but cannot inherit permission to send.
    command: Option<(Uuid, Uuid)>,
    refused: Option<(Uuid, Uuid, &'static str)>,
    denied_unload: Option<(Uuid, Uuid)>,
    completion: Option<MoveCompletion>,
}

impl MoveProgress {
    fn take_change(&mut self) -> bool {
        use futures_util::FutureExt;
        let Some(changed) = self
            .home_change
            .as_mut()
            .and_then(|wake| wake.as_mut().now_or_never())
        else {
            return false;
        };
        self.home_change = None;
        changed
    }

    /// Only sample the local notification while waiting on the synchronous
    /// command inbox. No actor tick, FDB or device polling on the short slices.
    /// Commands retain priority and the original tick deadline never slides.
    pub(super) fn receive(
        &mut self,
        inbox: &mpsc::Receiver<ExecRequest>,
        wait: Duration,
    ) -> std::result::Result<ExecRequest, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + wait;
        while self.home_change.is_some() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match inbox.recv_timeout(remaining.min(Duration::from_millis(20))) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.take_change() {
                        self.due = None;
                        return Err(mpsc::RecvTimeoutError::Timeout);
                    }
                }
                result => return result,
            }
        }
        inbox.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    }

    fn ready(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|due| now < due) && !self.take_change() {
            return false;
        }
        self.home_change = None;
        self.due = Some(now + Duration::from_secs(1));
        true
    }

    #[cfg(test)]
    pub(super) fn advance_fixture_tick(&mut self) {
        self.due = None;
    }

    #[cfg(test)]
    pub(super) fn verify_watch_before_deadline(&mut self) {
        assert!(self.home_change.is_some());
        // Exclude the fallback even if the simulated unload took seconds.
        self.due = Some(Instant::now() + Duration::from_secs(4));
        let (_tx, rx) = mpsc::channel();
        assert!(matches!(
            self.receive(&rx, Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(
            self.due.is_none(),
            "actor failed to consume the original home event"
        );
    }
}

struct MoveCompletion {
    request: ManagementRequest,
    observation: Value,
    placements: Option<ElementPlacementSample>,
    arrival: Option<Uuid>,
}

#[derive(PartialEq)]
enum DriveReadiness {
    Changed,
    Waiting(&'static str),
    Ready,
}

// A definite mount conflict takes precedence over another missing proof.
// None means there is no complete inventory. Never publish partial rows.
fn drive_readiness(
    operation: Uuid,
    device: &dyn ScsiTransport,
    snapshot: Option<&Snapshot>,
    plan: &crate::managed_catalog::MovePlan,
    expected_generation: crate::scsi::transport::DriveMountGeneration,
    expected_identity: Uuid,
) -> DriveReadiness {
    let address = plan.source.address;
    let generation = device.drive_mount_generation(address);
    let identity = device.element_media_identity(address);
    if generation.is_some_and(|g| g != expected_generation)
        || identity.is_some_and(|id| id != expected_identity)
        || snapshot
            .is_some_and(|s| s.map != plan.map || s.drive_mount_ended(address, &plan.barcode))
    {
        return DriveReadiness::Changed;
    }
    let Some(snapshot) = snapshot else {
        return DriveReadiness::Waiting("source_unavailable");
    };
    if generation.is_none() || identity.is_none() {
        return DriveReadiness::Waiting("source_unavailable");
    }
    if snapshot.storage_unavailable(plan.destination.address) {
        return DriveReadiness::Waiting("storage_unavailable");
    }
    match snapshot
        .require_move_capabilities(plan)
        .and_then(|_| snapshot.reconcile(plan))
    {
        Ok(false) => DriveReadiness::Ready,
        Ok(true) => DriveReadiness::Changed,
        Err(error) => {
            log::warn!("归槽 {operation} 暂不可执行：{error}");
            DriveReadiness::Waiting("source_unavailable")
        }
    }
}

impl Worker {
    async fn watch_drive_return(&self, active: &mut Active, request: &ManagementRequest) {
        if request.value()["change"]["destination"] != "homeslot" {
            return;
        }
        let control = &self.control;
        match control
            .catalog
            .subscribe_home_return(&control.serial, control.route, active.claim, request)
            .await
        {
            Ok(Some(wake)) => active.moves.home_change = Some(Box::pin(wake)),
            Ok(None) => active.moves.due = None, // changed before enrollment
            Err(error) => log::debug!("归槽任务监听失败，保留原轮询间隔 {error}"),
        }
    }

    pub(super) async fn poll_move(&self, active: &mut Active, permit: &Permission) -> Result<bool> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let catalog = &control.catalog;
        let claim = active.claim;
        if let Some(completion) = active.moves.completion.as_ref() {
            let request = &completion.request;
            if completion.placements.as_ref().is_some_and(|sample| {
                active.device.changer_inventory_revision() != Some(sample.inventory_revision)
            }) {
                active.moves.completion = None;
                return Ok(true);
            }
            reservation::verify_holder(&active.device, claim.reservation())?;
            let completed = catalog
                .complete_changer_move(
                    serial,
                    route,
                    claim,
                    request,
                    &completion.observation,
                    (
                        completion.placements.as_ref().map(|sample| &sample.slots),
                        completion.arrival,
                    ),
                )
                .await;
            if let Err(error) = completed {
                // A policy change can invalidate an in-place Prepared move
                // before the inventory receipt commits. Moving still needs
                // its original outcome and inventory for reconciliation.
                if !matches!(error.domain(), CatalogError::Invalid(_)) {
                    return Err(super::catalog(error));
                }
                if !catalog
                    .reject_obsolete_prepared_move(serial, route, claim, request)
                    .await
                    .map_err(super::catalog)?
                {
                    active.moves.completion = None;
                    return Err(super::catalog(error));
                }
            }
            active.moves.completion = None;
            active.moves.command = None;
            active.pending_inventory = None;
            active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
            return Ok(true);
        }
        if !active.moves.ready(Instant::now()) {
            return Ok(false);
        }
        let Some(job) = catalog
            .next_changer_move(serial, route, claim)
            .await
            .map_err(super::catalog)?
        else {
            return Ok(false);
        };
        let request = &job.request;
        let operation = request.operation();
        // A failed refusal commit can be retried even when a temporary
        // drive hold removed the nomination in the meantime.
        if let Some((id, command)) = active.moves.denied_unload
            && id == operation
            && job
                .execution
                .as_ref()
                .and_then(|e| e.unissued_unload_command())
                == Some(command)
        {
            return self.refuse_unload(active, request, command).await;
        }
        if job.waiting_for_home {
            return Ok(true);
        }
        let awaiting_unload = job
            .execution
            .as_ref()
            .filter(|e| e.phase == MovePhase::Unloading && !e.unload_settled());
        let dispatch_command = awaiting_unload.and_then(|e| e.unload_check_command());
        let dispatch = dispatch_command.is_some();
        let before_unload = job.drive_return.as_ref().filter(|_| {
            awaiting_unload.is_some()
                || job
                    .execution
                    .as_ref()
                    .is_none_or(|execution| execution.phase == MovePhase::Prepared)
        });
        // Revoke any unconsumed grant before sampling again. The drive's
        // transaction must either have advanced the phase or see no grant,
        // even if this round fails during capture or authorization.
        if job
            .execution
            .as_ref()
            .is_some_and(|e| e.unload_verified_by(claim))
        {
            // Withdrawing our own grant can only remove authority. Doing
            // this after PR IN would leave it usable on a failed probe.
            catalog
                .record_unload_check(serial, route, claim, request, None, None)
                .await
                .map_err(super::catalog)?;
        }
        if let Some(preflight) = job.drive_preflight() {
            let plan = preflight.plan;
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            let current = catalog
                .prepare_changer_move(serial, route, claim, request, plan)
                .await
                .map_err(super::catalog)?;
            if current["status"] == "running"
                && current["execution"]["phase"] == "unloading"
                && preflight.nominated.is_none()
            {
                self.watch_drive_return(active, request).await;
                return Ok(true);
            }
            if current["status"] != "running"
                || current["execution"]["phase"] != "prepared"
                || catalog
                    .reject_obsolete_prepared_move(serial, route, claim, request)
                    .await
                    .map_err(super::catalog)?
            {
                return Ok(true);
            }
            // Keep adopting the task and rejecting obsolete plans. If
            // UNLOAD finishes during this poll, the next poll must read
            // the settled identity before sampling either endpoint.
            let Some(command) = preflight.nominated else {
                self.watch_drive_return(active, request).await;
                return Ok(true);
            };
            let sample = catalog
                .begin_unassigned_unload_check()
                .await
                .map_err(super::catalog)?;
            let revision = active.device.changer_inventory_revision();
            let snapshot = self.capture_inventory(active, permit)?;
            let ready = snapshot
                .plan(
                    request,
                    Some(plan),
                    job.onboard_home.as_ref(),
                    None,
                    &job.shared_ie_addresses,
                )
                .is_ok_and(|fresh| {
                    fresh.source == plan.source && fresh.destination == plan.destination
                });
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            if revision == active.device.changer_inventory_revision() {
                catalog
                    .record_unload_check(
                        serial,
                        route,
                        claim,
                        request,
                        Some(UnloadObservation::UnassignedHome(command, sample)),
                        (!ready).then_some("source_or_home_unavailable"),
                    )
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let snapshot = if let Some(binding) = before_unload {
            let plan = binding.plan();
            let prepared = job.execution.as_ref();
            let cancelling = prepared.is_some_and(|execution| execution.cancel_requested);
            if prepared.is_some() {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                let current = catalog
                    .prepare_changer_move(serial, route, claim, request, plan)
                    .await
                    .map_err(super::catalog)?;
                if awaiting_unload.is_some()
                    && (!dispatch || current["execution"]["unload_check"].is_null())
                {
                    // Adopt a held command before inventory can fail. Only
                    // the drive can confirm UNLOAD or request a fresh check.
                    return Ok(true);
                }
                if catalog
                    .reject_obsolete_prepared_move(serial, route, claim, request)
                    .await
                    .map_err(super::catalog)?
                {
                    return Ok(true);
                }
            }
            let defer = async |reason| {
                catalog
                    .defer_drive_return(serial, route, claim, request, reason)
                    .await
                    .map_err(super::catalog)?;
                Ok(false)
            };
            let authorized = if cancelling {
                true
            } else if !dispatch && binding.queue_expired() {
                if prepared.is_none() {
                    return Ok(false);
                }
                false
            } else {
                match self
                    .authorize_drive_return(binding.domain, binding.principal, &binding.scope)
                    .await
                {
                    Ok(allowed) => allowed,
                    Err(error) if prepared.is_none() => {
                        log::warn!("驱动器归槽 {operation} 授权暂不可用，保留原排队顺序：{error}");
                        return defer("authorization_unavailable").await;
                    }
                    Err(error) => {
                        catalog
                            .record_unload_check(
                                serial,
                                route,
                                claim,
                                request,
                                None,
                                Some("authorization_unavailable"),
                            )
                            .await
                            .map_err(super::catalog)?;
                        return Err(error);
                    }
                }
            };
            if let Some(command) = dispatch_command
                && !authorized
            {
                return self.refuse_unload(active, request, command).await;
            }
            let eligible = cancelling
                || dispatch
                || (authorized
                    && (prepared.is_none()
                        || catalog
                            .bound_drive_can_unload(serial, route, request, plan)
                            .await
                            .map_err(super::catalog)?));
            // Authorization and FDB checks can block. Sample both ends only
            // afterwards, including on transports without a revision token.
            let revision = active.device.changer_inventory_revision();
            let snapshot = match self.capture_inventory(active, permit) {
                Ok(snapshot) => Some(snapshot),
                Err(error) if reservation::ownership_lost(&error) => return Err(error),
                Err(error) if prepared.is_some() => {
                    // Even unrelated strict inventory failures must not strand
                    // a never-issued Prepared task beyond its deadline.
                    reservation::verify_holder_without_ua_retry(
                        &active.device,
                        claim.reservation(),
                    )?;
                    log::warn!("驱动器归槽 {operation} 缺少完整盘点，保留原计划：{error}");
                    None
                }
                Err(crate::error::TapeError::UnreadableDriveBarcode { addresses })
                    if addresses.contains(&binding.address()) =>
                {
                    reservation::verify_holder_without_ua_retry(
                        &active.device,
                        claim.reservation(),
                    )?;
                    None
                }
                Err(error) => return Err(error),
            };
            let readiness = drive_readiness(
                operation,
                &active.device,
                snapshot.as_ref(),
                plan,
                binding.generation(),
                binding.media_identity(),
            );
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            if revision != active.device.changer_inventory_revision() {
                return Ok(true);
            }
            if let Some(execution) = prepared {
                if cancelling {
                    if !matches!(readiness, DriveReadiness::Waiting(_))
                        && execution.unload_check_command().is_none()
                    {
                        catalog
                            .finish_prepared_drive_cancel(
                                serial,
                                route,
                                claim,
                                request,
                                plan,
                                readiness == DriveReadiness::Changed,
                            )
                            .await
                            .map_err(super::catalog)?;
                    }
                } else if !dispatch && (!eligible || readiness == DriveReadiness::Changed) {
                    catalog
                        .reject_bound_drive_before_unload(
                            serial,
                            route,
                            claim,
                            request,
                            "原驱动器装载或 MOVE 授权已经失效",
                        )
                        .await
                        .map_err(super::catalog)?;
                } else {
                    let wait = match readiness {
                        DriveReadiness::Waiting(reason) => Some(reason),
                        DriveReadiness::Changed => Some("identity_unverified"),
                        DriveReadiness::Ready => None,
                    };
                    catalog
                        .record_unload_check(
                            serial,
                            route,
                            claim,
                            request,
                            execution
                                .unload_check_command()
                                .map(|id| UnloadObservation::SharedIe(execution.phase, id)),
                            wait,
                        )
                        .await
                        .map_err(super::catalog)?;
                }
                return Ok(true);
            }
            if readiness == DriveReadiness::Changed {
                catalog
                    .end_queued_drive_mount(serial, route, claim, request)
                    .await
                    .map_err(super::catalog)?;
                return Ok(true);
            }
            if !authorized {
                self.note_move_failure(active, request, false, unavailable("MOVE 授权已经失效"))
                    .await?;
                return Ok(true);
            }
            if let DriveReadiness::Waiting(reason) = readiness {
                return defer(reason).await;
            }
            snapshot.expect("unreadable drive deferred before planning")
        } else {
            self.capture_inventory(active, permit)?
        };
        let plan = if let Some(execution) = &job.execution {
            execution.plan.clone()
        } else if let Some(binding) = &job.drive_return {
            binding.plan().clone()
        } else {
            match snapshot.plan(
                request,
                job.home.as_ref(),
                job.onboard_home.as_ref(),
                job.resources.as_ref(),
                &job.shared_ie_addresses,
            ) {
                Ok(plan) => plan,
                Err(error) => {
                    self.note_move_failure(active, request, false, error)
                        .await?;
                    return Ok(true);
                }
            }
        };
        match catalog
            .prepare_changer_move(serial, route, claim, request, &plan)
            .await
        {
            Ok(task) if task["status"] != "running" => return Ok(true),
            Ok(_) => {}
            Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => return Ok(false),
            Err(error)
                if job.execution.is_none()
                    && matches!(error.domain(), CatalogError::Invalid(_)) =>
            {
                self.note_move_failure(active, request, false, super::catalog(error))
                    .await?;
                return Ok(true);
            }
            Err(error) => return Err(super::catalog(error)),
        }
        if job
            .execution
            .as_ref()
            .is_some_and(|execution| execution.phase == MovePhase::Prepared)
            && catalog
                .reject_obsolete_prepared_move(serial, route, claim, request)
                .await
                .map_err(super::catalog)?
        {
            active.moves.command = None;
            return Ok(true);
        }
        if plan.is_direct_drive_export() {
            if Instant::now() >= active.inventory_due {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                catalog
                    .publish_changer_inventory(
                        serial,
                        route,
                        claim,
                        &snapshot.observation,
                        &snapshot.rows,
                        snapshot.element_placements.as_ref().map(|p| &p.slots),
                        None,
                    )
                    .await
                    .map_err(super::catalog)?;
                active.pending_inventory = None;
                active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
            }
            let error = match snapshot.reconcile(&plan) {
                Ok(true) => unavailable("旧版直出已观察到目标条码，缺少原交接的连续性证明"),
                Ok(false) => unavailable("旧版直出待核对，保留原检查点和占用"),
                Err(error) => error,
            };
            self.note_move_failure(active, request, true, error).await?;
            active.moves.command = None;
            return Ok(true);
        }
        // Do not stage MOVE using a snapshot taken before the drive
        // confirmed UNLOAD. Only the settled job carries the pinned UUID.
        if plan.source.kind == MoveLocationKind::Drive
            && job
                .execution
                .as_ref()
                .is_none_or(|execution| !execution.unload_settled())
        {
            if job.drive_return.is_none() && job.execution.is_none() {
                self.watch_drive_return(active, request).await;
            }
            return Ok(true);
        }
        match snapshot.reconcile(&plan) {
            Ok(true) => {
                let moving = job.execution.as_ref().is_some_and(|execution| {
                    execution.phase == MovePhase::Moving && execution.unload_settled()
                });
                return self
                    .cache_move_completion(active, job, snapshot, moving)
                    .await;
            }
            Ok(false) => {}
            Err(error) => {
                self.note_move_failure(active, request, true, error).await?;
                return Ok(true);
            }
        }
        if job
            .execution
            .as_ref()
            .is_some_and(|execution| execution.phase == MovePhase::Moving)
            && active.moves.command.is_none_or(|(id, _)| id != operation)
        {
            self.note_move_failure(
                active,
                request,
                true,
                unavailable("原 MOVE 结果尚未确认，保留原搬带计划与机械占用"),
            )
            .await?;
            return Ok(true);
        }
        let pinned_source = || {
            job.recall_mount.is_none_or(|mount| {
                mount.address == plan.source.address
                    && mount.identity.is_none_or(|id| {
                        active.device.element_media_identity(mount.address) == Some(id)
                    })
            })
        };
        if !pinned_source() {
            self.note_move_failure(
                active,
                request,
                true,
                unavailable("MOVE 前无法核实原召回实物"),
            )
            .await?;
            return Ok(true);
        }
        let unloaded_generation = job
            .execution
            .as_ref()
            .and_then(|execution| execution.unloaded_generation());
        if let Some(binding) = &job.drive_return {
            if unloaded_generation.is_none()
                || active.device.drive_mount_generation(binding.address()) != unloaded_generation
            {
                self.note_move_failure(active, request, true, unavailable("原卸载介质无法确认"))
                    .await?;
                return Ok(true);
            }
            if let Some((id, command, reason)) = active.moves.refused
                && id == operation
            {
                self.refuse_drive_move(
                    active,
                    request,
                    (Some(command), reason),
                    binding.address(),
                    unloaded_generation,
                )
                .await?;
                return Ok(true);
            }
            // A settled UNLOAD proves continuity of threading, not the
            // identity of the cartridge currently reported by the changer.
            if active.device.element_media_identity(binding.address())
                != Some(binding.media_identity())
            {
                if let Some((id, command)) = active.moves.command
                    && id == operation
                    && job
                        .execution
                        .as_ref()
                        .is_some_and(|e| e.phase == MovePhase::Moving)
                {
                    // Only this process can attest that its staged command
                    // never reached the transport. A successor cannot.
                    self.refuse_drive_move(
                        active,
                        request,
                        (Some(command), "move_not_issued"),
                        binding.address(),
                        unloaded_generation,
                    )
                    .await?;
                } else {
                    self.refuse_drive_move(
                        active,
                        request,
                        (None, "identity_unverified"),
                        binding.address(),
                        unloaded_generation,
                    )
                    .await?;
                }
                return Ok(true);
            }
            if job
                .execution
                .as_ref()
                .is_some_and(|e| e.phase != MovePhase::Moving)
                && !self
                    .authorize_drive_return(binding.domain, binding.principal, &binding.scope)
                    .await?
            {
                self.refuse_drive_move(
                    active,
                    request,
                    (None, "authorization_revoked"),
                    binding.address(),
                    unloaded_generation,
                )
                .await?;
                return Ok(true);
            }
        }
        if !snapshot
            .at(plan.source.address)?
            .accessible
            .unwrap_or(false)
        {
            return Ok(true);
        }
        if let Err(error) = snapshot.require_move_capabilities(&plan) {
            self.note_move_failure(active, request, true, error).await?;
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        let command = active
            .moves
            .command
            .filter(|(id, _)| *id == operation)
            .map_or_else(Uuid::new_v4, |(_, command)| command);
        active.moves.command = Some((operation, command));
        match catalog
            .stage_changer_move(serial, route, claim, request, command)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                active.moves.command = None;
                return Ok(true);
            }
            Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => return Ok(true),
            Err(error)
                if job.drive_return.is_some()
                    && matches!(error.domain(), CatalogError::Invalid(_)) =>
            {
                self.note_move_failure(active, request, true, super::catalog(error))
                    .await?;
                return Ok(true);
            }
            Err(error) => return Err(super::catalog(error)),
        }

        // The checkpoint commit may have waited. Confirm the exact positions
        // again under this claim before entering the single physical command.
        let revision = active.device.changer_inventory_revision();
        let fresh = self.capture_inventory(active, permit)?;
        match fresh.reconcile(&plan) {
            Ok(true) => {
                return self.cache_move_completion(active, job, fresh, true).await;
            }
            Ok(false) => {}
            Err(error) => {
                self.note_move_failure(active, request, true, error).await?;
                return Ok(true);
            }
        }
        if let Err(error) = fresh.require_move_capabilities(&plan) {
            self.note_move_failure(active, request, true, error).await?;
            return Ok(true);
        }
        Snapshot::enabled(fresh.at(plan.source.address)?, true)?;
        if let Some(binding) = &job.drive_return
            && !self
                .authorize_drive_return(binding.domain, binding.principal, &binding.scope)
                .await?
        {
            self.refuse_drive_move(
                active,
                request,
                (Some(command), "authorization_revoked"),
                binding.address(),
                unloaded_generation,
            )
            .await?;
            return Ok(true);
        }
        if job.drive_return.is_some() && revision.is_none() {
            let latest = self.capture_inventory(active, permit)?;
            if latest.reconcile(&plan)? {
                return self.cache_move_completion(active, job, latest, true).await;
            }
            latest.require_move_capabilities(&plan)?;
            Snapshot::enabled(latest.at(plan.source.address)?, true)?;
        }
        let submission = super::shared_ie::MovePreflight::default();
        let verify_source = |cdb: &[u8]| {
            if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM) && !pinned_source() {
                return Err(unavailable("MOVE 前无法核实原召回实物"));
            }
            if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM)
                && let Some(binding) = &job.drive_return
                && (revision != active.device.changer_inventory_revision()
                    || active.device.drive_mount_generation(binding.address())
                        != unloaded_generation
                    || active.device.element_media_identity(binding.address())
                        != Some(binding.media_identity()))
            {
                return Err(unavailable("MOVE 前无法确认原卸载介质的代次和身份"));
            }
            submission.check(cdb)
        };
        let issue = || -> Result<()> {
            let checked =
                super::super::executor::operation_guard::Guard::new(&active.device, || {
                    reservation::verify_holder_without_ua_retry(
                        &active.device,
                        claim.reservation(),
                    )?;
                    match futures_executor::block_on(
                        catalog
                            .require_changer_move_command(serial, route, claim, request, command),
                    ) {
                        Err(error)
                            if job.drive_return.is_some()
                                && matches!(error.domain(), CatalogError::Invalid(_)) =>
                        {
                            submission.record_policy(false);
                            Ok(())
                        }
                        result => result.map_err(super::catalog),
                    }
                })
                .with_preflight(&verify_source);
            let mut robot = MediumChanger::new(&checked);
            if robot.load_address_map()? != &plan.map {
                return Err(unavailable("MOVE 前地址 map 已改变，保留原搬带计划"));
            }
            log::info!("机械手执行搬带任务 {operation}，条码 {}", plan.barcode);
            active.device.with_move_intent(
                crate::managed_catalog::ChangerMoveIntent {
                    operation,
                    command: Some(command),
                    source: plan.source.address,
                    destination: plan.destination.address,
                },
                || robot.move_medium_once(plan.source.address, plan.destination.address),
            )
        };
        match issue() {
            Err(error) if submission.unissued(&error) && job.drive_return.is_some() => {
                log::warn!("驱动器归槽未下发 MOVE，任务 {operation}，命令 {command}，{error}");
                let binding = job.drive_return.as_ref().expect("checked above");
                self.refuse_drive_move(
                    active,
                    request,
                    (Some(command), "move_not_issued"),
                    binding.address(),
                    unloaded_generation,
                )
                .await?;
            }
            Err(error) => {
                if !submission.unissued(&error) {
                    active.moves.command = None;
                }
                if reservation::ownership_lost(&error) {
                    return Err(error);
                }
                self.note_move_failure(active, request, true, error).await?;
            }
            Ok(()) => active.moves.command = None,
        }
        Ok(true)
    }

    async fn cache_move_completion(
        &self,
        active: &mut Active,
        job: ChangerMove,
        sample: Snapshot,
        moving: bool,
    ) -> Result<bool> {
        // Arrival ends local permission to send. The original command and
        // gate remain in FDB until a complete observation commits.
        active.moves.command = None;
        let request = job.request;
        let destination = job
            .drive_return
            .as_ref()
            .map(|b| b.plan().destination.address)
            .or_else(|| {
                job.recall_mount
                    .and_then(|m| m.identity)
                    .and_then(|_| job.execution.as_ref().map(|e| e.plan.destination.address))
            });
        let arrival = destination.and_then(|address| active.device.element_media_identity(address));
        if let Some(id) = job.recall_mount.and_then(|m| m.identity)
            && (!moving || arrival != Some(id))
        {
            self.note_move_failure(
                active,
                &request,
                true,
                unavailable("归槽目标缺少原召回实物证明"),
            )
            .await?;
            return Ok(true);
        }
        if let Some(binding) = &job.drive_return
            && (!moving
                || !binding.confirms_arrival(
                    &sample.observation,
                    sample.element_placements.as_ref().map(|p| &p.slots),
                    arrival,
                ))
        {
            self.note_move_failure(
                active,
                &request,
                true,
                unavailable("归槽目标缺少原装载介质的到位证明"),
            )
            .await?;
            return Ok(true);
        }
        active.moves.completion = Some(MoveCompletion {
            request,
            observation: sample.observation,
            placements: sample.element_placements,
            arrival,
        });
        Ok(true)
    }

    async fn refuse_unload(
        &self,
        active: &mut Active,
        request: &ManagementRequest,
        command: Uuid,
    ) -> Result<bool> {
        active.moves.denied_unload = Some((request.operation(), command));
        let control = &self.control;
        if control
            .catalog
            .record_unload_check(
                &control.serial,
                control.route,
                active.claim,
                request,
                Some(UnloadObservation::SharedIe(MovePhase::Unloading, command)),
                Some("authorization_revoked"),
            )
            .await
            .map_err(super::catalog)?
        {
            active.moves.denied_unload = None;
        }
        Ok(true)
    }

    async fn refuse_drive_move(
        &self,
        active: &mut Active,
        request: &ManagementRequest,
        refusal: (Option<Uuid>, &'static str),
        address: u16,
        expected: Option<crate::scsi::transport::DriveMountGeneration>,
    ) -> Result<()> {
        // If the commit times out, retry only this proof, never the device call.
        active.moves.refused = refusal.0.map(|id| (request.operation(), id, refusal.1));
        let claim = active.claim;
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        let generation = active
            .device
            .drive_mount_generation(address)
            .filter(|id| Some(*id) == expected)
            .ok_or_else(|| unavailable("原卸载介质已改变，无法结清拒绝的 MOVE"))?;
        self.control
            .catalog
            .record_unissued_drive_return(
                &self.control.serial,
                self.control.route,
                claim,
                request,
                refusal,
                generation,
            )
            .await
            .map_err(super::catalog)?;
        active.moves.command = None;
        active.moves.refused = None;
        // Keep the unloaded tape reserved while waiting for authorization.
        active.moves.due = Some(Instant::now() + INVENTORY_RPC_BUDGET);
        Ok(())
    }

    async fn authorize_drive_return(
        &self,
        domain: Uuid,
        principal: Uuid,
        scope: &crate::managed_catalog::MoveBatchScope,
    ) -> Result<bool> {
        let Some(config) = &self.shared_ie else {
            return Ok(false);
        };
        if config.management_domain() != domain {
            return Ok(false);
        }
        config.authorize_move(principal, scope).await
    }

    async fn note_move_failure(
        &self,
        active: &Active,
        request: &ManagementRequest,
        prepared: bool,
        error: crate::error::TapeError,
    ) -> Result<()> {
        let control = &self.control;
        let mut detail = error.to_string();
        detail.truncate(detail.floor_char_boundary(2048));
        let task = control
            .catalog
            .note_changer_move_failure(
                &control.serial,
                control.route,
                active.claim,
                request,
                prepared,
                &detail,
            )
            .await
            .map_err(catalog)?;
        let execution = &task["execution"];
        if prepared && execution["error"] != detail {
            // poll_move already limits inventory attempts to once a second.
            log::debug!(
                "库 {} 归槽 {}，阶段 {}，目标 {}，保留原发令状态，盘点诊断：{}",
                control.serial,
                request.operation(),
                execution["phase"],
                execution["plan"]["destination"]["address"],
                detail
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod wake_tests {
    use super::*;

    #[test]
    fn original_home_notification_is_one_shot_with_deadline_fallback() {
        let mut moves = MoveProgress::default();
        let now = Instant::now();
        assert!(moves.ready(now));
        let tick = now + Duration::from_millis(100);
        moves.home_change = Some(Box::pin(std::future::ready(true)));
        assert!(moves.ready(tick));
        assert!(!moves.ready(tick));
        moves.home_change = Some(Box::pin(std::future::ready(false)));
        assert!(!moves.ready(tick));
        assert!(!moves.ready(tick));
        moves.home_change = Some(Box::pin(std::future::pending()));
        assert!(!moves.ready(tick));
        assert!(moves.ready(tick + Duration::from_secs(1)));
        assert!(moves.home_change.is_none());
    }
}
