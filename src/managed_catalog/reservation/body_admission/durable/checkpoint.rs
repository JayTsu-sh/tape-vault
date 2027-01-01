//! Experimental immutable Full checkpoint plan for one published original body.
use super::debt::{IndexDebt, checkpoint_common, require_same_group};
use super::*;
use crate::ltfs::volume::{
    CommittedIndexConstruct, DeferredCheckpointDescription, DeferredIncrementalProof,
    PreparedDeferredCheckpoint, VerifiedDeferredCheckpoint,
};
use crate::scsi::reservation::ReservationKey;

mod interrupted;
mod ip_maintenance;
pub(in crate::managed_catalog) use ip_maintenance::shared_ip_catchup_description_at;
pub(in crate::managed_catalog) use ip_maintenance::{
    deferred_maintenance_retains_ip_at, require_deferred_ip_catchup_at,
    require_deferred_maintenance_history_at,
};

const SUBTYPE: u8 = 13;
const DOMAIN: &[u8] = b"tape-rs/deferred-full-checkpoint/2";

/// Minted only after the original exact checkpoint plan has durably been
/// registered in FDB under the current drive authority. The hardware claim
/// is local to this attempt and may change during takeover; the constructs
/// and time in the immutable plan cannot change.
pub(crate) struct SealedDeferredCheckpoint {
    prepared: PreparedDeferredCheckpoint,
}

impl SealedDeferredCheckpoint {
    pub(in crate::managed_catalog) fn from_shared_issue(
        prepared: PreparedDeferredCheckpoint,
    ) -> Self {
        Self { prepared }
    }
    #[cfg(test)]
    pub(crate) fn fixture(prepared: PreparedDeferredCheckpoint) -> Self {
        Self { prepared }
    }

    pub(crate) fn prepared(&self) -> &PreparedDeferredCheckpoint {
        &self.prepared
    }
}

/// A previously sealed immutable description reauthorized for the current
/// holder to verify an already completed physical checkpoint after lost reply.
pub(crate) struct RecordedDeferredCheckpoint {
    description: DeferredCheckpointDescription,
    reservation: ReservationKey,
}
impl RecordedDeferredCheckpoint {
    pub(in crate::managed_catalog) fn from_shared_issue(
        description: DeferredCheckpointDescription,
        reservation: ReservationKey,
    ) -> Self {
        Self {
            description,
            reservation,
        }
    }
    pub(crate) fn description(&self) -> &DeferredCheckpointDescription {
        &self.description
    }
    pub(crate) fn reservation(&self) -> ReservationKey {
        self.reservation
    }
    #[cfg(test)]
    pub(crate) fn fixture(
        description: DeferredCheckpointDescription,
        reservation: ReservationKey,
    ) -> Self {
        Self {
            description,
            reservation,
        }
    }
}

/// Minted only after FDB observed the exact physically verified checkpoint,
/// recorded its permanent history and settled the original Q atomically.
pub(crate) struct SettledDeferredCheckpoint {
    description: DeferredCheckpointDescription,
    reservation: ReservationKey,
}
impl SettledDeferredCheckpoint {
    pub(in crate::managed_catalog) fn from_shared_settlement(
        description: DeferredCheckpointDescription,
        reservation: ReservationKey,
    ) -> Self {
        Self {
            description,
            reservation,
        }
    }
    pub(crate) fn description(&self) -> &DeferredCheckpointDescription {
        &self.description
    }
    pub(crate) fn reservation(&self) -> ReservationKey {
        self.reservation
    }
    #[cfg(test)]
    pub(crate) fn fixture(
        description: DeferredCheckpointDescription,
        reservation: ReservationKey,
    ) -> Self {
        Self {
            description,
            reservation,
        }
    }
}

fn key_for(intent: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(intent, SUBTYPE)
}

/// A sealed original plan (or issued/settled typed marker) blocks routing
/// another ordinary append; the existing physical recovery owns the lane.
pub(in crate::managed_catalog::reservation::body_admission) async fn original_checkpoint_exists_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<bool> {
    let (plan, issue, settled) = futures_util::try_join!(
        tr.get(&key_for(intent), false),
        tr.get(&typed_checkpoint::issue_key(intent), false),
        tr.get(&typed_checkpoint::settled_key(intent), false),
    )?;
    Ok(plan.is_some() || issue.is_some() || settled.is_some())
}

/// No physical checkpoint phase may precede a complete original registration.
pub(super) async fn require_no_unregistered_checkpoint_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<()> {
    if original_checkpoint_exists_at(tr, intent).await?
        || tr
            .get(&typed_checkpoint::common_settlement_key(intent), false)
            .await?
            .is_some()
        || tr
            .get(&typed_checkpoint::scalable::cursor_key(intent), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::Corrupt("未登记分页正文出现原检查点证据"));
    }
    Ok(())
}

fn member_refs(
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Vec<(&DurableBodyEvidence, &IndexDebt)> {
    members
        .iter()
        .map(|(evidence, debt)| (evidence, debt))
        .collect()
}

fn validate_plan(
    members: &[(DurableBodyEvidence, IndexDebt)],
    plan: &DeferredCheckpointDescription,
) -> Result<()> {
    let (first, _) = members.first().ok_or(CatalogError::Incomplete)?;
    let (last, debt) = members.last().ok_or(CatalogError::Incomplete)?;
    let original = &first.admission;
    let proof = checkpoint_common::source_proof(&member_refs(members))?;
    if plan.source_proof != proof
        || plan.after_view != debt.after_view
        || ActiveIndexIdentity::from(plan.base) != original.index
        || plan.dp.volume_uuid != original.index.volume_uuid
        || (plan.dp.incremental && plan.updates_ip())
        || (!plan.updates_ip() != plan.incremental_proof.is_some())
        || plan.dp.sha256 == [0; 32]
        || plan.body_end != last.admission.end_block
        || plan.dp.location.partition != original.partition
        || last.admission.end_block.checked_add(1) != Some(plan.dp.location.start_block)
        || original.index.generation.checked_add(1) != Some(plan.dp.generation)
    {
        return Err(CatalogError::Invalid("原延迟索引检查点物理构造不同"));
    }
    if let Some(proof) = &plan.incremental_proof {
        let ip = proof.retained_ip;
        if ip.volume_uuid != plan.dp.volume_uuid
            || ip.incremental
            || ip.generation == 0
            || ip.generation > plan.base.generation
            || !matches!(ip.location.partition, 'a' | 'b')
            || ip.location.partition == plan.dp.location.partition
            || ip.location.start_block == 0
            || ip.sha256 == [0; 32]
            || proof.materialized_sha256 == [0; 32]
            || proof.ip_update_time.len() != 30
            || chrono::DateTime::parse_from_rfc3339(&proof.ip_update_time).is_err()
        {
            return Err(CatalogError::Invalid("延迟增量检查点原 IP 或物化证明不同"));
        }
    }
    crate::ltfs::index::MetadataChange {
        modify_time: Some(plan.update_time.clone()),
        ..Default::default()
    }
    .validate()
    .map_err(|_| CatalogError::Invalid("原延迟索引检查点时间无效"))?;
    Ok(())
}

fn encode(
    members: &[(DurableBodyEvidence, IndexDebt)],
    plan: &DeferredCheckpointDescription,
) -> Result<Vec<u8>> {
    validate_plan(members, plan)?;
    let evidence = &members[0].0;
    let ordinary_version = if plan.dp.incremental {
        3
    } else if plan.updates_ip() {
        2
    } else {
        4
    };
    let group_count = checkpoint_common::groups(members).count();
    let version = if evidence.admission.paged_visibility {
        if !matches!(ordinary_version, 2 | 4)
            || !matches!(group_count, 1 | 2)
            || members
                .iter()
                .any(|(member, _)| !member.admission.paged_visibility)
        {
            // The controlled common settlement verifies all rows and their
            // original claims in one bounded transaction. Larger prefixes
            // require the separately sealed, bounded retirement protocol.
            return Err(CatalogError::Invalid("分页原检查点前缀超出已验证结清范围"));
        }
        match (group_count, plan.updates_ip()) {
            (1, true) => typed_checkpoint::VERSION,
            (1, false) => typed_checkpoint::DP_ONLY_VERSION,
            (2, true) => typed_checkpoint::COMMON_VERSION,
            (2, false) => typed_checkpoint::COMMON_DP_ONLY_VERSION,
            _ => unreachable!("validated typed prefix count"),
        }
    } else {
        ordinary_version + if group_count == 2 { 3 } else { 0 }
    };
    Ok(encode_raw_plan(&evidence.admission.original, version, plan))
}

fn encode_raw_plan(
    leader: &ActiveFileIntent,
    version: u8,
    plan: &DeferredCheckpointDescription,
) -> Vec<u8> {
    let mut payload = vec![version];
    payload.extend_from_slice(&plan.source_proof);
    active_volume::encode_index(&mut payload, plan.base.into());
    active_volume::encode_index(&mut payload, plan.dp.into());
    payload.extend_from_slice(&plan.ip_sha256);
    payload.extend_from_slice(&plan.body_end.to_be_bytes());
    payload.extend_from_slice(plan.update_time.as_bytes());
    payload.extend_from_slice(&plan.after_view);
    if let Some(proof) = &plan.incremental_proof {
        active_volume::encode_index(&mut payload, proof.retained_ip.into());
        payload.extend_from_slice(&proof.materialized_sha256);
        payload.extend_from_slice(proof.ip_update_time.as_bytes());
    }
    let mut hash = Sha256::new();
    hash.update(DOMAIN);
    hash.update(key_for(leader));
    hash.update(&payload);
    let mut raw = hash.finalize().to_vec();
    raw.extend_from_slice(&payload);
    raw
}

fn committed(identity: ActiveIndexIdentity) -> CommittedIndexConstruct {
    CommittedIndexConstruct {
        volume_uuid: identity.volume_uuid,
        generation: identity.generation,
        location: identity.location,
        sha256: identity.sha256,
        incremental: identity.incremental,
    }
}

fn valid_plan_encoding(raw: &[u8]) -> bool {
    if matches!(
        (raw.len(), raw.get(32)),
        (
            267,
            Some(&typed_checkpoint::VERSION | &typed_checkpoint::COMMON_VERSION)
        ) | (
            379,
            Some(&typed_checkpoint::DP_ONLY_VERSION | &typed_checkpoint::COMMON_DP_ONLY_VERSION)
        )
    ) {
        return true;
    }
    matches!(
        (raw.len(), raw.get(32)),
        (267, Some(2 | 5)) | (379, Some(3 | 4 | 6 | 7))
    )
}

fn decode(
    members: &[(DurableBodyEvidence, IndexDebt)],
    raw: &[u8],
) -> Result<DeferredCheckpointDescription> {
    let evidence = &members.first().ok_or(CatalogError::Incomplete)?.0;
    let plan = parse_raw_plan(&evidence.admission.original, raw)?;
    if encode(members, &plan)? != raw {
        return Err(CatalogError::Corrupt("原延迟索引检查点计划无效"));
    }
    Ok(plan)
}

fn parse_raw_plan(leader: &ActiveFileIntent, raw: &[u8]) -> Result<DeferredCheckpointDescription> {
    let corrupt = || CatalogError::Corrupt("原延迟索引检查点计划无效");
    // 32-byte digest + version + source proof + two 50-byte identities +
    // IP digest + ending block + canonical 30-byte LTFS UTC timestamp.
    if !valid_plan_encoding(raw) {
        return Err(corrupt());
    }
    let volume = leader.volume_id;
    let plan = DeferredCheckpointDescription {
        base: committed(active_volume::decode_index(volume, &raw[65..115])?),
        dp: committed(active_volume::decode_index(volume, &raw[115..165])?),
        ip_sha256: raw[165..197].try_into().expect("fixed IP digest"),
        incremental_proof: if matches!(
            raw[32],
            3 | 4
                | 6
                | 7
                | typed_checkpoint::DP_ONLY_VERSION
                | typed_checkpoint::COMMON_DP_ONLY_VERSION
        ) {
            Some(DeferredIncrementalProof {
                retained_ip: committed(active_volume::decode_index(volume, &raw[267..317])?),
                materialized_sha256: raw[317..349].try_into().expect("fixed materialized digest"),
                ip_update_time: std::str::from_utf8(&raw[349..379])
                    .map_err(|_| corrupt())?
                    .to_owned(),
            })
        } else {
            None
        },
        body_end: read_u64(&raw[197..205]),
        update_time: std::str::from_utf8(&raw[205..235])
            .map_err(|_| corrupt())?
            .to_owned(),
        source_proof: raw[33..65].try_into().expect("fixed source proof"),
        after_view: raw[235..267].try_into().expect("fixed recovered view"),
    };
    Ok(plan)
}

async fn require_member_at(
    tr: &Transaction,
    evidence: &DurableBodyEvidence,
    debt: &IndexDebt,
    route: ActiveLibraryRoute,
    writer_epoch: u64,
    reservation: ReservationKey,
    window: RequestWindow,
) -> Result<()> {
    let intent = &evidence.admission.original;
    let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &intent.library_serial,
        route,
        writer_epoch,
        intent.volume_id,
        reservation,
    )
    .await?;
    let (scan, current) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    if ns != intent.namespace
        || scan.id != intent.volume_scan_id
        || current != evidence.admission.index
    {
        return Err(CatalogError::Invalid("原延迟索引检查点当前 FDB 基线不同"));
    }
    let (saved, _) = matching_at(tr, &evidence.receipt)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if saved != *intent
        || !claims_match(tr, intent).await?
        || tr.get(&volume_key(intent), false).await?.as_deref() != Some(intent.namespace.as_bytes())
    {
        return Err(CatalogError::Corrupt("原延迟索引检查点预约或卷范围缺失"));
    }
    require_available(tr, intent, Some(&evidence.admission), true).await?;
    require_published_at(tr, evidence, debt, ns, Some(window)).await
}

async fn require_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    writer_epoch: u64,
    reservation: ReservationKey,
) -> Result<()> {
    checkpoint_common::source_proof(&member_refs(members))?;
    if members[0].0.admission.is_grouped() {
        let groups = checkpoint_common::groups(members)
            .map(|group| {
                group
                    .iter()
                    .map(|(evidence, _)| &evidence.admission)
                    .collect()
            })
            .collect::<Vec<Vec<_>>>();
        super::super::require_checkpoint_groups_at(tr, &groups).await?;
    }
    let window = requests::window(tr, members[0].0.receipt.namespace).await?;
    for (evidence, debt) in members {
        require_member_at(tr, evidence, debt, route, writer_epoch, reservation, window).await?;
    }
    Ok(())
}

async fn group_published_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<bool> {
    let mut count = 0;
    for (evidence, debt) in members {
        let source = DeferredBodySource::from_evidence(evidence, debt)?;
        if tr.get(&source.publication_key(), false).await?.is_some() {
            count += 1;
        }
    }
    if count != 0 && count != members.len() {
        return Err(CatalogError::Corrupt("原延迟正文组仅发布部分成员"));
    }
    Ok(count == members.len())
}

async fn require_recovered_group_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<()> {
    checkpoint_common::source_proof(&member_refs(members))?;
    if members[0].0.admission.is_grouped() {
        let groups = checkpoint_common::groups(members)
            .map(|group| {
                group
                    .iter()
                    .map(|(evidence, _)| &evidence.admission)
                    .collect()
            })
            .collect::<Vec<Vec<_>>>();
        super::super::require_checkpoint_groups_at(tr, &groups).await?;
    }
    let window = requests::window(tr, members[0].0.receipt.namespace).await?;
    for group in checkpoint_common::groups(members) {
        if group_published_at(tr, group).await? {
            for (evidence, debt) in group {
                require_member_at(tr, evidence, debt, route, epoch, reservation, window).await?;
            }
        } else {
            for (evidence, _) in group {
                evidence
                    .require_recovered_registration_at(tr, route, epoch, reservation)
                    .await?;
            }
        }
    }
    Ok(())
}

pub(super) async fn require_published_at(
    tr: &Transaction,
    evidence: &DurableBodyEvidence,
    debt: &IndexDebt,
    ns: Uuid,
    live_window: Option<RequestWindow>,
) -> Result<()> {
    #[cfg(test)]
    super::debt::directory_overlay::count_member_validation();
    let source = DeferredBodySource::from_evidence(evidence, debt)?;
    let copy = source.copy()?;
    if tr
        .get(
            &child_key(ns, source.receipt.parent, &source.receipt.name),
            false,
        )
        .await?
        .as_deref()
        != Some(source.receipt.file_id.as_bytes())
    {
        return Err(CatalogError::Corrupt("原延迟索引检查点目录边不同"));
    }
    let raw_head = tr
        .get(&head_key(ns, source.receipt.file_id), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if decode_head(&raw_head)?
        != (FileHead {
            version: copy.version,
            size: copy.size,
            copy_id: source.receipt.copy_id,
        })
    {
        return Err(CatalogError::Corrupt("原延迟索引检查点 head 不同"));
    }
    let raw_copy = tr
        .get(
            &copy_key(ns, source.receipt.file_id, source.receipt.copy_id),
            false,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if decode_copy(&raw_copy)? != copy {
        return Err(CatalogError::Corrupt("原延迟索引检查点副本不同"));
    }
    let (placement, _, _) = lookup::deferred_serving_source_at(
        tr,
        ns,
        source.receipt.file_id,
        source.receipt.copy_id,
        &copy,
    )
    .await?;
    if let Some(window) = live_window {
        // A Q reservation prevents advancing the retention floor. Settled
        // history has no such pin and must survive terminal compaction.
        if !(window.first_retained..=window.accepting).contains(&source.receipt.request_epoch) {
            return Err(CatalogError::Corrupt("未结清原预约不在请求保留窗口内"));
        }
        debt.require_receipt_at(tr, evidence, copy.version, &placement.barcode)
            .await?;
    }
    let binding =
        body_layouts::deferred_layout_at(tr, &source, body_layouts::DeferredLayoutAction::Require)
            .await?;
    let digests = body_layouts::load_deferred_digests_at(tr, &binding).await?;
    debt.require_digest_root(evidence, &digests)?;
    Ok(())
}

async fn verify_large_checkpoint_pages(
    catalog: &ManagedCatalog,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<()> {
    for (proof, debt) in members {
        if proof.receipt.size > MAX_UPLOAD_DIGEST_BYTES {
            let source = DeferredBodySource::from_evidence(proof, debt)?;
            let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
            body_layouts::paged_digests::verify(catalog, &binding).await?;
        }
    }
    Ok(())
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(in crate::managed_catalog) async fn seal_deferred_full_checkpoint(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        prepared: &PreparedDeferredCheckpoint,
    ) -> Result<SealedDeferredCheckpoint> {
        self.seal_deferred_full_checkpoint_with_admission(
            intent,
            route,
            writer_epoch,
            prepared,
            || true,
        )
        .await?
        .ok_or(CatalogError::Incomplete)
    }

    /// A definite conflict grants no command. Restore any retained body
    /// session before the caller decides whether it can defer its turn.
    /// Unknown commits must keep the original recovery path.
    pub(in crate::managed_catalog) async fn commit_checkpoint_seal(
        tr: Transaction,
    ) -> Result<bool> {
        const NOT_COMMITTED: i32 = 1020;
        match tr.commit().await {
            Ok(_) => Ok(true),
            Err(error) if error.code() == NOT_COMMITTED => Ok(false),
            Err(error) => Err(foundationdb::FdbError::from(error).into()),
        }
    }

    pub(in crate::managed_catalog) async fn commit_maintenance_seal(
        tr: Transaction,
        serial: &str,
        force: bool,
    ) -> crate::error::Result<bool> {
        use crate::error::TapeError;
        match Self::commit_checkpoint_seal(tr).await {
            Ok(false) if force => Err(TapeError::MaintenanceBusy {
                library: serial.into(),
            }),
            Ok(sealed) => Ok(sealed),
            Err(error) => Err(TapeError::Catalog(error.to_string())),
        }
    }

    async fn seal_deferred_full_checkpoint_with_admission(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        prepared: &PreparedDeferredCheckpoint,
        mut admit: impl FnMut() -> bool,
    ) -> Result<Option<SealedDeferredCheckpoint>> {
        // The large-object pages are immutable across short verification
        // transactions. Recheck the original group below in the actual seal
        // transaction before issuing the first physical checkpoint command.
        if intent.expected_size > MAX_UPLOAD_DIGEST_BYTES {
            let tr = self.db.create_trx()?;
            let (members, _) = checkpoint_common::load_at(&tr, intent)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            drop(tr);
            verify_large_checkpoint_pages(self, &members).await?;
        }
        let tr = self.db.create_trx()?;
        let (members, _) = checkpoint_common::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        require_at(&tr, &members, route, writer_epoch, prepared.reservation()).await?;
        let key = key_for(&members[0].0.admission.original);
        let raw = encode(&members, prepared.description())?;
        if let Some(saved) = tr.get(&key, false).await? {
            let original = decode(&members, &saved)?;
            if original != *prepared.description() {
                return Err(CatalogError::Corrupt("原延迟索引检查点计划不可替换"));
            }
        } else {
            // Re-arbitrate after reconstruction, immutable page verification,
            // and original authority checks, immediately before a new seal.
            if !self
                .checkpoint_turn_at(
                    &tr,
                    &intent.library_serial,
                    route,
                    intent.volume_id,
                    writer_epoch,
                    !prepared.description().updates_ip(),
                )
                .await?
                || !admit()
            {
                return Ok(None);
            }
            tr.set(&key, &raw);
        }
        if !Self::commit_checkpoint_seal(tr).await? {
            return Ok(None);
        }
        Ok(Some(SealedDeferredCheckpoint {
            prepared: prepared.clone(),
        }))
    }

    /// Published members can own reservations until checkpoint retirement.
    /// Only the original writer may prepare their return. This transaction
    /// does not authorize a device command or relax settled eviction.
    pub(in crate::managed_catalog) async fn require_published_home_at(
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        index: ActiveIndexIdentity,
    ) -> Result<()> {
        use super::debt::frontier::paged;
        use crate::managed_catalog::PendingWriterBody;
        use crate::managed_catalog::shared_records::SharedBodyPhase;
        let volume = index.volume_uuid;
        let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
            tr,
            serial,
            route,
            epoch,
            volume,
            reservation,
        )
        .await?;
        if active_volume::recovery_active(tr, volume).await?
            || !crate::managed_catalog::reservation::volume_reservations_empty(
                tr,
                volume,
                index.generation,
            )
            .await?
        {
            return Err(CatalogError::PoolBusy);
        }
        control::node_attempts::require_no_node_pending_at(tr, volume).await?;
        for generation in [
            index.generation,
            index
                .generation
                .checked_add(1)
                .ok_or(CatalogError::Incomplete)?,
        ] {
            if tr
                .get(&active_batch::batch_key(volume, generation), false)
                .await?
                .is_some()
                || tr
                    .get(&active_batch::prepared_batch_key(volume, generation), false)
                    .await?
                    .is_some()
            {
                return Err(CatalogError::PoolBusy);
            }
        }
        let leader =
            match Self::pending_writer_body_at(tr, serial, route, epoch, volume, ns).await? {
                PendingWriterBody::Deferred(leader) => leader,
                PendingWriterBody::DeferredShared(pending)
                    if pending.phase == SharedBodyPhase::Published =>
                {
                    return Ok(());
                }
                _ => return Err(CatalogError::PoolBusy),
            };
        if leader.volume_id != volume || leader.library_serial != serial || leader.namespace != ns {
            return Err(CatalogError::PoolBusy);
        }
        if paged::has_head_at(tr, &leader).await? {
            // Read the bounded head. The checkpoint executor authenticates
            // the individual groups in their own bounded transactions.
            let prefix = paged::checkpoint_head_at(tr, &leader).await?;
            if prefix.base != index {
                return Err(CatalogError::PoolBusy);
            }
            typed_checkpoint::scalable::active_at(tr, &prefix, route, epoch, reservation).await?;
        } else {
            let (members, _) = checkpoint_common::load_at(tr, &leader)
                .await?
                .ok_or(CatalogError::PoolBusy)?;
            if members.first().is_none_or(|(proof, _)| {
                proof.admission.paged_registration || proof.admission.index != index
            }) || interrupted::load_following_at(tr, &members, route, epoch, reservation)
                .await?
                .is_some()
            {
                return Err(CatalogError::PoolBusy);
            }
            for group in checkpoint_common::groups(&members) {
                if !group_published_at(tr, group).await? {
                    return Err(CatalogError::PoolBusy);
                }
            }
            require_at(tr, &members, route, epoch, reservation).await?;
        }
        Ok(())
    }

    async fn load_deferred_full_checkpoint(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
    ) -> Result<Option<DeferredCheckpointDescription>> {
        let tr = self.db.create_trx()?;
        let (members, _) = checkpoint_common::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        #[cfg(not(test))]
        if members
            .iter()
            .any(|(proof, _)| proof.admission.paged_registration)
        {
            return Err(CatalogError::Incomplete);
        }
        require_at(&tr, &members, route, writer_epoch, reservation).await?;
        tr.get(&key_for(&members[0].0.admission.original), false)
            .await?
            .map(|raw| decode(&members, &raw))
            .transpose()
    }
}

pub(super) async fn read_optional_history_plan_at(
    tr: &Transaction,
    history: &active_volume::DeferredCheckpointHistory,
) -> Result<Option<Vec<u8>>> {
    let key = record_key_for_identity(
        history.namespace,
        history.index.volume_uuid,
        history.request_epoch,
        history.operation,
        SUBTYPE,
    );
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    let full = raw.get(32).is_some_and(|version| matches!(version, 2 | 5));
    let full = full
        || matches!(
            raw.get(32),
            Some(&typed_checkpoint::VERSION | &typed_checkpoint::COMMON_VERSION)
        );
    if !valid_plan_encoding(&raw)
        || history.index.incremental != matches!(raw[32], 3 | 6)
        || (history.ip_sha != [0; 32]) != full
        || <[u8; 32]>::from(Sha256::digest(&raw)) != history.plan_sha
        || raw[33..65] != history.source_proof
        || raw[165..197] != history.ip_sha
        || active_volume::decode_index(history.index.volume_uuid, &raw[115..165])? != history.index
    {
        return Err(CatalogError::Corrupt("延迟索引历史未绑定原封存检查点"));
    }
    Ok(Some(raw.to_vec()))
}

pub(in crate::managed_catalog) async fn require_history_plan_at(
    tr: &Transaction,
    history: &active_volume::DeferredCheckpointHistory,
) -> Result<()> {
    if let Some(raw) = read_optional_history_plan_at(tr, history).await? {
        if typed_checkpoint::is_typed_plan(&raw) {
            Box::pin(typed_checkpoint::require_optional_history_at(
                tr, &raw, history,
            ))
            .await?;
        }
        return Ok(());
    }
    if Box::pin(super::super::shared_records::mixed_history_description_at(
        tr, history,
    ))
    .await?
    .is_some()
        || Box::pin(super::super::shared_records::shared_history_description_at(
            tr, history,
        ))
        .await?
        .is_some()
    {
        return Ok(());
    }
    Err(CatalogError::Incomplete)
}

pub(super) async fn retired_original_typed_group_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<Option<Vec<(DurableBodyEvidence, IndexDebt)>>> {
    Box::pin(typed_checkpoint::scalable::retired_group_at(tr, original)).await
}

pub(super) async fn require_history_group_at(
    tr: &Transaction,
    history: &active_volume::DeferredCheckpointHistory,
    members: &[(DurableBodyEvidence, IndexDebt)],
    raw: &[u8],
) -> Result<()> {
    if members
        .first()
        .is_some_and(|(proof, _)| proof.admission.paged_visibility)
    {
        Box::pin(typed_checkpoint::require_history_at(
            tr, members, raw, history,
        ))
        .await?;
    }
    let description = decode(members, &raw)?;
    if completion_history(members, &description, &raw, history.file_count)? != *history {
        return Err(CatalogError::Corrupt("原副本延迟检查点成员证明不同"));
    }
    Ok(())
}

fn completion_history(
    members: &[(DurableBodyEvidence, IndexDebt)],
    description: &DeferredCheckpointDescription,
    raw_plan: &[u8],
    file_count: u64,
) -> Result<active_volume::DeferredCheckpointHistory> {
    let receipt = &members.first().ok_or(CatalogError::Incomplete)?.0.receipt;
    Ok(active_volume::DeferredCheckpointHistory {
        operation: receipt.operation_id,
        namespace: receipt.namespace,
        request_epoch: receipt.request_epoch,
        scan: receipt.volume_scan_id,
        source_proof: checkpoint_common::source_proof(&member_refs(members))?,
        plan_sha: Sha256::digest(raw_plan).into(),
        ip_sha: description.ip_sha256,
        index: description.dp.into(),
        file_count,
    })
}

async fn require_completed_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    description: &DeferredCheckpointDescription,
    raw: &[u8],
    route: ActiveLibraryRoute,
    writer_epoch: u64,
    reservation: ReservationKey,
) -> Result<Option<active_volume::DeferredCheckpointHistory>> {
    let Some(history) =
        active_volume::deferred_checkpoint_history_at(tr, description.dp.into()).await?
    else {
        return Ok(None);
    };
    let intent = &members
        .first()
        .ok_or(CatalogError::Incomplete)?
        .0
        .admission
        .original;
    let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &intent.library_serial,
        route,
        writer_epoch,
        intent.volume_id,
        reservation,
    )
    .await?;
    let (scan, current) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    let expected = completion_history(members, description, raw, history.file_count)?;
    if history != expected
        || ns != intent.namespace
        || scan.id != intent.volume_scan_id
        || current != history.index
    {
        return Err(CatalogError::Corrupt(
            "已结清延迟索引与原检查点或预约状态不同",
        ));
    }
    if active_volume::recovery_active(tr, intent.volume_id).await? {
        return Err(CatalogError::Corrupt("已结清延迟索引仍存在活动恢复"));
    }
    require_available(tr, intent, None, true).await?;
    for (evidence, debt) in members {
        let member = &evidence.admission.original;
        if matching_at(tr, &evidence.receipt).await?.is_some()
            || tr.get(&volume_key(member), false).await?.is_some()
            || tr.get(&path_key(member), false).await?.is_some()
            || tr.get(&file_key(member), false).await?.is_some()
        {
            return Err(CatalogError::Corrupt("已结清延迟正文组仍有原成员预约"));
        }
        require_published_at(tr, evidence, debt, ns, None).await?;
    }
    Ok(Some(history))
}

impl ManagedCatalog {
    async fn claim_recorded_deferred_checkpoint(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
    ) -> Result<RecordedDeferredCheckpoint> {
        let tr = self.db.create_trx()?;
        let (members, _) = checkpoint_common::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let raw = tr
            .get(&key_for(&members[0].0.admission.original), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let description = decode(&members, &raw)?;
        if require_completed_at(
            &tr,
            &members,
            &description,
            &raw,
            route,
            writer_epoch,
            reservation,
        )
        .await?
        .is_none()
        {
            require_at(&tr, &members, route, writer_epoch, reservation).await?;
        }
        Ok(RecordedDeferredCheckpoint {
            description,
            reservation,
        })
    }

    async fn settle_deferred_checkpoint(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        receipt: &VerifiedDeferredCheckpoint,
    ) -> Result<SettledDeferredCheckpoint> {
        let tr = self.db.create_trx()?;
        let (members, has_frontier) = checkpoint_common::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let raw = tr
            .get(&key_for(&members[0].0.admission.original), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let description = decode(&members, &raw)?;
        if description != *receipt.description() {
            return Err(CatalogError::Corrupt("实际延迟索引检查点与原封存计划不同"));
        }
        let reservation = receipt.reservation();
        let history = completion_history(&members, &description, &raw, receipt.file_count())?;
        if let Some(existing) = require_completed_at(
            &tr,
            &members,
            &description,
            &raw,
            route,
            writer_epoch,
            reservation,
        )
        .await?
        {
            if existing != history {
                return Err(CatalogError::Corrupt("原延迟索引物理结清结果不同"));
            }
        } else {
            require_at(&tr, &members, route, writer_epoch, reservation).await?;
            active_volume::record_deferred_checkpoint_at(
                &tr,
                &intent.library_serial,
                description.base.into(),
                &history,
                members.iter().map(|(_, debt)| debt.added_files()).sum(),
            )
            .await?;
            if has_frontier {
                super::debt::retire_frontier_at(&tr, &members[0].0.admission.original).await?;
            }
            // Retire every exact original reservation in the same transaction
            // as the group physical history, never a successful prefix.
            for (evidence, _) in &members {
                let member = &evidence.admission.original;
                let (original, permit) = matching_at(&tr, &evidence.receipt)
                    .await?
                    .ok_or(CatalogError::Incomplete)?;
                if original != *member {
                    return Err(CatalogError::Corrupt("延迟索引结清原预约不同"));
                }
                let release = maintenance::release(&tr, member.namespace, permit).await?;
                release.apply(&tr);
                super::super::super::clear(&tr, member);
            }
        }
        volume_write_binding::record_deferred_append_tail_at(
            &tr,
            intent.namespace,
            writer_epoch,
            description.dp.into(),
            receipt.dp_eod(),
        )
        .await?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(SettledDeferredCheckpoint {
            description,
            reservation,
        })
    }
}

impl ManagedCatalog {
    /// The original body is still in its verified local drive session. FDB
    /// seals the exact plan and then settles the fresh successful physical
    /// checkpoint. A failed local session must return to standard recovery.
    pub(crate) async fn checkpoint_continuous_deferred_body(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
        volume: &mut LtfsVolume<'_>,
    ) -> crate::error::Result<(
        ActiveIndexIdentity,
        Option<crate::ltfs::volume::CleanDeferredWitness>,
    )> {
        self.checkpoint_continuous_deferred_body_policy(
            intent,
            route,
            writer_epoch,
            reservation,
            volume,
            false,
        )
        .await
    }

    pub(crate) async fn checkpoint_continuous_deferred_body_policy(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
        volume: &mut LtfsVolume<'_>,
        dp_only: bool,
    ) -> crate::error::Result<(
        ActiveIndexIdentity,
        Option<crate::ltfs::volume::CleanDeferredWitness>,
    )> {
        self.checkpoint_continuous_deferred_body_with_admission(
            intent,
            route,
            writer_epoch,
            reservation,
            volume,
            crate::managed_catalog::DeferredCheckpointGoal::Periodic { dp_only },
            || true,
        )
        .await?
        .ok_or(crate::error::TapeError::ReadIntegrity(
            "原延迟索引维护准入不符",
        ))
    }

    pub(crate) async fn checkpoint_continuous_deferred_body_with_admission(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
        volume: &mut LtfsVolume<'_>,
        goal: crate::managed_catalog::DeferredCheckpointGoal,
        mut admit: impl FnMut() -> bool,
    ) -> crate::error::Result<
        Option<(
            ActiveIndexIdentity,
            Option<crate::ltfs::volume::CleanDeferredWitness>,
        )>,
    > {
        #[cfg(not(test))]
        if volume.guarded_execution().is_none() {
            return Err(crate::error::TapeError::Refused {
                reason: "延迟索引连续提交缺少原多数派许可".into(),
            });
        }
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let stored = self
            .load_deferred_full_checkpoint(intent, route, writer_epoch, reservation)
            .await
            .map_err(catalog)?;
        if stored.is_none() && !admit() {
            return Ok(None);
        }
        let prepared = if let Some(plan) = stored {
            let updates_ip = plan.updates_ip();
            volume.prepare_deferred_checkpoint(plan.update_time, plan.dp.incremental, updates_ip)?
        } else {
            use crate::managed_catalog::DeferredCheckpointGoal;
            let time = crate::ltfs::label::ltfs_time_now();
            match goal {
                DeferredCheckpointGoal::Periodic { dp_only } => {
                    volume.prepare_periodic_deferred_checkpoint(time, dp_only)?
                }
                DeferredCheckpointGoal::Unload => volume.prepare_deferred_full_checkpoint(time)?,
            }
        };
        let Some(sealed) = self
            .seal_deferred_full_checkpoint_with_admission(
                intent,
                route,
                writer_epoch,
                &prepared,
                &mut admit,
            )
            .await
            .map_err(catalog)?
        else {
            return Ok(None);
        };
        let verify_pair = matches!(goal, crate::managed_catalog::DeferredCheckpointGoal::Unload);
        let receipt = volume.commit_continuous_deferred_checkpoint(&sealed, verify_pair)?;
        let settled = self
            .settle_deferred_checkpoint(intent, route, writer_epoch, &receipt)
            .await
            .map_err(catalog)?;
        let witness = volume.finish_deferred_checkpoint(&settled)?;
        Ok(Some((settled.description().dp.into(), witness)))
    }

    /// Recover a single published original attempt via a fresh, specialized
    /// mount. A sealed plan is immutable across takeover and lost replies.
    pub(crate) async fn checkpoint_published_deferred_body(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> crate::error::Result<ActiveIndexIdentity> {
        self.checkpoint_published_deferred_body_with_admission(
            intent,
            route,
            writer_epoch,
            reservation,
            device,
            false,
            || true,
        )
        .await?
        .ok_or(crate::error::TapeError::ReadIntegrity(
            "原延迟索引维护准入不符",
        ))
    }

    /// Ordinary idle reconstruction retains the physical IP baseline. An
    /// existing sealed plan and unpublished original recovery keep their
    /// original contract regardless of the current policy.
    pub(crate) async fn checkpoint_published_deferred_body_with_admission(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        dp_only: bool,
        admit: impl FnMut() -> bool,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        Box::pin(self.checkpoint_published_deferred_body_with_session(
            intent,
            route,
            writer_epoch,
            reservation,
            device,
            dp_only,
            &mut Default::default(),
            admit,
        ))
        .await
    }

    pub(crate) async fn checkpoint_published_deferred_body_with_session(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        dp_only: bool,
        retained: &mut crate::ltfs::volume::PagedCheckpointSession,
        mut admit: impl FnMut() -> bool,
    ) -> crate::error::Result<Option<ActiveIndexIdentity>> {
        retained.unload_end = None;
        #[cfg(not(test))]
        if device.execution_guard().is_none() {
            return Err(crate::error::TapeError::Refused {
                reason: "延迟索引真实设备需要多数派逐命令执行许可".into(),
            });
        }
        let catalog = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
        let initial_shared = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            debt::frontier::paged::initial_shared_group_at(&tr, intent)
                .await
                .map_err(catalog)?
        };
        if let Some((group, true)) = initial_shared {
            if let Some(base) = Box::pin(self.recover_unissued_initial_shared(
                intent,
                group,
                route,
                writer_epoch,
                reservation,
                device,
            ))
            .await?
            {
                return Ok(Some(base));
            }
            Box::pin(self.recover_original_standalone_shared_group(
                intent.namespace,
                intent.volume_id,
                group,
                route,
                writer_epoch,
                reservation,
                device,
            ))
            .await?;
        }
        // Resolve a later original before selecting any physical index plan.
        // Incomplete evidence never makes the earlier prefix checkpointable.
        Box::pin(self.recover_pending_paged_shared_original(
            intent,
            route,
            writer_epoch,
            reservation,
            device,
        ))
        .await?;
        Box::pin(self.recover_later_typed_original(
            intent,
            route,
            writer_epoch,
            reservation,
            device,
        ))
        .await?;
        // Read records at one version, then drop the transaction before any
        // device side effect. Seal and settlement independently recheck FDB.
        let (members, plan, published) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            // Classify an explicit pending paged registration before
            // loading a complete manifest. This is a cold checkpoint only.
            // No generic catalog corruption grants recovery authority.
            let tr = if debt::paged_registration::has_guard_at(&tr, intent)
                .await
                .map_err(catalog)?
            {
                drop(tr);
                if !Box::pin(self.recover_pending_paged_registration(
                    intent,
                    route,
                    writer_epoch,
                    reservation,
                    device,
                ))
                .await?
                {
                    return Err(catalog(CatalogError::Incomplete));
                }
                self.db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
            } else {
                tr
            };
            let typed = if let Some(raw) = tr
                .get(&record_key_for(intent, super::SUBTYPE), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
            {
                let proof = DurableBodyEvidence::decode_for_key(
                    intent.namespace,
                    intent.volume_id,
                    intent.request_epoch,
                    intent.operation_id,
                    &raw,
                )
                .map_err(catalog)?;
                if proof.admission.original != *intent {
                    return Err(catalog(CatalogError::Corrupt("原检查点准入不同")));
                }
                proof.admission.paged_visibility
            } else {
                false
            };
            if typed || initial_shared.is_some() {
                let shared_prefix = if initial_shared.is_some() {
                    Some(
                        debt::frontier::paged::checkpoint_prefix_for_member_at(&tr, intent)
                            .await
                            .map_err(catalog)?
                            .0,
                    )
                } else {
                    None
                };
                drop(tr);
                let settled = if let Some(prefix) = shared_prefix {
                    Box::pin(self.run_scalable_checkpoint(
                        &prefix,
                        route,
                        writer_epoch,
                        reservation,
                        device,
                        dp_only,
                        retained,
                        admit,
                        #[cfg(test)]
                        false,
                        #[cfg(test)]
                        false,
                    ))
                    .await?
                } else {
                    Box::pin(self.run_typed_checkpoint(
                        intent,
                        route,
                        writer_epoch,
                        reservation,
                        device,
                        dp_only,
                        retained,
                        admit,
                        #[cfg(test)]
                        false,
                        #[cfg(test)]
                        false,
                        #[cfg(test)]
                        false,
                        #[cfg(test)]
                        &mut 0,
                        #[cfg(test)]
                        || Ok(()),
                    ))
                    .await?
                };
                // A Full request may encounter a previously sealed DP-only
                // plan. Recover that exact plan first, then settle its
                // retained IP on the same logical generation.
                if !dp_only
                    && let Some(index) = settled
                    && self
                        .deferred_ip_maintenance_due(
                            &intent.library_serial,
                            route,
                            writer_epoch,
                            intent.volume_id,
                            reservation,
                            true,
                        )
                        .await
                        .map_err(catalog)?
                {
                    if retained.unload_end.is_some() {
                        return Err(crate::error::TapeError::ReadIntegrity(
                            "联合归槽后仍有 IP 欠账",
                        ));
                    }
                    let caught_up = Box::pin(self.checkpoint_deferred_ip_maintenance(
                        &intent.library_serial,
                        route,
                        writer_epoch,
                        intent.volume_id,
                        reservation,
                        device,
                    ))
                    .await?;
                    if caught_up != Some(index) {
                        return Err(catalog(CatalogError::Corrupt(
                            "分页原检查点 IP 追平代次不同",
                        )));
                    }
                }
                return Ok(settled);
            }
            let loaded = checkpoint_common::load_at(&tr, intent).await;
            let loaded = match loaded {
                Ok(loaded) => loaded,
                Err(error @ CatalogError::Corrupt(_)) => {
                    // A v4 manifest prefix can survive the original writer,
                    // but is not itself evidence of a successful barrier.
                    if let Some(pending) =
                        interrupted::load_staged_at(&tr, intent, route, writer_epoch, reservation)
                            .await
                            .map_err(catalog)?
                    {
                        drop(tr);
                        return Err(crate::error::TapeError::RecoveryRestricted {
                            reason: interrupted::inspect(self, &pending, reservation, device)?,
                        });
                    }
                    return Err(catalog(error));
                }
                Err(error) => return Err(catalog(error)),
            };
            let Some((members, _)) = loaded else {
                let pending = interrupted::load_at(&tr, intent, route, writer_epoch, reservation)
                    .await
                    .map_err(catalog)?;
                drop(tr);
                return Err(crate::error::TapeError::RecoveryRestricted {
                    reason: interrupted::inspect(self, &pending, reservation, device)?,
                });
            };
            #[cfg(not(test))]
            if members
                .iter()
                .any(|(proof, _)| proof.admission.paged_registration)
            {
                return Err(catalog(CatalogError::Incomplete));
            }
            if let Some(pending) =
                interrupted::load_following_at(&tr, &members, route, writer_epoch, reservation)
                    .await
                    .map_err(catalog)?
            {
                drop(tr);
                return Err(crate::error::TapeError::RecoveryRestricted {
                    reason: interrupted::inspect(self, &pending, reservation, device)?,
                });
            }
            let raw = tr
                .get(&key_for(&members[0].0.admission.original), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let plan = raw
                .as_ref()
                .map(|raw| decode(&members, raw))
                .transpose()
                .map_err(catalog)?;
            let mut published = true;
            for group in checkpoint_common::groups(&members) {
                published &= group_published_at(&tr, group).await.map_err(catalog)?;
            }
            if !published && plan.is_some() {
                return Err(catalog(CatalogError::Corrupt(
                    "未发布延迟正文存在索引封存计划",
                )));
            }
            let completed = if let (Some(plan), Some(raw)) = (&plan, &raw) {
                require_completed_at(&tr, &members, plan, raw, route, writer_epoch, reservation)
                    .await
                    .map_err(catalog)?
                    .is_some()
            } else {
                false
            };
            if !completed {
                if published {
                    require_at(&tr, &members, route, writer_epoch, reservation)
                        .await
                        .map_err(catalog)?;
                } else {
                    require_recovered_group_at(&tr, &members, route, writer_epoch, reservation)
                        .await
                        .map_err(catalog)?;
                }
            }
            (members, plan, published)
        };
        verify_large_checkpoint_pages(self, &members)
            .await
            .map_err(catalog)?;
        if plan.is_none() && published && !admit() {
            return Ok(None);
        }
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
        let current = volume.verified_deferred_recovery_index_construct()?;
        let receipt = if plan.as_ref().is_some_and(|plan| plan.dp == current) {
            let recorded = self
                .claim_recorded_deferred_checkpoint(intent, route, writer_epoch, reservation)
                .await
                .map_err(catalog)?;
            volume.recover_completed_deferred_checkpoint(&recorded)?
        } else {
            // Before any replay/append the original Q must still bind the
            // physical base. Existing plan time and bytes cannot be replaced.
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                let (current_members, _) = checkpoint_common::load_at(&tr, intent)
                    .await
                    .map_err(catalog)?
                    .ok_or_else(|| catalog(CatalogError::Incomplete))?;
                if published {
                    require_at(&tr, &current_members, route, writer_epoch, reservation)
                        .await
                        .map_err(catalog)?;
                } else {
                    require_recovered_group_at(
                        &tr,
                        &current_members,
                        route,
                        writer_epoch,
                        reservation,
                    )
                    .await
                    .map_err(catalog)?;
                }
                let stored = tr
                    .get(&key_for(&current_members[0].0.admission.original), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .map(|raw| decode(&current_members, &raw))
                    .transpose()
                    .map_err(catalog)?;
                require_same_group(&members, &current_members).map_err(catalog)?;
                if stored != plan {
                    return Err(catalog(CatalogError::Corrupt(
                        "延迟索引原证明、欠账或计划在接管期间改变",
                    )));
                }
            }
            let input = checkpoint_common::recover_members(&member_refs(&members), &mut volume)?;
            if !volume.restore_deferred_body_with_admission(input, || {
                plan.is_some() || !published || admit()
            })? {
                return Ok(None);
            }
            if !published {
                for group in checkpoint_common::groups(&members) {
                    let tr = self
                        .db
                        .create_trx()
                        .map_err(CatalogError::from)
                        .map_err(catalog)?;
                    let published = group_published_at(&tr, group).await.map_err(catalog)?;
                    drop(tr);
                    if !published {
                        self.publish_ordered_group_inner(
                            &group[0].0.admission.original,
                            group,
                            Some((route, writer_epoch, reservation)),
                        )
                        .await
                        .map_err(catalog)?;
                    }
                }
            }

            let prepared = if let Some(plan) = plan {
                let updates_ip = plan.updates_ip();
                volume.prepare_deferred_checkpoint(
                    plan.update_time,
                    plan.dp.incremental,
                    updates_ip,
                )?
            } else if dp_only && published {
                volume.prepare_periodic_deferred_checkpoint(
                    crate::ltfs::label::ltfs_time_now(),
                    true,
                )?
            } else {
                volume.prepare_deferred_full_checkpoint(crate::ltfs::label::ltfs_time_now())?
            };
            let Some(sealed) = self
                .seal_deferred_full_checkpoint_with_admission(
                    intent,
                    route,
                    writer_epoch,
                    &prepared,
                    || !published || admit(),
                )
                .await
                .map_err(catalog)?
            else {
                return Ok(None);
            };
            volume.commit_sealed_deferred_checkpoint(&sealed)?
        };
        let settled = self
            .settle_deferred_checkpoint(intent, route, writer_epoch, &receipt)
            .await
            .map_err(catalog)?;
        volume.finish_deferred_checkpoint(&settled)?;
        Ok(Some(settled.description().dp.into()))
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn fixture_seal_deferred_full_checkpoint(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (evidence, debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let original = &evidence.admission;
        let source = DeferredBodySource::from_evidence(&evidence, &debt)?;
        let description = DeferredCheckpointDescription {
            base: committed(original.index),
            dp: CommittedIndexConstruct {
                volume_uuid: intent.volume_id,
                generation: original.index.generation + 1,
                location: crate::ltfs::index::IndexLocation {
                    partition: original.partition,
                    start_block: original.end_block + 1,
                },
                sha256: [0x41; 32],
                incremental: false,
            },
            ip_sha256: [0x42; 32],
            incremental_proof: None,
            body_end: original.end_block,
            update_time: "2026-12-16T00:00:00.000000000Z".into(),
            source_proof: source.proof,
            after_view: debt.after_view,
        };
        let plan =
            PreparedDeferredCheckpoint::fixture_from_description(description.clone(), reservation);
        assert!(
            self.load_deferred_full_checkpoint(intent, route, writer_epoch, reservation)
                .await?
                .is_none()
        );
        // Delete each authoritative logical publication edge independently;
        // the exact original Q and DP1 alone cannot authorize the plan.
        for key in [
            child_key(intent.namespace, intent.parent, &intent.name),
            head_key(intent.namespace, intent.file_id),
        ] {
            let tr = self.db.create_trx()?;
            let saved = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
            tr.clear(&key);
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
            assert!(
                self.seal_deferred_full_checkpoint(intent, route, writer_epoch, &plan)
                    .await
                    .is_err()
            );
            let tr = self.db.create_trx()?;
            tr.set(&key, &saved);
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
        }
        let mut wrong_view = description.clone();
        wrong_view.after_view[0] ^= 1;
        let wrong_view =
            PreparedDeferredCheckpoint::fixture_from_description(wrong_view, reservation);
        assert!(
            self.seal_deferred_full_checkpoint(intent, route, writer_epoch, &wrong_view)
                .await
                .is_err()
        );
        let sealed = self
            .seal_deferred_full_checkpoint(intent, route, writer_epoch, &plan)
            .await?;
        assert_eq!(sealed.prepared(), &plan);
        assert_eq!(
            self.load_deferred_full_checkpoint(intent, route, writer_epoch, reservation)
                .await?,
            Some(description.clone())
        );
        let mut changed = description.clone();
        changed.dp.sha256[0] ^= 1;
        let changed = PreparedDeferredCheckpoint::fixture_from_description(changed, reservation);
        assert!(
            self.seal_deferred_full_checkpoint(intent, route, writer_epoch, &changed)
                .await
                .is_err()
        );
        let wrong = PreparedDeferredCheckpoint::fixture_from_description(
            description,
            ReservationKey(reservation.0 ^ 1),
        );
        assert!(
            self.seal_deferred_full_checkpoint(intent, route, writer_epoch, &wrong)
                .await
                .is_err()
        );
        assert_eq!(
            self.seal_deferred_full_checkpoint(intent, route, writer_epoch, &plan)
                .await?
                .prepared(),
            &plan
        );
        Ok(())
    }

    pub(in crate::managed_catalog) async fn fixture_settle_deferred_checkpoint(
        &self,
        intent: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        writer_epoch: u64,
        reservation: ReservationKey,
    ) -> Result<ActiveIndexIdentity> {
        let recorded = self
            .claim_recorded_deferred_checkpoint(intent, route, writer_epoch, reservation)
            .await?;
        let tr = self.db.create_trx()?;
        let count =
            active_volume::file_count_at(&tr, &intent.library_serial, intent.volume_id).await? + 1;
        let receipt =
            VerifiedDeferredCheckpoint::fixture(recorded.description().clone(), reservation, count);
        let mut changed = recorded.description().clone();
        changed.ip_sha256[0] ^= 1;
        let wrong = VerifiedDeferredCheckpoint::fixture(changed, reservation, count);
        assert!(
            self.settle_deferred_checkpoint(intent, route, writer_epoch, &wrong)
                .await
                .is_err()
        );
        let settled = self
            .settle_deferred_checkpoint(intent, route, writer_epoch, &receipt)
            .await?;
        assert_eq!(settled.description(), recorded.description());
        assert_eq!(
            self.settle_deferred_checkpoint(intent, route, writer_epoch, &receipt)
                .await?
                .description(),
            recorded.description()
        );
        let tr = self.db.create_trx()?;
        let (evidence, debt) = IndexDebt::load_at(&tr, intent)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let source = DeferredBodySource::from_evidence(&evidence, &debt)?;
        let binding = body_layouts::binding_at(
            &tr,
            intent.namespace,
            intent.file_id,
            source.receipt.copy_id,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
        let digest_key = body_layouts::fixture_range_key(&binding, 0)?;
        let page = tr
            .get(&digest_key, false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        tr.clear(&digest_key);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        assert!(
            self.settle_deferred_checkpoint(intent, route, writer_epoch, &receipt)
                .await
                .is_err()
        );
        let tr = self.db.create_trx()?;
        tr.set(&digest_key, &page);
        super::super::store(&tr, &evidence.admission);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        assert!(
            self.settle_deferred_checkpoint(intent, route, writer_epoch, &receipt)
                .await
                .is_err()
        );
        let tr = self.db.create_trx()?;
        super::super::clear(&tr, intent);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        let recovered = self
            .claim_recorded_deferred_checkpoint(intent, route, writer_epoch, reservation)
            .await?;
        assert_eq!(recovered.description(), recorded.description());
        Ok(recorded.description().dp.into())
    }
}

mod later_typed;
mod typed_checkpoint;

#[cfg(test)]
pub(super) fn fixture_typed_issue_key(intent: &ActiveFileIntent) -> Vec<u8> {
    typed_checkpoint::issue_key(intent)
}
pub(in crate::managed_catalog::reservation::body_admission) use typed_checkpoint::scalable::require_shared_retired_at;
