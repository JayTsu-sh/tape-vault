//! Reuses the Active media commit protocol under the exact loaded drive owner.
use super::*;
use crate::daemon::executor::{
    operation_guard::Guard,
    write_queue::{QueuedWrite, RollingWriteQueue, WriteBody},
};
use crate::daemon::media_write::{
    ActiveMediaUpload, commit_active_drive_media_batch, publish_active_drive_media_batch,
    reconcile_active_media_on_takeover,
};
use crate::ltfs::volume::LtfsVolume;
use crate::managed_catalog::{
    ActiveFileIntent, ActiveFileRequest, ActiveIndexIdentity, ActiveLoadedVolumeHead,
    ActiveUploadSpec, CatalogError, DriveAppendBoundary, PublishOutcome,
};
use std::collections::VecDeque;

#[cfg(feature = "fdb")]
pub(super) fn deferred_request_selected(volume: uuid::Uuid, request: &ActiveFileRequest) -> bool {
    crate::daemon::media_write::deferred_put_name_selected(volume, &request.name)
        && request.expected_size <= crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES
        && matches!(
            request.expected_digest,
            crate::managed_catalog::ContentDigest::Sha256(_)
        )
}

fn deferred_write_selected(volume: uuid::Uuid, write: &QueuedWrite) -> bool {
    deferred_request_selected(volume, &write.request)
}

#[cfg(feature = "fdb")]
fn deferred_group_budget(
    two_groups: bool,
    prior: Option<(usize, u64)>,
    first_bytes: u64,
    format_files: usize,
) -> (usize, u64) {
    use crate::managed_catalog::{MAX_DEFERRED_GROUP_BYTES, MAX_DEFERRED_GROUP_FILES};
    if prior.is_none() && first_bytes > MAX_DEFERRED_GROUP_BYTES {
        return (1, first_bytes);
    }
    if !two_groups {
        return (format_files, MAX_DEFERRED_GROUP_BYTES);
    }
    if let Some((files, bytes)) = prior {
        return (
            MAX_DEFERRED_GROUP_FILES
                .saturating_sub(files)
                .min(format_files),
            MAX_DEFERRED_GROUP_BYTES.saturating_sub(bytes),
        );
    }
    if !cfg!(feature = "hardware-fault-tests") {
        return (
            format_files.min(MAX_DEFERRED_GROUP_FILES),
            MAX_DEFERRED_GROUP_BYTES,
        );
    }
    (
        format_files.min(MAX_DEFERRED_GROUP_FILES / 2),
        (MAX_DEFERRED_GROUP_BYTES / 2).max(first_bytes),
    )
}

fn observe_original_reservations(seen: &mut [bool], observed: Vec<bool>) -> Result<()> {
    if seen.len() != observed.len() {
        return Err(unavailable("原写带尝试数量已改变"));
    }
    for (prior, current) in seen.iter_mut().zip(observed) {
        if *prior && !current {
            return Err(unavailable("原写带尝试已改变"));
        }
        *prior |= current;
    }
    Ok(())
}

impl Worker {
    pub(super) async fn recover_writer(
        &self,
        active: &mut ActiveDrive,
        permission: &Permission,
        owner: &DriveReadOwner,
        recall_mount: Option<RecallMount>,
        mut capture: Option<&mut Option<crate::ltfs::volume::Takeover>>,
    ) -> Result<()> {
        if !self.writable {
            // Read-only recovery still verifies the physical head before Serving.
            return Ok(());
        }
        let control = &self.control;
        if control
            .catalog
            .loaded_writer_exists(&control.serial, control.route, owner.volume)
            .await
            .map_err(catalog)?
        {
            let epoch = control
                .catalog
                .bind_volume_writer(&control.serial, control.route, owner)
                .await
                .map_err(catalog)?;
            let _activity = permission.begin_device_activity(active.claim.round)?;
            #[cfg(feature = "fdb")]
            let (deferred, shared) =
                match crate::daemon::media_write::discover_writer_body_recovery(
                    &control.catalog,
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                    active.claim.reservation(),
                )
                .await?
                {
                    crate::daemon::media_write::WriterBodyRecovery::Ordinary => (None, None),
                    crate::daemon::media_write::WriterBodyRecovery::Deferred(intent) => {
                        (Some(intent), None)
                    }
                    crate::daemon::media_write::WriterBodyRecovery::Shared(index) => {
                        (None, Some(index))
                    }
                };
            #[cfg(feature = "fdb")]
            let ip_maintenance = deferred.is_none()
                && shared.is_none()
                && control
                    .catalog
                    .deferred_ip_maintenance_due(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                        active.claim.reservation(),
                        true,
                    )
                    .await
                    .map_err(catalog)?;
            #[cfg(feature = "fdb")]
            let clean_dp_only_restart = capture.is_some()
                && ip_maintenance
                && crate::daemon::media_write::deferred_dp_only_full_enabled(owner.volume);
            #[cfg(feature = "fdb")]
            let strict = deferred.is_some() || ip_maintenance || shared.is_some();
            #[cfg(not(feature = "fdb"))]
            let strict = false;
            if strict {
                capture = None;
            }
            let tracked =
                crate::daemon::executor::monitor::Tracked::new(&active.device, "recover-writer");
            let authority = || {
                if tracked.write_fault().is_some() {
                    return Err(unavailable("原恢复写带命令失败，等待故障隔离与核验"));
                }
                verify_identity(&active.device, recall_mount)?;
                futures_executor::block_on(control.catalog.require_volume_writer(
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                ))
                .map_err(catalog)?;
                reservation::verify_holder_without_ua_retry(
                    &active.device,
                    active.claim.reservation(),
                )
            };
            let checked = if strict || capture.is_some() {
                Guard::new_bracketed_read(&tracked, authority)
            } else {
                Guard::new(&tracked, authority)
            };
            let result = async {
                #[cfg(feature = "fdb")]
                if let Some(intent) = deferred {
                    control
                        .catalog
                        .checkpoint_published_deferred_body(
                            &intent,
                            control.route,
                            epoch,
                            active.claim.reservation(),
                            &checked,
                        )
                        .await?;
                    checked.verify_proof()?;
                    let mut volume = LtfsVolume::mount(&checked)?;
                    volume.set_reservation_guard(Some(active.claim.reservation()));
                    return Ok(volume.into_session());
                }
                #[cfg(feature = "fdb")]
                if ip_maintenance {
                    if clean_dp_only_restart {
                        if let Some(volume) =
                            Box::pin(control.catalog.recover_clean_deferred_dp_full(
                                &control.serial,
                                control.route,
                                epoch,
                                owner.volume,
                                active.claim.reservation(),
                                &checked,
                            ))
                            .await?
                        {
                            checked.verify_proof()?;
                            // Loaded-drive verification and writer confirmation still
                            // run independently before Serving.
                            return Ok(Some(volume.into_session().ok_or(
                                TapeError::ReadIntegrity("DP Full 恢复缺少干净写入会话"),
                            )?));
                        }
                    }
                    Box::pin(control.catalog.checkpoint_deferred_ip_maintenance(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                        active.claim.reservation(),
                        &checked,
                    ))
                    .await?;
                    checked.verify_proof()?;
                }
                let mut volume = if let Some(slot) = capture {
                    let (volume, records) =
                        crate::ltfs::volume::Takeover::mount(&checked, active.claim.reservation())?;
                    *slot = records;
                    volume
                } else {
                    LtfsVolume::mount(&checked)?
                };
                volume.set_reservation_guard(Some(active.claim.reservation()));
                #[cfg(feature = "fdb")]
                if let Some(expected) = shared {
                    let recovered =
                        Box::pin(crate::daemon::media_write::recover_confirmed_shared_writer(
                            &control.catalog,
                            volume,
                            &control.serial,
                            control.route,
                            epoch,
                            expected,
                        ))
                        .await?;
                    checked.verify_proof()?;
                    return Ok(recovered.into_volume().into_session());
                }
                let rename = control
                    .catalog
                    .pending_node_rename_task(
                        &control.serial,
                        control.route,
                        control.route.initial_owner_epoch,
                        owner.volume,
                    )
                    .await
                    .map_err(catalog)?;
                volume = match rename {
                    Some(task) => {
                        Box::pin(self.recover_rename(
                            volume,
                            active,
                            permission,
                            epoch,
                            &task,
                            owner.volume,
                        ))
                        .await?
                    }
                    None => {
                        Box::pin(self.recover_node(volume, active, epoch, owner.volume)).await?
                    }
                };
                let recovered = reconcile_active_media_on_takeover(
                    &control.catalog,
                    volume,
                    &control.serial,
                    epoch,
                )
                .await?;
                checked.verify_proof()?;
                Ok::<_, TapeError>(recovered.into_volume().into_session())
            }
            .await;
            if let Some(error) = self.persist_write_fault(owner, epoch, &tracked).await {
                return Err(error);
            }
            active.session = result?;
            active.writer = Some(epoch);
        }
        Ok(())
    }

    pub(super) async fn verify_writer_boundary(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        epoch: u64,
        id: uuid::Uuid,
    ) -> Result<ActiveIndexIdentity> {
        #[cfg(feature = "fdb")]
        Box::pin(self.checkpoint_ip_maintenance_if_due(active, permit, true, || true)).await?;
        #[cfg(not(feature = "fdb"))]
        let _ = permit;
        active.session = None;
        active.read_session = None;
        active.recalled_label = None;
        let control = &self.control;
        let key = active.claim.reservation();
        let tracked = crate::daemon::executor::monitor::Tracked::new(
            &active.device,
            "verify-writer-boundary",
        );
        let owner = DriveReadOwner {
            drive: self.drive.clone(),
            claim: active.claim,
            volume: id,
        };
        let result = async {
            let checked = Guard::new(&tracked, || {
                if tracked.write_fault().is_some() {
                    return Err(unavailable("原边界写带命令失败，等待故障隔离与核验"));
                }
                futures_executor::block_on(control.catalog.require_volume_writer(
                    &control.serial,
                    control.route,
                    epoch,
                    id,
                ))
                .map_err(catalog)?;
                reservation::verify_holder(&active.device, key)
            });
            // The forced checkpoint above settled deferred obligations.
            // Verify the actual final tail and exact construct before the
            // original unload transaction can record its admission.
            let mut volume = LtfsVolume::mount(&checked)?;
            volume.set_reservation_guard(Some(key));
            let index = ActiveIndexIdentity::from(volume.verified_committed_index_construct()?);
            if index.volume_uuid != id {
                return Err(unavailable("退带前实际 LTFS 卷身份不匹配"));
            }
            checked.verify_proof()?;
            Ok::<_, TapeError>(index)
        }
        .await;
        if let Some(error) = self.persist_write_fault(&owner, epoch, &tracked).await {
            return Err(error);
        }
        result
    }

    pub(super) async fn claim_writer(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        round: u64,
        volume: uuid::Uuid,
    ) -> std::result::Result<u64, ReadError> {
        self.require_current_mount(active)
            .await
            .map_err(|e| ReadError::Busy(e.to_string()))?;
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
            .bind_volume_writer(&control.serial, control.route, owner)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?;
        active.writer = Some(epoch);
        Ok(epoch)
    }

    pub(super) fn defer_upload(
        &self,
        request: &ActiveFileRequest,
        volume: uuid::Uuid,
        body: &WriteBody,
    ) -> ReadError {
        use std::os::unix::fs::MetadataExt;
        if !body
            .file()
            .is_some_and(|file| file.metadata().is_ok_and(|m| m.nlink() > 0))
        {
            return ReadError::Busy("未进入写带批次，请按原请求重新提交正文".into());
        }
        match super::super::drive_upload_spool::defer(self.files.spool_dir(), request, volume) {
            Ok(()) => ReadError::Deferred,
            Err(error) => ReadError::Lost(format!("无法保存原上传等待记录：{error}")),
        }
    }

    pub(super) async fn resume_deferred(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        queued: super::super::drive_upload_spool::DeferredUpload,
    ) -> std::result::Result<(), ReadError> {
        use crate::managed_catalog::{RecallRequest, WriteRecall};
        let control = &self.control;
        if active.suspended.is_some() {
            return Err(ReadError::Deferred);
        }
        let request = &queued.request;
        let pool = request
            .pool_id
            .ok_or_else(|| ReadError::Failed("原上传缺少目标池".into()))?;
        if request.library_serial != control.serial
            || request.namespace != control.route.route.namespace
        {
            return Err(ReadError::Failed("原上传与本节点暂存范围不符".into()));
        }
        if active
            .owner
            .as_ref()
            .is_none_or(|owner| owner.volume != queued.volume)
        {
            // Give the loaded cold reads a chance to leave the drive queue before
            // requesting the original write volume on this spool's node.
            if active.writer.is_some()
                || active
                    .recalled_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
            {
                return Err(ReadError::Deferred);
            }
            control
                .catalog
                .request_drive_recall(
                    &control.serial,
                    control.route,
                    &RecallRequest {
                        id: request.operation_id,
                        pool,
                        volume: queued.volume,
                        timeout: Duration::from_secs(30),
                        yield_after: None,
                        write: Some(WriteRecall {
                            avoid_node: None,
                            resume: Some((self.drive.clone(), self.node)),
                            member: None,
                            upload: None,
                            node_epoch: None,
                            rotate_writer: false,
                            capacity_required: None,
                        }),
                    },
                    &[&self.drive],
                )
                .await
                .map_err(|e| {
                    if e.recall_rejected() {
                        ReadError::Deferred
                    } else {
                        ReadError::Busy(e.to_string())
                    }
                })?;
            return Ok(());
        }
        if control
            .catalog
            .active_file_attempt(request, control.route)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?
            .is_some()
        {
            // A previous physical attempt must be reconciled by its owner.
            return Err(ReadError::Lost("原上传已有持久化写带记录，等待恢复".into()));
        }
        self.claim_writer(active, permit, active.claim.round, queued.volume)
            .await?;
        let file = std::fs::File::open(&queued.body)
            .map_err(|error| ReadError::Failed(error.to_string()))?;
        let (reply, result) = mpsc::channel();
        if let Some(reason) = self
            .write_loaded(
                active,
                permit,
                vec![QueuedWrite {
                    request: queued.request,
                    body: file.into(),
                    queue: super::super::executor::write_queue::WriteArrival {
                        independent: false,
                        parent_plan_free: false,
                        at: Instant::now(),
                    },
                    reply,
                }],
                None,
            )
            .await
        {
            return Err(ReadError::Lost(reason));
        }
        result
            .try_recv()
            .map_err(|error| ReadError::Failed(error.to_string()))?
            .map(|_| ())
    }

    pub(super) async fn write_loaded(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        writes: Vec<QueuedWrite>,
        mut rolling: Option<&mut RollingWriteQueue<'_>>,
    ) -> Option<String> {
        let mut pending = VecDeque::from(writes);
        while let Some(first) = pending.pop_front() {
            let before = active
                .writer
                .zip(active.owner.as_ref().map(|owner| owner.volume));
            #[cfg(feature = "fdb")]
            let continuing = active.deferred_session.is_some();
            #[cfg(not(feature = "fdb"))]
            let continuing = false;
            if !continuing && let Err(error) = self.recall(active, permit).await {
                if reservation::ownership_lost(&error) {
                    for write in std::iter::once(first).chain(pending) {
                        let response = before.map_or_else(
                            || ReadError::Lost(error.to_string()),
                            |(_, volume)| self.defer_upload(&write.request, volume, &write.body),
                        );
                        let _ = write.reply.send(Err(response));
                    }
                    return Some(error.to_string());
                }
                log::debug!("驱动器 {} 冷读让位检查未完成：{error}", self.drive);
            }
            if let Some((epoch, volume)) = before
                && (active.writer != Some(epoch)
                    || self.require_current_mount(active).await.is_err())
            {
                for write in std::iter::once(first).chain(pending) {
                    let _ = write.reply.send(Err(self.defer_upload(
                        &write.request,
                        volume,
                        &write.body,
                    )));
                }
                return None;
            }
            #[cfg(feature = "fdb")]
            if cfg!(feature = "hardware-fault-tests")
                && let Some((_, volume)) = before
                && !deferred_write_selected(volume, &first)
                && let Err(error) =
                    Box::pin(self.checkpoint_ip_maintenance_if_due(active, permit, true, || true))
                        .await
            {
                for write in std::iter::once(first).chain(pending) {
                    let _ = write.reply.send(Err(self.defer_upload(
                        &write.request,
                        volume,
                        &write.body,
                    )));
                }
                return Some(error.to_string());
            }
            let mut group = vec![first];
            // Implicit S3 parent plans use the single-object checkpoint.
            #[cfg(feature = "fdb")]
            let deferred_single = active.owner.as_ref().is_some_and(|owner| {
                crate::daemon::media_write::deferred_put_enabled(owner.volume)
            });
            #[cfg(not(feature = "fdb"))]
            let deferred_single = false;
            #[cfg(feature = "fdb")]
            if deferred_single && group[0].request.parent_path.as_slice() == b"/" {
                let volume = active.owner.as_ref().expect("selected volume").volume;
                let experimental = crate::daemon::media_write::deferred_experiment_enabled(volume);
                if deferred_write_selected(volume, &group[0])
                    && group[0].request.expected_version.is_none()
                    && (group[0].queue.independent || experimental)
                {
                    let mut bytes = group[0].request.expected_size;
                    let (member_limit, byte_limit) = deferred_group_budget(
                        crate::daemon::media_write::deferred_two_group_enabled(volume),
                        active
                            .deferred_session
                            .as_ref()
                            .and_then(|session| session.first_group_usage()),
                        bytes,
                        crate::daemon::media_write::deferred_group_file_limit(volume),
                    );
                    while group.len() < member_limit {
                        let Some(next) = pending.front() else {
                            break;
                        };
                        if (!next.queue.independent && !experimental)
                            || next.request.expected_version.is_some()
                            || next.request.parent_path.as_slice() != b"/"
                            || !deferred_request_selected(volume, &next.request)
                            || bytes
                                .checked_add(next.request.expected_size)
                                .is_none_or(|total| total > byte_limit)
                            || self
                                .control
                                .catalog
                                .has_s3_upload_parents(&next.request)
                                .await
                                .unwrap_or(true)
                        {
                            break;
                        }
                        bytes += next.request.expected_size;
                        group.push(pending.pop_front().expect("front exists"));
                    }
                }
            }
            // Preserve the original aggregation of compatibility PUTs until
            // those types qualify for the deferred protocol. Do not consume a
            // deferred singleton as a member of an ordinary S4 group.
            let compatibility_group = |write: &QueuedWrite| {
                !deferred_single
                    || active.owner.as_ref().is_some_and(|owner| {
                        !crate::daemon::media_write::deferred_experiment_enabled(owner.volume)
                            && !deferred_write_selected(owner.volume, write)
                    })
            };
            if compatibility_group(&group[0]) && group[0].request.parent_path.as_slice() == b"/" {
                while pending.front().is_some_and(|write| {
                    write.request.parent_path.as_slice() == b"/" && compatibility_group(write)
                }) {
                    group.push(pending.pop_front().expect("front exists"));
                }
            }
            let next = if pending.is_empty() {
                rolling.as_deref_mut()
            } else {
                None
            };
            let result = Box::pin(self.write_group(active, permit, &mut group, next)).await;
            match result {
                Ok(versions) => {
                    #[cfg(feature = "fdb")]
                    let prior_request = group[0].request.clone();
                    for (write, version) in group.into_iter().zip(versions) {
                        let _ = write.reply.send(version);
                    }
                    #[cfg(feature = "fdb")]
                    if let Some(queue) = rolling.as_deref_mut() {
                        queue.replies_sent();
                    }
                    #[cfg(feature = "fdb")]
                    if deferred_single && cfg!(feature = "hardware-fault-tests") {
                        let continuation_budget = active.owner.as_ref().and_then(|owner| {
                            let session = active.deferred_session.as_ref()?;
                            if !crate::daemon::media_write::deferred_two_group_enabled(owner.volume)
                                || !session
                                    .matches_device(&active.device, active.claim.reservation())
                                || !active.device.supports_single_medium_mutation()
                            {
                                return None;
                            }
                            let prior = session.first_group_usage()?;
                            let (files, bytes) = deferred_group_budget(
                                true,
                                Some(prior),
                                0,
                                crate::daemon::media_write::deferred_group_file_limit(owner.volume),
                            );
                            (files != 0 && bytes != 0).then_some((owner.volume, files, bytes))
                        });
                        if pending.is_empty()
                            && let Some((volume, files, bytes)) = continuation_budget
                            && let Some(queue) = rolling.as_deref_mut()
                            && let Some(write) =
                                queue.take_ready_with_member_limit(&[], files, |request| {
                                    request.parent_path.as_slice() == b"/"
                                        && request.expected_version.is_none()
                                        && request.namespace == prior_request.namespace
                                        && request.pool_id == prior_request.pool_id
                                        && request.barcode == prior_request.barcode
                                        && request.library_serial == prior_request.library_serial
                                        && deferred_request_selected(volume, request)
                                        && request.expected_size <= bytes
                                })
                        {
                            pending.push_back(write);
                        }
                        let can_continue = continuation_budget.is_some_and(|(volume, _, bytes)| {
                            pending.front().is_some_and(|next| {
                                next.request.expected_version.is_none()
                                    && next.request.parent_path.as_slice() == b"/"
                                    && deferred_request_selected(volume, &next.request)
                                    && next.request.expected_size <= bytes
                            })
                        });
                        let can_continue = can_continue
                            && !self
                                .control
                                .catalog
                                .has_s3_upload_parents(
                                    &pending.front().expect("continuing request").request,
                                )
                                .await
                                .unwrap_or(true);
                        if !can_continue
                            && let Err(error) = Box::pin(self.checkpoint_pending_deferred_body(
                                active,
                                permit,
                                || true,
                            ))
                            .await
                        {
                            for write in pending {
                                let result = active.owner.as_ref().map_or_else(
                                    || ReadError::Busy("延迟索引等待恢复".into()),
                                    |owner| {
                                        self.defer_upload(&write.request, owner.volume, &write.body)
                                    },
                                );
                                let _ = write.reply.send(Err(result));
                            }
                            return Some(error.to_string());
                        }
                    }
                }
                Err(error) => {
                    for write in group {
                        let _ = write.reply.send(Err(error.clone()));
                    }
                    if let ReadError::Lost(reason) = &error {
                        for write in pending {
                            let result = active.owner.as_ref().map_or_else(
                                || ReadError::Busy("驱动器等待接管恢复".into()),
                                |owner| {
                                    self.defer_upload(&write.request, owner.volume, &write.body)
                                },
                            );
                            let _ = write.reply.send(Err(result));
                        }
                        return Some(reason.clone());
                    }
                    #[cfg(feature = "fdb")]
                    if continuing
                        && cfg!(feature = "hardware-fault-tests")
                        && let Err(error) =
                            Box::pin(self.checkpoint_pending_deferred_body(active, permit, || true))
                                .await
                    {
                        for write in pending {
                            let _ = write
                                .reply
                                .send(Err(ReadError::Busy("延迟索引等待恢复".into())));
                        }
                        return Some(error.to_string());
                    }
                }
            }
        }
        None
    }

    #[cfg(feature = "fdb")]
    pub(super) async fn checkpoint_ip_maintenance_if_due(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        force: bool,
        mut admit: impl FnMut() -> bool,
    ) -> Result<()> {
        let (Some(epoch), Some(owner)) = (active.writer, active.owner.clone()) else {
            return Ok(());
        };
        if (force || !cfg!(feature = "hardware-fault-tests"))
            && self
                .checkpoint_pending_deferred_body(active, permit, &mut admit)
                .await?
            && !force
        {
            // A completed body checkpoint is a separate admitted maintenance
            // turn. Recheck foreground work before planning periodic Full.
            return Ok(());
        }
        let control = &self.control;
        let key = active.claim.reservation();
        if !control
            .catalog
            .deferred_ip_maintenance_due_policy(
                &control.serial,
                control.route,
                epoch,
                owner.volume,
                key,
                force,
                !crate::daemon::media_write::deferred_dp_only_full_enabled(owner.volume),
            )
            .await
            .map_err(catalog)?
            || !admit()
        {
            return Ok(());
        }
        self.require_current_mount(active).await?;
        if active.writer != Some(epoch) || active.owner.as_ref() != Some(&owner) {
            return Err(unavailable("周期 IP 检查点原会话已改变"));
        }
        if !force && !admit() {
            return Ok(());
        }
        let _activity = permit.begin_device_activity(active.claim.round)?;
        let tracked = crate::daemon::executor::monitor::Tracked::new(
            &active.device,
            "deferred-ip-maintenance",
        );
        let checked = Guard::new_bracketed_read(&tracked, || {
            if tracked.write_fault().is_some() {
                return Err(unavailable("原索引写带命令失败，等待故障隔离与核验"));
            }
            futures_executor::block_on(control.catalog.require_volume_writer(
                &control.serial,
                control.route,
                epoch,
                owner.volume,
            ))
            .map_err(catalog)?;
            reservation::verify_holder_without_ua_retry(&active.device, key)
        });
        let started = std::time::Instant::now();
        let mut checked_pre_mount = false;
        let mut deferred_before_mount = false;
        let outcome = if !force {
            Box::pin(control.catalog.checkpoint_deferred_maintenance_with_policy(
                &control.serial,
                control.route,
                epoch,
                owner.volume,
                key,
                &checked,
                !crate::daemon::media_write::deferred_dp_only_full_enabled(owner.volume),
                || {
                    let admitted = admit();
                    if !checked_pre_mount {
                        // The first admission in an unsealed plan precedes
                        // the mount, so rejecting it preserves device proof.
                        deferred_before_mount = !admitted;
                        checked_pre_mount = true;
                    }
                    admitted
                },
            ))
            .await
        } else {
            Box::pin(
                control
                    .catalog
                    .checkpoint_deferred_ip_maintenance_with_admission(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                        key,
                        &checked,
                        admit,
                    ),
            )
            .await
        };
        if !deferred_before_mount {
            // Mount/preparation may have moved the tape or changed its mode.
            active.session = None;
            active.read_session = None;
            active.recalled_label = None;
        } else {
            log::debug!("卷 {} 周期检查点在挂载前让位于前台请求", owner.volume);
        }
        if let Some(error) = self.persist_write_fault(&owner, epoch, &tracked).await {
            return Err(error);
        }
        let outcome = outcome.map_err(|error| {
            if cfg!(feature = "hardware-fault-tests") || deferred_before_mount {
                error
            } else {
                TapeError::OwnershipLost {
                    device: owner.drive.clone(),
                    detail: format!("原周期索引维护需要恢复：{error}"),
                }
            }
        })?;
        if let Some(index) = outcome {
            checked.verify_proof()?;
            self.note_tape_io(&owner, permit, &tracked, Some(index))
                .await;
            log::info!(
                "周期 Full/IP 检查点结清 volume={} generation={} force={} elapsed_us={}",
                owner.volume,
                index.generation,
                force,
                started.elapsed().as_micros()
            );
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    async fn checkpoint_pending_deferred_body(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        mut admit: impl FnMut() -> bool,
    ) -> Result<bool> {
        if !admit() {
            return Ok(true);
        }
        let control = &self.control;
        let owner = active
            .owner
            .clone()
            .ok_or_else(|| unavailable("延迟索引缺少原已装卷"))?;
        let epoch = active
            .writer
            .ok_or_else(|| unavailable("延迟索引缺少当前 writer"))?;
        let key = active.claim.reservation();
        let Some(intent) = control
            .catalog
            .pending_deferred_body(&control.serial, control.route, epoch, owner.volume, key)
            .await
            .map_err(catalog)?
        else {
            active.pending_deferred_volume = None;
            return Ok(false);
        };
        self.require_current_mount(active).await?;
        if active.writer != Some(epoch) || active.owner.as_ref() != Some(&owner) {
            return Err(unavailable("延迟索引原会话已改变"));
        }
        if !admit() {
            return Ok(true);
        }
        let _activity = permit.begin_device_activity(active.claim.round)?;
        let tracked =
            crate::daemon::executor::monitor::Tracked::new(&active.device, "deferred-index");
        let checked = Guard::new_bracketed_read(&tracked, || {
            if tracked.write_fault().is_some() {
                return Err(unavailable("原索引写带命令失败，等待故障隔离与核验"));
            }
            futures_executor::block_on(control.catalog.require_volume_writer(
                &control.serial,
                control.route,
                epoch,
                owner.volume,
            ))
            .map_err(catalog)?;
            reservation::verify_holder_without_ua_retry(&active.device, key)
        });
        let started = std::time::Instant::now();
        let session = active
            .deferred_session
            .take()
            .filter(|session| session.matches_device(&checked, key));
        let continuous = session.is_some();
        active.session = None;
        active.read_session = None;
        let outcome = async {
            let settled = if let Some(session) = session {
                let usage = session.first_group_usage();
                let mut volume = session.resume(&checked, key)?;
                let Some((settled, witness)) = control
                    .catalog
                    .checkpoint_continuous_deferred_body_with_admission(
                        &intent,
                        control.route,
                        epoch,
                        key,
                        &mut volume,
                        crate::daemon::media_write::deferred_dp_only_full_enabled(owner.volume),
                        &mut admit,
                    )
                    .await?
                else {
                    active.deferred_session = volume.into_deferred_session().map(|mut session| {
                        if let Some((files, bytes)) = usage {
                            session.record_first_group_usage(files, bytes);
                        }
                        Box::new(session)
                    });
                    return Ok(None);
                };
                checked.verify_proof()?;
                active.session =
                    witness.and_then(|witness| volume.into_clean_deferred_session(witness));
                Some(settled)
            } else {
                control
                    .catalog
                    .checkpoint_published_deferred_body_with_admission(
                        &intent,
                        control.route,
                        epoch,
                        key,
                        &checked,
                        crate::daemon::media_write::deferred_dp_only_full_enabled(owner.volume),
                        &mut admit,
                    )
                    .await?
            };
            checked.verify_proof()?;
            Ok::<_, TapeError>(settled)
        }
        .await;
        if let Some(error) = self.persist_write_fault(&owner, epoch, &tracked).await {
            return Err(error);
        }
        let Some(settled) = outcome.map_err(|error| TapeError::OwnershipLost {
            device: owner.drive.clone(),
            detail: format!("原延迟索引维护需要恢复：{error}"),
        })?
        else {
            return Ok(true);
        };
        active.pending_deferred_volume = None;
        active.recalled_label = None;
        self.note_tape_io(&owner, permit, &tracked, Some(settled))
            .await;
        log::info!(
            "延迟索引后台结清 volume={} generation={} continuous={} elapsed_us={}",
            owner.volume,
            settled.generation,
            continuous,
            started.elapsed().as_micros()
        );
        Ok(true)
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
        if request
            .barcode
            .as_deref()
            .is_some_and(|requested| requested != barcode)
        {
            return Err(ReadError::Busy("上传原目标卷与已装卷不同".into()));
        }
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
        intent.barcode_constraint = request.barcode.clone();
        if intent.request() != *request {
            return Err(ReadError::Failed("上传原路径、目录或目标已改变".into()));
        }
        Ok(intent)
    }

    async fn write_group(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        writes: &mut Vec<QueuedWrite>,
        rolling: Option<&mut RollingWriteQueue<'_>>,
    ) -> std::result::Result<Vec<std::result::Result<u64, ReadError>>, ReadError> {
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let control = &self.control;
        // At the group boundary only. Blocking each later reservation would
        // abandon a partially appended batch when a drain arrives mid-group.
        control
            .catalog
            .drive_ha_admitting(&control.serial, control.route)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?;
        let owner = active
            .owner
            .as_ref()
            .ok_or_else(|| ReadError::Busy("写驱没有已装卷".into()))?;
        let epoch = active
            .writer
            .ok_or_else(|| ReadError::Busy("驱动器写入代次未确认".into()))?;
        let first = &writes[0].request;
        // Retained legacy replica identities may have no barcode constraint.
        let placement = if first.barcode.is_none() {
            Some(
                control
                    .catalog
                    .volume_placement(owner.volume)
                    .await
                    .map_err(catalog)
                    .map_err(lost)?
                    .ok_or_else(|| ReadError::Failed("原上传目标卷不存在".into()))?,
            )
        } else {
            None
        };
        let barcode = first
            .barcode
            .as_deref()
            .or_else(|| placement.as_ref().map(|p| p.barcode.as_str()))
            .ok_or_else(|| ReadError::Failed("上传未固定目标卷".into()))?
            .to_owned();
        let pool = first
            .pool_id
            .ok_or_else(|| ReadError::Failed("上传未指定目标池".into()))?;
        let _activity = permit
            .begin_device_activity(active.claim.round)
            .map_err(lost)?;
        let head = control
            .catalog
            .active_loaded_volume_head(&control.serial, &barcode, control.route, epoch)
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
        #[cfg(feature = "fdb")]
        let admitted_count = active
            .deferred_session
            .as_ref()
            .map_or(file_count, |session| session.staged_file_count());
        #[cfg(not(feature = "fdb"))]
        let admitted_count = file_count;
        let slots = policy.file_limit.saturating_sub(admitted_count);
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
                #[cfg(feature = "fdb")]
                if !cfg!(feature = "hardware-fault-tests")
                    && active.pending_deferred_volume == Some(owner.volume)
                {
                    let can_continue = active.deferred_session.as_ref().is_some_and(|session| {
                        session.first_group_pending()
                            && session.matches_device(&active.device, active.claim.reservation())
                            && session.first_group_usage().is_some_and(|prior| {
                                let (files, bytes) = deferred_group_budget(
                                    true,
                                    Some(prior),
                                    request.expected_size,
                                    crate::daemon::media_write::deferred_group_file_limit(
                                        owner.volume,
                                    ),
                                );
                                files > uploads.len()
                                    && prior.1 <= crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES
                                    && uploads
                                        .iter()
                                        .try_fold(
                                            request.expected_size,
                                            |total, upload: &ActiveMediaUpload| {
                                                total.checked_add(upload.intent.expected_size)
                                            },
                                        )
                                        .is_some_and(|total| total <= bytes)
                            })
                            && deferred_write_selected(owner.volume, write)
                    });
                    if !can_continue {
                        return Err(ReadError::Busy("卷原延迟正文组等待空闲索引检查点".into()));
                    }
                }
                #[cfg(feature = "fdb")]
                if !cfg!(feature = "hardware-fault-tests")
                    && !deferred_write_selected(owner.volume, write)
                    && control
                        .catalog
                        .deferred_ip_maintenance_due(
                            &control.serial,
                            control.route,
                            epoch,
                            owner.volume,
                            active.claim.reservation(),
                            true,
                        )
                        .await
                        .map_err(catalog)
                        .map_err(lost)?
                {
                    return Err(ReadError::Busy("卷原 IP 欠账等待必要介质收尾".into()));
                }
                if let Some(file) = write.body.file() {
                    crate::daemon::executor::writing::verify_spool(
                        file,
                        request,
                        control.storage.download_bytes,
                    )?;
                } else {
                    write
                        .body
                        .prime_direct()
                        .map_err(|error| ReadError::Failed(error.to_string()))?;
                }
                self.prepare_intent(epoch, request, &barcode, pool)
                    .await
                    .map(Ok)
            }
            .await;
            match prepared {
                Ok(Ok(intent)) => {
                    positions.push(index);
                    uploads.push(ActiveMediaUpload {
                        intent,
                        source: write.body.media_source(),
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
        let published = Box::pin(self.commit_group(
            active,
            permit,
            head,
            file_count,
            &uploads,
            &barcode,
            slots,
            writes,
            &mut positions,
            rolling,
        ))
        .await?;
        results.resize(
            writes.len(),
            Err(ReadError::Busy("原滚动上传未获发布结果".into())),
        );
        // The deferred publication transaction already returned the versions
        // in admission order, including rolling members. Replaying each one
        // here would revalidate the entire group once per member.
        if let Some(versions) = published {
            if versions.len() != positions.len() {
                return Err(ReadError::Lost("延迟正文组发布回执数量不符".into()));
            }
            for (index, version) in positions.into_iter().zip(versions) {
                results[index] = Ok(version);
            }
            return Ok(results);
        }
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
        permit: &Permission,
        head: ActiveLoadedVolumeHead,
        file_count: u64,
        uploads: &[ActiveMediaUpload],
        barcode: &str,
        slots: u64,
        writes: &mut Vec<QueuedWrite>,
        positions: &mut Vec<usize>,
        mut rolling: Option<&mut RollingWriteQueue<'_>>,
    ) -> std::result::Result<Option<Vec<u64>>, ReadError> {
        // Only a newly verified and published write may renew this label proof.
        active.recalled_label = None;
        let read_session = active.read_session.take();
        // Only a pre-admission interruption is eligible for the spool queue.
        // A potentially issued append must go through original-attempt recovery.
        let interrupted = std::cell::Cell::new(false);
        let mut before_admission = true;
        let lost = |error: TapeError| {
            interrupted.set(reservation::ownership_lost(&error));
            ReadError::Lost(error.to_string())
        };
        let catalog_guard = |error: CatalogError| {
            interrupted.set(matches!(error.domain(), CatalogError::OwnerFenced));
            ReadError::Lost(catalog(error).to_string())
        };
        let control = &self.control;
        let intents: Vec<_> = uploads.iter().map(|upload| upload.intent.clone()).collect();
        let epoch = intents[0].owner_epoch;
        let key = active.claim.reservation();
        let seen = std::cell::RefCell::new(vec![false; intents.len()]);
        let intents = std::cell::RefCell::new(intents);
        let fdb_checks = std::cell::Cell::new(0u64);
        let fdb_time = std::cell::Cell::new(std::time::Duration::ZERO);
        let pr_checks = std::cell::Cell::new(0u64);
        let pr_time = std::cell::Cell::new(std::time::Duration::ZERO);
        let fixed_body_task_fdb_checks = std::cell::Cell::new(0u64);
        let fixed_body_task_fdb_time = std::cell::Cell::new(std::time::Duration::ZERO);
        let started = std::time::Instant::now();
        let tracked = crate::daemon::executor::monitor::Tracked::new(&active.device, "write");
        #[cfg(feature = "fdb")]
        let deferred = {
            let mut selected = uploads.len() == 1
                || crate::daemon::media_write::deferred_experiment_enabled(head.volume_id)
                || positions
                    .iter()
                    .all(|&index| writes[index].queue.independent);
            for upload in uploads {
                if !deferred_request_selected(upload.intent.volume_id, &upload.intent.request())
                    || !crate::managed_catalog::BodyAppendAdmission::eligible_deferred(
                        &upload.intent,
                    )
                    || upload.intent.expected_size
                        > crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES
                {
                    selected = false;
                    break;
                }
            }
            selected
        };
        #[cfg(not(feature = "fdb"))]
        let deferred = false;
        let task_authority = || {
            if tracked.write_fault().is_some() {
                return Err(unavailable("原写带命令失败，等待故障隔离与核验"));
            }
            let begin = std::time::Instant::now();
            let observed = futures_executor::block_on(control.catalog.check_active_write_group(
                &control.serial,
                control.route,
                epoch,
                &intents.borrow(),
            ));
            fdb_checks.set(fdb_checks.get() + 1);
            fdb_time.set(fdb_time.get() + begin.elapsed());
            let observed = observed.map_err(catalog)?;
            observe_original_reservations(&mut seen.borrow_mut(), observed)
        };
        #[cfg(feature = "fdb")]
        let body_authority = || {
            let before_checks = fdb_checks.get();
            let before_time = fdb_time.get();
            let result = task_authority();
            fixed_body_task_fdb_checks
                .set(fixed_body_task_fdb_checks.get() + fdb_checks.get() - before_checks);
            fixed_body_task_fdb_time
                .set(fixed_body_task_fdb_time.get() + (fdb_time.get() - before_time));
            result
        };
        let authority = |strict_pr| {
            task_authority()?;
            let begin = std::time::Instant::now();
            let holder = if strict_pr {
                reservation::verify_holder_without_ua_retry(&active.device, key)
            } else {
                reservation::verify_holder(&active.device, key)
            };
            pr_checks.set(pr_checks.get() + 1);
            pr_time.set(pr_time.get() + begin.elapsed());
            holder
        };
        #[cfg(feature = "fdb")]
        let (pending_session, prior) = if let Some(session) = active.deferred_session.take() {
            if !deferred
                || !crate::daemon::media_write::deferred_two_group_enabled(head.volume_id)
                || !session.first_group_pending()
                || !session.matches_device(&tracked, key)
            {
                return Err(ReadError::Lost("下一延迟正文组的连续设备资格改变".into()));
            }
            let original = control
                .catalog
                .pending_deferred_body(&control.serial, control.route, epoch, head.volume_id, key)
                .await
                .map_err(catalog_guard)?
                .ok_or_else(|| ReadError::Lost("缺少原已发布延迟正文组".into()))?;
            let proof = control
                .catalog
                .published_deferred_group(&original, control.route, epoch, key)
                .await
                .map_err(catalog_guard)?;
            (Some(session), Some(proof))
        } else {
            (None, None)
        };
        #[cfg(feature = "fdb")]
        let continuation = pending_session.is_some();
        #[cfg(feature = "fdb")]
        let continuation_usage = pending_session
            .as_ref()
            .and_then(|session| session.first_group_usage());
        #[cfg(not(feature = "fdb"))]
        let continuation = false;
        let write_session = active.session.take().filter(|session| {
            #[cfg(feature = "fdb")]
            if session.is_clean_deferred() != deferred
                || (deferred && !session.matches_deferred_device(&tracked, key))
            {
                return false;
            }
            session.matches_device(&tracked, key)
                && ActiveIndexIdentity::from(session.committed_index_construct()) == head.index
        });
        let confirmed_eod = write_session
            .as_ref()
            .and_then(VolumeSession::confirmed_eod);
        let mut reused_label = false;
        let result = async {
            let label_proof = if let Some(session) = read_session
                .as_ref()
                .filter(|_| write_session.is_none() && !deferred)
            {
                let observer = Guard::new_bracketed_read(&tracked, || authority(true));
                let label = session
                    .label_for_append(&observer, control.route, key, head)
                    .map_err(lost)?;
                observer.verify_proof().map_err(lost)?;
                label.map(|label| (session, label.clone()))
            } else {
                None
            };
            reused_label = label_proof.is_some();
            let strict = deferred || reused_label || confirmed_eod.is_some();
            let write_authority = || authority(strict);
            let checked = if strict {
                Guard::new_bracketed_read(&tracked, write_authority)
            } else {
                Guard::new(&tracked, write_authority)
            };
            #[cfg(feature = "fdb")]
            let checked = if deferred {
                checked.with_fixed_body_authority(&body_authority)
            } else {
                checked
            };
            #[cfg(feature = "fdb")]
            let pending_volume = pending_session
                .map(|session| session.resume(&checked, key))
                .transpose()
                .map_err(lost)?;
            #[cfg(not(feature = "fdb"))]
            let pending_volume: Option<LtfsVolume<'_>> = None;
            let mut volume = if let Some(volume) = pending_volume {
                volume
            } else {
                match write_session {
                    #[cfg(feature = "fdb")]
                    Some(session) if deferred => {
                        session.resume_deferred(&checked, key).inspect(|_| {
                            log::info!(
                                "复用连续延迟索引卷会话 volume={} generation={}",
                                head.index.volume_uuid,
                                head.index.generation
                            );
                        })
                    }
                    Some(session) => {
                        if let Some(eod) = confirmed_eod {
                            control
                                .catalog
                                .verify_append_tail(
                                    &control.serial,
                                    control.route,
                                    epoch,
                                    head.index,
                                    eod,
                                )
                                .await
                                .map_err(catalog_guard)?;
                            session.resume_confirmed(&checked, key, eod).inspect(|_| {
                                log::info!(
                                    "追加已核对 FDB 与实际卷尾 volume={} generation={} eod={}",
                                    head.volume_id,
                                    head.index.generation,
                                    eod
                                );
                            })
                        } else {
                            session.resume(&checked, key)
                        }
                    }
                    None => (|| {
                        let Some((session, label)) = label_proof else {
                            return LtfsVolume::mount(&checked);
                        };
                        let volume = LtfsVolume::mount_after_verified_read(&checked, label)?;
                        if ActiveIndexIdentity::from(volume.committed_index_construct())
                            != head.index
                            || !session.append_medium_matches(&checked)?
                        {
                            return Err(TapeError::ReadIntegrity(
                                "首次追加的物理卷头或介质证据发生变化",
                            ));
                        }
                        checked.verify_proof()?;
                        log::info!(
                            "首次追加复用已核验读取标签 volume={} generation={}",
                            head.volume_id,
                            head.index.generation
                        );
                        Ok(volume)
                    })(),
                }
                .map_err(lost)?
            };
            if ActiveIndexIdentity::from(volume.committed_index_construct()) != head.index {
                return Err(ReadError::Lost("已装卷的物理索引与 FDB 不一致".into()));
            }
            volume.set_reservation_guard(Some(key));
            let tape = TapeDrive::new(&checked);
            let data = crate::daemon::executor::monitor::capacity(&checked, 1).map_err(lost)?;
            let index = crate::daemon::executor::monitor::capacity(&checked, 0).map_err(lost)?;
            let capacity = serde_json::json!({
                "maximum":data.maximum, "remaining":data.remaining,
                "index_capacity":{"maximum":index.maximum, "remaining":index.remaining}
            });
            let staged_count = if continuation {
                let mut count = 0u64;
                volume.staged_index().walk_files(|_, _| count += 1);
                count
            } else {
                file_count
            };
            let (_, remaining) = crate::daemon::scheduling::write_budget(
                &capacity,
                staged_count.saturating_add(uploads.len() as u64),
            )
            .ok_or_else(|| ReadError::Busy("目标写卷容量不可用".into()))?;
            if tape.write_protected().map_err(lost)? || (!continuation && !volume.writable()) {
                return Err(ReadError::Busy("目标卷只读".into()));
            }
            if !continuation {
                control
                    .catalog
                    .record_drive_write_space(
                        &control.serial,
                        control.route,
                        epoch,
                        head.index,
                        remaining,
                        match confirmed_eod {
                            Some(eod) => DriveAppendBoundary::Confirmed(eod),
                            None => DriveAppendBoundary::Mounted(volume.append_position()),
                        },
                    )
                    .await
                    .map_err(catalog_guard)?;
            }
            if remaining == 0
                || uploads
                    .iter()
                    .try_fold(0u64, |sum, upload| {
                        sum.checked_add(upload.intent.expected_size)
                    })
                    .is_none_or(|bytes| bytes > remaining)
            {
                #[cfg(feature = "fdb")]
                if let Some(prior) = prior.as_ref() {
                    // The actual closing-space witness is valid for this
                    // exact physical session. Persist only a conservative
                    // reduction; capacity recall can then select another
                    // eligible volume without releasing these original Qs.
                    checked.verify_proof().map_err(lost)?;
                    volume.next_deferred_body_start(prior).map_err(lost)?;
                    control
                        .catalog
                        .reduce_deferred_write_space(prior, control.route, epoch, remaining)
                        .await
                        .map_err(catalog_guard)?;
                }
                return Err(ReadError::Busy("目标卷剩余容量不足".into()));
            }
            before_admission = false;
            #[cfg(feature = "fdb")]
            if deferred && volume.block_size() as usize == crate::tape::commands::BATCH_RECORD_BYTES
            {
                let max_attributes = usize::try_from(control.storage.index_bytes)
                    .map_err(|error| ReadError::Failed(error.to_string()))?;
                let (member_limit, byte_limit) = deferred_group_budget(
                    crate::daemon::media_write::deferred_two_group_enabled(head.volume_id),
                    continuation_usage,
                    uploads[0].intent.expected_size,
                    crate::daemon::media_write::deferred_group_file_limit(head.volume_id),
                );
                let can_roll = rolling.is_some()
                    && writes[0].request.parent_path.as_slice() == b"/"
                    && writes.iter().all(|write| write.queue.independent);
                let mut next = |volume: &LtfsVolume<'_>,
                                batch: uuid::Uuid,
                                start: &crate::ltfs::volume::BodyBatchStart,
                                admissions: &[crate::managed_catalog::BodyAppendAdmission],
                                remaining_attributes: usize|
                 -> Result<
                    Option<crate::daemon::media_write::PreparedRollingUpload>,
                > {
                    let Some(queue) = rolling.as_deref_mut() else {
                        return Ok(None);
                    };
                    if admissions.len() as u64 >= slots || admissions.len() >= member_limit {
                        return Ok(None);
                    }
                    let bytes = intents
                        .borrow()
                        .iter()
                        .try_fold(0u64, |sum, intent| sum.checked_add(intent.expected_size))
                        .ok_or_else(|| unavailable("滚动正文组字节溢出"))?;
                    let Some((_, closing_remaining)) = crate::daemon::scheduling::write_budget(
                        &capacity,
                        staged_count
                            .saturating_add(admissions.len() as u64)
                            .saturating_add(1),
                    ) else {
                        return Ok(None);
                    };
                    let Some(write) = queue.take_ready_with_member_limit(
                        writes,
                        admissions[0].group_file_limit().min(member_limit),
                        |request| {
                            request.parent_path.as_slice() == b"/"
                                && request
                                    .barcode
                                    .as_deref()
                                    .is_none_or(|requested| requested == barcode)
                                && deferred_request_selected(head.volume_id, request)
                                && bytes
                                    .checked_add(request.expected_size)
                                    .is_some_and(|total| {
                                        total <= remaining.min(closing_remaining)
                                            && total <= byte_limit
                                    })
                        },
                    ) else {
                        return Ok(None);
                    };
                    // Admission may discover a dependency not represented
                    // in the local descriptor. Preserve its queue position.
                    match futures_executor::block_on(
                        control.catalog.has_s3_upload_parents(&write.request),
                    ) {
                        Ok(true) => {
                            queue.stop_at(write);
                            return Ok(None);
                        }
                        Ok(false) => {}
                        Err(error) => {
                            writes.push(write);
                            return Err(catalog(error));
                        }
                    }
                    let preparation = futures_executor::block_on(async {
                        if let Some(outcome) = control
                            .catalog
                            .active_upload_result(&write.request, control.route)
                            .await
                            .map_err(catalog)
                            .map_err(lost)?
                        {
                            return match outcome {
                                PublishOutcome::AlreadyApplied(version) => Ok(Err(version)),
                                _ => Err(ReadError::Failed(format!("原上传已结清：{outcome:?}"))),
                            };
                        }
                        if let Some(file) = write.body.file() {
                            crate::daemon::executor::writing::verify_spool(
                                file,
                                &write.request,
                                control.storage.download_bytes,
                            )?;
                        }
                        self.prepare_intent(epoch, &write.request, barcode, head.pool_id)
                            .await
                            .map(Ok)
                    });
                    let intent = match preparation {
                        Ok(Ok(intent)) => intent,
                        Ok(Err(version)) => {
                            let _ = write.reply.send(Ok(version));
                            return Ok(None);
                        }
                        Err(ReadError::Lost(reason)) => {
                            writes.push(write);
                            return Err(unavailable(reason));
                        }
                        Err(error) => {
                            let _ = write.reply.send(Err(error));
                            return Ok(None);
                        }
                    };
                    // The direct reader's synchronous prime may itself
                    // enter the futures executor. Do it outside catalog
                    // preparation and before any original media reservation.
                    if let Err(error) = write.body.prime_direct() {
                        let _ = write.reply.send(Err(ReadError::Failed(error.to_string())));
                        return Ok(None);
                    }
                    let upload = ActiveMediaUpload {
                        intent: intent.clone(),
                        source: write.body.media_source(),
                    };
                    let prepared = match futures_executor::block_on(
                        crate::daemon::media_write::prepare_rolling_upload(
                            &control.catalog,
                            volume,
                            control.route,
                            batch,
                            start,
                            admissions,
                            &upload,
                            remaining_attributes,
                        ),
                    ) {
                        Ok(prepared) => prepared,
                        Err(error) => {
                            let _ = write.reply.send(Err(ReadError::Failed(error.to_string())));
                            return Ok(None);
                        }
                    };
                    match futures_executor::block_on(
                        control
                            .catalog
                            .extend_active_deferred_group(admissions, &prepared.admission),
                    ) {
                        Ok(PublishOutcome::Registered) => {}
                        Ok(PublishOutcome::AlreadyApplied(version)) => {
                            let _ = write.reply.send(Ok(version));
                            return Ok(None);
                        }
                        Ok(outcome) => {
                            let error = if matches!(
                                outcome,
                                PublishOutcome::AdmissionLimited | PublishOutcome::BatchClaimed
                            ) {
                                ReadError::Busy(format!("滚动正文准入拒绝：{outcome:?}"))
                            } else {
                                ReadError::Failed(format!("滚动正文准入拒绝：{outcome:?}"))
                            };
                            let _ = write.reply.send(Err(error));
                            return Ok(None);
                        }
                        Err(error) => {
                            writes.push(write);
                            return Err(catalog(error));
                        }
                    }
                    let index = writes.len();
                    writes.push(write);
                    intents.borrow_mut().push(intent);
                    seen.borrow_mut().push(true);
                    positions.push(index);
                    log::info!(
                        "滚动正文加入原批次 volume={} files={}",
                        head.volume_id,
                        admissions.len() + 1
                    );
                    Ok(Some(prepared))
                };
                let (index, session, versions) =
                    Box::pin(crate::daemon::media_write::append_deferred_active_group(
                        &control.catalog,
                        volume,
                        control.route,
                        uploads,
                        max_attributes,
                        can_roll.then_some(
                            &mut next as &mut crate::daemon::media_write::RollingDeferredInput<'_>,
                        ),
                        prior.as_ref(),
                        || seen.borrow_mut().fill(true),
                    ))
                    .await
                    .map_err(|error| {
                        if matches!(error, TapeError::PoolBusy { .. })
                            && !seen.borrow().iter().any(|admitted| *admitted)
                        {
                            ReadError::Busy(error.to_string())
                        } else {
                            lost(error)
                        }
                    })?;
                if let Some(last_write) = tracked.last_write()
                    && let Some(queue) = rolling.as_deref_mut()
                {
                    let bytes = intents
                        .borrow()
                        .iter()
                        .fold(0u64, |sum, intent| sum.saturating_add(intent.expected_size));
                    let small_only = intents.borrow().iter().all(|intent| {
                        intent.expected_size <= super::super::executor::write_queue::SMALL
                    });
                    queue.body_completed(bytes, small_only, started, last_write);
                }
                active.deferred_session = session;
                active.pending_deferred_volume = Some(head.volume_id);
                return Ok((index, Some(versions)));
            }
            if uploads.iter().any(|upload| upload.source.is_direct())
                && (deferred
                    || uploads.len() != 1
                    || !crate::managed_catalog::BodyAppendAdmission::eligible(&uploads[0].intent)
                    || volume.block_size() as usize != crate::tape::commands::BATCH_RECORD_BYTES)
            {
                return Err(ReadError::Failed("直接上传不满足原正文准入条件".into()));
            }
            let committed = commit_active_drive_media_batch(
                &control.catalog,
                volume,
                uuid::Uuid::new_v4(),
                uploads,
                usize::try_from(control.storage.index_bytes)
                    .map_err(|error| ReadError::Failed(error.to_string()))?,
            )
            .await
            .map_err(lost)?;
            if reused_label || confirmed_eod.is_some() {
                checked.verify_proof().map_err(lost)?;
            }
            let committed = publish_active_drive_media_batch(&control.catalog, committed)
                .await
                .map_err(lost)?;
            let volume = committed.into_volume();
            let index = ActiveIndexIdentity::from(volume.committed_index_construct());
            let label = volume.label().clone();
            active.session = volume.into_session();
            let witness =
                super::super::media_read::MountedReadLabel::witnessed(label, &active.device);
            if active
                .session
                .as_ref()
                .is_some_and(|session| session.matches_device(&active.device, key))
            {
                active.recalled_label = witness;
            }
            Ok((index, None))
        }
        .await;
        let final_intents = intents.borrow();
        log::info!(
            "写入守护计时 device={} volume={} files={} bytes={} ok={} elapsed_us={} fdb_checks={} fdb_us={} pr_checks={} pr_us={} fixed_body_task_fdb_checks={} fixed_body_task_fdb_us={}",
            active.device.identity(),
            final_intents[0].volume_id,
            final_intents.len(),
            final_intents.iter().fold(0u64, |total, intent| total
                .saturating_add(intent.expected_size)),
            result.is_ok(),
            started.elapsed().as_micros(),
            fdb_checks.get(),
            fdb_time.get().as_micros(),
            pr_checks.get(),
            pr_time.get().as_micros(),
            fixed_body_task_fdb_checks.get(),
            fixed_body_task_fdb_time.get().as_micros(),
        );
        drop(final_intents);
        if before_admission && interrupted.get() && matches!(result, Err(ReadError::Lost(_))) {
            for upload in uploads.iter().filter(|upload| !upload.source.is_direct()) {
                let request = upload.intent.request();
                let operation = request.operation_id;
                match super::super::drive_upload_spool::defer_unadmitted(
                    &control.catalog,
                    control.route,
                    self.files.spool_dir(),
                    &request,
                    head.volume_id,
                )
                .await
                {
                    Ok(true) => {
                        log::info!("写带准入前失权，已保留原上传等待接管 operation={operation}")
                    }
                    Ok(false) => log::debug!("原上传等待物理尝试核验 operation={operation}"),
                    Err(error) => {
                        log::warn!("保存原上传等待记录失败 operation={operation}：{error}")
                    }
                }
            }
        }
        if let Some(owner) = &active.owner
            && let Some(error) = self.persist_write_fault(owner, epoch, &tracked).await
        {
            return Err(ReadError::Lost(error.to_string()));
        }
        // After a failed append under the reused label, no diagnostic CDB
        // may go around the guard that may have fenced the original medium.
        if !matches!(result, Err(ReadError::Lost(_)))
            && (!(reused_label || confirmed_eod.is_some()) || result.is_ok())
            && let Some(owner) = &active.owner
        {
            self.note_tape_io(
                owner,
                permit,
                &tracked,
                result.as_ref().ok().map(|(index, _)| *index),
            )
            .await;
        }
        result.map(|(_, versions)| versions)
    }
}

#[cfg(test)]
mod write_authority_tests {
    use super::observe_original_reservations;

    #[cfg(feature = "fdb")]
    #[test]
    fn deferred_actor_closes_first_group_and_respects_remaining_budget() {
        use crate::managed_catalog::{
            MAX_DEFERRED_GROUP_BYTES as BYTES, MAX_DEFERRED_GROUP_FILES as FILES,
        };
        assert_eq!(
            super::deferred_group_budget(false, None, 1, FILES),
            (FILES, BYTES)
        );
        assert_eq!(
            super::deferred_group_budget(false, None, BYTES + 524_288, FILES),
            (1, BYTES + 524_288)
        );
        assert_eq!(
            super::deferred_group_budget(true, None, BYTES + 524_288, FILES),
            (1, BYTES + 524_288)
        );
        assert_eq!(
            super::deferred_group_budget(true, None, 1, FILES),
            if cfg!(feature = "hardware-fault-tests") {
                (FILES / 2, BYTES / 2)
            } else {
                (FILES, BYTES)
            }
        );
        assert_eq!(
            super::deferred_group_budget(true, None, BYTES - 1, FILES),
            if cfg!(feature = "hardware-fault-tests") {
                (FILES / 2, BYTES - 1)
            } else {
                (FILES, BYTES)
            }
        );
        assert_eq!(
            super::deferred_group_budget(true, Some((FILES / 2, BYTES / 2)), 1, FILES),
            (FILES / 2, BYTES / 2)
        );
        assert_eq!(
            super::deferred_group_budget(true, Some((FILES, BYTES)), 1, FILES),
            (0, 0)
        );
    }

    #[test]
    fn acknowledged_original_reservation_must_exist_on_first_device_command() {
        assert!(observe_original_reservations(&mut [true, true], vec![true, false]).is_err());
        assert!(observe_original_reservations(&mut [true], vec![]).is_err());
        let mut seen = [false, false];
        observe_original_reservations(&mut seen, vec![true, true]).unwrap();
        assert_eq!(seen, [true, true]);
        assert!(observe_original_reservations(&mut seen, vec![false, true]).is_err());
    }
}
