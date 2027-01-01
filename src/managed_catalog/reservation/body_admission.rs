//! Durable original body range for the single-file drive-owned append path.
//! Its lifetime is the write-before-data reservation, until the exact receipt
//! is upgraded and the batch takes over the reservation. It grants no cached
//! execution permission; every device command retains the existing guards.
use super::*;
use crate::ltfs::index::Extent;
use crate::ltfs::volume::{BodyBatchStart, LtfsVolume};

const SUBTYPE: u8 = 10;
const FRONTIER_SUBTYPE: u8 = 17;
#[cfg(feature = "fdb")]
mod durable;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::directory_overlay;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::paged_frontier;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::with_typed_history_read_scope;
#[cfg(feature = "fdb")]
pub(crate) mod shared_records;
#[cfg(feature = "fdb")]
pub(crate) use durable::{
    DeferredBodyRecovery, DeferredManifestFormat, PreparedDeferredMember, PublishedDeferredGroup,
    RecordedDeferredCheckpoint, SealedDeferredCheckpoint, SettledDeferredCheckpoint,
};
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::{
    DeferredBodyResolution, DeferredBodySource, classify_deferred_body_source_at,
    confirmed_deferred_member_at, confirmed_deferred_receipt_at, deferred_body_source_at,
};
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::{
    deferred_maintenance_retains_ip_at, require_deferred_ip_catchup_at,
    require_deferred_maintenance_history_at, require_history_plan_at,
};

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::occupied_file_count_at;

#[cfg(feature = "fdb")]
pub(crate) use durable::{MAX_RANGE_PARTS, OriginalRangePart, RangeResumeTarget};

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use durable::expired_range_record_keys_at;

#[derive(Clone, Debug)]
pub(crate) struct BodyAppendAdmission {
    route: ActiveLibraryRoute,
    batch: Uuid,
    index: ActiveIndexIdentity,
    partition: char,
    block_size: u32,
    start_block: u64,
    end_block: u64,
    reservation: crate::scsi::reservation::ReservationKey,
    original: ActiveFileIntent,
    deferred_index: bool,
    grouped: bool,
    paged_group: bool,
    paged_registration: bool,
    paged_visibility: bool,
    paged_metadata: [u8; 32],
    frontier_group: bool,
    sequence: Option<u8>,
}

/// A successful guarded append whose exact original range and receipt match.
pub(crate) struct VerifiedBodyAppend<'a> {
    admission: &'a BodyAppendAdmission,
    receipt: &'a CommitReceipt,
}

impl<'a> VerifiedBodyAppend<'a> {
    pub(super) fn parts(&self) -> (&'a BodyAppendAdmission, &'a CommitReceipt) {
        (self.admission, self.receipt)
    }
}

fn validate_body_start(
    route: ActiveLibraryRoute,
    batch: Uuid,
    start: &BodyBatchStart,
    intent: &ActiveFileIntent,
) -> Result<ActiveIndexIdentity> {
    validate_active_file_intent(intent)?;
    let index = ActiveIndexIdentity::from(start.index);
    if route.route.namespace != intent.namespace
        || batch.is_nil()
        || index.volume_uuid != intent.volume_id
        || index.generation.checked_add(1) != Some(intent.volume_generation)
        || start.partition != index.location.partition
        || start.block <= index.location.start_block
        || start.block_size == 0
        || start.block_size as usize > crate::tape::commands::SCSI_6_TRANSFER_MAX
        || start.reservation.0 == 0
    {
        return Err(CatalogError::Invalid("正文准入与原预约或介质基线不符"));
    }
    Ok(index)
}

impl BodyAppendAdmission {
    pub(crate) fn eligible(intent: &ActiveFileIntent) -> bool {
        intent.expected_size != 0
            && intent.expected_version.is_none()
            && Self::eligible_deferred(intent)
    }

    pub(crate) fn eligible_deferred(intent: &ActiveFileIntent) -> bool {
        volume_write_binding::is_drive_epoch(intent.owner_epoch)
            && matches!(intent.expected_digest, ContentDigest::Sha256(_))
    }

    pub(crate) fn new(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        if !Self::eligible(intent)
            || start.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
        {
            return Err(CatalogError::Invalid("正文准入与原预约或介质基线不符"));
        }
        Self::new_inner(route, batch, start, intent)
    }

    fn new_inner(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        let index = validate_body_start(route, batch, start, intent)?;
        let end_block = start
            .block
            .checked_add(intent.expected_size.div_ceil(u64::from(start.block_size)))
            .ok_or(CatalogError::Invalid("正文准入块范围溢出"))?;
        if end_block > u64::from(u32::MAX) {
            return Err(CatalogError::Invalid("正文末块超出短格式带位证明范围"));
        }
        Ok(Self {
            route,
            batch,
            index,
            partition: start.partition,
            block_size: start.block_size,
            start_block: start.block,
            end_block,
            reservation: start.reservation,
            original: intent.clone(),
            deferred_index: false,
            grouped: false,
            paged_group: false,
            paged_registration: false,
            paged_visibility: false,
            paged_metadata: [0; 32],
            frontier_group: false,
            sequence: None,
        })
    }

    /// Deferred single-file admission. The different persisted
    /// version is written in the original reservation transaction before WRITE.
    #[cfg(feature = "fdb")]
    pub(crate) fn new_deferred(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        if !Self::eligible_deferred(intent)
            || intent.expected_size > crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES
            || (intent.expected_size == 0
                && intent.expected_digest != ContentDigest::Sha256(sha2::Sha256::digest([]).into()))
        {
            return Err(CatalogError::Invalid("延迟索引正文长度或摘要无效"));
        }
        let mut admission = Self::new_inner(route, batch, start, intent)?;
        admission.deferred_index = true;
        Ok(admission)
    }

    /// Group admission requires an immutable membership manifest, even when
    /// only one body is ready. Legacy singleton source proof remains readable.
    #[cfg(feature = "fdb")]
    pub(crate) fn new_deferred_group(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        let mut admission = Self::new_deferred(route, batch, start, intent)?;
        admission.grouped = true;
        Ok(admission)
    }

    /// Explicit opt-in for the expanded, authoritative paged protocol.
    #[cfg(feature = "fdb")]
    pub(crate) fn new_deferred_paged_group(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        let mut admission = Self::new_deferred_group(route, batch, start, intent)?;
        admission.paged_group = true;
        Ok(admission)
    }

    /// Admission v8 explicitly binds the paged registration format.
    /// The typed publication producer is enabled separately.
    #[cfg(feature = "fdb")]
    pub(crate) fn new_deferred_paged_registration_group(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        let mut admission = Self::new_deferred_paged_group(route, batch, start, intent)?;
        admission.paged_registration = true;
        Ok(admission)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn new_deferred_paged_visibility_group(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        if intent.expected_version.is_some()
            || intent.expected_size == 0
            || intent.expected_size > crate::managed_catalog::MAX_UPLOAD_DIGEST_BYTES
            || start.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
            || !intent
                .expected_size
                .is_multiple_of(u64::from(start.block_size))
        {
            return Err(CatalogError::Invalid("分页目录仅支持非空对齐新文件"));
        }
        let mut admission =
            Self::new_deferred_paged_registration_group(route, batch, start, intent)?;
        admission.paged_visibility = true;
        // The exact absent S3 metadata/operation source is encoded as two
        // zero lengths. Every v9 original binds either this source or the
        // captured explicit canonical source before reservation.
        admission.paged_metadata = sha2::Sha256::digest([0u8; 8]).into();
        Ok(admission)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn with_paged_metadata(mut self, digest: [u8; 32]) -> Result<Self> {
        if !self.paged_visibility || digest == [0; 32] {
            return Err(CatalogError::Invalid("分页原上传属性证明无效"));
        }
        self.paged_metadata = digest;
        Ok(self)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn new_deferred_frontier_group(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        let mut admission = Self::new_deferred_group(route, batch, start, intent)?;
        admission.frontier_group = true;
        Ok(admission)
    }

    /// A persisted sequence distinguishes stationary empty members sharing
    /// the same physical start block. Existing admission versions remain readable.
    #[cfg(feature = "fdb")]
    pub(crate) fn new_ordered_deferred_group(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
        sequence: usize,
        frontier: bool,
    ) -> Result<Self> {
        if sequence >= MAX_DEFERRED_GROUP_FILES {
            return Err(CatalogError::Invalid("原延迟正文成员顺序超限"));
        }
        let mut admission = Self::new_deferred_group(route, batch, start, intent)?;
        admission.sequence = Some(sequence as u8);
        admission.frontier_group = frontier;
        Ok(admission)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn sequence(&self) -> Option<usize> {
        self.sequence.map(usize::from)
    }

    #[cfg(feature = "fdb")]
    pub(super) fn is_grouped(&self) -> bool {
        self.grouped
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn is_paged_group(&self) -> bool {
        self.paged_group
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn group_file_limit(&self) -> usize {
        if self.paged_group {
            MAX_PAGED_GROUP_FILES
        } else {
            MAX_DEFERRED_GROUP_FILES
        }
    }

    pub(super) fn is_deferred(&self) -> bool {
        self.deferred_index
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn end_block(&self) -> u64 {
        self.end_block
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn original(&self) -> &ActiveFileIntent {
        &self.original
    }

    fn encode(&self) -> Vec<u8> {
        let version = if self.sequence.is_some() {
            if self.frontier_group { 7 } else { 6 }
        } else if self.frontier_group {
            5
        } else if self.paged_group {
            4
        } else if self.grouped {
            3
        } else if self.deferred_index {
            2
        } else {
            1
        };
        let version = if self.paged_visibility {
            9
        } else if self.paged_registration {
            8
        } else {
            version
        };
        let mut value = vec![version];
        value.extend_from_slice(self.batch.as_bytes());
        value.extend_from_slice(&routing::encode_active(self.route));
        active_volume::encode_index(&mut value, self.index);
        value.push(self.partition as u8);
        value.extend_from_slice(&self.block_size.to_be_bytes());
        value.extend_from_slice(&self.start_block.to_be_bytes());
        value.extend_from_slice(&self.end_block.to_be_bytes());
        value.extend_from_slice(&self.reservation.0.to_be_bytes());
        if let Some(sequence) = self.sequence {
            value.push(sequence);
        }
        if self.paged_visibility {
            value.extend_from_slice(&self.paged_metadata);
        }
        // The existing reservation encoding binds the complete physical and
        // logical identity, independent of the quota permit assigned by FDB.
        value.extend_from_slice(&encode(&self.original, 0));
        if self.deferred_index {
            let mut sha = Sha256::new();
            sha.update(b"tape-rs/deferred-body-admission/2");
            sha.update(record_key(&self.original));
            sha.update(&value);
            value.extend_from_slice(&sha.finalize());
        }
        value
    }

    #[cfg(not(test))]
    pub(super) fn is_paged_registration(&self) -> bool {
        self.paged_registration
    }

    pub(super) fn is_paged_visibility(&self) -> bool {
        self.paged_visibility
    }

    /// Recover the exact original append range from its versioned row. The
    /// key supplies the request identity used to verify the reservation hash.
    fn decode(bytes: &[u8], namespace: Uuid, request_epoch: u64, operation: Uuid) -> Result<Self> {
        // Version 1: version, batch, 73-byte active route, 50-byte
        // index identity, partition, block size, start/end, reservation.
        let header = match bytes.first() {
            Some(6 | 7) => 170,
            Some(9) => 201,
            _ => 169,
        };
        let corrupt = || CatalogError::Corrupt("原正文准入记录身份或范围");
        let payload_end = match bytes.first() {
            Some(1) => bytes.len(),
            Some(2 | 3 | 4 | 5 | 6 | 7) => bytes.len().checked_sub(32).ok_or_else(corrupt)?,
            #[cfg(feature = "fdb")]
            Some(8 | 9) => bytes.len().checked_sub(32).ok_or_else(corrupt)?,
            _ => return Err(corrupt()),
        };
        if !(header + 33..=header + 8192).contains(&payload_end) {
            return Err(corrupt());
        }
        let (original, permit) = decode(
            &bytes[header..payload_end],
            namespace,
            request_epoch,
            operation,
        )
        .map_err(|_| corrupt())?;
        if permit != 0 {
            return Err(corrupt());
        }
        let batch = uuid_from(&bytes[1..17]).map_err(|_| corrupt())?;
        let route = routing::decode_active(&bytes[17..90]).map_err(|_| corrupt())?;
        let index = active_volume::decode_index(original.volume_id, &bytes[90..140])
            .map_err(|_| corrupt())?;
        let start = BodyBatchStart {
            index: crate::ltfs::volume::CommittedIndexConstruct {
                volume_uuid: index.volume_uuid,
                generation: index.generation,
                location: index.location,
                sha256: index.sha256,
                incremental: index.incremental,
            },
            partition: char::from(bytes[140]),
            block_size: u32::from_be_bytes(bytes[141..145].try_into().expect("checked header")),
            block: read_u64(&bytes[145..153]),
            reservation: crate::scsi::reservation::ReservationKey(read_u64(&bytes[161..169])),
        };
        let admission = match bytes[0] {
            1 => Self::new(route, batch, &start, &original),
            #[cfg(feature = "fdb")]
            2 => Self::new_deferred(route, batch, &start, &original),
            #[cfg(feature = "fdb")]
            3 => Self::new_deferred_group(route, batch, &start, &original),
            #[cfg(feature = "fdb")]
            4 => Self::new_deferred_paged_group(route, batch, &start, &original),
            #[cfg(feature = "fdb")]
            8 => Self::new_deferred_paged_registration_group(route, batch, &start, &original),
            #[cfg(feature = "fdb")]
            9 => Self::new_deferred_paged_visibility_group(route, batch, &start, &original)
                .and_then(|admission| {
                    admission
                        .with_paged_metadata(bytes[169..201].try_into().expect("checked header"))
                }),
            #[cfg(feature = "fdb")]
            5 => Self::new_deferred_frontier_group(route, batch, &start, &original),
            #[cfg(feature = "fdb")]
            6 | 7 => Self::new_ordered_deferred_group(
                route,
                batch,
                &start,
                &original,
                usize::from(bytes[169]),
                bytes[0] == 7,
            ),
            _ => return Err(corrupt()),
        }
        .map_err(|_| corrupt())?;
        if admission.end_block != read_u64(&bytes[153..161]) || admission.encode() != bytes {
            return Err(corrupt());
        }
        Ok(admission)
    }

    pub(super) async fn require_current(
        &self,
        tr: &Transaction,
        intent: &ActiveFileIntent,
        current: ActiveIndexIdentity,
    ) -> Result<()> {
        if self.original != *intent || self.index != current {
            return Err(CatalogError::Invalid("正文准入原请求或索引基线已改变"));
        }
        volume_write_binding::require_for_route(
            tr,
            &intent.library_serial,
            self.route,
            intent.owner_epoch,
            intent.volume_id,
        )
        .await?;
        volume_write_binding::require_body_reservation_at(tr, intent, self.reservation).await
    }

    pub(crate) fn require_written<'a>(
        &'a self,
        volume: &LtfsVolume<'_>,
        path: &str,
        receipt: &'a CommitReceipt,
    ) -> crate::error::Result<VerifiedBodyAppend<'a>> {
        use crate::error::TapeError;
        let intent = &self.original;
        let file = volume
            .pending_file_node(path)
            .ok_or_else(|| TapeError::Catalog("原正文工作索引缺失".into()))?;
        let expected_path = intent
            .ltfs_path()
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        let digest = ContentDigest::from_ltfs_xattrs(&file.xattrs)
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
        let expected = Extent {
            partition: self.partition,
            start_block: self.start_block,
            byte_offset: 0,
            byte_count: intent.expected_size,
            file_offset: 0,
        };
        if !matches_receipt(intent, receipt)
            || receipt.owner_epoch != intent.owner_epoch
            || receipt.ltfs_file_uid != file.meta.file_uid
            || path != expected_path
            || ActiveIndexIdentity::from(volume.committed_index_construct()) != self.index
            || volume.append_position() != self.end_block
            || volume.block_size() != self.block_size
            || file.length != intent.expected_size
            || if intent.expected_size == 0 {
                !file.extents.is_empty()
            } else {
                file.extents.as_slice() != [expected]
            }
            || digest != intent.expected_digest
        {
            return Err(TapeError::Catalog(
                "正文实际布局、长度或摘要超出原准入".into(),
            ));
        }
        if self.is_grouped() {
            volume.require_group_member_append_end(self.reservation, self.end_block)?;
        } else {
            volume.require_body_append_end(self.reservation, self.end_block)?;
        }
        Ok(VerifiedBodyAppend {
            admission: self,
            receipt,
        })
    }
}

#[cfg(feature = "fdb")]
pub(crate) const MAX_DEFERRED_GROUP_FILES: usize = 16;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) const MAX_PAGED_GROUP_FILES: usize = 17;
#[cfg(feature = "fdb")]
pub(crate) const MAX_DEFERRED_GROUP_BYTES: u64 = 64 << 30;

/// Validate the common physical group and exact consecutive member ranges.
#[cfg(feature = "fdb")]
pub(super) fn validate_ordered_group(members: &[&BodyAppendAdmission]) -> Result<()> {
    let invalid = || CatalogError::Invalid("原延迟正文组成员、范围或执行身份不同");
    let original = members.first().ok_or_else(invalid)?;
    if members.len() > original.group_file_limit() {
        return Err(invalid());
    }
    let mut end = original.start_block;
    let mut bytes = 0u64;
    let mut original_ids = std::collections::HashSet::new();
    let mut file_ids = std::collections::HashSet::new();
    let mut paths = std::collections::HashSet::new();
    let mut ltfs_paths = std::collections::HashSet::new();
    for (offset, member) in members.iter().enumerate() {
        if member.paged_registration != original.paged_registration
            || member.paged_visibility != original.paged_visibility
        {
            return Err(invalid());
        }
        let intent = &member.original;
        if member.batch != original.batch
            || member.route != original.route
            || member.index != original.index
            || member.reservation != original.reservation
            || member.partition != original.partition
            || member.block_size != original.block_size
            || member.start_block != end
            || member.sequence() != original.sequence().map(|sequence| sequence + offset)
            || intent.namespace != original.original.namespace
            || intent.library_serial != original.original.library_serial
            || intent.volume_scan_id != original.original.volume_scan_id
            || intent.pool_id != original.original.pool_id
            || intent.owner_epoch != original.original.owner_epoch
            || member.grouped != original.grouped
            || member.frontier_group != original.frontier_group
            || member.paged_group != original.paged_group
            || member.deferred_index != original.deferred_index
            || (members.len() > 1 && !member.is_grouped())
            || intent.expected_size > crate::managed_catalog::MAX_DEFERRED_UPLOAD_BYTES
            || !original_ids.insert((intent.request_epoch, intent.operation_id))
            || !file_ids.insert(intent.file_id)
            || !paths.insert((intent.parent, intent.name.as_slice()))
            || !ltfs_paths.insert(intent.ltfs_path()?)
        {
            return Err(invalid());
        }
        bytes = bytes
            .checked_add(intent.expected_size)
            .ok_or_else(invalid)?;
        end = member.end_block;
    }
    if members.len() > 1 && bytes > MAX_DEFERRED_GROUP_BYTES {
        return Err(invalid());
    }
    Ok(())
}

fn volume_prefix(intent: &ActiveFileIntent) -> Vec<u8> {
    volume_prefix_for(intent.namespace, intent.volume_id)
}

fn volume_prefix_for(namespace: Uuid, volume: Uuid) -> Vec<u8> {
    let mut out = key(BODY_LAYOUT_KIND);
    out.extend_from_slice(namespace.as_bytes());
    out.push(SUBTYPE);
    out.extend_from_slice(volume.as_bytes());
    out
}

fn live_frontier_key(namespace: Uuid, volume: Uuid) -> Vec<u8> {
    let mut key = key(BODY_LAYOUT_KIND);
    key.extend_from_slice(namespace.as_bytes());
    key.push(FRONTIER_SUBTYPE);
    key.extend_from_slice(volume.as_bytes());
    key
}

pub(in crate::managed_catalog) async fn require_no_live_frontier_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
) -> Result<()> {
    if tr
        .get(&live_frontier_key(namespace, volume), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

/// Ordinary recovery must stop before issuing any physical repair command if
/// the original volume reservation uses the deferred protocol. This check is
/// also compiled by normal builds, which cannot decode or operate on v2.
pub(in crate::managed_catalog) async fn require_no_deferred_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
) -> Result<()> {
    if active_volume::deferred_ip_debt_at(tr, volume)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    require_no_deferred_body_at(tr, namespace, volume).await
}

pub(in crate::managed_catalog) async fn require_no_deferred_body_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
) -> Result<()> {
    let prefix = volume_prefix_for(namespace, volume);
    let rows = read_page(tr, &prefix, None, 2, false).await?;
    match rows.items.as_slice() {
        [] => require_no_live_frontier_at(tr, namespace, volume).await,
        [(key, value)] if key.len() == prefix.len() + 24 && value.first() == Some(&1) => {
            let epoch = read_u64(&key[prefix.len()..]);
            let operation = uuid_from(&key[prefix.len() + 8..])?;
            let admission = BodyAppendAdmission::decode(value, namespace, epoch, operation)?;
            if admission.original.volume_id != volume {
                return Err(CatalogError::Corrupt("正文准入卷身份不同"));
            }
            require_no_live_frontier_at(tr, namespace, volume).await
        }
        _ => Err(CatalogError::PoolBusy),
    }
}

#[cfg(feature = "fdb")]
pub(crate) enum PendingWriterBody {
    Ordinary,
    Deferred(ActiveFileIntent),
    LegacyShared,
    DeferredShared(shared_records::PendingSharedRecovery),
}

#[cfg(feature = "fdb")]
impl ManagedCatalog {
    /// Discover the first original member of the deferred volume group under
    /// the current writer authority. Physical order determines its leader.
    pub(crate) async fn pending_deferred_body(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Option<ActiveFileIntent>> {
        match self
            .pending_writer_body(serial, route, writer_epoch, volume, reservation)
            .await?
        {
            PendingWriterBody::Ordinary => Ok(None),
            PendingWriterBody::Deferred(intent) => Ok(Some(intent)),
            PendingWriterBody::LegacyShared | PendingWriterBody::DeferredShared(_) => {
                Err(CatalogError::PoolBusy)
            }
        }
    }

    pub(crate) async fn pending_writer_body(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<PendingWriterBody> {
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
        Self::pending_writer_body_at(&tr, serial, route, writer_epoch, volume, namespace).await
    }

    async fn pending_writer_body_at(
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        namespace: Uuid,
    ) -> Result<PendingWriterBody> {
        let prefix = volume_prefix_for(namespace, volume);
        let rows = read_page(tr, &prefix, None, MAX_PAGED_GROUP_FILES, false).await?;
        if let Some((key, raw)) = rows
            .items
            .iter()
            .find(|(key, raw)| key.len() == prefix.len() + 24 && raw.first() == Some(&9))
        {
            let admission = BodyAppendAdmission::decode(
                raw,
                namespace,
                read_u64(&key[prefix.len()..]),
                uuid_from(&key[prefix.len() + 8..])?,
            )?;
            return Box::pin(paged_frontier::pending_first_at(tr, &admission.original))
                .await
                .map(PendingWriterBody::Deferred);
        }
        if let Some((_key, raw)) = rows
            .items
            .iter()
            .find(|(key, raw)| key.len() == prefix.len() + 16 && raw.starts_with(b"SRD1"))
        {
            let pending = shared_records::DeferredSharedReservation::decode(raw)?;
            if paged_frontier::require_shared_membership_at(tr, &pending, true).await? {
                return Box::pin(paged_frontier::pending_first_at(
                    tr,
                    pending.plan().members()[0].intent(),
                ))
                .await
                .map(PendingWriterBody::Deferred);
            }
        }
        if rows.next.is_some() {
            return Err(CatalogError::Corrupt("原延迟正文组超过范围预算"));
        }
        if rows.items.is_empty() {
            require_no_live_frontier_at(tr, namespace, volume).await?;
            return Ok(PendingWriterBody::Ordinary);
        }
        if rows
            .items
            .iter()
            .any(|(key, raw)| key.len() == prefix.len() + 16 && raw.starts_with(b"SRD1"))
        {
            return shared_records::classify_pending_at(
                tr,
                serial,
                route,
                namespace,
                volume,
                writer_epoch,
                &rows,
            )
            .await
            .map(PendingWriterBody::DeferredShared);
        }
        if matches!(rows.items.as_slice(), [(key, raw)] if key.len() == prefix.len() + 16 && raw.starts_with(b"SRR1"))
        {
            return Ok(PendingWriterBody::LegacyShared);
        }
        let mut group = Vec::with_capacity(rows.items.len());
        for (key, value) in rows.items {
            if key.len() != prefix.len() + 24 {
                return Err(CatalogError::Corrupt("原正文准入卷范围记录键无效"));
            }
            let epoch = read_u64(&key[prefix.len()..]);
            let op = uuid_from(&key[prefix.len() + 8..])?;
            let original = BodyAppendAdmission::decode(&value, namespace, epoch, op)?;
            if original.original.volume_id != volume || original.original.library_serial != serial {
                return Err(CatalogError::Corrupt("原正文准入卷身份不同"));
            }
            group.push(original);
        }
        if group.len() == 1 && !group[0].is_deferred() {
            return Ok(PendingWriterBody::Ordinary);
        }
        sort_volume_members(&mut group)?;
        validate_volume_groups(&group)?;
        for member in &group {
            let intent = &member.original;
            let (saved, _) = matching_at(tr, &receipt_stub(intent))
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if saved != *intent || !claims_match(tr, intent).await? {
                return Err(CatalogError::Corrupt("原延迟正文准入缺少原预约"));
            }
        }
        Ok(PendingWriterBody::Deferred(group[0].original.clone()))
    }
}

fn record_key(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut out = volume_prefix(intent);
    out.extend_from_slice(&intent.request_epoch.to_be_bytes());
    out.extend_from_slice(intent.operation_id.as_bytes());
    out
}

#[cfg(feature = "fdb")]
async fn deferred_volume_rows(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<Vec<BodyAppendAdmission>> {
    let prefix = volume_prefix(intent);
    let rows = read_page(tr, &prefix, None, MAX_PAGED_GROUP_FILES, false).await?;
    decode_deferred_volume_rows(intent, &prefix, rows)
}

#[cfg(feature = "fdb")]
fn decode_deferred_volume_rows(
    intent: &ActiveFileIntent,
    prefix: &[u8],
    rows: Page<(Vec<u8>, Vec<u8>)>,
) -> Result<Vec<BodyAppendAdmission>> {
    if rows.next.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    let mut group = Vec::with_capacity(rows.items.len());
    for (key, value) in rows.items {
        if key.len() != prefix.len() + 24 {
            return Err(CatalogError::Corrupt("原延迟正文组记录键无效"));
        }
        let epoch = read_u64(&key[prefix.len()..]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        let admission = BodyAppendAdmission::decode(&value, intent.namespace, epoch, operation)?;
        if !admission.is_grouped() || admission.original.volume_id != intent.volume_id {
            return Err(CatalogError::PoolBusy);
        }
        group.push(admission);
    }
    sort_volume_members(&mut group)?;
    if !group.is_empty() {
        validate_volume_groups(&group)?;
    }
    Ok(group)
}

/// A routing hint for the existing ordinary continuous writer. The actor
/// still verifies its physical continuation before admitting another original.
/// Unlike terminal paged/shared groups, a same-lane open Frontier may accept
/// queued inputs while its body or atomic publication is still in flight.
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) async fn pending_frontier_queueable_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    index: ActiveIndexIdentity,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<Option<u64>> {
    let namespace = route.route.namespace;
    let volume = index.volume_uuid;
    if active_volume::recovery_active(tr, volume).await? {
        return Ok(None);
    }
    let prefix = volume_prefix_for(namespace, volume);
    let rows = read_page(tr, &prefix, None, MAX_DEFERRED_GROUP_FILES, false).await?;
    if rows.next.is_some() || rows.items.is_empty() {
        return Ok(None);
    }
    let mut group = Vec::with_capacity(rows.items.len());
    for (key, raw) in rows.items {
        // A shared reservation, legacy or current, is terminal for the
        // existing ordinary continuation protocol. Never decode its row as
        // a single-file reservation.
        if key.len() != prefix.len() + 24 {
            return Ok(None);
        }
        let original = BodyAppendAdmission::decode(
            &raw,
            namespace,
            read_u64(&key[prefix.len()..]),
            uuid_from(&key[prefix.len() + 8..])?,
        )?;
        if !original.frontier_group
            || !original.is_grouped()
            || original.sequence.is_none()
            || original.route != route
            || original.index != index
            || original.reservation != reservation
            || original.original.owner_epoch != epoch
            || original.original.library_serial != serial
        {
            return Ok(None);
        }
        group.push(original);
    }
    sort_volume_members(&mut group)?;
    validate_volume_groups(&group)?;
    let leader = &group[0].original;
    if !group_reservations_match(tr, leader).await? {
        return Ok(None);
    }
    // A checkpoint sealed against the live chain cannot coexist with a new
    // append. Do not manufacture apparent quiescence by consuming bodies
    // that are already known to be ineligible on this lane.
    if durable::original_checkpoint_exists_at(tr, leader).await? {
        return Ok(None);
    }
    if group.len() >= MAX_DEFERRED_GROUP_FILES {
        return Ok(None);
    }
    let bytes = group
        .iter()
        .try_fold(0u64, |sum, member| {
            sum.checked_add(member.original.expected_size)
        })
        .ok_or(CatalogError::Corrupt("原正文前沿容量溢出"))?;
    Ok(MAX_DEFERRED_GROUP_BYTES.checked_sub(bytes))
}

/// The successful ordinary member path already reads the volume reservation
/// range. Classify an explicit SRD1 row in that range before attempting the
/// ordinary-only decoder. Full mixed-envelope validation still follows in
/// the receipt verifier, and no other decoding or FDB error selects it.
#[cfg(feature = "fdb")]
async fn live_receipt_has_mixed_group_at(
    tr: &Transaction,
    candidate: &BodyAppendAdmission,
) -> Result<bool> {
    let intent = &candidate.original;
    if candidate.paged_visibility {
        let group = Box::pin(paged_frontier::live_group_at(tr, intent)).await?;
        if !group
            .iter()
            .any(|member| member.encode() == candidate.encode())
        {
            return Err(CatalogError::PoolBusy);
        }
        return Ok(false);
    }
    let prefix = volume_prefix(intent);
    let rows = read_page(tr, &prefix, None, MAX_PAGED_GROUP_FILES, false).await?;
    if rows.next.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    if candidate.frontier_group
        && rows
            .items
            .iter()
            .any(|(key, raw)| key.len() == prefix.len() + 16 && raw.starts_with(b"SRD1"))
    {
        return Ok(true);
    }
    let group = decode_deferred_volume_rows(intent, &prefix, rows)?;
    if !group
        .iter()
        .any(|member| member.encode() == candidate.encode())
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(false)
}

#[cfg(feature = "fdb")]
fn sort_volume_members(group: &mut [BodyAppendAdmission]) -> Result<()> {
    if group.iter().any(|member| member.sequence.is_some()) {
        group.sort_by_key(|member| member.sequence);
        if group
            .iter()
            .enumerate()
            .any(|(index, member)| member.sequence() != Some(index))
        {
            return Err(CatalogError::Corrupt("原延迟正文成员顺序不同"));
        }
    } else {
        group.sort_by_key(|member| member.start_block);
    }
    Ok(())
}

#[cfg(feature = "fdb")]
fn validate_volume_groups(group: &[BodyAppendAdmission]) -> Result<()> {
    let Some(first) = group.first() else {
        return Ok(());
    };
    if first.sequence.is_some()
        && group
            .iter()
            .enumerate()
            .any(|(index, member)| member.sequence() != Some(index))
    {
        return Err(CatalogError::PoolBusy);
    }
    let mut prior_end = first.start_block;
    let mut batches = std::collections::HashSet::new();
    let groups = group.chunk_by(|a, b| a.batch == b.batch);
    for members in groups {
        let next = &members[0];
        validate_ordered_group(&members.iter().collect::<Vec<_>>())?;
        if !batches.insert(next.batch)
            || (next.batch != first.batch && (!first.frontier_group || !next.frontier_group))
            || first.route != next.route
            || first.index != next.index
            || first.reservation != next.reservation
            || first.partition != next.partition
            || first.block_size != next.block_size
            || first.original.owner_epoch != next.original.owner_epoch
            || first.original.volume_scan_id != next.original.volume_scan_id
            || first.original.library_serial != next.original.library_serial
            || first.original.pool_id != next.original.pool_id
            || first.original.namespace != next.original.namespace
            || prior_end != next.start_block
        {
            return Err(CatalogError::PoolBusy);
        }
        prior_end = members.last().unwrap().end_block;
    }
    if batches.len() > 1
        && (group.len() > MAX_DEFERRED_GROUP_FILES
            || group
                .iter()
                .try_fold(0u64, |sum, member| {
                    sum.checked_add(member.original.expected_size)
                })
                .is_none_or(|sum| sum > MAX_DEFERRED_GROUP_BYTES)
            || (first.sequence.is_none() && batches.len() > 2))
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

#[cfg(feature = "fdb")]
async fn deferred_group_rows(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<Vec<BodyAppendAdmission>> {
    let prefix = volume_prefix(intent);
    let rows = read_page(tr, &prefix, None, MAX_PAGED_GROUP_FILES, false).await?;
    if rows
        .items
        .iter()
        .any(|(key, raw)| key.len() == prefix.len() + 24 && raw.first() == Some(&9))
    {
        return Box::pin(paged_frontier::live_group_at(tr, intent)).await;
    }
    let mut all = decode_deferred_volume_rows(intent, &prefix, rows)?;
    if let Some(batch) = all
        .iter()
        .find(|member| member.original == *intent)
        .map(|member| member.batch)
    {
        all.retain(|member| member.batch == batch);
    } else if all
        .iter()
        .map(|member| member.batch)
        .any(|batch| batch != all[0].batch)
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(all)
}

#[cfg(feature = "fdb")]
fn admission_group_matches(
    actual: &[BodyAppendAdmission],
    expected: &[&BodyAppendAdmission],
) -> bool {
    actual.len() == expected.len()
        && actual
            .iter()
            .zip(expected)
            .all(|(left, right)| left.encode() == right.encode())
}

#[cfg(feature = "fdb")]
pub(super) async fn require_exact_group_at(
    tr: &Transaction,
    expected: &[&BodyAppendAdmission],
) -> Result<()> {
    validate_ordered_group(expected)?;
    let leader = &expected[0].original;
    if expected[0].paged_visibility {
        let actual = Box::pin(paged_frontier::live_group_at(tr, leader)).await?;
        return if admission_group_matches(&actual, expected) {
            Ok(())
        } else {
            Err(CatalogError::Corrupt("分页原正文组预约成员不同"))
        };
    }
    let actual = deferred_group_rows(tr, leader).await?;
    if !admission_group_matches(&actual, expected) || !group_reservations_match(tr, leader).await? {
        return Err(CatalogError::Corrupt("原延迟正文组预约成员不同"));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
pub(super) async fn require_frontier_append_tail_at(
    tr: &Transaction,
    expected: &[&BodyAppendAdmission],
) -> Result<()> {
    if !expected[0].frontier_group {
        return Ok(());
    }
    let rows = deferred_volume_rows(tr, &expected[0].original).await?;
    let base = rows.first().unwrap_or(expected[0]);
    ManagedCatalog::verify_reserved_append_tail_at(
        tr,
        &base.original.library_serial,
        base.route,
        base.original.owner_epoch,
        base.index,
        base.start_block,
    )
    .await
}

#[cfg(feature = "fdb")]
pub(super) async fn require_checkpoint_groups_at(
    tr: &Transaction,
    expected: &[Vec<&BodyAppendAdmission>],
) -> Result<()> {
    let first = expected
        .first()
        .and_then(|group| group.first())
        .ok_or(CatalogError::Incomplete)?;
    if first.paged_visibility {
        return Box::pin(paged_frontier::require_checkpoint_groups_at(tr, expected)).await;
    }
    let actual = deferred_volume_rows(tr, &first.original).await?;
    let flattened = expected.iter().flatten().copied().collect::<Vec<_>>();
    if !admission_group_matches(&actual, &flattened)
        || !group_reservations_match(tr, &first.original).await?
    {
        return Err(CatalogError::Corrupt("物理检查点的完整原正文预约不同"));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
pub(super) async fn require_initial_group_at(
    tr: &Transaction,
    expected: &[&BodyAppendAdmission],
) -> Result<()> {
    validate_ordered_group(expected)?;
    let leader = &expected[0].original;
    let all = deferred_volume_rows(tr, leader).await?;
    let actual: Vec<_> = all
        .iter()
        .filter(|member| member.batch == expected[0].batch)
        .cloned()
        .collect();
    let prior: Vec<_> = all
        .iter()
        .filter(|member| member.batch != expected[0].batch)
        .collect();
    if prior.is_empty() {
        require_no_live_frontier_at(tr, leader.namespace, leader.volume_id).await?;
    } else {
        if !expected[0].frontier_group || !prior[0].frontier_group {
            return Err(CatalogError::PoolBusy);
        }
        let mut proposed: Vec<_> = prior.iter().map(|member| (*member).clone()).collect();
        proposed.extend(expected.iter().map(|member| (*member).clone()));
        validate_volume_groups(&proposed)?;
        durable::require_frontier_append_at(tr, &prior, expected[0]).await?;
    }
    if (actual.is_empty() && durable::group_manifest_exists(tr, &expected[0].original).await?)
        || (!actual.is_empty() && !admission_group_matches(&actual, expected))
        || !group_reservations_match(tr, &expected[0].original).await?
    {
        return Err(CatalogError::PoolBusy);
    }
    for member in &actual {
        if durable::member_evidence_exists(tr, &member.original).await?
            || durable::group_manifest_exists(tr, &member.original).await?
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

/// A rolling extension requires the entire original open group, with no
/// already registered durable proof or immutable member manifest.
#[cfg(feature = "fdb")]
pub(super) async fn require_open_group_at(
    tr: &Transaction,
    previous: &[&BodyAppendAdmission],
) -> Result<()> {
    require_exact_group_at(tr, previous).await?;
    require_initial_group_at(tr, previous).await
}

/// The current volume generation may contain only the original members of
/// this open deferred group, never ordinary or upgraded reservations.
#[cfg(feature = "fdb")]
pub(super) async fn group_reservations_match(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<bool> {
    let group = deferred_volume_rows(tr, intent).await?;
    let rows = read_page(
        tr,
        &super::volume_prefix(intent.volume_id, intent.volume_generation),
        None,
        MAX_PAGED_GROUP_FILES,
        false,
    )
    .await?;
    if rows.next.is_some()
        || rows.items.len() != group.len()
        || !read_page(
            tr,
            &super::upgraded_prefix(intent.volume_id, intent.volume_generation),
            None,
            1,
            false,
        )
        .await?
        .items
        .is_empty()
    {
        return Ok(false);
    }
    for member in &group {
        let original = &member.original;
        if !rows.items.iter().any(|(key, value)| {
            *key == super::volume_key(original) && value.as_slice() == original.namespace.as_bytes()
        }) || !claims_match(tr, original).await?
        {
            return Ok(false);
        }
        let Some((saved, _)) = matching_at(tr, &receipt_stub(original)).await? else {
            return Ok(false);
        };
        if saved != *original {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The range read is non-snapshot: competing attempts on the same volume
/// conflict with creating a body admission even when no row yet exists.
pub(super) async fn require_available(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    admission: Option<&BodyAppendAdmission>,
    replay: bool,
) -> Result<()> {
    #[cfg(feature = "fdb")]
    if let Some(candidate) = admission.filter(|candidate| candidate.is_grouped()) {
        let group = deferred_group_rows(tr, intent).await?;
        if replay {
            return group
                .iter()
                .any(|member| member.encode() == candidate.encode())
                .then_some(())
                .ok_or(CatalogError::PoolBusy);
        }
        if candidate.frontier_group {
            return Err(CatalogError::PoolBusy);
        }
        require_no_live_frontier_at(tr, intent.namespace, intent.volume_id).await?;
        let mut ordered = group.iter().collect::<Vec<_>>();
        ordered.push(candidate);
        validate_ordered_group(&ordered)?;
        if durable::group_manifest_exists(tr, &ordered[0].original).await? {
            return Err(CatalogError::PoolBusy);
        }
        // Once any member has a durability record, the group is sealed
        // against extension, even before logical publication or index sync.
        for member in &group {
            if tr
                .get(&durable::key_for(&member.original), false)
                .await?
                .is_some()
            {
                return Err(CatalogError::PoolBusy);
            }
        }
        return Ok(());
    }
    let rows = read_page(tr, &volume_prefix(intent), None, 2, false).await?;
    match (rows.items.as_slice(), admission, replay) {
        ([], None, _) | ([], Some(_), false) => {
            require_no_live_frontier_at(tr, intent.namespace, intent.volume_id).await
        }
        ([(found_key, value)], Some(original), true)
            if *found_key == record_key(intent) && *value == original.encode() =>
        {
            require_no_live_frontier_at(tr, intent.namespace, intent.volume_id).await
        }
        _ => Err(CatalogError::PoolBusy),
    }
}

pub(super) fn store(tr: &Transaction, admission: &BodyAppendAdmission) {
    tr.set(&record_key(&admission.original), &admission.encode());
}

pub(super) fn clear(tr: &Transaction, intent: &ActiveFileIntent) {
    tr.clear(&record_key(intent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ltfs::index::IndexLocation;
    use crate::ltfs::volume::CommittedIndexConstruct;
    use crate::scsi::reservation::ReservationKey;

    pub(super) fn original() -> (ActiveFileIntent, ActiveLibraryRoute, BodyBatchStart) {
        let namespace = Uuid::new_v4();
        let volume = Uuid::new_v4();
        let intent = ActiveFileIntent {
            namespace,
            parent: Uuid::nil(),
            parent_path: b"/".to_vec(),
            name: b"body".to_vec(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 1,
            library_serial: "B-LIBRARY".into(),
            pool_id: Some(Uuid::new_v4()),
            barcode_constraint: None,
            owner_epoch: (1 << 63) + 1,
            volume_id: volume,
            volume_generation: 2,
            volume_scan_id: Uuid::new_v4(),
            expected_size: 524_288 + 13,
            expected_digest: ContentDigest::Sha256([7; 32]),
        };
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace,
                revision: 1,
            },
            frozen_index: 1,
            certificate_sha256: [2; 32],
            initial_owner_epoch: 2,
        };
        let start = BodyBatchStart {
            index: CommittedIndexConstruct {
                volume_uuid: volume,
                generation: 1,
                location: IndexLocation {
                    partition: 'b',
                    start_block: 10,
                },
                sha256: [3; 32],
                incremental: false,
            },
            partition: 'b',
            block_size: 524_288,
            block: 12,
            reservation: ReservationKey::new(1, 2),
        };
        (intent, route, start)
    }

    #[test]
    fn original_range_binds_owner_index_batch_and_mixed_record_tail() {
        let (intent, route, mut start) = original();
        let batch = Uuid::new_v4();
        let admission = BodyAppendAdmission::new(route, batch, &start, &intent).unwrap();
        assert_eq!(admission.end_block, 14);
        let bytes = admission.encode();
        assert_ne!(
            BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent)
                .unwrap()
                .encode(),
            bytes
        );
        start.reservation = ReservationKey::new(2, 3);
        assert_ne!(
            BodyAppendAdmission::new(route, batch, &start, &intent)
                .unwrap()
                .encode(),
            bytes
        );
        start.block = u64::MAX;
        assert!(BodyAppendAdmission::new(route, batch, &start, &intent).is_err());
    }

    #[test]
    fn original_admission_can_be_recovered_only_from_exact_versioned_row() {
        let (intent, route, start) = original();
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let raw = admission.encode();
        let decode_row = |raw: &[u8]| {
            BodyAppendAdmission::decode(
                raw,
                intent.namespace,
                intent.request_epoch,
                intent.operation_id,
            )
        };
        let recovered = decode_row(&raw).unwrap();
        assert_eq!(recovered.encode(), raw);
        assert_eq!(recovered.original, intent);
        for offset in [0, 140, 141, 153, 160, 169, raw.len() - 1] {
            let mut corrupt = raw.clone();
            corrupt[offset] ^= 1;
            assert!(decode_row(&corrupt).is_err(), "offset {offset}");
        }
        assert!(decode_row(&raw[..raw.len() - 1]).is_err());
        assert!(
            BodyAppendAdmission::decode(
                &raw,
                intent.namespace,
                intent.request_epoch,
                Uuid::new_v4()
            )
            .is_err()
        );
    }

    #[test]
    fn deferred_admission_version_cannot_be_reinterpreted_as_ordinary() {
        let (mut intent, route, start) = original();
        let batch = Uuid::new_v4();
        assert!(BodyAppendAdmission::new_deferred(route, batch, &start, &intent).is_ok());
        intent.expected_size = u64::from(start.block_size);
        let deferred = BodyAppendAdmission::new_deferred(route, batch, &start, &intent).unwrap();
        let ordinary = BodyAppendAdmission::new(route, batch, &start, &intent).unwrap();
        let decode = |raw: &[u8]| {
            BodyAppendAdmission::decode(
                raw,
                intent.namespace,
                intent.request_epoch,
                intent.operation_id,
            )
        };
        let bytes = deferred.encode();
        assert!(decode(&bytes).unwrap().is_deferred());
        assert!(!decode(&ordinary.encode()).unwrap().is_deferred());
        let mut wrong = bytes.clone();
        wrong[0] = 1;
        assert!(decode(&wrong).is_err());
        let mut wrong = ordinary.encode();
        wrong[0] = 2;
        assert!(decode(&wrong).is_err());
        let mut wrong = bytes;
        let last = wrong.len() - 1;
        wrong[last] ^= 1;
        assert!(decode(&wrong).is_err());
    }

    #[test]
    fn exact_written_extent_and_tail_must_match_original_before_upgrade() {
        use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
        use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
        use crate::scsi::reservation::fence;

        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let start = volume.body_append_start().unwrap();
        let (mut intent, route, _) = original();
        let data = vec![0x39; 8 * 1024 * 1024 + 13];
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        intent.expected_size = data.len() as u64;
        intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
        let batch = Uuid::new_v4();
        let admission = BodyAppendAdmission::new(route, batch, &start, &intent).unwrap();
        let mut wrong_start = start.clone();
        wrong_start.block += 1;
        let wrong = BodyAppendAdmission::new(route, batch, &wrong_start, &intent).unwrap();
        volume
            .append_managed_file("/body", &mut &data[..], None, intent.expected_size, 8)
            .unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, "/body", &intent).unwrap();
        assert!(
            admission
                .require_written(&volume, "/body", &prepared.receipt)
                .is_ok()
        );
        assert!(
            wrong
                .require_written(&volume, "/body", &prepared.receipt)
                .is_err()
        );
        let mut wrong_receipt = prepared.receipt.clone();
        wrong_receipt.ltfs_file_uid += 1;
        assert!(
            admission
                .require_written(&volume, "/body", &wrong_receipt)
                .is_err()
        );
        wrong_receipt = prepared.receipt.clone();
        wrong_receipt.owner_epoch += 1;
        assert!(
            admission
                .require_written(&volume, "/body", &wrong_receipt)
                .is_err()
        );
        assert_eq!(volume.append_position(), admission.end_block);
    }

    #[test]
    fn versioned_group_limits_separate_member_count_group_bytes_and_single_file_size() {
        let (intent, route, start) = original();
        let batch = Uuid::new_v4();
        let make_group = |sizes: &[u64], paged: bool| {
            let mut start = start.clone();
            sizes
                .iter()
                .enumerate()
                .map(|(i, size)| {
                    let mut member = intent.clone();
                    member.operation_id = Uuid::new_v4();
                    member.file_id = Uuid::new_v4();
                    member.name = format!("member-{i}").into_bytes();
                    member.expected_size = *size;
                    let admission = if paged {
                        BodyAppendAdmission::new_deferred_paged_group(route, batch, &start, &member)
                    } else {
                        BodyAppendAdmission::new_deferred_group(route, batch, &start, &member)
                    }
                    .unwrap();
                    start.block = admission.end_block;
                    admission
                })
                .collect::<Vec<_>>()
        };
        let valid = make_group(&[4 << 30; 16], false);
        assert!(validate_ordered_group(&valid.iter().collect::<Vec<_>>()).is_ok());
        let too_many = make_group(&[524_288; 17], false);
        assert!(validate_ordered_group(&too_many.iter().collect::<Vec<_>>()).is_err());
        let below = make_group(&[32 << 30, (32 << 30) - 524_288], false);
        assert!(validate_ordered_group(&below.iter().collect::<Vec<_>>()).is_ok());
        let too_large = make_group(&[32 << 30, (32 << 30) + 524_288], false);
        assert!(validate_ordered_group(&too_large.iter().collect::<Vec<_>>()).is_err());
        let single = make_group(&[crate::managed_catalog::MAX_UPLOAD_DIGEST_BYTES], false);
        assert!(validate_ordered_group(&single.iter().collect::<Vec<_>>()).is_ok());
        let mut at_limit = [4 << 30; 17];
        at_limit[15] = 2 << 30;
        at_limit[16] = 2 << 30;
        let exact = make_group(&at_limit, true);
        assert!(validate_ordered_group(&exact.iter().collect::<Vec<_>>()).is_ok());
        at_limit[16] += 524_288;
        let over = make_group(&at_limit, true);
        assert!(validate_ordered_group(&over.iter().collect::<Vec<_>>()).is_err());
        let mut below_limit = at_limit;
        below_limit[16] -= 2 * 524_288;
        let below = make_group(&below_limit, true);
        assert!(validate_ordered_group(&below.iter().collect::<Vec<_>>()).is_ok());
        for sizes in [
            &[524_288; 16][..],
            &[524_288; 17][..],
            &[32 << 30, 32 << 30][..],
        ] {
            let group = make_group(sizes, true);
            assert!(validate_ordered_group(&group.iter().collect::<Vec<_>>()).is_ok());
        }
        for sizes in [&[524_288; 18][..], &[32 << 30, (32 << 30) + 524_288][..]] {
            let group = make_group(sizes, true);
            assert!(validate_ordered_group(&group.iter().collect::<Vec<_>>()).is_err());
        }
        let mut oversize = intent;
        oversize.expected_size = crate::managed_catalog::MAX_UPLOAD_DIGEST_BYTES + 524_288;
        let large =
            BodyAppendAdmission::new_deferred_group(route, batch, &start, &oversize).unwrap();
        assert!(validate_ordered_group(&[&large]).is_ok());
        let paged =
            BodyAppendAdmission::new_deferred_paged_group(route, batch, &start, &oversize).unwrap();
        assert!(validate_ordered_group(&[&paged]).is_ok());
    }

    #[test]
    fn frontier_admissions_bound_distinct_original_batches() {
        let (mut intent, route, mut start) = original();
        intent.expected_size = u64::from(start.block_size);
        let first = BodyAppendAdmission::new_deferred_frontier_group(
            route,
            Uuid::new_v4(),
            &start,
            &intent,
        )
        .unwrap();
        assert_eq!(first.encode()[0], 5);
        let decoded = BodyAppendAdmission::decode(
            &first.encode(),
            intent.namespace,
            intent.request_epoch,
            intent.operation_id,
        )
        .unwrap();
        assert_eq!(decoded.encode(), first.encode());

        start.block = first.end_block;
        intent.operation_id = Uuid::new_v4();
        intent.file_id = Uuid::new_v4();
        intent.name = b"second".to_vec();
        let second = BodyAppendAdmission::new_deferred_frontier_group(
            route,
            Uuid::new_v4(),
            &start,
            &intent,
        )
        .unwrap();
        assert!(validate_volume_groups(&[first.clone(), second.clone()]).is_ok());
        let mut shifted = second.clone();
        shifted.start_block += 1;
        assert!(validate_volume_groups(&[first.clone(), shifted]).is_err());
        let mut old = second.clone();
        old.frontier_group = false;
        assert!(validate_volume_groups(&[first.clone(), old]).is_err());
        start.block = second.end_block;
        let third = BodyAppendAdmission::new_deferred_frontier_group(
            route,
            Uuid::new_v4(),
            &start,
            &intent,
        )
        .unwrap();
        assert!(validate_volume_groups(&[first, second, third]).is_err());
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；连续正文组成员及封存后扩展拒绝"]
    async fn ordered_admission_group_conflicts_with_other_batches_and_sealed_members() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (mut intent, route, mut start) = original();
        intent.expected_size = u64::from(start.block_size);
        let batch = Uuid::new_v4();
        let first = BodyAppendAdmission::new_deferred_group(route, batch, &start, &intent).unwrap();
        start.block = first.end_block;
        let mut second_intent = intent.clone();
        second_intent.operation_id = Uuid::new_v4();
        second_intent.file_id = Uuid::new_v4();
        second_intent.name = b"second".to_vec();
        let second =
            BodyAppendAdmission::new_deferred_group(route, batch, &start, &second_intent).unwrap();
        let tr = catalog.db.create_trx().unwrap();
        require_available(&tr, &intent, Some(&first), false)
            .await
            .unwrap();
        store(&tr, &first);
        require_available(&tr, &second_intent, Some(&second), false)
            .await
            .unwrap();
        store(&tr, &second);
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        for member in [&first, &second] {
            require_available(&tr, &member.original, Some(member), true)
                .await
                .unwrap();
        }
        assert!(require_available(&tr, &intent, None, false).await.is_err());
        assert!(
            require_no_deferred_at(&tr, intent.namespace, intent.volume_id)
                .await
                .is_err()
        );
        let mut third_intent = second_intent.clone();
        third_intent.operation_id = Uuid::new_v4();
        third_intent.file_id = Uuid::new_v4();
        third_intent.name = b"third".to_vec();
        start.block = second.end_block;
        let other =
            BodyAppendAdmission::new_deferred_group(route, Uuid::new_v4(), &start, &third_intent)
                .unwrap();
        assert!(
            require_available(&tr, &third_intent, Some(&other), false)
                .await
                .is_err()
        );
        let third =
            BodyAppendAdmission::new_deferred_group(route, batch, &start, &third_intent).unwrap();
        require_available(&tr, &third_intent, Some(&third), false)
            .await
            .unwrap();
        // Any registered member proof seals membership against further append.
        tr.set(&durable::key_for(&intent), b"fixture-sealed");
        assert!(
            require_available(&tr, &third_intent, Some(&third), false)
                .await
                .is_err()
        );
        tr.clear(&durable::key_for(&intent));
        clear(&tr, &intent);
        clear(&tr, &second_intent);
        tr.commit().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；原正文范围并发准入及结清，不操作设备"]
    async fn concurrent_body_admissions_conflict_and_only_original_can_replay() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (intent, route, start) = original();
        let first = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let mut other = intent.clone();
        other.operation_id = Uuid::new_v4();
        let second = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &other).unwrap();
        let tr1 = catalog.db.create_trx().unwrap();
        let tr2 = catalog.db.create_trx().unwrap();
        require_available(&tr1, &intent, Some(&first), false)
            .await
            .unwrap();
        require_available(&tr2, &other, Some(&second), false)
            .await
            .unwrap();
        store(&tr1, &first);
        store(&tr2, &second);
        tr1.commit().await.unwrap();
        assert_eq!(tr2.commit().await.unwrap_err().code(), 1020);

        let tr = catalog.db.create_trx().unwrap();
        assert!(
            require_available(&tr, &intent, Some(&first), true)
                .await
                .is_ok()
        );
        assert!(
            require_available(&tr, &intent, Some(&first), false)
                .await
                .is_err()
        );
        assert!(require_available(&tr, &intent, None, true).await.is_err());
        assert!(
            require_available(&tr, &other, Some(&second), false)
                .await
                .is_err()
        );
        let late = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        assert!(
            require_available(&tr, &intent, Some(&late), true)
                .await
                .is_err()
        );
        // A competing request must not remove the original range marker.
        clear(&tr, &other);
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(
            require_available(&tr, &intent, Some(&first), true)
                .await
                .is_ok()
        );
        clear(&tr, &intent);
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(
            require_available(&tr, &intent, Some(&first), true)
                .await
                .is_err()
        );
        require_available(&tr, &other, Some(&second), false)
            .await
            .unwrap();
        store(&tr, &second);
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(
            require_available(&tr, &intent, Some(&first), true)
                .await
                .is_err()
        );
        clear(&tr, &other);
        tr.commit().await.unwrap();
    }
}

#[cfg(test)]
mod segments;
#[cfg(test)]
pub(crate) use segments::{Segment, SegmentedUpload};
