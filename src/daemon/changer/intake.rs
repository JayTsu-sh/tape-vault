//! The changer fixes the intake source and moves only to a reserved idle drive.
use super::*;
use crate::managed_catalog::{
    TapeImport, TapeImportEvictionPlan, TapeImportLoadPhase, TapeImportLoadPlan,
};

impl Worker {
    pub(super) async fn poll_import(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        if Instant::now() < active.import_due {
            return Ok(false);
        }
        active.import_due = Instant::now() + Duration::from_secs(1);
        let control = &self.control;
        let catalog = &control.catalog;
        let claim = active.claim;
        catalog
            .advance_drive_selected_pool(&control.serial, control.route, claim)
            .await
            .map_err(super::catalog)?;
        let intake = catalog
            .next_changer_media_import(&control.serial, control.route, claim, &self.drives)
            .await;
        let Some(import) = (match intake {
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::PoolBusy | CatalogError::Incomplete | CatalogError::PoolImporting
                ) =>
            {
                return Ok(false);
            }
            other => other.map_err(super::catalog)?,
        }) else {
            return Ok(false);
        };
        let state = catalog
            .tape_import_status(&import, claim.round)
            .await
            .map_err(super::catalog)?;
        let progress = catalog
            .tape_import_load_progress(&import, claim.round)
            .await
            .map_err(super::catalog)?;
        if progress
            .as_ref()
            .is_some_and(|progress| progress.phase == TapeImportLoadPhase::Loaded)
        {
            if self.poll_rescan(active, permit).await? {
                return Ok(true);
            }
            self.refresh_inventory(active, permit).await?;
            return Ok(false);
        }
        if progress.as_ref().is_some_and(|progress| {
            matches!(
                progress.phase,
                TapeImportLoadPhase::Moved | TapeImportLoadPhase::LoadIssued
            )
        }) {
            return Ok(true);
        }
        if state["abort"] == true
            && progress.as_ref().is_none_or(|progress| {
                progress.phase == TapeImportLoadPhase::Evicted
                    || progress.phase == TapeImportLoadPhase::Planned && !progress.unload_started
            })
        {
            catalog
                .rollback_tape_import_page(&import, claim.round)
                .await
                .map_err(super::catalog)?;
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        let snapshot = self.capture_inventory(active, permit)?;
        let progress = if let Some(progress) = progress {
            progress
        } else {
            let Some(plan) = self
                .prepare_import_plan(&import, claim.round, &snapshot)
                .await?
            else {
                return Ok(true);
            };
            catalog
                .prepare_tape_import_load(&import, claim.round, &plan)
                .await
                .map_err(super::catalog)?
        };
        snapshot.robot()?;
        if progress
            .plan
            .eviction
            .as_ref()
            .is_some_and(|victim| victim.map != snapshot.map)
        {
            return Err(unavailable("导入原退带计划的地址图已变化，保留原计划"));
        }
        if let Some(victim) = &progress.plan.eviction
            && matches!(
                progress.phase,
                TapeImportLoadPhase::Planned | TapeImportLoadPhase::EvictionIssued
            )
        {
            if eviction_at_home(&snapshot, victim)?
                && progress.phase == TapeImportLoadPhase::EvictionIssued
            {
                catalog
                    .confirm_tape_import_evicted(&import, claim.round)
                    .await
                    .map_err(super::catalog)?;
                return Ok(true);
            }
            if progress.phase == TapeImportLoadPhase::EvictionIssued
                || !progress.unload_observed
                || !eviction_at_drive(&snapshot, victim)?
            {
                return Ok(true);
            }
            let Some(command) = catalog
                .issue_tape_import_eviction(&import, claim.round)
                .await
                .map_err(super::catalog)?
            else {
                return Ok(true);
            };
            let fresh = self.capture_inventory(active, permit)?;
            if eviction_at_home(&fresh, victim)? {
                catalog
                    .confirm_tape_import_evicted(&import, claim.round)
                    .await
                    .map_err(super::catalog)?;
                return Ok(true);
            }
            if fresh.map != snapshot.map || !eviction_at_drive(&fresh, victim)? {
                return Err(unavailable("导入退带发令前原卷位置或 map 已改变"));
            }
            let checked =
                super::super::executor::operation_guard::Guard::new(&active.device, || {
                    reservation::verify_holder_without_ua_retry(
                        &active.device,
                        claim.reservation(),
                    )?;
                    futures_executor::block_on(catalog.require_tape_import_changer_command(
                        &import,
                        claim.round,
                        TapeImportLoadPhase::EvictionIssued,
                        command,
                    ))
                    .map_err(super::catalog)
                });
            let mut robot = MediumChanger::new(&checked);
            if robot.load_address_map()? != &fresh.map {
                return Err(unavailable("导入退带前地址 map 已改变"));
            }
            robot.move_medium_once(victim.source, victim.home)?;
            active.pending_inventory = None;
            active.inventory_due = Instant::now();
            return Ok(true);
        }
        if import_at_drive(&snapshot, import.barcode(), &progress.plan)? {
            return catalog
                .confirm_tape_import_moved(&import, claim.round)
                .await
                .map_err(super::catalog)
                .map(|()| true);
        }
        if !matches!(
            progress.phase,
            TapeImportLoadPhase::Planned | TapeImportLoadPhase::Evicted
        ) {
            // A submitted MOVE is settled only by observing its original target.
            return Ok(true);
        }
        if !import_at_source(&snapshot, import.barcode(), &progress.plan)? {
            return Ok(true);
        }
        let Some(command) = catalog
            .issue_tape_import_move(&import, claim.round)
            .await
            .map_err(super::catalog)?
        else {
            return Ok(true);
        };
        let fresh = self.capture_inventory(active, permit)?;
        if fresh.map != snapshot.map {
            return Err(unavailable("导入发令前地址图已变化，保留原计划"));
        }
        if import_at_drive(&fresh, import.barcode(), &progress.plan)? {
            return catalog
                .confirm_tape_import_moved(&import, claim.round)
                .await
                .map_err(super::catalog)
                .map(|()| true);
        }
        if !import_at_source(&fresh, import.barcode(), &progress.plan)? {
            return Err(unavailable("导入发令前原位置或 map 已变化，保留原计划"));
        }
        let checked = super::super::executor::operation_guard::Guard::new(&active.device, || {
            reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
            futures_executor::block_on(catalog.require_tape_import_changer_command(
                &import,
                claim.round,
                TapeImportLoadPhase::MoveIssued,
                command,
            ))
            .map_err(super::catalog)
        });
        let mut robot = MediumChanger::new(&checked);
        if robot.load_address_map()? != &fresh.map {
            return Err(unavailable("导入前地址 map 已改变"));
        }
        robot.move_medium_once(progress.plan.source, progress.plan.destination)?;
        active.pending_inventory = None;
        active.inventory_due = Instant::now();
        Ok(true)
    }

    async fn prepare_import_plan(
        &self,
        import: &TapeImport,
        round: u64,
        snapshot: &Snapshot,
    ) -> Result<Option<TapeImportLoadPlan>> {
        let control = &self.control;
        let catalog = &control.catalog;
        snapshot.robot()?;
        let source = snapshot.barcode(import.barcode())?;
        if !matches!(
            source.element_type,
            ElementType::Storage | ElementType::DataTransfer
        ) || source.is_cleaning()
        {
            return Ok(None);
        }
        Snapshot::enabled(source, source.element_type != ElementType::DataTransfer)?;
        let home = if source.element_type == ElementType::Storage {
            Some(source.address)
        } else {
            source.source_address.filter(|home| {
                snapshot
                    .at(*home)
                    .is_ok_and(|slot| slot.element_type == ElementType::Storage && !slot.full)
            })
        };
        if catalog
            .selected_intake_position(import, round)
            .await
            .map_err(super::catalog)?
            .is_some_and(|(original_source, original_home)| {
                original_source != source.address || Some(original_home) != home
            })
        {
            return Err(unavailable("导入原预约源位置或 home 与库存不符"));
        }
        let Some(density) =
            super::super::scheduling::barcode_density(import.barcode()).map(recall_density)
        else {
            return Err(unavailable("无法判定原导入介质密度"));
        };
        let pool = catalog
            .tape_import_pool(import, round)
            .await
            .map_err(super::catalog)?;
        let mut limit_reached = false;
        if pool.policy.mount_limit != 0 {
            let mut mounted = 0;
            for barcode in snapshot
                .rows
                .iter()
                .filter(|row| row.element_type == ElementType::DataTransfer)
                .filter_map(|row| row.volume_tag.as_deref())
            {
                if catalog
                    .tape_assignment(&control.serial, barcode)
                    .await
                    .map_err(super::catalog)?
                    .is_some_and(|assignment| assignment.pool_id == pool.id)
                {
                    mounted += 1;
                }
            }
            if mounted > pool.policy.mount_limit {
                return Ok(None);
            }
            limit_reached = mounted == pool.policy.mount_limit
                && source.element_type != ElementType::DataTransfer;
        }
        let drives = catalog
            .native_intake_drive_candidates(
                import,
                round,
                &self.drives,
                density,
                source.element_type == ElementType::Storage
                    || import.assigned_volume().map_err(super::catalog)?.is_some(),
            )
            .await
            .map_err(super::catalog)?;
        let allowed = |row: &ElementStatus| {
            row.drive_serial()
                .is_some_and(|id| drives.iter().any(|serial| serial == id))
        };
        let empty = if source.element_type == ElementType::DataTransfer {
            allowed(source).then_some(source)
        } else {
            snapshot.rows.iter().find(|row| {
                row.element_type == ElementType::DataTransfer
                    && !row.full
                    && Snapshot::enabled(row, true).is_ok()
                    && allowed(row)
            })
        };
        let plan = |drive: &ElementStatus, eviction| TapeImportLoadPlan {
            source: source.address,
            destination: drive.address,
            drive_serial: drive.drive_serial().expect("configured drive").into(),
            home,
            eviction,
        };
        if let Some(drive) = empty.filter(|_| !limit_reached) {
            return Ok(Some(plan(drive, None)));
        }
        if source.element_type == ElementType::DataTransfer {
            return Ok(None);
        }
        let open_slot = |row: &ElementStatus| {
            row.element_type == ElementType::Storage
                && !row.full
                && Snapshot::enabled(row, true).is_ok()
        };
        for drive in snapshot.rows.iter().filter(|row| {
            row.element_type == ElementType::DataTransfer
                && row.full
                && !row.is_cleaning()
                && Snapshot::enabled(row, false).is_ok()
                && (empty.is_some() || allowed(row))
        }) {
            let Some((serial, barcode)) = drive.drive_serial().zip(drive.volume_tag.as_deref())
            else {
                continue;
            };
            let candidate = catalog
                .native_intake_eviction_candidate(
                    import,
                    round,
                    serial,
                    drive.address,
                    barcode,
                    &snapshot.map,
                )
                .await
                .map_err(super::catalog)?;
            if let Some(victim) = candidate.filter(|victim| {
                (!limit_reached || victim.pool == pool.id)
                    && snapshot.at(victim.home).is_ok_and(open_slot)
            }) {
                return Ok(Some(plan(empty.unwrap_or(drive), Some(victim))));
            }
        }
        Ok(None)
    }
}

fn eviction_at_home(snapshot: &Snapshot, plan: &TapeImportEvictionPlan) -> Result<bool> {
    if snapshot.map != plan.map {
        return Ok(false);
    }
    let drive = snapshot.at(plan.source)?;
    let home = snapshot.at(plan.home)?;
    Ok(drive.element_type == ElementType::DataTransfer
        && !drive.full
        && drive.drive_serial() == Some(&plan.drive_serial)
        && home.element_type == ElementType::Storage
        && home.full
        && home.volume_tag.as_deref() == Some(&plan.barcode)
        && snapshot.barcode(&plan.barcode)?.address == home.address
        && Snapshot::enabled(drive, true).is_ok()
        && Snapshot::enabled(home, true).is_ok())
}

fn eviction_at_drive(snapshot: &Snapshot, plan: &TapeImportEvictionPlan) -> Result<bool> {
    if snapshot.map != plan.map {
        return Ok(false);
    }
    let drive = snapshot.at(plan.source)?;
    let home = snapshot.at(plan.home)?;
    Ok(drive.element_type == ElementType::DataTransfer
        && drive.full
        && drive.drive_serial() == Some(&plan.drive_serial)
        && drive.volume_tag.as_deref() == Some(&plan.barcode)
        && snapshot.barcode(&plan.barcode)?.address == drive.address
        && home.element_type == ElementType::Storage
        && !home.full
        && Snapshot::enabled(drive, true).is_ok()
        && Snapshot::enabled(home, true).is_ok())
}

fn import_at_drive(snapshot: &Snapshot, barcode: &str, plan: &TapeImportLoadPlan) -> Result<bool> {
    let target = snapshot.at(plan.destination)?;
    let source = snapshot.at(plan.source)?;
    Ok(
        (plan.source == plan.destination || Snapshot::confirmed_empty(source))
            && target.full
            && target.element_type == ElementType::DataTransfer
            && target.volume_tag.as_deref() == Some(barcode)
            && target.drive_serial() == Some(&plan.drive_serial)
            && plan
                .home
                .is_none_or(|home| target.source_address == Some(home))
            && Snapshot::enabled(target, false).is_ok(),
    )
}

fn import_at_source(snapshot: &Snapshot, barcode: &str, plan: &TapeImportLoadPlan) -> Result<bool> {
    snapshot.robot()?;
    let source = snapshot.at(plan.source)?;
    let target = snapshot.at(plan.destination)?;
    Ok(source.full
        && source.element_type == ElementType::Storage
        && source.volume_tag.as_deref() == Some(barcode)
        && !source.is_cleaning()
        && !target.full
        && target.element_type == ElementType::DataTransfer
        && target.drive_serial() == Some(&plan.drive_serial)
        && Snapshot::enabled(source, true).is_ok()
        && Snapshot::enabled(target, true).is_ok())
}
