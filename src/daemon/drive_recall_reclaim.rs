use super::*;
use crate::managed_catalog::{
    ReclaimDriveBinding, ReclaimFormatHomeEvidence, ReclaimLayoutEvidence, ReclaimMediaAction,
    ReclaimMediaObservation, ReclaimMediaPreparation, TapeAssignment,
};

impl Worker {
    pub(super) async fn prepare_reclaim(
        &self,
        active: &mut Active,
        permit: &Permission,
    ) -> Result<bool> {
        if Instant::now() < active.reclaim_due {
            return Ok(false);
        }
        active.reclaim_due = Instant::now() + Duration::from_secs(1);
        let control = &self.control;
        let serial = &control.serial;
        let claim = active.claim;
        let catalog = &control.catalog;
        if let Some((parent, layout, epoch)) = catalog
            .reclaim_changer_work(serial, control.route, claim)
            .await
            .map_err(super::catalog)?
        {
            let status = catalog
                .reserved_reclaim_status(&parent, epoch)
                .await
                .map_err(super::catalog)?;
            let returning = status["phase"] == "reformatting" && parent.spec().unassign();
            if !returning && !matches!(status["phase"].as_str(), Some("reserved" | "copying")) {
                return Ok(true);
            }
            let pending = catalog
                .reclaim_media_pending(&parent, epoch)
                .await
                .map_err(super::catalog)?;
            if !returning
                && pending.is_none()
                && catalog
                    .reclaim_pair_loaded(&parent, epoch)
                    .await
                    .map_err(super::catalog)?
            {
                return Ok(true);
            }
            let _activity = permit.begin_device_activity(claim.round)?;
            let snapshot = self.capture_inventory(active, permit)?;
            if let Some(command) = pending {
                let plan = command.plan();
                if plan.action != ReclaimMediaAction::Move {
                    catalog
                        .record_reclaim_drive_position(
                            &parent,
                            epoch,
                            claim,
                            plan,
                            &snapshot.map,
                            &snapshot.rows,
                        )
                        .await
                        .map_err(super::catalog)?;
                    return Ok(true);
                }
                if plan.action == ReclaimMediaAction::Move
                    && plan
                        .condition(&snapshot.map, &snapshot.rows, None, true)
                        .map_err(super::catalog)?
                {
                    let proof = ReclaimMediaObservation::from_read(
                        &command,
                        epoch,
                        &snapshot.map,
                        &snapshot.rows,
                        None,
                    )
                    .map_err(super::catalog)?;
                    catalog
                        .require_reclaim_changer_claim(&parent, epoch, claim)
                        .await
                        .map_err(super::catalog)?;
                    reservation::verify_holder_without_ua_retry(
                        &active.device,
                        claim.reservation(),
                    )?;
                    catalog
                        .confirm_reclaim_media(&parent, epoch, &command, &proof)
                        .await
                        .map_err(super::catalog)?;
                }
                return Ok(true);
            }
            if returning {
                let Some((format, empty)) = catalog
                    .reclaim_formatted_for_home(&parent, epoch)
                    .await
                    .map_err(super::catalog)?
                else {
                    return Ok(true);
                };
                let unload = layout.plan(&layout.source, ReclaimMediaAction::Unload);
                let mut movement = layout.plan(&layout.source, ReclaimMediaAction::Move);
                movement.source = layout.source.address;
                movement.destination = layout.source.home;
                let previous = catalog
                    .reclaim_confirmed_media(&parent, epoch)
                    .await
                    .map_err(super::catalog)?;
                if let Some(previous) = previous
                    .filter(|previous| previous.plan() == &unload || previous.plan() == &movement)
                {
                    if previous.plan() == &movement {
                        let home = ReclaimFormatHomeEvidence::from_read(
                            &parent,
                            &format,
                            &empty,
                            &previous,
                            &snapshot.map,
                            &snapshot.rows,
                        )
                        .map_err(super::catalog)?;
                        catalog
                            .require_reclaim_changer_claim(&parent, epoch, claim)
                            .await
                            .map_err(super::catalog)?;
                        reservation::verify_holder_without_ua_retry(
                            &active.device,
                            claim.reservation(),
                        )?;
                        catalog
                            .complete_reclaim_format(&parent, epoch, &format, &empty, Some(&home))
                            .await
                            .map_err(super::catalog)?;
                    } else {
                        self.issue_reclaim_move(
                            active,
                            permit,
                            &parent,
                            epoch,
                            movement,
                            Some(false),
                            &snapshot,
                        )
                        .await?;
                    }
                } else {
                    catalog
                        .record_reclaim_drive_position(
                            &parent,
                            epoch,
                            claim,
                            &unload,
                            &snapshot.map,
                            &snapshot.rows,
                        )
                        .await
                        .map_err(super::catalog)?;
                }
                return Ok(true);
            }
            for binding in [&layout.source, &layout.destination] {
                let mut plan = layout.plan(binding, ReclaimMediaAction::Move);
                plan.source = binding.home;
                plan.destination = binding.address;
                if plan
                    .condition(&snapshot.map, &snapshot.rows, None, true)
                    .map_err(super::catalog)?
                {
                    let load = layout.plan(binding, ReclaimMediaAction::Load);
                    catalog
                        .record_reclaim_drive_position(
                            &parent,
                            epoch,
                            claim,
                            &load,
                            &snapshot.map,
                            &snapshot.rows,
                        )
                        .await
                        .map_err(super::catalog)?;
                    continue;
                }
                if !plan
                    .condition(&snapshot.map, &snapshot.rows, None, false)
                    .map_err(super::catalog)?
                {
                    return Ok(true);
                }
                self.issue_reclaim_move(active, permit, &parent, epoch, plan, None, &snapshot)
                    .await?;
                return Ok(true);
            }
            return Ok(true);
        }
        let Some(parent) = catalog
            .next_changer_reclaim_preparation(serial, control.route, claim)
            .await
            .map_err(super::catalog)?
        else {
            let (handled, next) = catalog
                .poll_drive_reclaim_cleanup(
                    serial,
                    control.route,
                    claim,
                    active.reclaim_cleanup_after.as_deref(),
                )
                .await
                .map_err(super::catalog)?;
            active.reclaim_cleanup_after = next;
            return Ok(handled);
        };
        let scope = catalog
            .drive_reclaim_layout_scope(&parent, claim, &self.drives)
            .await
            .map_err(super::catalog)?;
        if scope.drives.len() < 2 {
            return Ok(false);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        let snapshot = self.capture_inventory(active, permit)?;
        let spec = parent.spec();
        let source = catalog
            .tape_assignment(serial, spec.barcode())
            .await
            .map_err(super::catalog)?
            .ok_or_else(|| unavailable("回收原源卷归属缺失"))?;
        let limit = usize::from(scope.pool.policy.mount_limit);
        let mut mounted = 0;
        if limit != 0 {
            for barcode in snapshot
                .rows
                .iter()
                .filter(|row| row.element_type == ElementType::DataTransfer && row.full)
                .filter_map(|row| row.volume_tag.as_deref())
            {
                if catalog
                    .tape_assignment(serial, barcode)
                    .await
                    .map_err(super::catalog)?
                    .is_some_and(|a| a.pool_id == spec.pool())
                {
                    mounted += 1;
                }
            }
        }
        let drive_supports = |assignment: &TapeAssignment, drive: &str| {
            super::super::scheduling::barcode_density(&assignment.barcode).is_some_and(|density| {
                scope
                    .drives
                    .get(drive)
                    .is_some_and(|mask| mask & recall_density(density) != 0)
            })
        };
        let mut after = None;
        loop {
            let page = catalog
                .active_tape_page_for_route(
                    serial,
                    control.route,
                    Some(spec.pool()),
                    after.as_deref(),
                    16,
                )
                .await
                .map_err(super::catalog)?;
            let items = page["items"]
                .as_array()
                .ok_or_else(|| unavailable("回收目的卷分页缺失"))?;
            for entry in items {
                let barcode = entry["barcode"]
                    .as_str()
                    .ok_or_else(|| unavailable("回收目的卷条码缺失"))?;
                if barcode == source.barcode
                    || (scope.pool.policy.media_restriction != "none"
                        && !barcode.ends_with(&scope.pool.policy.media_restriction))
                {
                    continue;
                }
                let Some(target) = catalog
                    .tape_assignment(serial, barcode)
                    .await
                    .map_err(super::catalog)?
                    .filter(|target| target.allows_io() && target.volume_id.is_some())
                else {
                    continue;
                };
                if catalog
                    .active_tape_monitor(serial, control.route, barcode)
                    .await
                    .map_err(super::catalog)?
                    .is_some_and(|monitor| !monitor.data_write_allowed())
                {
                    continue;
                }
                let loaded_at = |barcode: &str| {
                    snapshot
                        .rows
                        .iter()
                        .find(|row| {
                            row.element_type == ElementType::DataTransfer
                                && row.full
                                && row.volume_tag.as_deref() == Some(barcode)
                        })
                        .map(|row| row.address)
                };
                let Some(src) = drive_binding(
                    &snapshot.rows,
                    &source,
                    loaded_at(barcode),
                    |drive| drive_supports(&source, drive),
                    scope.resources.as_ref(),
                ) else {
                    continue;
                };
                let Some(dst) = drive_binding(
                    &snapshot.rows,
                    &target,
                    Some(src.address),
                    |drive| drive_supports(&target, drive),
                    scope.resources.as_ref(),
                ) else {
                    continue;
                };
                let added = usize::from(loaded_at(&src.barcode) != Some(src.address))
                    + usize::from(loaded_at(&dst.barcode) != Some(dst.address));
                if limit != 0 && mounted + added > limit {
                    continue;
                }
                let proof = ReclaimLayoutEvidence::from_read(
                    &parent,
                    claim.round,
                    src,
                    dst,
                    &snapshot.map,
                    &snapshot.rows,
                )
                .map_err(|reason| unavailable(reason.to_string()))?;
                self.inventory_deadline(permit, claim.round)?;
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
                catalog
                    .prepare_drive_reclaim_layout(&parent, claim, &proof)
                    .await
                    .map_err(super::catalog)?;
                return Ok(true);
            }
            after = page["next"].as_str().map(str::to_owned);
            if after.is_none() {
                return Ok(false);
            }
        }
    }
    async fn issue_reclaim_move(
        &self,
        active: &mut Active,
        permit: &Permission,
        parent: &crate::managed_catalog::ReclaimReservation,
        epoch: u64,
        plan: crate::managed_catalog::ReclaimMediaPlan,
        ready: Option<bool>,
        snapshot: &Snapshot,
    ) -> Result<()> {
        let claim = active.claim;
        let catalog = &self.control.catalog;
        let proof =
            ReclaimMediaPreparation::from_read(&plan, epoch, &snapshot.map, &snapshot.rows, ready)
                .map_err(super::catalog)?;
        catalog
            .require_reclaim_changer_claim(parent, epoch, claim)
            .await
            .map_err(super::catalog)?;
        let (command, issued) = catalog
            .issue_reclaim_media(parent, epoch, &proof)
            .await
            .map_err(super::catalog)?;
        if !issued {
            return Ok(());
        }
        let fresh = self.capture_inventory(active, permit)?;
        if !plan
            .condition(&fresh.map, &fresh.rows, ready, false)
            .map_err(super::catalog)?
        {
            return Ok(());
        }
        let checked =
            super::super::executor::fdb_operation_guard::Guard::new(&active.device, || {
                futures_executor::block_on(async {
                    catalog
                        .require_reclaim_changer_claim(parent, epoch, claim)
                        .await?;
                    catalog.verify_reclaim_media(parent, epoch, &command).await
                })
                .map_err(super::catalog)?;
                reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())
            });
        let mut robot = MediumChanger::new(&checked);
        if robot.load_address_map()? != &fresh.map {
            return Err(unavailable("回收搬带前地址 map 已改变"));
        }
        robot.move_medium_once(plan.source, plan.destination)?;
        active.pending_inventory = None;
        Ok(())
    }
}

fn drive_binding(
    rows: &[ElementStatus],
    assignment: &crate::managed_catalog::TapeAssignment,
    avoid: Option<u16>,
    drive_allowed: impl Fn(&str) -> bool,
    resources: Option<&crate::logical_library::LogicalLibraryResources>,
) -> Option<ReclaimDriveBinding> {
    let media: Vec<_> = rows
        .iter()
        .filter(|r| r.full && r.volume_tag.as_deref() == Some(assignment.barcode.as_str()))
        .collect();
    if media.len() != 1 {
        return None;
    }
    let media = media[0];
    let home = if media.element_type == ElementType::Storage {
        media.address
    } else {
        media.source_address?
    };
    if resources.is_some_and(|resources| !resources.storage_slots.contains(&home)) {
        return None;
    }
    let drive = if media.element_type == ElementType::DataTransfer {
        (Some(media.address) != avoid && media.drive_serial().is_some_and(&drive_allowed))
            .then_some(media)?
    } else if media.element_type == ElementType::Storage {
        rows.iter().find(|r| {
            r.element_type == ElementType::DataTransfer
                && !r.full
                && Some(r.address) != avoid
                && r.drive_serial().is_some_and(&drive_allowed)
        })?
    } else {
        return None;
    };
    Some(ReclaimDriveBinding {
        barcode: assignment.barcode.clone(),
        volume: assignment.volume_id?,
        revision: assignment.revision,
        drive_serial: drive.drive_serial()?.to_owned(),
        address: drive.address,
        home,
    })
}
