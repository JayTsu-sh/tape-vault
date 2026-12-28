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

    /// The original plan and readback establish the exact prefix. This
    /// barrier confirms its durability without creating a writable session.
    pub(crate) fn persist_recovered_range_prefix(
        &self,
        key: ReservationKey,
        end: u64,
    ) -> Result<SharedBodyEnd> {
        let refuse = || TapeError::ReadIntegrity("原区间前缀持久性执行权不同");
        let (_, _, medium, lane) = self.deferred_mount.ok_or_else(refuse)?;
        let guard = self.device.execution_guard().ok_or_else(refuse)?;
        let lane = lane.ok_or_else(refuse)?;
        let _scope = self.device.pin_guarded_lane(Some(lane))?;
        if guard.0 != key.round()
            || self.reservation_guard != Some(key)
            || self.p1_write_head != end
            || self.device.medium_change_token() != medium
            || self.device.guarded_handle_id() != Some(lane)
            || self.dirty
        {
            return Err(refuse());
        }
        self.drive.deferred_locate(1, None)?;
        verify_holder_without_ua_retry(self.device, key)?;
        self.drive.deferred_position(1, end)?;
        if self.device.medium_change_token() != medium
            || self.device.execution_guard() != Some(guard)
            || self.device.guarded_handle_id() != Some(lane)
        {
            return Err(refuse());
        }
        self.drive.deferred_body_barrier()?;
        let medium = self.device.medium_change_token();
        let session = self.device.session_epoch();
        verify_holder_without_ua_retry(self.device, key)?;
        self.drive.deferred_position(1, end)?;
        if self.device.medium_change_token() != medium
            || self.device.session_epoch() != session
            || self.device.execution_guard() != Some(guard)
            || self.device.guarded_handle_id() != Some(lane)
        {
            return Err(refuse());
        }
        let witness = SharedBodyEnd {
            reservation: key,
            end_block: end,
            session,
            medium,
            execution: Some(guard),
            guarded_handle: Some(lane),
        };
        witness.check_original(self.device)?;
        Ok(witness)
    }

    /// A complete readback may recover the final metadata without rewriting
    /// any body records. Only a fresh verified durability witness can enter
    /// this restricted registration path.
    pub(crate) fn register_recovered_range_complete(
        &mut self,
        witness: SharedBodyEnd,
        path: &str,
        start: u64,
        size: u64,
        md5: Md5,
        sha: Sha256,
    ) -> Result<()> {
        witness.check_original(self.device)?;
        if self.dirty
            || self.reservation_guard != Some(witness.reservation)
            || self.p1_write_head != witness.end_block
            || start.checked_add(size.div_ceil(u64::from(self.block_size)))
                != Some(witness.end_block)
            || self.working.find_file(path).is_some()
        {
            return Err(TapeError::ReadIntegrity("原区间整文件恢复布局不同"));
        }
        self.require_body_append_end(witness.reservation, witness.end_block)?;
        witness.check_original(self.device)?;
        self.register_appended_file(path, start, size, &[], None, Some(md5), Some(sha))?;
        self.retain_deferred_body_attempt(witness.reservation);
        Ok(())
    }

    /// Continue only a separately claimed and readback-verified original
    /// Range tail. The specialized mount stays restricted. No ordinary
    /// append, sync or unload is enabled by this method.
    pub(crate) fn append_recovered_range_suffix(
        &mut self,
        key: ReservationKey,
        start: u64,
        prefix: u64,
        size: u64,
        mut source: impl Read,
        mut observe: impl FnMut(&[u8]) -> Result<()>,
        path: &str,
        mut md5: Md5,
        mut sha: Sha256,
        expected: [u8; 32],
    ) -> Result<()> {
        let refuse = || TapeError::ReadIntegrity("原区间续写布局或执行权不同");
        let block = u64::from(self.block_size);
        let end = start.checked_add(size.div_ceil(block)).ok_or_else(refuse)?;
        let current = start.checked_add(prefix / block).ok_or_else(refuse)?;
        let (_, _, medium, lane) = self.deferred_mount.ok_or_else(refuse)?;
        let guard = self.device.execution_guard().ok_or_else(refuse)?;
        let lane = lane.ok_or_else(refuse)?;
        let _scope = self.device.pin_guarded_lane(Some(lane))?;
        if self.reservation_guard != Some(key)
            || guard.0 != key.round()
            || self.p1_write_head != current
            || prefix == 0
            || prefix >= size
            || !prefix.is_multiple_of(block)
            || self.dirty
            || self.device.medium_change_token() != medium
            || self.device.guarded_handle_id() != Some(lane)
            || self.working.find_file(path).is_some()
        {
            return Err(refuse());
        }
        self.drive.deferred_locate(1, None)?;
        verify_holder_without_ua_retry(self.device, key)?;
        self.drive.deferred_position(1, current)?;
        let mut witness = SharedBodyEnd {
            reservation: key,
            end_block: end,
            session: self.device.session_epoch(),
            medium,
            execution: Some(guard),
            guarded_handle: Some(lane),
        };
        witness.check_original(self.device)?;
        let result = (|| {
            let mut buffer = crate::scsi::buffer::TransferBuffer::try_new(self.block_size as usize)
                .map_err(|_| TapeError::NotReady("无法分配区间续写缓冲".into()))?;
            let mut remaining = size - prefix;
            while remaining != 0 {
                let used = remaining.min(block) as usize;
                let bytes = &mut buffer.as_mut_slice()[..used];
                source.read_exact(bytes)?;
                observe(bytes)?;
                md5.update(&*bytes);
                sha.update(&*bytes);
                witness.check_original(self.device)?;
                self.drive.deferred_write_record(bytes)?;
                witness.advance_original(self.device, crate::scsi::cdb::opcode::WRITE_6)?;
                remaining -= used as u64;
                self.p1_write_head += 1;
            }
            if source.read(&mut [0u8; 1])? != 0
                || <[u8; 32]>::from(sha.clone().finalize()) != expected
            {
                return Err(TapeError::ReadIntegrity("原区间续写整文件摘要或长度不同"));
            }
            verify_holder_without_ua_retry(self.device, key)?;
            self.drive.deferred_position(1, end)?;
            witness.check_original(self.device)?;
            self.drive.deferred_body_barrier()?;
            witness.advance_original(self.device, crate::scsi::cdb::opcode::WRITE_FILEMARKS_6)?;
            verify_holder_without_ua_retry(self.device, key)?;
            self.drive.deferred_position(1, end)?;
            witness.check_original(self.device)?;
            self.register_appended_file(path, start, size, &[], None, Some(md5), Some(sha))?;
            Ok(())
        })();
        self.retain_deferred_body_attempt(key);
        result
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
