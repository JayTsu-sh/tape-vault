//! Shared-record planning and packing, deliberately separate from live body admission.
//!
//! The plan describes one physical group and its independent member byte ranges.
//! Experimental admission persists the plan and its proof atomically with
//! logical member reservations; this grants no permission to issue a WRITE.
//! Enabling a physical producer requires a versioned group admission, durable
//! record proof and recovery/compatibility protocol, including index publication.
#![allow(dead_code)]
use super::*;
use crate::error::{Result as TapeResult, TapeError};
use crate::scsi::buffer::TransferBuffer;
use crate::tape::commands::BATCH_RECORD_BYTES;
use std::io::Read;

// The #277 small-file experiment uses a 1 MiB upper bound. Combined with
// MAX_DEFERRED_GROUP_FILES this bounds the maximum logical input at 16 MiB.
const SHARED_MEMBER_MAX_BYTES: u64 = 1 << 20;
// Keep the complete independent plan below the FDB value limit even if all
// member requests contain long paths. This does not authorize writing a row.
const SHARED_PLAN_MAX_BYTES: usize = 90 << 10;
const SHARED_PLAN_HEADER_BYTES: usize = 193;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedTail {
    Short,
    ZeroPadded,
}

#[derive(Clone, Debug)]
pub(crate) struct SharedRecordMember {
    original: ActiveFileIntent,
    buffer_start: usize,
    buffer_end: usize,
    extents: Vec<Extent>,
}

impl SharedRecordMember {
    pub(crate) fn intent(&self) -> &ActiveFileIntent {
        &self.original
    }

    pub(crate) fn extents(&self) -> &[Extent] {
        &self.extents
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SharedRecordPlan {
    route: ActiveLibraryRoute,
    group: Uuid,
    index: ActiveIndexIdentity,
    reservation: crate::scsi::reservation::ReservationKey,
    partition: char,
    start_block: u64,
    end_block: u64,
    tail: SharedTail,
    valid_bytes: usize,
    physical_bytes: usize,
    members: Vec<SharedRecordMember>,
}

impl SharedRecordPlan {
    pub(crate) fn new(
        route: ActiveLibraryRoute,
        group: Uuid,
        start: &BodyBatchStart,
        intents: &[ActiveFileIntent],
        tail: SharedTail,
    ) -> Result<Self> {
        let invalid = || CatalogError::Invalid("共享记录成员范围或原执行身份无效");
        let first = intents.first().ok_or_else(invalid)?;
        let index = validate_body_start(route, group, start, first)?;
        if intents.len() > MAX_DEFERRED_GROUP_FILES || first.pool_id.is_none() {
            return Err(invalid());
        }
        let mut operation_ids = std::collections::HashSet::new();
        let mut file_ids = std::collections::HashSet::new();
        let mut paths = std::collections::HashSet::new();
        let mut members = Vec::with_capacity(intents.len());
        let mut offset = 0usize;
        for intent in intents {
            // This preliminary experiment deliberately restricts the candidate
            // domain to new files in one parent, one assigned volume/pool and
            // one owner. The live producer still needs an explicit policy/ACL
            // compatibility check, including replica constraints.
            validate_body_start(route, group, start, intent)?;
            if !volume_write_binding::is_drive_epoch(intent.owner_epoch)
                || intent.expected_version.is_some()
                || !matches!(intent.expected_digest, ContentDigest::Sha256(_))
                || intent.expected_size > SHARED_MEMBER_MAX_BYTES
                || intent.namespace != first.namespace
                || intent.library_serial != first.library_serial
                || intent.pool_id != first.pool_id
                || intent.barcode_constraint != first.barcode_constraint
                || intent.parent != first.parent
                || intent.parent_path != first.parent_path
                || intent.owner_epoch != first.owner_epoch
                || intent.volume_scan_id != first.volume_scan_id
                || !operation_ids.insert((intent.request_epoch, intent.operation_id))
                || !file_ids.insert(intent.file_id)
                || !paths.insert(intent.ltfs_path()?)
            {
                return Err(invalid());
            }
            let end = offset
                .checked_add(intent.expected_size as usize)
                .ok_or_else(invalid)?;
            let mut extents = Vec::new();
            let mut pos = offset;
            while pos < end {
                let within = pos % BATCH_RECORD_BYTES;
                let count = (end - pos).min(BATCH_RECORD_BYTES - within);
                let block = start
                    .block
                    .checked_add((pos / BATCH_RECORD_BYTES) as u64)
                    .ok_or_else(invalid)?;
                extents.push(Extent {
                    partition: start.partition,
                    start_block: block,
                    byte_offset: within as u64,
                    byte_count: count as u64,
                    file_offset: (pos - offset) as u64,
                });
                pos += count;
            }
            members.push(SharedRecordMember {
                original: intent.clone(),
                buffer_start: offset,
                buffer_end: end,
                extents,
            });
            offset = end;
        }
        let records = offset.div_ceil(BATCH_RECORD_BYTES);
        let end_block = start
            .block
            .checked_add(records as u64)
            .ok_or_else(invalid)?;
        if end_block > u64::from(u32::MAX)
            || offset as u64 > crate::managed_catalog::MAX_UPLOAD_DIGEST_BYTES
        {
            return Err(invalid());
        }
        let physical_bytes = match tail {
            SharedTail::Short => offset,
            SharedTail::ZeroPadded => records
                .checked_mul(BATCH_RECORD_BYTES)
                .ok_or_else(invalid)?,
        };
        let plan = Self {
            route,
            group,
            index,
            reservation: start.reservation,
            partition: start.partition,
            start_block: start.block,
            end_block,
            tail,
            valid_bytes: offset,
            physical_bytes,
            members,
        };
        if plan.encoded_body().len() + 32 > SHARED_PLAN_MAX_BYTES {
            return Err(invalid());
        }
        Ok(plan)
    }

    pub(crate) fn start_block(&self) -> u64 {
        self.start_block
    }

    pub(crate) fn end_block(&self) -> u64 {
        self.end_block
    }

    pub(crate) fn members(&self) -> &[SharedRecordMember] {
        &self.members
    }

    pub(crate) fn storage_bytes(&self) -> usize {
        if self.physical_bytes == 0 {
            0
        } else {
            TransferBuffer::storage_bytes(self.physical_bytes)
        }
    }

    /// Canonical independent group plan. Existing admission encoding is
    /// retained inside each member; its request epoch and operation UUID
    /// normally live in the reservation key and are included here explicitly.
    fn encoded_body(&self) -> Vec<u8> {
        let mut bytes = b"SRG1".to_vec();
        bytes.extend_from_slice(self.group.as_bytes());
        bytes.extend_from_slice(&routing::encode_active(self.route));
        bytes.extend_from_slice(self.index.volume_uuid.as_bytes());
        active_volume::encode_index(&mut bytes, self.index);
        bytes.push(self.partition as u8);
        bytes.extend_from_slice(&(BATCH_RECORD_BYTES as u32).to_be_bytes());
        bytes.extend_from_slice(&self.start_block.to_be_bytes());
        bytes.extend_from_slice(&self.end_block.to_be_bytes());
        bytes.extend_from_slice(&self.reservation.0.to_be_bytes());
        bytes.push(match self.tail {
            SharedTail::Short => 0,
            SharedTail::ZeroPadded => 1,
        });
        bytes.extend_from_slice(&(self.members.len() as u32).to_be_bytes());
        for member in &self.members {
            let encoded = encode(&member.original, 0);
            bytes.extend_from_slice(&member.original.request_epoch.to_be_bytes());
            bytes.extend_from_slice(member.original.operation_id.as_bytes());
            bytes.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&encoded);
        }
        bytes
    }

    fn fingerprint(&self) -> [u8; 32] {
        Sha256::new()
            .chain_update(b"tape-rs/shared-record-plan/1")
            .chain_update(self.encoded_body())
            .finalize()
            .into()
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = self.encoded_body();
        let digest = Sha256::new()
            .chain_update(b"tape-rs/shared-record-plan/1")
            .chain_update(&bytes)
            .finalize();
        bytes.extend_from_slice(&digest);
        bytes
    }

    /// Reconstruct only the exact original proposal. The distinct versioned
    /// codec cannot be interpreted by the existing ordinary reservation row.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("共享记录计划编码或原组身份无效");
        if !(SHARED_PLAN_HEADER_BYTES + 32..=SHARED_PLAN_MAX_BYTES).contains(&bytes.len())
            || &bytes[..4] != b"SRG1"
        {
            return Err(corrupt());
        }
        let end = bytes.len() - 32;
        let hash = Sha256::new()
            .chain_update(b"tape-rs/shared-record-plan/1")
            .chain_update(&bytes[..end])
            .finalize();
        if hash.as_slice() != &bytes[end..] {
            return Err(corrupt());
        }
        let group = uuid_from(&bytes[4..20]).map_err(|_| corrupt())?;
        let route = routing::decode_active(&bytes[20..93]).map_err(|_| corrupt())?;
        let volume = uuid_from(&bytes[93..109]).map_err(|_| corrupt())?;
        let index = active_volume::decode_index(volume, &bytes[109..159]).map_err(|_| corrupt())?;
        let start = BodyBatchStart {
            index: crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: index.volume_uuid,
                generation: index.generation,
                location: index.location,
                sha256: index.sha256,
                incremental: index.incremental,
            },
            partition: char::from(bytes[159]),
            block_size: u32::from_be_bytes(bytes[160..164].try_into().expect("fixed header")),
            block: read_u64(&bytes[164..172]),
            reservation: crate::scsi::reservation::ReservationKey(read_u64(&bytes[180..188])),
        };
        let tail = match bytes[188] {
            0 => SharedTail::Short,
            1 => SharedTail::ZeroPadded,
            _ => return Err(corrupt()),
        };
        let count = u32::from_be_bytes(bytes[189..193].try_into().expect("fixed header")) as usize;
        if !(1..=MAX_DEFERRED_GROUP_FILES).contains(&count) {
            return Err(corrupt());
        }
        let mut rest = &bytes[SHARED_PLAN_HEADER_BYTES..end];
        let mut members = Vec::with_capacity(count);
        for _ in 0..count {
            const MEMBER_HEADER: usize = 8 + 16 + 4;
            if rest.len() < MEMBER_HEADER {
                return Err(corrupt());
            }
            let request_epoch = read_u64(&rest[..8]);
            let operation = uuid_from(&rest[8..24]).map_err(|_| corrupt())?;
            let length =
                u32::from_be_bytes(rest[24..28].try_into().expect("fixed member header")) as usize;
            if !(33..=8192).contains(&length) || rest.len() < MEMBER_HEADER + length {
                return Err(corrupt());
            }
            let (member, permit) = decode(
                &rest[MEMBER_HEADER..MEMBER_HEADER + length],
                route.route.namespace,
                request_epoch,
                operation,
            )
            .map_err(|_| corrupt())?;
            if permit != 0 {
                return Err(corrupt());
            }
            members.push(member);
            rest = &rest[MEMBER_HEADER + length..];
        }
        if !rest.is_empty() {
            return Err(corrupt());
        }
        let plan = Self::new(route, group, &start, &members, tail).map_err(|_| corrupt())?;
        if plan.end_block != read_u64(&bytes[172..180]) || plan.encode() != bytes {
            return Err(corrupt());
        }
        Ok(plan)
    }
}

/// One aligned allocation of final physical record bytes. Each original
/// member's source is read directly into its own contiguous range, including
/// any cross-record boundary. No intermediate whole-file buffer or concat.
/// Incomplete, excess or mismatched input cannot yield a packed group.
pub(crate) struct PackedSharedRecords {
    plan: SharedRecordPlan,
    buffer: Option<TransferBuffer>,
}

impl PackedSharedRecords {
    pub(crate) fn fill<R: Read>(
        plan: SharedRecordPlan,
        sources: impl IntoIterator<Item = R>,
        budget_bytes: usize,
    ) -> TapeResult<Self> {
        if plan.storage_bytes() > budget_bytes {
            return Err(TapeError::NotReady("共享记录最终缓冲超过已授予预算".into()));
        }
        let mut buffer = if plan.physical_bytes == 0 {
            None
        } else {
            Some(
                TransferBuffer::try_new(plan.physical_bytes)
                    .map_err(|_| TapeError::NotReady("共享记录缓冲分配失败".into()))?,
            )
        };
        let bytes = buffer
            .as_mut()
            .map(TransferBuffer::as_mut_slice)
            .unwrap_or(&mut []);
        let mut sources = sources.into_iter();
        for member in &plan.members {
            let mut source = sources
                .next()
                .ok_or(TapeError::ReadIntegrity("共享组缺少原成员正文"))?;
            let slot = &mut bytes[member.buffer_start..member.buffer_end];
            source.read_exact(slot)?;
            // Require the original length to include the EOF condition. The
            // caller must supply an already bounded, complete small input.
            loop {
                match source.read(&mut [0u8; 1]) {
                    Ok(0) => break,
                    Ok(_) => return Err(TapeError::ReadIntegrity("共享组成员正文超过原长度")),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            if member.original.expected_digest != ContentDigest::Sha256(Sha256::digest(slot).into())
            {
                return Err(TapeError::ReadIntegrity("共享组成员正文摘要不符"));
            }
        }
        if sources.next().is_some() {
            return Err(TapeError::ReadIntegrity("共享组包含额外成员正文"));
        }
        // TransferBuffer starts zeroed, and fills are limited to member
        // slices. This explicit tail clear also makes reuse safe if a future
        // implementation changes how the one allocation is obtained.
        bytes[plan.valid_bytes..].fill(0);
        Ok(Self { plan, buffer })
    }

    pub(crate) fn plan(&self) -> &SharedRecordPlan {
        &self.plan
    }

    pub(crate) fn records(&self) -> impl Iterator<Item = &[u8]> {
        self.buffer
            .as_ref()
            .map(TransferBuffer::as_slice)
            .unwrap_or(&[])
            .chunks(BATCH_RECORD_BYTES)
    }

    /// Hash actual physical record lengths and contents, including any zero
    /// padding and neighboring member bytes. This is preparation evidence,
    /// not a durable issued-command or barrier receipt.
    pub(crate) fn record_proof(&self) -> SharedRecordProof {
        SharedRecordProof {
            plan: self.plan.fingerprint(),
            records: self
                .records()
                .map(|bytes| (bytes.len(), Sha256::digest(bytes).into()))
                .collect(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SharedRecordProof {
    plan: [u8; 32],
    records: Vec<(usize, [u8; 32])>,
}

impl SharedRecordProof {
    /// Versioned preparation proof. Ordinary body admission cannot consume
    /// this row. Keeping the
    /// record proof independent of the member-level v3 proof avoids silently
    /// reinterpreting an aligned admission as a shared one on takeover.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = b"SRP1".to_vec();
        bytes.extend_from_slice(&self.plan);
        bytes.extend_from_slice(&(self.records.len() as u32).to_be_bytes());
        for (length, digest) in &self.records {
            bytes.extend_from_slice(&(*length as u32).to_be_bytes());
            bytes.extend_from_slice(digest);
        }
        let checksum = Sha256::new()
            .chain_update(b"tape-rs/shared-record-proof/1")
            .chain_update(&bytes)
            .finalize();
        bytes.extend_from_slice(&checksum);
        bytes
    }

    pub(crate) fn decode(plan: &SharedRecordPlan, bytes: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("共享记录准备证明编码或范围不符");
        const HEADER: usize = 4 + 32 + 4;
        const RECORD: usize = 4 + 32;
        let count = (plan.end_block - plan.start_block) as usize;
        let end = HEADER + count * RECORD;
        if bytes.len() != end + 32 || &bytes[..4] != b"SRP1" {
            return Err(corrupt());
        }
        let original = plan.fingerprint();
        if bytes[4..36] != original || bytes[36..40] != (count as u32).to_be_bytes() {
            return Err(corrupt());
        }
        let checksum = Sha256::new()
            .chain_update(b"tape-rs/shared-record-proof/1")
            .chain_update(&bytes[..end])
            .finalize();
        if checksum.as_slice() != &bytes[end..] {
            return Err(corrupt());
        }
        let mut records = Vec::with_capacity(count);
        for (index, raw) in bytes[HEADER..end].chunks_exact(RECORD).enumerate() {
            let length = u32::from_be_bytes(raw[..4].try_into().expect("fixed record")) as usize;
            let expected =
                (plan.physical_bytes - index * BATCH_RECORD_BYTES).min(BATCH_RECORD_BYTES);
            if length != expected {
                return Err(corrupt());
            }
            records.push((length, raw[4..].try_into().expect("fixed SHA-256")));
        }
        Ok(Self {
            plan: original,
            records,
        })
    }

    /// Verify only a contiguous physically observed record prefix from the
    /// original group start. An empty prefix or an observed match is never
    /// permission to retransmit, cancel or publish a shared reservation.
    pub(crate) fn verify_prefix<'a>(
        &self,
        plan: &SharedRecordPlan,
        records: impl IntoIterator<Item = &'a [u8]>,
    ) -> TapeResult<u64> {
        if self.plan != plan.fingerprint()
            || self.records.len() as u64 != plan.end_block - plan.start_block
        {
            return Err(TapeError::ReadIntegrity("共享记录证明不属于原组"));
        }
        let mut count = 0;
        for observed in records {
            let expected = self
                .records
                .get(count)
                .ok_or(TapeError::ReadIntegrity("共享记录读回超过原预约"))?;
            if observed.len() != expected.0
                || <[u8; 32]>::from(Sha256::digest(observed)) != expected.1
            {
                return Err(TapeError::ReadIntegrity("共享记录读回长度或摘要不符"));
            }
            count += 1;
        }
        Ok(plan.start_block + count as u64)
    }
}

#[cfg(test)]
mod tests;

/// One original physical range and its prepared record proofs. The encoding
/// occupies the existing volume admission prefix so v1/v3 admission and
/// recovery fail closed while this experimental group remains unresolved.
pub(crate) struct PendingSharedRecords {
    plan: SharedRecordPlan,
    proof: SharedRecordProof,
}

impl PendingSharedRecords {
    pub(crate) fn plan(&self) -> &SharedRecordPlan {
        &self.plan
    }

    pub(crate) fn proof(&self) -> &SharedRecordProof {
        &self.proof
    }

    fn encode(&self) -> Vec<u8> {
        let plan = self.plan.encode();
        let mut bytes = b"SRR1".to_vec();
        bytes.extend_from_slice(&(plan.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&plan);
        bytes.extend_from_slice(&self.proof.encode());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("共享记录原预约编码无效");
        if bytes.len() < 8 || &bytes[..4] != b"SRR1" {
            return Err(corrupt());
        }
        let length = u32::from_be_bytes(bytes[4..8].try_into().expect("fixed header")) as usize;
        if length > SHARED_PLAN_MAX_BYTES || bytes.len() < 8 + length {
            return Err(corrupt());
        }
        let plan = SharedRecordPlan::decode(&bytes[8..8 + length])?;
        let proof = SharedRecordProof::decode(&plan, &bytes[8 + length..])?;
        Ok(Self { plan, proof })
    }

    fn key(&self) -> Vec<u8> {
        let mut key = volume_prefix(self.plan.members[0].intent());
        key.extend_from_slice(self.plan.group.as_bytes());
        key
    }

    /// Every logical member claim must still match the single physical
    /// reservation. An extra member or missing claim prevents recovery.
    async fn require_original_claims(&self, tr: &Transaction) -> Result<()> {
        let first = self.plan.members[0].intent();
        let rows = read_page(
            tr,
            &super::super::volume_prefix(first.volume_id, first.volume_generation),
            None,
            MAX_DEFERRED_GROUP_FILES,
            false,
        )
        .await?;
        if rows.next.is_some()
            || rows.items.len() != self.plan.members.len()
            || !read_page(
                tr,
                &super::super::upgraded_prefix(first.volume_id, first.volume_generation),
                None,
                1,
                false,
            )
            .await?
            .items
            .is_empty()
        {
            return Err(CatalogError::Corrupt("共享记录组原成员占用不完整"));
        }
        for member in &self.plan.members {
            let intent = member.intent();
            let Some((saved, _)) = matching_at(tr, &receipt_stub(intent)).await? else {
                return Err(CatalogError::Incomplete);
            };
            if saved != *intent
                || !claims_match(tr, intent).await?
                || !rows.items.iter().any(|(key, value)| {
                    *key == super::super::volume_key(intent)
                        && value.as_slice() == intent.namespace.as_bytes()
                })
            {
                return Err(CatalogError::Corrupt("共享记录组原成员身份或占用改变"));
            }
        }
        Ok(())
    }
}

impl ManagedCatalog {
    /// Experimental admission only. Reserve the exact original member set,
    /// physical range and proof in one transaction. No physical execution
    /// authority, release, or publication follows from success.
    pub(crate) async fn reserve_active_shared_records(
        &self,
        packed: &PackedSharedRecords,
    ) -> Result<()> {
        let pending = PendingSharedRecords {
            plan: packed.plan.clone(),
            proof: packed.record_proof(),
        };
        let plan = pending.plan();
        let first = plan.members[0].intent();
        let tr = self.db.create_trx()?;
        volume_write_binding::require_for_route(
            &tr,
            &first.library_serial,
            plan.route,
            first.owner_epoch,
            first.volume_id,
        )
        .await?;
        volume_write_binding::require_body_reservation_at(&tr, first, plan.reservation).await?;
        if active_volume::request_current_index(&tr, &receipt_stub(first)).await?
            != Some(plan.index)
            || active_volume::recovery_active(&tr, first.volume_id).await?
        {
            return Err(CatalogError::PoolBusy);
        }
        // Initially the physical debit equals the sum of member bytes. The
        // padded tail still needs its own capacity debit before admission.
        if plan.tail != SharedTail::Short {
            return Err(CatalogError::Invalid("共享记录填充尾部容量尚未准入"));
        }
        let key = pending.key();
        let value = pending.encode();
        let rows = read_page(&tr, &volume_prefix(first), None, 2, false).await?;
        match rows.items.as_slice() {
            [(saved_key, saved_value)] if *saved_key == key && *saved_value == value => {
                return pending.require_original_claims(&tr).await;
            }
            [] => {}
            _ => return Err(CatalogError::PoolBusy),
        }
        Self::verify_append_tail_at(
            &tr,
            &first.library_serial,
            plan.route,
            first.owner_epoch,
            plan.index,
            plan.start_block,
        )
        .await?;
        if active_volume::deferred_ip_debt_at(&tr, first.volume_id)
            .await?
            .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        control::node_attempts::require_no_node_pending_at(&tr, first.volume_id).await?;
        if tr
            .get(
                &active_batch::batch_key(first.volume_id, first.volume_generation),
                false,
            )
            .await?
            .is_some()
            || tr
                .get(
                    &active_batch::prepared_batch_key(first.volume_id, first.volume_generation),
                    false,
                )
                .await?
                .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        let pool = first.pool_id.ok_or(CatalogError::Incomplete)?;
        control::fs_node_tasks::require_pool_writable_in(&tr, first.namespace, pool, true).await?;
        for member in plan.members() {
            let intent = member.intent();
            if control::reclaim::require_intent_in(
                &tr,
                intent,
                control::reclaim::ReclaimProtocolContext::Single,
            )
            .await?
            .is_some()
                || control::replicated_pools::archive::authorize_deferred_member(&tr, intent, false)
                    .await?
                || s3_upload::parents::for_receipt(&tr, &receipt_stub(intent))
                    .await?
                    .is_some()
                || durable::group_manifest_exists(&tr, intent).await?
                || durable::member_evidence_exists(&tr, intent).await?
            {
                return Err(CatalogError::PoolBusy);
            }
            if Self::reserve_active_file_at(
                &tr,
                intent,
                control::reclaim::ReclaimProtocolContext::Single,
                None,
                true,
            )
            .await?
                != PublishOutcome::Registered
            {
                return Err(CatalogError::PoolBusy);
            }
        }
        tr.set(&key, &value);
        pending.require_original_claims(&tr).await?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    /// Discover the frozen group after an uncertain result. The new owner
    /// may inspect its original proof; the original range never changes.
    pub(crate) async fn pending_shared_records(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Option<PendingSharedRecords>> {
        let tr = self.db.create_trx()?;
        let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
            &tr,
            serial,
            route,
            writer_epoch,
            volume,
            reservation,
        )
        .await?;
        let rows = read_page(&tr, &volume_prefix_for(namespace, volume), None, 2, false).await?;
        let [(key, bytes)] = rows.items.as_slice() else {
            return if rows.items.is_empty() {
                Ok(None)
            } else {
                Err(CatalogError::PoolBusy)
            };
        };
        if !bytes.starts_with(b"SRR1") {
            return Err(CatalogError::PoolBusy);
        }
        let pending = PendingSharedRecords::decode(bytes)?;
        let first = pending.plan.members[0].intent();
        if pending.key() != *key
            || first.namespace != namespace
            || first.volume_id != volume
            || first.library_serial != serial
            || pending.plan.route != route
        {
            return Err(CatalogError::Corrupt("共享记录原组与恢复卷身份不同"));
        }
        pending.require_original_claims(&tr).await?;
        Ok(Some(pending))
    }
}
