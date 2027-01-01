//! Fresh same-generation IP copy. A partial observation cannot be mounted,
//! used to append or used to settle debt. Sealed plans always recover cold.
use super::*;
use crate::ltfs::label::{PART_DATA, PART_INDEX};
use crate::managed_catalog::{
    RecordedDeferredCheckpoint, shared_records::SharedCheckpointTransport,
};
use crate::scsi::reservation::{ReservationKey, verify_holder_without_ua_retry};
use crate::scsi::transport::ScsiTransport;
use crate::tape::commands::BATCH_RECORD_BYTES;

/// Only the fresh, fixed-paged home route can still be on the opening
/// mark after a foreground read. All other routes keep explicit positioning.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum FullHeadRead {
    AfterLabel,
    FixedPaged,
    FixedPagedHome,
    OrdinaryHome,
}

pub(crate) struct PendingIpRead<'a> {
    lane: &'a SharedCheckpointTransport<'a>,
    key: ReservationKey,
    access: FullHeadRead,
    early_label: Option<LtfsLabel>,
    hints: [Option<VolumeCoherencyInfo>; 2],
    dp: recovery::PartitionScan,
    old_ip: CommittedIndexConstruct,
    description: DeferredCheckpointDescription,
}

impl<'a> LtfsVolume<'a> {
    // A cold mount can find the original heads, the new DP with the old
    // IP, or the completed pair. A fresh hint can still describe the exact
    // original, but must never precede the corresponding physical write.
    pub(crate) fn mount_ordinary_maintenance(
        device: &'a dyn ScsiTransport,
        key: ReservationKey,
        expected_ip: CommittedIndexConstruct,
        base: CommittedIndexConstruct,
        sealed: Option<&DeferredCheckpointDescription>,
    ) -> Result<Self> {
        Self::guarded_recovery_mount(device, key, |probe| {
            let data = read_data_label(probe)?;
            let label = verify_label_pair(read_index_label(probe)?, data)?;
            let (_, hints) = checked_hints(probe, expected_ip, base, None, sealed)?;
            let [ip_hint, dp_hint] = hints
                .each_ref()
                .map(|hint| hint.as_ref().map(|v| v.generation));
            let evidence = MountEvidence::ReadLabel(
                label,
                Some(recovery::MountPreflight::CheckedHints(hints)),
            );
            let mounted = Self::mount_checking_ip(device, probe, evidence, |_, _, _| Ok(()))?;
            let ip = mounted
                .retained_deferred_ip()
                .ok_or(TapeError::ReadIntegrity("维护恢复缺少完整 IP"))?;
            let dp = mounted.committed_construct;
            if (dp != base && Some(dp) != sealed.map(|plan| plan.dp))
                || (ip != expected_ip
                    && Some(ip) != sealed.map(DeferredCheckpointDescription::target_ip))
                || (dp.incremental && ip != expected_ip)
                || ip_hint.is_some_and(|generation| generation > ip.generation)
                || dp_hint.is_some_and(|generation| generation > dp.generation)
            {
                return Err(TapeError::ReadIntegrity(
                    "维护实读索引与原计划或新鲜 VCI 冲突",
                ));
            }
            Ok(mounted)
        })
    }

    pub(crate) fn prepare_dp_first(
        lane: &'a SharedCheckpointTransport<'a>,
        key: ReservationKey,
        base: CommittedIndexConstruct,
        eod: u64,
        access: FullHeadRead,
        original: &DeferredIncrementalProof,
        source_proof: [u8; 32],
    ) -> Result<Option<PendingIpRead<'a>>> {
        lane.require_unmodified_mount(lane)?;
        verify_holder_without_ua_retry(lane, key)?;
        let old_ip = original.retained_ip;
        if base.incremental
            || base.location.partition != PART_DATA
            || old_ip.incremental
            || old_ip.volume_uuid != base.volume_uuid
            || old_ip.generation >= base.generation
            || old_ip.location.partition != PART_INDEX
            || old_ip.location.start_block != P0_INDEX_BLOCK
        {
            return Err(TapeError::ReadIntegrity("同代追平原索引身份不同"));
        }
        let Some((_, hints)) = fresh_hints(lane, old_ip, base, None)? else {
            return Ok(None);
        };
        let early_label = if access != FullHeadRead::AfterLabel {
            None
        } else {
            let label = read_data_label(lane)?;
            require_data_identity(&label, base)?;
            if label.blocksize as usize != BATCH_RECORD_BYTES {
                return Ok(None);
            }
            Some(label)
        };
        let drive = TapeDrive::new(lane);
        // The original writer's exact Full, both fresh VCI and the physical
        // EOD bind this observation to the retained DP. Only a zero-count
        // flush may follow sealing until BOTH actual labels have been read.
        verify_holder_without_ua_retry(lane, key)?;
        let dp = recovery::read_managed_full_head(
            &drive,
            base,
            hints[1]
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("DP VCI 缺失"))?,
            access,
        )?;
        let candidate = dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("缺少原 DP Full"))?;
        let index = &candidate.index;
        if dp.eod != eod
            || recovery::references_ip_data(index, PART_INDEX)
            || !index.unknown_elements.is_empty()
            || index
                .volume_lock_state
                .as_deref()
                .is_some_and(|s| s != "unlocked")
            || crate::managed_catalog::DeferredBodyRecovery::fingerprint_view(index)?
                != original.materialized_sha256
        {
            return Err(TapeError::ReadIntegrity("同代追平目录、卷尾或覆盖资格不同"));
        }
        let description = Self::ip_copy_description(index, base, original, source_proof)?;
        verify_holder_without_ua_retry(lane, key)?;
        lane.require_unmodified_mount(lane)?;
        Ok(Some(PendingIpRead {
            lane,
            key,
            access,
            early_label,
            hints,
            dp,
            old_ip,
            description,
        }))
    }
}

fn require_data_identity(label: &LtfsLabel, base: CommittedIndexConstruct) -> Result<()> {
    if label.location != PART_DATA
        || label.volume_uuid != base.volume_uuid
        || label.data_partition != PART_DATA
        || label.index_partition != PART_INDEX
    {
        return Err(TapeError::ReadIntegrity("同代追平 DP 标签不同"));
    }
    Ok(())
}

impl<'a> PendingIpRead<'a> {
    pub(crate) fn description(&self) -> &DeferredCheckpointDescription {
        &self.description
    }

    pub(crate) fn commit(
        self,
        recorded: &RecordedDeferredCheckpoint,
        permit_barrier: impl FnOnce() -> Result<()>,
        permit_overwrite: impl FnOnce() -> Result<()>,
    ) -> Result<(LtfsVolume<'a>, VerifiedDeferredCheckpoint)> {
        let lane = self.lane;
        let key = self.key;
        if recorded.description() != &self.description || recorded.reservation() != key {
            return Err(TapeError::ReadIntegrity("同代追平与封存计划不同"));
        }
        lane.require_unmodified_mount(lane)?;
        let drive = TapeDrive::new(lane);
        drive.deferred_position(1, self.dp.eod)?;
        verify_holder_without_ua_retry(lane, key)?;
        lane.require_unmodified_mount(lane)?;
        // Only WFM(0) can be issued until old IP has been physically verified.
        permit_barrier()?;
        drive.deferred_body_barrier()?;
        lane.check_retained_mount_lane(lane)?;
        let medium = lane.medium_change_token();
        drive.deferred_position(1, self.dp.eod)?;
        let dp = self
            .dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("缺少屏障后 DP Full"))?;
        LtfsVolume::verify_index_on_device(lane, BATCH_RECORD_BYTES as u32, 1, dp, key, None)?;

        // Only a fresh fixed-paged return can reuse a controller-observed
        // record. First use still reads the label before leaving DP. The
        // global lane guards the interval from DP verification to sampling.
        let retained = || {
            if self.access == FullHeadRead::FixedPagedHome
                && !lane.has_sg_session_epoch()
                && medium.is_some()
            {
                lane.retained_partition_record(1, LABEL_BLOCK)
            } else {
                Ok(None)
            }
        };
        let (data, dp_revision) = match self.early_label {
            Some(label) => (label, None),
            None => match retained()? {
                Some(record) => (LtfsLabel::parse(&record.bytes)?, Some(record.revision)),
                None => {
                    let label = read_data_label(lane)?;
                    (label, retained()?.map(|r| r.revision))
                }
            },
        };
        require_data_identity(&data, self.description.dp)?;
        if data.blocksize as usize != BATCH_RECORD_BYTES {
            return Err(TapeError::ReadIntegrity("同代追平 DP 块长与原准入不同"));
        }
        let label = verify_label_pair(read_index_label(lane)?, data)?;
        verify_holder_without_ua_retry(lane, key)?;
        let ip = recovery::read_managed_full_head(
            &drive,
            self.old_ip,
            self.hints[0]
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("IP VCI 缺失"))?,
            FullHeadRead::AfterLabel,
        )?;
        verify_holder_without_ua_retry(lane, key)?;
        let xml = full_ip_xml(&dp.index, PART_INDEX, PART_DATA, dp.start_block)?;
        if <[u8; 32]>::from(Sha256::digest(&xml)) != self.description.ip_sha256 {
            return Err(TapeError::ReadIntegrity("封存的 IP Full 摘要不同"));
        }
        let report = recovery::verified_full_pair_for_ip(self.dp, ip, &self.hints)?;
        let mut volume = LtfsVolume::from_recovery_report(
            lane,
            label,
            report,
            vec![],
            &RecoveryBudget::default(),
        )?;
        if !volume.writable || volume.retained_deferred_ip() != Some(self.old_ip) {
            return Err(TapeError::ReadIntegrity("原 IP 不可覆盖"));
        }
        volume.set_reservation_guard(Some(key));
        verify_holder_without_ua_retry(lane, key)?;
        if lane.medium_change_token() != medium {
            return Err(TapeError::ReadIntegrity("IP 覆盖前介质状态改变"));
        }
        if let Some(revision) = &dp_revision {
            require_dp_revision(lane, revision)?;
        }
        permit_overwrite()?;
        let receipt = volume
            .write_and_verify_ip_copy(
                &self.description,
                key,
                &xml,
                Some(lane),
                match dp_revision {
                    Some(revision) => FullReadback::Attested(revision),
                    None if self.access == FullHeadRead::OrdinaryHome => {
                        FullReadback::OrdinaryHome(self.old_ip)
                    }
                    None => FullReadback::Standard,
                },
                || lane.check_retained_mount_lane(lane),
            )?
            .ok_or(TapeError::ReadIntegrity("缺少同代追平物理回执"))?;
        Ok((volume, receipt))
    }
}

fn fresh_hints(
    device: &dyn ScsiTransport,
    old_ip: CommittedIndexConstruct,
    base: CommittedIndexConstruct,
    direct: Option<[u8; 4]>,
) -> Result<Option<(Bytes, [Option<VolumeCoherencyInfo>; 2])>> {
    let (vcr, hints) = checked_hints(device, old_ip, base, direct, None)?;
    Ok(vcr
        .filter(|_| hints.iter().all(Option::is_some))
        .map(|vcr| (vcr, hints)))
}

pub(super) fn checked_hints(
    device: &dyn ScsiTransport,
    old_ip: CommittedIndexConstruct,
    base: CommittedIndexConstruct,
    direct: Option<[u8; 4]>,
    sealed: Option<&DeferredCheckpointDescription>,
) -> Result<(Option<Bytes>, [Option<VolumeCoherencyInfo>; 2])> {
    let mam = Mam::with_partition(device, 0);
    let vcr = if let Some(baseline) = direct {
        // The periodic writer directly sampled VCR before and after VCI.
        // A current list read must agree byte for byte. Never rebaseline
        // a conflict or a missing value by retrying a direct query.
        mam.recheck_home_vcr(&baseline)?;
        Bytes::copy_from_slice(&baseline)
    } else {
        let Some(vcr) = mam
            .read_vcr_deferred()?
            .filter(|v| crate::ltfs::mam::vcr_is_valid(v))
        else {
            return Ok((None, [None, None]));
        };
        vcr
    };
    let mut hints = [None, None];
    for (partition, expected) in [(0, old_ip), (1, base)] {
        let Some(vci) = Mam::with_partition(device, partition).read_vci_deferred()? else {
            continue;
        };
        if !crate::ltfs::mam::vcr_matches(&vci.vcr, &vcr) {
            continue;
        }
        let target = sealed.map(|plan| {
            if partition == 0 {
                plan.target_ip()
            } else {
                plan.dp
            }
        });
        if vci.volume_uuid != base.volume_uuid
            || !(expected.matches_vci(&vci) || target.is_some_and(|head| head.matches_vci(&vci)))
        {
            return Err(TapeError::ReadIntegrity("新鲜 VCI 与 FDB 原索引冲突"));
        }
        hints[partition as usize] = Some(vci);
    }
    Ok((Some(vcr), hints))
}

fn validate_retained_home(
    base: CommittedIndexConstruct,
    old_ip: CommittedIndexConstruct,
    read: &crate::scsi::transport::RetainedHomeRead,
) -> Result<(LtfsLabel, recovery::PartitionScan)> {
    let index = LtfsLabel::parse(&read.ip_label)?;
    verify_index_label_mapping(&index)?;
    let data = LtfsLabel::parse(&read.dp_label.bytes)?;
    require_data_identity(&data, base)?;
    let label = verify_label_pair(index, data)?;
    if label.blocksize as usize != BATCH_RECORD_BYTES {
        return Err(TapeError::ReadIntegrity("归槽保留的卷标块长与 FDB 不符"));
    }
    let ip = recovery::retained_ip_scan(old_ip, read)?;
    Ok((label, ip))
}

/// Original IP fixed by FDB, still to be verified on media. The VCI
/// describes the pre-append IP, not the new post-barrier VCR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingHomeIp {
    original: CommittedIndexConstruct,
    vci: VolumeCoherencyInfo,
}

struct HomeWriter {
    label: LtfsLabel,
    ip: recovery::PartitionScan,
    witness: CleanDeferredWitness,
}

impl VolumeSession {
    fn take_home_baseline(
        self: Box<Self>,
        device: &dyn ScsiTransport,
        key: ReservationKey,
        base: CommittedIndexConstruct,
        eod: Option<u64>,
        old_ip: CommittedIndexConstruct,
    ) -> Result<Option<HomeWriter>> {
        if !device.has_sg_session_epoch()
            || device.medium_change_token().is_some()
            || !self.matches_deferred_device(device, key)
            || self.committed_construct.generation != base.generation
        {
            return Ok(None);
        }
        verify_index_label_mapping(&self.label)?;
        if self.committed_construct != base
            || self.dirty
            || !self.writable
            || !self.recovery.append_ok
            || eod.is_some_and(|end| self.p1_write_head != end || self.recovery.dp.eod != end)
            || self.label.volume_uuid != base.volume_uuid
            || self.label.blocksize as usize != BATCH_RECORD_BYTES
            || self
                .recovery
                .ip
                .last_index
                .as_ref()
                .map(CommittedIndexConstruct::recovered)
                != Some(old_ip)
        {
            return Err(TapeError::ReadIntegrity(
                "归槽写驱会话与 FDB 原卷尾或索引不同",
            ));
        }
        Ok(Some(HomeWriter {
            label: self.label,
            ip: self.recovery.ip,
            witness: self
                .deferred_witness
                .ok_or(TapeError::ReadIntegrity("归槽原写驱凭证缺失"))?,
        }))
    }
}

impl LtfsVolume<'_> {
    // This is the first visit to IP. A failed check leaves the original
    // plan sealed and the new DP intact. Never publish or retry from here.
    pub(super) fn check_home_ip_before_overwrite(&self, pending: &PendingHomeIp) -> Result<()> {
        let state = self
            .deferred_recovery
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("缺少归槽写驱会话"))?;
        let key = state.reservation;
        let check = || {
            self.check_deferred_handle()?;
            if state.execution_guard.is_none()
                || state.execution_guard != self.device.execution_guard()
                || !self.device.has_sg_session_epoch()
            {
                return Err(TapeError::ReadIntegrity("归槽覆盖前写驱资格改变"));
            }
            verify_holder_without_ua_retry(self.device, key)
        };
        check()?;
        let vcr = self
            .mam
            .read_vcr_deferred()?
            .filter(|v| crate::ltfs::mam::vcr_is_valid(v))
            .ok_or(TapeError::ReadIntegrity("归槽 DP 屏障后缺少 VCR"))?;
        let data = read_data_label(self.device)?;
        let label = verify_label_pair(read_index_label(self.device)?, data)?;
        if label.to_xml()? != self.label.to_xml()? {
            return Err(TapeError::ReadIntegrity("归槽双区卷标与原写驱不同"));
        }
        let read = recovery::read_managed_full_head(
            &self.drive,
            pending.original,
            &pending.vci,
            FullHeadRead::AfterLabel,
        )?;
        if read
            .last_index
            .as_ref()
            .map(CommittedIndexConstruct::recovered)
            != Some(pending.original)
            || read.eod != self.recovery.ip.eod
        {
            return Err(TapeError::ReadIntegrity("归槽旧 IP 或真实卷尾不同"));
        }
        let epoch = self.device.session_epoch();
        self.mam.recheck_home_vcr(&vcr)?;
        check()?;
        if epoch.is_none() || epoch != self.device.session_epoch() {
            return Err(TapeError::ReadIntegrity("归槽旧 IP 核验期间会话改变"));
        }
        Ok(())
    }
}

pub(super) struct IncrementalMount<'a> {
    pub volume: LtfsVolume<'a>,
    pub order: HomeIpOrder,
    pub vcr: Bytes,
    pub revision: Option<crate::scsi::transport::PartitionRevision>,
}

impl<'a> LtfsVolume<'a> {
    pub(super) fn mount_incremental_dp_first(
        device: &'a dyn ScsiTransport,
        probe: &dyn ScsiTransport,
        key: ReservationKey,
        base: CommittedIndexConstruct,
        dp_first_eod: Option<u64>,
        old_ip: CommittedIndexConstruct,
        writer: Option<Box<VolumeSession>>,
    ) -> Result<Option<IncrementalMount<'a>>> {
        if device.guarded_handle_id().is_none() || device.execution_guard().is_none() {
            return Ok(None);
        }
        // A clean SG writer still reads both labels and the old IP before
        // overwriting IP. Only a controller can substitute prior reads of
        // both physical labels and the complete IP from this very load.
        let retained = match (device.has_sg_session_epoch(), device.medium_change_token()) {
            (true, None) => None,
            (false, Some(token))
                if dp_first_eod.is_some() && device.supports_single_medium_mutation() =>
            {
                let Some(read) = probe.retained_home_read()? else {
                    return Ok(None);
                };
                require_dp_revision(probe, &read.dp_label.revision)?;
                let (label, ip) = validate_retained_home(base, old_ip, &read)?;
                Some((token, label, ip, read.dp_label.revision))
            }
            _ => return Ok(None),
        };
        if old_ip.incremental
            || old_ip.location.partition != PART_INDEX
            || old_ip.location.start_block != P0_INDEX_BLOCK
            || old_ip.volume_uuid != base.volume_uuid
            || old_ip.generation >= base.generation
        {
            return Err(TapeError::ReadIntegrity("归槽原增量与保留 IP 身份不同"));
        }
        // A missing tail or a stale MAM sample cannot clear a conflicting
        // observation from a still-valid session of this generation.
        let writer = match writer {
            Some(session) => session.take_home_baseline(device, key, base, dp_first_eod, old_ip)?,
            None => None,
        };
        let witness = writer.as_ref().map(|writer| writer.witness);
        let direct = dp_first_eod.and_then(|_| witness?.periodic_vcr);
        // Attribute reads and PR checks must not advance the original session.
        // Check before falling back, retrying incomplete VCI or moving tape.
        let check_writer = || {
            if witness.is_some_and(|saved| !saved.matches(device)) {
                return Err(TapeError::ReadIntegrity("归槽属性复核期间原写驱会话已改变"));
            }
            Ok(())
        };
        let sample = || -> Result<_> {
            let hints = fresh_hints(probe, old_ip, base, direct)?;
            check_writer()?;
            Ok(hints)
        };
        let first = sample()?;
        // Even without the current writer's tail, reject a fresh VCI
        // contradicting the recorded heads before entering generic recovery.
        let Some(eod) = dp_first_eod else {
            return Ok(None);
        };
        // An incomplete attribute sample used to send this handle to IP
        // before sampling again. With a proven layout and tail we can take
        // that second sample here. Never retry an error or a contradiction.
        let (vcr, hints) = match first {
            Some(sample) => sample,
            None => match sample()? {
                Some(sample) => sample,
                None => {
                    if let Some((_, _, _, revision)) = &retained {
                        require_dp_revision(probe, revision)?;
                    }
                    return Ok(None);
                }
            },
        };
        let budget = RecoveryBudget::default();
        let drive = TapeDrive::new(probe);
        verify_holder_without_ua_retry(probe, key)?;
        check_writer()?;
        let head = recovery::IncrementalHead::read(
            &drive,
            base,
            eod,
            hints[1]
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("缺少增量 DP VCI"))?,
            &budget,
        )?;
        verify_holder_without_ua_retry(probe, key)?;
        let (label, ip, order, revision) = if let Some(HomeWriter { label, ip, .. }) = writer {
            let vci = hints[0]
                .clone()
                .ok_or(TapeError::ReadIntegrity("归槽缺少旧 IP VCI"))?;
            (
                label,
                ip,
                HomeIpOrder::BeforeOverwrite(PendingHomeIp {
                    original: old_ip,
                    vci,
                }),
                None,
            )
        } else if let Some((token, label, ip, revision)) = retained {
            (label, ip, HomeIpOrder::BeforeDp(token), Some(revision))
        } else {
            // On SG the final IP read must still catch an overwrite during
            // the DP label read, even with an unchanged VCR.
            let data = read_data_label(probe)?;
            require_data_identity(&data, base)?;
            let index = read_index_label(probe)?;
            if index.volume_uuid != base.volume_uuid
                || index.blocksize as usize != BATCH_RECORD_BYTES
            {
                return Err(TapeError::ReadIntegrity("归槽 IP 标签与原增量布局不符"));
            }
            let ip = recovery::read_managed_full_head(
                &drive,
                old_ip,
                hints[0]
                    .as_ref()
                    .ok_or(TapeError::ReadIntegrity("缺少原 IP VCI"))?,
                FullHeadRead::AfterLabel,
            )?;
            verify_holder_without_ua_retry(probe, key)?;
            (
                verify_label_pair(index, data)?,
                ip,
                HomeIpOrder::AfterDp,
                None,
            )
        };
        drive.deferred_locate(1, None)?;
        drive.deferred_position(1, eod)?;
        let (report, chain) =
            head.finish(ip, &hints, matches!(order, HomeIpOrder::BeforeOverwrite(_)))?;
        Ok(Some(IncrementalMount {
            volume: Self::from_recovery_report(device, label, report, chain, &budget)?,
            order,
            vcr,
            revision,
        }))
    }
}
