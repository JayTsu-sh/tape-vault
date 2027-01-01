//! A pinned drive mount outlives the recall that selected it.
use super::*;
use uuid::Uuid;

// Kept on the stack for just this unload attempt. An FDB command
// admission can yield between the final position check and dispatch.
#[derive(Clone, Copy)]
pub(super) enum ReturnPurpose {
    Other,
    Home(Uuid),
    #[cfg(test)]
    Measure,
}

pub(super) struct UnloadSource {
    pub(super) index: crate::managed_catalog::ActiveIndexIdentity,
    pub(super) needs_settled_scope: bool,
    pub(super) writer_dp_eod: Option<u64>,
    #[cfg(feature = "fdb")]
    pub(super) end: Option<crate::ltfs::volume::UnloadDispatchProof>,
}

impl UnloadSource {
    pub(super) fn checked(
        index: crate::managed_catalog::ActiveIndexIdentity,
        writer_dp_eod: Option<u64>,
    ) -> Self {
        Self {
            index,
            writer_dp_eod,
            needs_settled_scope: false,
            #[cfg(feature = "fdb")]
            end: None,
        }
    }
}

pub(super) struct SuspendedMount {
    expected: Option<RecallMount>,
    owner: DriveReadOwner,
    writer: Option<u64>,
    published: bool,
    retry_at: Instant,
    delay: Duration,
}

impl SuspendedMount {
    fn defer(&mut self) {
        let jitter = Duration::from_millis(u64::from(Uuid::new_v4().as_bytes()[0]));
        self.retry_at = Instant::now() + (self.delay + jitter).min(Duration::from_secs(30));
        self.delay = (self.delay * 2).min(Duration::from_secs(29));
    }
}

pub(super) fn verify_identity(
    device: &dyn ScsiTransport,
    mount: Option<RecallMount>,
) -> Result<()> {
    if let Some(mount) = mount
        && let Some(id) = mount.identity
        && device.element_media_identity(mount.address) != Some(id)
    {
        return Err(unavailable("无法确认驱动器内原磁带实物 UUID"));
    }
    Ok(())
}

impl ActiveDrive {
    pub(super) fn suspend_mount(&mut self, expected: Option<RecallMount>) {
        if let Some(owner) = self.owner.take() {
            log::warn!(
                "驱动器 {} 暂停业务，等待原卷 {} 身份补证",
                owner.drive,
                owner.volume
            );
            let mut mount = SuspendedMount {
                expected,
                owner,
                writer: self.writer.take(),
                published: false,
                retry_at: Instant::now(),
                delay: Duration::from_secs(1),
            };
            mount.defer();
            self.suspended = Some(mount);
        }
        #[cfg(feature = "fdb")]
        self.clear_write_qualification();
        #[cfg(feature = "fdb")]
        {
            self.checkpoint_read_session = None;
        }
        self.session = None;
        self.read_session = None;
        self.recalled_label = None;
    }
}

impl Worker {
    pub(super) async fn suspend_mount(
        &self,
        active: &mut ActiveDrive,
        expected: Option<RecallMount>,
    ) {
        active.suspend_mount(expected);
        if let Some(mount) = &mut active.suspended
            && let Err(error) = self.publish_pause(mount).await
        {
            log::warn!(
                "驱动器 {} 已暂停，身份等待状态尚未写入 FDB：{error}",
                self.drive
            );
        }
    }

    async fn publish_pause(&self, mount: &mut SuspendedMount) -> Result<()> {
        if !mount.published {
            self.control
                .catalog
                .set_drive_identity_wait(
                    &self.control.serial,
                    self.control.route,
                    &mount.owner,
                    mount.expected,
                    true,
                )
                .await
                .map_err(catalog)?;
            mount.published = true;
        }
        Ok(())
    }

    pub(super) async fn require_current_mount(
        &self,
        active: &mut ActiveDrive,
    ) -> Result<Option<RecallMount>> {
        let owner = active
            .owner
            .as_ref()
            .ok_or_else(|| unavailable("驱动器尚未核实原卷"))?;
        let mount = self
            .control
            .catalog
            .current_recall_mount(&self.control.serial, self.control.route, owner)
            .await
            .map_err(catalog)?;
        if let Err(error) = verify_identity(&active.device, mount) {
            self.suspend_mount(active, mount).await;
            return Err(error);
        }
        Ok(mount)
    }

    pub(super) async fn resume_mount(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
    ) -> Result<()> {
        let Some(mount) = &mut active.suspended else {
            return Ok(());
        };
        if Instant::now() < mount.retry_at {
            return Err(unavailable("暂停业务，等待原磁带身份补证"));
        }
        mount.defer();
        self.publish_pause(mount).await?;
        let _activity = permit.begin_device_activity(active.claim.round)?;
        verify_identity(&active.device, mount.expected)?;
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        let control = &self.control;
        let job = control
            .catalog
            .pending_drive_unload(&control.serial, control.route, &self.drive, active.claim)
            .await
            .map_err(catalog)?;
        let draining = job.as_ref().filter(|job| {
            job.phase == crate::managed_catalog::MovePhase::Unloading
                && !job.settled
                && job.volume == Some(mount.owner.volume)
                && job.writer_epoch == mount.writer
        });
        // A persisted refusal is observation-only. Never reconstruct a dispatch
        // token or allow it to pass through the unissued command branch.
        let refused =
            draining.filter(|job| job.rejected.is_some() && job.rejected == job.unload_command);
        let check_refusal = || -> Result<()> {
            if let Some(job) = refused {
                let binding = job
                    .drive_return
                    .as_ref()
                    .ok_or_else(|| unavailable("拒绝回执缺少原装载"))?;
                if !binding.confirms_original_mount(&active.device) {
                    return Err(unavailable("退带拒绝后原装载仍待核验"));
                }
            }
            Ok(())
        };
        check_refusal()?;
        if read_label_only(&active.device)?.volume_uuid != mount.owner.volume {
            return Err(unavailable("原磁带 LTFS 卷身份仍待核验"));
        }
        let expected = if let Some(job) = refused.or_else(|| {
            draining.filter(|job| {
                job.rejected.is_none()
                    && active.move_command.is_some_and(|(op, cmd)| {
                        op == job.request.operation() && Some(cmd) == job.unload_command
                    })
            })
        }) {
            job.recall_mount
        } else {
            control
                .catalog
                .current_recall_mount(&control.serial, control.route, &mount.owner)
                .await
                .map_err(catalog)?
        };
        if expected != mount.expected {
            return Err(unavailable("原驱动器的装载约束已改变"));
        }
        reservation::verify_holder_without_ua_retry(&active.device, active.claim.reservation())?;
        verify_identity(&active.device, expected)?;
        check_refusal()?;
        // The clear may commit even when the FDB client loses its reply.
        // Republish the pause before a subsequent verification attempt.
        mount.published = false;
        let cleared = control
            .catalog
            .set_drive_identity_wait(
                &control.serial,
                control.route,
                &mount.owner,
                expected,
                false,
            )
            .await;
        if let Err(error) = cleared {
            if let Err(retry) = self.publish_pause(mount).await {
                log::warn!("驱动器 {} 暂停回执待核实：{retry}", self.drive);
            }
            return Err(catalog(error));
        }
        active.owner = Some(mount.owner.clone());
        active.writer = mount.writer;
        active.suspended = None;
        Ok(())
    }

    /// On a cold boundary the head must match in both directions, including
    /// the IP back pointer and directory. A generation number is insufficient.
    pub(super) fn verify_unload_pair(
        &self,
        device: &dyn ScsiTransport,
        expected: crate::managed_catalog::ActiveIndexIdentity,
    ) -> Result<u64> {
        let label = crate::ltfs::volume::read_label_pair(device)?;
        self.verify_unload_indexes(device, expected, &label)
    }

    pub(super) fn verify_unload_indexes(
        &self,
        device: &dyn ScsiTransport,
        expected: crate::managed_catalog::ActiveIndexIdentity,
        label: &crate::ltfs::label::LtfsLabel,
    ) -> Result<u64> {
        if expected.incremental || label.volume_uuid != expected.volume_uuid {
            return Err(unavailable("卸载前缺少对应卷的完整 DP 索引"));
        }
        let mut budget = crate::ltfs::recovery::RecoveryBudget::default();
        budget.max_index_bytes = budget
            .max_index_bytes
            .min(usize::try_from(self.control.storage.index_bytes).unwrap_or(usize::MAX));
        budget.index_scratch.directory = self.files.spool_dir().to_owned();
        budget.index_scratch.max_bytes = self.control.storage.index_bytes;
        budget.index_scratch.headroom_bytes = self.control.storage.headroom_bytes;
        let proof = crate::ltfs::recovery::verify_dp_ip_head_with_evidence(
            &TapeDrive::new(device),
            label,
            crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: expected.volume_uuid,
                generation: expected.generation,
                location: expected.location,
                sha256: expected.sha256,
                incremental: false,
            },
            &budget,
        )?;
        if proof.full_dp_eod != Some(proof.dp_eod)
            || proof.ip_generation != Some(expected.generation)
        {
            return Err(unavailable("卸载前实物 IP 未追平当前完整索引"));
        }
        Ok(proof.dp_eod)
    }

    pub(super) async fn verify_unload_source(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        volume: Uuid,
        writer: Option<u64>,
        mount: Option<RecallMount>,
    ) -> Result<Option<crate::managed_catalog::ActiveIndexIdentity>> {
        self.verify_unload_for(active, permit, volume, writer, mount, ReturnPurpose::Other)
            .await
            .map(|source| source.map(|s| s.index))
    }

    pub(super) async fn verify_unload_for(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        volume: Uuid,
        writer: Option<u64>,
        mount: Option<RecallMount>,
        purpose: ReturnPurpose,
    ) -> Result<Option<UnloadSource>> {
        if active
            .owner
            .as_ref()
            .is_none_or(|o| o.volume != volume || o.claim != active.claim)
        {
            return Err(unavailable("归槽前原驱动器会话不匹配"));
        }
        verify_identity(&active.device, mount)?;
        let checked = async {
            match writer {
                Some(epoch) if active.writer == Some(epoch) => self
                    .verify_writer_boundary(active, permit, epoch, volume, purpose)
                    .await
                    .map(Some),
                Some(_) => Err(unavailable("写驱尚未恢复原会话")),
                None if active.writer.is_some() => Err(unavailable("原读驱已转为写驱")),
                None => {
                    let (index, settled) = self
                        .control
                        .catalog
                        .reader_unload_boundary(&self.control.serial, volume)
                        .await
                        .map_err(catalog)?;
                    let owner = active
                        .owner
                        .as_ref()
                        .ok_or_else(|| unavailable("卸载原卷会话已变化"))?;
                    let _activity = permit.begin_device_activity(active.claim.round)?;
                    let device = &active.device;
                    let checked =
                        crate::daemon::executor::operation_guard::Guard::new_bracketed_read(
                            device,
                            || {
                                futures_executor::block_on(
                                    self.control.catalog.require_drive_read_owner(
                                        &self.control.serial,
                                        self.control.route,
                                        owner,
                                    ),
                                )
                                .map_err(catalog)?;
                                reservation::verify_holder_without_ua_retry(
                                    device,
                                    owner.claim.reservation(),
                                )
                            },
                        );
                    let mut source = UnloadSource::checked(index, None);
                    source.needs_settled_scope = settled;
                    #[cfg(feature = "fdb")]
                    if settled
                        && matches!(purpose, ReturnPurpose::Home(_))
                        && let Some(read) = active.read_session.as_ref()
                        && let Some(proof) = read.reader_unload_proof(
                            &checked,
                            self.control.route,
                            owner.claim.reservation(),
                            index,
                        )?
                    {
                        checked.verify_proof()?;
                        source.end = Some(proof);
                        return Ok(Some(source));
                    }
                    let attested = matches!(purpose, ReturnPurpose::Home(_))
                        && checked.supports_single_medium_mutation();
                    if settled {
                        let medium = checked.medium_change_token();
                        let label = read_label_only(&checked)?;
                        if label.volume_uuid != volume {
                            return Err(unavailable("退带前实际 LTFS 卷身份不匹配"));
                        }
                        if attested {
                            source.end = Some(
                                crate::ltfs::volume::UnloadDispatchProof::from_retained_label(
                                    &checked,
                                    owner.claim.reservation(),
                                    &label,
                                    medium.ok_or_else(|| unavailable("读驱缺少原介质证明"))?,
                                )?
                                .ok_or_else(|| unavailable("读驱无法保护已核验的 IP 卷标"))?,
                            );
                        }
                    } else if attested {
                        let (end, _) = crate::ltfs::volume::UnloadDispatchProof::verify_dual_read(
                            &checked,
                            owner.claim.reservation(),
                            |label| self.verify_unload_indexes(&checked, index, label),
                        )?;
                        source.end = Some(end);
                    } else {
                        self.verify_unload_pair(&checked, index)?;
                    }
                    checked.verify_proof()?;
                    Ok(Some(source))
                }
            }
        }
        .await;
        // Recheck even on an early label or writer error. The caller
        // suspends the session and reports the original diagnostic.
        let identity = verify_identity(&active.device, mount);
        let index = checked?;
        identity?;
        Ok(index)
    }

    pub(super) async fn persist_recall_rejection(&self, active: &mut ActiveDrive) -> Result<()> {
        if let Some((intent, sense)) = &active.rejected_recall {
            self.control
                .catalog
                .record_recall_rejection(&self.control.serial, self.control.route, intent, sense)
                .await
                .map_err(catalog)?;
            active.rejected_recall = None;
        }
        Ok(())
    }
}
