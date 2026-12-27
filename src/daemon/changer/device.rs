//! Publish physical placement for independently validated maintenance work.
use super::*;
use crate::managed_catalog::NativeDeviceTask;
use serde_json::{Value, json};
use uuid::Uuid;

fn seen(inventory: Option<&Value>, validation: Option<&Value>) -> Value {
    json!({"inventory":inventory,"diagnostic":null,"validation":validation})
}

impl Worker {
    pub(super) async fn poll_device_task(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        if Instant::now() < active.device_due {
            return Ok(false);
        }
        active.device_due = Instant::now() + Duration::from_secs(1);
        let control = &self.control;
        let catalog = &control.catalog;
        let claim = active.claim;
        let task = catalog
            .next_changer_device_task(&control.serial, control.route, claim, &self.drives)
            .await;
        let Some(task) = (match task {
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::PoolBusy | CatalogError::Incomplete
                ) =>
            {
                return Ok(false);
            }
            other => other.map_err(super::catalog)?,
        }) else {
            active.device_command = None;
            return Ok(false);
        };
        let state = catalog
            .native_device_status(&task, claim.round)
            .await
            .map_err(super::catalog)?;
        let phase = state["phase"].as_str().expect("validated device phase");
        let unassign = task.operation_kind() == "media-unassign";
        if state["cancel_requested"] == true && matches!(phase, "ready" | "planned") {
            if !unassign
                || catalog
                    .device_unassign_unloaded(&task, claim.round)
                    .await
                    .map_err(super::catalog)?
                    != Some(false)
            {
                catalog
                    .finish_native_device_task(&task, claim.round, &json!({}), None)
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        let snapshot = self.capture_inventory(active, permit)?;
        if phase == "ready" {
            if let Some(plan) = self.plan_device_task(&task, claim.round, &snapshot).await? {
                catalog
                    .checkpoint_native_device_task(
                        &task,
                        claim.round,
                        "ready",
                        "planned",
                        &plan,
                        Some(&seen(Some(&snapshot.observation), None)),
                    )
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let plan = &state["plan"];
        let source = element(plan, "source");
        let destination = element(plan, "destination");
        let placed = device_at_destination(&task, &snapshot, plan)?;
        if unassign {
            if placed {
                if phase != "verified" {
                    catalog
                        .checkpoint_native_device_task(
                            &task,
                            claim.round,
                            phase,
                            "verified",
                            plan,
                            Some(&seen(Some(&snapshot.observation), None)),
                        )
                        .await
                        .map_err(super::catalog)?;
                }
                catalog
                    .finish_native_device_task(
                        &task,
                        claim.round,
                        &json!({"observation":snapshot.observation,"validation":null}),
                        None,
                    )
                    .await
                    .map_err(super::catalog)?;
            }
            if !placed
                && state["cancel_requested"] == false
                && matches!(phase, "planned" | "move-issued")
                && catalog
                    .device_unassign_unloaded(&task, claim.round)
                    .await
                    .map_err(super::catalog)?
                    == Some(true)
            {
                self.move_device_task(active, permit, &task, phase, &snapshot, plan)
                    .await?;
            }
            return Ok(true);
        }
        match phase {
            "verified" if placed => {
                catalog.finish_native_device_task(&task, claim.round,
                    &json!({"observation":snapshot.observation,"validation":state["observation"]["validation"]}), None)
                    .await.map_err(super::catalog)?;
            }
            "loaded" if placed => {
                if state["cancel_requested"] == true {
                    if catalog
                        .can_finish_cancelled_device_validation(&task, claim.round)
                        .await
                        .map_err(super::catalog)?
                    {
                        catalog
                            .finish_native_device_task(&task, claim.round, &json!({}), None)
                            .await
                            .map_err(super::catalog)?;
                    }
                } else if let Some((proof, failure)) = catalog
                    .pending_device_validation_proof(&task, claim.round)
                    .await
                    .map_err(super::catalog)?
                {
                    if let Some(failure) = failure {
                        catalog
                            .finish_native_device_task(
                                &task,
                                claim.round,
                                &json!({"observation":snapshot.observation,"validation":null}),
                                Some(&failure),
                            )
                            .await
                            .map_err(super::catalog)?;
                        return Ok(true);
                    }
                    catalog
                        .checkpoint_native_device_task(
                            &task,
                            claim.round,
                            "loaded",
                            "verified",
                            plan,
                            Some(&seen(Some(&snapshot.observation), Some(&proof))),
                        )
                        .await
                        .map_err(super::catalog)?;
                } else {
                    drop(_activity);
                    if !self.poll_rescan(active, permit).await? {
                        self.refresh_inventory(active, permit).await?;
                    }
                    return Ok(true);
                }
            }
            "load-issued" if placed => {
                catalog
                    .checkpoint_native_device_task(
                        &task,
                        claim.round,
                        "load-issued",
                        "loaded",
                        plan,
                        Some(&seen(Some(&snapshot.observation), None)),
                    )
                    .await
                    .map_err(super::catalog)?;
                active.device_command = None;
            }
            "planned" if source == destination && placed => {
                catalog
                    .checkpoint_native_device_task(
                        &task,
                        claim.round,
                        "planned",
                        "load-issued",
                        plan,
                        Some(&seen(Some(&snapshot.observation), None)),
                    )
                    .await
                    .map_err(super::catalog)?;
            }
            "planned" | "load-issued" if state["cancel_requested"] == false => {
                self.move_device_task(active, permit, &task, phase, &snapshot, plan)
                    .await?;
            }
            _ => {}
        }
        active.pending_inventory = None;
        active.inventory_due = Instant::now();
        Ok(true)
    }

    async fn move_device_task(
        &self,
        active: &mut Active,
        permit: &Permission,
        task: &NativeDeviceTask,
        phase: &str,
        snapshot: &Snapshot,
        plan: &Value,
    ) -> Result<()> {
        let operation = task.request().operation();
        if phase != "planned" && active.device_command.is_none_or(|(id, _)| id != operation) {
            return Ok(());
        }
        let barcode = task.barcode().expect("barcode");
        let unassign = task.operation_kind() == "media-unassign";
        if !device_at_source(snapshot, plan, barcode, unassign)? {
            return Ok(());
        }
        let catalog = &self.control.catalog;
        let claim = active.claim;
        let command = active
            .device_command
            .filter(|(id, _)| *id == operation)
            .map_or_else(Uuid::new_v4, |(_, command)| command);
        active.device_command = Some((operation, command));
        let issued = if unassign {
            catalog
                .issue_device_unassign_move(task, claim.round, command)
                .await
        } else {
            catalog
                .issue_device_validation_move(task, claim.round, command)
                .await
        }
        .map_err(super::catalog)?;
        if issued {
            let fresh = self.capture_inventory(active, permit)?;
            if fresh.map != snapshot.map || !device_at_source(&fresh, plan, barcode, unassign)? {
                return Ok(());
            }
            let mut robot = MediumChanger::new(&active.device);
            if robot.load_address_map()? != &fresh.map {
                return Ok(());
            }
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            active.device_command = None;
            robot.move_medium_once(element(plan, "source"), element(plan, "destination"))?;
        }
        Ok(())
    }

    async fn plan_device_task(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        snapshot: &Snapshot,
    ) -> Result<Option<Value>> {
        snapshot.robot()?;
        let barcode = task.barcode().expect("barcode");
        let source = snapshot.barcode(barcode)?;
        if source.is_cleaning() {
            return Err(unavailable("清洗带不能执行原生介质维护"));
        }
        let Some(density) = super::super::scheduling::barcode_density(barcode).map(recall_density)
        else {
            return Err(unavailable("无法判定待维护的介质密度"));
        };
        let (known_home, drives, _) = self
            .control
            .catalog
            .device_task_drive_scope(task, owner, density, &self.drives)
            .await
            .map_err(catalog)?;
        let home = match source.element_type {
            ElementType::Storage if known_home.is_none_or(|home| home == source.address) => {
                source.address
            }
            ElementType::DataTransfer => {
                let Some(home) = source
                    .source_address
                    .or(known_home)
                    .filter(|home| known_home.is_none_or(|known| known == *home))
                else {
                    return Ok(None);
                };
                home
            }
            _ => return Ok(None),
        };
        let allowed = |row: &ElementStatus| {
            row.drive_serial()
                .is_some_and(|serial| drives.iter().any(|drive| drive == serial))
        };
        let (destination, drive_serial) = if task.operation_kind() == "media-unassign" {
            if source.element_type == ElementType::DataTransfer {
                if !allowed(source) {
                    return Ok(None);
                }
                (home, source.drive_serial())
            } else {
                (home, None)
            }
        } else {
            let drive = if source.element_type == ElementType::DataTransfer {
                allowed(source).then_some(source)
            } else {
                snapshot.rows.iter().find(|row| {
                    row.element_type == ElementType::DataTransfer
                        && !row.full
                        && Snapshot::enabled(row, true).is_ok()
                        && allowed(row)
                })
            };
            let Some(drive) = drive else { return Ok(None) };
            (drive.address, drive.drive_serial())
        };
        Ok(Some(json!({
            "version":1,"barcode":barcode,"volume":task.request().value()["change"]["volume"],
            "source":source.address,"destination":destination,"home":home,"drive_serial":drive_serial,
            "close_may_write":task.operation_kind() == "media-unassign" && drive_serial.is_some(),
        })))
    }
}

fn element(plan: &Value, name: &str) -> u16 {
    plan[name].as_u64().expect("validated address") as u16
}

fn device_at_destination(
    task: &NativeDeviceTask,
    snapshot: &Snapshot,
    plan: &Value,
) -> Result<bool> {
    snapshot.robot()?;
    let source = snapshot.at(element(plan, "source"))?;
    let target = snapshot.at(element(plan, "destination"))?;
    let matched = if task.operation_kind() == "media-unassign" {
        target.element_type == ElementType::Storage
            && target.address == element(plan, "home")
            && (source.address == target.address
                || source
                    .drive_serial()
                    .is_some_and(|id| Some(id) == plan["drive_serial"].as_str()))
    } else {
        target.element_type == ElementType::DataTransfer
            && target.drive_serial() == plan["drive_serial"].as_str()
            && (target.address == source.address || target.source_address == Some(source.address))
    };
    Ok(matched
        && (target.address == source.address || Snapshot::confirmed_empty(source))
        && target.full
        && target.volume_tag.as_deref() == task.barcode()
        && Snapshot::enabled(target, false).is_ok())
}

fn device_at_source(
    snapshot: &Snapshot,
    plan: &Value,
    barcode: &str,
    unassign: bool,
) -> Result<bool> {
    snapshot.robot()?;
    let source = snapshot.at(element(plan, "source"))?;
    let target = snapshot.at(element(plan, "destination"))?;
    let drive = plan["drive_serial"].as_str();
    let scopes = if unassign {
        source.element_type == ElementType::DataTransfer
            && source.drive_serial() == drive
            && target.element_type == ElementType::Storage
            && target.address == element(plan, "home")
    } else {
        source.element_type == ElementType::Storage
            && target.element_type == ElementType::DataTransfer
            && target.drive_serial() == drive
    };
    Ok(scopes
        && source.full
        && !source.is_cleaning()
        && source.volume_tag.as_deref() == Some(barcode)
        && Snapshot::enabled(source, true).is_ok()
        && !target.full
        && Snapshot::enabled(target, true).is_ok())
}
