//! Reconcile old-owner Q/I under a dedicated original-child authority. Ordinary
//! write admission stays strict; recovery never creates a new physical attempt.
use super::*;
use crate::managed_catalog::PublishOutcome;

pub(super) async fn step(
    owner: &mut ReclaimPair,
    control: &DeviceCatalog,
    parent: &ReclaimReservation,
    layout: &ReclaimLayout,
) -> std::result::Result<bool, ReadError> {
    let mut after = None;
    loop {
        let page = control
            .catalog
            .reclaim_uploads_page(parent, owner.round, after.as_deref(), 16)
            .await
            .map_err(parent_error)?;
        for request in page.items {
            let pending = control
                .catalog
                .reclaim_upload_recovery_pending(parent, owner.round, &request)
                .await
                .map_err(parent_error)?;
            let terminal = control
                .catalog
                .active_upload_result(&request, control.route)
                .await
                .map_err(parent_error)?;
            if terminal.is_some() && !pending {
                if matches!(terminal, Some(PublishOutcome::RequestCancelled)) {
                    control
                        .catalog
                        .seal_reclaim_upload_cancellation(parent, owner.round, &request)
                        .await
                        .map_err(parent_error)?;
                }
                continue;
            }
            let physical = control
                .catalog
                .active_file_attempt(&request, control.route)
                .await
                .map_err(parent_error)?;
            let original = if let Some(original) = physical {
                original
            } else if pending {
                control
                    .catalog
                    .reclaim_upload_attempt(control.route, owner.round, &request)
                    .await
                    .map_err(parent_error)?
                    .ok_or_else(|| lost("原恢复收尾缺少封存目标"))?
            } else {
                continue;
            };
            if original.volume_id != layout.destination.volume {
                return Err(lost("原复制恢复目标不在固定布局中"));
            }
            let placement = control
                .catalog
                .volume_placement(original.volume_id)
                .await
                .map_err(parent_error)?
                .ok_or_else(|| lost("原复制恢复归属缺失"))?;
            let drive = device(owner, &layout.destination.drive_serial)?;
            control
                .catalog
                .begin_reclaim_upload_recovery(parent, owner.round, &request)
                .await
                .map_err(parent_error)?;
            let (physical, key, _) = device_authority(owner, drive);
            let _activity = physical.begin_device_activity(key.round()).map_err(lost)?;
            let checked = device_guard(owner, control, parent, drive, || {
                futures_executor::block_on(control.catalog.require_reclaim_upload_recovery_lane(
                    parent,
                    owner.round,
                    &request,
                ))
                .map_err(|e| TapeError::Catalog(e.to_string()))
            });
            let tracked = fdb_monitor::Tracked::new(&checked, "reclaim_original_upload_recovery");
            let mounted =
                LtfsVolume::mount_with_budget(&tracked, &budget(owner, control)).map_err(lost)?;
            if mounted.label().volume_uuid != original.volume_id {
                return Err(lost("原复制恢复目的卷标签已改变"));
            }
            let mut mounted = mounted;
            checked.verify_proof().map_err(lost)?;
            mounted.set_reservation_guard(Some(key));
            let recovered = crate::daemon::media_write::reconcile_active_media_on_takeover(
                &control.catalog,
                mounted,
                &control.serial,
                owner.round,
            )
            .await
            .map_err(lost)?;
            let mut volume = recovered.into_volume();
            let index = crate::managed_catalog::ActiveIndexIdentity::from(
                volume.verified_recovery_index_construct().map_err(lost)?,
            );
            checked.verify_proof().map_err(lost)?;
            let terminal = control
                .catalog
                .active_upload_result(&request, control.route)
                .await
                .map_err(parent_error)?
                .ok_or_else(|| lost("原复制恢复后仍缺少确切终态"))?;
            match terminal {
                PublishOutcome::AlreadyApplied(_) | PublishOutcome::RequestCancelled => {}
                other => return Err(lost(format!("原复制恢复终态冲突: {other:?}"))),
            }
            // The actual index and exact original batch have now been verified,
            // not merely a transport retry or a fresh capacity sample.
            fdb_monitor::index_state(owner.round, control, &placement.barcode, index, false)
                .await?;
            control
                .catalog
                .complete_reclaim_upload_recovery(parent, owner.round, &request, index)
                .await
                .map_err(parent_error)?;
            if matches!(terminal, PublishOutcome::RequestCancelled) {
                control
                    .catalog
                    .seal_reclaim_upload_cancellation(parent, owner.round, &request)
                    .await
                    .map_err(parent_error)?;
            }
            return Ok(true);
        }
        let Some(next) = page.next else {
            return Ok(false);
        };
        after = Some(next);
    }
}
