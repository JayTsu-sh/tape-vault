//! Explicit slot moves use the changer's claim and the original mechanical gate.
use super::*;
use crate::daemon::executor::management::changer_snapshot::ElementPlacementSample;
use crate::managed_catalog::{MoveLocationKind, MovePhase};
use serde_json::Value;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct MoveProgress {
    due: Option<Instant>,
    // Matches the intent of this process. Clear before entering the device call.
    // A successor can confirm placement but cannot inherit permission to send.
    command: Option<(Uuid, Uuid)>,
    refused: Option<(Uuid, Uuid, &'static str)>,
    completion: Option<MoveCompletion>,
}

struct MoveCompletion {
    request: ManagementRequest,
    observation: Value,
    placements: Option<ElementPlacementSample>,
    arrival: Option<Uuid>,
}

impl Worker {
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
                if !matches!(error.domain(), CatalogError::Invalid(_))
                    || !catalog
                        .reject_obsolete_prepared_move(serial, route, claim, request)
                        .await
                        .map_err(super::catalog)?
                {
                    return Err(super::catalog(error));
                }
            }
            active.moves.completion = None;
            active.moves.command = None;
            active.pending_inventory = None;
            active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
            return Ok(true);
        }
        if active.moves.due.is_some_and(|due| Instant::now() < due) {
            return Ok(false);
        }
        active.moves.due = Some(Instant::now() + Duration::from_secs(1));
        let Some(job) = catalog
            .next_changer_move(serial, route, claim)
            .await
            .map_err(super::catalog)?
        else {
            return Ok(false);
        };
        let request = &job.request;
        let operation = request.operation();
        let snapshot = self.capture_inventory(active, permit)?;
        let plan = if let Some(execution) = &job.execution {
            execution.plan.clone()
        } else if let Some(binding) = &job.drive_return {
            binding.plan().clone()
        } else {
            match snapshot.plan(
                request,
                job.home.as_ref(),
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
        if let Some(binding) = &job.drive_return
            && job.execution.is_none()
        {
            if binding.queue_expired() {
                return Ok(false);
            }
            let defer = async |reason| {
                catalog
                    .defer_drive_return(serial, route, claim, request, reason)
                    .await
                    .map_err(super::catalog)?;
                Ok(false)
            };
            let authorized = match self
                .authorize_drive_return(binding.domain, binding.principal, &binding.scope)
                .await
            {
                Ok(allowed) => allowed,
                Err(error) => {
                    log::warn!("驱动器归槽 {operation} 授权暂不可用，保留原排队顺序：{error}");
                    return defer("authorization_unavailable").await;
                }
            };
            if !authorized {
                self.note_move_failure(active, request, false, unavailable("MOVE 授权已经失效"))
                    .await?;
                return Ok(true);
            }
            let generation = active.device.drive_mount_generation(binding.address());
            let identity = active.device.element_media_identity(binding.address());
            if generation.is_some_and(|g| g != binding.generation())
                || identity.is_some_and(|id| id != binding.media_identity())
                || (snapshot.map == plan.map
                    && snapshot.drive_mount_ended(binding.address(), &plan.barcode))
            {
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                catalog
                    .end_queued_drive_mount(serial, route, claim, request)
                    .await
                    .map_err(super::catalog)?;
                return Ok(true);
            }
            if snapshot.map == plan.map
                && snapshot.at(binding.address()).is_ok_and(|source| {
                    source.disabled || source.exception || source.volume_tag.is_none()
                })
            {
                return defer("source_unavailable").await;
            }
            // A successful arrival is already covered by the unique barcode
            // at a different address above. No gate has been acquired yet.
            if let Err(error) = snapshot.reconcile(&plan) {
                self.note_move_failure(active, request, false, error)
                    .await?;
                return Ok(true);
            }
            if generation.is_none() || identity.is_none() {
                return defer("source_unavailable").await;
            }
        }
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
        if let Some(binding) = &job.drive_return
            && let Some(execution) = &job.execution
            && execution.phase == MovePhase::Prepared
            && (binding.queue_expired()
                || !self
                    .authorize_drive_return(binding.domain, binding.principal, &binding.scope)
                    .await?
                || active.device.drive_mount_generation(binding.address())
                    != Some(binding.generation())
                || active
                    .device
                    .element_media_identity(binding.address())
                    .is_some_and(|id| id != binding.media_identity())
                || !catalog
                    .bound_drive_can_unload(serial, route, request, &plan)
                    .await
                    .map_err(super::catalog)?)
            && catalog
                .reject_bound_drive_before_unload(
                    serial,
                    route,
                    claim,
                    request,
                    "原驱动器装载或 MOVE 授权已经失效",
                )
                .await
                .map_err(super::catalog)?
        {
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
        if plan.source.kind == MoveLocationKind::Drive
            && job
                .execution
                .as_ref()
                .is_none_or(|execution| execution.phase == MovePhase::Prepared)
        {
            return Ok(true);
        }
        match snapshot.reconcile(&plan) {
            Ok(true) => {
                let arrival = job.drive_return.as_ref().and_then(|_| {
                    active
                        .device
                        .element_media_identity(plan.destination.address)
                });
                if let Some(binding) = &job.drive_return
                    && (job
                        .execution
                        .as_ref()
                        .is_none_or(|execution| execution.phase != MovePhase::Moving)
                        || arrival != Some(binding.media_identity()))
                {
                    self.note_move_failure(
                        active,
                        request,
                        true,
                        unavailable("归槽目标缺少原装载介质的到位证明"),
                    )
                    .await?;
                    return Ok(true);
                }
                active.moves.completion = Some(MoveCompletion {
                    request: job.request,
                    observation: snapshot.observation,
                    placements: snapshot.element_placements,
                    arrival,
                });
                return Ok(true);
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
        let unloaded_generation = job
            .execution
            .as_ref()
            .and_then(|execution| execution.unloaded_generation());
        if let Some(binding) = &job.drive_return {
            if job
                .execution
                .as_ref()
                .is_none_or(|execution| !execution.unload_settled())
            {
                return Ok(true);
            }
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
        let fresh = self.capture_inventory(active, permit)?;
        match fresh.reconcile(&plan) {
            Ok(true) => {
                let arrival = job.drive_return.as_ref().and_then(|_| {
                    active
                        .device
                        .element_media_identity(plan.destination.address)
                });
                active.moves.command = None;
                if let Some(binding) = &job.drive_return
                    && arrival != Some(binding.media_identity())
                {
                    self.note_move_failure(
                        active,
                        request,
                        true,
                        unavailable("归槽目标缺少原装载介质的到位证明"),
                    )
                    .await?;
                    return Ok(true);
                }
                active.moves.completion = Some(MoveCompletion {
                    request: job.request,
                    observation: fresh.observation,
                    placements: fresh.element_placements,
                    arrival,
                });
                return Ok(true);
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
        let submission = super::shared_ie::MovePreflight::default();
        let verify_source = |cdb: &[u8]| {
            if cdb.first() == Some(&crate::scsi::cdb::opcode::MOVE_MEDIUM)
                && let Some(binding) = &job.drive_return
                && (active.device.drive_mount_generation(binding.address()) != unloaded_generation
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
            robot.move_medium_once(plan.source.address, plan.destination.address)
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
        control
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
        Ok(())
    }
}
