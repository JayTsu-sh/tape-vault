//! Read the actual unindexed tail under the original admission, including a short final record.
//! Callers hold the original admission, rechecked in FDB. Never
//! return a reusable clean session until the complete file is published.
use super::*;
use crate::scsi::reservation::{ReservationKey, verify_holder_without_ua_retry};

impl LtfsVolume<'_> {
    /// Read-only inspection. A successful read proves the physical records,
    /// never durability or authority to resume writing.
    pub(crate) fn inspect_body_prefix(
        &self,
        baseline: crate::managed_catalog::ActiveIndexIdentity,
        key: ReservationKey,
        start: u64,
        length: u64,
        consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let block_size = u64::from(self.block_size);
        let records = length.div_ceil(block_size);
        self.inspect_body_records(
            baseline,
            key,
            start,
            records,
            (0..records).map(|record| (length - record * block_size).min(block_size) as usize),
            consume,
        )
    }

    /// The group supplies exact record lengths from its immutable admissions.
    /// Short records at member boundaries never stand for padded full blocks.
    pub(crate) fn inspect_body_records(
        &self,
        baseline: crate::managed_catalog::ActiveIndexIdentity,
        key: ReservationKey,
        start: u64,
        records: u64,
        mut lengths: impl Iterator<Item = usize>,
        mut consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let refuse = || TapeError::ReadIntegrity("续传前缀的执行权、物理基线或实际尾部不一致");
        let end = start.checked_add(records).ok_or_else(refuse)?;
        let (_, _, medium, lane) = self.deferred_mount.ok_or_else(refuse)?;
        let guard = self.device.execution_guard().ok_or_else(refuse)?;
        let lane = lane.ok_or_else(refuse)?;
        let _scope = self.device.pin_guarded_lane(Some(lane))?;
        let last = self.recovery.dp.last_index.as_ref().ok_or_else(refuse)?;
        let current = crate::managed_catalog::ActiveIndexIdentity::from(
            self.verified_deferred_recovery_index_construct()?,
        );
        let tail_matches = if records == 0 {
            self.recovery.dp.tail == recovery::TailKind::Complete
                && self.recovery.ip.tail == recovery::TailKind::Complete
                && self.recovery.append_ok
        } else {
            self.recovery.dp.tail == recovery::TailKind::UnindexedData
        };
        if self.reservation_guard != Some(key)
            || guard.0 != key.round()
            || self.deferred_recovery.is_some()
            || self.dirty
            || baseline != current
            || !tail_matches
            || self.recovery.restricted_reason().is_some()
            || !self.recovery.chain_ok
            || self.recovery.ip_ahead()
            || self.recovery.dp.eod != end
            || self.p1_write_head != end
            || last.end_block.checked_add(1) != Some(start)
            || self.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
            || !self.index.unknown_elements.is_empty()
            || self
                .index
                .volume_lock_state
                .as_deref()
                .is_some_and(|s| s != "unlocked")
        {
            return Err(refuse());
        }
        let verify = || {
            verify_holder_without_ua_retry(self.device, key)?;
            if self.device.medium_change_token() != medium
                || self.device.execution_guard() != Some(guard)
                || self.device.guarded_handle_id() != Some(lane)
            {
                return Err(refuse());
            }
            Ok(())
        };
        verify()?;
        self.drive.deferred_locate(1, None)?;
        self.drive.deferred_position(1, end)?;
        if records == 0 {
            return verify();
        }
        self.drive.deferred_locate(1, Some(start))?;
        self.drive.deferred_position(1, start)?;
        let mut block = crate::scsi::buffer::TransferBuffer::try_new(self.block_size as usize)
            .map_err(|_| TapeError::NotReady("无法分配前缀核验缓冲".into()))?;
        for record in start..end {
            let used = lengths
                .next()
                .filter(|used| *used > 0 && *used <= self.block_size as usize)
                .ok_or_else(refuse)?;
            self.drive
                .deferred_read_record(&mut block.as_mut_slice()[..used])?;
            self.drive.deferred_position(1, record + 1)?;
            consume(&block.as_slice()[..used])?;
        }
        if lengths.next().is_some() {
            return Err(refuse());
        }
        self.drive.deferred_locate(1, None)?;
        self.drive.deferred_position(1, end)?;
        verify()
    }

    #[cfg(test)]
    pub(crate) fn replay_segment_prefix(
        &mut self,
        baseline: crate::managed_catalog::ActiveIndexIdentity,
        key: ReservationKey,
        start: u64,
        length: u64,
        consume: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        if length == 0 {
            return Err(TapeError::ReadIntegrity("续传前缀不能为空"));
        }
        self.inspect_body_prefix(baseline, key, start, length, consume)?;
        self.deferred_mount = None;
        self.writable = true;
        self.restricted_reason = None;
        Ok(())
    }

    #[cfg(test)]
    /// Restore only the in-memory working index, never issue a data WRITE.
    /// The caller verified every segment against the original FDB record.
    pub(crate) fn restore_segment_layout(
        &mut self,
        path: &str,
        start: u64,
        length: u64,
        md5: Md5,
        sha256: Sha256,
    ) -> Result<()> {
        self.ensure_writable()?;
        if self.dirty
            || length == 0
            || start.checked_add(length.div_ceil(u64::from(self.block_size)))
                != Some(self.p1_write_head)
        {
            return Err(TapeError::ReadIntegrity("续传重建区间与物理布局不一致"));
        }
        self.register_appended_file(path, start, length, &[], None, Some(md5), Some(sha256))?;
        Ok(())
    }

    #[cfg(test)]
    /// Consecutive parts use the ordinary record writer. Only the final
    /// metadata, backed by a contiguous proven range, enters the LTFS index.
    pub(crate) fn finish_segment_layout(
        &mut self,
        path: &str,
        start: u64,
        size: u64,
        sha256: [u8; 32],
        md5: [u8; 16],
    ) -> Result<()> {
        self.ensure_writable()?;
        let (parts, name) = split_path(path)?;
        let mut dir = &mut self.working.root;
        let invalid = || TapeError::ReadIntegrity("续传最终区间与物理布局不一致");
        for part in parts {
            dir = dir
                .subdirs
                .iter_mut()
                .find(|d| d.name == part)
                .ok_or_else(invalid)?;
        }
        let node = dir
            .files
            .iter_mut()
            .find(|f| f.name == name)
            .ok_or_else(invalid)?;
        let [extent] = node.extents.as_mut_slice() else {
            return Err(invalid());
        };
        let block = u64::from(self.block_size);
        if !self.dirty
            || size == 0
            || extent.byte_offset != 0
            || extent.file_offset != 0
            || extent.partition != self.label.data_partition
            || extent.byte_count != node.length
            || extent
                .start_block
                .checked_sub(start)
                .and_then(|n| n.checked_mul(block))
                .and_then(|n| n.checked_add(node.length))
                != Some(size)
            || start.checked_add(size.div_ceil(block)) != Some(self.p1_write_head)
        {
            return Err(invalid());
        }
        node.length = size;
        extent.start_block = start;
        extent.byte_count = size;
        node.set_xattr(XATTR_MD5, &hex(&md5));
        node.set_xattr(XATTR_SHA256, &hex(&sha256));
        Ok(())
    }
}
