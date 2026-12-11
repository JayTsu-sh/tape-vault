//! Plan and settle the mechanical part of explicit assignment on the changer.
use super::*;
use crate::daemon::executor::fdb_assign;
use crate::managed_catalog::AssignPhase;
use uuid::Uuid;

impl Worker {
    pub(super) async fn poll_assign(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        if Instant::now() < active.assign_due {
            return Ok(false);
        }
        active.assign_due = Instant::now() + Duration::from_secs(1);
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let catalog = &control.catalog;
        let claim = active.claim;
        let Some(work) = catalog
            .next_changer_assign(serial, route, claim)
            .await
            .map_err(super::catalog)?
        else {
            active.assign_command = None;
            return Ok(false);
        };
        let request = &work.request;
        let operation = request.operation();
        let phase = work.execution.as_ref().map(|execution| execution.phase);
        if matches!(
            phase,
            Some(AssignPhase::Threading | AssignPhase::Inspecting | AssignPhase::Formatting)
        ) && work.source.is_none()
        {
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        let snapshot = self.capture_inventory(active, permit)?;
        let plan = if let Some(execution) = work.execution.as_ref() {
            execution.plan.clone()
        } else {
            let barcode = request.value()["change"]["barcode"]
                .as_str()
                .expect("barcode");
            let Some(density) =
                super::super::scheduling::barcode_density(barcode).map(recall_density)
            else {
                catalog
                    .reject_changer_assign(serial, route, claim, request, "无法判断原磁带密度")
                    .await
                    .map_err(super::catalog)?;
                return Ok(true);
            };
            let (revision, drives, resources) = catalog
                .drive_assign_candidates(serial, route, claim, request, &self.drives, density)
                .await
                .map_err(super::catalog)?;
            if drives.is_empty() {
                return Ok(true);
            }
            match fdb_assign::plan_with_policy(
                &snapshot,
                request,
                revision,
                resources.as_ref(),
                |_| true,
                |serial| drives.iter().any(|drive| drive == serial),
            ) {
                Ok(plan) => plan,
                Err(error) => {
                    let mut detail = error.to_string();
                    detail.truncate(detail.floor_char_boundary(2048));
                    catalog
                        .reject_changer_assign(serial, route, claim, request, &detail)
                        .await
                        .map_err(super::catalog)?;
                    return Ok(true);
                }
            }
        };
        if work.execution.is_none() || work.owner != claim.round {
            match catalog
                .prepare_changer_assign(serial, route, claim, request, &plan)
                .await
            {
                Ok(task) if task["status"] != "running" => return Ok(true),
                Ok(_) => {}
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => return Ok(false),
                Err(error) => return Err(super::catalog(error)),
            }
        }
        let positioned = fdb_assign::reconcile(&snapshot, &plan)?;
        if let Some(proof) = &work.source {
            if !positioned {
                return Err(unavailable("空卷证据与原分配驱动位置不符"));
            }
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            catalog
                .complete_changer_assign(
                    serial,
                    route,
                    claim,
                    request,
                    (proof, &snapshot.observation),
                )
                .await
                .map_err(super::catalog)?;
            active.assign_command = None;
            active.pending_inventory = None;
            active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
            return Ok(true);
        }
        if positioned {
            catalog
                .stage_changer_assign(
                    serial,
                    route,
                    claim,
                    request,
                    (AssignPhase::Threading, None),
                )
                .await
                .map_err(super::catalog)?;
            active.assign_command = None;
            return Ok(true);
        }
        if phase == Some(AssignPhase::Moving)
            && active.assign_command.is_none_or(|(id, _)| id != operation)
        {
            return Ok(true);
        }
        let command = active
            .assign_command
            .filter(|(id, _)| *id == operation)
            .map_or_else(Uuid::new_v4, |(_, command)| command);
        active.assign_command = Some((operation, command));
        if !catalog
            .stage_changer_assign(
                serial,
                route,
                claim,
                request,
                (AssignPhase::Moving, Some(command)),
            )
            .await
            .map_err(super::catalog)?
        {
            active.assign_command = None;
            return Ok(true);
        }
        let fresh = self.capture_inventory(active, permit)?;
        if fdb_assign::reconcile(&fresh, &plan)? {
            return Ok(true);
        }
        let mut robot = MediumChanger::new(&active.device);
        if robot.load_address_map()? != &plan.map {
            return Err(unavailable("分配 MOVE 的原地址 map 已改变"));
        }
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        active.assign_command = None;
        robot.move_medium_once(plan.source.address, plan.drive.address)?;
        Ok(true)
    }
}
