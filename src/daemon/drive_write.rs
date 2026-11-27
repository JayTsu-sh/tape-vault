//! Reuses the Active media commit protocol under the exact loaded drive owner.
use super::*;
use crate::daemon::executor::{fdb_operation_guard::Guard, fdb_write_queue::QueuedWrite};
use crate::daemon::fdb_media::{
    ActiveMediaUpload, commit_active_media_batch, publish_active_media_batch,
    reconcile_active_media_on_takeover,
};
use crate::ltfs::volume::LtfsVolume;
use crate::managed_catalog::{
    ActiveFileIntent, ActiveFileRequest, ActiveIndexIdentity, ActiveLoadedVolumeHead,
    ActiveUploadSpec, CatalogError, PublishOutcome,
};
use std::collections::VecDeque;
use std::os::fd::AsRawFd;

impl Worker {
    pub(super) async fn recover_writer(
        &self,
        active: &mut ActiveDrive,
        permission: &Permission,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        let control = &self.control;
        if control
            .catalog
            .loaded_writer_exists(&control.serial, control.route, owner.volume)
            .await
            .map_err(catalog)?
        {
            let epoch = control
                .catalog
                .bind_loaded_writer(&control.serial, control.route, owner)
                .await
                .map_err(catalog)?;
            let _activity = permission.begin_device_activity(active.claim.round)?;
            let checked = Guard::new(&active.device, || {
                futures_executor::block_on(control.catalog.require_loaded_writer(
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                ))
                .map_err(catalog)?;
                reservation::verify_holder(&active.device, active.claim.reservation())
            });
            let mut volume = LtfsVolume::mount(&checked)?;
            volume.set_reservation_guard(Some(active.claim.reservation()));
            let recovered = reconcile_active_media_on_takeover(
                &control.catalog,
                volume,
                &control.serial,
                epoch,
            )
            .await?;
            active.session = recovered.into_volume().into_session();
            active.writer = Some(epoch);
        }
        Ok(())
    }

    pub(super) async fn claim_writer(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        round: u64,
        volume: uuid::Uuid,
    ) -> std::result::Result<u64, ReadError> {
        let owner = active
            .owner
            .as_ref()
            .filter(|o| o.volume == volume && o.claim.round == round)
            .ok_or_else(|| ReadError::Busy("目标驱动器 owner 或卷已变化".into()))?;
        let _activity = permit
            .begin_device_activity(round)
            .map_err(|error| ReadError::Busy(error.to_string()))?;
        reservation::verify_holder(&active.device, active.claim.reservation())
            .map_err(|error| ReadError::Lost(error.to_string()))?;
        let control = &self.control;
        let epoch = control
            .catalog
            .bind_loaded_writer(&control.serial, control.route, owner)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?;
        active.writer = Some(epoch);
        Ok(epoch)
    }

    pub(super) async fn write_loaded(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        writes: Vec<QueuedWrite>,
    ) -> Option<String> {
        let mut pending = VecDeque::from(writes);
        while let Some(first) = pending.pop_front() {
            let mut group = vec![first];
            // Implicit S3 parent plans use the single-object checkpoint.
            if group[0].request.parent_path.as_slice() == b"/" {
                while pending
                    .front()
                    .is_some_and(|write| write.request.parent_path.as_slice() == b"/")
                {
                    group.push(pending.pop_front().expect("front exists"));
                }
            }
            let result = Box::pin(self.write_group(active, permit, &group)).await;
            match result {
                Ok(versions) => {
                    for (write, version) in group.into_iter().zip(versions) {
                        let _ = write.reply.send(version);
                    }
                }
                Err(error) => {
                    for write in group {
                        let _ = write.reply.send(Err(error.clone()));
                    }
                    if let ReadError::Lost(reason) = &error {
                        for write in pending {
                            let _ = write
                                .reply
                                .send(Err(ReadError::Busy("驱动器等待接管恢复".into())));
                        }
                        return Some(reason.clone());
                    }
                }
            }
        }
        None
    }

    async fn prepare_intent(
        &self,
        epoch: u64,
        request: &ActiveFileRequest,
        barcode: &str,
        pool: uuid::Uuid,
    ) -> std::result::Result<ActiveFileIntent, ReadError> {
        let control = &self.control;
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let spec = ActiveUploadSpec {
            pool_id: pool,
            path: request
                .ltfs_path()
                .map_err(catalog)
                .map_err(lost)?
                .into_bytes(),
            operation_id: request.operation_id,
            expected_version: request.expected_version,
            size: request.expected_size,
            digest: request.expected_digest,
        };
        let mut intent = control
            .catalog
            .prepare_active_upload(&control.serial, control.route, epoch, barcode, &spec)
            .await
            .map_err(|error| match error.domain() {
                CatalogError::Invalid(_) => ReadError::Failed(error.to_string()),
                CatalogError::Incomplete => ReadError::Busy(error.to_string()),
                _ => ReadError::Lost(error.to_string()),
            })?;
        if request.expected_version.is_some() && intent.file_id != request.file_id {
            return Err(ReadError::Failed("上传原文件身份已改变".into()));
        }
        // Rebase the unadmitted physical generation, preserving the original
        // request identity even if the acceptance window advanced in the queue.
        intent.request_epoch = request.request_epoch;
        intent.file_id = request.file_id;
        if intent.request() != *request {
            return Err(ReadError::Failed("上传原路径、目录或目标已改变".into()));
        }
        Ok(intent)
    }

    async fn write_group(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        writes: &[QueuedWrite],
    ) -> std::result::Result<Vec<std::result::Result<u64, ReadError>>, ReadError> {
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let control = &self.control;
        let owner = active
            .owner
            .as_ref()
            .ok_or_else(|| ReadError::Busy("写驱没有已装卷".into()))?;
        let epoch = active
            .writer
            .ok_or_else(|| ReadError::Busy("驱动器写入代次未确认".into()))?;
        let first = &writes[0].request;
        let barcode = first
            .barcode
            .as_deref()
            .ok_or_else(|| ReadError::Failed("上传未固定目标卷".into()))?;
        let pool = first
            .pool_id
            .ok_or_else(|| ReadError::Failed("上传未指定目标池".into()))?;
        let _activity = permit
            .begin_device_activity(active.claim.round)
            .map_err(lost)?;
        let head = control
            .catalog
            .active_loaded_volume_head(&control.serial, barcode, control.route, epoch)
            .await
            .map_err(catalog)
            .map_err(lost)?
            .filter(|head| {
                head.volume_id == owner.volume
                    && head.pool_id == pool
                    && head.online
                    && !head.blacklisted
            })
            .ok_or_else(|| ReadError::Busy("写驱目标卷当前不可追加".into()))?;
        let policy = control
            .catalog
            .active_pool_for_route(&control.serial, control.route, pool)
            .await
            .map_err(catalog)
            .map_err(lost)?
            .ok_or_else(|| ReadError::Busy("写入池不存在".into()))?;
        let file_count = control
            .catalog
            .active_volume_file_count(&control.serial, control.route, epoch, owner.volume)
            .await
            .map_err(catalog)
            .map_err(lost)?;
        let slots = policy.file_limit.saturating_sub(file_count);
        let mut results =
            vec![Err(ReadError::Busy("写卷已达到池文件数上限".into())); writes.len()];
        let mut uploads = Vec::new();
        let mut positions = Vec::new();
        for (index, write) in writes.iter().enumerate() {
            if uploads.len() as u64 >= slots {
                break;
            }
            let request = &write.request;
            let prepared = async {
                if let Some(outcome) = control
                    .catalog
                    .active_upload_result(request, control.route)
                    .await
                    .map_err(catalog)
                    .map_err(lost)?
                {
                    return match outcome {
                        PublishOutcome::AlreadyApplied(version) => Ok(Err(version)),
                        _ => Err(ReadError::Failed(format!("原上传已结清：{outcome:?}"))),
                    };
                }
                crate::daemon::executor::fdb_writing::verify_spool(
                    &write.file,
                    request,
                    control.storage.download_bytes,
                )?;
                self.prepare_intent(epoch, request, barcode, pool)
                    .await
                    .map(Ok)
            }
            .await;
            match prepared {
                Ok(Ok(intent)) => {
                    positions.push(index);
                    uploads.push(ActiveMediaUpload {
                        intent,
                        spool: format!("/proc/self/fd/{}", write.file.as_raw_fd()).into(),
                    });
                }
                Ok(Err(version)) => results[index] = Ok(version),
                Err(error @ ReadError::Lost(_)) => return Err(error),
                Err(error) => results[index] = Err(error),
            }
        }
        if uploads.is_empty() {
            return Ok(results);
        }
        self.commit_group(active, head, file_count, &uploads)
            .await?;
        for (index, upload) in positions.into_iter().zip(uploads) {
            let request = upload.intent.request();
            let outcome = control
                .catalog
                .active_upload_result(&request, control.route)
                .await
                .map_err(catalog)
                .map_err(lost)?;
            let Some(PublishOutcome::AlreadyApplied(version)) = outcome else {
                return Err(ReadError::Lost("找不到原上传发布结果".into()));
            };
            results[index] = Ok(version);
        }
        Ok(results)
    }

    async fn commit_group(
        &self,
        active: &mut ActiveDrive,
        head: ActiveLoadedVolumeHead,
        file_count: u64,
        uploads: &[ActiveMediaUpload],
    ) -> std::result::Result<(), ReadError> {
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let control = &self.control;
        let intents: Vec<_> = uploads.iter().map(|upload| upload.intent.clone()).collect();
        let epoch = intents[0].owner_epoch;
        let key = active.claim.reservation();
        let seen = std::cell::RefCell::new(vec![false; intents.len()]);
        let checked = Guard::new(&active.device, || {
            let observed = futures_executor::block_on(control.catalog.check_active_write_group(
                &control.serial,
                control.route,
                epoch,
                &intents,
            ))
            .map_err(catalog)?;
            for (prior, current) in seen.borrow_mut().iter_mut().zip(observed) {
                if *prior && !current {
                    return Err(unavailable("原写带尝试已改变"));
                }
                *prior |= current;
            }
            reservation::verify_holder(&active.device, key)
        });
        let mut volume = match active.session.take().filter(|session| {
            session.matches_device(&checked, key)
                && ActiveIndexIdentity::from(session.committed_index_construct()) == head.index
        }) {
            Some(session) => session.resume(&checked, key),
            None => LtfsVolume::mount(&checked),
        }
        .map_err(lost)?;
        volume.set_reservation_guard(Some(key));
        let tape = TapeDrive::new(&checked);
        let data = crate::daemon::executor::fdb_monitor::capacity(&checked, 1).map_err(lost)?;
        let index = crate::daemon::executor::fdb_monitor::capacity(&checked, 0).map_err(lost)?;
        let capacity = serde_json::json!({
            "maximum":data.maximum, "remaining":data.remaining,
            "index_capacity":{"maximum":index.maximum, "remaining":index.remaining}
        });
        let (_, remaining) = crate::daemon::scheduling::write_budget(
            &capacity,
            file_count.saturating_add(uploads.len() as u64),
        )
        .ok_or_else(|| ReadError::Busy("目标写卷容量不可用".into()))?;
        if tape.write_protected().map_err(lost)?
            || !volume.writable()
            || uploads
                .iter()
                .try_fold(0u64, |sum, upload| {
                    sum.checked_add(upload.intent.expected_size)
                })
                .is_none_or(|bytes| bytes > remaining)
        {
            return Err(ReadError::Busy("目标卷只读或剩余容量不足".into()));
        }
        control
            .catalog
            .record_drive_write_space(&control.serial, control.route, epoch, head.index, remaining)
            .await
            .map_err(catalog)
            .map_err(lost)?;
        let committed = commit_active_media_batch(
            &control.catalog,
            volume,
            uuid::Uuid::new_v4(),
            uploads,
            usize::try_from(control.storage.index_bytes)
                .map_err(|error| ReadError::Failed(error.to_string()))?,
        )
        .await
        .map_err(lost)?;
        let committed = publish_active_media_batch(&control.catalog, committed)
            .await
            .map_err(lost)?;
        active.session = committed.into_volume().into_session();
        Ok(())
    }
}
