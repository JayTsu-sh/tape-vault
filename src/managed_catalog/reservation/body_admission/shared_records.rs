//! Experimental shared-record packing, one-shot physical admission and S4 handoff.
//!
//! One group retains its independent logical member identities and exact record
//! digests. Experimental admission alone grants no WRITE authority. A distinct
//! issued record consumes that authority once; the original pending record
//! blocks ordinary recovery until the same group's S4 index is confirmed.
#![allow(dead_code)]
mod deferred_checkpoint;
mod deferred_debt;
mod metadata;
mod mixed;
pub(crate) use metadata::SharedMetadata;
mod standalone;
pub(crate) use deferred_checkpoint::SharedCheckpointTransport;
pub(in crate::managed_catalog) use deferred_checkpoint::shared_history_description_at;
pub(crate) use mixed::IssuedMixedSharedRecords;
pub(in crate::managed_catalog) use mixed::{
    confirmed_historical_ordinary_at, confirmed_mixed_ordinary_receipt_at,
    mixed_history_description_at,
};
mod deferred_publish;
mod paged_checkpoint;
pub(in crate::managed_catalog::reservation::body_admission) use paged_checkpoint::shared_physical_records;
mod paged_shared;
use super::*;
use crate::error::{Result as TapeResult, TapeError};
use crate::scsi::buffer::TransferBuffer;
use crate::tape::commands::BATCH_RECORD_BYTES;
pub(in crate::managed_catalog) use deferred_publish::{
    confirmed_shared_receipt_at, shared_source_at,
};
pub(in crate::managed_catalog::reservation::body_admission) use paged_shared::{
    PagedSharedGroup, SharedGroupSummary, load_original_identity_at,
    load_original_member_identity_at, load_pending_at as load_paged_shared_at,
};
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
    pub(in crate::managed_catalog::reservation::body_admission) route: ActiveLibraryRoute,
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
        if start.block_size as usize != BATCH_RECORD_BYTES
            || intents.len() > MAX_DEFERRED_GROUP_FILES
            || first.pool_id.is_none()
        {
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

    pub(crate) fn partition(&self) -> char {
        self.partition
    }

    pub(crate) fn start_block(&self) -> u64 {
        self.start_block
    }

    pub(crate) fn end_block(&self) -> u64 {
        self.end_block
    }

    pub(crate) fn group(&self) -> Uuid {
        self.group
    }

    pub(crate) fn reservation(&self) -> crate::scsi::reservation::ReservationKey {
        self.reservation
    }

    pub(crate) fn index(&self) -> ActiveIndexIdentity {
        self.index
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
    metadata: SharedMetadata,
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
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        crate::shared_copy_audit::allocation(
            plan.members()
                .iter()
                .map(|member| member.intent().operation_id),
            bytes,
        );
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
            #[cfg(all(test, feature = "hardware-fault-tests"))]
            crate::shared_copy_audit::observe(crate::shared_copy_audit::Stage::MemberDigest, slot);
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
        let metadata = SharedMetadata::defaults(&plan);
        Ok(Self {
            plan,
            buffer,
            metadata,
        })
    }

    pub(crate) fn plan(&self) -> &SharedRecordPlan {
        &self.plan
    }

    pub(crate) fn bind_metadata(&mut self, metadata: SharedMetadata) -> Result<()> {
        metadata.require_plan(&self.plan)?;
        self.metadata = metadata;
        Ok(())
    }

    pub(crate) fn member_bytes(&self, member: &SharedRecordMember) -> &[u8] {
        &self
            .buffer
            .as_ref()
            .map(TransferBuffer::as_slice)
            .unwrap_or(&[])[member.buffer_start..member.buffer_end]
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

/// One consumed execution claim. Its constructor is private to the FDB
/// transaction which persisted the original physical command authority.
pub(crate) struct IssuedSharedRecords<'a>(&'a PackedSharedRecords);

impl<'a> IssuedSharedRecords<'a> {
    pub(crate) fn packed(self) -> &'a PackedSharedRecords {
        self.0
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

    pub(crate) fn records(&self) -> &[(usize, [u8; 32])] {
        &self.records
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
        self.encode_with_magic(b"SRR1")
    }

    fn encode_with_magic(&self, magic: &[u8; 4]) -> Vec<u8> {
        let plan = self.plan.encode();
        let mut bytes = magic.to_vec();
        bytes.extend_from_slice(&(plan.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&plan);
        bytes.extend_from_slice(&self.proof.encode());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        Self::decode_with_magic(bytes, b"SRR1")
    }

    fn decode_with_magic(bytes: &[u8], magic: &[u8; 4]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("共享记录原预约编码无效");
        if bytes.len() < 8 || &bytes[..4] != magic {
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

    fn execution_key(&self) -> Vec<u8> {
        let mut key = [
            PREFIX,
            b"shared-record-issued/1/",
            self.plan.members[0].intent().namespace.as_bytes(),
        ]
        .concat();
        key.extend_from_slice(self.plan.members[0].intent().volume_id.as_bytes());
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

/// Immutable deferred shared reservation and record proofs. The normal build
/// decodes original evidence; automatic producer selection remains unqualified.
pub(crate) struct DeferredSharedReservation(PendingSharedRecords, [u8; 32]);

impl DeferredSharedReservation {
    fn new(packed: &PackedSharedRecords) -> Result<Self> {
        let pending = PendingSharedRecords {
            plan: packed.plan.clone(),
            proof: packed.record_proof(),
        };
        packed.metadata.require_plan(packed.plan())?;
        Self::validate(pending, packed.metadata.fingerprint())
    }

    fn validate(pending: PendingSharedRecords, metadata: [u8; 32]) -> Result<Self> {
        // A qualified paged session can start or append one exact short record
        // when no second compatible input is ready. All standalone and legacy
        // mixed producers independently require multiple nonempty members.
        let short_singleton = matches!(pending.plan.members.as_slice(), [member]
            if member.intent().expected_size > 0
            && member.intent().expected_size < BATCH_RECORD_BYTES as u64
            && pending.plan.tail == SharedTail::Short);
        let reservation = Self(pending, metadata);
        if !short_singleton {
            reservation.require_multiple_members()?;
        }
        Ok(reservation)
    }

    fn require_multiple_members(&self) -> Result<()> {
        if self
            .plan()
            .members
            .iter()
            .filter(|member| member.intent().expected_size > 0)
            .count()
            < 2
        {
            return Err(CatalogError::Invalid("延迟共享记录需要至少两个非空成员"));
        }
        Ok(())
    }

    pub(in crate::managed_catalog::reservation::body_admission) fn encode(&self) -> Vec<u8> {
        let mut bytes = self.0.encode_with_magic(b"SRD1");
        bytes.extend_from_slice(&self.1);
        let fingerprint = Sha256::new()
            .chain_update(b"tape-rs/deferred-shared-reservation/1")
            .chain_update(&bytes)
            .finalize();
        bytes.extend_from_slice(&fingerprint);
        bytes
    }

    pub(in crate::managed_catalog::reservation::body_admission) fn decode(
        bytes: &[u8],
    ) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("延迟共享记录预约指纹无效");
        let end = bytes.len().checked_sub(32).ok_or_else(corrupt)?;
        let expected = Sha256::new()
            .chain_update(b"tape-rs/deferred-shared-reservation/1")
            .chain_update(&bytes[..end])
            .finalize();
        if expected.as_slice() != &bytes[end..] {
            return Err(corrupt());
        }
        let metadata_end = end.checked_sub(32).ok_or_else(corrupt)?;
        Self::validate(
            PendingSharedRecords::decode_with_magic(&bytes[..metadata_end], b"SRD1")?,
            bytes[metadata_end..end].try_into().unwrap(),
        )
    }

    fn phase_key(&self, phase: &[u8]) -> Vec<u8> {
        let first = self.plan().members[0].intent();
        shared_phase_key(first.namespace, first.volume_id, self.plan().group(), phase)
    }

    pub(in crate::managed_catalog::reservation::body_admission) fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(self.encode()).into()
    }

    pub(crate) fn plan(&self) -> &SharedRecordPlan {
        self.0.plan()
    }

    pub(crate) fn proof(&self) -> &SharedRecordProof {
        self.0.proof()
    }
}

fn shared_phase_key(namespace: Uuid, volume: Uuid, group: Uuid, phase: &[u8]) -> Vec<u8> {
    [
        PREFIX,
        b"shared-deferred/1/",
        phase,
        namespace.as_bytes(),
        volume.as_bytes(),
        group.as_bytes(),
    ]
    .concat()
}

fn retired_claim_corrupt() -> CatalogError {
    CatalogError::Corrupt("已结清共享原成员存在无效预约")
}

/// A retired original may share a target with an actual later reservation.
/// Malformed or orphan claim bytes cannot corroborate historical settlement.
async fn require_later_claim_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    claim_key: Vec<u8>,
) -> Result<()> {
    let Some(raw) = tr.get(&claim_key, false).await? else {
        return Ok(());
    };
    let original = super::super::claim_value(intent);
    if raw.len() != original.len() || raw.as_ref() == original {
        return Err(retired_claim_corrupt());
    }
    let epoch = read_u64(&raw[..8]);
    let operation = uuid_from(&raw[8..])?;
    if epoch == 0 || operation.is_nil() {
        return Err(retired_claim_corrupt());
    }
    let reservation_key = [
        requests::epoch_prefix(b'0', intent.namespace, epoch),
        operation.as_bytes().to_vec(),
    ]
    .concat();
    let saved = tr
        .get(&reservation_key, false)
        .await?
        .ok_or_else(retired_claim_corrupt)?;
    let (later, _) = super::super::decode(&saved, intent.namespace, epoch, operation)?;
    if (claim_key != path_key(&later) && claim_key != file_key(&later))
        || !claims_match(tr, &later).await?
        || tr
            .get(&super::super::volume_key(&later), false)
            .await?
            .as_deref()
            != Some(later.namespace.as_bytes())
    {
        return Err(retired_claim_corrupt());
    }
    Ok(())
}

/// An original cannot remain reserved once the exact shared checkpoint has
/// retired its Q. A newly reserved target must belong to another exact attempt.
async fn require_retired_member_at(tr: &Transaction, intent: &ActiveFileIntent) -> Result<()> {
    let stub = receipt_stub(intent);
    if matching_at(tr, &stub).await?.is_some()
        || tr
            .get(&super::super::volume_key(intent), false)
            .await?
            .is_some()
        || tr
            .get(&super::super::upgraded_key_for(&stub), false)
            .await?
            .is_some()
        || tr.get(&requests::intent_key(&stub), false).await?.is_some()
        || tr
            .get(&active_batch::claim_key(&stub), false)
            .await?
            .is_some()
        || tr.get(&record_key(intent), false).await?.is_some()
    {
        return Err(retired_claim_corrupt());
    }
    require_later_claim_at(tr, intent, path_key(intent)).await?;
    require_later_claim_at(tr, intent, file_key(intent)).await?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SharedBodyPhase {
    Reserved,
    IssuedUnconfirmed,
    Registered,
    Published,
}

impl SharedBodyPhase {
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Reserved => "已预约",
            Self::IssuedUnconfirmed => "已发令，结果未确认",
            Self::Registered => "正文已登记",
            Self::Published => "已发布",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PendingSharedRecovery {
    pub(crate) namespace: Uuid,
    pub(crate) group: Uuid,
    pub(crate) mixed: bool,
    pub(crate) phase: SharedBodyPhase,
}

/// Classify the exact deferred reservation read from the original volume
/// range. This is recovery discovery only, and carries no command authority.
/// A legacy SRR1 row, mixed envelope or incomplete phase cannot be mistaken
/// for the ordinary body append protocol.

pub(super) async fn classify_pending_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    namespace: Uuid,
    volume: Uuid,
    writer_epoch: u64,
    rows: &Page<(Vec<u8>, Vec<u8>)>,
) -> Result<PendingSharedRecovery> {
    let corrupt = || CatalogError::Corrupt("延迟共享原预约与阶段不同");
    let prefix = volume_prefix_for(namespace, volume);
    let mut shared = rows
        .items
        .iter()
        .filter(|(key, _)| key.len() == prefix.len() + 16);
    let (key, raw) = shared.next().ok_or_else(corrupt)?;
    if shared.next().is_some() || rows.next.is_some() {
        return Err(corrupt());
    }
    let pending = DeferredSharedReservation::decode(raw)?;
    let first = pending.plan().members()[0].intent();
    if pending.0.key() != *key
        || first.namespace != namespace
        || first.volume_id != volume
        || first.library_serial != serial
        || pending.plan().route != route
        || active_volume::request_current_index(tr, &receipt_stub(first)).await?
            != Some(pending.plan().index())
    {
        return Err(corrupt());
    }
    volume_write_binding::require_execution_at(tr, namespace, volume, writer_epoch).await?;
    pending.require_multiple_members()?;
    let mixed = rows.items.len() > 1;
    let issue = tr.get(&pending.phase_key(b"issued/"), false).await?;
    if mixed {
        mixed::require_pending_at(tr, &pending, issue.as_deref()).await?;
    } else {
        require_no_live_frontier_at(tr, namespace, volume).await?;
        pending.0.require_original_claims(tr).await?;
        standalone::require_no_suffix_at(tr, &pending).await?;
        SharedMetadata::load_at(tr, &pending).await?;
        if issue
            .as_deref()
            .is_some_and(|raw| standalone::issue_time(&pending, raw).is_err())
            || tr.get(&pending.0.execution_key(), false).await?.is_some()
        {
            return Err(corrupt());
        }
    }
    for phase in [
        b"cancelled/".as_slice(),
        b"settled-original/",
        b"settled/",
        b"mixed-original/",
        b"mixed-settled/",
    ] {
        if tr.get(&pending.phase_key(phase), false).await?.is_some() {
            return Err(corrupt());
        }
    }
    let body = tr.get(&pending.phase_key(b"body/"), false).await?;
    let publication = tr.get(&pending.phase_key(b"published/"), false).await?;
    if publication.is_none() {
        for member in pending.plan().members() {
            let intent = member.intent();
            if tr
                .get(
                    &op_key(namespace, intent.request_epoch, intent.operation_id),
                    false,
                )
                .await?
                .is_some()
                || tr
                    .get(
                        &deferred_publish::source_key(
                            namespace,
                            volume,
                            intent.request_epoch,
                            intent.operation_id,
                        ),
                        false,
                    )
                    .await?
                    .is_some()
            {
                return Err(corrupt());
            }
        }
    }
    let was_issued = issue.is_some();
    let phase = match (issue, body, publication) {
        (None, None, None) | (Some(_), None, None) => {
            deferred_debt::Debt::require_absent_at(tr, &pending).await?;
            if was_issued {
                SharedBodyPhase::IssuedUnconfirmed
            } else {
                SharedBodyPhase::Reserved
            }
        }
        (Some(_), Some(_), publication) => {
            let group = if mixed {
                mixed::load_group_at(tr, namespace, volume, pending.plan().group())
                    .await?
                    .ok_or_else(corrupt)?
            } else {
                deferred_publish::Group::load_at(tr, namespace, volume, pending.plan().group())
                    .await?
            };
            if group.settled || group.pending.fingerprint() != pending.fingerprint() {
                return Err(corrupt());
            }
            if publication.is_some() {
                group.require_published(tr).await?;
                SharedBodyPhase::Published
            } else {
                SharedBodyPhase::Registered
            }
        }
        _ => return Err(corrupt()),
    };
    Ok(PendingSharedRecovery {
        namespace,
        group: pending.plan().group(),
        mixed,
        phase,
    })
}

/// Immutable completed body-only proof. Its original hash binds every member,
/// record digest, physical range and reservation. No index authority follows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DeferredSharedBodyProof {
    original: [u8; 32],
    issued: [u8; 32],
    device: [u8; 32],
    debt: [u8; 32],
}

impl DeferredSharedBodyProof {
    fn binding(&self) -> [u8; 32] {
        Sha256::new()
            .chain_update(b"tape-rs/deferred-shared-body-binding/1")
            .chain_update(self.original)
            .chain_update(self.issued)
            .chain_update(self.device)
            .finalize()
            .into()
    }

    fn encode(&self) -> Vec<u8> {
        let mut raw = [
            b"SRB2".as_slice(),
            &self.original,
            &self.issued,
            &self.device,
            &self.debt,
        ]
        .concat();
        let hash = Sha256::new()
            .chain_update(b"tape-rs/deferred-shared-body-proof/1")
            .chain_update(&raw)
            .finalize();
        raw.extend_from_slice(&hash);
        raw
    }

    fn decode(pending: &DeferredSharedReservation, issue: &[u8], raw: &[u8]) -> Result<Self> {
        if raw.len() != 164
            || !raw.starts_with(b"SRB2")
            || raw[4..36] != pending.fingerprint()
            || &raw[36..68] != Sha256::digest(issue).as_slice()
            || Sha256::new()
                .chain_update(b"tape-rs/deferred-shared-body-proof/1")
                .chain_update(&raw[..132])
                .finalize()
                .as_slice()
                != &raw[132..]
        {
            return Err(CatalogError::Corrupt("延迟共享正文原持久证明不同"));
        }
        Ok(Self {
            original: pending.fingerprint(),
            issued: Sha256::digest(issue).into(),
            device: raw[68..100].try_into().expect("checked proof"),
            debt: raw[100..132].try_into().expect("checked debt"),
        })
    }
}

/// Verify the saved original physical plan, S4 identity and complete sealed
/// handoff at the observation transaction's own read version.
#[allow(clippy::too_many_arguments)]
pub(in crate::managed_catalog) async fn require_shared_observation_at(
    tr: &Transaction,
    key: &[u8],
    value: &[u8],
    history_key: &[u8],
    history_value: &[u8],
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    eod: Option<u64>,
    batch: Uuid,
    owner_epoch: u64,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<()> {
    let pending = PendingSharedRecords::decode(value)?;
    let first = pending.plan.members[0].intent();
    require_no_live_frontier_at(tr, first.namespace, first.volume_id).await?;
    volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &first.library_serial,
        pending.plan.route,
        owner_epoch,
        first.volume_id,
        reservation,
    )
    .await?;
    let eod = eod.ok_or(CatalogError::Incomplete)?;
    let mut expected = b"SRS1".to_vec();
    active_volume::encode_index(&mut expected, current);
    expected.extend_from_slice(&eod.to_be_bytes());
    expected.extend_from_slice(value);
    if pending.key() != key
        || pending.execution_key() != history_key
        || pending.plan.index != previous
        || pending.plan.group != batch
        || current.volume_uuid != previous.volume_uuid
        || current.generation != pending.plan.members[0].intent().volume_generation
        || current.location.start_block != pending.plan.end_block + 1
        || eod <= current.location.start_block
        || expected != history_value
        || tr.get(key, false).await?.as_deref() != Some(value)
        || tr.get(history_key, false).await?.as_deref() != Some(history_value)
    {
        return Err(CatalogError::PoolBusy);
    }
    active_batch::require_shared_handoff_at(
        tr,
        batch,
        &pending
            .plan
            .members
            .iter()
            .map(SharedRecordMember::intent)
            .collect::<Vec<_>>(),
    )
    .await
}

impl ManagedCatalog {
    /// Experimental admission only. Reserve the exact original member set,
    /// physical range and proof in one transaction. No physical execution
    /// authority, release, or publication follows from success.
    #[cfg(any(test, feature = "hardware-fault-tests"))]
    pub(crate) async fn reserve_active_shared_records(
        &self,
        packed: &PackedSharedRecords,
    ) -> Result<()> {
        let pending = PendingSharedRecords {
            plan: packed.plan.clone(),
            proof: packed.record_proof(),
        };
        let value = pending.encode();
        self.reserve_shared_records_inner(&pending, &value, &[], None, false, false)
            .await
    }

    /// Retain the qualified original clean lane through reservation and issue.
    pub(crate) async fn reserve_deferred_shared_records_on_lane<'device>(
        &self,
        volume: &mut LtfsVolume<'device>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<crate::ltfs::volume::DeferredSharedIssueGuard<'device>> {
        let guard = volume.deferred_shared_issue_guard()?;
        self.reserve_deferred_shared_records_with_guard(volume, packed, &guard)
            .await?;
        Ok(guard)
    }

    /// The actor captures this exact guard before packing or other work that
    /// can span asynchronous preparation. Never rebase the clean channel.
    pub(crate) async fn reserve_deferred_shared_records_with_guard(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
    ) -> TapeResult<()> {
        volume.require_shared_clean_baseline(guard)?;
        self.reserve_deferred_shared_records(volume, packed).await?;
        guard.check()
    }

    pub(crate) async fn reserve_first_paged_shared_records_with_guard(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
        queueable: bool,
    ) -> TapeResult<()> {
        volume.require_shared_clean_baseline(guard)?;
        self.reserve_initial_shared_records(volume, packed, true, queueable)
            .await?;
        guard.check()
    }

    pub(crate) async fn reserve_deferred_shared_records(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<()> {
        self.reserve_initial_shared_records(volume, packed, false, false)
            .await
    }

    async fn reserve_initial_shared_records(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        paged: bool,
        queueable: bool,
    ) -> TapeResult<()> {
        volume.require_deferred_shared_execution_capability()?;
        let pending = DeferredSharedReservation::new(packed)
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        if !paged {
            pending
                .require_multiple_members()
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
        }
        let start = volume.body_append_start()?;
        let plan = pending.plan();
        if start.block_size as usize != BATCH_RECORD_BYTES
            || ActiveIndexIdentity::from(start.index) != plan.index
            || start.partition != plan.partition
            || start.block != plan.start_block
            || start.reservation != plan.reservation
        {
            return Err(TapeError::ReadIntegrity("延迟共享记录原卷、预约或位置不同"));
        }
        for member in plan.members() {
            let path = member
                .intent()
                .ltfs_path()
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
            let (parent, _) = path
                .rsplit_once('/')
                .ok_or(TapeError::ReadIntegrity("延迟共享原父目录缺失"))?;
            if volume.index().find_directory(parent).is_none()
                || volume.index().find_file(&path).is_some()
            {
                return Err(TapeError::ReadIntegrity("延迟共享仅允许现有父目录新文件"));
            }
        }
        self.reserve_shared_records_inner(
            &pending.0,
            &pending.encode(),
            &[
                pending.phase_key(b"cancelled/"),
                pending.phase_key(b"issued/"),
                pending.phase_key(b"body/"),
            ],
            Some(&packed.metadata),
            paged,
            queueable,
        )
        .await
        .map_err(|error| TapeError::Catalog(error.to_string()))
    }

    pub(crate) async fn pending_deferred_shared_records(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Option<DeferredSharedReservation>> {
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
        if rows.items.is_empty() {
            return Ok(None);
        }
        let [(key, bytes)] = rows.items.as_slice() else {
            return Err(CatalogError::PoolBusy);
        };
        let pending = DeferredSharedReservation::decode(bytes)?;
        let first = pending.plan().members[0].intent();
        if rows.next.is_some()
            || pending.0.key() != *key
            || first.namespace != namespace
            || first.volume_id != volume
            || first.library_serial != serial
            || pending.plan().route != route
        {
            return Err(CatalogError::Corrupt("延迟共享原预约卷身份不同"));
        }
        pending.0.require_original_claims(&tr).await?;
        Ok(Some(pending))
    }

    async fn require_deferred_shared_attempt_at(
        tr: &Transaction,
        pending: &DeferredSharedReservation,
    ) -> Result<()> {
        let plan = pending.plan();
        let first = plan.members[0].intent();
        volume_write_binding::require_for_route(
            tr,
            &first.library_serial,
            plan.route,
            first.owner_epoch,
            first.volume_id,
        )
        .await?;
        volume_write_binding::require_execution_at(
            tr,
            first.namespace,
            first.volume_id,
            first.owner_epoch,
        )
        .await?;
        volume_write_binding::require_body_reservation_at(tr, first, plan.reservation).await?;
        if !paged_shared::require_initial_paged_attempt_at(tr, pending).await? {
            pending.require_multiple_members()?;
            require_no_live_frontier_at(tr, first.namespace, first.volume_id).await?;
        }
        Self::verify_reserved_append_tail_at(
            tr,
            &first.library_serial,
            plan.route,
            first.owner_epoch,
            plan.index,
            plan.start_block,
        )
        .await?;
        if active_volume::request_current_index(tr, &receipt_stub(first)).await? != Some(plan.index)
            || active_volume::recovery_active(tr, first.volume_id).await?
            || tr.get(&pending.0.key(), false).await?.as_deref()
                != Some(pending.encode().as_slice())
            || tr.get(&pending.0.execution_key(), false).await?.is_some()
            || tr
                .get(&pending.phase_key(b"cancelled/"), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        pending.0.require_original_claims(tr).await
    }

    /// Cancel only the exact still-unissued original group. The issue and
    /// cancellation transactions conflict on the same pending and phase keys.
    pub(crate) async fn cancel_deferred_shared_records(
        &self,
        packed: &PackedSharedRecords,
    ) -> Result<()> {
        let pending = DeferredSharedReservation::new(packed)?;
        let tr = self.db.create_trx()?;
        let cancelled = pending.phase_key(b"cancelled/");
        let value = pending.encode();
        if tr.get(&cancelled, false).await?.as_deref() == Some(value.as_slice())
            && tr.get(&pending.0.key(), false).await?.is_none()
            && tr
                .get(&pending.phase_key(b"issued/"), false)
                .await?
                .is_none()
            && tr.get(&pending.phase_key(b"body/"), false).await?.is_none()
        {
            SharedMetadata::require_absent_at(&tr, &pending).await?;
            return Ok(());
        }
        Self::require_deferred_shared_attempt_at(&tr, &pending).await?;
        standalone::require_body_only_at(&tr, &pending).await?;
        let metadata = standalone::require_original_metadata_at(&tr, &pending).await?;
        deferred_debt::Debt::require_absent_at(&tr, &pending).await?;
        if tr
            .get(&pending.phase_key(b"issued/"), false)
            .await?
            .is_some()
            || tr.get(&pending.phase_key(b"body/"), false).await?.is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        if paged_shared::require_initial_paged_attempt_at(&tr, &pending).await? {
            durable::debt::frontier::paged::cancel_shared_first_at(&tr, &pending).await?;
        }
        for member in pending.plan().members() {
            let intent = member.intent();
            let stub = receipt_stub(intent);
            let (_, permit) = matching_at(&tr, &stub)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            let terminal = op_key(intent.namespace, intent.request_epoch, intent.operation_id);
            if tr.get(&terminal, false).await?.is_some()
                || tr.get(&requests::intent_key(&stub), false).await?.is_some()
                || tr
                    .get(&active_batch::claim_key(&stub), false)
                    .await?
                    .is_some()
            {
                return Err(CatalogError::PoolBusy);
            }
            maintenance::release(&tr, intent.namespace, permit)
                .await?
                .apply(&tr);
            tr.set(
                &terminal,
                &requests::terminal_value(&cancellation_fingerprint(intent), None),
            );
            super::super::clear(&tr, intent);
        }
        volume_write_binding::refund_unissued_shared_space_at(
            &tr,
            pending.plan().members[0].intent(),
            pending.plan().physical_bytes as u64,
        )
        .await?;
        metadata.clear_at(&tr, &pending);
        tr.set(&cancelled, &value);
        tr.clear(&pending.0.key());
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    async fn issue_deferred_shared_record(
        &self,
        pending: &DeferredSharedReservation,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
    ) -> Result<Vec<u8>> {
        let tr = self.db.create_trx()?;
        Self::require_deferred_shared_attempt_at(&tr, pending).await?;
        standalone::require_body_only_at(&tr, pending).await?;
        standalone::require_original_metadata_at(&tr, pending).await?;
        deferred_debt::Debt::require_absent_at(&tr, pending).await?;
        let issued = pending.phase_key(b"issued/");
        if tr.get(&issued, false).await?.is_some()
            || tr.get(&pending.phase_key(b"body/"), false).await?.is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        let value = standalone::issue_value(
            pending,
            guard.fingerprint(),
            &crate::ltfs::label::ltfs_time_now(),
        );
        guard.check().map_err(|_| CatalogError::OwnerFenced)?;
        tr.set(&issued, &value);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(value)
    }

    /// Simulate losing the original issue transaction reply before execution.
    #[cfg(test)]
    pub(crate) async fn fixture_deferred_shared_lose_issue_reply(
        &self,
        volume: &LtfsVolume<'_>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<()> {
        let catalog = |error: CatalogError| TapeError::Catalog(error.to_string());
        let pending = DeferredSharedReservation::new(packed).map_err(catalog)?;
        let guard = volume.deferred_shared_issue_guard()?;
        self.issue_deferred_shared_record(&pending, &guard)
            .await
            .map_err(catalog)?;
        Ok(())
    }

    /// Consume the separate one-shot SRD1 issue authority and persist only a
    /// body proof. The local volume is frozen for the future checkpoint protocol.
    #[cfg(test)]
    pub(crate) async fn append_deferred_shared_group(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<DeferredSharedBodyProof> {
        self.append_standalone_body(volume, packed, None, || {})
            .await
            .map(|(proof, _)| proof)
    }

    #[cfg(test)]
    pub(crate) async fn fixture_append_deferred_shared_after_issue(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        after_issue: impl FnOnce(),
    ) -> TapeResult<DeferredSharedBodyProof> {
        self.append_standalone_body(volume, packed, None, after_issue)
            .await
            .map(|(proof, _)| proof)
    }

    async fn append_standalone_body(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        verified_lane: Option<&crate::ltfs::volume::DeferredSharedIssueGuard<'_>>,
        after_issue: impl FnOnce(),
    ) -> TapeResult<(DeferredSharedBodyProof, crate::ltfs::volume::SharedBodyEnd)> {
        let catalog = |error: CatalogError| TapeError::Catalog(error.to_string());
        volume.require_deferred_shared_execution_capability()?;
        let pending = DeferredSharedReservation::new(packed).map_err(catalog)?;
        let result = async {
            let fallback;
            let guard = match verified_lane {
                Some(guard) => {
                    volume.require_shared_clean_baseline(guard)?;
                    guard
                }
                None => {
                    fallback = volume.deferred_shared_issue_guard()?;
                    &fallback
                }
            };
            let value = self
                .issue_deferred_shared_record(&pending, guard)
                .await
                .map_err(catalog)?;
            after_issue();
            let issued = pending.phase_key(b"issued/");
            let body = pending.phase_key(b"body/");
            let mut end = volume.append_deferred_shared_records(
                IssuedSharedRecords(packed),
                guard,
                standalone::issue_time(&pending, &value).map_err(catalog)?,
                &packed.metadata.attributes(packed.plan()).map_err(catalog)?,
                verified_lane.is_some(),
            )?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            Self::require_deferred_shared_attempt_at(&tr, &pending)
                .await
                .map_err(catalog)?;
            standalone::require_body_only_at(&tr, &pending)
                .await
                .map_err(catalog)?;
            let metadata = standalone::require_original_metadata_at(&tr, &pending)
                .await
                .map_err(catalog)?;
            if tr
                .get(&issued, false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .as_deref()
                != Some(value.as_slice())
                || tr
                    .get(&body, false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
            {
                return Err(catalog(CatalogError::PoolBusy));
            }
            let mut proof = DeferredSharedBodyProof {
                original: pending.fingerprint(),
                issued: Sha256::digest(&value).into(),
                device: volume.verify_deferred_shared_body_end(&mut end)?,
                debt: [0; 32],
            };
            let debt = deferred_debt::Debt::capture(
                &pending,
                &proof,
                volume.index(),
                volume.staged_index(),
            )
            .map_err(catalog)?;
            debt.require_metadata(
                standalone::issue_time(&pending, &value).map_err(catalog)?,
                &metadata.attributes(pending.plan()).map_err(catalog)?,
            )
            .map_err(catalog)?;
            proof.debt = debt.fingerprint();
            debt.store_at(&tr, &pending).await.map_err(catalog)?;
            tr.set(&body, &proof.encode());
            if paged_shared::require_initial_paged_attempt_at(&tr, &pending)
                .await
                .map_err(catalog)?
            {
                let first = pending.plan().members()[0].intent();
                let group = PagedSharedGroup::load_at(&tr, first, pending.plan().group(), false)
                    .await
                    .map_err(catalog)?;
                durable::debt::frontier::paged::prepare_shared_registered_at(&tr, &group)
                    .await
                    .map_err(catalog)?;
            }
            volume.require_mixed_shared_body_witness(&end)?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            volume.require_mixed_shared_body_witness(&end)?;
            Ok((proof, end))
        }
        .await;
        volume.retain_deferred_body_attempt(pending.plan().reservation());
        result
    }

    #[cfg(test)]
    pub(crate) async fn deferred_shared_body_proof(
        &self,
        packed: &PackedSharedRecords,
    ) -> Result<Option<DeferredSharedBodyProof>> {
        let pending = DeferredSharedReservation::new(packed)?;
        let tr = self.db.create_trx()?;
        Self::require_deferred_shared_attempt_at(&tr, &pending).await?;
        let Some(raw) = tr.get(&pending.phase_key(b"body/"), false).await? else {
            deferred_debt::Debt::require_absent_at(&tr, &pending).await?;
            return Ok(None);
        };
        let issued = tr
            .get(&pending.phase_key(b"issued/"), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        standalone::issue_time(&pending, &issued)?;
        let proof = DeferredSharedBodyProof::decode(&pending, &issued, &raw)?;
        deferred_debt::Debt::load_at(&tr, &pending, &proof).await?;
        Ok(Some(proof))
    }

    #[cfg(test)]
    pub(crate) async fn fixture_replay_deferred_shared_debt(
        &self,
        packed: &PackedSharedRecords,
        base: &crate::ltfs::index::LtfsIndex,
    ) -> Result<crate::ltfs::index::LtfsIndex> {
        let pending = DeferredSharedReservation::new(packed)?;
        let tr = self.db.create_trx()?;
        Self::require_deferred_shared_attempt_at(&tr, &pending).await?;
        let body = tr
            .get(&pending.phase_key(b"body/"), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let issue = tr
            .get(&pending.phase_key(b"issued/"), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let proof = DeferredSharedBodyProof::decode(&pending, &issue, &body)?;
        deferred_debt::Debt::load_at(&tr, &pending, &proof)
            .await?
            .replay(&pending, base)
    }

    async fn reserve_shared_records_inner(
        &self,
        pending: &PendingSharedRecords,
        value: &[u8],
        blocked_keys: &[Vec<u8>],
        metadata: Option<&SharedMetadata>,
        paged: bool,
        queueable: bool,
    ) -> Result<()> {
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
        volume_write_binding::require_execution_at(
            &tr,
            first.namespace,
            first.volume_id,
            first.owner_epoch,
        )
        .await?;
        volume_write_binding::require_body_reservation_at(&tr, first, plan.reservation).await?;
        require_no_live_frontier_at(&tr, first.namespace, first.volume_id).await?;
        if active_volume::request_current_index(&tr, &receipt_stub(first)).await?
            != Some(plan.index)
            || active_volume::recovery_active(&tr, first.volume_id).await?
        {
            return Err(CatalogError::PoolBusy);
        }
        for key in blocked_keys {
            if tr.get(key, false).await?.is_some() {
                return Err(CatalogError::PoolBusy);
            }
        }
        let deferred = if value.starts_with(b"SRD1") {
            let deferred = DeferredSharedReservation::decode(value)?;
            standalone::require_body_only_at(&tr, &deferred).await?;
            let prepared = metadata.ok_or(CatalogError::Incomplete)?;
            if prepared.fingerprint() != deferred.1 {
                return Err(CatalogError::Corrupt("共享原预约属性根不同"));
            }
            prepared.require_source_at(&tr, deferred.plan()).await?;
            deferred_debt::Debt::require_absent_at(&tr, &deferred).await?;
            Some(deferred)
        } else {
            None
        };
        let key = pending.key();
        let rows = read_page(&tr, &volume_prefix(first), None, 2, false).await?;
        match rows.items.as_slice() {
            [(saved_key, saved_value)] if *saved_key == key && saved_value.as_slice() == value => {
                if let Some(deferred) = &deferred {
                    SharedMetadata::load_at(&tr, deferred).await?;
                }
                return pending.require_original_claims(&tr).await;
            }
            [] => {}
            _ => return Err(CatalogError::PoolBusy),
        }
        if let Some(deferred) = &deferred {
            SharedMetadata::require_absent_at(&tr, deferred).await?;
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
            .is_some_and(|debt| !paged || debt != plan.index)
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
        if paged {
            let raw = tr
                .get(&control::pool_key(first.namespace, pool), false)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            let policy = control::decode_pool(pool, &raw)?;
            let count =
                active_volume::file_count_at(&tr, &first.library_serial, first.volume_id).await?;
            if count
                .checked_add(plan.members().len() as u64)
                .is_none_or(|count| count > policy.file_limit)
            {
                return Err(CatalogError::PoolBusy);
            }
        }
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
                if paged {
                    GroupVerification::PagedShared
                } else {
                    GroupVerification::Verified
                },
            )
            .await?
                != PublishOutcome::Registered
            {
                return Err(CatalogError::PoolBusy);
            }
        }
        let padding = (plan.physical_bytes - plan.valid_bytes) as u64;
        if padding != 0 {
            volume_write_binding::plan_space_debit_bytes(&tr, first, padding, false)
                .await?
                .ok_or(CatalogError::OwnerFenced)?
                .apply(&tr);
        }
        if let Some(deferred) = &deferred {
            metadata
                .expect("validated shared metadata")
                .store_at(&tr, deferred);
        }
        tr.set(&key, value);
        pending.require_original_claims(&tr).await?;
        if paged {
            let deferred = deferred.as_ref().ok_or(CatalogError::Incomplete)?;
            durable::debt::frontier::paged::reserve_shared_first_at(&tr, deferred).await?;
            if queueable {
                Box::pin(volume_write_binding::qualify_open_paged_route_at(
                    &tr,
                    plan.route,
                    first,
                    plan.reservation(),
                    true,
                ))
                .await?;
            }
        }
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    /// Consume execution exactly once. A lost transaction reply is itself
    /// indeterminate and never permits a subsequent caller to reissue WRITE.
    #[cfg(any(test, feature = "hardware-fault-tests"))]
    pub(in crate::managed_catalog) async fn begin_shared_execution<'a>(
        &self,
        packed: &'a PackedSharedRecords,
    ) -> Result<IssuedSharedRecords<'a>> {
        let pending = PendingSharedRecords {
            plan: packed.plan.clone(),
            proof: packed.record_proof(),
        };
        let first = pending.plan.members[0].intent();
        let tr = self.db.create_trx()?;
        volume_write_binding::require_for_route(
            &tr,
            &first.library_serial,
            pending.plan.route,
            first.owner_epoch,
            first.volume_id,
        )
        .await?;
        volume_write_binding::require_execution_at(
            &tr,
            first.namespace,
            first.volume_id,
            first.owner_epoch,
        )
        .await?;
        volume_write_binding::require_body_reservation_at(&tr, first, pending.plan.reservation)
            .await?;
        require_no_live_frontier_at(&tr, first.namespace, first.volume_id).await?;
        Self::verify_reserved_append_tail_at(
            &tr,
            &first.library_serial,
            pending.plan.route,
            first.owner_epoch,
            pending.plan.index,
            pending.plan.start_block,
        )
        .await?;
        if tr.get(&pending.key(), false).await?.as_deref() != Some(pending.encode().as_slice())
            || tr.get(&pending.execution_key(), false).await?.is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        pending.require_original_claims(&tr).await?;
        tr.set(&pending.execution_key(), &pending.encode());
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(IssuedSharedRecords(packed))
    }

    /// Experimental guarded physical producer, with the ordinary S4 batch as
    /// its publication boundary. The exact shared proof remains durable.
    #[cfg(any(test, feature = "hardware-fault-tests"))]
    pub(crate) async fn append_shared_group(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<Vec<PreparedActiveFile>> {
        self.append_shared_group_inner(volume, packed, true, std::future::ready(Ok(())))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_append_shared_without_observation(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<Vec<PreparedActiveFile>> {
        self.append_shared_group_inner(volume, packed, false, std::future::ready(Ok(())))
            .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_append_shared_after_body(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        after_body: impl std::future::Future<Output = TapeResult<()>>,
    ) -> TapeResult<Vec<PreparedActiveFile>> {
        self.append_shared_group_inner(volume, packed, true, after_body)
            .await
    }

    #[cfg(any(test, feature = "hardware-fault-tests"))]
    async fn append_shared_group_inner(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        observe: bool,
        after_body: impl std::future::Future<Output = TapeResult<()>>,
    ) -> TapeResult<Vec<PreparedActiveFile>> {
        let catalog = |e: CatalogError| TapeError::Catalog(e.to_string());
        volume.require_shared_execution_capability()?;
        let result = async {
            self.reserve_active_shared_records(packed)
                .await
                .map_err(catalog)?;
            let issued = self.begin_shared_execution(packed).await.map_err(catalog)?;
            let end = volume.append_shared_records(issued)?;
            after_body.await?;
            let pending = PendingSharedRecords {
                plan: packed.plan.clone(),
                proof: packed.record_proof(),
            };
            let mut files = Vec::with_capacity(pending.plan.members.len());
            for member in pending.plan.members() {
                let path = member.intent().ltfs_path().map_err(catalog)?;
                let file = prepare_active_file(volume, &path, member.intent()).map_err(catalog)?;
                if volume
                    .pending_file_node(&path)
                    .map(|node| node.extents.as_slice())
                    != Some(member.extents())
                {
                    return Err(TapeError::ReadIntegrity("共享记录原文件区间改变"));
                }
                files.push(file);
            }
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let first = pending.plan.members[0].intent();
            volume_write_binding::require_for_route(
                &tr,
                &first.library_serial,
                pending.plan.route,
                first.owner_epoch,
                first.volume_id,
            )
            .await
            .map_err(catalog)?;
            volume_write_binding::require_execution_at(
                &tr,
                first.namespace,
                first.volume_id,
                first.owner_epoch,
            )
            .await
            .map_err(catalog)?;
            volume_write_binding::require_body_reservation_at(&tr, first, pending.plan.reservation)
                .await
                .map_err(catalog)?;
            require_no_live_frontier_at(&tr, first.namespace, first.volume_id)
                .await
                .map_err(catalog)?;
            if tr
                .get(&pending.key(), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .as_deref()
                != Some(pending.encode().as_slice())
                || tr
                    .get(&pending.execution_key(), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .as_deref()
                    != Some(pending.encode().as_slice())
            {
                return Err(catalog(CatalogError::PoolBusy));
            }
            pending
                .require_original_claims(&tr)
                .await
                .map_err(catalog)?;
            for (file, member) in files.iter().zip(pending.plan.members()) {
                let (intent, permit) = matching_at(&tr, &file.receipt)
                    .await
                    .map_err(catalog)?
                    .ok_or_else(|| catalog(CatalogError::Incomplete))?;
                if &intent != member.intent()
                    || !parent_matches_at(&tr, &intent).await.map_err(catalog)?
                {
                    return Err(catalog(CatalogError::PoolBusy));
                }
                let receipt = &file.receipt;
                if receipt.size != 0 {
                    let digest: [u8; 32] = Sha256::digest(packed.member_bytes(member)).into();
                    body_layouts::store_upload_digests_at(&tr, receipt, &[digest])
                        .await
                        .map_err(catalog)?;
                }
                // The sealed batch consumes original reservations in the same transaction.
                tr.set(
                    &requests::intent_key(receipt),
                    &requests::encode_intent(receipt, permit),
                );
                tr.set(
                    &super::super::upgraded_key(&intent),
                    &super::super::encode_version(&intent, permit, 2),
                );
            }
            active_batch::stage_shared_batch_at(&tr, pending.plan.group, &files)
                .await
                .map_err(catalog)?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let (current, eod) = volume.commit_shared_records(end)?;
            let current = ActiveIndexIdentity::from(current);
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            volume_write_binding::require_for_route(
                &tr,
                &first.library_serial,
                pending.plan.route,
                first.owner_epoch,
                first.volume_id,
            )
            .await
            .map_err(catalog)?;
            volume_write_binding::require_execution_at(
                &tr,
                first.namespace,
                first.volume_id,
                first.owner_epoch,
            )
            .await
            .map_err(catalog)?;
            volume_write_binding::require_body_reservation_at(&tr, first, pending.plan.reservation)
                .await
                .map_err(catalog)?;
            require_no_live_frontier_at(&tr, first.namespace, first.volume_id)
                .await
                .map_err(catalog)?;
            if current.generation != first.volume_generation
                || tr
                    .get(&pending.key(), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .as_deref()
                    != Some(pending.encode().as_slice())
                || tr
                    .get(&pending.execution_key(), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .as_deref()
                    != Some(pending.encode().as_slice())
            {
                return Err(catalog(CatalogError::PoolBusy));
            }
            active_batch::require_shared_batch_at(
                &tr,
                pending.plan.group,
                files.iter().map(|file| file.receipt.clone()).collect(),
            )
            .await
            .map_err(catalog)?;
            for (member, file) in pending.plan.members().iter().zip(&files) {
                let path = member.intent().ltfs_path().map_err(catalog)?;
                let observed = prepare_committed_active_file(volume, &path, member.intent())
                    .map_err(catalog)?;
                if observed.receipt != file.receipt
                    || volume
                        .index()
                        .find_file(&path)
                        .map(|node| node.extents.as_slice())
                        != Some(member.extents())
                {
                    return Err(TapeError::ReadIntegrity("共享记录 S4 原成员区间或收据改变"));
                }
            }
            // Record the verified S4 identity while keeping SRR1 frozen.
            // Only atomic observation of this exact identity releases it.
            let mut confirmed = b"SRS1".to_vec();
            active_volume::encode_index(&mut confirmed, current);
            confirmed.extend_from_slice(&eod.to_be_bytes());
            confirmed.extend_from_slice(&pending.encode());
            tr.set(&pending.execution_key(), &confirmed);

            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            if !observe {
                return Ok(files);
            }
            // Observation consumes the frozen SRR1 in the very same transaction
            // as the exact S4 index identity and EOD.
            let (key, original, history_key, history_value) = (
                pending.key(),
                pending.encode(),
                pending.execution_key(),
                confirmed,
            );
            let mut count = 0u64;
            volume.index().walk_files(|_, _| count += 1);
            let outcome = self
                .record_shared_active_volume_index(
                    &first.library_serial,
                    first.owner_epoch,
                    first.volume_id,
                    pending.plan.group,
                    pending.plan.index,
                    current,
                    count,
                    eod,
                    &key,
                    &original,
                    &history_key,
                    &history_value,
                    pending.plan.reservation,
                )
                .await
                .map_err(catalog)?;
            if !matches!(
                outcome,
                ActiveIndexOutcome::Recorded | ActiveIndexOutcome::AlreadyRecorded
            ) {
                return Err(catalog(CatalogError::PoolBusy));
            }
            Ok(files)
        }
        .await;
        if let Err(error) = &result {
            volume.freeze_original_body_confirmation(error);
        }
        result
    }

    /// Recover an observed-on-device SRS1 whose final catalog observation was
    /// not committed. Only the original exact sealed history may be consumed.
    /// An issued SRR1, even with a complete physical tail, cannot use this path.
    #[cfg(feature = "fdb")]
    pub(crate) async fn recover_shared_s4_observation(
        &self,
        volume: &mut LtfsVolume<'_>,
        serial: &str,
        writer_epoch: u64,
        batch: Uuid,
        previous: ActiveIndexIdentity,
        current: ActiveIndexIdentity,
    ) -> TapeResult<Option<ActiveIndexOutcome>> {
        let catalog = |e: CatalogError| TapeError::Catalog(e.to_string());
        let route = self
            .active_library_route(serial)
            .await
            .map_err(catalog)?
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        let mut key = volume_prefix_for(route.route.namespace, current.volume_uuid);
        key.extend_from_slice(batch.as_bytes());
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        let Some(raw) = tr
            .get(&key, false)
            .await
            .map_err(CatalogError::from)
            .map_err(catalog)?
        else {
            return Ok(None);
        };
        if !raw.starts_with(b"SRR1") {
            return Ok(None);
        }
        let reservation = volume.shared_recovery_reservation()?;
        let pending = self
            .pending_shared_records(
                serial,
                route,
                writer_epoch,
                current.volume_uuid,
                reservation,
            )
            .await
            .map_err(catalog)?
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        let history_key = pending.execution_key();
        let original = pending.encode();
        let history = tr
            .get(&history_key, false)
            .await
            .map_err(CatalogError::from)
            .map_err(catalog)?
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        let mut expected = b"SRS1".to_vec();
        active_volume::encode_index(&mut expected, current);
        if pending.key() != key
            || pending.plan.index != previous
            || history.get(..expected.len()) != Some(expected.as_slice())
            || history.get(62..) != Some(original.as_slice())
        {
            return Err(TapeError::ReadIntegrity("共享 S4 恢复缺少原索引确认"));
        }
        let eod = u64::from_be_bytes(history[54..62].try_into().expect("validated SRS1"));
        drop(tr);
        volume.verify_shared_s4_readback(&pending, current, eod)?;
        let mut count = 0;
        volume.index().walk_files(|_, _| count += 1);
        self.record_shared_active_volume_index(
            serial,
            writer_epoch,
            current.volume_uuid,
            batch,
            previous,
            current,
            count,
            eod,
            &key,
            &original,
            &history_key,
            &history,
            reservation,
        )
        .await
        .map(Some)
        .map_err(catalog)
    }

    /// Writer takeover recognizes shared rows before attempting deferred-body
    /// decoding. Only an exact sealed SRS1 can proceed to read-only recovery.
    pub(crate) async fn pending_confirmed_shared_recovery(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Option<ActiveIndexIdentity>> {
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
        let prefix = volume_prefix_for(namespace, volume);
        let rows = read_page(&tr, &prefix, None, 2, false).await?;
        if !rows
            .items
            .iter()
            .any(|(key, bytes)| key.len() == prefix.len() + 16 || bytes.starts_with(b"SRR1"))
        {
            return Ok(None);
        }
        let [(key, bytes)] = rows.items.as_slice() else {
            return Err(CatalogError::PoolBusy);
        };
        if rows.next.is_some()
            || active_volume::deferred_ip_debt_at(&tr, volume)
                .await?
                .is_some()
        {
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
            return Err(CatalogError::Corrupt("共享记录接管卷身份不同"));
        }
        volume_write_binding::require_execution_at(&tr, namespace, volume, writer_epoch).await?;
        let history_key = pending.execution_key();
        let history = tr
            .get(&history_key, false)
            .await?
            .ok_or(CatalogError::PoolBusy)?;
        if !history.starts_with(b"SRS1") || history.get(62..) != Some(bytes.as_slice()) {
            return Err(CatalogError::PoolBusy);
        }
        let current = active_volume::decode_index(volume, &history[4..54])?;
        let eod = u64::from_be_bytes(history[54..62].try_into().expect("validated SRS1"));
        require_shared_observation_at(
            &tr,
            key,
            bytes,
            &history_key,
            &history,
            pending.plan.index,
            current,
            Some(eod),
            pending.plan.group,
            writer_epoch,
            reservation,
        )
        .await?;
        Ok(Some(current))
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
        if tr
            .get(
                &active_batch::batch_key(first.volume_id, first.volume_generation),
                false,
            )
            .await?
            .is_some()
        {
            let issued = tr
                .get(&pending.execution_key(), false)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            let original = pending.encode();
            // SRS1 is an observed-on-device proof; SRR1 still freezes
            // ordinary observation until the exact index transaction.
            if issued.as_ref() != original.as_slice()
                && !(issued.starts_with(b"SRS1") && issued.get(62..) == Some(original.as_slice()))
            {
                return Err(CatalogError::Corrupt("共享记录交接缺少原发令证明"));
            }
            active_batch::require_shared_handoff_at(
                &tr,
                pending.plan.group,
                &pending
                    .plan
                    .members
                    .iter()
                    .map(SharedRecordMember::intent)
                    .collect::<Vec<_>>(),
            )
            .await?;
        } else {
            pending.require_original_claims(&tr).await?;
        }
        Ok(Some(pending))
    }
}
