//! Durable original body range for the single-file drive-owned append path.
//! Its lifetime is the write-before-data reservation, until the exact receipt
//! is upgraded and the batch takes over the reservation. It grants no cached
//! execution permission; every device command retains the existing guards.
use super::*;
use crate::ltfs::index::Extent;
use crate::ltfs::volume::{BodyBatchStart, LtfsVolume};

const SUBTYPE: u8 = 10;
#[cfg(any(test, feature = "hardware-fault-tests"))]
mod durable;
#[cfg(any(test, feature = "hardware-fault-tests"))]
pub(crate) use durable::{
    DeferredBodyRecovery, RecordedDeferredCheckpoint, SealedDeferredCheckpoint,
    SettledDeferredCheckpoint,
};
#[cfg(any(test, feature = "hardware-fault-tests"))]
pub(in crate::managed_catalog) use durable::{DeferredBodySource, deferred_body_source_at};
#[cfg(any(test, feature = "hardware-fault-tests"))]
pub(in crate::managed_catalog) use durable::{
    require_deferred_maintenance_history_at, require_history_plan_at,
};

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

impl BodyAppendAdmission {
    pub(crate) fn eligible(intent: &ActiveFileIntent) -> bool {
        volume_write_binding::is_drive_epoch(intent.owner_epoch)
            && intent.expected_version.is_none()
            && intent.expected_size != 0
            && matches!(intent.expected_digest, ContentDigest::Sha256(_))
    }

    pub(crate) fn new(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        validate_active_file_intent(intent)?;
        let index = ActiveIndexIdentity::from(start.index);
        if !Self::eligible(intent)
            || route.route.namespace != intent.namespace
            || batch.is_nil()
            || index.volume_uuid != intent.volume_id
            || index.generation.checked_add(1) != Some(intent.volume_generation)
            || start.partition != index.location.partition
            || start.block <= index.location.start_block
            || start.block_size as usize != crate::tape::commands::BATCH_RECORD_BYTES
            || start.reservation.0 == 0
        {
            return Err(CatalogError::Invalid("正文准入与原预约或介质基线不符"));
        }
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
        })
    }

    /// Experimental aligned single-file admission. The different persisted
    /// version is written in the original reservation transaction before WRITE.
    #[cfg(any(test, feature = "hardware-fault-tests"))]
    pub(crate) fn new_deferred(
        route: ActiveLibraryRoute,
        batch: Uuid,
        start: &BodyBatchStart,
        intent: &ActiveFileIntent,
    ) -> Result<Self> {
        if !intent
            .expected_size
            .is_multiple_of(u64::from(start.block_size.max(1)))
        {
            return Err(CatalogError::Invalid("延迟索引仅接受完整正文记录"));
        }
        let mut admission = Self::new(route, batch, start, intent)?;
        admission.deferred_index = true;
        Ok(admission)
    }

    pub(super) fn is_deferred(&self) -> bool {
        self.deferred_index
    }

    fn encode(&self) -> Vec<u8> {
        let mut value = vec![if self.deferred_index { 2 } else { 1 }];
        value.extend_from_slice(self.batch.as_bytes());
        value.extend_from_slice(&routing::encode_active(self.route));
        active_volume::encode_index(&mut value, self.index);
        value.push(self.partition as u8);
        value.extend_from_slice(&self.block_size.to_be_bytes());
        value.extend_from_slice(&self.start_block.to_be_bytes());
        value.extend_from_slice(&self.end_block.to_be_bytes());
        value.extend_from_slice(&self.reservation.0.to_be_bytes());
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

    /// Recover the exact original append range from its versioned row. The
    /// key supplies the request identity used to verify the reservation hash.
    fn decode(bytes: &[u8], namespace: Uuid, request_epoch: u64, operation: Uuid) -> Result<Self> {
        // Version 1: version, batch, 73-byte active route, 50-byte
        // index identity, partition, block size, start/end, reservation.
        const HEADER: usize = 169;
        let corrupt = || CatalogError::Corrupt("原正文准入记录身份或范围");
        let payload_end = match bytes.first() {
            Some(1) => bytes.len(),
            Some(2) => bytes.len().checked_sub(32).ok_or_else(corrupt)?,
            _ => return Err(corrupt()),
        };
        if !(HEADER + 33..=HEADER + 8192).contains(&payload_end) {
            return Err(corrupt());
        }
        let (original, permit) = decode(
            &bytes[HEADER..payload_end],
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
            #[cfg(any(test, feature = "hardware-fault-tests"))]
            2 => Self::new_deferred(route, batch, &start, &original),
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
            || file.extents.as_slice() != [expected]
            || digest != intent.expected_digest
        {
            return Err(TapeError::Catalog(
                "正文实际布局、长度或摘要超出原准入".into(),
            ));
        }
        volume.require_body_append_end(self.reservation, self.end_block)?;
        Ok(VerifiedBodyAppend {
            admission: self,
            receipt,
        })
    }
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
    let prefix = volume_prefix_for(namespace, volume);
    let rows = read_page(tr, &prefix, None, 2, false).await?;
    match rows.items.as_slice() {
        [] => Ok(()),
        [(key, value)] if key.len() == prefix.len() + 24 && value.first() == Some(&1) => {
            let epoch = read_u64(&key[prefix.len()..]);
            let operation = uuid_from(&key[prefix.len() + 8..])?;
            let admission = BodyAppendAdmission::decode(value, namespace, epoch, operation)?;
            if admission.original.volume_id != volume {
                return Err(CatalogError::Corrupt("正文准入卷身份不同"));
            }
            Ok(())
        }
        _ => Err(CatalogError::PoolBusy),
    }
}

#[cfg(any(test, feature = "hardware-fault-tests"))]
impl ManagedCatalog {
    /// Discover the single original deferred volume attempt under the current
    /// writer authority. The original intent is retained across takeover.
    pub(crate) async fn pending_deferred_body(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<Option<ActiveFileIntent>> {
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
        let (key, value) = match rows.items.as_slice() {
            [] => return Ok(None),
            [(key, value)] if key.len() == prefix.len() + 24 => (key, value),
            _ => return Err(CatalogError::Corrupt("原正文准入卷范围不唯一")),
        };
        let epoch = read_u64(&key[prefix.len()..]);
        let op = uuid_from(&key[prefix.len() + 8..])?;
        let original = BodyAppendAdmission::decode(value, namespace, epoch, op)?;
        if original.original.volume_id != volume || original.original.library_serial != serial {
            return Err(CatalogError::Corrupt("原正文准入卷身份不同"));
        }
        if !original.is_deferred() {
            return Ok(None);
        }
        let intent = &original.original;
        let (saved, _) = matching_at(&tr, &receipt_stub(intent))
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if saved != *intent || !claims_match(&tr, intent).await? {
            return Err(CatalogError::Corrupt("原延迟正文准入缺少原预约"));
        }
        Ok(Some(intent.clone()))
    }
}

fn record_key(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut out = volume_prefix(intent);
    out.extend_from_slice(&intent.request_epoch.to_be_bytes());
    out.extend_from_slice(intent.operation_id.as_bytes());
    out
}

/// The range read is non-snapshot: competing attempts on the same volume
/// conflict with creating a body admission even when no row yet exists.
pub(super) async fn require_available(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    admission: Option<&BodyAppendAdmission>,
    replay: bool,
) -> Result<()> {
    let rows = read_page(tr, &volume_prefix(intent), None, 2, false).await?;
    match (rows.items.as_slice(), admission, replay) {
        ([], None, _) | ([], Some(_), false) => Ok(()),
        ([(found_key, value)], Some(original), true)
            if *found_key == record_key(intent) && *value == original.encode() =>
        {
            Ok(())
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
        assert!(BodyAppendAdmission::new_deferred(route, batch, &start, &intent).is_err());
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
