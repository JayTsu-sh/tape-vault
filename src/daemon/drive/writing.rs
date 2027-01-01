//! Reuses the Active media commit protocol under the exact loaded drive owner.
use super::*;
use crate::daemon::executor::{
    operation_guard::Guard,
    write_queue::{QueuedWrite, RollingWriteQueue, WriteBody},
};
use crate::daemon::media_write::{ActiveMediaUpload, reconcile_active_media_on_takeover};
use crate::ltfs::volume::LtfsVolume;
use crate::managed_catalog::{
    ActiveFileIntent, ActiveFileRequest, ActiveIndexIdentity, ActiveLoadedVolumeHead,
    ActiveUploadSpec, CatalogError, DriveAppendBoundary, PublishOutcome,
};
use std::collections::VecDeque;

pub(super) fn deferred_request_selected(request: &ActiveFileRequest) -> bool {
    request.expected_size <= crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES
        && matches!(
            request.expected_digest,
            crate::managed_catalog::ContentDigest::Sha256(_)
        )
}

fn deferred_write_selected(write: &QueuedWrite) -> bool {
    deferred_request_selected(&write.request)
}

#[cfg(feature = "fdb")]
fn deferred_group_budget(
    prior: Option<(usize, u64)>,
    first_bytes: u64,
    format_files: usize,
) -> (usize, u64) {
    use crate::managed_catalog::{MAX_DEFERRED_GROUP_BYTES, MAX_DEFERRED_GROUP_FILES};
    if prior.is_none() && first_bytes > MAX_DEFERRED_GROUP_BYTES {
        return (1, first_bytes);
    }
    if let Some((files, bytes)) = prior {
        return (
            MAX_DEFERRED_GROUP_FILES
                .saturating_sub(files)
                .min(format_files),
            MAX_DEFERRED_GROUP_BYTES.saturating_sub(bytes),
        );
    }
    (
        format_files.min(MAX_DEFERRED_GROUP_FILES),
        MAX_DEFERRED_GROUP_BYTES,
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

#[cfg(feature = "fdb")]
enum BodyCheckpointTurn {
    NoBody,
    Yielded,
    Settled(Option<Box<CompletedCheckpointBoundary>>),
}

/// A one-shot observation from the successful forced physical checkpoint in
/// this drive turn. It is never retained across a later I/O or a restart.
#[cfg(feature = "fdb")]
struct CompletedCheckpointBoundary {
    unload_end: Option<crate::ltfs::volume::VerifiedUnloadEnd>,
    index: ActiveIndexIdentity,
    claim: DeviceClaim,
    writer: u64,
    session: u64,
    medium: Option<[u8; 32]>,
    execution: (u64, usize),
    lane: uuid::Uuid,
}

#[cfg(feature = "fdb")]
impl CompletedCheckpointBoundary {
    fn capture(active: &ActiveDrive, index: ActiveIndexIdentity, writer: u64) -> Option<Self> {
        if index.incremental || !active.device.commands_confirmed() {
            return None;
        }
        Some(Self {
            unload_end: None,
            index,
            claim: active.claim,
            writer,
            session: active.device.session_epoch()?,
            medium: crate::scsi::transport::shared_medium_evidence(&active.device).ok()?,
            execution: active.device.execution_guard()?,
            lane: active.device.guarded_handle_id()?,
        })
    }

    // The strict checkpoint lane has been released before the catalog's
    // final debt query. Losing it here must never turn a verified end into
    // an absent one and authorize a new positioning attempt.
    fn require_continuity(
        active: &ActiveDrive,
        index: ActiveIndexIdentity,
        writer: u64,
        resolved: bool,
    ) -> Result<Self> {
        if !resolved {
            return Err(unavailable("归槽检查点命令结果未确认"));
        }
        Self::capture(active, index, writer)
            .ok_or_else(|| unavailable("归槽检查点交接期间设备连续性已失效"))
    }

    fn matches(&self, active: &ActiveDrive, writer: u64, volume: uuid::Uuid, session: u64) -> bool {
        self.writer == writer
            && self.index.volume_uuid == volume
            && active.writer == Some(writer)
            && active.claim == self.claim
            && active
                .owner
                .as_ref()
                .is_some_and(|owner| owner.claim == self.claim && owner.volume == volume)
            && active.device.commands_confirmed()
            && active.device.session_epoch() == Some(session)
            && active.device.medium_change_token() == self.medium
            && active.device.execution_guard() == Some(self.execution)
            && active.device.guarded_handle_id() == Some(self.lane)
    }
}

impl Worker {
    #[cfg(feature = "fdb")]
    pub(super) async fn clear_paged_route(&self, active: &mut ActiveDrive) -> Result<()> {
        if active.paged_route_advertised {
            let (Some(epoch), Some(owner)) = (active.writer, active.owner.as_ref()) else {
                return Err(unavailable("分页路由缺少原执行权"));
            };
            self.control
                .catalog
                .clear_qualified_paged_route(
                    &self.control.serial,
                    self.control.route,
                    epoch,
                    owner.volume,
                )
                .await
                .map_err(catalog)?;
            active.paged_route_advertised = false;
        }
        Ok(())
    }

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
            #[cfg(feature = "fdb")]
            control
                .catalog
                .clear_qualified_paged_route(&control.serial, control.route, epoch, owner.volume)
                .await
                .map_err(catalog)?;
            let _activity = permission.begin_device_activity(active.claim.round)?;
            #[cfg(feature = "fdb")]
            let (deferred, shared, standalone_shared) =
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
                    crate::daemon::media_write::WriterBodyRecovery::Ordinary => (None, None, None),
                    crate::daemon::media_write::WriterBodyRecovery::Deferred(intent) => {
                        (Some(intent), None, None)
                    }
                    crate::daemon::media_write::WriterBodyRecovery::Shared(index) => {
                        (None, Some(index), None)
                    }
                    crate::daemon::media_write::WriterBodyRecovery::StandaloneShared(pending) => {
                        (None, None, Some(pending))
                    }
                };
            #[cfg(feature = "fdb")]
            let ip_maintenance = deferred.is_none()
                && shared.is_none()
                && standalone_shared.is_none()
                && control
                    .catalog
                    .writer_ip_recovery_ready(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                        active.claim.reservation(),
                    )
                    .await
                    .map_err(catalog)?;
            #[cfg(feature = "fdb")]
            let clean_dp_only_restart = capture.is_some() && ip_maintenance;
            #[cfg(feature = "fdb")]
            let strict = deferred.is_some()
                || ip_maintenance
                || shared.is_some()
                || standalone_shared.is_some();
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
                if ip_maintenance {
                    futures_executor::block_on(control.catalog.require_maintenance_writer(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                        active.claim.reservation(),
                    ))
                    .map_err(catalog)?;
                } else {
                    futures_executor::block_on(control.catalog.require_volume_writer(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                    ))
                    .map_err(catalog)?;
                }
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
            #[cfg(feature = "fdb")]
            let mut range_resume = None;
            let result = async {
                #[cfg(feature = "fdb")]
                if let Some(pending) = standalone_shared {
                    if pending.mixed {
                        Box::pin(control.catalog.recover_original_mixed_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            active.claim.reservation(),
                            &checked,
                        ))
                        .await?;
                        Box::pin(control.catalog.checkpoint_original_mixed_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            active.claim.reservation(),
                            &checked,
                            true,
                            &mut || true,
                        ))
                        .await?
                        .ok_or_else(|| unavailable("混合共享原检查点仍待结清"))?;
                    } else {
                        Box::pin(control.catalog.recover_original_standalone_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            active.claim.reservation(),
                            &checked,
                        ))
                        .await?;
                        Box::pin(control.catalog.checkpoint_original_standalone_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            active.claim.reservation(),
                            &checked,
                            true,
                            || true,
                        ))
                        .await?
                        .ok_or_else(|| unavailable("独立共享原检查点仍待结清"))?;
                    }
                    checked.verify_proof()?;
                    let mut volume = LtfsVolume::mount(&checked)?;
                    volume.set_reservation_guard(Some(active.claim.reservation()));
                    return Ok(volume.into_session());
                }
                #[cfg(feature = "fdb")]
                if let Some(intent) = deferred {
                    if let Some(predecessor) = active.range_predecessor {
                        let proof = Guard::new_bracketed_read(&checked, || {
                            futures_executor::block_on(control.catalog.require_range_probe_writer(
                                &intent,
                                control.route,
                                epoch,
                                active.claim.reservation(),
                                predecessor,
                            ))
                            .map_err(catalog)
                        });
                        range_resume = control
                            .catalog
                            .recover_range_prefix(
                                &intent,
                                control.route,
                                epoch,
                                owner,
                                predecessor,
                                &proof,
                            )
                            .await?;
                        if range_resume.is_some() {
                            checked.verify_proof()?;
                            return Ok(None);
                        }
                    }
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
            #[cfg(feature = "fdb")]
            {
                active.range_resume = range_resume;
            }
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    pub(super) async fn resume_original_range(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        target: &crate::managed_catalog::RangeResumeTarget,
        body: WriteBody,
    ) -> std::result::Result<u64, ReadError> {
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let control = &self.control;
        let _activity = permit
            .begin_device_activity(active.claim.round)
            .map_err(lost)?;
        let crate::daemon::media_write::UploadSource::Direct(source) = body.media_source() else {
            return Err(ReadError::Failed("续传需要原区间直写流".into()));
        };
        let source = source
            .open()
            .map_err(|error| ReadError::Lost(error.to_string()))?;
        control
            .catalog
            .claim_range_resume(control.route, target)
            .await
            .map_err(catalog)
            .map_err(lost)?;
        let key = active.claim.reservation();
        let tracked =
            crate::daemon::executor::monitor::Tracked::new(&active.device, "resume-range");
        let checked = Guard::new_bracketed_read(&tracked, || {
            if tracked.write_fault().is_some() {
                return Err(unavailable("原区间续传故障等待核验"));
            }
            futures_executor::block_on(control.catalog.require_range_resume_writer(
                control.route,
                target,
                true,
            ))
            .map_err(catalog)?;
            futures_executor::block_on(control.catalog.require_volume_writer(
                &control.serial,
                control.route,
                target.epoch,
                target.owner.volume,
            ))
            .map_err(catalog)?;
            reservation::verify_holder_without_ua_retry(&active.device, key)
        });
        let result = control
            .catalog
            .append_range_resume(control.route, target, &checked, source)
            .await;
        if let Some(error) = self
            .persist_write_fault(&target.owner, target.epoch, &tracked)
            .await
        {
            return Err(lost(error));
        }
        result.map_err(lost)
    }

    #[cfg(feature = "fdb")]
    pub(super) async fn finish_original_range_recovery(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        target: &crate::managed_catalog::RangeResumeTarget,
    ) -> Result<()> {
        let control = &self.control;
        let _activity = permit.begin_device_activity(active.claim.round)?;
        let key = active.claim.reservation();
        let tracked =
            crate::daemon::executor::monitor::Tracked::new(&active.device, "settle-resumed-range");
        let checked = Guard::new_bracketed_read(&tracked, || {
            if tracked.write_fault().is_some() {
                return Err(unavailable("原区间恢复索引命令失败"));
            }
            futures_executor::block_on(control.catalog.require_volume_writer(
                &control.serial,
                control.route,
                target.epoch,
                target.owner.volume,
            ))
            .map_err(catalog)?;
            reservation::verify_holder_without_ua_retry(&active.device, key)
        });
        let result = async {
            let intent = control
                .catalog
                .pending_deferred_body(
                    &control.serial,
                    control.route,
                    target.epoch,
                    target.owner.volume,
                    key,
                )
                .await
                .map_err(catalog)?
                .ok_or_else(|| unavailable("续传原正文欠账缺失"))?;
            let settled = control
                .catalog
                .checkpoint_published_deferred_body(
                    &intent,
                    control.route,
                    target.epoch,
                    key,
                    &checked,
                )
                .await?;
            let mut volume = LtfsVolume::mount(&checked)?;
            volume.set_reservation_guard(Some(key));
            let append = volume.body_append_start()?;
            if ActiveIndexIdentity::from(append.index) != settled {
                return Err(unavailable("原区间恢复检查点与当前卷不同"));
            }
            checked.verify_proof()?;
            control
                .catalog
                .confirm_recovered_writer(
                    &control.serial,
                    control.route,
                    target.epoch,
                    settled,
                    append.block,
                )
                .await
                .map_err(catalog)?;
            Ok::<_, TapeError>(volume.into_session())
        }
        .await;
        if let Some(error) = self
            .persist_write_fault(&target.owner, target.epoch, &tracked)
            .await
        {
            return Err(error);
        }
        active.session = result?;
        active.range_resume = None;
        active.range_predecessor = None;
        active.pending_deferred_volume = None;
        Ok(())
    }

    pub(super) async fn verify_writer_boundary(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        epoch: u64,
        id: uuid::Uuid,
        purpose: super::mount::ReturnPurpose,
    ) -> Result<super::mount::UnloadSource> {
        #[cfg(feature = "fdb")]
        let ordinary_home = !matches!(purpose, super::mount::ReturnPurpose::Other);
        #[cfg(feature = "fdb")]
        let boundary = Box::pin(self.checkpoint_ip_maintenance_boundary(
            active,
            permit,
            true,
            || true,
            purpose,
        ))
        .await?;
        #[cfg(feature = "fdb")]
        let boundary = match boundary {
            Some(proof) if proof.matches(active, epoch, id, proof.session) => Some(proof),
            Some(proof) if ordinary_home && proof.unload_end.is_some() => {
                return Err(unavailable("原归槽检查点的设备连续性已失效"));
            }
            _ => None,
        };
        #[cfg(not(feature = "fdb"))]
        let _ = (permit, purpose);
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
            #[cfg(feature = "fdb")]
            if let Some(proof) = boundary {
                // Keep exclusion across the actual EOD check and the FDB
                // preflight. A sibling dispatcher or a changed path cannot
                // use the completed checkpoint's previous observation.
                let _lane = active.device.pin_guarded_lane(Some(proof.lane))?;
                let checked = Guard::new_bracketed_read(&tracked, || {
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
                    reservation::verify_holder_without_ua_retry(&active.device, key)
                });
                checked.verify_proof()?;
                if !proof.matches(active, epoch, id, proof.session) {
                    return Err(unavailable("归槽前原检查点执行通道已改变"));
                }
                let (session, eod) =
                    if let Some(end) = proof.unload_end.as_ref().filter(|_| ordinary_home) {
                        // The current physical partition and the retained DP
                        // append boundary can differ. Never reseek on mismatch.
                        end.confirm_unload_position(&checked, key)?
                    } else {
                        let drive = TapeDrive::new(&checked);
                        drive.deferred_locate(1, None)?;
                        let session = proof
                            .session
                            .checked_add(1)
                            .ok_or_else(|| unavailable("归槽前设备会话代次溢出"))?;
                        let eod = drive.read_known_position()?.block_number;
                        drive.deferred_position(1, eod)?;
                        (session, eod)
                    };
                control
                    .catalog
                    .verify_settled_writer_boundary(
                        &control.serial,
                        control.route,
                        epoch,
                        proof.index,
                        eod,
                    )
                    .await
                    .map_err(catalog)?;
                checked.verify_proof()?;
                if !checked.commands_resolved() || !proof.matches(active, epoch, id, session) {
                    return Err(unavailable("归槽前原检查点边界核验期间设备状态改变"));
                }
                return Ok(super::mount::UnloadSource {
                    index: proof.index,
                    writer_dp_eod: Some(eod),
                    needs_settled_scope: false,
                    end: proof.unload_end.and_then(|proof| proof.into_dispatch()),
                });
            }
            let checked = Guard::new_bracketed_read(&tracked, || {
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
                reservation::verify_holder_without_ua_retry(&active.device, key)
            });
            let index = control
                .catalog
                .observed_active_volume_index(&control.serial, id)
                .await
                .map_err(catalog)?;
            #[cfg(feature = "fdb")]
            if ordinary_home && checked.supports_single_medium_mutation() {
                let (end, eod) = crate::ltfs::volume::UnloadDispatchProof::verify_dual_read(
                    &checked,
                    key,
                    |label| {
                        let eod = self.verify_unload_indexes(&checked, index, label)?;
                        checked.verify_proof()?;
                        Ok(eod)
                    },
                )?;
                return Ok(super::mount::UnloadSource {
                    index,
                    writer_dp_eod: Some(eod),
                    needs_settled_scope: false,
                    end: Some(end),
                });
            }
            let eod = self.verify_unload_pair(&checked, index)?;
            checked.verify_proof()?;
            Ok::<_, TapeError>(super::mount::UnloadSource::checked(index, Some(eod)))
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
        #[cfg(feature = "fdb")]
        {
            let owner = owner.clone();
            self.refresh_write_qualification(active, &owner, epoch, None)
                .await
                .map_err(|error| ReadError::Lost(error.to_string()))?;
        }
        active.writer = Some(epoch);
        Ok(epoch)
    }

    pub(super) fn defer_upload(
        &self,
        _request: &ActiveFileRequest,
        _volume: uuid::Uuid,
        _body: &WriteBody,
    ) -> ReadError {
        ReadError::Busy("未进入写带批次，请按原请求重新提交正文".into())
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
        let owner = active
            .owner
            .as_ref()
            .expect("matched deferred upload volume");
        let mut admission = super::super::executor::DeviceActivityAdmission::begin(control, owner)
            .await
            .map_err(|error| ReadError::Busy(error.to_string()))?;
        admission.set_commands_confirmed(false);
        let result = async {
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
        .await;
        admission.set_commands_confirmed(active.device.commands_confirmed());
        result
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
            let mut group = vec![first];
            let next = if pending.is_empty() {
                rolling.as_deref_mut()
            } else {
                None
            };
            let result = Box::pin(self.write_group(active, permit, &mut group, next)).await;
            match result {
                Ok(versions) => {
                    for (write, version) in group.into_iter().zip(versions) {
                        let _ = write.reply.send(version);
                    }
                    #[cfg(feature = "fdb")]
                    if let Some(queue) = rolling.as_deref_mut() {
                        queue.replies_sent();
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
        admit: impl FnMut() -> bool,
    ) -> Result<()> {
        self.checkpoint_ip_maintenance_boundary(
            active,
            permit,
            force,
            admit,
            super::mount::ReturnPurpose::Other,
        )
        .await
        .map(|_| ())
    }

    #[cfg(feature = "fdb")]
    async fn checkpoint_ip_maintenance_boundary(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        force: bool,
        mut admit: impl FnMut() -> bool,
        purpose: super::mount::ReturnPurpose,
    ) -> Result<Option<CompletedCheckpointBoundary>> {
        let (Some(epoch), Some(owner)) = (active.writer, active.owner.clone()) else {
            return Ok(None);
        };
        let control = &self.control;
        let key = active.claim.reservation();
        let ordinary_home = !matches!(purpose, super::mount::ReturnPurpose::Other);
        let scoped = match purpose {
            super::mount::ReturnPurpose::Home(operation) => {
                Some(control.catalog.for_home_checkpoint(&owner, operation))
            }
            _ => None,
        };
        let checkpoints = scoped.as_ref().unwrap_or(&control.catalog);
        let planned = if ordinary_home && force {
            use crate::managed_catalog::WriterReturnPlan;
            let plan = checkpoints
                .writer_return_plan(&control.serial, control.route, epoch, owner.volume, key)
                .await
                .map_err(catalog)?;
            match plan {
                WriterReturnPlan::Body(body) => Some(*body),
                WriterReturnPlan::VerifyMedia | WriterReturnPlan::Settled => {
                    active.pending_deferred_volume = None;
                    active.checkpoint_read_session = None;
                    // The caller still performs the writer's physical preflight.
                    return Ok(None);
                }
                WriterReturnPlan::FinishIncremental
                | WriterReturnPlan::IpOnly
                | WriterReturnPlan::ResumeMaintenance => {
                    Some(crate::managed_catalog::PendingWriterBody::Ordinary)
                }
            }
        } else {
            None
        };
        let already_due = planned.as_ref().is_some_and(|body| {
            matches!(body, crate::managed_catalog::PendingWriterBody::Ordinary)
        });
        // A mandatory refresh can also start with DP only. The caller's
        // purpose, not the index type, determines whether yielding is safe.
        let completed = match self
            .checkpoint_pending_with_plan(active, permit, &mut admit, checkpoints, planned)
            .await?
        {
            BodyCheckpointTurn::Yielded if force => {
                return Err(TapeError::MaintenanceBusy {
                    library: control.serial.clone(),
                });
            }
            BodyCheckpointTurn::Yielded => return Ok(None),
            BodyCheckpointTurn::Settled(_) if !force => return Ok(None),
            BodyCheckpointTurn::Settled(proof) => proof,
            BodyCheckpointTurn::NoBody => None,
        };
        // After completing the original body, re-read its actual new DP head.
        // The executor independently revalidates the plan before sealing.
        let due = already_due
            || control
                .catalog
                .deferred_ip_maintenance_due_policy(
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                    key,
                    force,
                    false,
                )
                .await
                .map_err(catalog)?;
        if let Some(proof) = completed {
            if due || !admit() || !proof.matches(active, epoch, owner.volume, proof.session) {
                return Err(unavailable("联合归槽结清后原物理边界已改变"));
            }
            return Ok(Some(*proof));
        }
        if !due || !admit() {
            return Ok(None);
        }
        let mut admission = if force {
            None
        } else {
            let mut admission =
                super::super::executor::DeviceActivityAdmission::begin(control, &owner)
                    .await
                    .map_err(catalog)?;
            admission.set_commands_confirmed(false);
            Some(admission)
        };
        let result = async {
            self.require_current_mount(active).await?;
            if active.writer != Some(epoch) || active.owner.as_ref() != Some(&owner) {
                return Err(unavailable("周期 IP 检查点原会话已改变"));
            }
            if !force && !admit() {
                return Ok(None);
            }
            let _activity = permit.begin_device_activity(active.claim.round)?;
            let tracked = crate::daemon::executor::monitor::Tracked::new(
                &active.device,
                "deferred-ip-maintenance",
            );
            let check_writer = || {
                if tracked.write_fault().is_some() {
                    return Err(unavailable("原索引写带命令失败，等待故障隔离与核验"));
                }
                futures_executor::block_on(control.catalog.require_maintenance_writer(
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                    key,
                ))
                .map_err(catalog)
            };
            let checked = Guard::new_bracketed_read(&tracked, || {
                check_writer()?;
                reservation::verify_holder_without_ua_retry(&active.device, key)
            })
            .with_checkpoint_holder(key, &check_writer);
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
                    false,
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
                .map(|done| done.map(|index| (index, None)))
            } else {
                let writer = if ordinary_home && active.device.checking_sg_home() {
                    active.session.take().map(Box::new)
                } else {
                    None
                };
                Box::pin(checkpoints.checkpoint_ip_for_unload_in_session(
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                    key,
                    &checked,
                    ordinary_home,
                    writer,
                    admit,
                ))
                .await
                .map(|done| done.map(|completion| (completion.index, completion.unload_end)))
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
                if deferred_before_mount || matches!(error, TapeError::MaintenanceBusy { .. }) {
                    error
                } else {
                    TapeError::OwnershipLost {
                        device: owner.drive.clone(),
                        detail: format!("原周期索引维护需要恢复：{error}"),
                    }
                }
            })?;
            let mut boundary = None;
            if let Some((index, unload_end)) = outcome {
                checked.verify_proof()?;
                if force && ordinary_home && unload_end.is_some() {
                    #[cfg(test)]
                    if let Some(interrupt) = active.before_unload_capture.take() {
                        interrupt();
                    }
                    let mut proof = CompletedCheckpointBoundary::require_continuity(
                        active,
                        index,
                        epoch,
                        checked.commands_resolved(),
                    )?;
                    proof.unload_end = unload_end;
                    boundary = Some(proof);
                } else if force && checked.commands_resolved() {
                    boundary = CompletedCheckpointBoundary::capture(active, index, epoch);
                }
                self.note_checked_checkpoint(&owner, permit, &active.device, &tracked, index)
                    .await;
                log::info!(
                    "周期 Full/IP 检查点结清 volume={} generation={} force={} elapsed_us={}",
                    owner.volume,
                    index.generation,
                    force,
                    started.elapsed().as_micros()
                );
            }
            Ok(boundary)
        }
        .await;
        if let Some(admission) = &mut admission {
            admission.set_commands_confirmed(active.device.commands_confirmed());
        }
        result
    }

    #[cfg(feature = "fdb")]
    #[cfg(test)]
    async fn checkpoint_pending_deferred_body(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        admit: impl FnMut() -> bool,
    ) -> Result<bool> {
        self.checkpoint_pending_with_plan(active, permit, admit, &self.control.catalog, None)
            .await
            .map(|turn| !matches!(turn, BodyCheckpointTurn::NoBody))
    }

    #[cfg(feature = "fdb")]
    async fn checkpoint_pending_with_plan(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        mut admit: impl FnMut() -> bool,
        checkpoints: &crate::managed_catalog::ManagedCatalog,
        planned: Option<crate::managed_catalog::PendingWriterBody>,
    ) -> Result<BodyCheckpointTurn> {
        if !admit() {
            return Ok(BodyCheckpointTurn::Yielded);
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
        // Only ordinary, forced home returns supply the catalog plan.
        // Existing seals retain their original scope in every executor.
        let force_ip = planned.is_some();
        let body = match planned {
            Some(body) => body,
            None => control
                .catalog
                .pending_writer_body(&control.serial, control.route, epoch, owner.volume, key)
                .await
                .map_err(catalog)?,
        };
        let (intent, shared) = match body {
            crate::managed_catalog::PendingWriterBody::Ordinary => {
                active.pending_deferred_volume = None;
                active.checkpoint_read_session = None;
                return Ok(BodyCheckpointTurn::NoBody);
            }
            crate::managed_catalog::PendingWriterBody::Deferred(intent) => (Some(intent), None),
            crate::managed_catalog::PendingWriterBody::DeferredShared(pending)
                if pending.phase
                    != crate::managed_catalog::shared_records::SharedBodyPhase::Reserved =>
            {
                (None, Some(pending))
            }
            _ => return Err(unavailable("共享原预约等待专用恢复")),
        };
        let mut admission = super::super::executor::DeviceActivityAdmission::begin(control, &owner)
            .await
            .map_err(catalog)?;
        admission.set_commands_confirmed(false);
        let result = async {
            let mount = self.require_current_mount(active).await?;
            if active.writer != Some(epoch) || active.owner.as_ref() != Some(&owner) {
                return Err(unavailable("延迟索引原会话已改变"));
            }
            if !admit() {
                return Ok(BodyCheckpointTurn::Yielded);
            }
            self.clear_paged_route(active).await?;
            let _activity = permit.begin_device_activity(active.claim.round)?;
            let tracked =
                crate::daemon::executor::monitor::Tracked::new(&active.device, "deferred-index");
            let check_writer = || {
                if tracked.write_fault().is_some() {
                    return Err(unavailable("原索引写带命令失败，等待故障隔离与核验"));
                }
                futures_executor::block_on(control.catalog.require_volume_writer(
                    &control.serial,
                    control.route,
                    epoch,
                    owner.volume,
                ))
                .map_err(catalog)
            };
            let checked = Guard::new_bracketed_read(&tracked, || {
                check_writer()?;
                reservation::verify_holder_without_ua_retry(&active.device, key)
            })
            .with_checkpoint_holder(key, &check_writer);
            let started = std::time::Instant::now();
            let session = active
                .deferred_session
                .take()
                .filter(|session| session.matches_device(&checked, key));
            let read_checkpoint = active.checkpoint_read_session.take();
            let can_resume_writes = session.is_some();
            let mut continuous_candidate = false;
            active.session = None;
            active.read_session = None;
            active.recalled_label = None;
            let mut paged = crate::ltfs::volume::PagedCheckpointSession::default();
            let outcome = async {
                let session = if session.is_some() || shared.is_some() {
                    session
                } else if let Some(read_checkpoint) = read_checkpoint {
                    read_checkpoint.restore(&checked, key)?
                } else {
                    None
                };
                continuous_candidate = session.is_some();
                let session = match session {
                    Some(session) if session.is_paged() => {
                        // A GET can restore an equally hot checkpoint session. It
                        // cannot transfer the original writer's unload boundary.
                        paged.original_home_writer =
                            can_resume_writes && force_ip && active.device.checking_sg_home();
                        paged.pending = Some(session);
                        None
                    }
                    session => session,
                };
                if let Some(pending) = shared {
                    if session.is_some() {
                        return Err(unavailable("独立共享原组不能继续普通延迟会话"));
                    }
                    if pending.mixed {
                        Box::pin(control.catalog.recover_original_mixed_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            key,
                            &checked,
                        ))
                        .await?;
                        let settled = Box::pin(checkpoints.checkpoint_original_mixed_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            key,
                            &checked,
                            force_ip,
                            &mut admit,
                        ))
                        .await?;
                        checked.verify_proof()?;
                        return Ok(settled);
                    }
                    Box::pin(control.catalog.recover_original_standalone_shared_group(
                        pending.namespace,
                        owner.volume,
                        pending.group,
                        control.route,
                        epoch,
                        key,
                        &checked,
                    ))
                    .await?;
                    let settled =
                        Box::pin(checkpoints.checkpoint_original_standalone_shared_group(
                            pending.namespace,
                            owner.volume,
                            pending.group,
                            control.route,
                            epoch,
                            key,
                            &checked,
                            force_ip,
                            &mut admit,
                        ))
                        .await?;
                    checked.verify_proof()?;
                    return Ok(settled);
                }
                let intent = intent
                    .as_ref()
                    .ok_or_else(|| unavailable("延迟正文原预约不存在"))?;
                let settled = if let Some(session) = session {
                    let usage = session.first_group_usage();
                    let mut volume = session.resume(&checked, key)?;
                    let Some((settled, witness)) = checkpoints
                        .checkpoint_continuous_deferred_body_with_admission(
                            intent,
                            control.route,
                            epoch,
                            key,
                            &mut volume,
                            if force_ip {
                                crate::managed_catalog::DeferredCheckpointGoal::Unload
                            } else {
                                crate::managed_catalog::DeferredCheckpointGoal::Periodic {
                                    dp_only: true,
                                }
                            },
                            &mut admit,
                        )
                        .await?
                    else {
                        active.deferred_session =
                            volume.into_deferred_session().map(|mut session| {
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
                    let settled = checkpoints
                        .checkpoint_published_deferred_body_with_session(
                            intent,
                            control.route,
                            epoch,
                            key,
                            &checked,
                            !force_ip,
                            &mut paged,
                            &mut admit,
                        )
                        .await?;
                    // A reanchored GET proves only this checkpoint. On yield
                    // only the original write session may restore a PUT route.
                    if settled.is_none() && can_resume_writes {
                        active.deferred_session = paged.pending.take();
                    }
                    settled
                };
                checked.verify_proof()?;
                Ok::<_, TapeError>(settled)
            }
            .await;
            if let Some(error) = self.persist_write_fault(&owner, epoch, &tracked).await {
                return Err(error);
            }
            let Some(settled) = outcome.map_err(|error| match error {
                // A sealed DP-only checkpoint can finish here before its
                // mandatory IP follow-up loses the seal transaction race.
                TapeError::MaintenanceBusy { .. } => error,
                _ => TapeError::OwnershipLost {
                    device: owner.drive.clone(),
                    detail: format!("原延迟索引维护需要恢复：{error}"),
                },
            })?
            else {
                // Maintenance yielded before sealing. Restore the original
                // routing hint only if its retained physical session still
                // proves the current paged frontier and execution authority.
                if permit.allows(active.claim.round, Phase::Serving)
                    && active.writer == Some(epoch)
                    && active.owner.as_ref() == Some(&owner)
                    && active.paged_continuation_qualified
                    && let Some(original) = intent.as_ref()
                    && let Some(witness) = active
                        .deferred_session
                        .as_ref()
                        .and_then(|session| session.paged_route_witness(&active.device, key))
                {
                    if let Some(scope) = &mut active.write_qualification {
                        scope.advance_known_group(&active.device);
                    }
                    active.paged_route_advertised = true;
                    if let Err(error) = control
                        .catalog
                        .qualify_paged_route(
                            control.route,
                            original,
                            key,
                            &witness,
                            active.shared_records_qualified,
                        )
                        .await
                    {
                        log::debug!(
                            "延期索引后的分页写驱路由未确认 {}: {error}",
                            active.device.identity()
                        );
                    }
                }
                return Ok(BodyCheckpointTurn::Yielded);
            };
            active.pending_deferred_volume = None;
            if let Some(proof) = paged.read_label
                && checked.commands_resolved()
                && active.device.commands_confirmed()
            {
                active.recalled_label =
                    Some(super::super::media_read::MountedReadLabel::Checkpoint {
                        proof,
                        mount,
                        owner: owner.clone(),
                        writer: epoch,
                        route: control.route,
                    });
            }
            self.note_checked_checkpoint(&owner, permit, &active.device, &tracked, settled)
                .await;
            log::info!(
                "延迟索引后台结清 volume={} generation={} continuous_candidate={} elapsed_us={}",
                owner.volume,
                settled.generation,
                continuous_candidate,
                started.elapsed().as_micros()
            );
            let proof = if let Some(end) = paged.unload_end {
                if !force_ip || !active.device.checking_sg_home() {
                    return Err(unavailable("联合归槽缺少受保护的原 SG 归槽任务"));
                }
                #[cfg(test)]
                if let Some(interrupt) = active.before_unload_capture.take() {
                    interrupt();
                }
                let mut proof = CompletedCheckpointBoundary::require_continuity(
                    active,
                    settled,
                    epoch,
                    checked.commands_resolved(),
                )?;
                proof.unload_end = Some(end);
                Some(Box::new(proof))
            } else {
                None
            };
            Ok(BodyCheckpointTurn::Settled(proof))
        }
        .await;
        admission.set_commands_confirmed(active.device.commands_confirmed());
        result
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
        #[cfg(feature = "fdb")]
        let mut rolling = rolling;
        #[cfg(feature = "fdb")]
        {
            active.checkpoint_read_session = None;
        }
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let control = &self.control;
        #[cfg(feature = "fdb")]
        if !active.validate_write_qualification() {
            self.clear_paged_route(active).await.map_err(lost)?;
            // A known idle/read transition ends the previous physical write
            // witness. Requalify only at the next fresh group boundary, never
            // by repositioning an unindexed retained session.
            if active.pending_deferred_volume.is_none()
                && let Some((owner, epoch)) = active.owner.clone().zip(active.writer)
            {
                self.require_current_mount(active).await.map_err(lost)?;
                let _activity = permit
                    .begin_device_activity(active.claim.round)
                    .map_err(lost)?;
                reservation::verify_holder_without_ua_retry(
                    &active.device,
                    active.claim.reservation(),
                )
                .map_err(lost)?;
                self.refresh_write_qualification(active, &owner, epoch, None)
                    .await
                    .map_err(lost)?;
            }
        }
        #[cfg(feature = "fdb")]
        if active.paged_route_advertised
            && active.deferred_session.as_ref().is_none_or(|session| {
                session
                    .paged_route_witness(&active.device, active.claim.reservation())
                    .is_none()
            })
        {
            self.clear_paged_route(active).await.map_err(lost)?;
        }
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
        let (head, file_limit, file_count) = control
            .catalog
            .loaded_write_group_inputs(
                &control.serial,
                &barcode,
                control.route,
                epoch,
                owner.volume,
                pool,
            )
            .await
            .map_err(catalog)
            .map_err(lost)?
            .ok_or_else(|| ReadError::Busy("写驱目标卷或写入池当前不可追加".into()))?;
        #[cfg(feature = "fdb")]
        let admitted_count = active
            .deferred_session
            .as_ref()
            .map_or(file_count, |session| session.staged_file_count());
        #[cfg(not(feature = "fdb"))]
        let admitted_count = file_count;
        let slots = file_limit.saturating_sub(admitted_count);
        #[cfg(feature = "fdb")]
        let mut paged_selected = false;
        // Legacy explicit preconstructed cohorts are used by the fault and
        // recovery fixtures only. The production actor selects one leader.
        #[cfg(all(feature = "fdb", test))]
        if rolling.is_none()
            && writes.len()
                == crate::managed_catalog::DeferredManifestFormat::PagedRegistration
                    .group_file_limit()
        {
            paged_selected = true;
        }
        #[cfg(feature = "fdb")]
        if active.paged_continuation_qualified
            && (active.pending_deferred_volume.is_none()
                || active.deferred_session.as_ref().is_some_and(|session| {
                    session.paged_next_ready()
                        && session.matches_device(&active.device, active.claim.reservation())
                }))
            && let Some(queue) = rolling.as_deref_mut()
        {
            let eligible = |request: &ActiveFileRequest| {
                request
                    .barcode
                    .as_deref()
                    .is_none_or(|requested| requested == barcode)
                    && deferred_request_selected(request)
            };
            if let Some(requests) = queue.preview_ready_paged(writes, slots, eligible) {
                // Validate the complete candidate's original metadata budget
                // before taking any of its ready followers.
                let captured = control
                    .catalog
                    .capture_paged_upload_metadata(control.route, &requests)
                    .await
                    .map_err(catalog)
                    .map_err(lost)?;
                let max = usize::try_from(control.storage.index_bytes).unwrap_or(usize::MAX);
                let mut remaining = max;
                let count = captured
                    .iter()
                    .take_while(|source| {
                        let size = match &source.attributes {
                            Some(attributes) => {
                                match serde_json::to_vec(&(&attributes.meta, &attributes.xattrs)) {
                                    Ok(bytes) => bytes.len(),
                                    Err(_) => return false,
                                }
                            }
                            None => 0,
                        };
                        let Some(next) = remaining.checked_sub(size) else {
                            return false;
                        };
                        remaining = next;
                        true
                    })
                    .count();
                if count > 0 {
                    paged_selected =
                        queue.take_ready_paged(writes, slots, &requests[..count], eligible);
                }
            }
        }
        #[cfg(feature = "fdb")]
        let shared_grant = if active.shared_records_qualified {
            let budget = match active.deferred_session.as_ref() {
                None if active.pending_deferred_volume.is_none() => Some((slots, u64::MAX)),
                Some(session)
                    if active.pending_deferred_volume == Some(owner.volume)
                        && active.paged_continuation_qualified
                        && session.paged_next_ready()
                        && session.matches_device(&active.device, active.claim.reservation()) =>
                {
                    Some((
                        slots.min(crate::managed_catalog::MAX_DEFERRED_GROUP_FILES as u64),
                        crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES,
                    ))
                }
                Some(session)
                    if active.pending_deferred_volume == Some(owner.volume)
                        && session.mixed_tail_ready()
                        && session.matches_device(&active.device, active.claim.reservation()) =>
                {
                    session.first_group_usage().map(|(files, bytes)| {
                        (
                            slots.min(
                                crate::managed_catalog::MAX_DEFERRED_GROUP_FILES
                                    .saturating_sub(files) as u64,
                            ),
                            crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES.saturating_sub(bytes),
                        )
                    })
                }
                _ => None,
            };
            let allow_short_singleton = active.paged_continuation_qualified
                && (active.pending_deferred_volume.is_none()
                    || active
                        .deferred_session
                        .as_ref()
                        .is_some_and(|session| session.is_paged()));
            budget.and_then(|(files, bytes)| {
                rolling.as_deref_mut().and_then(|queue| {
                    queue.take_ready_shared(
                        writes,
                        files,
                        bytes,
                        allow_short_singleton,
                        |request| {
                            request
                                .barcode
                                .as_deref()
                                .is_none_or(|requested| requested == barcode)
                                && deferred_request_selected(request)
                        },
                    )
                })
            })
        } else {
            None
        };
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
                if active.pending_deferred_volume == Some(owner.volume) {
                    let can_continue = active.deferred_session.as_ref().is_some_and(|session| {
                        session.first_group_pending()
                            && session.matches_device(&active.device, active.claim.reservation())
                            && (if session.is_paged() {
                                active.paged_continuation_qualified
                                    && session.paged_next_ready()
                                    && request.expected_size > 0
                                    && (shared_grant.is_some()
                                        || ((paged_selected || (rolling.is_none() && uploads.is_empty()))
                                            && crate::daemon::media_write::paged_fixed_request_selected(request)))
                                    && write.body.media_source().is_direct()
                            } else {
                                session.first_group_usage().is_some_and(|prior| {
                                    let (files, bytes) = deferred_group_budget(
                                        Some(prior),
                                        request.expected_size,
                                        crate::daemon::media_write::DEFERRED_GROUP_FILE_LIMIT,
                                    );
                                    files > uploads.len()
                                        && prior.1
                                            <= crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES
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
                            })
                            && deferred_write_selected(write)
                    });
                    if !can_continue {
                        return Err(ReadError::Busy("卷原延迟正文组等待空闲索引检查点".into()));
                    }
                }
                if !deferred_write_selected(write) {
                    return Err(ReadError::Failed(
                        "原上传缺少有效 SHA-256 或超过正文布局范围".into(),
                    ));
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
            #[cfg(feature = "fdb")]
            shared_grant,
            #[cfg(feature = "fdb")]
            paged_selected,
        ))
        .await?;
        results.resize(
            writes.len(),
            Err(ReadError::Busy("原滚动上传未获发布结果".into())),
        );
        // The deferred publication transaction already returned the versions
        // in admission order, including rolling members. Replaying each one
        // here would revalidate the entire group once per member.
        if published.len() != positions.len() {
            return Err(ReadError::Lost("延迟正文组发布回执数量不符".into()));
        }
        for (index, version) in positions.into_iter().zip(published) {
            results[index] = Ok(version);
        }
        Ok(results)
    }

    #[cfg(not(feature = "fdb"))]
    async fn commit_group(
        &self,
        _active: &mut ActiveDrive,
        _permit: &Permission,
        _head: ActiveLoadedVolumeHead,
        _file_count: u64,
        _uploads: &[ActiveMediaUpload],
        _barcode: &str,
        _slots: u64,
        _writes: &mut Vec<QueuedWrite>,
        _positions: &mut Vec<usize>,
        _rolling: Option<&mut RollingWriteQueue<'_>>,
    ) -> std::result::Result<Vec<u64>, ReadError> {
        Err(ReadError::Failed("受管上传需要 FDB 支持".into()))
    }

    #[cfg(feature = "fdb")]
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
        shared_grant: Option<super::super::executor::write_queue::SharedInputGrant>,
        paged_selected: bool,
    ) -> std::result::Result<Vec<u64>, ReadError> {
        // Preserve the exact published advisory until the reservation atomically
        // replaces it with the exact open group. The old proof cannot match
        // any changed head. No authority is conferred by either hint.
        let queue_shared = (active.paged_continuation_qualified
            && (paged_selected
                || (active.shared_records_qualified
                    && shared_grant.is_some()
                    && active.pending_deferred_volume.is_none()
                    && active.deferred_session.is_none())
                || active.deferred_session.as_ref().is_some_and(|session| {
                    session.paged_next_ready()
                        && session.matches_device(&active.device, active.claim.reservation())
                })))
        .then_some(active.shared_records_qualified);
        if queue_shared.is_some() {
            // Ensure even an unknown reserve result is covered by local cleanup.
            active.paged_route_advertised = true;
        } else {
            self.clear_paged_route(active)
                .await
                .map_err(|error| ReadError::Lost(error.to_string()))?;
        }
        // Only a newly verified and published write may renew this label proof.
        active.recalled_label = None;
        active.read_session = None;
        // Only a pre-admission interruption is eligible for the spool queue.
        // A potentially issued append must go through original-attempt recovery.
        let lost = |error: TapeError| ReadError::Lost(error.to_string());
        let catalog_guard = |error: CatalogError| ReadError::Lost(catalog(error).to_string());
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
        if (uploads.len() > 1
            && !positions
                .iter()
                .all(|&index| writes[index].queue.independent))
            || uploads.iter().any(|upload| {
                !crate::managed_catalog::BodyAppendAdmission::eligible_deferred(&upload.intent)
            })
        {
            return Err(ReadError::Failed("原上传不满足延迟正文准入".into()));
        }
        let task_authority = || {
            if tracked.write_fault().is_some() {
                return Err(unavailable("原写带命令失败，等待故障隔离与核验"));
            }
            let begin = std::time::Instant::now();
            // The synchronous WRITE guard runs inside the actor's Tokio
            // poll. A cooperative yield in this FDB future cannot replenish
            // its budget until that poll returns, which would deadlock the
            // body and its bounded producer. Only this blocking boundary is
            // unconstrained; the group's async admission still yields normally.
            let observed = futures_executor::block_on(tokio::task::unconstrained(
                control.catalog.check_active_write_group(
                    &control.serial,
                    control.route,
                    epoch,
                    &intents.borrow(),
                ),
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
            if !session.first_group_pending() || !session.matches_device(&tracked, key) {
                return Err(ReadError::Lost("下一延迟正文组的连续设备资格改变".into()));
            }
            let original = control
                .catalog
                .pending_deferred_body(&control.serial, control.route, epoch, head.volume_id, key)
                .await
                .map_err(catalog_guard)?
                .ok_or_else(|| ReadError::Lost("缺少原已发布延迟正文组".into()))?;
            let proof = if session.is_paged() {
                Box::pin(control.catalog.published_paged_deferred_group(
                    &original,
                    control.route,
                    epoch,
                    key,
                ))
                .await
            } else {
                control
                    .catalog
                    .published_deferred_group(&original, control.route, epoch, key)
                    .await
            }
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
            .filter(|session| !session.is_paged())
            .and_then(|session| session.first_group_usage());
        #[cfg(not(feature = "fdb"))]
        let continuation = false;
        let write_session = active.session.take().filter(|session| {
            #[cfg(feature = "fdb")]
            if !session.is_clean_deferred() || !session.matches_deferred_device(&tracked, key) {
                return false;
            }
            session.matches_device(&tracked, key)
                && ActiveIndexIdentity::from(session.committed_index_construct()) == head.index
        });
        let confirmed_eod = write_session
            .as_ref()
            .and_then(VolumeSession::confirmed_eod);
        let result = async {
            let checked = Guard::new_bracketed_read(&tracked, || authority(true))
                .with_fixed_body_authority(&body_authority);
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
                    Some(session) => session.resume_deferred(&checked, key).inspect(|_| {
                        log::info!(
                            "复用连续延迟索引卷会话 volume={} generation={}",
                            head.index.volume_uuid,
                            head.index.generation
                        );
                    }),
                    None => {
                        if let Some(scope) = active
                            .write_qualification
                            .as_mut()
                            .filter(|s| s.initial_available())
                        {
                            let owner = active
                                .owner
                                .as_ref()
                                .ok_or_else(|| ReadError::Lost("首次追加缺少已装卷".into()))?;
                            let mount = control
                                .catalog
                                .current_recall_mount(&control.serial, control.route, owner)
                                .await
                                .map_err(catalog_guard)?;
                            let _pin = active
                                .device
                                .pin_guarded_lane(active.device.guarded_handle_id())
                                .map_err(lost)?;
                            let label = scope
                                .take_mount_label(&active.device, owner, epoch, mount)
                                .map_err(lost)?;
                            LtfsVolume::mount_after_verified_read(&checked, label)
                        } else {
                            LtfsVolume::mount(&checked)
                        }
                    }
                }
                .map_err(lost)?
            };
            if ActiveIndexIdentity::from(volume.committed_index_construct()) != head.index {
                return Err(ReadError::Lost("已装卷的物理索引与 FDB 不一致".into()));
            }
            #[cfg(feature = "fdb")]
            if active
                .write_qualification
                .as_ref()
                .and_then(|scope| scope.record.as_ref())
                .is_some_and(|record| !record.matches_label(volume.label()))
            {
                return Err(ReadError::Lost("实际 LTFS 格式与物理写入资格不一致".into()));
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
            let mixed_prior = prior
                .as_ref()
                .filter(|prior| !prior.is_paged() && prior.group_count() == 1);
            let paged_prior = prior
                .as_ref()
                .filter(|prior| prior.is_paged() && active.paged_continuation_qualified);
            if let Some(grant) = shared_grant
                && (!continuation || mixed_prior.is_some() || paged_prior.is_some())
                && uploads.len() == writes.len()
                && (uploads.len() >= 2
                    || paged_prior.is_some()
                    || (!continuation && active.paged_continuation_qualified))
                && volume
                    .require_deferred_shared_execution_capability()
                    .is_ok()
            {
                use crate::managed_catalog::shared_records::{SharedRecordPlan, SharedTail};
                // The selector saw a complete ready prefix. Recheck logical
                // parent dependencies before consuming any single-use source.
                let mut independent_parent = true;
                for upload in uploads {
                    let request = upload.intent.request();
                    if control
                        .catalog
                        .has_s3_upload_parents(&request)
                        .await
                        .map_err(catalog_guard)?
                    {
                        // Implicit parent creation uses the ordinary path
                        // before opening any single-use source.
                        independent_parent = false;
                    }
                    control
                        .catalog
                        .check_active_upload_intent_gate(control.route, &upload.intent)
                        .await
                        .map_err(catalog_guard)?;
                }
                if independent_parent {
                    let mut count = 0u64;
                    volume.index().walk_files(|_, _| count += 1);
                    if count != file_count {
                        return Err(ReadError::Lost("共享正文原卷目录数量不同".into()));
                    }
                    let issue_guard;
                    let (start, _first_lane) = if let Some(prior) = mixed_prior.or(paged_prior) {
                        issue_guard = volume.deferred_shared_issue_guard().map_err(lost)?;
                        (volume.next_deferred_body_start(prior).map_err(lost)?, None)
                    } else {
                        let (start, lane) = volume.first_deferred_body_start().map_err(lost)?;
                        issue_guard = volume.deferred_shared_issue_guard().map_err(lost)?;
                        (start, Some(lane))
                    };
                    let original = intents.borrow().clone();
                    if let Ok(plan) = SharedRecordPlan::new(
                        control.route,
                        uuid::Uuid::new_v4(),
                        &start,
                        &original,
                        SharedTail::Short,
                    ) && let Some(metadata) = match if let Some(prior) = mixed_prior {
                        Box::pin(control.catalog.prepare_mixed_shared_metadata(prior, &plan)).await
                    } else {
                        control.catalog.prepare_shared_metadata(&plan).await
                    } {
                        Ok(metadata) => Some(metadata),
                        Err(CatalogError::Invalid(_)) => None,
                        Err(CatalogError::PoolBusy) if mixed_prior.is_some() => None,
                        Err(error) => return Err(catalog_guard(error)),
                    } {
                        if mixed_prior.is_some() {
                            issue_guard.check().map_err(lost)?;
                        }
                        // Grant and plan are fixed before opening any input.
                        // A failure after consumption is an unissued client
                        // retry, never a fallback that reuses the same body.
                        let mut packed = grant
                            .pack(
                                plan,
                                positions.iter().map(|&position| &writes[position].body),
                            )
                            .map_err(|error| ReadError::Failed(error.to_string()))?;
                        packed
                            .packed
                            .bind_metadata(metadata)
                            .map_err(catalog_guard)?;
                        if let Some(prior) = paged_prior {
                            Box::pin(
                                control
                                    .catalog
                                    .reserve_paged_shared_records_queueable_with_guard(
                                        &volume,
                                        prior,
                                        &packed.packed,
                                        &issue_guard,
                                        queue_shared == Some(true),
                                    ),
                            )
                            .await
                            .map_err(lost)?;
                        } else if let Some(prior) = mixed_prior {
                            Box::pin(control.catalog.reserve_mixed_shared_records_with_guard(
                                &volume,
                                prior,
                                &packed.packed,
                                &issue_guard,
                            ))
                            .await
                            .map_err(lost)?;
                        } else if active.paged_continuation_qualified {
                            control
                                .catalog
                                .reserve_first_paged_shared_records_with_guard(
                                    &mut volume,
                                    &packed.packed,
                                    &issue_guard,
                                    queue_shared == Some(true),
                                )
                                .await
                                .map_err(lost)?;
                        } else {
                            control
                                .catalog
                                .reserve_deferred_shared_records_with_guard(
                                    &mut volume,
                                    &packed.packed,
                                    &issue_guard,
                                )
                                .await
                                .map_err(lost)?;
                        }
                        seen.borrow_mut().fill(true);
                        #[cfg(test)]
                        let reads_before = tracked.fixture_read_count();
                        let outcomes = if let Some(prior) = paged_prior {
                            Box::pin(control.catalog.append_publish_paged_shared_group_on_lane(
                                &mut volume,
                                prior,
                                &packed.packed,
                                &issue_guard,
                            ))
                            .await
                            .map_err(lost)?
                        } else if let Some(prior) = mixed_prior {
                            Box::pin(control.catalog.append_publish_mixed_shared_group_on_lane(
                                &mut volume,
                                prior,
                                &packed.packed,
                                &issue_guard,
                            ))
                            .await
                            .map_err(lost)?
                        } else {
                            control
                                .catalog
                                .append_publish_deferred_shared_group_on_lane(
                                    &mut volume,
                                    &packed.packed,
                                    &issue_guard,
                                )
                                .await
                                .map_err(lost)?
                        };
                        #[cfg(test)]
                        assert_eq!(
                            tracked.fixture_read_count(),
                            reads_before,
                            "qualified shared lane reused the verified physical baseline"
                        );
                        let versions = outcomes
                            .into_iter()
                            .map(|outcome| match outcome {
                                PublishOutcome::Applied(version)
                                | PublishOutcome::AlreadyApplied(version) => Ok(version),
                                _ => Err(ReadError::Lost(format!(
                                    "共享正文原发布回执无效：{outcome:?}"
                                ))),
                            })
                            .collect::<std::result::Result<Vec<_>, _>>()?;
                        if versions.len() != uploads.len() {
                            return Err(ReadError::Lost("共享正文原发布回执数量不同".into()));
                        }
                        // A paged shared first group retains the same exact
                        // physical witness as a subsequent heterogeneous group.
                        active.pending_deferred_volume = Some(head.volume_id);
                        active.deferred_session = if paged_prior.is_some()
                            || (!continuation && active.paged_continuation_qualified)
                        {
                            volume.into_deferred_session().map(|mut session| {
                                session.mark_paged();
                                Box::new(session)
                            })
                        } else {
                            None
                        };
                        return Ok((head.index, versions));
                    }
                    // A plan that cannot encode the bounded original metadata
                    // has not consumed any input: ordinary handling is safe.
                }
            }
            {
                let max_attributes = usize::try_from(control.storage.index_bytes)
                    .map_err(|error| ReadError::Failed(error.to_string()))?;
                let (member_limit, byte_limit) = deferred_group_budget(
                    continuation_usage,
                    uploads[0].intent.expected_size,
                    crate::daemon::media_write::DEFERRED_GROUP_FILE_LIMIT,
                );
                let can_roll = rolling.is_some()
                    && !paged_selected
                    && !prior.as_ref().is_some_and(|proof| proof.is_paged())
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
                                && deferred_request_selected(request)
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
                        paged_selected,
                        queue_shared,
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
                active.deferred_session = session
                    .filter(|session| !session.is_paged() || active.paged_continuation_qualified);
                active.pending_deferred_volume = Some(head.volume_id);
                Ok((index, versions))
            }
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
        let route_original = (result.is_ok() && active.paged_continuation_qualified)
            .then(|| final_intents[0].clone());
        drop(final_intents);
        if let Some(owner) = &active.owner
            && let Some(error) = self.persist_write_fault(owner, epoch, &tracked).await
        {
            return Err(ReadError::Lost(error.to_string()));
        }
        // After a failed append under the reused label, no diagnostic CDB
        // may go around the guard that may have fenced the original medium.
        if !matches!(result, Err(ReadError::Lost(_)))
            && let Some(owner) = &active.owner
        {
            self.note_tape_io(
                owner,
                permit,
                &active.device,
                &tracked,
                result.as_ref().ok().map(|(index, _)| *index),
            )
            .await;
        }
        if result.is_ok() {
            // The monitoring PR read may observe UNIT ATTENTION after the
            // durable PUT. Advance only with the exact retained body witness;
            // an arbitrary newer local epoch is not physical continuity.
            if let Some(scope) = &mut active.write_qualification
                && (active
                    .deferred_session
                    .as_ref()
                    .is_some_and(|session| session.matches_device(&active.device, key))
                    || active
                        .session
                        .as_ref()
                        .is_some_and(|session| session.matches_device(&active.device, key)))
            {
                scope.advance_known_group(&active.device);
            }
        } else if active.write_qualification.is_some() {
            active.write_qualification = None;
            active.paged_continuation_qualified = false;
            active.shared_records_qualified = false;
        }
        if result.is_err()
            && active.paged_route_advertised
            && let Err(error) = self.clear_paged_route(active).await
        {
            log::debug!(
                "写入失败后的分页路由撤销未确认 {}: {error}",
                active.device.identity()
            );
        }
        if permit.allows(active.claim.round, Phase::Serving)
            && let Some(original) = route_original
            && let Some(witness) = active
                .deferred_session
                .as_ref()
                .and_then(|session| session.paged_route_witness(&active.device, key))
        {
            // Even an uncertain routing-hint transaction is cleared before the
            // next session mutation. Original PUT success is already durable.
            active.paged_route_advertised = true;
            if let Err(error) = control
                .catalog
                .qualify_paged_route(
                    control.route,
                    &original,
                    key,
                    &witness,
                    active.shared_records_qualified,
                )
                .await
            {
                log::debug!("分页写驱路由未确认 {}: {error}", active.device.identity());
            }
        }
        result.map(|(_, versions)| versions)
    }
}

#[cfg(all(test, feature = "fdb"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AfterDp {
    Current,
    Sibling,
    VcrChanged,
    UnitAttention(u32),
    LegacyPr,
    UnknownPr,
    Reset,
}

/// Exercise the real guarded worker entry with a predeclared bound cohort.
/// The test does not enlarge the ordinary rolling queue or select a live drive.
#[cfg(all(test, feature = "fdb"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadHopFixture {
    AfterDp(AfterDp),
    Complete,
    Baseline,
    Stale,
    Failed,
    ReanchorFault,
    PositionFault,
    Yield,
}

#[cfg(all(test, feature = "fdb"))]
async fn assert_paged_publication(
    control: &DeviceCatalog,
    owner: &DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    published: &[(ActiveFileRequest, usize, u8)],
    members: &[(ActiveFileRequest, usize, u8)],
) {
    let catalog = &control.catalog;
    let serial = &control.serial;
    let route = control.route;
    let key = owner.claim.reservation();
    let leader = catalog
        .pending_deferred_body(serial, route, epoch, owner.volume, key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(leader.request(), published[0].0);
    let prefix = catalog
        .published_paged_deferred_group(&leader, route, epoch, key)
        .await
        .unwrap();
    assert_eq!(prefix.files(), published.len());
    assert_eq!(prefix.group_count(), published.len().div_ceil(17) as u64);
    assert_eq!(prefix.bytes(), published.len() as u64 * (8 << 20));
    let root = crate::managed_catalog::pool_catalog_path(pool, b"/").unwrap();
    let listed = catalog
        .list_active_children_for_route(serial, &root, None, 100, route)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(listed.items.len(), published.len());
    assert!(published.iter().all(|(request, _, _)| {
        listed
            .items
            .iter()
            .any(|entry| entry.id == request.file_id && entry.name == request.name)
    }));
    for (request, _, _) in members {
        use crate::managed_catalog::{ResolvedPath, UploadReceiptOutcome};
        let path = crate::managed_catalog::pool_catalog_path(
            pool,
            request.ltfs_path().unwrap().as_bytes(),
        )
        .unwrap();
        assert!(matches!(
            catalog.resolve_active_metadata_for_route(serial, &path, route).await.unwrap(),
            Some(ResolvedPath::File {id, head, copy, ..})
            if id == request.file_id && head.version == 1 && head.size == request.expected_size
            && copy.content_digest == request.expected_digest
        ));
        let UploadReceiptOutcome::Committed(receipt) = catalog
            .active_upload_receipt(request, route, 1 << 20)
            .await
            .unwrap()
        else {
            panic!("expected original receipt");
        };
        assert_eq!(receipt.receipt.file_id, request.file_id);
        assert_eq!(receipt.version, 1);
    }
}

#[cfg(all(test, feature = "fdb"))]
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum HomeReturnCase {
    BeforeIdle,
    SealedDp,
    SgBeforeIdle,
    SgJointSingle,
    SgJointReadFault,
    SgJointMediumError,
    SgJointRefused,
    SgJointHandoff,
    SgJointCancelled,
    SgJointConfirmed,
    SgJointLabelConflict,
    SgHomeAfterGet,
    SgSibling,
    SgIpHiddenTail,
    SgIpChangedVcr,
    SgJointHiddenTail,
    SgRevalidated,
    SgLostAdmissionReply,
    SgAdmissionTailConflict,
    SgRegistrationChanged,
    Direct,
    Moved,
    FinalAttention,
    LostChangerPr,
    ChangedSource,
    Confirmed,
    Arrived,
    SettledWriter,
    SettledWriterTailConflict,
    LostHandoff,
}

#[cfg(all(test, feature = "fdb"))]
impl HomeReturnCase {
    pub(crate) fn sg_joint(self) -> bool {
        matches!(
            self,
            Self::SgBeforeIdle
                | Self::SgJointHiddenTail
                | Self::SgJointSingle
                | Self::SgJointReadFault
                | Self::SgJointMediumError
                | Self::SgJointRefused
                | Self::SgJointHandoff
                | Self::SgJointCancelled
                | Self::SgJointConfirmed
                | Self::SgJointLabelConflict
                | Self::SgHomeAfterGet
        )
    }
}

#[cfg(all(test, feature = "fdb"))]
mod joint_return;
#[cfg(all(test, feature = "fdb"))]
pub(crate) use joint_return::{IncrementalHome, fixture_incremental_gap};

#[cfg(all(test, feature = "fdb"))]
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum AutomaticPaged {
    Ready(u8),
    Scale(u8),
    Retirement(u8),
    Http,
    QueuedHttp,
    NativeShort,
    S3ShortRetry,
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_paged_worker_cohort(
    control: DeviceCatalog,
    owner: DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    barcode: &str,
    paged: bool,
    continuing: bool,
    common_fault: bool,
    later_registration_fault: bool,
    additional_groups: usize,
    scheduled: bool,
    shared_group: bool,
    shared_recovery: bool,
    range_group: bool,
    route_qualified: bool,
    prior_ip_debt: bool,
    sg_epoch: bool,
    read_hop: Option<ReadHopFixture>,
    ip_catchup_fault: bool,
    home: Option<HomeReturnCase>,
    automatic: Option<AutomaticPaged>,
    files: Arc<FileService>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    alternate: Option<(DriveReadOwner, u64)>,
) {
    use crate::daemon::executor::write_queue::{UploadWindow, WriteArrival};
    use crate::managed_catalog::{ActiveUploadProgress, ContentDigest};
    use sha2::{Digest, Sha256};
    let catalog = control.catalog.clone();
    let serial = control.serial.clone();
    let route = control.route;
    let raw = library.drive_as(0, u32::from(owner.claim.node));
    let raw = if sg_epoch {
        raw.fixture_sg_epoch()
    } else {
        raw
    };
    let mut raw = raw;
    let path_change = raw.recheck_path_after.clone();
    let interrupt_in_controller = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if home == Some(HomeReturnCase::Moved) {
        let interrupt = interrupt_in_controller.clone();
        let other = library.drive_as(0, u32::from(owner.claim.node));
        raw.before_command = Some(Box::new(move |cdb| {
            if cdb == crate::scsi::cdb::load_unload(false)
                && interrupt.swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                TapeDrive::new(&other).deferred_locate(1, None).unwrap();
            }
        }));
    }
    if matches!(
        home,
        Some(HomeReturnCase::SgRevalidated | HomeReturnCase::SgRegistrationChanged)
    ) {
        let interrupt = interrupt_in_controller.clone();
        let other = library.drive_as(0, 991);
        let target = if home == Some(HomeReturnCase::SgRevalidated) {
            crate::scsi::cdb::persistent_reserve_in(1, 1024).to_vec()
        } else {
            crate::scsi::cdb::test_unit_ready().to_vec()
        };
        raw.before_command = Some(Box::new(move |cdb| {
            if cdb == target && interrupt.swap(false, std::sync::atomic::Ordering::AcqRel) {
                crate::scsi::reservation::fixture_cycle_registration(&other);
            }
        }));
    }
    let sg_joint = home.is_some_and(HomeReturnCase::sg_joint);
    let before_idle = sg_joint || home == Some(HomeReturnCase::BeforeIdle);
    let trace = raw.fixture_command_log_handle();
    let faults = raw.fixture_fault_handle();
    use AutomaticPaged::*;
    let scale = matches!(automatic, Some(Scale(_) | Retirement(_)));
    let qualified_short_put = matches!(automatic, Some(NativeShort | S3ShortRetry));
    if common_fault || prior_ip_debt || scale || qualified_short_put {
        raw.start_timing(Instant::now());
    }
    let timing = raw.fixture_timing_handle();
    let permit = Arc::new(Permission::default());
    let permit_duration = Duration::from_secs(300);
    let deadline = Instant::now() + permit_duration;
    for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
        assert!(permit.renew(owner.claim.round, phase, deadline));
    }
    let inner = if matches!(home, Some(HomeReturnCase::Direct | HomeReturnCase::Moved)) {
        crate::daemon::discovery::fixture_recording_transport(Box::new(raw))
    } else {
        Box::new(raw)
    };
    let device = GuardedTransport::new(inner, permit.clone(), owner.claim.round);
    reservation::verify_holder(&device, owner.claim.reservation()).unwrap();
    let mut active = Worker::fenced_drive(owner.claim, None, device);
    active.writer = Some(epoch);
    active.paged_continuation_qualified = continuing;
    active.shared_records_qualified = shared_group;
    active.owner = Some(owner.clone());
    active.onboarding_confirmed = true;
    let (events, _received) = mpsc::channel();
    let worker = Worker {
        control,
        drive: owner.drive.clone(),
        node: owner.claim.node,
        files,
        events,
        writable: true,
        shared_ie: None,
    };
    if prior_ip_debt {
        Box::pin(fixture_paged_shared_after_ip_debt(
            &worker,
            &mut active,
            &permit,
            &library,
            &owner,
            epoch,
            pool,
            barcode,
            shared_recovery,
            read_hop,
            &faults,
            &timing,
        ))
        .await;
        if !shared_recovery {
            return;
        }
    }
    let base = catalog
        .observed_active_volume_index(&serial, owner.volume)
        .await
        .unwrap();
    if qualified_short_put {
        let label = read_label_only(&active.device).unwrap();
        let evidence = crate::managed_catalog::PhysicalWriteEvidence {
            report_sha256: "ab".repeat(32),
            ltfs_report_sha256: Some("cd".repeat(32)),
        };
        catalog
            .record_drive_write_qualification(&crate::managed_catalog::DriveWriteQualification {
                scope: crate::managed_catalog::PhysicalWriteScope {
                    library_serial: serial.clone(),
                    drive_serial: owner.drive.clone(),
                    vendor: "SIM".into(),
                    product: "TAPE-RS DRIVE".into(),
                    firmware: "0001".into(),
                    volume_uuid: owner.volume,
                    format_time: label.format_time,
                    profile: crate::managed_catalog::WRITE_QUALIFICATION_PROFILE.into(),
                },
                paged_fixed: Some(evidence.clone()),
                shared_records: Some(evidence),
            })
            .await
            .unwrap();
        timing.lock().unwrap().as_mut().unwrap().1.clear();
        assert_eq!(
            worker
                .claim_writer(&mut active, &permit, owner.claim.round, owner.volume)
                .await
                .unwrap(),
            epoch
        );
    }
    let member_count = match automatic {
        None if paged => 17u8,
        None => 16u8,
        Some(Ready(count) | Scale(count) | Retirement(count)) => count,
        Some(http) => {
            Box::pin(fixture_qualified_route_http(
                worker,
                active,
                permit,
                library,
                owner,
                epoch,
                pool,
                barcode,
                base,
                trace,
                true,
                http == QueuedHttp,
                match http {
                    S3ShortRetry => Some(false),
                    NativeShort => Some(true),
                    _ => None,
                },
            ))
            .await;
            if qualified_short_put {
                let (_, commands) = timing.lock().unwrap().take().unwrap();
                let labels = commands
                    .iter()
                    .take_while(|entry| entry.cdb[0] != opcode::WRITE_6)
                    .filter(|entry| entry.cdb == crate::scsi::cdb::locate_16(0, 2, true, false))
                    .count();
                assert_eq!(
                    labels, 1,
                    "qualification and first PUT share one verified label"
                );
            }
            return;
        }
    };
    let mut payloads = Vec::new();
    let mut originals = Vec::new();
    let mut producers = Vec::new();
    // The 64-member debug run can span multiple simulated leases. Renew
    // only at completed phase boundaries. Permission::renew atomically
    // rejects a closed or expired round, including a race with expiry.
    let renew_scale_permit = || {
        if matches!(automatic, Some(Retirement(_))) {
            assert!(permit.allows(owner.claim.round, Phase::Serving));
            assert!(permit.renew(
                owner.claim.round,
                Phase::Serving,
                Instant::now() + permit_duration
            ));
        }
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let header = STANDARD.encode(
        serde_json::to_vec(&serde_json::json!({"x-amz-meta-format": "typed-ready-original"}))
            .unwrap(),
    );
    for index in 0..member_count {
        let size = if index == 0 && !scale {
            32 << 20
        } else {
            8 << 20
        };
        let data = bytes::Bytes::from(vec![index; size]);
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let spec = ActiveUploadSpec {
            pool_id: pool,
            path: format!("/paged-worker-{index:02}").into_bytes(),
            operation_id: uuid::Uuid::new_v4(),
            expected_version: None,
            size: size as u64,
            digest: ContentDigest::Sha256(digest),
        };
        let intent = catalog
            .prepare_active_upload(&serial, route, epoch, barcode, &spec)
            .await
            .unwrap();
        let request = intent.request();
        if scheduled && (automatic.is_none() || index == 0 && member_count > 1) {
            let metadata = crate::ltfs::volume::FileMetadata::replacement(if index == 0 {
                vec![crate::ltfs::index::Xattr {
                    key: "tapers.s3.headers".into(),
                    value: header.clone(),
                    base64: true,
                }]
            } else {
                vec![]
            });
            catalog
                .remember_s3_upload_operation(route, epoch, &request, &metadata, digest)
                .await
                .unwrap();
        }
        payloads.push((data, digest));
        originals.push((request, size, index));
    }
    // Acquire real receive credits lazily. Refill only the windows released by
    // the previous group, keeping the same drive, queue and guarded session.
    // Model one burst. Refilling receive credits after a slow simulated
    // group must not change the arrival span of the original requests.
    let burst = scale.then(Instant::now);
    let receive_budget = if scale {
        permit_duration
    } else {
        Duration::from_secs(60)
    };
    let mut ready = originals
        .iter()
        .zip(payloads)
        .map(|((request, size, _), (data, digest))| {
            let size = *size;
            let (body, sender) = WriteBody::stream_with_window(UploadWindow::acquire(0).unwrap());
            producers.push(std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        let mut data = data;
                        let frames = std::iter::from_fn(move || {
                            (!data.is_empty()).then(|| {
                                Ok::<_, std::io::Error>(data.split_to(65539.min(data.len())))
                            })
                        });
                        crate::daemon::http::receive_stream(
                            axum::body::Body::from_stream(futures_util::stream::iter(frames)),
                            sender,
                            size as u64,
                            digest,
                            receive_budget,
                        )
                        .await
                        .unwrap();
                    });
            }));
            // Ready cohort selection is the caller's job. No bodies wait behind
            // the leader for missing input while the tape is moving.
            body.prime_direct().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !body.ready_for(size as u64) {
                assert!(Instant::now() < deadline, "direct prefix not ready");
                std::thread::sleep(Duration::from_millis(1));
            }
            QueuedWrite {
                request: request.clone(),
                queue: WriteArrival {
                    independent: true,
                    parent_plan_free: scheduled && automatic.is_none(),
                    at: burst.unwrap_or_else(Instant::now),
                },
                body,
                reply: mpsc::channel().0,
            }
        });
    // A new arrival on the same volume cannot be consumed or reserved while
    // the bounded original remains unsettled. No input has been supplied.
    let later_size = if range_group {
        32 << 20
    } else if continuing {
        8 << 20
    } else {
        512 << 10
    };
    let later_byte = if continuing { 0x55u8 } else { 0u8 };
    let later_data = if range_group {
        fixture_range_original_data(later_size, later_byte)
    } else {
        vec![later_byte; later_size]
    };
    let later_digest: [u8; 32] = Sha256::digest(&later_data).into();
    let later_intent = catalog
        .prepare_active_upload(
            &serial,
            route,
            epoch,
            barcode,
            &ActiveUploadSpec {
                pool_id: pool,
                path: b"/paged-worker-later".to_vec(),
                operation_id: uuid::Uuid::new_v4(),
                expected_version: None,
                size: later_size as u64,
                digest: ContentDigest::Sha256(later_digest),
            },
        )
        .await
        .unwrap();
    let later = later_intent.request();
    let remember_header = || {
        crate::ltfs::volume::FileMetadata::replacement(vec![crate::ltfs::index::Xattr {
            key: "tapers.s3.headers".into(),
            value: header.clone(),
            base64: true,
        }])
    };
    if scheduled {
        catalog
            .remember_s3_upload_operation(route, epoch, &later, &remember_header(), later_digest)
            .await
            .unwrap();
    }
    if paged {
        assert!(
            catalog
                .paged_append_predecessor(&later_intent, route, epoch, owner.claim.reservation())
                .await
                .unwrap()
                .is_none()
        );
    }
    let before = trace.lock().unwrap().len();
    let results = if scheduled {
        let (send, receive) = mpsc::channel();
        let mut state = crate::daemon::executor::write_queue::AdaptiveQueue::default();
        let mut results = Vec::new();
        let mut credits = 32;
        for members in originals.chunks(17) {
            for write in ready.by_ref().take(credits) {
                send.send(ExecRequest::WriteLoadedDrive {
                    round: owner.claim.round,
                    epoch,
                    intent: Box::new(write.request),
                    body: write.body,
                    queue: write.queue,
                    reply: write.reply,
                })
                .unwrap();
            }
            let ExecRequest::WriteLoadedDrive {
                intent,
                body,
                queue,
                reply,
                ..
            } = receive.try_recv().unwrap()
            else {
                unreachable!()
            };
            let mut writes = vec![QueuedWrite {
                request: *intent,
                body,
                queue,
                reply,
            }];
            let mut rolling = RollingWriteQueue::new(
                &receive,
                &mut state,
                worker.files.policy(),
                (owner.claim.round, epoch),
            );
            let group =
                Box::pin(worker.write_group(&mut active, &permit, &mut writes, Some(&mut rolling)))
                    .await
                    .unwrap();
            assert_eq!(group.len(), members.len(), "{group:?}");
            assert!(
                writes
                    .iter()
                    .zip(members)
                    .all(|(write, (request, _, _))| write.request == *request)
            );
            assert!(state.is_empty());
            assert!(
                group.iter().all(|result| matches!(result, Ok(1))),
                "{group:?}"
            );
            credits = group.len();
            results.extend(group);
            if scale {
                assert_paged_publication(
                    &worker.control,
                    &owner,
                    epoch,
                    pool,
                    &originals[..results.len()],
                    members,
                )
                .await;
                renew_scale_permit();
                if let Some((next, _, _)) = originals.get(results.len()) {
                    assert_eq!(
                        catalog.active_upload_progress(next, route).await.unwrap(),
                        ActiveUploadProgress::Ready
                    );
                }
            }
        }
        assert!(receive.try_recv().is_err());
        results
    } else {
        let mut writes = ready.collect();
        Box::pin(worker.write_group(&mut active, &permit, &mut writes, None))
            .await
            .unwrap()
    };
    assert_eq!(results.len(), usize::from(member_count));
    assert!(results.into_iter().all(|result| result.unwrap() == 1));
    for producer in producers {
        producer.join().unwrap();
    }
    assert_eq!(active.pending_deferred_volume, Some(owner.volume));
    assert_eq!(
        active.deferred_session.is_none(),
        paged && !continuing,
        "only qualified paged group retains a continuation"
    );
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap(),
        base
    );
    let commands = trace.lock().unwrap()[before..].to_vec();
    use crate::scsi::cdb::opcode;
    assert_eq!(
        commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
        usize::from(member_count) * 4
    );
    assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
    let mut barriers = commands.split(|&op| op == opcode::WRITE_FILEMARKS_6);
    for members in originals.chunks(17) {
        let group = barriers.next().unwrap();
        assert_eq!(
            group.iter().filter(|&&op| op == opcode::WRITE_6).count(),
            members.len() * 4
        );
        let first = group.iter().position(|&op| op == opcode::WRITE_6).unwrap();
        let last = group.iter().rposition(|&op| op == opcode::WRITE_6).unwrap();
        assert!(group[first..=last].iter().all(|op| !matches!(
            *op,
            opcode::PERSISTENT_RESERVE_IN | opcode::READ_POSITION | opcode::MODE_SELECT_10
        )));
    }
    assert_eq!(barriers.count(), 1, "one barrier per original group");
    if scale {
        let timing = timing.lock().unwrap();
        let mut rows =
            timing.as_ref().unwrap().1.iter().filter(|entry| {
                matches!(entry.cdb[0], opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6)
            });
        for members in originals.chunks(17) {
            for _ in 0..members.len() * 4 {
                let write = rows.next().unwrap();
                assert_eq!(write.cdb, crate::scsi::cdb::write_6(true, 4));
                assert_eq!(write.status, Some(0));
                assert_eq!(write.transferred_bytes, Some(2 << 20));
            }
            let barrier = rows.next().unwrap();
            assert_eq!(barrier.cdb, crate::scsi::cdb::write_filemarks(0));
            assert_eq!(barrier.status, Some(0));
            eprintln!(
                "v9 原组 {} 文件，{} 条 2 MiB 固定 WRITE 和一次 WFM0 均为 GOOD",
                members.len(),
                members.len() * 4
            );
        }
        assert!(rows.next().is_none());
    }
    for (request, _, _) in &originals {
        assert_eq!(
            catalog.active_upload_result(request, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    }
    if paged {
        let before = trace.lock().unwrap().len();
        let predecessor = catalog
            .paged_append_predecessor(&later_intent, route, epoch, owner.claim.reservation())
            .await
            .unwrap()
            .expect("published original must establish bounded predecessor eligibility");
        assert_eq!(predecessor.files, u64::from(member_count));
        let body_bytes = originals
            .iter()
            .map(|(_, size, _)| *size as u64)
            .sum::<u64>();
        assert_eq!(predecessor.bytes, body_bytes);
        assert_eq!(predecessor.base, base);
        assert!(
            predecessor.end_block > body_bytes / (512 << 10)
                && predecessor.after_uid >= u64::from(member_count)
        );
        assert_ne!(predecessor.source_proof, [0; 32]);
        assert_ne!(predecessor.after_view, [0; 32]);
        assert_ne!(predecessor.prefix, [0; 32]);
        catalog
            .fixture_paged_predecessor_bad_point(
                &later_intent,
                route,
                epoch,
                owner.claim.reservation(),
            )
            .await;
        assert_eq!(trace.lock().unwrap().len(), before);
        if !continuing {
            fixture_terminal_upload_routing(
                catalog.clone(),
                route,
                &serial,
                &owner,
                pool,
                barcode,
                worker.files.clone(),
                permit.clone(),
                library.clone(),
                alternate.expect("a second healthy drive"),
            )
            .await;
        }
    }
    if route_qualified {
        let policy = catalog
            .active_pool_for_route(&serial, route, pool)
            .await
            .unwrap()
            .unwrap();
        let selected = catalog
            .loaded_write_candidate(&serial, route, &owner.drive, &policy)
            .await
            .unwrap();
        assert!(
            selected.is_some(),
            "published exact qualified paged session must be routable before any new input"
        );
        let selected = selected.unwrap();
        assert_eq!(selected.owner, owner);
        assert_eq!(selected.writer_epoch, Some(epoch));
        assert!(selected.pending);
        assert_eq!(selected.paged_continuation, Some(false));
        catalog
            .fixture_qualified_route_stale_witness(&serial, route, &owner, &policy)
            .await;
        catalog
            .fixture_qualified_route_issued_checkpoint(&later_intent, &owner, route, &policy)
            .await;
        Box::pin(fixture_qualified_route_http(
            worker,
            active,
            permit.clone(),
            library.clone(),
            owner.clone(),
            epoch,
            pool,
            barcode,
            base,
            trace.clone(),
            false,
            false,
            None,
        ))
        .await;
        return;
    }
    let combined_policy = if shared_group && range_group {
        Some(
            catalog
                .active_pool_for_route(&serial, route, pool)
                .await
                .unwrap()
                .unwrap(),
        )
    } else {
        None
    };
    let require_shared_route = || async {
        if let Some(policy) = &combined_policy {
            let candidate = catalog
                .loaded_write_candidate(&serial, route, &owner.drive, policy)
                .await
                .unwrap()
                .expect("current heterogeneous head must remain a qualified loaded destination");
            assert_eq!(candidate.owner, owner);
            assert_eq!(candidate.writer_epoch, Some(epoch));
            assert_eq!(candidate.paged_continuation, Some(true));
        }
    };
    Box::pin(require_shared_route()).await;
    if shared_group {
        assert!(
            paged
                && continuing
                && (common_fault || range_group || later_registration_fault || shared_recovery)
        );
        let mut small = Vec::new();
        for (ordinal, (size, byte)) in [(412 << 10, 0x31u8), (150 << 10, 0x32), (99, 0x33)]
            .into_iter()
            .enumerate()
        {
            let data = vec![byte; size];
            let digest: [u8; 32] = Sha256::digest(&data).into();
            let request = catalog
                .prepare_active_upload(
                    &serial,
                    route,
                    epoch,
                    barcode,
                    &ActiveUploadSpec {
                        pool_id: pool,
                        path: format!("/paged-worker-shared-{ordinal}").into_bytes(),
                        operation_id: uuid::Uuid::new_v4(),
                        expected_version: None,
                        size: size as u64,
                        digest: ContentDigest::Sha256(digest),
                    },
                )
                .await
                .unwrap()
                .request();
            catalog
                .remember_s3_upload_operation(route, epoch, &request, &remember_header(), digest)
                .await
                .unwrap();
            let (body, sender) = WriteBody::stream_with_window(UploadWindow::acquire(0).unwrap());
            crate::daemon::http::receive_stream(
                axum::body::Body::from(data),
                sender,
                size as u64,
                digest,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            small.push(QueuedWrite {
                request: request.clone(),
                queue: WriteArrival {
                    independent: true,
                    parent_plan_free: true,
                    at: Instant::now(),
                },
                body,
                reply: mpsc::channel().0,
            });
            originals.push((request, size, byte));
        }
        let (send, receive) = mpsc::channel();
        for write in small.split_off(1) {
            send.send(ExecRequest::WriteLoadedDrive {
                round: owner.claim.round,
                epoch,
                intent: Box::new(write.request),
                body: write.body,
                queue: write.queue,
                reply: write.reply,
            })
            .unwrap();
        }
        let mut state = crate::daemon::executor::write_queue::AdaptiveQueue::default();
        let mut rolling = RollingWriteQueue::new(
            &receive,
            &mut state,
            Default::default(),
            (owner.claim.round, epoch),
        );
        let before = trace.lock().unwrap().len();
        if shared_recovery {
            use crate::managed_catalog::shared_records::{SharedRecordPlan, SharedTail};
            use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
            // The actual one-shot producer is interrupted before the outer
            // worker records a terminal fault. This models a crashed owner.
            let grant = rolling
                .take_ready_shared(&mut small, 3, u64::MAX, false, |_| true)
                .unwrap();
            let mut intents = Vec::new();
            for write in &small {
                intents.push(
                    worker
                        .prepare_intent(epoch, &write.request, barcode, pool)
                        .await
                        .unwrap(),
                );
            }
            let key = owner.claim.reservation();
            let first = catalog
                .pending_deferred_body(&serial, route, epoch, owner.volume, key)
                .await
                .unwrap()
                .unwrap();
            let prior = catalog
                .published_paged_deferred_group(&first, route, epoch, key)
                .await
                .unwrap();
            let tracked = crate::daemon::executor::monitor::Tracked::new(
                &active.device,
                "shared-paged-unknown",
            );
            let checked = Guard::new_bracketed_read(&tracked, || {
                futures_executor::block_on(tokio::task::unconstrained(
                    catalog.require_volume_writer(&serial, route, epoch, owner.volume),
                ))
                .map_err(super::catalog)?;
                reservation::verify_holder_without_ua_retry(&active.device, key)
            });
            let mut volume = active
                .deferred_session
                .take()
                .unwrap()
                .resume(&checked, key)
                .unwrap();
            let guard = volume.deferred_shared_issue_guard().unwrap();
            let start = volume.next_deferred_body_start(&prior).unwrap();
            let plan = SharedRecordPlan::new(
                route,
                uuid::Uuid::new_v4(),
                &start,
                &intents,
                SharedTail::Short,
            )
            .unwrap();
            let metadata = catalog.prepare_shared_metadata(&plan).await.unwrap();
            let mut packed = grant
                .pack(plan, small.iter().map(|write| &write.body))
                .unwrap();
            packed.packed.bind_metadata(metadata).unwrap();
            catalog
                .reserve_paged_shared_records_with_guard(&volume, &prior, &packed.packed, &guard)
                .await
                .unwrap();
            faults.lock().unwrap().push(Fault {
                opcode: opcode::WRITE_FILEMARKS_6,
                action: FaultAction::HostError(0x03),
                after: 0,
                remaining: 1,
            });
            assert!(
                catalog
                    .append_publish_paged_shared_group_on_lane(
                        &mut volume,
                        &prior,
                        &packed.packed,
                        &guard
                    )
                    .await
                    .is_err(),
                "the lost shared barrier cannot publish"
            );
            drop(guard);
            drop(volume);
            drop(checked);
            drop(tracked);
            assert!(library.with_cartridge_mut(barcode, |tape| {
                let dp = &mut tape.partitions[1];
                dp.flushed = dp.objects.len();
            }));
            let original_tape = library.cartridge(barcode).unwrap();
            library.reset_drive(0);
            let successor = catalog
                .fixture_later_paged_drive_owner(&serial, route, &owner)
                .await
                .unwrap();
            let key = successor.claim.reservation();
            let raw = library.drive_as(0, u32::from(successor.claim.node));
            raw.fixture_set_execution_guard(Some((successor.claim.round, 43)));
            reservation::fence(&raw, key).unwrap();
            let writer = catalog
                .bind_volume_writer(&serial, route, &successor)
                .await
                .unwrap();
            let pending = catalog
                .pending_deferred_body(&serial, route, writer, owner.volume, key)
                .await
                .unwrap()
                .unwrap();
            for (request, _, _) in &originals[..17] {
                assert_eq!(
                    catalog.active_upload_result(request, route).await.unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
            }
            for (request, _, _) in &originals[17..] {
                assert_eq!(
                    catalog.active_upload_result(request, route).await.unwrap(),
                    None
                );
            }
            // Alter an already successful predecessor or truncate the pending
            // shared tail. Neither can authorize a body barrier/checkpoint.
            let old_block = base.location.start_block as usize + 2;
            for partial in [true, false] {
                use crate::scsi::onboarding_test_fixture::LogicalObject;
                assert!(library.with_cartridge_mut(barcode, |tape| {
                    let dp = &mut tape.partitions[1];
                    if partial {
                        dp.objects.pop().unwrap();
                        dp.flushed = dp.objects.len();
                    } else {
                        let LogicalObject::Record(bytes) = &mut dp.objects[old_block] else {
                            panic!("original predecessor record")
                        };
                        bytes[0] ^= 1;
                    }
                }));
                let before = raw.command_log().len();
                assert!(
                    catalog
                        .checkpoint_published_deferred_body_with_admission(
                            &pending,
                            route,
                            writer,
                            key,
                            &raw,
                            true,
                            || true
                        )
                        .await
                        .is_err()
                );
                assert!(!raw.command_log()[before..].iter().any(|op| matches!(
                    *op,
                    opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                )));
                assert_eq!(
                    catalog
                        .observed_active_volume_index(&serial, owner.volume)
                        .await
                        .unwrap(),
                    base
                );
                assert_eq!(
                    catalog
                        .active_upload_result(&originals[0].0, route)
                        .await
                        .unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
                assert_eq!(
                    catalog
                        .active_upload_result(&originals[17].0, route)
                        .await
                        .unwrap(),
                    None
                );
                assert!(library.with_cartridge_mut(barcode, |tape| {
                    tape.partitions[1] = original_tape.partitions[1].clone();
                }));
            }
            let before = raw.command_log().len();
            catalog
                .fixture_paged_shared_metadata_refuses_recovery(&pending, route, writer, key, &raw)
                .await;
            assert!(!raw.command_log()[before..].iter().any(|op| matches!(
                *op,
                opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
            )));
            let before = raw.command_log().len();
            assert!(
                catalog
                    .fixture_recover_paged_shared_original(&pending, route, writer, key, &raw, true)
                    .await
                    .is_err()
            );
            let commands = raw.command_log();
            assert_eq!(
                commands[before..]
                    .iter()
                    .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                    .count(),
                1
            );
            assert!(
                !commands[before..]
                    .iter()
                    .any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_ATTRIBUTE))
            );
            assert_eq!(
                catalog
                    .active_upload_result(&originals[17].0, route)
                    .await
                    .unwrap(),
                None
            );
            library.reset_drive(0);
            let successor = catalog
                .fixture_later_paged_drive_owner(&serial, route, &successor)
                .await
                .unwrap();
            let key = successor.claim.reservation();
            let raw = library.drive_as(0, u32::from(successor.claim.node));
            raw.fixture_set_execution_guard(Some((successor.claim.round, 44)));
            reservation::fence(&raw, key).unwrap();
            let writer = catalog
                .bind_volume_writer(&serial, route, &successor)
                .await
                .unwrap();
            let before = raw.command_log().len();
            catalog
                .fixture_recover_paged_shared_original(&pending, route, writer, key, &raw, false)
                .await
                .unwrap();
            assert!(!raw.command_log()[before..].iter().any(|op| matches!(
                *op,
                opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
            )));
            for (request, _, _) in &originals {
                assert_eq!(
                    catalog.active_upload_result(request, route).await.unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
            }
            let settled = catalog
                .checkpoint_published_deferred_body_with_admission(
                    &pending,
                    route,
                    writer,
                    key,
                    &raw,
                    true,
                    || true,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(settled.generation, base.generation + 1);
            catalog
                .checkpoint_deferred_ip_maintenance(&serial, route, writer, owner.volume, key, &raw)
                .await
                .unwrap();
            let mounted = LtfsVolume::mount(&raw).unwrap();
            for (request, size, byte) in &originals {
                let mut data = Vec::new();
                mounted
                    .read_file_to_writer(&request.ltfs_path().unwrap(), &mut data)
                    .unwrap();
                assert_eq!(data, vec![*byte; *size]);
                if matches!(*byte, 0x31..=0x33) {
                    assert_eq!(
                        mounted
                            .index()
                            .find_file(&request.ltfs_path().unwrap())
                            .unwrap()
                            .xattr("tapers.s3.headers"),
                        Some(header.as_str())
                    );
                }
                assert_eq!(
                    catalog.active_upload_result(request, route).await.unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
            }
            return;
        }
        let result =
            Box::pin(worker.write_group(&mut active, &permit, &mut small, Some(&mut rolling)))
                .await
                .unwrap();
        assert_eq!(result.len(), 3);
        assert!(result.into_iter().all(|value| value.unwrap() == 1));
        assert!(state.is_empty() && receive.try_recv().is_err());
        let commands = trace.lock().unwrap()[before..].to_vec();
        assert_eq!(
            commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
            2
        );
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                .count(),
            1
        );
        assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
        for (request, _, _) in &originals {
            assert_eq!(
                catalog.active_upload_result(request, route).await.unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
        }
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        Box::pin(require_shared_route()).await;
    }
    if range_group {
        // A negotiated short Range original can be valid on the ordinary
        // path but cannot enter the v9 fixed-body continuation. Refuse it
        // before priming or opening its single-use input.
        let short_size = crate::tape::commands::BATCH_RECORD_BYTES;
        let short_digest: [u8; 32] = Sha256::digest(vec![0x31u8; short_size]).into();
        let short = catalog
            .prepare_active_upload(
                &serial,
                route,
                epoch,
                barcode,
                &ActiveUploadSpec {
                    pool_id: pool,
                    path: b"/paged-worker-ineligible-range".to_vec(),
                    operation_id: uuid::Uuid::new_v4(),
                    expected_version: None,
                    size: short_size as u64,
                    digest: ContentDigest::Sha256(short_digest),
                },
            )
            .await
            .unwrap()
            .request();
        catalog
            .remember_range_plan(
                route,
                &short,
                &[crate::managed_catalog::OriginalRangePart {
                    start: 0,
                    end: short_size as u64,
                    digest: short_digest,
                }],
            )
            .await
            .unwrap();
        let (body, sender) = WriteBody::stream_with_window(UploadWindow::acquire(1).unwrap());
        // Closing without a body makes an erroneous prime fail instead of
        // parking this test. A correct candidate recheck never reads it.
        drop(sender);
        let mut waiting = vec![QueuedWrite {
            request: short.clone(),
            queue: WriteArrival {
                independent: true,
                parent_plan_free: false,
                at: Instant::now(),
            },
            body,
            reply: mpsc::channel().0,
        }];
        let before = trace.lock().unwrap().len();
        let result = Box::pin(worker.write_group(&mut active, &permit, &mut waiting, None))
            .await
            .unwrap();
        assert!(
            matches!(&result[0], Err(ReadError::Busy(_))),
            "ineligible Range body must remain unissued: {:?}",
            result[0]
        );
        assert_eq!(
            catalog.active_upload_progress(&short, route).await.unwrap(),
            ActiveUploadProgress::Ready
        );
        assert_eq!(trace.lock().unwrap().len(), before);
    }
    if continuing && home != Some(HomeReturnCase::SgJointSingle) {
        // Exact second original uses the retained paged lane, before any GET
        // repositions it. Body and response follow the real worker path.
        let lane_count = if range_group {
            crate::managed_catalog::MAX_RANGE_PARTS
        } else {
            0
        };
        if range_group {
            let parts = later_data
                .chunks_exact(later_size / lane_count)
                .enumerate()
                .map(|(ordinal, part)| {
                    let start = ordinal * part.len();
                    crate::managed_catalog::OriginalRangePart {
                        start: start as u64,
                        end: (start + part.len()) as u64,
                        digest: Sha256::digest(part).into(),
                    }
                })
                .collect::<Vec<_>>();
            catalog
                .remember_range_plan(route, &later, &parts)
                .await
                .unwrap();
        }
        let window = UploadWindow::acquire(lane_count).unwrap();
        let (body, sender) = WriteBody::stream_with_window(window.clone());
        let producer = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(async move {
                    let data = bytes::Bytes::from(later_data);
                    let input = if range_group {
                        crate::daemon::http::catalog::fixture_range_body_with_window(
                            data, window, lane_count,
                        )
                    } else {
                        axum::body::Body::from(data)
                    };
                    crate::daemon::http::receive_stream(
                        input,
                        sender,
                        later_size as u64,
                        later_digest,
                        Duration::from_secs(60),
                    )
                    .await
                    .unwrap();
                });
        });
        body.prime_direct().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !body.ready_for(later_size as u64) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut next = vec![QueuedWrite {
            request: later.clone(),
            queue: WriteArrival {
                independent: true,
                parent_plan_free: false,
                at: Instant::now(),
            },
            body,
            reply: mpsc::channel().0,
        }];
        if later_registration_fault && additional_groups == 0 {
            Box::pin(fixture_later_paged_fault(
                &worker,
                pool,
                &catalog,
                &serial,
                route,
                &owner,
                epoch,
                &mut active,
                &later_intent,
                &next[0].body,
                producer,
                &originals,
                base,
                barcode,
                &library,
                &faults,
                common_fault,
            ))
            .await;
            return;
        }
        let start = trace.lock().unwrap().len();
        let result = Box::pin(worker.write_group(&mut active, &permit, &mut next, None))
            .await
            .unwrap();
        assert_eq!(result[0].as_ref().unwrap(), &1);
        producer.join().unwrap();
        let commands = trace.lock().unwrap()[start..].to_vec();
        assert_eq!(
            commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
            4
        );
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                .count(),
            1
        );
        assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        assert_eq!(
            catalog.active_upload_result(&later, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
        originals.push((later.clone(), later_size, later_byte));
        assert!(active.deferred_session.as_ref().unwrap().is_paged());
        Box::pin(require_shared_route()).await;
        // Select several independent originals on the exact retained lane;
        // each original must publish before the next begins. No index or
        // MAM may be written between their body barriers.
        for ordinal in 0..additional_groups {
            let data_byte = 0x61u8 + ordinal as u8;
            let data = bytes::Bytes::from(vec![data_byte; later_size]);
            let digest: [u8; 32] = Sha256::digest(&data).into();
            let intent = catalog
                .prepare_active_upload(
                    &serial,
                    route,
                    epoch,
                    barcode,
                    &ActiveUploadSpec {
                        pool_id: pool,
                        path: format!("/paged-worker-continued-{ordinal}").into_bytes(),
                        operation_id: uuid::Uuid::new_v4(),
                        expected_version: None,
                        size: later_size as u64,
                        digest: ContentDigest::Sha256(digest),
                    },
                )
                .await
                .unwrap();
            let predecessor = catalog
                .paged_append_predecessor(&intent, route, epoch, owner.claim.reservation())
                .await
                .unwrap()
                .expect("exact growing published prefix");
            assert_eq!(predecessor.files, originals.len() as u64);
            assert_eq!(
                predecessor.bytes,
                originals
                    .iter()
                    .map(|(_, size, _)| *size as u64)
                    .sum::<u64>()
            );
            assert_eq!(predecessor.base, base);
            let request = intent.request();
            if scheduled {
                catalog
                    .remember_s3_upload_operation(
                        route,
                        epoch,
                        &request,
                        &remember_header(),
                        digest,
                    )
                    .await
                    .unwrap();
            }
            let (body, sender) = WriteBody::stream_with_window(UploadWindow::acquire(0).unwrap());
            let producer = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        crate::daemon::http::receive_stream(
                            axum::body::Body::from(data),
                            sender,
                            later_size as u64,
                            digest,
                            Duration::from_secs(60),
                        )
                        .await
                        .unwrap();
                    });
            });
            body.prime_direct().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !body.ready_for(later_size as u64) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut next = vec![QueuedWrite {
                request: request.clone(),
                queue: WriteArrival {
                    independent: true,
                    parent_plan_free: false,
                    at: Instant::now(),
                },
                body,
                reply: mpsc::channel().0,
            }];
            if later_registration_fault && ordinal + 1 == additional_groups {
                Box::pin(fixture_later_paged_fault(
                    &worker,
                    pool,
                    &catalog,
                    &serial,
                    route,
                    &owner,
                    epoch,
                    &mut active,
                    &intent,
                    &next[0].body,
                    producer,
                    &originals,
                    base,
                    barcode,
                    &library,
                    &faults,
                    common_fault,
                ))
                .await;
                return;
            }
            let start = trace.lock().unwrap().len();
            let result = Box::pin(worker.write_group(&mut active, &permit, &mut next, None))
                .await
                .unwrap();
            assert_eq!(result[0].as_ref().unwrap(), &1);
            producer.join().unwrap();
            let commands = trace.lock().unwrap()[start..].to_vec();
            assert_eq!(
                commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
                4
            );
            assert_eq!(
                commands
                    .iter()
                    .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                    .count(),
                1
            );
            assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
            assert_eq!(
                catalog
                    .observed_active_volume_index(&serial, owner.volume)
                    .await
                    .unwrap(),
                base
            );
            originals.push((request, later_size, data_byte));
            Box::pin(require_shared_route()).await;
            for (request, _, _) in &originals {
                assert_eq!(
                    catalog.active_upload_result(request, route).await.unwrap(),
                    Some(PublishOutcome::AlreadyApplied(1))
                );
            }
        }
        if additional_groups >= 2 {
            let leader = catalog
                .pending_deferred_body(
                    &serial,
                    route,
                    epoch,
                    owner.volume,
                    owner.claim.reservation(),
                )
                .await
                .unwrap()
                .unwrap();
            catalog
                .fixture_paged_old_membership_damage(&leader, route)
                .await;
        }
    } else if !continuing {
        // The predeclared later request cannot be consumed or reserved while
        // the original remains unsettled. No input has been supplied.
        let (body, _sender) = WriteBody::stream();
        let mut waiting = vec![QueuedWrite {
            request: later.clone(),
            queue: WriteArrival {
                independent: true,
                parent_plan_free: false,
                at: Instant::now(),
            },
            body,
            reply: mpsc::channel().0,
        }];
        let before = trace.lock().unwrap().len();
        let mut result = Box::pin(worker.write_group(&mut active, &permit, &mut waiting, None))
            .await
            .unwrap();
        assert!(matches!(result.pop().unwrap(), Err(ReadError::Busy(_))));
        assert_eq!(
            catalog.active_upload_progress(&later, route).await.unwrap(),
            ActiveUploadProgress::Ready
        );
        assert_eq!(trace.lock().unwrap().len(), before);
    }
    let before = trace.lock().unwrap().len();
    assert!(
        worker
            .checkpoint_pending_deferred_body(&mut active, &permit, || false)
            .await
            .unwrap()
    );
    assert_eq!(
        trace.lock().unwrap().len(),
        before,
        "queued PUT must not force checkpoint"
    );
    if let Some(policy) = &combined_policy {
        Box::pin(require_shared_route()).await;
        worker
            .read_drive(Some(&mut active), owner.claim.round, owner.volume, None)
            .await
            .unwrap();
        assert!(
            catalog
                .loaded_write_candidate(&serial, route, &owner.drive, policy)
                .await
                .unwrap()
                .is_none(),
            "real read admission invalidates the heterogeneous route"
        );
    }
    let after_get = home == Some(HomeReturnCase::SgHomeAfterGet);
    if paged && (!sg_joint || after_get) {
        // Exercise the read path used by ReadLoadedDrive / HTTP before any
        // physical index is written. Scale cases read every member across
        // all markers at its exact original version.
        use std::io::Read;
        let before_read = trace.lock().unwrap().len();
        let mut read_members = if after_get {
            worker
                .read_drive(Some(&mut active), owner.claim.round, owner.volume, None)
                .await
                .unwrap();
            vec![0]
        } else if scale {
            (0..originals.len()).collect()
        } else {
            vec![0, originals.len() - 1]
        };
        if shared_group {
            read_members.push(17);
            if range_group {
                read_members.extend([18, 19]);
            }
        }
        if range_group && !scale {
            read_members.push(
                originals
                    .iter()
                    .position(|(request, _, _)| request.file_id == later.file_id)
                    .unwrap(),
            );
        }
        for member in read_members {
            let (request, size, byte) = &originals[member];
            let path = crate::managed_catalog::pool_catalog_path(
                pool,
                request.ltfs_path().unwrap().as_bytes(),
            )
            .unwrap();
            let _activity = permit.begin_device_activity(active.claim.round).unwrap();
            let read_start = active.device.session_epoch();
            let mut saved = active.read_session.take();
            let label = active.recalled_label.take();
            let (mut file, observed_epoch) = {
                let observer = after_get.then(|| {
                    active
                        .checkpoint_read_session
                        .as_ref()
                        .unwrap()
                        .observe(&active.device)
                        .unwrap()
                });
                let device: &dyn ScsiTransport = observer
                    .as_ref()
                    .map_or(&active.device, |observer| observer as &dyn ScsiTransport);
                let tracked = crate::daemon::executor::monitor::Tracked::new(device, "read");
                let reader = worker.reader_on(&tracked, active.claim, &permit);
                let file = reader
                    .read_loaded_with_session(
                        &owner,
                        &path,
                        pool,
                        worker.files.spool_dir(),
                        (&mut saved, label),
                        Some((request.file_id, 1)),
                    )
                    .await
                    .unwrap()
                    .expect("published paged body must be readable");
                worker
                    .note_catalog_read(&owner, &permit, &active.device, &tracked, true)
                    .await;
                (
                    file,
                    observer
                        .as_ref()
                        .and_then(|observer| observer.observed_epoch()),
                )
            };
            active.finish_catalog_read(saved, read_start, route, true);
            if after_get {
                active.finish_checkpoint_read(route, observed_epoch, true);
                assert!(active.checkpoint_read_session.is_some());
            }
            let mut data = Vec::new();
            file.read_to_end(&mut data).unwrap();
            if range_group && request.file_id == later.file_id {
                assert_eq!(data, fixture_range_original_data(*size, *byte));
            } else {
                assert_eq!(data, vec![*byte; *size]);
            }
        }
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        assert_eq!(active.pending_deferred_volume, Some(owner.volume));
        assert!(
            !trace.lock().unwrap()[before_read..]
                .iter()
                .any(|op| matches!(
                    *op,
                    opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                ))
        );
    }
    if range_group {
        // Both public GET routers and a Range crossing a lane boundary must
        // resolve the published body without a physical index checkpoint.
        active.deferred_session = None;
        active.session = None;
        active.read_session = None;
        active.recalled_label = None;
        let boundary = later_size / crate::managed_catalog::MAX_RANGE_PARTS;
        Box::pin(crate::daemon::drive::fixture_http_paged_read(
            worker.control.clone(),
            owner.clone(),
            epoch,
            pool,
            worker.files.clone(),
            library.clone(),
            u32::from(owner.claim.node),
            &later.ltfs_path().unwrap(),
            &fixture_range_original_data(later_size, later_byte),
            Some((boundary - 17, boundary + 19)),
            None,
        ))
        .await;
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
    }
    if common_fault {
        renew_scale_permit();
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        let key = owner.claim.reservation();
        let leader = catalog
            .pending_deferred_body(&serial, route, epoch, owner.volume, key)
            .await
            .unwrap()
            .unwrap();
        active.deferred_session = None;
        active.session = None;
        active.read_session = None;
        let before_fault = trace.lock().unwrap().len();
        faults.lock().unwrap().push(Fault {
            opcode: opcode::WRITE_ATTRIBUTE,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x29,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        let activity = permit.begin_device_activity(owner.claim.round).unwrap();
        let checked =
            Guard::new_bracketed_read(&active.device, || {
                futures_executor::block_on(tokio::task::unconstrained(
                    catalog.require_volume_writer(&serial, route, epoch, owner.volume),
                ))
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
                reservation::verify_holder_without_ua_retry(&active.device, key)
            });
        let fault = catalog
            .fixture_checkpoint_common_typed_dp(&leader, route, epoch, key, &checked, false)
            .await
            .unwrap_err();
        drop(checked);
        assert_eq!(
            trace.lock().unwrap()[before_fault..]
                .iter()
                .filter(|&&op| op == opcode::WRITE_6)
                .count(),
            1,
            "only the original common DP index was written: {fault}"
        );
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        assert_eq!(
            catalog
                .pending_deferred_body(&serial, route, epoch, owner.volume, key)
                .await
                .unwrap(),
            Some(leader.clone())
        );
        for (request, _, _) in &originals {
            assert_eq!(
                catalog.active_upload_result(request, route).await.unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
        }
        if home == Some(HomeReturnCase::SealedDp) {
            drop(activity);
            Box::pin(joint_return::retry_busy_ip(
                &worker,
                &mut active,
                &permit,
                &owner,
                &library,
                pool,
                barcode,
                &trace,
            ))
            .await;
            return;
        }
        if additional_groups > 0 || shared_group {
            // Stop after the first bounded retirement transaction. Canonical
            // rows and the other live typed overlays coexist under the
            // authenticated common DP plan.
            for _ in 0..if shared_group { 2 } else { 1 } {
                let before = trace.lock().unwrap().len();
                let checked = Guard::new_bracketed_read(&active.device, || {
                    futures_executor::block_on(tokio::task::unconstrained(
                        catalog.require_volume_writer(&serial, route, epoch, owner.volume),
                    ))
                    .map_err(|error| TapeError::Catalog(error.to_string()))?;
                    reservation::verify_holder_without_ua_retry(&active.device, key)
                });
                let lost = catalog
                    .fixture_checkpoint_common_typed_retire_once(
                        &leader, route, epoch, key, &checked,
                    )
                    .await
                    .unwrap_err();
                let expected =
                    CatalogError::Client(foundationdb::FdbError::from_code(1021)).to_string();
                assert!(
                    matches!(lost, TapeError::Catalog(ref reason) if reason == &expected),
                    "{lost}"
                );
                drop(checked);
                assert!(!trace.lock().unwrap()[before..].contains(&opcode::WRITE_6));
                assert_eq!(
                    catalog
                        .observed_active_volume_index(&serial, owner.volume)
                        .await
                        .unwrap(),
                    base
                );
                assert_eq!(
                    catalog
                        .pending_deferred_body(&serial, route, epoch, owner.volume, key,)
                        .await
                        .unwrap(),
                    Some(leader.clone())
                );
                for (request, _, _) in &originals {
                    assert_eq!(
                        catalog.active_upload_result(request, route).await.unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                }
            }
            // Include shared original after the second cursor interruption.
            // Exercise the real loaded-reader for a canonical and a live file.
            use std::io::Read;
            let before = trace.lock().unwrap().len();
            let mut read_members = vec![0, originals.len() - 1];
            if shared_group {
                read_members.push(17);
            }
            for member in read_members {
                let (request, size, byte) = &originals[member];
                let path = crate::managed_catalog::pool_catalog_path(
                    pool,
                    request.ltfs_path().unwrap().as_bytes(),
                )
                .unwrap();
                let mut saved = None;
                let tracked =
                    crate::daemon::executor::monitor::Tracked::new(&active.device, "read");
                let reader = worker.reader_on(&tracked, active.claim, &permit);
                let mut file = reader
                    .read_loaded_with_session(
                        &owner,
                        &path,
                        pool,
                        worker.files.spool_dir(),
                        (&mut saved, None),
                        Some((request.file_id, 1)),
                    )
                    .await
                    .unwrap()
                    .expect("partially retired original must be readable");
                let mut data = Vec::new();
                file.read_to_end(&mut data).unwrap();
                assert_eq!(data, vec![*byte; *size]);
                worker
                    .note_catalog_read(&owner, &permit, &active.device, &tracked, true)
                    .await;
            }
            assert!(!trace.lock().unwrap()[before..].iter().any(|op| matches!(
                *op,
                opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
            )));
        }
        let before = trace.lock().unwrap().len();
        let before_timing = timing.lock().unwrap().as_ref().unwrap().1.len();
        let checked =
            Guard::new_bracketed_read(&active.device, || {
                futures_executor::block_on(tokio::task::unconstrained(
                    catalog.require_volume_writer(&serial, route, epoch, owner.volume),
                ))
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
                reservation::verify_holder_without_ua_retry(&active.device, key)
            });
        let lost = catalog
            .fixture_checkpoint_common_typed_dp(&leader, route, epoch, key, &checked, true)
            .await
            .unwrap_err();
        let expected = CatalogError::Client(foundationdb::FdbError::from_code(1021)).to_string();
        assert!(
            matches!(lost, TapeError::Catalog(ref reason) if reason == &expected),
            "{lost}"
        );
        assert!(
            !trace.lock().unwrap()[before..]
                .iter()
                .any(|op| *op == opcode::WRITE_6),
            "exact original common DP must not be rewritten"
        );
        {
            let timing = timing.lock().unwrap();
            for command in &timing.as_ref().unwrap().1[before_timing..] {
                if command.cdb[0] == opcode::WRITE_FILEMARKS_6 {
                    assert_eq!(command.cdb, crate::scsi::cdb::write_filemarks(0));
                }
            }
        }
        let settled = catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap();
        assert_eq!(settled.generation, base.generation + 1);
        assert_eq!(
            catalog
                .pending_deferred_body(&serial, route, epoch, owner.volume, key)
                .await
                .unwrap(),
            None
        );
        for (request, _, _) in &originals {
            assert_eq!(
                catalog.active_upload_result(request, route).await.unwrap(),
                Some(PublishOutcome::AlreadyApplied(1))
            );
        }
        let before = trace.lock().unwrap().len();
        assert_eq!(
            catalog
                .fixture_checkpoint_common_typed_dp(&leader, route, epoch, key, &checked, false)
                .await
                .unwrap(),
            Some(settled)
        );
        assert_eq!(
            trace.lock().unwrap().len(),
            before,
            "retired original replay must not touch the tape"
        );
        drop(checked);
        catalog
            .fixture_common_settlement_corruption_refuses_ip(&leader, route, epoch, key)
            .await;
        drop(activity);
        assert!(
            !worker
                .checkpoint_pending_deferred_body(&mut active, &permit, || true)
                .await
                .unwrap()
        );
    } else {
        if home.is_some() {
            let count = trace.lock().unwrap().len();
            assert!(matches!(
                catalog
                    .writer_return_plan(
                        &serial,
                        route,
                        epoch,
                        owner.volume,
                        owner.claim.reservation()
                    )
                    .await
                    .unwrap(),
                crate::managed_catalog::WriterReturnPlan::Body(_)
            ));
            assert_eq!(trace.lock().unwrap().len(), count);
        }
        if !before_idle {
            if paged && shared_group {
                // A completed command on a sibling dispatcher invalidates the
                // local lane without changing the original FDB or tape body.
                reservation::verify_holder(&active.device, owner.claim.reservation()).unwrap();
                let sibling = active
                    .device
                    .for_same_device(Box::new(library.drive_as(0, u32::from(owner.claim.node))));
                sibling
                    .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 1000)
                    .unwrap()
                    .into_good()
                    .unwrap();
                assert!(active.device.guarded_handle_id().is_none());
            }
            assert!(
                worker
                    .checkpoint_pending_deferred_body(&mut active, &permit, || true)
                    .await
                    .unwrap()
            );
        }
    }
    if !before_idle {
        assert_eq!(active.pending_deferred_volume, None);
        if paged {
            assert!(
                catalog
                    .paged_append_predecessor(
                        &later_intent,
                        route,
                        epoch,
                        owner.claim.reservation()
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        if home.is_some() {
            let count = trace.lock().unwrap().len();
            assert!(matches!(
                catalog
                    .writer_return_plan(
                        &serial,
                        route,
                        epoch,
                        owner.volume,
                        owner.claim.reservation()
                    )
                    .await
                    .unwrap(),
                crate::managed_catalog::WriterReturnPlan::IpOnly
            ));
            assert_eq!(trace.lock().unwrap().len(), count);
        }
    }
    if matches!(
        home,
        Some(HomeReturnCase::SettledWriter | HomeReturnCase::SettledWriterTailConflict)
    ) {
        // A forced checkpoint can finish before the management task arrives.
        worker
            .checkpoint_ip_maintenance_if_due(&mut active, &permit, true, || true)
            .await
            .unwrap();
        assert!(matches!(
            catalog
                .writer_return_plan(
                    &serial,
                    route,
                    epoch,
                    owner.volume,
                    owner.claim.reservation()
                )
                .await
                .unwrap(),
            crate::managed_catalog::WriterReturnPlan::Settled
        ));
    }
    renew_scale_permit();
    let ip_recovery_start = if ip_catchup_fault {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        let key = owner.claim.reservation();
        let original_dp = library.cartridge(barcode).unwrap().partitions[1]
            .objects
            .clone();
        let before_fault = trace.lock().unwrap().len();
        // Fail after the fresh IP construct and both successful barriers.
        // The original sealed maintenance plan must stay outstanding until
        // cold media verification and VCI repair establish its exact result.
        faults.lock().unwrap().push(Fault {
            opcode: opcode::WRITE_ATTRIBUTE,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x29,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        let activity = permit.begin_device_activity(owner.claim.round).unwrap();
        let checked =
            Guard::new_bracketed_read(&active.device, || {
                futures_executor::block_on(tokio::task::unconstrained(
                    catalog.require_volume_writer(&serial, route, epoch, owner.volume),
                ))
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
                reservation::verify_holder_without_ua_retry(&active.device, key)
            });
        assert!(
            catalog
                .checkpoint_deferred_ip_maintenance(
                    &serial,
                    route,
                    epoch,
                    owner.volume,
                    key,
                    &checked
                )
                .await
                .is_err()
        );
        drop(checked);
        drop(activity);
        assert_eq!(
            trace.lock().unwrap()[before_fault..]
                .iter()
                .filter(|&&op| op == opcode::WRITE_6)
                .count(),
            1,
            "only the exact new IP Full was written before VCI failure"
        );
        assert_eq!(
            library.cartridge(barcode).unwrap().partitions[1].objects,
            original_dp
        );
        assert!(
            catalog
                .deferred_ip_maintenance_due(&serial, route, epoch, owner.volume, key, true)
                .await
                .unwrap()
        );
        Some(trace.lock().unwrap().len())
    } else {
        None
    };
    let measure_ip_catchup = paged
        && shared_group
        && range_group
        && !common_fault
        && !later_registration_fault
        && !shared_recovery
        && !prior_ip_debt
        && !ip_catchup_fault;
    if let Some(before_recovery) = ip_recovery_start {
        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
        worker
            .checkpoint_ip_maintenance_if_due(&mut active, &permit, true, || true)
            .await
            .unwrap();
        assert!(
            !trace.lock().unwrap()[before_recovery..].contains(&opcode::WRITE_6),
            "the same sealed IP after VCI failure must not be rewritten"
        );
        let commands = timing.lock().unwrap().take().unwrap().1;
        let label_locates = commands
            .iter()
            .filter(|command| command.cdb == crate::scsi::cdb::locate_16(0, 2, true, false))
            .count();
        eprintln!(
            "stored IP catch-up after VCI failure: {label_locates} cold label locates, no repeated WRITE"
        );
        assert!(
            label_locates >= 2,
            "stored IP plan must use cold physical recovery"
        );
    } else if paged && ((shared_group && range_group) || home.is_some()) {
        if let Some(home) = home {
            let (changer, request, plan) =
                joint_return::home_plan(&worker, &owner, &library, pool, barcode).await;
            let racing_seal = if home == HomeReturnCase::BeforeIdle {
                Some(
                    catalog
                        .fixture_periodic_before_return(&serial, route, owner.volume, epoch)
                        .await,
                )
            } else {
                None
            };
            catalog
                .admit_changer_move(&serial, route, &request)
                .await
                .unwrap();
            catalog
                .prepare_changer_move(&serial, route, changer, &request, &plan)
                .await
                .unwrap();
            if let Some(seal) = racing_seal {
                seal.await;
                let wrong_task = catalog.for_home_checkpoint(&owner, uuid::Uuid::new_v4());
                assert!(
                    wrong_task
                        .writer_return_plan(
                            &serial,
                            route,
                            epoch,
                            owner.volume,
                            owner.claim.reservation(),
                        )
                        .await
                        .is_err()
                );
            }
            let moves = library.move_commands();
            assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
            if home == HomeReturnCase::SettledWriterTailConflict {
                catalog
                    .fixture_conflict_append_tail(&serial, owner.volume, epoch)
                    .await;
                let before = trace.lock().unwrap().len();
                let result = worker.unload_for_move(&mut active, &permit).await;
                assert!(
                    !trace.lock().unwrap()[before..].iter().any(|op| matches!(
                        *op,
                        opcode::WRITE_6
                            | opcode::WRITE_FILEMARKS_6
                            | opcode::WRITE_ATTRIBUTE
                            | opcode::LOAD_UNLOAD
                    )),
                    "a conflicting DP EOD must prevent writes and UNLOAD"
                );
                assert!(result.is_err());
                assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                let pending = catalog
                    .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(pending.request.operation(), request.operation());
                assert!(!pending.settled && pending.unload_command.is_none());
                assert_eq!(library.move_commands(), moves);
                return;
            }
            if matches!(
                home,
                HomeReturnCase::SgIpHiddenTail
                    | HomeReturnCase::SgJointHiddenTail
                    | HomeReturnCase::SgIpChangedVcr
            ) {
                let media = library.clone();
                let id = barcode.to_owned();
                let changed_vcr = home == HomeReturnCase::SgIpChangedVcr;
                active.before_unload_capture = Some(Box::new(move || {
                    use crate::scsi::onboarding_test_fixture::LogicalObject;
                    let position = media.fixture_read_position(0);
                    assert!(media.with_cartridge_mut(&id, |tape| {
                        let dp = &mut tape.partitions[1];
                        assert_eq!(position, (1, dp.objects.len()));
                        if changed_vcr {
                            tape.vcr += 1;
                        } else {
                            // Keep both the SG head and the reported VCR unchanged.
                            dp.objects.push(LogicalObject::Record(b"new tail".to_vec()));
                            dp.flushed = dp.objects.len();
                        }
                    }));
                }));
                trace.lock().unwrap().clear();
                let result = worker.unload_for_move(&mut active, &permit).await;
                assert!(active.before_unload_capture.is_none());
                assert!(
                    !trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD),
                    "{result:?}"
                );
                let expected = if changed_vcr {
                    "归槽前 DP 卷尾 VCR 改变"
                } else {
                    "延迟正文恢复实际带位不同"
                };
                assert!(
                    matches!(result, Err(TapeError::ReadIntegrity(reason)) if reason == expected),
                    "{result:?}"
                );
                assert_eq!(moves, library.move_commands());
                let pending = catalog
                    .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(pending.request.operation(), request.operation());
                assert!(!pending.settled && pending.unload_command.is_none());
                assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                return;
            }
            if home == HomeReturnCase::FinalAttention {
                use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                let inject = faults.clone();
                active.before_unload_dispatch = Some(Box::new(move || {
                    inject.lock().unwrap().push(Fault {
                        opcode: opcode::PERSISTENT_RESERVE_IN,
                        after: 0,
                        remaining: 1,
                        action: FaultAction::CheckCondition {
                            sense_key: 6,
                            asc: 0x28,
                            ascq: 0,
                        },
                    });
                }));
                trace.lock().unwrap().clear();
                assert!(worker.unload_for_move(&mut active, &permit).await.is_err());
                assert!(active.before_unload_dispatch.is_none());
                assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                assert!(!trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                let pending = catalog
                    .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(pending.request.operation(), request.operation());
                assert!(!pending.settled && pending.unload_command.is_some());
                // An observation of a parked cartridge after the failed PR
                // must not certify a command the actor never submitted.
                faults.lock().unwrap().push(Fault {
                    opcode: opcode::TEST_UNIT_READY,
                    after: 0,
                    remaining: 1,
                    action: FaultAction::CheckCondition {
                        sense_key: 2,
                        asc: 4,
                        ascq: 2,
                    },
                });
                assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                assert!(!trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                let (_, scoped) = catalog
                    .reader_unload_boundary(&serial, owner.volume)
                    .await
                    .unwrap();
                assert!(!scoped);
                return;
            }
            if sg_joint
                || matches!(
                    home,
                    HomeReturnCase::Confirmed
                        | HomeReturnCase::Arrived
                        | HomeReturnCase::SettledWriter
                        | HomeReturnCase::BeforeIdle
                        | HomeReturnCase::Direct
                        | HomeReturnCase::Moved
                        | HomeReturnCase::SgSibling
                        | HomeReturnCase::SgRevalidated
                        | HomeReturnCase::SgLostAdmissionReply
                        | HomeReturnCase::SgAdmissionTailConflict
                        | HomeReturnCase::SgRegistrationChanged
                        | HomeReturnCase::ChangedSource
                        | HomeReturnCase::LostChangerPr
                )
            {
                library.enable_changer_pr();
                let robot = || library.changer_as(u32::from(changer.node));
                crate::scsi::reservation::fence(&robot(), changer.reservation()).unwrap();
                let poll = || {
                    crate::daemon::changer::fixture_home_poll(
                        worker.control.clone(),
                        owner.drive.clone(),
                        changer,
                        robot(),
                    )
                };
                let waiting_on_drive = |claim| {
                    catalog.changer_waits_for_drive(
                        &serial,
                        route,
                        claim,
                        Duration::from_millis(250),
                    )
                };
                assert!(waiting_on_drive(changer).await.unwrap());
                assert!(
                    !waiting_on_drive(DeviceClaim { node: 1, ..changer })
                        .await
                        .unwrap()
                );
                assert!(
                    !waiting_on_drive(DeviceClaim {
                        round: changer.round + 1,
                        ..changer
                    })
                    .await
                    .unwrap()
                );
                let waiting = Box::pin(poll()).await.unwrap();
                assert!(waiting.contains(&opcode::PERSISTENT_RESERVE_IN));
                assert!(
                    !waiting.contains(&opcode::READ_ELEMENT_STATUS),
                    "inventory before UNLOAD cannot authorize MOVE"
                );
                assert!(!waiting.contains(&opcode::MOVE_MEDIUM));
                if home == HomeReturnCase::LostChangerPr {
                    crate::scsi::reservation::release_and_unregister(
                        &robot(),
                        changer.reservation(),
                    )
                    .unwrap();
                    assert!(matches!(
                        Box::pin(poll()).await,
                        Err(crate::error::TapeError::OwnershipLost { .. })
                    ));
                    assert_eq!(moves, library.move_commands());
                    assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                    return;
                }
                let require_prepared_home = async || {
                    let pending = catalog
                        .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(pending.request.operation(), request.operation());
                    assert!(pending.ordinary_managed_home());
                };
                if home == HomeReturnCase::SgRegistrationChanged {
                    interrupt_in_controller.store(true, std::sync::atomic::Ordering::Release);
                    trace.lock().unwrap().clear();
                    let result = worker.unload_for_move(&mut active, &permit).await;
                    assert!(!interrupt_in_controller.load(std::sync::atomic::Ordering::Acquire));
                    let commands = trace.lock().unwrap().clone();
                    assert!(
                        !commands.iter().any(|op| matches!(
                            *op,
                            opcode::LOAD_UNLOAD
                                | opcode::LOCATE_16
                                | opcode::READ_6
                                | opcode::WRITE_6
                                | opcode::WRITE_ATTRIBUTE
                                | opcode::WRITE_FILEMARKS_6
                        )),
                        "{commands:x?}"
                    );
                    assert!(result.is_err(), "{result:?}");
                    // Preflight has not admitted UNLOAD. Preserve the prepared
                    // operation, without manufacturing a pending receipt.
                    require_prepared_home().await;
                    assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                    return;
                }
                let conflict = home == HomeReturnCase::SgAdmissionTailConflict;
                if conflict || home == HomeReturnCase::SgLostAdmissionReply {
                    let fault = worker.control.clone();
                    let original = plan.clone();
                    let volume = owner.volume;
                    active.lost_unload_admission_reply = Some(Box::pin(async move {
                        if conflict {
                            fault
                                .catalog
                                .fixture_conflict_append_tail(&fault.serial, volume, epoch)
                                .await;
                        } else {
                            fault
                                .catalog
                                .fixture_home_reservation(
                                    route.route.namespace,
                                    &fault.serial,
                                    &original,
                                    None,
                                )
                                .await;
                        }
                    }));
                    trace.lock().unwrap().clear();
                    let result = worker.unload_for_move(&mut active, &permit).await;
                    if conflict {
                        assert!(matches!(result, Err(TapeError::Catalog(_))), "{result:?}");
                    } else {
                        assert!(result.unwrap());
                    }
                    assert!(!trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                    let pending = catalog
                        .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(pending.request.operation(), request.operation());
                    assert!(pending.unload_command.is_some() && !pending.settled);
                    assert_eq!(catalog.fixture_confirmed_unload(volume).await, None);
                    assert_eq!(library.move_commands(), moves);
                    if !conflict {
                        catalog
                            .fixture_home_reservation(
                                route.route.namespace,
                                &serial,
                                &plan,
                                Some(barcode),
                            )
                            .await;
                    }
                    trace.lock().unwrap().clear();
                    assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                    require_prepared_home().await;
                    assert!(trace.lock().unwrap().is_empty());
                    catalog
                        .fixture_require_pending_unload(&serial, volume, request.operation())
                        .await;
                    if conflict {
                        // Resetting an unsent command cannot override a conflicting writer tail.
                        assert!(worker.unload_for_move(&mut active, &permit).await.is_err());
                        assert!(!trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                        assert_eq!(catalog.fixture_confirmed_unload(volume).await, None);
                        return;
                    }
                }
                if home == HomeReturnCase::SgRevalidated {
                    // A second initiator registers and leaves. The final holder,
                    // key and list are identical, but the PR generation changed.
                    for between_reads in [false, true] {
                        let interrupt = interrupt_in_controller.clone();
                        let other = library.drive_as(0, 991);
                        active.before_unload_dispatch = Some(Box::new(move || {
                            if between_reads {
                                interrupt.store(true, std::sync::atomic::Ordering::Release);
                            } else {
                                crate::scsi::reservation::fixture_cycle_registration(&other);
                            }
                        }));
                        trace.lock().unwrap().clear();
                        let result = worker.unload_for_move(&mut active, &permit).await;
                        assert!(
                            !trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD),
                            "registration change must stop UNLOAD before dispatch"
                        );
                        assert!(
                            matches!(result, Err(TapeError::ReadIntegrity(_))),
                            "{result:?}"
                        );
                        require_prepared_home().await;
                        assert!(
                            !interrupt_in_controller.load(std::sync::atomic::Ordering::Acquire)
                        );
                    }
                    // The simulator checks KEYS and RESERVATION separately.
                    // Disrupt the first PR check, then UNLOAD itself on replay.
                    for (skip, expected, abort) in [
                        (0, opcode::PERSISTENT_RESERVE_IN, false),
                        (2, opcode::LOAD_UNLOAD, false),
                        (1, opcode::PERSISTENT_RESERVE_IN, true),
                    ] {
                        if abort {
                            catalog.fixture_abort_home_reset(request.operation());
                        }
                        let path = path_change.clone();
                        active.before_unload_dispatch = Some(Box::new(move || {
                            path.store(skip + 1, std::sync::atomic::Ordering::Release);
                        }));
                        trace.lock().unwrap().clear();
                        let error = worker
                            .unload_for_move(&mut active, &permit)
                            .await
                            .unwrap_err();
                        assert_eq!(path_change.load(std::sync::atomic::Ordering::Acquire), 0);
                        assert!(!trace.lock().unwrap().contains(&opcode::LOAD_UNLOAD));
                        if abort {
                            let pending = catalog
                                .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                                .await
                                .unwrap()
                                .unwrap();
                            assert_eq!(pending.request.operation(), request.operation());
                            assert!(pending.phase == crate::managed_catalog::MovePhase::Unloading);
                            trace.lock().unwrap().clear();
                            // The reverse reservation can disappear or be disputed
                            // while the worker retries the original unsent reset.
                            for occupant in [None, Some("OTHER1L8")] {
                                catalog
                                    .fixture_home_reservation(
                                        route.route.namespace,
                                        &serial,
                                        &plan,
                                        occupant,
                                    )
                                    .await;
                                assert!(
                                    worker.unload_for_move(&mut active, &permit).await.unwrap()
                                );
                                let blocked = catalog
                                    .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                                    .await
                                    .unwrap()
                                    .unwrap();
                                assert_eq!(blocked.request.operation(), request.operation());
                                assert_eq!(blocked.unload_command, pending.unload_command);
                                assert!(!blocked.settled);
                                assert!(trace.lock().unwrap().is_empty());
                            }
                            catalog
                                .fixture_home_reservation(
                                    route.route.namespace,
                                    &serial,
                                    &plan,
                                    Some(barcode),
                                )
                                .await;
                            assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                            assert!(
                                trace.lock().unwrap().is_empty(),
                                "reset retry must only consult FDB"
                            );
                        } else {
                            assert!(
                                matches!(error, TapeError::SgPathRecheckedBeforeDispatch { opcode } if opcode == expected),
                                "expected local rejection before CDB {expected:#04x}, got {error:?}"
                            );
                        }
                        require_prepared_home().await;
                        catalog
                            .fixture_require_pending_unload(
                                &serial,
                                owner.volume,
                                request.operation(),
                            )
                            .await;
                    }
                }
                if matches!(
                    home,
                    HomeReturnCase::SgRevalidated | HomeReturnCase::SgLostAdmissionReply
                ) {
                    trace.lock().unwrap().clear();
                    assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                    let replay = trace.lock().unwrap().clone();
                    assert!(!replay.iter().any(|op| matches!(
                        *op,
                        opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                    )));
                    assert_eq!(
                        replay
                            .iter()
                            .filter(|&&op| op == opcode::LOAD_UNLOAD)
                            .count(),
                        1
                    );
                    assert_eq!(
                        catalog.fixture_confirmed_unload(owner.volume).await,
                        Some(request.operation())
                    );
                    return;
                }
                if matches!(
                    home,
                    HomeReturnCase::Direct | HomeReturnCase::Moved | HomeReturnCase::SgSibling
                ) {
                    // Leave the simulated drive at the opening mark as a final GET
                    // would, or one block short. Keep the post-MAM checks below.
                    let on_mark = home == HomeReturnCase::SgSibling;
                    let dp = crate::ltfs::mam::Mam::with_partition(&active.device, 1)
                        .read_vci_deferred()
                        .unwrap()
                        .unwrap();
                    TapeDrive::new(&active.device)
                        .deferred_locate(1, Some(dp.block - if on_mark { 1 } else { 2 }))
                        .unwrap();
                    *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
                    let sibling = || {
                        active.device.for_same_device(Box::new(
                            library
                                .drive_as(0, u32::from(owner.claim.node))
                                .fixture_sg_epoch(),
                        ))
                    };
                    let proof_at = Arc::new(std::sync::OnceLock::new());
                    let mut after = None;
                    if home == HomeReturnCase::SgSibling {
                        // Periodic DP already recorded this same generation.
                        // Require home to recreate the observation independently.
                        catalog
                            .fixture_forget_checkpoint_monitor(
                                &serial,
                                route,
                                barcode,
                                owner.volume,
                            )
                            .await;
                        assert!(
                            catalog
                                .active_tape_monitor(&serial, route, barcode)
                                .await
                                .unwrap()
                                .is_none()
                        );
                        let other = sibling();
                        after = Some(sibling());
                        let mark = proof_at.clone();
                        let samples = timing.clone();
                        active.before_unload_capture = Some(Box::new(move || {
                            mark.set(samples.lock().unwrap().as_ref().unwrap().1.len())
                                .unwrap();
                        }));
                        let renewal = permit.clone();
                        let round = owner.claim.round;
                        active.before_unload_dispatch = Some(Box::new(move || {
                            assert!(renewal.renew(
                                round,
                                Phase::Serving,
                                deadline + Duration::from_secs(1)
                            ));
                            assert!(
                                matches!(
                                    TapeDrive::new(&other).deferred_locate(0, Some(2)),
                                    Err(TapeError::Refused { .. })
                                ),
                                "sibling must not move the loaded tape during admission"
                            );
                        }));
                    }
                    if home == HomeReturnCase::Moved {
                        let other = library.drive_as(0, u32::from(owner.claim.node));
                        active.before_unload_dispatch = Some(Box::new(move || {
                            TapeDrive::new(&other).deferred_locate(1, None).unwrap();
                        }));
                    }
                    let result = worker.unload_for_move(&mut active, &permit).await;
                    let commands = timing.lock().unwrap().take().unwrap().1;
                    let initial = commands
                        .iter()
                        .take_while(|cmd| cmd.cdb[0] != opcode::READ_6)
                        .map(|cmd| cmd.cdb[0])
                        .filter(|&op| matches!(op, opcode::READ_POSITION | opcode::LOCATE_16))
                        .collect::<Vec<_>>();
                    if on_mark {
                        assert_eq!(initial, [opcode::READ_POSITION]);
                    } else {
                        assert_eq!(
                            initial,
                            [
                                opcode::READ_POSITION,
                                opcode::LOCATE_16,
                                opcode::READ_POSITION
                            ]
                        );
                    }
                    let mut path = commands
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                        .map(|entry| entry.cdb[3])
                        .collect::<Vec<_>>();
                    path.dedup();
                    if let Some(other) = after {
                        assert!(active.before_unload_dispatch.is_none());
                        // Only the boundary and position pre-checks, each using
                        // KEYS + RESERVATION. Recording the index is FDB-only.
                        let next = &commands[*proof_at.get().unwrap()..];
                        let first_position = next
                            .iter()
                            .position(|cmd| cmd.cdb[0] == opcode::READ_POSITION)
                            .unwrap();
                        assert_eq!(
                            next[..first_position]
                                .iter()
                                .map(|cmd| cmd.cdb[0])
                                .collect::<Vec<_>>(),
                            [opcode::PERSISTENT_RESERVE_IN; 4]
                        );
                        let monitor = catalog
                            .active_tape_monitor(&serial, route, barcode)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(monitor.volume, owner.volume);
                        assert_eq!(monitor.verified_generation, Some(dp.generation));
                        // The lease ends with this attempt, not the permission round.
                        reservation::verify_holder_without_ua_retry(
                            &other,
                            owner.claim.reservation(),
                        )
                        .unwrap();
                        let mam = commands
                            .iter()
                            .rposition(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
                            .unwrap();
                        let mut tail = &commands[mam + 1..];
                        for partition in [0, 1] {
                            let begin = tail
                                .iter()
                                .position(|cmd| cmd.cdb[0] == opcode::LOCATE_16)
                                .unwrap();
                            assert_eq!(tail[begin].cdb[3], partition);
                            let eod = tail
                                .iter()
                                .position(|cmd| {
                                    cmd.cdb == crate::scsi::cdb::locate_eod_16(partition)
                                })
                                .unwrap();
                            let reads = &tail[begin + 1..eod];
                            assert_eq!(
                                reads
                                    .iter()
                                    .filter(|cmd| cmd.cdb[0] == opcode::READ_6)
                                    .count(),
                                3
                            );
                            assert!(reads.iter().any(|cmd| cmd.cdb[0] == opcode::READ_6
                                && cmd.transferred_bytes.is_some_and(|n| n > 0)));
                            tail = &tail[eod + 1..];
                        }
                        assert!(
                            tail.iter()
                                .any(|cmd| cmd.cdb == crate::scsi::cdb::load_unload(false))
                        );
                        assert_eq!(path, [1, 0, 1], "SG must still verify the DP after MAM");
                    } else {
                        assert_eq!(path, [1, 0]);
                    }
                    let sent = commands
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::LOAD_UNLOAD)
                        .count();
                    if home == HomeReturnCase::Moved {
                        assert!(active.before_unload_dispatch.is_none());
                        assert_eq!(sent, 0, "changed physical position after admission");
                        assert!(result.is_err());
                        assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                        assert_eq!(library.move_commands(), moves);
                        // Only the executor that knows dispatch was never
                        // attempted can return to the original preflight.
                        let retry = catalog
                            .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                            .await
                            .unwrap()
                            .unwrap();
                        assert!(retry.ordinary_managed_home());
                        assert_eq!(retry.request.operation(), request.operation());
                        catalog
                            .fixture_require_pending_unload(
                                &serial,
                                owner.volume,
                                request.operation(),
                            )
                            .await;
                        // A paused and resumed preflight is the same loaded
                        // writer. Neither transition may erase the pending proof.
                        for paused in [true, false] {
                            catalog
                                .set_drive_identity_wait(
                                    &serial,
                                    route,
                                    &owner,
                                    retry.recall_mount,
                                    paused,
                                )
                                .await
                                .unwrap();
                            catalog
                                .fixture_require_pending_unload(
                                    &serial,
                                    owner.volume,
                                    request.operation(),
                                )
                                .await;
                        }
                        // A second interference after check_dispatch is a
                        // controller rejection, not an ambiguous device error.
                        interrupt_in_controller.store(true, std::sync::atomic::Ordering::Release);
                        assert!(matches!(
                            worker.unload_for_move(&mut active, &permit).await,
                            Err(TapeError::UnloadNotDispatched)
                        ));
                        assert_eq!(library.move_commands(), moves);
                        catalog
                            .fixture_require_pending_unload(
                                &serial,
                                owner.volume,
                                request.operation(),
                            )
                            .await;
                        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
                        assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                        let replay = timing.lock().unwrap().take().unwrap().1;
                        for partition in [0, 1] {
                            assert!(replay.iter().any(|entry| entry.cdb
                                == crate::scsi::cdb::locate_16(partition, 2, true, false)));
                        }
                        assert!(!replay.iter().any(|entry| matches!(
                            entry.cdb[0],
                            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                        )));
                        assert_eq!(
                            replay
                                .iter()
                                .filter(|entry| entry.cdb[0] == opcode::LOAD_UNLOAD)
                                .count(),
                            1
                        );
                        assert_eq!(
                            catalog.fixture_confirmed_unload(owner.volume).await,
                            Some(request.operation())
                        );
                    } else {
                        assert!(result.unwrap());
                        assert_eq!(sent, 1);
                        assert_eq!(
                            catalog.fixture_confirmed_unload(owner.volume).await,
                            Some(request.operation())
                        );
                    }
                    return;
                }
                let pending_wake = if sg_joint
                    || matches!(
                        home,
                        HomeReturnCase::Confirmed
                            | HomeReturnCase::Arrived
                            | HomeReturnCase::BeforeIdle
                            | HomeReturnCase::SettledWriter
                    ) {
                    let wake = Box::new(
                        crate::daemon::changer::FixtureHomeWait::begin(
                            worker.control.clone(),
                            owner.drive.clone(),
                            changer,
                            robot(),
                        )
                        .await
                        .unwrap(),
                    );
                    assert!(
                        catalog
                            .subscribe_home_return(
                                &serial,
                                route,
                                DeviceClaim {
                                    round: changer.round + 1,
                                    ..changer
                                },
                                &request
                            )
                            .await
                            .unwrap()
                            .is_none()
                    );
                    Some(wake)
                } else {
                    None
                };
                let before = trace.lock().unwrap().len();
                if home == HomeReturnCase::BeforeIdle {
                    // A periodic turn selected before the original return
                    // entered Prepared must yield instead of sealing DP only.
                    assert!(
                        worker
                            .checkpoint_pending_deferred_body(&mut active, &permit, || true)
                            .await
                            .unwrap()
                    );
                    // In-place refresh also starts with DP only but cannot
                    // treat a lost turn as a completed forced checkpoint.
                    let busy = worker
                        .checkpoint_ip_maintenance_if_due(&mut active, &permit, true, || true)
                        .await
                        .unwrap_err();
                    assert!(matches!(busy, TapeError::MaintenanceBusy { .. }), "{busy}");
                    assert!(!reservation::ownership_lost(&busy));
                    assert!(
                        !trace.lock().unwrap()[before..]
                            .iter()
                            .any(|op| matches!(*op, opcode::WRITE_6 | opcode::WRITE_ATTRIBUTE)),
                        "periodic checkpoint sealed after home preparation"
                    );
                }
                use crate::scsi::onboarding_test_fixture::Fault;
                let original_leader = || async {
                    catalog
                        .pending_deferred_body(
                            &serial,
                            route,
                            epoch,
                            owner.volume,
                            owner.claim.reservation(),
                        )
                        .await
                        .unwrap()
                        .unwrap()
                };
                let read_fault = home.joint_read_fault();
                let cancelled = home == HomeReturnCase::SgJointCancelled;
                if cancelled || home == HomeReturnCase::SgJointConfirmed {
                    let leader = original_leader().await;
                    if cancelled {
                        let (notify, reached) = tokio::sync::oneshot::channel();
                        active.before_unload_receipt = Some(notify);
                        tokio::select! {
                            result = Box::pin(worker.unload_for_move(&mut active, &permit)) =>
                                panic!("did not reach UNLOAD confirmation: {result:?}"),
                            result = reached => result.unwrap(),
                        }
                    } else {
                        assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                    }
                    assert_eq!(
                        trace.lock().unwrap()[before..]
                            .iter()
                            .filter(|&&op| op == opcode::LOAD_UNLOAD)
                            .count(),
                        1
                    );
                    assert_eq!(library.move_commands(), moves);
                    let pending = catalog
                        .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(pending.request.operation(), request.operation());
                    let command = pending.unload_command.unwrap();
                    assert_eq!(pending.settled, !cancelled);
                    assert_eq!(waiting_on_drive(changer).await.unwrap(), cancelled);
                    if cancelled {
                        catalog
                            .fixture_require_pending_unload(
                                &serial,
                                owner.volume,
                                request.operation(),
                            )
                            .await;
                    }
                    assert_eq!(
                        catalog.fixture_confirmed_unload(owner.volume).await,
                        (!cancelled).then_some(request.operation())
                    );
                    let sealed = catalog.fixture_joint_plan(&leader).await;
                    assert_eq!(ActiveIndexIdentity::from(sealed.base), base);
                    let head = catalog
                        .observed_active_volume_index(&serial, owner.volume)
                        .await
                        .unwrap();
                    assert_eq!(head, ActiveIndexIdentity::from(sealed.dp));
                    permit.close(owner.claim.round);
                    drop(active);
                    active =
                        Box::pin(joint_return::recover_unload(&worker, &library, &owner)).await;
                    let resumed = catalog
                        .pending_drive_unload(&serial, route, &owner.drive, active.claim)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(resumed.unload_command, Some(command));
                    assert_eq!(resumed.request.operation(), request.operation());
                    assert_eq!(catalog.fixture_joint_plan(&leader).await, sealed);
                    assert_eq!(
                        catalog
                            .observed_active_volume_index(&serial, owner.volume)
                            .await
                            .unwrap(),
                        head
                    );
                    assert_eq!(
                        catalog
                            .reader_unload_boundary(&serial, owner.volume)
                            .await
                            .unwrap(),
                        (head, !cancelled)
                    );
                    if cancelled {
                        catalog
                            .fixture_require_no_unload_evidence(owner.volume)
                            .await;
                    }
                } else if read_fault.is_some()
                    || matches!(
                        home,
                        HomeReturnCase::SgJointHandoff | HomeReturnCase::SgJointLabelConflict
                    )
                {
                    if let Some(fault) = &read_fault {
                        // Both labels, three IP reads and the DP opening mark precede DP XML.
                        faults.lock().unwrap().push(Fault {
                            opcode: opcode::READ_6,
                            after: 6,
                            remaining: 1,
                            action: fault.action.clone(),
                        });
                    } else if home == HomeReturnCase::SgJointLabelConflict {
                        use crate::scsi::onboarding_test_fixture::LogicalObject;
                        assert!(library.with_cartridge_mut(barcode, |tape| {
                            let LogicalObject::Record(bytes) = &mut tape.partitions[1].objects[2]
                            else {
                                panic!("missing DP label")
                            };
                            let mut altered = crate::ltfs::label::LtfsLabel::parse(bytes).unwrap();
                            altered.creator.push_str("-conflict");
                            *bytes = altered.to_xml().unwrap().to_vec();
                        }));
                    } else {
                        let permissions = permit.clone();
                        active.before_unload_capture =
                            Some(Box::new(move || permissions.close(owner.claim.round)));
                    }
                    let leader = original_leader().await;
                    let error = worker
                        .unload_for_move(&mut active, &permit)
                        .await
                        .unwrap_err();
                    assert!(reservation::ownership_lost(&error), "{error:?}");
                    let sent = trace.lock().unwrap()[before..].to_vec();
                    assert_eq!(
                        sent.iter()
                            .filter(|&&op| op == opcode::WRITE_ATTRIBUTE)
                            .count(),
                        2
                    );
                    assert!(!sent.contains(&opcode::LOAD_UNLOAD));
                    assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                    assert_eq!(moves, library.move_commands());
                    let head = catalog
                        .observed_active_volume_index(&serial, owner.volume)
                        .await
                        .unwrap();
                    if home != HomeReturnCase::SgJointHandoff {
                        assert_eq!(head, base);
                        let expected = if home == HomeReturnCase::SgJointLabelConflict {
                            5
                        } else {
                            7
                        };
                        assert_eq!(
                            sent.iter().filter(|&&op| op == opcode::READ_6).count(),
                            expected
                        );
                    } else {
                        assert!(active.before_unload_capture.is_none());
                        assert!(!permit.allows(owner.claim.round, Phase::Serving));
                        assert_eq!(head.generation, base.generation + 1);
                    }
                    if home == HomeReturnCase::SgJointLabelConflict {
                        return;
                    }
                    let pending = catalog
                        .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(pending.request.operation(), request.operation());
                    assert!(!pending.settled);
                    if let Some(fault) = &read_fault {
                        assert!(active.suspended.is_some());
                        assert_eq!(active.device.commands_confirmed(), !fault.unknown);
                    }
                    permit.close(owner.claim.round);
                    drop(active);
                    let sealed = catalog.fixture_joint_plan(&leader).await;
                    assert_eq!(ActiveIndexIdentity::from(sealed.base), base);
                    let Some(resumed) = Box::pin(joint_return::takeover(
                        &worker, &library, &owner, read_fault, &sealed,
                    ))
                    .await
                    else {
                        assert_eq!(
                            catalog
                                .observed_active_volume_index(&serial, owner.volume)
                                .await
                                .unwrap(),
                            base
                        );
                        assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
                        assert!(waiting_on_drive(changer).await.unwrap());
                        assert_eq!(moves, library.move_commands());
                        assert_eq!(catalog.fixture_joint_plan(&leader).await, sealed);
                        return;
                    };
                    active = resumed;
                    let recovered = catalog
                        .observed_active_volume_index(&serial, owner.volume)
                        .await
                        .unwrap();
                    assert_eq!(recovered.generation, base.generation + 1);
                    assert_eq!(recovered, ActiveIndexIdentity::from(sealed.dp));
                    assert_eq!(catalog.fixture_joint_plan(&leader).await, sealed);
                    if home == HomeReturnCase::SgJointHandoff {
                        assert_eq!(
                            recovered, head,
                            "a settled checkpoint must not change on takeover"
                        );
                    }
                } else if before_idle {
                    if home == HomeReturnCase::SgHomeAfterGet {
                        active.before_unload_capture = Some(Box::new(|| {
                            panic!("GET must invalidate the original writer proof")
                        }));
                    }
                    *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
                    assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                    let confirmed = catalog.fixture_confirmed_unload(owner.volume).await;
                    assert_eq!(confirmed, Some(request.operation()));
                    let trace = trace.lock().unwrap();
                    let writes = trace[before..]
                        .iter()
                        .filter(|&&op| op == opcode::WRITE_ATTRIBUTE)
                        .count();
                    assert_eq!(writes, 2, "one VCI pair for an unsealed forced return");
                    if home == HomeReturnCase::SgHomeAfterGet {
                        assert!(active.before_unload_capture.is_some());
                    } else if sg_joint {
                        let (_, commands) = timing.lock().unwrap().take().unwrap();
                        let mut path = commands
                            .iter()
                            .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                            .map(|entry| entry.cdb[3])
                            .collect::<Vec<_>>();
                        path.dedup();
                        assert_eq!(path, [1, 0, 1], "one trip to IP and one return to DP");
                        let mam = commands
                            .iter()
                            .rposition(|entry| entry.cdb[0] == opcode::WRITE_ATTRIBUTE)
                            .unwrap();
                        let mut part = 0;
                        let mut reads = Vec::new();
                        for command in &commands[mam + 1..] {
                            match command.cdb[0] {
                                opcode::LOCATE_16 => part = command.cdb[3],
                                opcode::READ_6 => reads.push(part),
                                _ => {}
                            }
                        }
                        assert_eq!(
                            reads,
                            [0, 0, 0, 0, 1, 1, 1, 1],
                            "read each label, opening mark, XML and closing mark once"
                        );
                        let barriers = commands
                            .iter()
                            .filter(|entry| {
                                entry.cdb[0] == opcode::WRITE_FILEMARKS_6
                                    && entry.cdb[2..5] == [0; 3]
                            })
                            .count();
                        assert_eq!(barriers, 2, "one confirmed barrier per construct");
                    }
                } else {
                    assert!(worker.unload_for_move(&mut active, &permit).await.unwrap());
                }
                if home == HomeReturnCase::SettledWriter {
                    assert!(!trace.lock().unwrap()[before..].iter().any(|op| matches!(
                        *op,
                        opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
                    )));
                }
                let pending = catalog
                    .pending_drive_unload(&serial, route, &owner.drive, active.claim)
                    .await
                    .unwrap()
                    .unwrap();
                if pending_wake.is_some() {
                    assert!(
                        catalog
                            .subscribe_home_return(&serial, route, changer, &request)
                            .await
                            .unwrap()
                            .is_none()
                    );
                }
                assert!(!waiting_on_drive(changer).await.unwrap());
                assert!(pending.settled);
                assert_eq!(library.loaded_barcode(0).as_deref(), Some(barcode));
                assert_eq!(
                    catalog.fixture_confirmed_unload(owner.volume).await,
                    (!cancelled).then_some(request.operation())
                );
                if sg_joint
                    || matches!(
                        home,
                        HomeReturnCase::Arrived
                            | HomeReturnCase::BeforeIdle
                            | HomeReturnCase::SettledWriter
                    )
                {
                    let commands = Box::pin(pending_wake.unwrap().confirm_arrival())
                        .await
                        .unwrap();
                    Box::pin(joint_return::require_home_arrival(
                        &worker, &library, changer, barcode, &request, &plan, &commands,
                    ))
                    .await;
                    if cancelled {
                        catalog
                            .fixture_require_no_unload_evidence(owner.volume)
                            .await;
                    }
                    assert_eq!(library.move_commands(), moves + 1);
                    assert_eq!(
                        catalog.fixture_confirmed_unload(owner.volume).await,
                        (!cancelled).then_some(request.operation())
                    );
                    return;
                }
                // A new occupant after the wait invalidates the original
                // destination. Polling must sample again and withhold MOVE.
                library
                    .insert_cartridge(
                        crate::scsi::onboarding_test_fixture::SimCartridge::blank(
                            "NEW001L8",
                            8 << 30,
                        ),
                        0,
                    )
                    .unwrap();
                if home == HomeReturnCase::ChangedSource {
                    // Another actor put the original in a different slot
                    // and loaded NEW001L8, leaving the home slot vacant.
                    let raw = robot();
                    let mut other = crate::changer::commands::MediumChanger::new(&raw);
                    other.load_address_map().unwrap();
                    other
                        .move_medium(plan.source.address, plan.map.storage_start + 1)
                        .unwrap();
                    // The replacement is unthreaded and accessible.
                    // Neither Access=0 nor an occupied slot may mask a
                    // missing source barcode check.
                    library.set_quirks(crate::scsi::onboarding_test_fixture::SimQuirks {
                        changer_leaves_drive_unthreaded: true,
                        ..Default::default()
                    });
                    other
                        .move_medium(plan.destination.address, plan.source.address)
                        .unwrap();
                    let inventory = other.read_all_status().unwrap();
                    assert!(inventory.iter().any(|e| e.address == plan.source.address
                        && e.accessible == Some(true)
                        && e.volume_tag.as_deref() == Some("NEW001L8")));
                    assert!(
                        inventory
                            .iter()
                            .any(|e| e.address == plan.destination.address && !e.full)
                    );
                    assert_eq!(library.move_commands(), moves + 2);
                }
                let before_poll = library.move_commands();
                let settled = match pending_wake {
                    Some(wake) => Box::pin(wake.resume()).await.unwrap(),
                    None => Box::pin(poll()).await.unwrap(),
                };
                assert!(settled.contains(&opcode::READ_ELEMENT_STATUS));
                assert!(!settled.contains(&opcode::MOVE_MEDIUM));
                assert_eq!(before_poll, library.move_commands());
                return;
            }
            let handoff = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
            let mark = handoff.clone();
            let log = trace.clone();
            let sibling = active
                .device
                .for_same_device(Box::new(library.drive_as(0, u32::from(owner.claim.node))));
            active.before_unload_capture = Some(Box::new(move || {
                sibling
                    .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 1000)
                    .unwrap()
                    .into_good()
                    .unwrap();
                mark.store(
                    log.lock().unwrap().len(),
                    std::sync::atomic::Ordering::Release,
                );
            }));
            let result = worker.unload_for_move(&mut active, &permit).await;
            assert!(result.is_err(), "lost checkpoint must stop unloading");
            let start = handoff.load(std::sync::atomic::Ordering::Acquire);
            assert_ne!(start, usize::MAX, "fault injection not reached");
            assert!(!trace.lock().unwrap()[start..].iter().any(|&op| matches!(
                op,
                opcode::LOCATE_16
                    | opcode::LOAD_UNLOAD
                    | opcode::WRITE_6
                    | opcode::WRITE_FILEMARKS_6
                    | opcode::WRITE_ATTRIBUTE
            )));
            assert_eq!(moves, library.move_commands());
            let pending = catalog
                .pending_drive_unload(&serial, route, &owner.drive, owner.claim)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pending.request.operation(), request.operation());
            assert!(!pending.settled && pending.unload_command.is_none());
            assert_eq!(catalog.fixture_confirmed_unload(owner.volume).await, None);
            return;
        }
        // Actual unload preflight on the freshly settled heterogeneous prefix.
        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
        let index = worker
            .verify_unload_for(
                &mut active,
                &permit,
                owner.volume,
                Some(epoch),
                None,
                if measure_ip_catchup {
                    super::mount::ReturnPurpose::Measure
                } else {
                    super::mount::ReturnPurpose::Other
                },
            )
            .await
            .unwrap()
            .unwrap()
            .index;
        assert_eq!(index.generation, base.generation + 1);
        let (_, commands) = timing.lock().unwrap().take().unwrap();
        let locates = commands
            .iter()
            .filter(|command| command.cdb[0] == opcode::LOCATE_16)
            .collect::<Vec<_>>();
        let label_locates = locates
            .iter()
            .filter(|command| command.cdb == crate::scsi::cdb::locate_16(0, 2, true, false))
            .count();
        let partition_changes = locates
            .windows(2)
            .filter(|pair| pair[0].cdb[3] != pair[1].cdb[3])
            .count();
        let diagnostic = format!(
            "forced IP catch-up: {label_locates} label locates, {} total LOCATE, {partition_changes} partition changes",
            locates.len()
        );
        if measure_ip_catchup {
            eprintln!("{diagnostic}");
            assert!(
                label_locates <= 1 && partition_changes <= 3 && locates.len() <= 42,
                "{diagnostic}"
            );
        }
        let last_mam = commands
            .iter()
            .rposition(|entry| entry.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .expect("forced IP must seal MAM");
        if measure_ip_catchup {
            let dp_ends = commands[last_mam + 1..]
                .iter()
                .filter(|entry| entry.cdb == crate::scsi::cdb::locate_eod_16(1))
                .count();
            assert_eq!(dp_ends, 1, "unload should reuse the verified DP end");
        }
        let repeated_mounts = commands[last_mam + 1..]
            .iter()
            .filter(|entry| entry.cdb == crate::scsi::cdb::locate_16(0, 2, true, false))
            .count();
        assert_eq!(
            repeated_mounts, 0,
            "successful forced checkpoint must not repeat its mount before unload"
        );
        let eod = TapeDrive::new(&active.device)
            .read_known_position()
            .unwrap()
            .block_number;
        assert!(
            catalog
                .verify_settled_writer_boundary(&serial, route, epoch, index, eod + 1)
                .await
                .is_err(),
            "a different physical EOD must not admit unloading"
        );
        let proof = CompletedCheckpointBoundary::capture(&active, index, epoch).unwrap();
        assert!(proof.matches(&active, epoch, owner.volume, proof.session));
        assert!(
            CompletedCheckpointBoundary::require_continuity(&active, index, epoch, false).is_err()
        );
        let sibling = active
            .device
            .for_same_device(Box::new(library.drive_as(0, u32::from(owner.claim.node))));
        sibling
            .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 1000)
            .unwrap()
            .into_good()
            .unwrap();
        assert!(!proof.matches(&active, epoch, owner.volume, proof.session));
        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
        assert!(
            CompletedCheckpointBoundary::require_continuity(&active, index, epoch, true).is_err()
        );
        assert!(timing.lock().unwrap().take().unwrap().1.is_empty());
        // A later preflight without a same-turn checkpoint proof must perform
        // the original physical mount, independently of the prior result.
        *timing.lock().unwrap() = Some((Instant::now(), Vec::new()));
        assert_eq!(
            worker
                .verify_unload_source(&mut active, &permit, owner.volume, Some(epoch), None)
                .await
                .unwrap(),
            Some(index)
        );
        let (_, commands) = timing.lock().unwrap().take().unwrap();
        assert!(
            commands
                .iter()
                .any(|entry| { entry.cdb == crate::scsi::cdb::locate_16(0, 2, true, false) })
        );
        assert!(!commands.iter().any(|entry| matches!(
            entry.cdb[0],
            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
        )));
    } else {
        worker
            .checkpoint_ip_maintenance_if_due(&mut active, &permit, true, || true)
            .await
            .unwrap();
    }
    let mounted = LtfsVolume::mount(&active.device).unwrap();
    if shared_group && range_group {
        assert_eq!(originals.len(), 22);
    }
    if (shared_group && range_group) || scale {
        // One common physical generation covers all body cohorts.
        for partition in [&mounted.recovery().dp, &mounted.recovery().ip] {
            let index = &partition.last_index.as_ref().unwrap().index;
            assert_eq!(index.generation, base.generation + 1);
            assert!(!index.incremental);
        }
    }
    for (request, size, byte) in originals {
        if scheduled
            && ((byte == 0 && (automatic.is_none() || member_count > 1))
                || (range_group && byte == later_byte)
                || (shared_group && matches!(byte, 0x31..=0x33 | 0x55))
                || (shared_group && range_group && byte == 0x61))
        {
            assert_eq!(
                mounted
                    .index()
                    .find_file(&request.ltfs_path().unwrap())
                    .unwrap()
                    .xattr("tapers.s3.headers"),
                Some(header.as_str())
            );
        }
        let mut data = Vec::new();
        mounted
            .read_file_to_writer(&request.ltfs_path().unwrap(), &mut data)
            .unwrap();
        if range_group && byte == later_byte {
            assert_eq!(data, fixture_range_original_data(size, byte));
        } else {
            assert_eq!(data, vec![byte; size]);
        }
        assert_eq!(
            catalog.active_upload_result(&request, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    }
}

#[cfg(all(test, feature = "fdb"))]
async fn fixture_paged_shared_after_ip_debt(
    worker: &Worker,
    active: &mut ActiveDrive,
    permit: &Permission,
    library: &crate::scsi::onboarding_test_fixture::SimLibrary,
    owner: &DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    barcode: &str,
    seed_only: bool,
    read_hop: Option<ReadHopFixture>,
    faults: &std::sync::Arc<std::sync::Mutex<Vec<crate::scsi::onboarding_test_fixture::Fault>>>,
    timing: &crate::scsi::onboarding_test_fixture::SimTimingHandle,
) {
    use crate::daemon::executor::write_queue::{AdaptiveQueue, UploadWindow, WriteArrival};
    use crate::managed_catalog::ContentDigest;
    use sha2::{Digest, Sha256};
    let catalog = &worker.control.catalog;
    let serial = &worker.control.serial;
    let route = worker.control.route;
    let initial = catalog
        .observed_active_volume_index(serial, owner.volume)
        .await
        .unwrap();
    let ip = library.cartridge(barcode).unwrap().partitions[0]
        .objects
        .clone();
    let mut base = initial;
    for (ordinal, size, range) in [
        (0, 8 << 20, false),
        (1, 32 << 20, true),
        (2, 412 << 10, false),
        (3, 150 << 10, false),
    ] {
        let data = if range {
            fixture_range_original_data(size, 0x55)
        } else {
            vec![0x71; size]
        };
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let request = catalog
            .prepare_active_upload(
                serial,
                route,
                epoch,
                barcode,
                &ActiveUploadSpec {
                    pool_id: pool,
                    path: format!("/paged-ip-debt-{ordinal}").into_bytes(),
                    operation_id: uuid::Uuid::new_v4(),
                    expected_version: None,
                    size: size as u64,
                    digest: ContentDigest::Sha256(digest),
                },
            )
            .await
            .unwrap()
            .request();
        let lanes = if range {
            crate::managed_catalog::MAX_RANGE_PARTS
        } else {
            0
        };
        if range {
            let parts = data
                .chunks_exact(size / lanes)
                .enumerate()
                .map(|(n, part)| {
                    let start = n * part.len();
                    crate::managed_catalog::OriginalRangePart {
                        start: start as u64,
                        end: (start + part.len()) as u64,
                        digest: Sha256::digest(part).into(),
                    }
                })
                .collect::<Vec<_>>();
            catalog
                .remember_range_plan(route, &request, &parts)
                .await
                .unwrap();
        }
        let window = UploadWindow::acquire(lanes).unwrap();
        let (body, sender) = WriteBody::stream_with_window(window.clone());
        let producer = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(async {
                    let data = bytes::Bytes::from(data);
                    let input = if range {
                        crate::daemon::http::catalog::fixture_range_body_with_window(
                            data, window, lanes,
                        )
                    } else {
                        axum::body::Body::from(data)
                    };
                    crate::daemon::http::receive_stream(
                        input,
                        sender,
                        size as u64,
                        digest,
                        Duration::from_secs(60),
                    )
                    .await
                    .unwrap();
                });
        });
        // A short shared member must have reached verified EOF before the
        // queue chooses it. Larger direct bodies retain bounded backpressure.
        let producer = if size < 512 << 10 {
            producer.join().unwrap();
            None
        } else {
            Some(producer)
        };
        body.prime_direct().unwrap();
        let mut writes = vec![QueuedWrite {
            request: request.clone(),
            queue: WriteArrival {
                independent: true,
                parent_plan_free: true,
                at: Instant::now(),
            },
            body,
            reply: mpsc::channel().0,
        }];
        let (_send, receive) = mpsc::channel();
        let mut state = AdaptiveQueue::default();
        let mut queue = RollingWriteQueue::new(
            &receive,
            &mut state,
            Default::default(),
            (owner.claim.round, epoch),
        );
        let put_start = timing.lock().unwrap().as_ref().unwrap().1.len();
        let result =
            Box::pin(worker.write_group(active, permit, &mut writes, Some(&mut queue))).await;
        assert!(
            matches!(result.as_deref(), Ok([Ok(1)])),
            "original {ordinal}: {result:?}"
        );
        if let Some(producer) = producer {
            producer.join().unwrap();
        }
        assert!(
            active
                .deferred_session
                .as_ref()
                .is_some_and(|session| session.is_paged())
        );
        assert_eq!(
            catalog.active_upload_result(&request, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
        if let Some(ReadHopFixture::AfterDp(case)) = read_hop {
            use crate::scsi::cdb::opcode;
            use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
            use std::io::Read;
            let dp_start = timing.lock().unwrap().as_ref().unwrap().1.len();
            assert!(
                worker
                    .checkpoint_pending_deferred_body(active, permit, || true)
                    .await
                    .unwrap()
            );
            assert_eq!(
                catalog
                    .observed_active_volume_index(serial, owner.volume)
                    .await
                    .unwrap()
                    .generation,
                initial.generation + 1
            );
            match case {
                AfterDp::Current => {}
                AfterDp::Sibling => {
                    let sibling = active.device.for_same_device(Box::new(
                        library.drive_as(0, u32::from(owner.claim.node)),
                    ));
                    sibling
                        .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 1000)
                        .unwrap()
                        .into_good()
                        .unwrap();
                }
                AfterDp::VcrChanged => {
                    assert!(library.with_cartridge_mut(barcode, |cart| cart.vcr += 1));
                }
                AfterDp::UnitAttention(after) => faults.lock().unwrap().push(Fault {
                    opcode: opcode::PERSISTENT_RESERVE_IN,
                    action: FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x28,
                        ascq: 0,
                    },
                    after,
                    remaining: 1,
                }),
                AfterDp::LegacyPr => faults.lock().unwrap().push(Fault {
                    opcode: opcode::PERSISTENT_RESERVE_IN,
                    action: FaultAction::CheckCondition {
                        sense_key: 5,
                        asc: 0x24,
                        ascq: 0,
                    },
                    after: 6,
                    remaining: 1,
                }),
                AfterDp::UnknownPr => faults.lock().unwrap().push(Fault {
                    opcode: opcode::PERSISTENT_RESERVE_IN,
                    action: FaultAction::HostError(3),
                    after: 0,
                    remaining: 1,
                }),
                AfterDp::Reset => library.reset_drive(0),
            }
            let get_start = timing.lock().unwrap().as_ref().unwrap().1.len();
            worker
                .read_drive(Some(active), owner.claim.round, owner.volume, None)
                .await
                .unwrap();
            let path = crate::managed_catalog::pool_catalog_path(
                pool,
                request.ltfs_path().unwrap().as_bytes(),
            )
            .unwrap();
            let _activity = permit.begin_device_activity(active.claim.round).unwrap();
            let tracked = crate::daemon::executor::monitor::Tracked::new(&active.device, "read");
            let result = worker
                .reader_on(&tracked, active.claim, permit)
                .read_loaded_with_session(
                    owner,
                    &path,
                    pool,
                    worker.files.spool_dir(),
                    (&mut active.read_session, active.recalled_label.take()),
                    Some((request.file_id, 1)),
                )
                .await;
            worker
                .note_catalog_read(
                    owner,
                    permit,
                    &active.device,
                    &tracked,
                    matches!(result, Ok(Some(_))),
                )
                .await;
            let timing = timing.lock().unwrap();
            let commands = &timing.as_ref().unwrap().1;
            let get = &commands[get_start..];
            for (step, trace) in [
                ("PUT", &commands[put_start..dp_start]),
                ("DP", &commands[dp_start..get_start]),
                ("GET", get),
            ] {
                eprintln!(
                    "{step} CDB trace: {}",
                    serde_json::to_string(trace).unwrap()
                );
            }
            assert!(!get.iter().any(|entry| matches!(
                entry.cdb[0],
                opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
            )));
            if case == AfterDp::LegacyPr {
                let pr = get
                    .iter()
                    .filter(|e| e.cdb[0] == opcode::PERSISTENT_RESERVE_IN)
                    .map(|e| e.cdb[1])
                    .collect::<Vec<_>>();
                let first = pr.iter().position(|&action| action == 3).unwrap();
                assert_eq!(&pr[first..first + 3], &[3, 0, 1]);
                assert!(!pr[first + 1..].contains(&3));
            }
            if matches!(case, AfterDp::UnknownPr | AfterDp::Reset) {
                assert!(result.is_err(), "uncertain drive or lost PR must fail GET");
                assert_eq!(get[0].cdb[0], opcode::PERSISTENT_RESERVE_IN);
                assert_eq!(get.len(), 1, "no diagnostic PR after a failed command");
                return;
            }
            if matches!(case, AfterDp::UnitAttention(1..)) {
                assert!(
                    result.is_err(),
                    "the checkpoint label became stale during GET admission"
                );
                assert!(
                    !get.iter()
                        .any(|entry| matches!(entry.cdb[0], opcode::LOCATE_16 | opcode::READ_6))
                );
                return;
            }
            let mut bytes = Vec::new();
            result
                .unwrap()
                .expect("published version")
                .read_to_end(&mut bytes)
                .unwrap();
            assert_eq!(Sha256::digest(&bytes)[..], digest);
            let expected: &[u8] = if case == AfterDp::Current {
                &[1]
            } else {
                &[0, 1]
            };
            assert_eq!(
                get.iter()
                    .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                    .map(|entry| entry.cdb[3])
                    .collect::<Vec<_>>(),
                expected,
                "only a current label may skip the IP label LOCATE"
            );
            return;
        }
        if ordinal == 0 || ordinal == 2 {
            let deferred_at = timing.lock().unwrap().as_ref().unwrap().1.len();
            assert!(
                worker
                    .checkpoint_pending_deferred_body(active, permit, || {
                        // Keep admitting until the new plan has verified the
                        // physical EOD. Then a foreground request arrives
                        // before the plan can be sealed or write an index.
                        !timing.lock().unwrap().as_ref().unwrap().1[deferred_at..]
                            .iter()
                            .any(|entry| entry.cdb == crate::scsi::cdb::locate_eod_16(1))
                    })
                    .await
                    .unwrap()
            );
            assert!(
                active.deferred_session.as_ref().is_some_and(|session| {
                    session
                        .paged_route_witness(&active.device, active.claim.reservation())
                        .is_some()
                }),
                "pre-seal foreground admission must retain the verified paged session"
            );
            let policy = catalog
                .active_pool_for_route(serial, route, pool)
                .await
                .unwrap()
                .unwrap();
            let candidate = catalog
                .loaded_write_candidate(serial, route, &owner.drive, &policy)
                .await
                .unwrap()
                .expect("foreground PUT must still route to the retained paged session");
            assert_eq!(candidate.owner, *owner);
            assert_eq!(candidate.writer_epoch, Some(epoch));
            assert_eq!(
                candidate.paged_continuation,
                Some(active.shared_records_qualified)
            );
            assert!(
                timing.lock().unwrap().as_ref().unwrap().1[deferred_at..]
                    .iter()
                    .all(|entry| !matches!(
                        entry.cdb[0],
                        crate::scsi::cdb::opcode::READ_6
                            | crate::scsi::cdb::opcode::WRITE_6
                            | crate::scsi::cdb::opcode::WRITE_FILEMARKS_6
                    ))
            );
            assert_eq!(
                catalog
                    .observed_active_volume_index(serial, owner.volume)
                    .await
                    .unwrap(),
                base
            );
            if let Some(read_hop) = read_hop.filter(|_| ordinal == 0) {
                use std::io::Read;
                let get_begin = timing.lock().unwrap().as_ref().unwrap().1.len();
                worker
                    .read_drive(Some(active), owner.claim.round, owner.volume, None)
                    .await
                    .unwrap();
                let path = crate::managed_catalog::pool_catalog_path(
                    pool,
                    request.ltfs_path().unwrap().as_bytes(),
                )
                .unwrap();
                let _activity = permit.begin_device_activity(active.claim.round).unwrap();
                let read_start = active.device.session_epoch();
                let mut saved = active.read_session.take();
                let label = active.recalled_label.take();
                if read_hop == ReadHopFixture::Failed {
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    faults.lock().unwrap().push(Fault {
                        opcode: crate::scsi::cdb::opcode::READ_6,
                        action: FaultAction::CheckCondition {
                            sense_key: 3,
                            asc: 0x11,
                            ascq: 0,
                        },
                        after: 0,
                        remaining: 1,
                    });
                }
                let (file, observed_epoch) = {
                    let observer = (read_hop != ReadHopFixture::Baseline)
                        .then(|| active.checkpoint_read_session.as_ref())
                        .flatten()
                        .and_then(|session| session.observe(&active.device));
                    if observer.is_some()
                        && let Some(saved) = saved.as_mut()
                    {
                        saved.clear_checkpoint_read_proof();
                    }
                    let device: &dyn ScsiTransport = observer
                        .as_ref()
                        .map_or(&active.device, |observer| observer as &dyn ScsiTransport);
                    let tracked = crate::daemon::executor::monitor::Tracked::new(device, "read");
                    let file = worker
                        .reader_on(&tracked, active.claim, permit)
                        .read_loaded_with_session(
                            owner,
                            &path,
                            pool,
                            worker.files.spool_dir(),
                            (&mut saved, label),
                            Some((request.file_id, 1)),
                        )
                        .await;
                    (
                        file,
                        observer
                            .as_ref()
                            .and_then(|observer| observer.observed_epoch()),
                    )
                };
                let success = matches!(&file, Ok(Some(_)));
                assert_eq!(success, read_hop != ReadHopFixture::Failed);
                active.finish_catalog_read(saved, read_start, route, success);
                active.finish_checkpoint_read(route, observed_epoch, success);
                assert_eq!(
                    active.checkpoint_read_session.is_some(),
                    matches!(
                        read_hop,
                        ReadHopFixture::Complete
                            | ReadHopFixture::Stale
                            | ReadHopFixture::ReanchorFault
                            | ReadHopFixture::PositionFault
                            | ReadHopFixture::Yield
                    )
                );
                if matches!(
                    read_hop,
                    ReadHopFixture::Complete | ReadHopFixture::Baseline
                ) {
                    let timing = timing.lock().unwrap();
                    let get_commands = &timing.as_ref().unwrap().1[get_begin..];
                    eprintln!(
                        "GET CDB trace: {:?}",
                        get_commands
                            .iter()
                            .map(|entry| (
                                &entry.cdb,
                                entry.requested_bytes,
                                entry.status,
                                entry.transferred_bytes,
                            ))
                            .collect::<Vec<_>>()
                    );
                }
                if read_hop == ReadHopFixture::Stale {
                    // A sibling dispatch invalidates the receipt while the
                    // physical body and FDB prefix stay unchanged.
                    let sibling = active.device.for_same_device(Box::new(
                        library.drive_as(0, u32::from(owner.claim.node)),
                    ));
                    sibling
                        .execute_no_data(&crate::scsi::cdb::test_unit_ready(), 1000)
                        .unwrap()
                        .into_good()
                        .unwrap();
                    assert!(active.device.guarded_handle_id().is_none());
                }
                if let Ok(Some(mut file)) = file {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes).unwrap();
                    assert_eq!(bytes, vec![0x71; size]);
                }
                if read_hop == ReadHopFixture::Yield {
                    drop(_activity);
                    let start = timing.lock().unwrap().as_ref().unwrap().1.len();
                    let reanchored = || {
                        timing.lock().unwrap().as_ref().unwrap().1[start..]
                            .iter()
                            .any(|entry| entry.cdb == crate::scsi::cdb::locate_eod_16(1))
                    };
                    assert!(
                        worker
                            .checkpoint_pending_deferred_body(active, permit, || !reanchored())
                            .await
                            .unwrap()
                    );
                    assert!(reanchored());
                    assert!(active.deferred_session.is_none());
                    assert!(!active.paged_route_advertised);
                } else if matches!(
                    read_hop,
                    ReadHopFixture::ReanchorFault | ReadHopFixture::PositionFault
                ) {
                    use crate::scsi::cdb::opcode;
                    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
                    drop(_activity);
                    let key = active.claim.reservation();
                    let leader = catalog
                        .pending_deferred_body(serial, route, epoch, owner.volume, key)
                        .await
                        .unwrap()
                        .unwrap();
                    let published = catalog
                        .published_paged_deferred_group(&leader, route, epoch, key)
                        .await
                        .unwrap();
                    let prior_objects = library.cartridge(barcode).unwrap();
                    let before = timing.lock().unwrap().as_ref().unwrap().1.len();
                    let sealed = read_hop == ReadHopFixture::PositionFault;
                    let command = if sealed {
                        crate::scsi::cdb::read_position().to_vec()
                    } else {
                        crate::scsi::cdb::locate_eod_16(1).to_vec()
                    };
                    faults.lock().unwrap().push(Fault {
                        opcode: command[0],
                        action: FaultAction::HostError(0x03),
                        after: u32::from(sealed),
                        remaining: 1,
                    });
                    let error = worker
                        .checkpoint_pending_deferred_body(active, permit, || true)
                        .await
                        .unwrap_err();
                    assert!(
                        matches!(error, TapeError::OwnershipLost { .. }),
                        "{error:?}"
                    );
                    assert!(
                        faults.lock().unwrap().is_empty(),
                        "the original checkpoint must reach fault injection"
                    );
                    let restriction = catalog
                        .active_drive_write_restrictions(serial, route, &owner.drive)
                        .await
                        .unwrap();
                    assert_eq!(restriction["device"]["fault"], "unknown");
                    assert_eq!(
                        restriction["device"]["evidence"]["cdb"],
                        serde_json::json!(command)
                    );
                    assert!(
                        !catalog
                            .drive_path_write_eligible(
                                serial,
                                route,
                                &owner.drive,
                                owner.claim.node
                            )
                            .await
                            .unwrap()
                    );
                    assert_eq!(
                        catalog.active_upload_result(&request, route).await.unwrap(),
                        Some(PublishOutcome::AlreadyApplied(1))
                    );
                    assert_eq!(
                        catalog
                            .observed_active_volume_index(serial, owner.volume)
                            .await
                            .unwrap(),
                        base
                    );
                    let after = catalog
                        .published_paged_deferred_group(&leader, route, epoch, key)
                        .await;
                    if sealed {
                        // An issued plan blocks further continuation of the original prefix.
                        assert!(matches!(after, Err(CatalogError::Corrupt(_))));
                        assert_eq!(
                            catalog
                                .pending_deferred_body(serial, route, epoch, owner.volume, key)
                                .await
                                .unwrap(),
                            Some(leader)
                        );
                    } else {
                        assert!(
                            published == after.unwrap(),
                            "failure cannot change the original published body proof"
                        );
                    }
                    let current = library.cartridge(barcode).unwrap();
                    for partition in 0..2 {
                        assert_eq!(
                            current.partitions[partition].objects,
                            prior_objects.partitions[partition].objects
                        );
                    }
                    assert!(
                        timing.lock().unwrap().as_ref().unwrap().1[before..]
                            .iter()
                            .all(|entry| !matches!(
                                entry.cdb[0],
                                opcode::WRITE_6
                                    | opcode::WRITE_FILEMARKS_6
                                    | opcode::WRITE_ATTRIBUTE
                            )),
                        "failed original position verification must not issue any writes"
                    );
                    return;
                }
            }
            let before = timing.lock().unwrap().as_ref().unwrap().1.len();
            assert!(
                worker
                    .checkpoint_pending_deferred_body(active, permit, || true)
                    .await
                    .unwrap()
            );
            {
                use crate::scsi::cdb::opcode;
                let timing = timing.lock().unwrap();
                let commands = &timing.as_ref().unwrap().1[before..];
                let after_write = commands
                    .iter()
                    .rposition(|entry| entry.cdb[0] == opcode::WRITE_6)
                    .unwrap()
                    + 1;
                let later = &commands[after_write..];
                let prior = &commands[..after_write];
                {
                    let mut histogram = std::collections::BTreeMap::new();
                    for command in commands {
                        let opcode = format!("0x{:02x}", command.cdb[0]);
                        *histogram.entry(opcode).or_insert(0usize) += 1;
                    }
                    let mut partition = 1;
                    let mut locates = 0;
                    let mut crosses = 0;
                    for command in commands
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                    {
                        locates += 1;
                        if command.cdb[1] & 2 != 0 && partition != command.cdb[3] {
                            crosses += 1;
                            partition = command.cdb[3];
                        }
                    }
                    let reads = prior
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::READ_6)
                        .count();
                    eprintln!(
                        "DP checkpoint commands={} LOCATE={} cross-partition={} pre-WRITE READ_6={} ordinal={ordinal} opcodes={histogram:?}",
                        commands.len(),
                        locates,
                        crosses,
                        reads
                    );
                }
                if ordinal == 2
                    || (ordinal == 0 && read_hop.is_none_or(|hop| hop == ReadHopFixture::Complete))
                {
                    assert_eq!(
                        prior
                            .iter()
                            .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                            .count(),
                        1,
                        "retained checkpoint must locate the original DP EOD only once"
                    );
                    assert_eq!(
                        prior
                            .iter()
                            .filter(|entry| entry.cdb[0] == opcode::READ_POSITION)
                            .count(),
                        2,
                        "check actual EOD and final position immediately before opening filemark"
                    );
                    assert!(
                        !prior.iter().any(|command| command.cdb[0] == opcode::READ_6),
                        "continuous paged checkpoint must retain original body and index evidence"
                    );
                    assert!(
                        !prior.iter().any(|command| {
                            command.cdb[0] == opcode::LOCATE_16 && command.cdb[3] == 0
                        }),
                        "continuous paged DP checkpoint must not visit IP"
                    );
                } else if ordinal == 0 {
                    assert!(
                        prior.iter().any(|command| command.cdb[0] == opcode::READ_6),
                        "stale or failed read proof must fall back to original physical verification"
                    );
                }
                let original_eod = prior
                    .iter()
                    .rposition(|entry| entry.cdb == crate::scsi::cdb::locate_eod_16(1))
                    .expect("fresh append must locate actual old EOD before index WRITE");
                assert!(
                    prior[original_eod + 1..]
                        .iter()
                        .any(|entry| entry.cdb[0] == opcode::READ_POSITION
                            && entry.status == Some(0))
                );
                assert!(
                    prior[original_eod + 1..]
                        .iter()
                        .filter(|entry| matches!(
                            entry.cdb[0],
                            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6
                        ))
                        .all(|entry| entry.status == Some(0)
                            && entry.transferred_bytes == Some(entry.requested_bytes))
                );
                let reposition = later
                    .iter()
                    .position(|entry| entry.cdb[0] == opcode::LOCATE_16)
                    .unwrap();
                let barrier = later[..reposition]
                    .iter()
                    .rposition(|entry| {
                        entry.cdb == crate::scsi::cdb::write_filemarks(0) && entry.status == Some(0)
                    })
                    .expect("fresh append requires actual barrier before readback");
                assert!(
                    later[barrier + 1..reposition]
                        .iter()
                        .any(|entry| entry.cdb[0] == opcode::READ_POSITION
                            && entry.status == Some(0)),
                    "fresh append must verify its actual end after barrier before readback"
                );
                let mut partition = 1;
                let mut locates = 0;
                let mut crosses = 0;
                for command in later
                    .iter()
                    .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                {
                    locates += 1;
                    if command.cdb[1] & 2 != 0 && partition != command.cdb[3] {
                        crosses += 1;
                        partition = command.cdb[3];
                    }
                }
                eprintln!("fresh DP after WRITE: {locates} LOCATE, {crosses} cross-partition");
                assert!(
                    later.iter().any(|entry| entry.cdb[0] == opcode::READ_6),
                    "fresh DP index must be read back"
                );
                assert_eq!(
                    locates, 1,
                    "fresh successful DP append should only locate its index for independent readback"
                );
                assert!(
                    !later
                        .iter()
                        .any(|entry| entry.cdb[0] == opcode::LOCATE_16 && entry.cdb[3] == 0),
                    "fresh DP checkpoint must not revisit retained IP after index WRITE: {:?}",
                    later
                        .iter()
                        .filter(|entry| entry.cdb[0] == opcode::LOCATE_16)
                        .map(|entry| &entry.cdb)
                        .collect::<Vec<_>>()
                );
            }
            let previous = base;
            base = catalog
                .observed_active_volume_index(serial, owner.volume)
                .await
                .unwrap();
            assert_eq!(base.generation, previous.generation + 1);
            assert_eq!(
                library.cartridge(barcode).unwrap().partitions[0].objects,
                ip
            );
            if seed_only {
                return;
            }
        } else {
            assert_eq!(
                catalog
                    .observed_active_volume_index(serial, owner.volume)
                    .await
                    .unwrap(),
                base
            );
        }
    }
}

#[cfg(all(test, feature = "fdb"))]
fn fixture_range_original_data(size: usize, first: u8) -> Vec<u8> {
    let part = size / crate::managed_catalog::MAX_RANGE_PARTS;
    (0..crate::managed_catalog::MAX_RANGE_PARTS)
        .flat_map(|ordinal| std::iter::repeat_n(first + ordinal as u8, part))
        .collect()
}

#[cfg(all(test, feature = "fdb"))]
async fn fixture_qualified_route_http(
    worker: Worker,
    active: ActiveDrive,
    permit: Arc<Permission>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    owner: DriveReadOwner,
    epoch: u64,
    pool: uuid::Uuid,
    barcode: &str,
    base: ActiveIndexIdentity,
    trace: Arc<std::sync::Mutex<Vec<u8>>>,
    clean_start: bool,
    concurrent: bool,
    short_first: Option<bool>,
) {
    use axum::body::Body;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;
    use sha2::{Digest, Sha256};
    let catalog = worker.control.catalog.clone();
    let serial = worker.control.serial.clone();
    let route = worker.control.route;
    let (send, requests) = mpsc::channel();
    let (node, _events) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    worker.files.set_permission(permit.clone());
    let local = u64::from(owner.claim.node);
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: local,
            executor: Some(super::super::state::Executor {
                node: local,
                term: 1,
                round: owner.claim.round,
                fenced: true,
            }),
            executor_ready: true,
            ..Default::default()
        })),
        files: worker.files.clone(),
        exec: Mutex::new(send.clone()),
        node: Mutex::new(node),
        client_addrs: Default::default(),
        wait_timeout: Duration::from_secs(120),
    });
    let drive = DriveHandle {
        library: serial.clone(),
        drive: owner.drive.clone(),
        context: context.clone(),
        read_control: Some(worker.control.clone()),
    };
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let s3 = TowerToHyperService::new(super::super::http::s3::drive_write_router(
        catalog.clone(),
        routes.clone(),
        context,
        Default::default(),
        vec![drive.clone()],
        Default::default(),
    ));
    let native = TowerToHyperService::new(
        super::super::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            routes,
            Default::default(),
            Default::default(),
            vec![drive],
            Default::default(),
        )
        .unwrap(),
    );
    let bucket = super::super::http::s3::bucket_name(&serial, &pool.to_string());
    if !clean_start {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = polls.clone();
        let short = bytes::Bytes::from(vec![0x71; 512 << 10]);
        let short_sha = format!("{:x}", Sha256::digest(&short));
        let short_len = short.len();
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            s3.call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("/{bucket}/qualified-ineligible"))
                    .header("content-length", short_len)
                    .header("x-amz-content-sha256", short_sha)
                    .body(Body::from_stream(futures_util::stream::once(async move {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<_, std::io::Error>(short)
                    })))
                    .unwrap(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(requests.try_recv().is_err());
    }
    let data = bytes::Bytes::from(vec![0x7a; 8 << 20]);
    let sha = format!("{:x}", Sha256::digest(&data));
    let query = format!(
        "pool={pool}&path={}",
        URL_SAFE_NO_PAD.encode("/qualified-native")
    );
    let response = native.call(axum::http::Request::builder().method("POST")
        .uri(format!("/v1/fdb/uploads/{serial}/prepare?{query}"))
        .body(Body::from(serde_json::json!({"operation": uuid::Uuid::new_v4(), "size": data.len(), "previous": null, "barcode": barcode, "sha256": sha}).to_string())).unwrap()).await.unwrap();
    assert_eq!(response.status(), 200);
    let prepared: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let start = trace.lock().unwrap().len();
    let observed_library = library.clone();
    let before_records = observed_library.cartridge(barcode).unwrap().partitions[1]
        .objects
        .len();
    let initiator = u32::from(owner.claim.node);
    let actor = std::thread::Builder::new()
        .name("qualified-paged-http".into())
        .stack_size(32 << 20)
        .spawn(move || {
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                Ok(Box::new(library.drive_as(0, initiator)))
            });
            worker.run(open, requests, ready, Some((permit, active)));
        })
        .unwrap();
    initialized
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let uri = format!("/{bucket}/qualified-s3");
    let make_native = |body| {
        native.call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/v1/fdb/files/{serial}?{query}"))
                .header("content-length", data.len())
                .header("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap())
                .body(body)
                .unwrap(),
        )
    };
    let make_s3 = |body| {
        s3.call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(&uri)
                .header("content-length", data.len())
                .header("x-amz-content-sha256", &sha)
                .body(body)
                .unwrap(),
        )
    };
    if let Some(native_short) = short_first {
        use crate::scsi::cdb::opcode;
        use futures_util::StreamExt;
        let short = bytes::Bytes::from(vec![0x71; 173]);
        let short_sha = format!("{:x}", Sha256::digest(&short));
        let short_query = format!(
            "pool={pool}&path={}",
            URL_SAFE_NO_PAD.encode("/qualified-short")
        );
        let short_uri = format!("/{bucket}/qualified-short");
        let operation = uuid::Uuid::new_v4();
        let original = if native_short {
            let response = native.call(axum::http::Request::builder()
                .method("POST").uri(format!("/v1/fdb/uploads/{serial}/prepare?{short_query}"))
                .body(Body::from(serde_json::json!({"operation": operation, "size": short.len(), "previous": null, "barcode": barcode, "sha256": short_sha}).to_string())).unwrap()).await.unwrap();
            assert_eq!(response.status(), 200);
            let prepared: serde_json::Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 8192)
                    .await
                    .unwrap(),
            )
            .unwrap();
            prepared["metadata"].as_str().unwrap().to_owned()
        } else {
            // Fail before verified EOF with the same operation identity. The
            // exact original must remain reusable by the public S3 path.
            let response = s3
                .call(
                    axum::http::Request::builder()
                        .method("PUT")
                        .uri(&short_uri)
                        .header("content-length", short.len())
                        .header("x-amz-content-sha256", &short_sha)
                        .header("x-tapers-operation", operation.to_string())
                        .body(Body::from(short.slice(..1)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            assert!(!trace.lock().unwrap()[start..].contains(&opcode::WRITE_6));
            response.headers()["x-tapers-fdb-write"]
                .to_str()
                .unwrap()
                .to_string()
        };
        let release = Arc::new(tokio::sync::Notify::new());
        let polling = Arc::new(tokio::sync::Notify::new());
        let first_gate = polling.clone();
        let final_gate = release.clone();
        // Force the real receive frame budget to coalesce the complete
        // short record into its already charged owned transfer. Then hold the
        // final bytes so dispatch cannot race verified EOF.
        let first_frames = (0..128)
            .map(|offset| Ok::<_, std::io::Error>(short.slice(offset..offset + 1)))
            .collect::<Vec<_>>();
        let rest = short.slice(128..);
        let slow_body = Body::from_stream(futures_util::stream::iter(first_frames).chain(
            futures_util::stream::once(async move {
                first_gate.notify_one();
                final_gate.notified().await;
                Ok::<_, std::io::Error>(rest)
            }),
        ));
        let mut upload = Box::pin(if native_short {
            native.call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("/v1/fdb/files/{serial}?{short_query}"))
                    .header("content-length", short.len())
                    .header("x-tapers-fdb-write", &original)
                    .body(slow_body)
                    .unwrap(),
            )
        } else {
            s3.call(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(&short_uri)
                    .header("content-length", short.len())
                    .header("x-amz-content-sha256", &short_sha)
                    .header("x-tapers-operation", operation.to_string())
                    .body(slow_body)
                    .unwrap(),
            )
        });
        tokio::select! {
            response = &mut upload => panic!("short request finished before first frame: {:?}", response.unwrap().status()),
            result = tokio::time::timeout(Duration::from_secs(30), polling.notified()) => result.unwrap(),
        }
        tokio::select! {
            response = &mut upload => panic!("short request finished before EOF: {:?}", response.unwrap().status()),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {},
        }
        assert!(!trace.lock().unwrap()[start..].contains(&opcode::WRITE_6));
        release.notify_one();
        let response = upload.await.unwrap();
        let status = response.status();
        if !native_short {
            assert_eq!(
                response.headers()["x-tapers-fdb-write"].to_str().unwrap(),
                original
            );
        }
        let detail = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, if native_short { 201 } else { 200 }, "{detail:?}");
        let policy = catalog
            .active_pool_for_route(&serial, route, pool)
            .await
            .unwrap()
            .unwrap();
        let candidate = catalog
            .loaded_write_candidate(&serial, route, &owner.drive, &policy)
            .await
            .unwrap()
            .expect("public short root preserves paged continuation");
        assert!(candidate.pending);
        assert_eq!(candidate.paged_continuation, Some(true));
        let aligned = if native_short {
            make_s3(Body::from(data.clone())).await.unwrap()
        } else {
            make_native(Body::from(data.clone())).await.unwrap()
        };
        let status = aligned.status();
        let detail = axum::body::to_bytes(aligned.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(status, if native_short { 200 } else { 201 }, "{detail:?}");
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        let commands = trace.lock().unwrap()[start..].to_vec();
        assert_eq!(
            commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
            5
        );
        assert_eq!(
            commands
                .iter()
                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                .count(),
            2
        );
        assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
        let cartridge = observed_library.cartridge(barcode).unwrap();
        let records = &cartridge.partitions[1].objects[before_records..];
        assert_eq!(records.len(), 17);
        assert_eq!(
            records[0],
            crate::scsi::onboarding_test_fixture::LogicalObject::Record(short.to_vec())
        );
        let aligned_uri = if native_short {
            uri.clone()
        } else {
            format!("/{bucket}/qualified-native")
        };
        for (read_uri, expected) in [(&short_uri, &short), (&aligned_uri, &data)] {
            let response = s3
                .call(
                    axum::http::Request::builder()
                        .uri(read_uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                axum::body::to_bytes(response.into_body(), expected.len())
                    .await
                    .unwrap(),
                *expected
            );
        }
        let (done, stopped) = mpsc::channel();
        send.send(ExecRequest::Shutdown { done: Some(done) })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(120)).unwrap();
        actor.join().unwrap();
        return;
    }
    let (response, queued_s3) = if concurrent {
        use crate::scsi::cdb::opcode;
        use futures_util::StreamExt;
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let first_part = data.slice(..4 << 20);
        let second_part = data.slice(4 << 20..);
        let mut first = Box::pin(make_native(Body::from_stream(
            futures_util::stream::once(async move { Ok::<_, std::io::Error>(first_part) }).chain(
                futures_util::stream::once(async move {
                    gate.notified().await;
                    Ok::<_, std::io::Error>(second_part)
                }),
            ),
        )));
        let wait_for_first_write = async {
            while !trace.lock().unwrap()[start..].contains(&opcode::WRITE_6) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            response = &mut first => panic!("first PUT completed before input gate: {:?}", response.unwrap().status()),
            result = tokio::time::timeout(Duration::from_secs(30), wait_for_first_write) => result.unwrap(),
        }
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = polls.clone();
        let second_data = data.clone();
        let mut second = Box::pin(make_s3(Body::from_stream(futures_util::stream::once(
            async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok::<_, std::io::Error>(second_data)
            },
        ))));
        let wait_for_queue = async {
            while polls.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            response = &mut first => panic!("first PUT completed before input gate: {:?}", response.unwrap().status()),
            response = &mut second => panic!("second PUT rejected before first completed: {:?}", response.unwrap().status()),
            result = tokio::time::timeout(Duration::from_secs(20), wait_for_queue) => result.unwrap(),
        }
        assert!(!trace.lock().unwrap()[start..].contains(&opcode::WRITE_FILEMARKS_6));
        release.notify_one();
        let (first, second) = tokio::join!(first, second);
        (first.unwrap(), Some(second.unwrap()))
    } else {
        (make_native(Body::from(data.clone())).await.unwrap(), None)
    };
    let status = response.status();
    let detail = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 201, "{detail:?}");
    let policy = catalog
        .active_pool_for_route(&serial, route, pool)
        .await
        .unwrap()
        .unwrap();
    let selected = catalog
        .loaded_write_candidate(&serial, route, &owner.drive, &policy)
        .await
        .unwrap()
        .expect("next exact qualified head");
    assert_eq!(selected.writer_epoch, Some(epoch));
    let response = match queued_s3 {
        Some(response) => response,
        None => make_s3(Body::from(data.clone())).await.unwrap(),
    };
    let status = response.status();
    let detail = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 200, "{detail:?}");
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap(),
        base
    );
    let commands = trace.lock().unwrap()[start..].to_vec();
    use crate::scsi::cdb::opcode;
    assert_eq!(
        commands.iter().filter(|&&op| op == opcode::WRITE_6).count(),
        8
    );
    assert_eq!(
        commands
            .iter()
            .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
            .count(),
        2
    );
    assert!(!commands.contains(&opcode::WRITE_ATTRIBUTE));
    let response = s3
        .call(
            axum::http::Request::builder()
                .uri(&uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), data.len())
            .await
            .unwrap(),
        data
    );
    assert!(
        catalog
            .loaded_write_candidate(&serial, route, &owner.drive, &policy)
            .await
            .unwrap()
            .is_none(),
        "read admission must invalidate retained paged route before moving tape"
    );
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    actor.join().unwrap();
}

#[cfg(all(test, feature = "fdb"))]
async fn fixture_terminal_upload_routing(
    catalog: Arc<crate::managed_catalog::ManagedCatalog>,
    route: crate::managed_catalog::ActiveLibraryRoute,
    serial: &str,
    owner: &DriveReadOwner,
    pool: uuid::Uuid,
    barcode: &str,
    files: Arc<FileService>,
    permit: Arc<Permission>,
    library: crate::scsi::onboarding_test_fixture::SimLibrary,
    alternate: (DriveReadOwner, u64),
) {
    use axum::body::Body;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use hyper::service::Service;
    use hyper_util::service::TowerToHyperService;
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (send, executions) = mpsc::channel();
    let (node, _events) = mpsc::channel();
    let serial = serial.to_owned();
    let local = u64::from(owner.claim.node);
    files.set_permission(permit);
    let context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: local,
            executor: Some(super::super::state::Executor {
                node: local,
                term: 1,
                round: owner.claim.round,
                fenced: true,
            }),
            executor_ready: true,
            ..Default::default()
        })),
        files,
        exec: Mutex::new(send),
        node: Mutex::new(node),
        client_addrs: Default::default(),
        wait_timeout: Duration::from_secs(2),
    });
    let single_drive = DriveHandle {
        library: serial.clone(),
        drive: owner.drive.clone(),
        context: context.clone(),
        read_control: Some(DeviceCatalog {
            catalog: catalog.clone(),
            serial: serial.clone(),
            route,
            storage: Default::default(),
        }),
    };
    let drives = vec![single_drive.clone()];
    let routes = std::collections::BTreeMap::from([(serial.clone(), route)]);
    let s3 = TowerToHyperService::new(super::super::http::s3::drive_write_router(
        catalog.clone(),
        routes.clone(),
        context.clone(),
        Default::default(),
        drives.clone(),
        Default::default(),
    ));
    let native = TowerToHyperService::new(
        super::super::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            routes.clone(),
            Default::default(),
            Default::default(),
            drives,
            Default::default(),
        )
        .unwrap(),
    );
    let polls = Arc::new(AtomicUsize::new(0));
    let data = bytes::Bytes::from(vec![0; 512 << 10]);
    let sha = format!("{:x}", Sha256::digest(&data));
    let body = || {
        let data = data.clone();
        let polls = polls.clone();
        Body::from_stream(futures_util::stream::once(async move {
            polls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, std::io::Error>(data)
        }))
    };
    let bucket = super::super::http::s3::bucket_name(&serial, &pool.to_string());
    let response = s3
        .call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/{bucket}/terminal-s3"))
                .header("content-length", data.len())
                .header("x-amz-content-sha256", &sha)
                .header("expect", "100-continue")
                .body(body())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let detail = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert!(
        String::from_utf8_lossy(&detail).contains("SlowDown"),
        "{detail:?}"
    );
    assert_eq!(
        polls.load(Ordering::SeqCst),
        0,
        "S3 terminal upload consumed body"
    );
    assert!(executions.try_recv().is_err(), "terminal S3 selected actor");

    let query = format!(
        "pool={pool}&path={}",
        URL_SAFE_NO_PAD.encode("/terminal-native")
    );
    let response = native
        .call(
            axum::http::Request::builder()
                .method("POST")
                .uri(format!("/v1/fdb/uploads/{serial}/prepare?{query}"))
                .body(Body::from(
                    serde_json::json!({
                        "operation": uuid::Uuid::new_v4(), "size": data.len(), "previous": null,
                        "barcode": barcode, "sha256": sha,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let prepared: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let response = native
        .call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/v1/fdb/files/{serial}?{query}"))
                .header("content-length", data.len())
                .header("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap())
                .header("expect", "100-continue")
                .body(body())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(
        polls.load(Ordering::SeqCst),
        0,
        "native terminal upload consumed body"
    );
    assert!(
        executions.try_recv().is_err(),
        "terminal native selected actor"
    );

    // Now include the second actual loaded drive. The blocked target stays
    // blocked even for a fixed-barcode PUT when a healthy alternative exists.
    let (other, other_epoch) = alternate;
    let other_files =
        FileService::new(single_drive.context.files.spool_dir().join("routing-alt")).unwrap();
    let (send, requests) = mpsc::channel();
    let (events, _events) = mpsc::channel();
    let (ready, initialized) = mpsc::channel();
    let other_context = Arc::new(RuntimeContext {
        status: Arc::new(Mutex::new(RaftNodeStatus {
            id: u64::from(other.claim.node),
            executor: Some(super::super::state::Executor {
                node: u64::from(other.claim.node),
                term: 1,
                round: other.claim.round,
                fenced: true,
            }),
            executor_ready: true,
            ..Default::default()
        })),
        files: other_files.clone(),
        exec: Mutex::new(send.clone()),
        node: Mutex::new(events.clone()),
        client_addrs: Default::default(),
        wait_timeout: Duration::from_secs(30),
    });
    let alternate_handle = DriveHandle {
        library: serial.clone(),
        drive: other.drive.clone(),
        context: other_context.clone(),
        read_control: Some(DeviceCatalog {
            catalog: catalog.clone(),
            serial: serial.clone(),
            route,
            storage: Default::default(),
        }),
    };
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let alternate_media = library.clone();
    let raw = alternate_media.drive_as(1, u32::from(other.claim.node));
    let alternate_trace = raw.fixture_command_log_handle();
    let alternate_worker = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(move || {
            let permission = Arc::new(Permission::default());
            let deadline = Instant::now() + Duration::from_secs(180);
            for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
                assert!(permission.renew(other.claim.round, phase, deadline));
            }
            other_files.set_permission(permission.clone());
            let guarded =
                GuardedTransport::new(Box::new(raw), permission.clone(), other.claim.round);
            reservation::verify_holder(&guarded, other.claim.reservation()).unwrap();
            let mut active = Worker::fenced_drive(other.claim, None, guarded);
            active.owner = Some(other.clone());
            active.writer = Some(other_epoch);
            active.onboarding_confirmed = true;
            let node = other.claim.node;
            let open = Arc::new(move || -> Result<Box<dyn ScsiTransport + Send>> {
                Ok(Box::new(alternate_media.drive_as(1, u32::from(node))))
            });
            Worker {
                control,
                drive: other.drive,
                node,
                files: other_files,
                events,
                writable: true,
                shared_ie: None,
            }
            .run(open, requests, ready, Some((permission, active)));
        })
        .unwrap();
    initialized
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let drives = vec![single_drive, alternate_handle];
    let s3 = TowerToHyperService::new(super::super::http::s3::drive_write_router(
        catalog.clone(),
        routes.clone(),
        other_context,
        Default::default(),
        drives.clone(),
        Default::default(),
    ));
    let native = TowerToHyperService::new(
        super::super::http::catalog::drive_ha_writer_router(
            catalog.clone(),
            routes,
            Default::default(),
            Default::default(),
            drives,
            Default::default(),
        )
        .unwrap(),
    );
    let terminal_native = native
        .call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/v1/fdb/files/{serial}?{query}"))
                .header("content-length", data.len())
                .header("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap())
                .header("expect", "100-continue")
                .body(body())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(terminal_native.status(), 503);
    assert_eq!(
        polls.load(Ordering::SeqCst),
        0,
        "explicit terminal target was rerouted"
    );
    assert!(executions.try_recv().is_err());
    let status = native
        .call(
            axum::http::Request::builder()
                .uri(format!("/v1/fdb/uploads/{serial}?{query}"))
                .header("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(status.status(), 202);
    let disposition: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(status.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(disposition["phase"], "ready");
    assert_eq!(disposition["retry_allowed"], true);
    let commands = alternate_trace.lock().unwrap().len();
    let response = s3
        .call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/{bucket}/healthy-alternate"))
                .header("content-length", data.len())
                .header("x-amz-content-sha256", &sha)
                .body(body())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let detail = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 200, "{detail:?}");
    assert_eq!(
        polls.load(Ordering::SeqCst),
        1,
        "alternative did not receive body"
    );
    assert!(
        executions.try_recv().is_err(),
        "terminal actor unexpectedly selected"
    );
    assert!(
        alternate_trace.lock().unwrap()[commands..].contains(&crate::scsi::cdb::opcode::WRITE_6)
    );
    let query = format!(
        "pool={pool}&path={}",
        URL_SAFE_NO_PAD.encode("/healthy-native")
    );
    let response = native.call(axum::http::Request::builder()
        .method("POST").uri(format!("/v1/fdb/uploads/{serial}/prepare?{query}"))
        .body(Body::from(serde_json::json!({"operation": uuid::Uuid::new_v4(), "size": data.len(), "previous": null, "barcode": null, "sha256": sha}).to_string())).unwrap()).await.unwrap();
    assert_eq!(response.status(), 200);
    let prepared: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    let response = native
        .call(
            axum::http::Request::builder()
                .method("PUT")
                .uri(format!("/v1/fdb/files/{serial}?{query}"))
                .header("content-length", data.len())
                .header("x-tapers-fdb-write", prepared["metadata"].as_str().unwrap())
                .body(body())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let detail = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    assert_eq!(status, 201, "{detail:?}");
    assert_eq!(polls.load(Ordering::SeqCst), 2);
    assert!(executions.try_recv().is_err());
    let (done, stopped) = mpsc::channel();
    send.send(ExecRequest::Shutdown { done: Some(done) })
        .unwrap();
    stopped.recv_timeout(Duration::from_secs(120)).unwrap();
    alternate_worker.join().unwrap();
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
        assert_eq!(super::deferred_group_budget(None, 1, FILES), (FILES, BYTES));
        assert_eq!(
            super::deferred_group_budget(None, BYTES + 524_288, FILES),
            (1, BYTES + 524_288)
        );
        assert_eq!(
            super::deferred_group_budget(None, BYTES + 524_288, FILES),
            (1, BYTES + 524_288)
        );
        assert_eq!(super::deferred_group_budget(None, 1, FILES), (FILES, BYTES));
        assert_eq!(
            super::deferred_group_budget(None, BYTES - 1, FILES),
            (FILES, BYTES)
        );
        assert_eq!(
            super::deferred_group_budget(Some((FILES / 2, BYTES / 2)), 1, FILES),
            (FILES / 2, BYTES / 2)
        );
        assert_eq!(
            super::deferred_group_budget(Some((FILES, BYTES)), 1, FILES),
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

#[cfg(all(test, feature = "fdb"))]
async fn fixture_later_paged_fault(
    worker: &Worker,
    pool: uuid::Uuid,
    catalog: &crate::managed_catalog::ManagedCatalog,
    serial: &str,
    route: crate::managed_catalog::ActiveLibraryRoute,
    owner: &DriveReadOwner,
    epoch: u64,
    active: &mut ActiveDrive,
    later_intent: &ActiveFileIntent,
    body: &WriteBody,
    producer: std::thread::JoinHandle<()>,
    originals: &[(ActiveFileRequest, usize, u8)],
    base: ActiveIndexIdentity,
    barcode: &str,
    library: &crate::scsi::onboarding_test_fixture::SimLibrary,
    faults: &Arc<std::sync::Mutex<Vec<crate::scsi::onboarding_test_fixture::Fault>>>,
    common_fault: bool,
) {
    use crate::scsi::cdb::opcode;
    use sha2::Digest;
    let later = later_intent.request();
    let expected_metadata = catalog
        .capture_paged_upload_metadata(route, std::slice::from_ref(&later))
        .await
        .unwrap()
        .pop()
        .unwrap()
        .attributes;
    let session = active.deferred_session.take().unwrap();
    let key = owner.claim.reservation();
    let original = catalog
        .pending_deferred_body(&serial, route, epoch, owner.volume, key)
        .await
        .unwrap()
        .unwrap();
    let prior = catalog
        .published_paged_deferred_group(&original, route, epoch, key)
        .await
        .unwrap();
    let tracked =
        crate::daemon::executor::monitor::Tracked::new(&active.device, "later-paged-unknown");
    let seen = std::cell::RefCell::new([false]);
    let intents = [later_intent.clone()];
    let task_authority = || {
        let observed = futures_executor::block_on(tokio::task::unconstrained(
            catalog.check_active_write_group(&serial, route, epoch, &intents),
        ))
        .map_err(|e| TapeError::Catalog(e.to_string()))?;
        observe_original_reservations(&mut *seen.borrow_mut(), observed)
    };
    let checked = Guard::new_bracketed_read(&tracked, || {
        task_authority()?;
        reservation::verify_holder_without_ua_retry(&active.device, key)
    })
    .with_fixed_body_authority(&task_authority);
    let volume = session.resume(&checked, key).unwrap();
    let uploads = [crate::daemon::media_write::ActiveMediaUpload {
        intent: later_intent.clone(),
        source: body.media_source(),
    }];
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
    faults.lock().unwrap().push(Fault {
        opcode: opcode::WRITE_FILEMARKS_6,
        action: FaultAction::HostError(0x03),
        after: 0,
        remaining: 1,
    });
    let error = Box::pin(crate::daemon::media_write::append_deferred_active_group(
        catalog,
        volume,
        route,
        &uploads,
        2 << 20,
        None,
        Some(&prior),
        false,
        None,
        || {},
    ))
    .await
    .err()
    .expect("injected WFM must not publish");
    producer.join().unwrap();
    assert!(
        matches!(&error, TapeError::CommitFailed { stage, .. } if stage == "body_barrier"),
        "{error:?}"
    );
    for (request, _, _) in originals {
        assert_eq!(
            catalog.active_upload_result(request, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    }
    assert!(
        catalog
            .active_upload_result(&later, route)
            .await
            .unwrap()
            .is_none()
    );
    // Model the uncertain WFM reply with all original body records
    // physically surviving the reset. Recovery must still prove them.
    assert!(library.with_cartridge_mut(barcode, |tape| {
        let dp = &mut tape.partitions[1];
        dp.flushed = dp.objects.len();
    }));
    let original_tape = library.cartridge(barcode).unwrap();
    library.reset_drive(0);
    let successor_owner = catalog
        .fixture_later_paged_drive_owner(&serial, route, &owner)
        .await
        .unwrap();
    let successor_key = successor_owner.claim.reservation();
    let raw = library.drive_as(0, u32::from(successor_owner.claim.node));
    raw.fixture_set_execution_guard(Some((successor_owner.claim.round, 43)));
    reservation::fence(&raw, successor_key).unwrap();
    let writer = catalog
        .bind_volume_writer(&serial, route, &successor_owner)
        .await
        .unwrap();
    let before = raw.command_log().len();
    let pending = catalog
        .pending_deferred_body(&serial, route, writer, owner.volume, successor_key)
        .await
        .unwrap()
        .expect("first leader still protects later attempt");
    assert_eq!(pending, original);
    // A shorter physical tail or changed already-published body can
    // never authorize WFM, publication, or an earlier checkpoint.
    let old_block = prior.body_end() as usize - 1;
    let shared = originals
        .iter()
        .find(|(_, size, _)| *size < crate::tape::commands::BATCH_RECORD_BYTES);
    let last_record = original_tape.partitions[1].objects.last().unwrap().clone();
    for partial in [true, false] {
        use crate::scsi::onboarding_test_fixture::LogicalObject;
        assert!(library.with_cartridge_mut(barcode, |tape| {
            let dp = &mut tape.partitions[1];
            if partial {
                assert_eq!(dp.objects.pop(), Some(last_record.clone()));
                dp.flushed = dp.objects.len();
            } else {
                let LogicalObject::Record(bytes) = &mut dp.objects[old_block] else {
                    panic!("expected an earlier original body record");
                };
                if shared.is_some() {
                    // The packed physical record includes its last bytes even when
                    // they are beyond an earlier logical member's extent.
                    *bytes.last_mut().unwrap() ^= 1;
                } else {
                    bytes[0] ^= 1;
                }
            }
        }));
        let rejected_at = raw.command_log().len();
        assert!(
            catalog
                .checkpoint_published_deferred_body_with_admission(
                    &pending,
                    route,
                    writer,
                    successor_key,
                    &raw,
                    true,
                    || true,
                )
                .await
                .is_err()
        );
        let rejected = raw.command_log();
        assert!(!rejected[rejected_at..].iter().any(|op| matches!(
            *op,
            opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE
        )));
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        assert_eq!(
            catalog
                .active_upload_result(&originals[0].0, route)
                .await
                .unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
        assert!(
            catalog
                .active_upload_result(&later, route)
                .await
                .unwrap()
                .is_none()
        );
        assert!(library.with_cartridge_mut(barcode, |tape| {
            let dp = &mut tape.partitions[1];
            if partial {
                dp.objects.push(last_record.clone());
                dp.flushed = dp.objects.len();
            } else {
                dp.objects[old_block] = original_tape.partitions[1].objects[old_block].clone();
            }
        }));
    }
    // The second fault fixture stops at successful original registration
    // before the typed marker. A second successor must publish that
    // known registered original without issuing another WFM.
    let (raw, writer, successor_key, before, current_owner) = if common_fault {
        catalog
            .fixture_later_registration_before_marker(&pending, route, writer, successor_key, &raw)
            .await
            .unwrap();
        let commands = raw.command_log();
        assert_eq!(
            commands[before..]
                .iter()
                .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
                .count(),
            1
        );
        assert!(!commands[before..].contains(&opcode::WRITE_6));
        assert!(!commands[before..].contains(&opcode::WRITE_ATTRIBUTE));
        assert!(
            catalog
                .active_upload_result(&later, route)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            catalog
                .active_upload_result(&originals[0].0, route)
                .await
                .unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
        assert_eq!(
            catalog
                .observed_active_volume_index(&serial, owner.volume)
                .await
                .unwrap(),
            base
        );
        library.reset_drive(0);
        let successor = catalog
            .fixture_later_paged_drive_owner(&serial, route, &successor_owner)
            .await
            .unwrap();
        let key = successor.claim.reservation();
        let device = library.drive_as(0, u32::from(successor.claim.node));
        device.fixture_set_execution_guard(Some((successor.claim.round, 44)));
        reservation::fence(&device, key).unwrap();
        let writer = catalog
            .bind_volume_writer(&serial, route, &successor)
            .await
            .unwrap();
        let before = device.command_log().len();
        assert_eq!(
            catalog
                .pending_deferred_body(&serial, route, writer, owner.volume, key)
                .await
                .unwrap(),
            Some(pending.clone())
        );
        (device, writer, key, before, successor)
    } else {
        (raw, writer, successor_key, before, successor_owner)
    };
    // Recover the original later group without admitting an index checkpoint.
    assert_eq!(
        catalog
            .checkpoint_published_deferred_body_with_admission(
                &pending,
                route,
                writer,
                successor_key,
                &raw,
                true,
                || false,
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap(),
        base
    );
    assert_eq!(
        catalog.active_upload_result(&later, route).await.unwrap(),
        Some(PublishOutcome::AlreadyApplied(1))
    );
    let commands = raw.command_log();
    assert!(!commands[before..].contains(&opcode::WRITE_6));
    assert_eq!(
        commands[before..]
            .iter()
            .filter(|&&op| op == opcode::WRITE_FILEMARKS_6)
            .count(),
        usize::from(!common_fault)
    );
    assert!(!commands[before..].contains(&opcode::WRITE_ATTRIBUTE));
    assert_eq!(
        library.cartridge(barcode).unwrap().partitions[1].objects,
        original_tape.partitions[1].objects
    );
    for (request, _, _) in originals {
        assert_eq!(
            catalog.active_upload_result(request, route).await.unwrap(),
            Some(PublishOutcome::AlreadyApplied(1))
        );
    }
    if let Some((shared_request, size, byte)) = shared {
        // Prove live shared reads from the successor after publication but before
        // a common physical index exists. Use the same normal GET helper.
        Box::pin(crate::daemon::drive::fixture_http_paged_read(
            worker.control.clone(),
            current_owner.clone(),
            writer,
            pool,
            worker.files.clone(),
            library.clone(),
            u32::from(current_owner.claim.node),
            &shared_request.ltfs_path().unwrap(),
            &vec![*byte; *size],
            None,
            None,
        ))
        .await;
        assert_eq!(
            catalog
                .observed_active_volume_index(serial, owner.volume)
                .await
                .unwrap(),
            base
        );
    }
    // All original groups now form one complete physical prefix.
    let settled = Box::pin(catalog.checkpoint_published_deferred_body_with_admission(
        &pending,
        route,
        writer,
        successor_key,
        &raw,
        true,
        || true,
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(settled.generation, base.generation + 1);
    assert_eq!(
        catalog
            .observed_active_volume_index(&serial, owner.volume)
            .await
            .unwrap(),
        settled
    );
    let mounted = LtfsVolume::mount(&raw).unwrap();
    let latest_file = mounted
        .index()
        .find_file(&later_intent.ltfs_path().unwrap())
        .unwrap();
    if let Some(metadata) = expected_metadata {
        for attr in &metadata.xattrs {
            assert_eq!(latest_file.xattr(&attr.key), Some(attr.value.as_str()));
        }
    }
    let mut recovered = Vec::new();
    mounted
        .read_file_to_writer(&later_intent.ltfs_path().unwrap(), &mut recovered)
        .unwrap();
    let digest: [u8; 32] = sha2::Sha256::digest(&recovered).into();
    assert_eq!(
        later.expected_digest,
        crate::managed_catalog::ContentDigest::Sha256(digest)
    );
    assert!(mounted.index().find_file("/paged-worker-00").is_some());
    if shared.is_some() {
        for (request, size, byte) in originals {
            let mut contents = Vec::new();
            mounted
                .read_file_to_writer(&request.ltfs_path().unwrap(), &mut contents)
                .unwrap();
            assert_eq!(contents, vec![*byte; *size]);
        }
    }
    assert_eq!(
        catalog.active_upload_result(&later, route).await.unwrap(),
        Some(PublishOutcome::AlreadyApplied(1))
    );
}
