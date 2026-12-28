//! Write-before-data reservation for an Active LTFS file. The full physical
//! receipt is unavailable until the working index has assigned a fileuid.
//! Top-level `0` and `1` are reserved for the epoch rows and target claims;
//! older `Q` and `q` belong to import reconciliation and projection.

use super::*;
use physical::{ActiveFileIntent, validate_active_file_intent};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupVerification {
    Unverified,
    Verified,
    PagedShared,
}

mod body_admission;
pub(crate) use body_admission::BodyAppendAdmission;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::MAX_PAGED_GROUP_FILES;
use body_admission::VerifiedBodyAppend;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::directory_overlay;
#[cfg(feature = "fdb")]
pub(crate) use body_admission::shared_records;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::with_typed_history_read_scope;
#[cfg(feature = "fdb")]
pub(crate) use body_admission::{
    DeferredBodyRecovery, DeferredManifestFormat, PendingWriterBody, PreparedDeferredMember,
    PublishedDeferredGroup, RecordedDeferredCheckpoint, SealedDeferredCheckpoint,
    SettledDeferredCheckpoint,
};
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::{
    DeferredBodyResolution, DeferredBodySource, classify_deferred_body_source_at,
    confirmed_deferred_member_at, confirmed_deferred_receipt_at, deferred_body_source_at,
};
#[cfg(feature = "fdb")]
pub(crate) use body_admission::{MAX_DEFERRED_GROUP_BYTES, MAX_DEFERRED_GROUP_FILES};
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::{
    deferred_maintenance_retains_ip_at, require_deferred_ip_catchup_at,
    require_deferred_maintenance_history_at, require_history_plan_at,
};
pub(in crate::managed_catalog) use body_admission::{
    require_no_deferred_at, require_no_deferred_body_at, require_no_live_frontier_at,
};

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::paged_frontier::{
    OpenPagedRoute, QualifiedPagedRoute, open_route_at, qualified_route_at, qualify_open_route_at,
    qualify_route_at,
};
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::{
    occupied_file_count_at, pending_frontier_queueable_at,
};

#[cfg(feature = "fdb")]
pub(crate) use body_admission::{MAX_RANGE_PARTS, OriginalRangePart, RangeResumeTarget};

#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use body_admission::expired_range_record_keys_at;

/// A point-in-time disposition, never a substitute for atomic write admission.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ActiveUploadProgress {
    Ready,
    Pending,
    Terminal(PublishOutcome),
}

fn reservation_key(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut out = requests::epoch_prefix(b'0', intent.namespace, intent.request_epoch);
    out.extend_from_slice(intent.operation_id.as_bytes());
    out
}

// A volume-local reverse index keeps takeover recovery proportional to the
// interrupted batch, not to every file in a large namespace.
pub(super) fn volume_prefix(volume: Uuid, generation: u64) -> Vec<u8> {
    let mut out = key(b'2');
    out.extend_from_slice(volume.as_bytes());
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

fn volume_key(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut out = volume_prefix(intent.volume_id, intent.volume_generation);
    out.extend_from_slice(&intent.request_epoch.to_be_bytes());
    out.extend_from_slice(intent.operation_id.as_bytes());
    out
}

pub(super) fn upgraded_prefix(volume: Uuid, generation: u64) -> Vec<u8> {
    let mut out = key(b'4');
    out.extend_from_slice(volume.as_bytes());
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

fn upgraded_key(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut out = upgraded_prefix(intent.volume_id, intent.volume_generation);
    out.extend_from_slice(&intent.request_epoch.to_be_bytes());
    out.extend_from_slice(intent.operation_id.as_bytes());
    out
}

pub(super) fn upgraded_key_for(receipt: &CommitReceipt) -> Vec<u8> {
    let mut out = upgraded_prefix(receipt.volume_id, receipt.volume_generation);
    out.extend_from_slice(&receipt.request_epoch.to_be_bytes());
    out.extend_from_slice(receipt.operation_id.as_bytes());
    out
}

pub(super) async fn intent_for_upgraded_at(
    tr: &Transaction,
    receipt: &CommitReceipt,
    permit: u16,
) -> Result<ActiveFileIntent> {
    let raw = tr
        .get(&upgraded_key_for(receipt), false)
        .await?
        .ok_or(CatalogError::Corrupt("封存批次缺少升级意图倒排"))?;
    let (intent, saved_permit) = decode(
        &raw,
        receipt.namespace,
        receipt.request_epoch,
        receipt.operation_id,
    )?;
    if saved_permit != permit || !matches_receipt(&intent, receipt) {
        return Err(CatalogError::Corrupt("封存批次升级意图与收据不一致"));
    }
    Ok(intent)
}

fn path_key(intent: &ActiveFileIntent) -> Vec<u8> {
    path_key_for(intent.namespace, intent.parent, &intent.name)
}

pub(super) fn path_prefix_for(namespace: Uuid, parent: Uuid) -> Vec<u8> {
    let mut out = key(b'1');
    out.extend_from_slice(b"l/");
    out.extend_from_slice(namespace.as_bytes());
    out.extend_from_slice(parent.as_bytes());
    out
}

pub(super) fn path_key_for(namespace: Uuid, parent: Uuid, name: &[u8]) -> Vec<u8> {
    let mut out = path_prefix_for(namespace, parent);
    append_component(&mut out, name);
    out
}

fn file_key(intent: &ActiveFileIntent) -> Vec<u8> {
    file_key_for(intent.namespace, intent.file_id)
}

pub(super) fn file_key_for(namespace: Uuid, file: Uuid) -> Vec<u8> {
    let mut out = key(b'1');
    out.extend_from_slice(b"n/");
    out.extend_from_slice(namespace.as_bytes());
    out.extend_from_slice(file.as_bytes());
    out
}

fn claim_value(intent: &ActiveFileIntent) -> [u8; 24] {
    let mut value = [0; 24];
    value[..8].copy_from_slice(&intent.request_epoch.to_be_bytes());
    value[8..].copy_from_slice(intent.operation_id.as_bytes());
    value
}

fn same_attempt(left: &ActiveFileIntent, right: &ActiveFileIntent) -> bool {
    // An owner takeover changes the execution fence, not the upload request.
    ActiveFileIntent {
        owner_epoch: right.owner_epoch,
        ..left.clone()
    } == *right
}

pub(super) fn encode(intent: &ActiveFileIntent, permit: u16) -> Vec<u8> {
    encode_version(intent, permit, 2)
}

fn encode_version(intent: &ActiveFileIntent, permit: u16, version: u64) -> Vec<u8> {
    let payload = serde_json::json!({
        "version": version, "permit": permit,
        "barcode": intent.barcode_constraint,
        "parent": intent.parent.to_string(),
        "parent_path": std::str::from_utf8(&intent.parent_path).expect("validated UTF-8 path"),
        "name": intent.name,
        "file": intent.file_id.to_string(), "previous": intent.expected_version,
        "serial": intent.library_serial, "pool": intent.pool_id.map(|id| id.to_string()),
        "owner": intent.owner_epoch, "volume": intent.volume_id.to_string(),
        "generation": intent.volume_generation, "scan": intent.volume_scan_id.to_string(),
        "size": intent.expected_size, "hash_kind": intent.expected_digest.tag(),
        "hash_bytes": intent.expected_digest.payload(),
    });
    let raw = payload.to_string();
    let mut digest = Sha256::new();
    digest.update(b"tape-rs/active-reservation/1");
    digest.update(intent.namespace.as_bytes());
    digest.update(intent.request_epoch.to_be_bytes());
    digest.update(intent.operation_id.as_bytes());
    digest.update(raw.as_bytes());
    let mut out = digest.finalize().to_vec();
    out.extend_from_slice(raw.as_bytes());
    out
}

pub(super) fn decode(
    bytes: &[u8],
    namespace: Uuid,
    request_epoch: u64,
    operation_id: Uuid,
) -> Result<(ActiveFileIntent, u16)> {
    let corrupt = || CatalogError::Corrupt("活动写前预约字段或指纹");
    if !(33..=8192).contains(&bytes.len()) {
        return Err(corrupt());
    }
    let v: serde_json::Value = serde_json::from_slice(&bytes[32..]).map_err(|_| corrupt())?;
    let id = |field: &str| -> Result<Uuid> {
        v.get(field)
            .and_then(|value| value.as_str())
            .and_then(|value| value.parse().ok())
            .ok_or_else(corrupt)
    };
    let number = |field: &str| -> Result<u64> {
        v.get(field)
            .and_then(|value| value.as_u64())
            .ok_or_else(corrupt)
    };
    let version = number("version")?;
    if !matches!(version, 2 | 3) {
        return Err(corrupt());
    }
    let previous = match v.get("previous") {
        Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or_else(corrupt)?),
        None => return Err(corrupt()),
    };
    let pool = match v.get("pool") {
        Some(serde_json::Value::Null) => None,
        Some(value) => Some(
            value
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(corrupt)?,
        ),
        None => return Err(corrupt()),
    };
    let intent = ActiveFileIntent {
        barcode_constraint: match v.get("barcode") {
            Some(serde_json::Value::Null) => None,
            Some(value) => Some(value.as_str().ok_or_else(corrupt)?.to_owned()),
            None => return Err(corrupt()),
        },
        namespace,
        parent: id("parent")?,
        parent_path: v
            .get("parent_path")
            .and_then(|value| value.as_str())
            .ok_or_else(corrupt)?
            .as_bytes()
            .to_vec(),
        name: serde_json::from_value(v.get("name").ok_or_else(corrupt)?.clone())
            .map_err(|_| corrupt())?,
        file_id: id("file")?,
        expected_version: previous,
        operation_id,
        request_epoch,
        library_serial: v
            .get("serial")
            .and_then(|s| s.as_str())
            .ok_or_else(corrupt)?
            .into(),
        pool_id: pool,
        owner_epoch: number("owner")?,
        volume_id: id("volume")?,
        volume_generation: number("generation")?,
        volume_scan_id: id("scan")?,
        expected_size: number("size")?,
        expected_digest: ContentDigest::decode(
            u8::try_from(number("hash_kind")?).map_err(|_| corrupt())?,
            &serde_json::from_value::<[u8; 32]>(v.get("hash_bytes").ok_or_else(corrupt)?.clone())
                .map_err(|_| corrupt())?,
        )
        .map_err(|_| corrupt())?,
    };
    validate_active_file_intent(&intent).map_err(|_| corrupt())?;
    let permit = u16::try_from(number("permit")?).map_err(|_| corrupt())?;
    if permit >= 64 || encode_version(&intent, permit, version) != bytes {
        return Err(corrupt());
    }
    Ok((intent, permit))
}

pub(super) fn receipt_stub(intent: &ActiveFileIntent) -> CommitReceipt {
    let mut receipt = CommitReceipt {
        namespace: intent.namespace,
        parent: intent.parent,
        name: intent.name.clone(),
        file_id: intent.file_id,
        expected_version: intent.expected_version,
        operation_id: intent.operation_id,
        request_epoch: intent.request_epoch,
        copy_id: Uuid::nil(),
        library_serial: intent.library_serial.clone(),
        pool_id: intent.pool_id,
        owner_epoch: intent.owner_epoch,
        volume_id: intent.volume_id,
        volume_generation: intent.volume_generation,
        volume_scan_id: intent.volume_scan_id,
        ltfs_file_uid: 1,
        size: intent.expected_size,
        content_digest: intent.expected_digest,
        metadata_digest: None,
    };
    receipt.copy_id = derive_copy_id(&receipt);
    receipt
}

/// Negative reads conflict with admission of this exact request. They do not
/// authorize cancelling a Q/I/S4 operation whose device outcome is unknown.
pub(super) async fn require_no_attempt_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<()> {
    let receipt = receipt_stub(intent);
    for key in [
        reservation_key(intent),
        volume_key(intent),
        upgraded_key(intent),
        requests::intent_key(&receipt),
        active_batch::claim_key(&receipt),
    ] {
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

/// Used only for a pre-Q reclaim child whose original epoch pin still exists.
/// A later retry of its durable cancellation must not repeat this head test:
/// other children can legitimately advance the volume after cancellation.
pub(super) async fn require_unstarted_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<()> {
    require_no_attempt_at(tr, intent).await?;
    for key in [
        path_key(intent),
        file_key(intent),
        active_batch::batch_key(intent.volume_id, intent.volume_generation),
        active_batch::prepared_batch_key(intent.volume_id, intent.volume_generation),
    ] {
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    if active_volume::recovery_active(tr, intent.volume_id).await? {
        return Err(CatalogError::PoolBusy);
    }
    let (scan, index) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    if scan.id != intent.volume_scan_id || index.generation >= intent.volume_generation {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(super) fn cancellation_fingerprint(intent: &ActiveFileIntent) -> [u8; 32] {
    intent.request().fingerprint()
}

pub(super) async fn parent_matches_at(tr: &Transaction, intent: &ActiveFileIntent) -> Result<bool> {
    let path = match intent.pool_id {
        Some(pool) => pool_catalog_path(pool, &intent.parent_path)?,
        None => intent.parent_path.clone(),
    };
    let components = lookup::path_components(&path)?;
    match lookup::resolve_path_at(tr, intent.namespace, components, false).await? {
        Some(lookup::ResolvedPath::Directory { id, .. }) => Ok(id == intent.parent),
        None => {
            let Some(plan) = s3_upload::parents::for_receipt(tr, &receipt_stub(intent)).await?
            else {
                return Ok(false);
            };
            plan.baseline(tr, intent.namespace).await
        }
        _ => Ok(false),
    }
}

pub(super) fn matches_receipt(intent: &ActiveFileIntent, receipt: &CommitReceipt) -> bool {
    let stub = receipt_stub(intent);
    receipt.namespace == stub.namespace
        && receipt.parent == stub.parent
        && receipt.name == stub.name
        && receipt.file_id == stub.file_id
        && receipt.expected_version == stub.expected_version
        && receipt.operation_id == stub.operation_id
        && receipt.request_epoch == stub.request_epoch
        && receipt.copy_id == stub.copy_id
        && receipt.library_serial == stub.library_serial
        && receipt.pool_id == stub.pool_id
        && receipt.volume_id == stub.volume_id
        && receipt.volume_generation == stub.volume_generation
        && receipt.volume_scan_id == stub.volume_scan_id
        && receipt.size == stub.size
        && receipt.content_digest == stub.content_digest
}

pub(super) async fn matching_at(
    tr: &Transaction,
    receipt: &CommitReceipt,
) -> Result<Option<(ActiveFileIntent, u16)>> {
    let key = requests::epoch_prefix(b'0', receipt.namespace, receipt.request_epoch);
    let mut key = key;
    key.extend_from_slice(receipt.operation_id.as_bytes());
    let Some(bytes) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    let (intent, permit) = decode(
        &bytes,
        receipt.namespace,
        receipt.request_epoch,
        receipt.operation_id,
    )?;
    if !matches_receipt(&intent, receipt) {
        return Err(CatalogError::Invalid("物理收据与写前预约不一致"));
    }
    Ok(Some((intent, permit)))
}

pub(super) async fn claims_match(tr: &Transaction, intent: &ActiveFileIntent) -> Result<bool> {
    for key in [path_key(intent), file_key(intent)] {
        if tr.get(&key, false).await?.as_deref() != Some(&claim_value(intent)[..]) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) async fn claim_conflicts(tr: &Transaction, receipt: &CommitReceipt) -> Result<bool> {
    let path = path_key_for(receipt.namespace, receipt.parent, &receipt.name);
    let file = file_key_for(receipt.namespace, receipt.file_id);
    Ok(tr.get(&path, false).await?.is_some() || tr.get(&file, false).await?.is_some())
}

pub(super) fn clear(tr: &Transaction, intent: &ActiveFileIntent) {
    tr.clear(&reservation_key(intent));
    tr.clear(&volume_key(intent));
    tr.clear(&path_key(intent));
    tr.clear(&file_key(intent));
    body_admission::clear(tr, intent);
}

pub(super) async fn volume_reservations_empty(
    tr: &Transaction,
    volume: Uuid,
    generation: u64,
) -> Result<bool> {
    for prefix in [
        volume_prefix(volume, generation),
        upgraded_prefix(volume, generation),
    ] {
        if !read_page(tr, &prefix, None, 1, false)
            .await?
            .items
            .is_empty()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) async fn active_file_attempt_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
) -> Result<Option<ActiveFileIntent>> {
    let namespace = request.namespace;
    let mut key = requests::epoch_prefix(b'0', namespace, request.request_epoch);
    key.extend_from_slice(request.operation_id.as_bytes());
    let saved = if let Some(raw) = tr.get(&key, false).await? {
        Some(decode(&raw, namespace, request.request_epoch, request.operation_id)?.0)
    } else {
        let mut key = requests::epoch_prefix(b'I', namespace, request.request_epoch);
        key.extend_from_slice(request.operation_id.as_bytes());
        if let Some(raw) = tr.get(&key, false).await? {
            let receipt = requests::decode_intent(
                &raw,
                namespace,
                request.request_epoch,
                request.operation_id,
            )?;
            let permit = requests::matching_permit(&raw, &receipt)?
                .ok_or(CatalogError::Corrupt("原物理尝试准入许可不一致"))?;
            Some(intent_for_upgraded_at(tr, &receipt, permit).await?)
        } else {
            None
        }
    };
    if saved
        .as_ref()
        .is_some_and(|intent| intent.request() != *request)
    {
        return Err(CatalogError::Invalid("原操作已绑定其他逻辑请求"));
    }
    Ok(saved)
}

impl ManagedCatalog {
    /// A logical retry must reuse any admitted physical attempt, including an
    /// upgraded receipt. Absence alone permits the actor to select its first
    /// physical target; it never permits replacing an existing attempt.
    pub async fn active_file_attempt(
        &self,
        request: &ActiveFileRequest,
        route: ActiveLibraryRoute,
    ) -> Result<Option<ActiveFileIntent>> {
        request.validate()?;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, &request.library_serial, Some(route))
                .await?;
        if namespace != request.namespace {
            return Err(CatalogError::Invalid("上传不属于活动命名空间"));
        }
        active_file_attempt_at(&tr, request).await
    }

    /// Recover the original physical path of one outstanding observed receipt.
    /// Legacy synthetic requests without a write-before-data reservation are
    /// deliberately unsupported here; media recovery requires the durable
    /// per-volume reverse record written by `complete_active_file`.
    pub async fn recover_upgraded_active_file_intent(
        &self,
        receipt: &CommitReceipt,
        owner_epoch: u64,
    ) -> Result<ActiveFileIntent> {
        validate_receipt(receipt)?;
        if owner_epoch == 0 {
            return Err(CatalogError::Invalid("恢复文件 owner 代数无效"));
        }
        let tr = self.db.create_trx()?;
        let namespace = routing::require_active_namespace(&tr, &receipt.library_serial).await?;
        if namespace != receipt.namespace
            || !volume_write_binding::require_volume_owner(
                &tr,
                namespace,
                &receipt.library_serial,
                owner_epoch,
                receipt.volume_id,
            )
            .await?
        {
            return Err(CatalogError::Invalid("恢复文件 owner 或命名空间不一致"));
        }
        let placement = control::verified_placement(&tr, receipt.volume_id)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace || placement.library_serial != receipt.library_serial {
            return Err(CatalogError::Invalid("恢复文件卷放置不一致"));
        }
        let raw = tr
            .get(&requests::intent_key(receipt), false)
            .await?
            .ok_or(CatalogError::Corrupt("恢复文件 I 收据缺失"))?;
        let permit = requests::matching_permit(&raw, receipt)?
            .ok_or(CatalogError::Corrupt("恢复文件 I 收据不一致"))?;
        intent_for_upgraded_at(&tr, receipt, permit).await
    }

    /// List only the interrupted volume's write-before-data reservations.
    pub async fn pending_active_volume_reservations(
        &self,
        serial: &str,
        volume: Uuid,
        generation: u64,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Page<ActiveFileIntent>> {
        control::validate_physical_serial(serial)?;
        let prefix = volume_prefix(volume, generation);
        if volume.is_nil()
            || generation == 0
            || !(1..=100).contains(&limit)
            || after.is_some_and(|key| !key.starts_with(&prefix) || key.len() != prefix.len() + 24)
        {
            return Err(CatalogError::Invalid("活动卷预约分页参数无效"));
        }
        let tr = self.db.create_trx()?;
        let namespace = routing::require_active_namespace(&tr, serial).await?;
        let placement = control::verified_placement(&tr, volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace || placement.library_serial != serial {
            return Err(CatalogError::Invalid("活动卷预约与带库不一致"));
        }
        let page = read_page(&tr, &prefix, after, limit, true).await?;
        let mut items = Vec::with_capacity(page.items.len());
        for (key, value) in page.items {
            if key.len() != prefix.len() + 24 || value.len() != 16 {
                return Err(CatalogError::Corrupt("活动卷预约倒排键或值长度"));
            }
            let epoch = read_u64(&key[prefix.len()..]);
            let operation = uuid_from(&key[prefix.len() + 8..])?;
            let row_key = requests::epoch_prefix(b'0', namespace, epoch);
            let mut row_key = row_key;
            row_key.extend_from_slice(operation.as_bytes());
            let row = tr
                .get(&row_key, false)
                .await?
                .ok_or(CatalogError::Corrupt("活动卷预约倒排缺少原记录"))?;
            let (intent, _) = decode(&row, namespace, epoch, operation)?;
            if intent.volume_id != volume
                || intent.volume_generation != generation
                || intent.library_serial != serial
                || value.as_slice() != namespace.as_bytes()
                || !claims_match(&tr, &intent).await?
            {
                return Err(CatalogError::Corrupt("活动卷预约倒排与原记录不一致"));
            }
            items.push(intent);
        }
        Ok(Page {
            items,
            next: page.next,
        })
    }

    /// Locate upgraded I receipts even after an interrupted Open batch page
    /// has atomically removed its original Q reservation.
    pub async fn pending_active_volume_upgrades(
        &self,
        serial: &str,
        volume: Uuid,
        generation: u64,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Page<ActiveFileIntent>> {
        control::validate_physical_serial(serial)?;
        let prefix = upgraded_prefix(volume, generation);
        if volume.is_nil()
            || generation == 0
            || !(1..=100).contains(&limit)
            || after.is_some_and(|key| !key.starts_with(&prefix) || key.len() != prefix.len() + 24)
        {
            return Err(CatalogError::Invalid("活动卷升级收据分页参数无效"));
        }
        let tr = self.db.create_trx()?;
        let namespace = routing::require_active_namespace(&tr, serial).await?;
        let placement = control::verified_placement(&tr, volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace || placement.library_serial != serial {
            return Err(CatalogError::Invalid("活动卷升级收据与带库不一致"));
        }
        let page = read_page(&tr, &prefix, after, limit, true).await?;
        let mut items = Vec::with_capacity(page.items.len());
        for (key, value) in page.items {
            if key.len() != prefix.len() + 24 {
                return Err(CatalogError::Corrupt("活动卷升级收据倒排键长度"));
            }
            let epoch = read_u64(&key[prefix.len()..]);
            let operation = uuid_from(&key[prefix.len() + 8..])?;
            let (intent, permit) = decode(&value, namespace, epoch, operation)?;
            if intent.volume_id != volume
                || intent.volume_generation != generation
                || intent.library_serial != serial
            {
                return Err(CatalogError::Corrupt("活动卷升级收据倒排与卷身份不一致"));
            }
            let receipt_key = requests::intent_key(&receipt_stub(&intent));
            let receipt_bytes = tr
                .get(&receipt_key, false)
                .await?
                .ok_or(CatalogError::Corrupt("活动卷升级倒排缺少 I 收据"))?;
            let receipt = requests::decode_intent(&receipt_bytes, namespace, epoch, operation)?;
            if !matches_receipt(&intent, &receipt)
                || requests::matching_permit(&receipt_bytes, &receipt)? != Some(permit)
            {
                return Err(CatalogError::Corrupt("活动卷升级收据倒排与 I 不一致"));
            }
            items.push(intent);
        }
        Ok(Page {
            items,
            next: page.next,
        })
    }

    /// Recover logical reservations after owner takeover. A returned request
    /// may already have unindexed data on tape; inspect the fenced medium
    /// before cancellation or retrying the append.
    pub async fn pending_active_file_reservations(
        &self,
        namespace: Uuid,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Page<ActiveFileIntent>> {
        let mut prefix = key(b'0');
        prefix.extend_from_slice(namespace.as_bytes());
        if !(1..=100).contains(&limit)
            || after.is_some_and(|k| !k.starts_with(&prefix) || k.len() != prefix.len() + 24)
        {
            return Err(CatalogError::Invalid("写前预约分页参数无效"));
        }
        let tr = self.db.create_trx()?;
        if tr.get(&namespace_key(namespace), false).await?.as_deref()
            != Some(&[NamespaceState::Active as u8][..])
        {
            return Err(CatalogError::Incomplete);
        }
        let window = requests::window(&tr, namespace).await?;
        let page = read_page(&tr, &prefix, after, limit, true).await?;
        let mut items = Vec::with_capacity(page.items.len());
        for (key, value) in page.items {
            if key.len() != prefix.len() + 24 {
                return Err(CatalogError::Corrupt("写前预约键长度"));
            }
            let epoch = read_u64(&key[prefix.len()..]);
            if epoch < window.first_retained || epoch > window.accepting {
                return Err(CatalogError::Corrupt("写前预约代次越界"));
            }
            let (intent, _) = decode(
                &value,
                namespace,
                epoch,
                uuid_from(&key[prefix.len() + 8..])?,
            )?;
            if !claims_match(&tr, &intent).await? {
                return Err(CatalogError::Corrupt("写前预约目标占用缺失"));
            }
            items.push(intent);
        }
        Ok(Page {
            items,
            next: page.next,
        })
    }

    /// Read a retained upload result by its original pre-append identity.
    /// The Active route and original fingerprint are checked at one read version;
    /// the execution epoch is irrelevant and no reservation or media I/O occurs.
    pub async fn active_upload_result(
        &self,
        intent: &ActiveFileRequest,
        route: ActiveLibraryRoute,
    ) -> Result<Option<PublishOutcome>> {
        let tr = self.db.create_trx()?;
        Ok(Self::original_result_at(
            &tr,
            intent,
            route,
            #[cfg(test)]
            None,
        )
        .await?
        .0)
    }

    pub(super) async fn original_result_at(
        tr: &Transaction,
        intent: &ActiveFileRequest,
        route: ActiveLibraryRoute,
        #[cfg(test)] projection: Option<&directory_overlay::VerifiedReadGroup<'_>>,
    ) -> Result<(Option<PublishOutcome>, bool)> {
        intent.validate()?;
        #[cfg(test)]
        if let Some(group) = projection {
            group.require_request(tr, route, intent)?;
        }
        let namespace =
            routing::require_expected_active_namespace(tr, &intent.library_serial, Some(route))
                .await?;
        if namespace != intent.namespace {
            return Err(CatalogError::Invalid("上传不属于活动命名空间"));
        }
        let window = requests::window(tr, namespace).await?;
        if intent.request_epoch < window.first_retained {
            return Ok((Some(PublishOutcome::RequestExpired), false));
        }
        if intent.request_epoch > window.accepting {
            return Ok((Some(PublishOutcome::RequestEpochClosed), false));
        }
        let key = op_key(namespace, intent.request_epoch, intent.operation_id);
        let terminal = tr.get(&key, false).await?;
        if let Some(raw) = terminal.as_deref() {
            if let Some(reference) = target_reference::paged_result(&key, raw)? {
                let member = directory_overlay::typed::read_member_at(tr, reference).await?;
                let result = member.map(|member| {
                    if member.matches_request(intent) {
                        PublishOutcome::AlreadyApplied(1)
                    } else {
                        PublishOutcome::OperationConflict
                    }
                });
                return Ok((result, intent.request_epoch == window.accepting));
            }
            target_reference::require_legacy_result(&key, raw)?;
        }
        let result = terminal
            .as_deref()
            .map(|bytes| requests::reservation_terminal_result(bytes, &intent.fingerprint()))
            .transpose()?
            .filter(|outcome| *outcome != PublishOutcome::AttemptDiscarded);
        #[cfg(feature = "fdb")]
        if let (Some(bytes), Some(PublishOutcome::AlreadyApplied(version))) =
            (terminal.as_deref(), result)
        {
            Box::pin(upload_receipts::retained_at(
                tr,
                intent,
                bytes,
                version,
                #[cfg(test)]
                projection.map(|group| (route, group)),
            ))
            .await?;
        }
        Ok((result, intent.request_epoch == window.accepting))
    }

    /// Read the terminal row and both pre/post-receipt attempt forms in the
    /// same FDB snapshot. Otherwise publication between lookups could appear
    /// to have neither a receipt nor an outstanding attempt.
    pub(crate) async fn active_upload_progress(
        &self,
        request: &ActiveFileRequest,
        route: ActiveLibraryRoute,
    ) -> Result<ActiveUploadProgress> {
        let tr = self.db.create_trx()?;
        let (result, accepting) = Self::original_result_at(
            &tr,
            request,
            route,
            #[cfg(test)]
            None,
        )
        .await?;
        if let Some(outcome) = result {
            return Ok(ActiveUploadProgress::Terminal(outcome));
        }
        if active_file_attempt_at(&tr, request).await?.is_some() {
            return Ok(ActiveUploadProgress::Pending);
        }
        if !accepting {
            return Ok(ActiveUploadProgress::Terminal(
                PublishOutcome::RequestEpochClosed,
            ));
        }
        Ok(ActiveUploadProgress::Ready)
    }

    pub async fn reserve_active_file(&self, intent: &ActiveFileIntent) -> Result<PublishOutcome> {
        self.reserve_active_file_in(
            intent,
            control::reclaim::ReclaimProtocolContext::Single,
            None,
        )
        .await
    }

    pub(crate) async fn reserve_active_body_file(
        &self,
        intent: &ActiveFileIntent,
        admission: &BodyAppendAdmission,
    ) -> Result<PublishOutcome> {
        #[cfg(not(test))]
        if admission.is_deferred() {
            return Err(CatalogError::Invalid("延迟正文必须使用完整原组预约"));
        }
        self.reserve_active_file_in(
            intent,
            control::reclaim::ReclaimProtocolContext::Single,
            Some(admission),
        )
        .await
    }

    #[cfg(feature = "fdb")]
    pub(crate) async fn reserve_active_deferred_group(
        &self,
        members: &[BodyAppendAdmission],
    ) -> Result<()> {
        Box::pin(self.reserve_active_deferred_group_queueable(members, None)).await
    }

    #[cfg(feature = "fdb")]
    pub(crate) async fn reserve_active_deferred_group_queueable(
        &self,
        members: &[BodyAppendAdmission],
        queue_shared: Option<bool>,
    ) -> Result<()> {
        let expected = members.iter().collect::<Vec<_>>();
        body_admission::validate_ordered_group(&expected)?;
        #[cfg(not(test))]
        if members[0].is_paged_registration() && !members[0].is_paged_visibility() {
            return Err(CatalogError::Invalid("分页正文登记尚未启用"));
        }
        let mut tr = self.db.create_trx()?;
        let mut retries = 0;
        loop {
            if members[0].is_paged_visibility() {
                Box::pin(
                    body_admission::paged_frontier::require_first_reservation_at(&tr, &expected),
                )
                .await?;
            }
            body_admission::require_initial_group_at(&tr, &expected).await?;
            body_admission::require_frontier_append_tail_at(&tr, &expected).await?;
            members[0].require_no_segments_at(&tr).await?;
            for member in members {
                let intent = member.original();
                validate_active_file_intent(intent)?;
                if !member.is_grouped()
                    || Self::reserve_active_file_at(
                        &tr,
                        intent,
                        control::reclaim::ReclaimProtocolContext::Single,
                        Some(member),
                        GroupVerification::Verified,
                    )
                    .await?
                        != PublishOutcome::Registered
                {
                    return Err(CatalogError::PoolBusy);
                }
            }
            if members[0].is_paged_visibility() {
                Box::pin(body_admission::paged_frontier::reserve_first_at(
                    &tr, &expected,
                ))
                .await?;
            }
            body_admission::require_exact_group_at(&tr, &expected).await?;
            if let Some(shared) = queue_shared {
                Box::pin(body_admission::paged_frontier::qualify_admitted_queue_at(
                    &tr,
                    &members[0],
                    shared,
                ))
                .await?;
            }
            match tr.commit().await {
                Ok(_) => return Ok(()),
                // Parallel members update the same original parent permit row.
                // Only a proven noncommit may be retried; the exact group has
                // not issued any media command, and all gates are rechecked.
                Err(error) if error.is_retryable_not_committed() && retries < 3 => {
                    retries += 1;
                    tr = error.on_error().await?;
                }
                Err(error) => return Err(foundationdb::FdbError::from(error).into()),
            }
        }
    }

    #[cfg(feature = "fdb")]
    pub(crate) async fn reserve_next_paged_deferred_group(
        &self,
        members: &[BodyAppendAdmission],
        prior: &PublishedDeferredGroup,
    ) -> Result<()> {
        Box::pin(self.reserve_next_paged_deferred_group_queueable(members, prior, None)).await
    }

    #[cfg(feature = "fdb")]
    pub(crate) async fn reserve_next_paged_deferred_group_queueable(
        &self,
        members: &[BodyAppendAdmission],
        prior: &PublishedDeferredGroup,
        queue_shared: Option<bool>,
    ) -> Result<()> {
        let expected = members.iter().collect::<Vec<_>>();
        body_admission::validate_ordered_group(&expected)?;
        let mut tr = self.db.create_trx()?;
        let mut retries = 0;
        loop {
            body_admission::paged_frontier::reserve_next_at(&tr, &expected, prior).await?;
            members[0].require_no_segments_at(&tr).await?;
            for member in members {
                let intent = member.original();
                validate_active_file_intent(intent)?;
                if Self::reserve_active_file_at(
                    &tr,
                    intent,
                    control::reclaim::ReclaimProtocolContext::Single,
                    Some(member),
                    GroupVerification::Verified,
                )
                .await?
                    != PublishOutcome::Registered
                {
                    return Err(CatalogError::PoolBusy);
                }
            }
            body_admission::require_exact_group_at(&tr, &expected).await?;
            if let Some(shared) = queue_shared {
                Box::pin(body_admission::paged_frontier::qualify_admitted_queue_at(
                    &tr,
                    &members[0],
                    shared,
                ))
                .await?;
            }
            match tr.commit().await {
                Ok(_) => return Ok(()),
                Err(error) if error.is_retryable_not_committed() && retries < 3 => {
                    retries += 1;
                    tr = error.on_error().await?;
                }
                Err(error) => return Err(foundationdb::FdbError::from(error).into()),
            }
        }
    }

    /// Extend only an exact open original group at a file boundary. A lost
    /// extension response retains the original group; callers must not write
    /// the new member without the successful reservation result.
    #[cfg(feature = "fdb")]
    pub(crate) async fn extend_active_deferred_group(
        &self,
        previous: &[BodyAppendAdmission],
        next: &BodyAppendAdmission,
    ) -> Result<PublishOutcome> {
        // Paged visibility originals have immutable complete membership at
        // admission, including in the isolated fixture. Only ordinary/older
        // experimental formats can extend an open group.
        if next.is_paged_visibility()
            || previous
                .first()
                .is_some_and(BodyAppendAdmission::is_paged_visibility)
        {
            return Ok(PublishOutcome::OperationConflict);
        }
        #[cfg(not(test))]
        if next.is_paged_registration() {
            return Err(CatalogError::Invalid("分页正文登记尚未启用"));
        }
        let mut expected = previous.iter().collect::<Vec<_>>();
        let tr = self.db.create_trx()?;
        // Failure to prove the existing open original group is fatal to the
        // current physical attempt. The new member has not been admitted.
        body_admission::require_open_group_at(&tr, &expected).await?;
        expected.push(next);
        if !next.is_grouped() || body_admission::validate_ordered_group(&expected).is_err() {
            return Ok(PublishOutcome::OperationConflict);
        }
        let intent = next.original();
        validate_active_file_intent(intent)?;
        let outcome = match Self::reserve_active_file_at(
            &tr,
            intent,
            control::reclaim::ReclaimProtocolContext::Single,
            Some(next),
            GroupVerification::Verified,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(CatalogError::PoolBusy) => return Ok(PublishOutcome::AdmissionLimited),
            Err(CatalogError::Invalid(_)) => return Ok(PublishOutcome::OperationConflict),
            Err(error) => return Err(error),
        };
        match outcome {
            PublishOutcome::Registered => {}
            PublishOutcome::AlreadyApplied(_)
            | PublishOutcome::AdmissionLimited
            | PublishOutcome::RequestExpired
            | PublishOutcome::RequestEpochClosed
            | PublishOutcome::RequestCancelled
            | PublishOutcome::NameConflict
            | PublishOutcome::VersionConflict
            | PublishOutcome::OperationConflict
            | PublishOutcome::BatchClaimed
            | PublishOutcome::MissingParent => return Ok(outcome),
            _ => return Err(CatalogError::PoolBusy),
        }
        body_admission::require_exact_group_at(&tr, &expected).await?;
        match tr.commit().await {
            Ok(_) => Ok(PublishOutcome::Registered),
            Err(error) => {
                let error = foundationdb::FdbError::from(error);
                if error.is_retryable_not_committed() {
                    return Ok(PublishOutcome::AdmissionLimited);
                }
                // An uncertain commit must preserve the original group for recovery.
                Err(error.into())
            }
        }
    }

    pub(crate) async fn reserve_reclaim_group_file(
        &self,
        intent: &ActiveFileIntent,
        scope: &ReclaimGroupExecution,
    ) -> Result<PublishOutcome> {
        self.reserve_active_file_in(
            intent,
            control::reclaim::ReclaimProtocolContext::Group(scope),
            None,
        )
        .await
    }

    async fn reserve_active_file_in(
        &self,
        intent: &ActiveFileIntent,
        context: control::reclaim::ReclaimProtocolContext<'_>,
        body: Option<&BodyAppendAdmission>,
    ) -> Result<PublishOutcome> {
        validate_active_file_intent(intent)?;
        let intent = intent.clone();
        self.db
            .run(|tr, _| {
                let intent = intent.clone();
                async move {
                    requests::retry_result(
                        Self::reserve_active_file_at(
                            &tr,
                            &intent,
                            context,
                            body,
                            GroupVerification::Unverified,
                        )
                        .await,
                    )
                }
            })
            .await?
    }

    async fn reserve_active_file_at(
        tr: &Transaction,
        intent: &ActiveFileIntent,
        context: control::reclaim::ReclaimProtocolContext<'_>,
        body: Option<&BodyAppendAdmission>,
        group: GroupVerification,
    ) -> Result<PublishOutcome> {
        if !volume_write_binding::require_volume_owner(
            tr,
            intent.namespace,
            &intent.library_serial,
            intent.owner_epoch,
            intent.volume_id,
        )
        .await?
        {
            return Ok(PublishOutcome::StaleOwner);
        }
        let w = requests::window(tr, intent.namespace).await?;
        if intent.request_epoch < w.first_retained {
            return Ok(PublishOutcome::RequestExpired);
        }
        if intent.request_epoch > w.accepting {
            return Ok(PublishOutcome::RequestEpochClosed);
        }
        let stub = receipt_stub(intent);
        let operation_key = op_key(intent.namespace, intent.request_epoch, intent.operation_id);
        let retryable = if let Some(terminal) = tr.get(&operation_key, false).await? {
            match requests::reservation_terminal_result(
                &terminal,
                &cancellation_fingerprint(intent),
            )? {
                PublishOutcome::AttemptDiscarded => true,
                result => return Ok(result),
            }
        } else {
            false
        };
        let sealed_reclaim = control::reclaim::require_intent_in(tr, intent, context).await?;
        if !control::receipt_placement_matches(tr, &stub).await? {
            return Ok(PublishOutcome::PlacementMismatch);
        }
        if let Some(barcode) = &intent.barcode_constraint {
            let placement = control::verified_placement(tr, intent.volume_id).await?;
            if !placement.is_some_and(|placement| placement.barcode == *barcode) {
                return Ok(PublishOutcome::PlacementMismatch);
            }
        }
        let key = reservation_key(intent);
        let existing = tr.get(&key, false).await?;
        let pending_parents = if existing.is_none()
            && let Some(plan) = s3_upload::parents::for_receipt(tr, &stub).await?
        {
            if plan.parent_path().as_bytes() != intent.parent_path {
                return Ok(PublishOutcome::MissingParent);
            }
            let Some(version) = plan.validated_base_version(tr, intent.namespace).await? else {
                return Ok(PublishOutcome::MissingParent);
            };
            Some((plan, version))
        } else {
            None
        };
        if pending_parents.is_none() && !parent_matches_at(tr, intent).await? {
            return Ok(PublishOutcome::MissingParent);
        }
        let Some(current) = active_volume::request_current_index(tr, &stub).await? else {
            return Ok(PublishOutcome::VolumeNotReady);
        };
        if intent.volume_generation <= current.generation {
            return Ok(PublishOutcome::GenerationConflict);
        }
        if current.generation.checked_add(1) != Some(intent.volume_generation) {
            return Ok(PublishOutcome::VolumeNotReady);
        }
        if active_volume::recovery_active(tr, intent.volume_id).await? {
            return Ok(PublishOutcome::VolumeNotReady);
        }
        if tr
            .get(&active_batch::claim_key(&stub), false)
            .await?
            .is_some()
        {
            return Ok(PublishOutcome::BatchClaimed);
        }
        // Paged shared members have no per-member BodyAppendAdmission:
        // their verified paged reservation owns the append baseline. Like
        // typed deferred bodies, they may proceed with the exact current IP
        // debt. Other protocols still require both index partitions settled.
        if !body.is_some_and(BodyAppendAdmission::is_deferred)
            && active_volume::deferred_ip_debt_at(tr, intent.volume_id)
                .await?
                .is_some_and(|debt| group != GroupVerification::PagedShared || debt != current)
        {
            return Ok(PublishOutcome::VolumeNotReady);
        }
        if group == GroupVerification::Unverified {
            body_admission::require_available(tr, intent, body, existing.is_some()).await?;
        }
        if let Some(body) = body {
            body.require_current(tr, intent, current).await?;
            if body.is_deferred() {
                control::node_attempts::require_no_node_pending_at(tr, intent.volume_id).await?;
                let pool = intent
                    .pool_id
                    .ok_or(CatalogError::Invalid("延迟索引缺少原物理池"))?;
                #[cfg(feature = "fdb")]
                let replica = control::replicated_pools::archive::authorize_deferred_member(
                    tr, intent, false,
                )
                .await?;
                #[cfg(not(feature = "fdb"))]
                let replica = false;
                if body.is_paged_visibility()
                    && (replica || pending_parents.is_some() || sealed_reclaim.is_some())
                {
                    return Err(CatalogError::Invalid(
                        "分页正文须为现有父目录下的独立新文件",
                    ));
                }
                if replica {
                    control::tape_import::require_pool_readable(tr, intent.namespace, pool).await?;
                    control::fs_node_tasks::require_pool_mutation_barriers_in(
                        tr,
                        intent.namespace,
                        pool,
                        true,
                    )
                    .await?;
                    control::reclaim::require_pool_write_at(tr, intent.namespace, pool).await?;
                } else {
                    control::fs_node_tasks::require_pool_writable_in(
                        tr,
                        intent.namespace,
                        pool,
                        true,
                    )
                    .await?;
                }
                if sealed_reclaim.is_some()
                    || tr
                        .get(
                            &active_batch::batch_key(intent.volume_id, intent.volume_generation),
                            false,
                        )
                        .await?
                        .is_some()
                    || tr
                        .get(
                            &active_batch::prepared_batch_key(
                                intent.volume_id,
                                intent.volume_generation,
                            ),
                            false,
                        )
                        .await?
                        .is_some()
                {
                    return Err(CatalogError::Invalid(
                        "延迟索引仅允许独立原文件且卷无活动批次",
                    ));
                }
            }

            if existing.is_none() && group == GroupVerification::Unverified {
                #[cfg(feature = "fdb")]
                let available = if body.is_grouped() {
                    body_admission::group_reservations_match(tr, intent).await?
                } else {
                    volume_reservations_empty(tr, intent.volume_id, intent.volume_generation)
                        .await?
                };
                #[cfg(not(feature = "fdb"))]
                let available =
                    volume_reservations_empty(tr, intent.volume_id, intent.volume_generation)
                        .await?;
                if !available {
                    return Ok(PublishOutcome::BatchClaimed);
                }
            }
        }
        if let Some(existing) = existing {
            if retryable {
                return Err(CatalogError::Corrupt("未发令上传原请求与当前预约冲突"));
            }
            let (saved, permit) = decode(
                &existing,
                intent.namespace,
                intent.request_epoch,
                intent.operation_id,
            )?;
            if sealed_reclaim.is_some_and(|original| original != permit) {
                return Err(CatalogError::Corrupt("回收子请求的 Q 准入名额改变"));
            }
            if !same_attempt(&saved, &intent) {
                return Ok(PublishOutcome::OperationConflict);
            }
            if !claims_match(tr, intent).await? {
                return Err(CatalogError::Corrupt("活动写前预约目标占用缺失"));
            }
            if tr.get(&volume_key(intent), false).await?.as_deref()
                != Some(intent.namespace.as_bytes())
            {
                return Err(CatalogError::Corrupt("活动写前预约卷倒排缺失"));
            }
            return Ok(PublishOutcome::Registered);
        }
        volume_write_binding::require_execution_at(
            tr,
            intent.namespace,
            intent.volume_id,
            intent.owner_epoch,
        )
        .await?;
        // Reclaim children settle an already admitted operation. New
        // client reservations must be fenced in this transaction.
        if sealed_reclaim.is_none() {
            let pool = intent
                .pool_id
                .ok_or(CatalogError::Invalid("业务请求缺少池"))?;
            control::logical_libraries::require_business_pool_at(
                tr,
                intent.namespace,
                &intent.library_serial,
                pool,
            )
            .await?;
        }
        if tr.get(&requests::intent_key(&stub), false).await?.is_some() {
            return Ok(PublishOutcome::OperationConflict);
        }
        let target_matches = if pending_parents.is_some() {
            active_batch::file_matches_baseline(tr, &stub).await?
        } else {
            active_batch::target_matches_baseline(tr, &stub).await?
        };
        if !target_matches {
            return Ok(PublishOutcome::VersionConflict);
        }
        for claim in [path_key(intent), file_key(intent)] {
            if tr.get(&claim, false).await?.is_some() {
                return Ok(PublishOutcome::NameConflict);
            }
        }
        for claim in [
            active_batch::path_claim_key_for(intent.namespace, intent.parent, &intent.name),
            active_batch::file_claim_key_for(intent.namespace, intent.file_id),
        ] {
            if tr.get(&claim, false).await?.is_some() {
                return Ok(PublishOutcome::BatchClaimed);
            }
        }
        let debit = volume_write_binding::plan_space_debit(tr, intent).await?;
        let archive_permit = if sealed_reclaim.is_none() {
            control::replicated_pools::archive::take_permit(tr, intent).await?
        } else {
            None
        };
        if intent.request_epoch != w.accepting
            && sealed_reclaim.is_none()
            && archive_permit.is_none()
        {
            return Ok(PublishOutcome::RequestEpochClosed);
        }
        let permit = match sealed_reclaim.or(archive_permit) {
            Some(permit) => permit,
            None => {
                let Some(permit) = maintenance::reserve_identity(
                    tr,
                    intent.namespace,
                    intent.request_epoch,
                    intent.operation_id,
                )
                .await?
                else {
                    return Ok(PublishOutcome::AdmissionLimited);
                };
                permit
            }
        };
        let version = if let Some((plan, base_version)) = pending_parents {
            let claim = plan.claim(intent.namespace)?;
            if tr.get(&claim, false).await?.is_some() {
                return Err(CatalogError::PoolBusy);
            }
            plan.pin_base_version(tr, intent.namespace, base_version)?;
            tr.set(&claim, &claim_value(intent));
            3
        } else {
            2
        };
        if let Some(debit) = debit {
            debit.apply(tr);
        }
        tr.set(&key, &encode_version(&intent, permit, version));
        if retryable {
            tr.clear(&operation_key);
        }
        if let Some(body) = body {
            body_admission::store(tr, body);
        }
        tr.set(&volume_key(intent), intent.namespace.as_bytes());
        for claim in [path_key(intent), file_key(intent)] {
            tr.set(&claim, &claim_value(intent));
        }
        Ok(PublishOutcome::Registered)
    }

    /// Upgrade a logical reservation after LTFS has appended data and supplied
    /// its exact fileuid and attributes. The reservation's permit is reused.
    pub async fn complete_active_file(&self, receipt: &CommitReceipt) -> Result<PublishOutcome> {
        self.complete_active_file_with_digests(receipt, &[]).await
    }

    pub(crate) async fn complete_active_file_with_digests(
        &self,
        receipt: &CommitReceipt,
        digests: &[[u8; 32]],
    ) -> Result<PublishOutcome> {
        self.complete_active_file_in(
            receipt,
            control::reclaim::ReclaimProtocolContext::Single,
            digests,
            None,
        )
        .await
    }

    pub(crate) async fn complete_active_body_file(
        &self,
        proof: VerifiedBodyAppend<'_>,
        digests: &[[u8; 32]],
    ) -> Result<PublishOutcome> {
        let (admission, receipt) = proof.parts();
        if admission.is_deferred() {
            return Err(CatalogError::Invalid("延迟索引正文不能升级为普通 S4 收据"));
        }
        self.complete_active_file_in(
            receipt,
            control::reclaim::ReclaimProtocolContext::Single,
            digests,
            Some(admission),
        )
        .await
    }

    pub(crate) async fn complete_reclaim_group_file(
        &self,
        receipt: &CommitReceipt,
        scope: &ReclaimGroupExecution,
    ) -> Result<PublishOutcome> {
        self.complete_active_file_in(
            receipt,
            control::reclaim::ReclaimProtocolContext::Group(scope),
            &[],
            None,
        )
        .await
    }

    async fn complete_active_file_in(
        &self,
        receipt: &CommitReceipt,
        context: control::reclaim::ReclaimProtocolContext<'_>,
        digests: &[[u8; 32]],
        body: Option<&BodyAppendAdmission>,
    ) -> Result<PublishOutcome> {
        validate_receipt(receipt)?;
        let receipt = receipt.clone();
        self.db
            .run(|tr, _| {
                let receipt = receipt.clone();
                async move {
                    requests::retry_result(
                        async {
                            if !volume_write_binding::require_volume_owner(
                                &tr,
                                receipt.namespace,
                                &receipt.library_serial,
                                receipt.owner_epoch,
                                receipt.volume_id,
                            )
                            .await?
                            {
                                return Ok(PublishOutcome::StaleOwner);
                            }
                            control::reclaim::require_receipt_in(&tr, &receipt, context).await?;
                            if tr
                                .get(
                                    &op_key(
                                        receipt.namespace,
                                        receipt.request_epoch,
                                        receipt.operation_id,
                                    ),
                                    false,
                                )
                                .await?
                                .is_some()
                            {
                                return Ok(PublishOutcome::OperationConflict);
                            }
                            let Some((intent, permit)) = matching_at(&tr, &receipt).await? else {
                                return Ok(PublishOutcome::RequestNotRegistered);
                            };
                            if !claims_match(&tr, &intent).await? {
                                return Err(CatalogError::Corrupt("活动写前预约目标占用缺失"));
                            }
                            let Some(current) =
                                active_volume::request_current_index(&tr, &receipt).await?
                            else {
                                return Ok(PublishOutcome::VolumeNotReady);
                            };
                            if current.generation.checked_add(1) != Some(receipt.volume_generation)
                            {
                                return Ok(PublishOutcome::GenerationConflict);
                            }
                            body_admission::require_available(&tr, &intent, body, true).await?;
                            if let Some(body) = body {
                                body.require_current(&tr, &intent, current).await?;
                            }
                            if active_volume::recovery_active(&tr, receipt.volume_id).await? {
                                return Ok(PublishOutcome::VolumeNotReady);
                            }
                            if tr
                                .get(&active_batch::claim_key(&receipt), false)
                                .await?
                                .is_some()
                            {
                                return Ok(PublishOutcome::BatchClaimed);
                            }
                            let key = requests::intent_key(&receipt);
                            let reverse_key = upgraded_key(&intent);
                            let version = if s3_upload::parents::for_receipt(&tr, &receipt)
                                .await?
                                .is_some()
                            {
                                3
                            } else {
                                2
                            };
                            let reverse_value = encode_version(&intent, permit, version);
                            let existing = tr.get(&key, false).await?;
                            if let Some(old) = &existing {
                                if tr.get(&reverse_key, false).await?.as_deref()
                                    != Some(reverse_value.as_slice())
                                {
                                    return Err(CatalogError::Corrupt("活动升级收据卷倒排缺失"));
                                }
                                if requests::matching_permit(old, &receipt)? != Some(permit) {
                                    return Ok(PublishOutcome::OperationConflict);
                                }
                            }
                            if !digests.is_empty() {
                                body_layouts::store_upload_digests_at(&tr, &receipt, digests)
                                    .await?;
                            }
                            if existing.is_none() {
                                tr.set(&key, &requests::encode_intent(&receipt, permit));
                                tr.set(&reverse_key, &reverse_value);
                            }
                            Ok(PublishOutcome::Registered)
                        }
                        .await,
                    )
                }
            })
            .await?
    }

    /// Caller must prove no S4 commit and fence all media I/O before cancelling.
    pub async fn cancel_active_file_reservation(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<PublishOutcome> {
        self.cancel_active_reservation_inner(intent, false).await
    }

    /// Only after the fenced media has been proven to contain no S4 file
    /// generation. This also clears an upgraded I receipt left before sealing.
    pub async fn cancel_recovering_active_file(
        &self,
        intent: &ActiveFileIntent,
    ) -> Result<PublishOutcome> {
        self.cancel_active_reservation_inner(intent, true).await
    }

    async fn cancel_active_reservation_inner(
        &self,
        intent: &ActiveFileIntent,
        recovery: bool,
    ) -> Result<PublishOutcome> {
        validate_active_file_intent(intent)?;
        let intent = intent.clone();
        self.db
            .run(|tr, _| {
                let intent = intent.clone();
                async move {
                    requests::retry_result(
                        async {
                            if !volume_write_binding::require_volume_owner(
                                &tr,
                                intent.namespace,
                                &intent.library_serial,
                                intent.owner_epoch,
                                intent.volume_id,
                            )
                            .await?
                            {
                                return Ok(PublishOutcome::StaleOwner);
                            }
                            require_no_deferred_at(&tr, intent.namespace, intent.volume_id).await?;
                            let key = reservation_key(&intent);
                            let reserved = tr.get(&key, false).await?;
                            let upgraded_original = if recovery {
                                tr.get(&upgraded_key(&intent), false).await?
                            } else {
                                None
                            };
                            let Some(bytes) = reserved.as_deref().or(upgraded_original.as_deref())
                            else {
                                return if let Some(terminal) = tr
                                    .get(
                                        &op_key(
                                            intent.namespace,
                                            intent.request_epoch,
                                            intent.operation_id,
                                        ),
                                        false,
                                    )
                                    .await?
                                {
                                    requests::terminal_result(
                                        &terminal,
                                        &cancellation_fingerprint(&intent),
                                    )
                                } else {
                                    if recovery
                                        && volume_write_binding::is_drive_epoch(intent.owner_epoch)
                                        && control::replicated_pools::archive::recovered_member_at(
                                            &tr,
                                            &intent.request(),
                                        )
                                        .await?
                                    {
                                        Ok(PublishOutcome::AttemptDiscarded)
                                    } else {
                                        Ok(PublishOutcome::RequestNotRegistered)
                                    }
                                };
                            };
                            let (saved, permit) = decode(
                                bytes,
                                intent.namespace,
                                intent.request_epoch,
                                intent.operation_id,
                            )?;
                            if upgraded_original
                                .as_deref()
                                .is_some_and(|original| original != bytes)
                            {
                                return Err(CatalogError::Corrupt("升级倒排与原预约不一致"));
                            }
                            if !same_attempt(&saved, &intent) {
                                return Ok(PublishOutcome::OperationConflict);
                            }
                            if tr
                                .get(
                                    &op_key(
                                        intent.namespace,
                                        intent.request_epoch,
                                        intent.operation_id,
                                    ),
                                    false,
                                )
                                .await?
                                .is_some()
                            {
                                return Err(CatalogError::Corrupt("写前预约与请求终态同时存在"));
                            }
                            let stub = receipt_stub(&intent);
                            if tr
                                .get(&active_batch::claim_key(&stub), false)
                                .await?
                                .is_some()
                            {
                                return Ok(PublishOutcome::BatchClaimed);
                            }
                            if recovery
                                && (!active_volume::recovery_active(&tr, intent.volume_id).await?
                                    || tr
                                        .get(
                                            &active_batch::batch_key(
                                                intent.volume_id,
                                                intent.volume_generation,
                                            ),
                                            false,
                                        )
                                        .await?
                                        .is_some())
                            {
                                return Ok(PublishOutcome::BatchClaimed);
                            }
                            let upgraded = tr.get(&requests::intent_key(&stub), false).await?;
                            if let Some(bytes) = upgraded.as_deref() {
                                if !recovery {
                                    return Ok(PublishOutcome::BatchClaimed);
                                }
                                if upgraded_original.is_none() {
                                    return Err(CatalogError::Corrupt("升级 I 收据缺少卷倒排"));
                                }
                                let receipt = requests::decode_intent(
                                    bytes,
                                    intent.namespace,
                                    intent.request_epoch,
                                    intent.operation_id,
                                )?;
                                if !matches_receipt(&saved, &receipt)
                                    || requests::matching_permit(bytes, &receipt)? != Some(permit)
                                {
                                    return Err(CatalogError::Corrupt("活动收尾收据与预约不一致"));
                                }
                            } else if upgraded_original.is_some() {
                                return Err(CatalogError::Corrupt("升级卷倒排缺少 I 收据"));
                            }
                            let Some(current) =
                                active_volume::request_current_index(&tr, &stub).await?
                            else {
                                return Ok(PublishOutcome::VolumeNotReady);
                            };
                            if current.generation >= intent.volume_generation {
                                return Ok(PublishOutcome::GenerationConflict);
                            }
                            if reserved.is_some() {
                                if !claims_match(&tr, &intent).await? {
                                    return Err(CatalogError::Corrupt("活动写前预约目标占用缺失"));
                                }
                                if tr.get(&volume_key(&intent), false).await?.as_deref()
                                    != Some(intent.namespace.as_bytes())
                                {
                                    return Err(CatalogError::Corrupt("活动写前预约卷倒排缺失"));
                                }
                            }
                            let retry_archive = recovery
                                && volume_write_binding::is_drive_epoch(intent.owner_epoch)
                                && control::replicated_pools::archive::restore_permit(
                                    &tr,
                                    &intent.request(),
                                    permit,
                                )
                                .await?;
                            if !retry_archive {
                                let release =
                                    maintenance::release(&tr, intent.namespace, permit).await?;
                                release.apply(&tr);
                                tr.set(
                                    &op_key(
                                        intent.namespace,
                                        intent.request_epoch,
                                        intent.operation_id,
                                    ),
                                    &requests::terminal_value(
                                        &cancellation_fingerprint(&intent),
                                        None,
                                    ),
                                );
                            }
                            if upgraded.is_some() {
                                tr.clear(&requests::intent_key(&stub));
                                tr.clear(&upgraded_key(&intent));
                            }
                            if s3_upload::parents::release_claim(&tr, &stub).await? {
                                s3_upload::parents::forget_plan(&tr, &stub);
                            }
                            if reserved.is_some() {
                                clear(&tr, &intent);
                            }
                            Ok(if retry_archive {
                                PublishOutcome::AttemptDiscarded
                            } else {
                                PublishOutcome::RequestCancelled
                            })
                        }
                        .await,
                    )
                }
            })
            .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_record_binds_logical_identity_and_detects_corruption() {
        let intent = ActiveFileIntent {
            barcode_constraint: None,
            namespace: Uuid::new_v4(),
            parent: Uuid::nil(),
            parent_path: b"/".to_vec(),
            name: b"name".to_vec(),
            file_id: Uuid::new_v4(),
            expected_version: None,
            operation_id: Uuid::new_v4(),
            request_epoch: 4,
            library_serial: "TS4300-SERIAL".into(),
            pool_id: Some(Uuid::new_v4()),
            owner_epoch: 6,
            volume_id: Uuid::new_v4(),
            volume_generation: 3,
            volume_scan_id: Uuid::new_v4(),
            expected_size: 123,
            expected_digest: ContentDigest::Sha256([9; 32]),
        };
        let record = encode(&intent, 7);
        assert_eq!(
            decode(
                &record,
                intent.namespace,
                intent.request_epoch,
                intent.operation_id
            )
            .unwrap(),
            (intent.clone(), 7)
        );
        let mut damaged = record.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(
            decode(
                &damaged,
                intent.namespace,
                intent.request_epoch,
                intent.operation_id
            )
            .is_err()
        );
        assert!(
            decode(
                &record,
                intent.namespace,
                intent.request_epoch,
                Uuid::new_v4()
            )
            .is_err()
        );
        let mut takeover = intent.clone();
        takeover.owner_epoch += 1;
        assert!(same_attempt(&intent, &takeover));
        assert_eq!(
            cancellation_fingerprint(&intent),
            cancellation_fingerprint(&takeover)
        );
        assert_ne!(
            cancellation_fingerprint(&intent).to_vec(),
            receipt_fingerprint(&receipt_stub(&intent))
        );
        let mut moved = intent.clone();
        moved.parent_path = b"/moved".to_vec();
        assert_ne!(
            cancellation_fingerprint(&intent),
            cancellation_fingerprint(&moved)
        );
        moved.parent_path = vec![b'/', 0xff];
        assert!(validate_active_file_intent(&moved).is_err());
        takeover.volume_generation += 1;
        assert!(!same_attempt(&intent, &takeover));
    }
}

#[cfg(test)]
pub(crate) use body_admission::{Segment, SegmentedUpload};
