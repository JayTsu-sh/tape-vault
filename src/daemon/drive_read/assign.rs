//! A formatting checkpoint is dispatched only by its original leased drive.
use super::*;
use crate::daemon::executor::{fdb_assign, fdb_initialize, fdb_intake, fdb_operation_guard::Guard};
use crate::managed_catalog::AssignPhase;
use uuid::Uuid;

impl Worker {
    pub(super) async fn assign_media(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        if active.owner.is_some() {
            return Ok(false);
        }
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let catalog = &control.catalog;
        let claim = active.claim;
        let Some(work) = catalog
            .drive_assign_work(serial, route, &self.drive, claim)
            .await
            .map_err(super::catalog)?
        else {
            active.assign_command = None;
            return Ok(false);
        };
        if work.source.is_some() {
            return Ok(true);
        }
        let authority = (self.drive.as_str(), claim, work.owner);
        let request = &work.request;
        let execution = work.execution.as_ref().expect("guarded assignment");
        let phase = execution.phase;
        let operation = request.operation();
        let _activity = permit.begin_device_activity(claim.round)?;
        let authorize = || {
            futures_executor::block_on(
                catalog.check_drive_assign(serial, route, authority, request, phase),
            )
            .map_err(super::catalog)?;
            reservation::verify_holder(&active.device, claim.reservation())
        };
        let guarded = Guard::new(&active.device, authorize);
        match phase {
            AssignPhase::Threading => {
                let drive = TapeDrive::new(&guarded);
                if drive.test_unit_ready()? {
                    catalog
                        .stage_drive_assign(
                            serial,
                            route,
                            authority,
                            request,
                            (AssignPhase::Inspecting, None),
                        )
                        .await
                        .map_err(super::catalog)?;
                    active.assign_command = None;
                    return Ok(true);
                }
                let local = active
                    .assign_command
                    .filter(|(id, phase, _)| *id == operation && *phase == AssignPhase::Threading)
                    .map(|(_, _, command)| command);
                if execution.command.is_some() && local != execution.command {
                    return Ok(true);
                }
                let command = local.unwrap_or_else(Uuid::new_v4);
                active.assign_command = Some((operation, phase, command));
                if catalog
                    .stage_drive_assign(serial, route, authority, request, (phase, Some(command)))
                    .await
                    .map_err(super::catalog)?
                {
                    active.assign_command = None;
                    drive.set_threaded_once(true)?;
                }
            }
            AssignPhase::Inspecting => {
                let probe = Guard::new_bracketed_read(&active.device, authorize);
                if TapeDrive::new(&probe).write_protected()? {
                    catalog
                        .reject_drive_assign(
                            serial,
                            route,
                            authority,
                            request,
                            "磁带被写保护，未开始格式化",
                        )
                        .await
                        .map_err(super::catalog)?;
                    return Ok(true);
                }
                if request.value()["change"]["force_format"] != true {
                    let mut budget = crate::ltfs::recovery::RecoveryBudget::default();
                    budget.index_scratch.directory = self.files.spool_dir().to_path_buf();
                    budget.index_scratch.max_bytes = control.storage.index_bytes;
                    budget.index_scratch.headroom_bytes = control.storage.headroom_bytes;
                    let safe = fdb_assign::nonforce_empty(&probe, &budget);
                    probe.verify_proof()?;
                    if !safe? {
                        catalog
                            .reject_drive_assign(
                                serial,
                                route,
                                authority,
                                request,
                                "原磁带未证明为空卷，未开始格式化",
                            )
                            .await
                            .map_err(super::catalog)?;
                        return Ok(true);
                    }
                }
                let command = Uuid::new_v4();
                active.assign_command = Some((operation, AssignPhase::Formatting, command));
                if !catalog
                    .stage_drive_assign(
                        serial,
                        route,
                        authority,
                        request,
                        (AssignPhase::Formatting, Some(command)),
                    )
                    .await
                    .map_err(super::catalog)?
                {
                    active.assign_command = None;
                }
            }
            AssignPhase::Formatting => {
                let local = active
                    .assign_command
                    .filter(|(id, phase, _)| *id == operation && *phase == AssignPhase::Formatting)
                    .map(|(_, _, command)| command);
                let mut attempted = local.is_none() || local != execution.command;
                let expected = Uuid::parse_str(
                    request.value()["change"]["volume"]
                        .as_str()
                        .expect("volume"),
                )
                .expect("validated volume");
                active.assign_command = None;
                let proof = fdb_initialize::initialize_empty(
                    &guarded,
                    permit,
                    claim.reservation(),
                    expected,
                    &execution.plan.barcode,
                    &mut attempted,
                )?;
                let source = fdb_intake::capture_empty_baseline(
                    &guarded,
                    self.files.spool_dir(),
                    control.storage,
                )?;
                if crate::managed_catalog::ActiveIndexIdentity::from(source.identity.head())
                    != proof
                {
                    return Err(unavailable("空卷来源与原格式化证明不符"));
                }
                catalog
                    .finish_drive_assign_baseline(serial, route, authority, request, &source)
                    .await
                    .map_err(super::catalog)?;
            }
            _ => return Err(unavailable("原分配尚未到达该驱动器可执行阶段")),
        }
        Ok(true)
    }
}
