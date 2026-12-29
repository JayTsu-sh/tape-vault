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

pub(crate) struct PendingIpRead<'a> {
    lane: &'a SharedCheckpointTransport<'a>,
    key: ReservationKey,
    early_label: Option<LtfsLabel>,
    hints: [Option<VolumeCoherencyInfo>; 2],
    dp: recovery::PartitionScan,
    old_ip: CommittedIndexConstruct,
    description: DeferredCheckpointDescription,
}

impl<'a> LtfsVolume<'a> {
    pub(crate) fn prepare_dp_first(
        lane: &'a SharedCheckpointTransport<'a>,
        key: ReservationKey,
        base: CommittedIndexConstruct,
        eod: u64,
        fixed_paged: bool,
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
        let Some(vcr) = Mam::with_partition(lane, 0)
            .read_vcr_deferred()?
            .filter(|v| crate::ltfs::mam::vcr_is_valid(v))
        else {
            return Ok(None);
        };
        let mut hints = [None, None];
        for (partition, expected) in [(0, old_ip), (1, base)] {
            let Some(vci) = Mam::with_partition(lane, partition).read_vci_deferred()? else {
                continue;
            };
            if !crate::ltfs::mam::vcr_matches(&vci.vcr, &vcr) {
                continue;
            }
            if vci.volume_uuid != base.volume_uuid
                || vci.generation != expected.generation
                || vci.block != expected.location.start_block
            {
                return Err(TapeError::ReadIntegrity("新鲜 VCI 与 FDB 原索引冲突"));
            }
            hints[partition as usize] = Some(vci);
        }
        if hints.iter().any(Option::is_none) {
            return Ok(None);
        }
        let early_label = if fixed_paged {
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
        home: Option<&mut HomeUnload>,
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

        // Stay at the DP tail through both DP reads. Visit the labels in
        // physical order only when leaving for IP, never before a DP reseek.
        let data = match self.early_label {
            Some(label) => label,
            None => read_data_label(lane)?,
        };
        require_data_identity(&data, self.description.dp)?;
        if data.blocksize as usize != BATCH_RECORD_BYTES {
            return Err(TapeError::ReadIntegrity("同代追平 DP 块长与原分页证明不同"));
        }
        let label = verify_label_pair(read_index_label(lane)?, data)?;
        verify_holder_without_ua_retry(lane, key)?;
        let ip = recovery::read_managed_full_head(
            &drive,
            self.old_ip,
            self.hints[0]
                .as_ref()
                .ok_or(TapeError::ReadIntegrity("IP VCI 缺失"))?,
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
        permit_overwrite()?;
        let receipt = volume
            .write_and_verify_ip_copy(&self.description, key, &xml, Some(lane), home, || {
                lane.check_retained_mount_lane(lane)
            })?
            .ok_or(TapeError::ReadIntegrity("缺少同代追平物理回执"))?;
        Ok((volume, receipt))
    }
}
