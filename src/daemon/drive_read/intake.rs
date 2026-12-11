//! Only the leased target drive reads or formats the original import medium.
use super::*;
use crate::daemon::executor::{ReadError, fdb_intake, fdb_operation_guard::Guard};
use crate::managed_catalog::NativeMediaLoadPhase;

impl Worker {
    pub(super) async fn evict_for_intake(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let claim = active.claim;
        let catalog = &control.catalog;
        let Some(work) = catalog
            .drive_intake_eviction(serial, route, &self.drive, claim)
            .await
            .map_err(super::catalog)?
        else {
            active.intake_unload = None;
            if let Some(volume) = active.owner.as_ref().map(|owner| owner.volume)
                && catalog
                    .in_place_refresh_pending(serial, route, &self.drive, volume)
                    .await
                    .map_err(super::catalog)?
            {
                let _activity = permit.begin_device_activity(claim.round)?;
                reservation::verify_holder(&active.device, claim.reservation())?;
                if read_label_only(&active.device)?.volume_uuid != volume {
                    return Err(unavailable("在位刷新实际卷与原任务不符"));
                }
                if catalog
                    .begin_in_place_refresh(serial, route, &self.drive, claim, volume)
                    .await
                    .map_err(super::catalog)?
                {
                    active.owner = None;
                    active.session = None;
                    active.read_session = None;
                    active.recalled_at = None;
                    active.yielded = active.writer.take().map(|epoch| (epoch, volume));
                    return Ok(true);
                }
            }
            return Ok(false);
        };
        if work.unloaded {
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder(&active.device, claim.reservation())?;
        let local = active
            .intake_unload
            .filter(|(operation, _)| *operation == work.operation)
            .map(|(_, command)| command);
        if let Some(command) = work.command.filter(|command| Some(*command) != local) {
            if observed_media_unthreaded(&TapeDrive::new(&active.device))? {
                catalog
                    .confirm_intake_unload(
                        serial,
                        route,
                        &self.drive,
                        claim,
                        work.operation,
                        command,
                    )
                    .await
                    .map_err(super::catalog)?;
            }
            return Ok(true);
        }
        let index = if work.command.is_none() {
            if active
                .owner
                .as_ref()
                .is_none_or(|owner| owner.volume != work.volume)
                || read_label_only(&active.device)?.volume_uuid != work.volume
            {
                return Err(unavailable("导入退带前原卷身份不符"));
            }
            if let Some(epoch) = work.writer {
                if active.writer != Some(epoch) {
                    return Err(unavailable("导入退带的原写驱尚未恢复"));
                }
                Some(
                    self.verify_writer_boundary(active, epoch, work.volume)
                        .await?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let command = local.unwrap_or_else(uuid::Uuid::new_v4);
        active.intake_unload = Some((work.operation, command));
        if !catalog
            .start_intake_unload(
                serial,
                route,
                &self.drive,
                claim,
                work.operation,
                command,
                index,
            )
            .await
            .map_err(super::catalog)?
        {
            active.intake_unload = None;
            return Ok(true);
        }
        active.owner = None;
        active.session = None;
        active.read_session = None;
        active.recalled_at = None;
        active.yielded = active.writer.take().map(|epoch| (epoch, work.volume));
        reservation::verify_holder(&active.device, claim.reservation())?;
        active.intake_unload = None;
        TapeDrive::new(&active.device).set_threaded_once(false)?;
        catalog
            .confirm_intake_unload(serial, route, &self.drive, claim, work.operation, command)
            .await
            .map_err(super::catalog)?;
        Ok(true)
    }

    pub(super) async fn import_media(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<bool> {
        if active.owner.is_some() {
            return Ok(false);
        }
        let control = &self.control;
        let catalog = &control.catalog;
        let route = control.route;
        let claim = active.claim;
        let Some((import, owner, progress)) = catalog
            .drive_media_import(&control.serial, route, &self.drive, claim)
            .await
            .map_err(super::catalog)?
        else {
            // Publication may succeed after its RPC reply is lost.
            if let Some(owner) = catalog
                .active_drive_read_owner(&control.serial, route, &self.drive)
                .await
                .map_err(super::catalog)?
                .filter(|owner| owner.claim == claim)
            {
                let _activity = permit.begin_device_activity(claim.round)?;
                reservation::verify_holder(&active.device, claim.reservation())?;
                let label = read_label_only(&active.device)?;
                let placement = catalog
                    .volume_placement(owner.volume)
                    .await
                    .map_err(super::catalog)?
                    .filter(|placement| {
                        label.volume_uuid == owner.volume
                            && placement.namespace == route.route.namespace
                            && placement.library_serial == control.serial
                    })
                    .ok_or_else(|| unavailable("接入发布后物理驱动器位置或卷身份不符"))?;
                self.reader(active, permit)
                    .verify_loaded_drive(
                        &owner,
                        &placement.barcode,
                        &label,
                        self.files.spool_dir(),
                        false,
                    )
                    .await
                    .map_err(|error| unavailable(format!("{error:?}")))?;
                active.owner = Some(owner);
            }
            return Ok(false);
        };
        let _activity = permit.begin_device_activity(claim.round)?;
        let state = catalog
            .native_media_status(&import, owner)
            .await
            .map_err(super::catalog)?;
        if state["abort"] == true {
            reservation::verify_holder(&active.device, claim.reservation())?;
            if progress.phase == NativeMediaLoadPhase::LoadIssued {
                if !TapeDrive::new(&active.device).test_unit_ready()? {
                    return Ok(true);
                }
                catalog
                    .confirm_native_media_loaded(&import, owner)
                    .await
                    .map_err(super::catalog)?;
            }
            catalog
                .rollback_native_media_page(&import, owner)
                .await
                .map_err(super::catalog)?;
            return Ok(true);
        }
        let live = async || {
            if !permit.allows(claim.round, Phase::Serving) {
                return Err(ReadError::Lost("导入原驱动器执行许可已失效".into()));
            }
            let state = catalog
                .native_media_status(&import, owner)
                .await
                .map_err(|error| ReadError::Lost(error.domain().to_string()))?;
            if state["abort"] == true {
                return Err(ReadError::Busy("原导入等待安全回滚".into()));
            }
            Ok(state)
        };
        let result = async {
            live().await?;
            let guarded = Guard::new(&active.device, || {
                futures_executor::block_on(live())
                    .map_err(|error| crate::error::TapeError::Catalog(format!("{error:?}")))?;
                reservation::verify_holder(&active.device, claim.reservation())
            });
            let drive = TapeDrive::new(&guarded);
            if progress.phase != NativeMediaLoadPhase::Loaded {
                if !drive
                    .test_unit_ready()
                    .map_err(|err| ReadError::Busy(err.to_string()))?
                {
                    if progress.phase != NativeMediaLoadPhase::Moved
                        || !catalog
                            .issue_native_media_load(&import, owner)
                            .await
                            .map_err(|err| ReadError::Lost(err.domain().to_string()))?
                    {
                        return Err(ReadError::Busy("原导入 LOAD 结果尚未确认".into()));
                    }
                    drive
                        .set_threaded_once(true)
                        .map_err(|err| ReadError::Busy(err.to_string()))?;
                    return Err(ReadError::Deferred);
                }
                catalog
                    .confirm_native_media_loaded(&import, owner)
                    .await
                    .map_err(|err| ReadError::Lost(err.domain().to_string()))?;
            }
            let format = fdb_intake::prepare_selected_medium(
                owner,
                control,
                &import,
                &guarded,
                async || {
                    catalog
                        .drive_intake_format_allowed(&import, owner)
                        .await
                        .map_err(|err| ReadError::Lost(err.domain().to_string()))
                },
            )
            .await?;
            fdb_intake::project_loaded_source(
                control,
                &import,
                owner,
                &guarded,
                self.files.spool_dir(),
                format,
                live,
            )
            .await
        }
        .await;
        match result {
            Ok(proof) => {
                active.owner = Some(DriveReadOwner {
                    drive: self.drive.clone(),
                    claim,
                    volume: proof.index().volume_uuid,
                });
            }
            Err(ReadError::Deferred) => {}
            Err(ReadError::Failed(reason)) => {
                if catalog
                    .selected_intake_format(&import, owner)
                    .await
                    .map_err(super::catalog)?
                    .is_some_and(|(_, issued)| issued)
                {
                    catalog
                        .note_selected_intake_wait(&import, owner, &reason)
                        .await
                        .map_err(super::catalog)?;
                } else {
                    let reason: String = reason.chars().take(500).collect();
                    catalog
                        .abort_native_media(&import, owner, Some(&reason))
                        .await
                        .map_err(super::catalog)?;
                }
            }
            Err(ReadError::Busy(reason)) => {
                catalog
                    .note_selected_intake_wait(&import, owner, &reason)
                    .await
                    .map_err(super::catalog)?;
            }
            Err(error) => {
                log::debug!("逐驱导入 {} 暂停：{error:?}", import.request().operation());
            }
        }
        Ok(true)
    }
}
