//! Explicit slot moves use the changer's claim and the original mechanical gate.
use super::*;
use crate::managed_catalog::{MoveLocationKind, MovePhase};
use serde_json::Value;
use uuid::Uuid;

#[derive(Default)]
pub(super) struct MoveProgress {
    due: Option<Instant>,
    // Matches the intent of this process. Clear before entering the device call.
    // A successor can confirm placement but cannot inherit permission to send.
    command: Option<(Uuid, Uuid)>,
    completion: Option<(ManagementRequest, Value)>,
}

impl Worker {
    pub(super) async fn poll_move(&self, active: &mut Active, permit: &Permission) -> Result<bool> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let catalog = &control.catalog;
        let claim = active.claim;
        if let Some((request, observation)) = active.moves.completion.as_ref() {
            reservation::verify_holder(&active.device, claim.reservation())?;
            let completed = catalog
                .complete_changer_move(serial, route, claim, request, observation)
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
                active.moves.completion = Some((job.request, snapshot.observation));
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
            Err(error) => return Err(super::catalog(error)),
        }

        // The checkpoint commit may have waited. Confirm the exact positions
        // again under this claim before entering the single physical command.
        let fresh = self.capture_inventory(active, permit)?;
        match fresh.reconcile(&plan) {
            Ok(true) => {
                active.moves.command = None;
                active.moves.completion = Some((job.request, fresh.observation));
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
        let checked = super::super::executor::operation_guard::Guard::new(&active.device, || {
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            futures_executor::block_on(
                catalog.require_changer_move_command(serial, route, claim, request, command),
            )
            .map_err(super::catalog)
        });
        let mut robot = MediumChanger::new(&checked);
        if robot.load_address_map()? != &plan.map {
            self.note_move_failure(
                active,
                request,
                true,
                unavailable("MOVE 前地址 map 已改变，保留原搬带计划"),
            )
            .await?;
            return Ok(true);
        }
        active.moves.command = None;
        log::info!("机械手执行搬带任务 {operation}，条码 {}", plan.barcode);
        if let Err(error) = robot.move_medium_once(plan.source.address, plan.destination.address) {
            if reservation::ownership_lost(&error) {
                return Err(error);
            }
            self.note_move_failure(active, request, true, error).await?;
        }
        Ok(true)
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
