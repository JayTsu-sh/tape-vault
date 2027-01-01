//! Experimental durable-body record for ADR 0009. It is deliberately
//! unavailable to the ordinary S4 publication path until recovery and
//! deferred directory publication are implemented together.
use super::*;

mod checkpoint;
pub(super) use checkpoint::original_checkpoint_exists_at;
pub(in crate::managed_catalog::reservation::body_admission) use checkpoint::require_shared_retired_at;
pub(in crate::managed_catalog) use checkpoint::shared_ip_catchup_description_at;
pub(in crate::managed_catalog::reservation::body_admission) mod debt;
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) use debt::directory_overlay;
mod range_resume;
pub(in crate::managed_catalog) use range_resume::expired_range_record_keys_at;
mod segment_proof;
pub(crate) use checkpoint::{
    RecordedDeferredCheckpoint, SealedDeferredCheckpoint, SettledDeferredCheckpoint,
};
pub(in crate::managed_catalog) use checkpoint::{
    deferred_maintenance_retains_ip_at, require_deferred_ip_catchup_at,
    require_deferred_maintenance_history_at, require_history_plan_at,
};
pub(super) use debt::MixedOrdinary;
pub(super) use debt::frontier::encode_mixed_live;
pub(in crate::managed_catalog) use debt::frontier::paged as paged_frontier;
pub(super) use debt::frontier::{mixed_live_leader, mixed_live_shared_proof};
pub(in crate::managed_catalog) use debt::occupied_file_count_at;
pub(crate) use debt::{
    DeferredBodyRecovery, DeferredManifestFormat, PreparedDeferredMember, PublishedDeferredGroup,
};
pub(super) use debt::{group_manifest_exists, member_evidence_exists, require_frontier_append_at};
pub(crate) use range_resume::{MAX_RANGE_PARTS, OriginalRangePart, RangeResumeTarget};
const SUBTYPE: u8 = 11;
const DOMAIN: &[u8] = b"tape-rs/durable-body-proof/1";

struct DurableBodyEvidence {
    admission: BodyAppendAdmission,
    receipt: CommitReceipt,
}

impl DurableBodyEvidence {
    fn confirm(
        written: VerifiedBodyAppend<'_>,
        volume: &mut LtfsVolume<'_>,
    ) -> crate::error::Result<Self> {
        use crate::error::TapeError;
        let (admission, receipt) = written.parts();
        let verified = (|| {
            if !admission
                .original
                .expected_size
                .is_multiple_of(u64::from(admission.block_size))
            {
                return Err(TapeError::Refused {
                    reason: "实验正文屏障仅接受完整固定记录".into(),
                });
            }
            let path = admission
                .original
                .ltfs_path()
                .map_err(|error| TapeError::Catalog(error.to_string()))?;
            admission.require_written(volume, &path, receipt)?;
            Ok(())
        })();
        if let Err(error) = verified {
            volume.freeze_original_body_confirmation(&error);
            return Err(error);
        }
        volume.persist_original_body_append(admission.reservation, admission.end_block)?;
        Ok(Self {
            admission: admission.clone(),
            receipt: receipt.clone(),
        })
    }

    fn key(&self) -> Vec<u8> {
        key_for(&self.admission.original)
    }

    fn encode(&self) -> Vec<u8> {
        let original = self.admission.encode();
        let receipt = requests::encode_intent(&self.receipt, 0);
        let mut payload = vec![1];
        payload.extend_from_slice(&(original.len() as u32).to_be_bytes());
        payload.extend_from_slice(&original);
        payload.extend_from_slice(&receipt);
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(self.key());
        hash.update(&payload);
        let mut value = hash.finalize().to_vec();
        value.extend_from_slice(&payload);
        value
    }

    fn decode(intent: &ActiveFileIntent, raw: &[u8]) -> Result<Self> {
        let evidence = Self::decode_for_key(
            intent.namespace,
            intent.volume_id,
            intent.request_epoch,
            intent.operation_id,
            raw,
        )?;
        if evidence.admission.original != *intent {
            return Err(CatalogError::Corrupt("正文持久化证明原预约不同"));
        }
        Ok(evidence)
    }

    fn decode_for_key(
        namespace: Uuid,
        volume: Uuid,
        request_epoch: u64,
        operation: Uuid,
        raw: &[u8],
    ) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("正文持久化证明记录无效");
        if !(37 + 33..=37 + 169 + 8192 + 32 + 8192).contains(&raw.len()) || raw[32] != 1 {
            return Err(corrupt());
        }
        let len = u32::from_be_bytes(raw[33..37].try_into().expect("validated header")) as usize;
        let end = 37usize
            .checked_add(len)
            .filter(|end| *end < raw.len())
            .ok_or_else(corrupt)?;
        let admission =
            BodyAppendAdmission::decode(&raw[37..end], namespace, request_epoch, operation)?;
        let receipt = requests::decode_intent(&raw[end..], namespace, request_epoch, operation)?;
        let intent = &admission.original;
        if intent.volume_id != volume
            || !matches_receipt(intent, &receipt)
            || receipt.owner_epoch != intent.owner_epoch
            || (!admission.is_deferred()
                && !intent
                    .expected_size
                    .is_multiple_of(u64::from(admission.block_size)))
        {
            return Err(corrupt());
        }
        let evidence = Self { admission, receipt };
        if evidence.encode() != raw {
            return Err(corrupt());
        }
        Ok(evidence)
    }

    // Internal immutable insertion after the caller has checked the actual
    // current owner, original reservation and exact original admission row.
    async fn store_immutable_at(&self, tr: &Transaction) -> Result<bool> {
        let key = self.key();
        let raw = self.encode();
        Self::decode(&self.admission.original, &raw)?;
        if let Some(saved) = tr.get(&key, false).await? {
            Self::decode(&self.admission.original, &saved)?;
            if saved.as_ref() != raw {
                return Err(CatalogError::Corrupt("原正文持久化证明不可替换"));
            }
            return Ok(false);
        }
        tr.set(&key, &raw);
        Ok(true)
    }

    async fn require_pending_registration_at(
        &self,
        tr: &Transaction,
        expected_terminal: Option<&[u8]>,
    ) -> Result<ActiveIndexIdentity> {
        let receipt = &self.receipt;
        let (intent, _) = matching_at(tr, receipt)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if intent != self.admission.original || !claims_match(tr, &intent).await? {
            return Err(CatalogError::Corrupt("正文持久化证明原预约或目标占用不符"));
        }
        if tr.get(&volume_key(&intent), false).await?.as_deref()
            != Some(intent.namespace.as_bytes())
        {
            return Err(CatalogError::Corrupt("正文持久化证明原预约卷倒排缺失"));
        }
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
            .as_deref()
            != expected_terminal
            || tr
                .get(&requests::intent_key(receipt), false)
                .await?
                .is_some()
            || tr.get(&upgraded_key(&intent), false).await?.is_some()
            || tr
                .get(&active_batch::claim_key(receipt), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::Invalid(
                "正文持久化证明原尝试已经进入其他发布状态",
            ));
        }
        let current = active_volume::request_current_index(tr, &self.receipt)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if active_volume::recovery_active(tr, self.receipt.volume_id).await? {
            return Err(CatalogError::Incomplete);
        }
        require_available(tr, &self.admission.original, Some(&self.admission), true).await?;
        if current != self.admission.index {
            return Err(CatalogError::Invalid("延迟正文原物理基线不同"));
        }
        Ok(current)
    }

    async fn require_registration_at(&self, tr: &Transaction) -> Result<()> {
        let current = self.require_pending_registration_at(tr, None).await?;
        self.admission
            .require_current(tr, &self.admission.original, current)
            .await
    }

    async fn require_recovered_registration_at(
        &self,
        tr: &Transaction,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        self.require_recovered_registration_with_terminal_at(
            tr,
            route,
            writer_epoch,
            reservation,
            None,
        )
        .await
    }

    async fn require_recovered_registration_with_terminal_at(
        &self,
        tr: &Transaction,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: crate::scsi::reservation::ReservationKey,
        expected_terminal: Option<&[u8]>,
    ) -> Result<()> {
        self.require_pending_registration_at(tr, expected_terminal)
            .await?;
        let intent = &self.admission.original;
        let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
            tr,
            &intent.library_serial,
            route,
            writer_epoch,
            intent.volume_id,
            reservation,
        )
        .await?;
        if ns != intent.namespace || !self.admission.is_deferred() {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    async fn store_at(&self, tr: &Transaction) -> Result<bool> {
        self.require_registration_at(tr).await?;
        self.store_immutable_at(tr).await
    }
}

pub(super) fn key_for(intent: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(intent, SUBTYPE)
}

fn record_key_for(intent: &ActiveFileIntent, subtype: u8) -> Vec<u8> {
    record_key_for_identity(
        intent.namespace,
        intent.volume_id,
        intent.request_epoch,
        intent.operation_id,
        subtype,
    )
}

fn record_key_for_identity(
    namespace: Uuid,
    volume: Uuid,
    request_epoch: u64,
    operation: Uuid,
    subtype: u8,
) -> Vec<u8> {
    let mut key = key(BODY_LAYOUT_KIND);
    key.extend_from_slice(namespace.as_bytes());
    key.push(subtype);
    key.extend_from_slice(volume.as_bytes());
    key.extend_from_slice(&request_epoch.to_be_bytes());
    key.extend_from_slice(operation.as_bytes());
    key
}

/// Stable source for a deferred copy, reconstructed from the original
/// immutable proof and exact bound directory record. The physical source is
/// the verified pre-append index baseline; the file did not come from it.
#[derive(Clone, Debug)]
pub(in crate::managed_catalog) struct DeferredBodySource {
    pub(in crate::managed_catalog) shared_deferred: bool,
    pub(in crate::managed_catalog) receipt: CommitReceipt,
    /// The original receipt stays immutable when a node publication inherits its body.
    pub(in crate::managed_catalog) inherited_copy: Option<(Uuid, u64)>,
    pub(in crate::managed_catalog) baseline: ActiveIndexIdentity,
    pub(in crate::managed_catalog) path: String,
    pub(in crate::managed_catalog) block_size: u32,
    pub(in crate::managed_catalog) partition: char,
    pub(in crate::managed_catalog) extents: Vec<Extent>,
    pub(in crate::managed_catalog) proof: [u8; 32],
    pub(in crate::managed_catalog) digest_pages: Vec<[u8; 32]>,
}

impl DeferredBodySource {
    fn from_evidence(evidence: &DurableBodyEvidence, debt: &debt::IndexDebt) -> Result<Self> {
        let admission = &evidence.admission;
        Ok(Self {
            shared_deferred: false,
            receipt: evidence.receipt.clone(),
            inherited_copy: None,
            baseline: admission.index,
            path: admission.original.ltfs_path()?,
            block_size: admission.block_size,
            partition: admission.partition,
            extents: debt.file.extents.clone(),
            digest_pages: debt.digest_pages.clone(),
            proof: Sha256::new()
                .chain_update(b"tape-rs/deferred-body-source/1")
                .chain_update(evidence.encode())
                .chain_update(debt.encode(evidence)?)
                .finalize()
                .into(),
        })
    }

    pub(in crate::managed_catalog) fn origin(&self) -> CopyOrigin {
        CopyOrigin::DeferredBody {
            request_epoch: self.receipt.request_epoch,
            operation: self.receipt.operation_id,
            proof: self.proof,
        }
    }

    pub(in crate::managed_catalog) fn copy(&self) -> Result<PhysicalCopy> {
        let receipt = &self.receipt;
        let copy = PhysicalCopy {
            version: receipt
                .expected_version
                .unwrap_or(0)
                .checked_add(1)
                .ok_or(CatalogError::Invalid("延迟正文文件版本溢出"))?,
            origin: self.origin(),
            volume_id: receipt.volume_id,
            volume_generation: 0,
            volume_scan_id: receipt.volume_scan_id,
            ltfs_file_uid: receipt.ltfs_file_uid,
            size: receipt.size,
            content_digest: receipt.content_digest,
            media: None,
        };
        copy_records::encode_physical_copy(&copy)?;
        Ok(copy)
    }

    /// Reclaim needs a settled physical generation even though the immutable
    /// logical copy always carries generation zero. A live publication or
    /// an unrelated later volume head cannot substitute for this checkpoint.
    pub(in crate::managed_catalog) async fn require_reclaim_checkpoint_at(
        &self,
        tr: &Transaction,
    ) -> Result<u64> {
        let receipt = &self.receipt;
        require_no_deferred_body_at(tr, receipt.namespace, receipt.volume_id).await?;
        let (kind, index) = active_volume::history_at(
            tr,
            &receipt.library_serial,
            receipt.volume_id,
            receipt.volume_generation,
        )
        .await?;
        if !matches!(kind, active_volume::IndexKind::DeferredCheckpoint(_))
            || self.baseline.generation.checked_add(1) != Some(index.generation)
        {
            return Err(CatalogError::Corrupt("延迟正文回收检查点与原基线不同"));
        }
        // Shared source resolution already authenticates the settled group.
        // For an ordinary body require the original member in the saved plan.
        if !self.shared_deferred {
            let key = record_key_for_identity(
                receipt.namespace,
                receipt.volume_id,
                receipt.request_epoch,
                receipt.operation_id,
                SUBTYPE,
            );
            let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
            let proof = DurableBodyEvidence::decode_for_key(
                receipt.namespace,
                receipt.volume_id,
                receipt.request_epoch,
                receipt.operation_id,
                &raw,
            )?;
            Box::pin(confirmed_deferred_receipt_at(
                tr,
                &proof.admission.original.request(),
                receipt,
            ))
            .await?;
        }
        Ok(index.generation)
    }

    fn publication_key(&self) -> Vec<u8> {
        Self::publication_key_for(&self.receipt)
    }

    fn publication_key_for(receipt: &CommitReceipt) -> Vec<u8> {
        record_key_for_identity(
            receipt.namespace,
            receipt.volume_id,
            receipt.request_epoch,
            receipt.operation_id,
            14,
        )
    }

    /// The 73-byte terminal receipt fingerprint does not cover the kind byte.
    /// The permanent publication record survives settlement and renames.
    pub(in crate::managed_catalog) async fn require_ordinary_receipt_at(
        tr: &Transaction,
        receipt: &CommitReceipt,
    ) -> Result<()> {
        if tr
            .get(&Self::publication_key_for(receipt), false)
            .await?
            .is_some()
        {
            return Err(CatalogError::Corrupt("普通上传终态与延迟正文发布记录冲突"));
        }
        Ok(())
    }

    fn publication_value(&self) -> Result<Vec<u8>> {
        let mut value = b"DP1".to_vec();
        value.extend_from_slice(self.receipt.file_id.as_bytes());
        value.extend_from_slice(self.receipt.copy_id.as_bytes());
        value.extend_from_slice(&receipt_fingerprint(&self.receipt));
        value.extend_from_slice(&copy_records::encode_physical_copy(&self.copy()?)?);
        Ok(value)
    }

    pub(in crate::managed_catalog) async fn require_publication_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        if tr.get(&self.publication_key(), false).await?.as_deref()
            != Some(self.publication_value()?.as_slice())
        {
            return Err(CatalogError::Corrupt("延迟正文副本缺少原发布记录"));
        }
        Ok(())
    }

    /// This permanent marker is installed only in the same transaction as
    /// the logical file head, immutable copy/layout and successful PUT receipt.
    /// It remains the source authority after request-window compaction.
    pub(in crate::managed_catalog) async fn register_publication_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        let key = self.publication_key();
        let value = self.publication_value()?;
        if let Some(saved) = tr.get(&key, false).await? {
            if saved.as_ref() != value {
                return Err(CatalogError::Corrupt("延迟正文原发布记录不可替换"));
            }
        } else {
            tr.set(&key, &value);
        }
        Ok(())
    }
}

/// A terminal deferred member may still have its index-settlement reservation.
/// Verify that the live reservation is now backed by the exact durable body,
/// published copy, immutable proof and complete authenticated digest pages.
pub(in crate::managed_catalog) async fn confirmed_deferred_member_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    receipt: &CommitReceipt,
    attempt: Option<&ActiveFileIntent>,
) -> Result<()> {
    let Some(group) = confirmed_group_at(tr, request, receipt, attempt).await? else {
        return Ok(());
    };
    let live_window = if attempt.is_some() {
        Some(requests::window(tr, receipt.namespace).await?)
    } else {
        None
    };
    for (proof, debt) in &group {
        let member = &proof.admission.original;
        if attempt.is_none()
            && (tr.get(&path_key(member), false).await?.is_some()
                || tr.get(&file_key(member), false).await?.is_some())
        {
            return Err(CatalogError::Corrupt("已结清副本组仍有目标占用"));
        }
        checkpoint::require_published_at(tr, proof, debt, receipt.namespace, live_window).await?;
    }
    Ok(())
}

/// While the original reservation still protects the group, require the
/// actual heads and layouts. After settlement the path may have changed,
/// so only the immutable publication and digest pages identify that version.
pub(in crate::managed_catalog) async fn confirmed_deferred_receipt_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    receipt: &CommitReceipt,
) -> Result<()> {
    if let Some(attempt) = active_file_attempt_at(tr, request).await? {
        return confirmed_deferred_member_at(tr, request, receipt, Some(&attempt)).await;
    }
    let Some(group) = confirmed_group_at(tr, request, receipt, None).await? else {
        return Ok(());
    };
    require_historical_publications_at(tr, &group).await
}

async fn require_historical_publications_at(
    tr: &Transaction,
    group: &[(DurableBodyEvidence, debt::IndexDebt)],
) -> Result<()> {
    for (proof, debt) in group {
        let source = DeferredBodySource::from_evidence(proof, debt)?;
        source.require_publication_at(tr).await?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let digests = body_layouts::load_deferred_digests_at(tr, &binding).await?;
        debt.require_digest_root(proof, &digests)?;
    }
    Ok(())
}

async fn confirmed_group_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    receipt: &CommitReceipt,
    attempt: Option<&ActiveFileIntent>,
) -> Result<Option<Vec<(DurableBodyEvidence, debt::IndexDebt)>>> {
    let key = record_key_for_identity(
        receipt.namespace,
        receipt.volume_id,
        receipt.request_epoch,
        receipt.operation_id,
        SUBTYPE,
    );
    let Some(raw) = tr.get(&key, false).await? else {
        if Box::pin(super::shared_records::confirmed_shared_receipt_at(
            tr, request, receipt, attempt,
        ))
        .await?
        {
            return Ok(None);
        }
        return Err(CatalogError::Incomplete);
    };
    let evidence = DurableBodyEvidence::decode_for_key(
        receipt.namespace,
        receipt.volume_id,
        receipt.request_epoch,
        receipt.operation_id,
        &raw,
    )?;
    let original = &evidence.admission.original;
    if evidence.receipt != *receipt
        || original.request() != *request
        || !evidence.admission.is_deferred()
    {
        return Err(CatalogError::Corrupt("原副本延迟正文证明或请求不同"));
    }
    let group = if let Some(attempt) = attempt {
        if original != attempt
            || !claims_match(tr, original).await?
            || tr.get(&volume_key(original), false).await?.as_deref()
                != Some(original.namespace.as_bytes())
        {
            return Err(CatalogError::Corrupt("原副本延迟正文预约不同"));
        }
        if evidence.admission.paged_visibility {
            // One complete, exact group proof at the transaction's fixed read version.
            // The typed descriptor also excludes shared/mixed original membership.
            let admitted = Box::pin(paged_frontier::live_group_at(tr, original)).await?;
            let leader = &admitted.first().ok_or(CatalogError::Incomplete)?.original;
            let group = debt::load_ordered_group(tr, leader)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            let expected = group
                .iter()
                .map(|(proof, _)| &proof.admission)
                .collect::<Vec<_>>();
            validate_ordered_group(&expected)?;
            if !admission_group_matches(&admitted, &expected) {
                return Err(CatalogError::Corrupt("分页原正文组预约成员不同"));
            }
            group
        } else if evidence.admission.is_grouped() {
            if live_receipt_has_mixed_group_at(tr, &evidence.admission).await? {
                if Box::pin(super::shared_records::confirmed_mixed_ordinary_receipt_at(
                    tr,
                    request,
                    receipt,
                    Some(attempt),
                ))
                .await?
                {
                    return Ok(None);
                }
                return Err(CatalogError::Corrupt("共享预约缺少原混合前沿"));
            }
            let admitted = deferred_group_rows(tr, original).await?;
            let leader = &admitted.first().ok_or(CatalogError::Incomplete)?.original;
            let group = debt::load_ordered_group(tr, leader)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            require_exact_group_at(
                tr,
                &group
                    .iter()
                    .map(|(proof, _)| &proof.admission)
                    .collect::<Vec<_>>(),
            )
            .await?;
            group
        } else {
            require_available(tr, original, Some(&evidence.admission), true).await?;
            debt::load_ordered_group(tr, original)
                .await?
                .ok_or(CatalogError::Incomplete)?
        }
    } else if evidence.admission.paged_visibility
        && let Some(group) = checkpoint::retired_original_typed_group_at(tr, original).await?
    {
        group
    } else {
        // Settlement atomically removes the live original Q and records the
        // corresponding exact DP history and immutable sealed plan.
        let index = active_volume::observed_copy_index_at(
            tr,
            &receipt.library_serial,
            receipt.volume_id,
            receipt.volume_generation,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
        let history = active_volume::deferred_checkpoint_history_at(tr, index)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if history.namespace != receipt.namespace || history.scan != receipt.volume_scan_id {
            return Err(CatalogError::Corrupt("原副本延迟检查点历史身份不同"));
        }
        let Some(raw_plan) = checkpoint::read_optional_history_plan_at(tr, &history).await? else {
            if Box::pin(super::shared_records::confirmed_historical_ordinary_at(
                tr, request, receipt, &history,
            ))
            .await?
            {
                return Ok(None);
            }
            return Err(CatalogError::Incomplete);
        };
        let group = Box::pin(original_checkpoint_members(tr, &history, &raw_plan)).await?;
        for (proof, _) in &group {
            let member = &proof.admission.original;
            if matching_at(tr, &proof.receipt).await?.is_some()
                || tr.get(&volume_key(member), false).await?.is_some()
            {
                return Err(CatalogError::Corrupt("已结清副本组仍有原预约"));
            }
        }
        group
    };
    if !group
        .iter()
        .any(|(member, _)| member.encode() == evidence.encode())
    {
        return Err(CatalogError::Corrupt("原副本延迟正文组缺少成员"));
    }
    Ok(Some(group))
}

// The same bounded immutable member proof binds retired receipts and the
// record size used by a DP-first read before the physical labels are seen.
async fn original_checkpoint_members(
    tr: &Transaction,
    history: &active_volume::DeferredCheckpointHistory,
    raw_plan: &[u8],
) -> Result<Vec<(DurableBodyEvidence, debt::IndexDebt)>> {
    let leader_key = record_key_for_identity(
        history.namespace,
        history.index.volume_uuid,
        history.request_epoch,
        history.operation,
        SUBTYPE,
    );
    let leader_raw = tr
        .get(&leader_key, false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let leader = DurableBodyEvidence::decode_for_key(
        history.namespace,
        history.index.volume_uuid,
        history.request_epoch,
        history.operation,
        &leader_raw,
    )?;
    let (group, _) = debt::checkpoint_common::load_at(tr, &leader.admission.original)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    checkpoint::require_history_group_at(tr, history, &group, raw_plan).await?;
    Ok(group)
}

// An existing settled proof is reusable only within one read-only FDB page.
// All members were checked at that transaction's fixed read version. Keep the
// exact original evidence, including its receipt, to avoid accepting another
// original group or an inherited copy on the strength of a cached identifier.
struct TypedHistoryReadScope {
    transaction: usize,
    verified: std::cell::RefCell<std::collections::BTreeSet<Vec<u8>>>,
}

tokio::task_local! {
    static TYPED_HISTORY_READ_SCOPE: TypedHistoryReadScope;
}

pub(in crate::managed_catalog) async fn with_typed_history_read_scope<'tx, T, F, Fut>(
    tr: &'tx mut Transaction,
    read: F,
) -> T
where
    F: FnOnce(&'tx Transaction) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let scope = TypedHistoryReadScope {
        transaction: std::ptr::from_ref(tr) as usize,
        verified: Default::default(),
    };
    TYPED_HISTORY_READ_SCOPE.scope(scope, read(tr)).await
}

async fn require_typed_history_source_at(
    tr: &Transaction,
    evidence: &DurableBodyEvidence,
) -> Result<()> {
    let transaction = std::ptr::from_ref(tr) as usize;
    if TYPED_HISTORY_READ_SCOPE
        .try_with(|scope| {
            scope.transaction == transaction && scope.verified.borrow().contains(&evidence.encode())
        })
        .unwrap_or(false)
    {
        return Ok(());
    }
    let group = Box::pin(confirmed_group_at(
        tr,
        &evidence.admission.original.request(),
        &evidence.receipt,
        None,
    ))
    .await?
    .ok_or(CatalogError::Incomplete)?;
    let _ = TYPED_HISTORY_READ_SCOPE.try_with(|scope| {
        if scope.transaction == transaction {
            scope
                .verified
                .borrow_mut()
                .extend(group.iter().map(|(proof, _)| proof.encode()));
        }
    });
    Ok(())
}

pub(in crate::managed_catalog) enum DeferredBodyResolution {
    Canonical(DeferredBodySource),
    LivePaged,
}

pub(in crate::managed_catalog) async fn deferred_body_source_at(
    tr: &Transaction,
    namespace: Uuid,
    file: Uuid,
    copy_id: Uuid,
    copy: &PhysicalCopy,
) -> Result<DeferredBodySource> {
    match classify_deferred_body_source_at(tr, namespace, file, copy_id, copy).await? {
        DeferredBodyResolution::Canonical(source) => Ok(source),
        DeferredBodyResolution::LivePaged => Err(CatalogError::Incomplete),
    }
}

pub(in crate::managed_catalog) async fn classify_deferred_body_source_at(
    tr: &Transaction,
    namespace: Uuid,
    file: Uuid,
    copy_id: Uuid,
    copy: &PhysicalCopy,
) -> Result<DeferredBodyResolution> {
    let CopyOrigin::DeferredBody {
        request_epoch,
        operation,
        proof,
    } = copy.origin
    else {
        return Err(CatalogError::Invalid("副本不是延迟正文来源"));
    };
    let key = record_key_for_identity(namespace, copy.volume_id, request_epoch, operation, SUBTYPE);
    let Some(raw) = tr.get(&key, false).await? else {
        // Shared files have no individual ordinary body record. Only exact
        // absence allows the independently authenticated SDS1 group source.
        let shared = Box::pin(super::shared_records::shared_source_at(
            tr, namespace, file, copy_id, copy,
        ))
        .await?
        .ok_or(CatalogError::Incomplete)?;
        return Ok(DeferredBodyResolution::Canonical(shared));
    };
    let evidence = DurableBodyEvidence::decode_for_key(
        namespace,
        copy.volume_id,
        request_epoch,
        operation,
        &raw,
    )?;
    let (_, saved_debt) = debt::IndexDebt::load_at(tr, &evidence.admission.original)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    saved_debt.validate(&evidence)?;
    let mut source = DeferredBodySource::from_evidence(&evidence, &saved_debt)?;
    let original = source.copy()?;
    let mut expected = original.clone();
    expected.version = copy.version;
    if source.proof != proof
        || source.receipt.file_id != file
        || expected != *copy
        || copy.version < original.version
    {
        return Err(CatalogError::Corrupt("延迟正文副本与原持久化证明不同"));
    }
    let live_paged =
        evidence.admission.paged_visibility && matching_at(tr, &evidence.receipt).await?.is_some();
    if live_paged {
        if copy_id != source.receipt.copy_id || copy.version != original.version {
            return Err(CatalogError::Corrupt("未结清分页正文原副本身份不同"));
        }
        // Ordinary DP1/copy rows cannot grant a live v9 source. Only the
        // explicitly discarded RYW fixture may read those temporary rows.
        #[cfg(test)]
        let projected =
            debt::directory_overlay::require_projected_member(tr, &evidence.admission.original)
                .is_ok();
        #[cfg(not(test))]
        let projected = false;
        if !projected {
            return Ok(DeferredBodyResolution::LivePaged);
        }
    }
    source.require_publication_at(tr).await?;
    if evidence.admission.paged_visibility && !live_paged {
        require_typed_history_source_at(tr, &evidence).await?;
    }
    if copy_id != source.receipt.copy_id {
        if copy.version <= original.version {
            return Err(CatalogError::Corrupt("延迟正文继承版本必须推进"));
        }
        body_layouts::require_deferred_inheritance_at(tr, &source, copy_id, copy.version).await?;
        source.inherited_copy = Some((copy_id, copy.version));
    } else if copy.version != original.version {
        return Err(CatalogError::Corrupt("延迟正文原副本版本不可变"));
    }
    Ok(DeferredBodyResolution::Canonical(source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
    use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
    use crate::scsi::reservation::{ReservationKey, fence};

    fn fixture() -> (SimLibrary, ActiveFileIntent, ActiveLibraryRoute) {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("D00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("D00001L8", 0).unwrap();
        let (intent, route, _) = super::super::tests::original();
        (library, intent, route)
    }

    #[test]
    fn successful_zero_filemark_proves_original_aligned_body_without_index_commit() {
        let (library, mut intent, route) = fixture();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        let reservation = ReservationKey::new(1, 1);
        fence(&device, reservation).unwrap();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        volume.set_reservation_guard(Some(reservation));
        let start = volume.body_append_start().unwrap();
        let data = vec![0x39; 8 * 1024 * 1024];
        intent.volume_id = start.index.volume_uuid;
        intent.volume_generation = start.index.generation + 1;
        intent.expected_size = data.len() as u64;
        intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        volume
            .append_managed_file("/body", &mut &data[..], None, intent.expected_size, 8)
            .unwrap();
        let prepared =
            crate::managed_catalog::prepare_active_file(&volume, "/body", &intent).unwrap();
        let written = admission
            .require_written(&volume, "/body", &prepared.receipt)
            .unwrap();
        let evidence = DurableBodyEvidence::confirm(written, &mut volume).unwrap();
        assert_eq!(volume.committed_index_construct(), start.index);
        assert!(volume.index().find_file("/body").is_none());
        assert_eq!(volume.append_position(), admission.end_block);
        let value = evidence.encode();
        assert_eq!(
            DurableBodyEvidence::decode(&intent, &value)
                .unwrap()
                .encode(),
            value
        );
        let mut corrupt = value.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 1;
        assert!(DurableBodyEvidence::decode(&intent, &corrupt).is_err());
        // No implicit unmount/commit: this is solely the experimental
        // durable body evidence, while the current physical index is old.
        library.power_cut();
        use crate::scsi::onboarding_test_fixture::LogicalObject;
        let cartridge = library.cartridge("D00001L8").unwrap();
        let dp = &cartridge.partitions[1];
        assert_eq!(dp.flushed, admission.end_block as usize);
        let mut hash = Sha256::new();
        for record in &dp.objects[admission.start_block as usize..admission.end_block as usize] {
            let LogicalObject::Record(bytes) = record else {
                panic!("body range contained a filemark");
            };
            hash.update(bytes);
        }
        assert_eq!(
            <[u8; 32]>::from(hash.finalize()),
            <[u8; 32]>::from(Sha256::digest(&data))
        );
    }

    #[test]
    fn failed_barrier_never_mints_durable_evidence() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        for position_failure in [true, false] {
            let (library, mut intent, route) = fixture();
            let device = library.drive(0);
            mkltfs(&device, &MkltfsOptions::default()).unwrap();
            let reservation = ReservationKey::new(1, 1);
            fence(&device, reservation).unwrap();
            let mut volume = LtfsVolume::mount(&device).unwrap();
            volume.set_reservation_guard(Some(reservation));
            let start = volume.body_append_start().unwrap();
            let data = vec![0x42; start.block_size as usize];
            intent.volume_id = start.index.volume_uuid;
            intent.volume_generation = start.index.generation + 1;
            intent.expected_size = data.len() as u64;
            intent.expected_digest = ContentDigest::Sha256(Sha256::digest(&data).into());
            let admission =
                BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
            volume
                .append_managed_file("/body", &mut &data[..], None, intent.expected_size, 8)
                .unwrap();
            let prepared =
                crate::managed_catalog::prepare_active_file(&volume, "/body", &intent).unwrap();
            let written = admission
                .require_written(&volume, "/body", &prepared.receipt)
                .unwrap();
            if position_failure {
                crate::tape::commands::TapeDrive::new(&device)
                    .locate(1, admission.start_block, true)
                    .unwrap();
            } else {
                device.inject(Fault {
                    opcode: crate::scsi::cdb::opcode::WRITE_FILEMARKS_6,
                    action: FaultAction::CheckCondition {
                        sense_key: 3,
                        asc: 0x0c,
                        ascq: 0,
                    },
                    after: 0,
                    remaining: 1,
                });
            }
            assert!(DurableBodyEvidence::confirm(written, &mut volume).is_err());
            assert!(volume.sync_batch().is_err());
            assert_eq!(volume.committed_index_construct(), start.index);
            library.power_cut();
            let cartridge = library.cartridge("D00001L8").unwrap();
            if !position_failure {
                assert!(cartridge.partitions[1].objects.len() < admission.end_block as usize);
            }
        }
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB；验证原正文持久证明重复登记及冲突"]
    async fn immutable_proof_replay_rejects_other_receipt() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let (mut intent, route, start) = super::super::tests::original();
        intent.expected_size = u64::from(start.block_size);
        let admission = BodyAppendAdmission::new(route, Uuid::new_v4(), &start, &intent).unwrap();
        let mut receipt = receipt_stub(&intent);
        receipt.ltfs_file_uid = 10;
        let evidence = DurableBodyEvidence { admission, receipt };
        let tr = catalog.db.create_trx().unwrap();
        assert!(evidence.store_at(&tr).await.is_err());
        drop(tr);
        let tr = catalog.db.create_trx().unwrap();
        assert!(evidence.store_immutable_at(&tr).await.unwrap());
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        assert!(!evidence.store_immutable_at(&tr).await.unwrap());
        let mut other_receipt = evidence.receipt.clone();
        other_receipt.ltfs_file_uid += 1;
        let other = DurableBodyEvidence {
            admission: evidence.admission.clone(),
            receipt: other_receipt,
        };
        assert!(other.store_immutable_at(&tr).await.is_err());
        assert_eq!(
            tr.get(&evidence.key(), false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            evidence.encode()
        );
    }
}
