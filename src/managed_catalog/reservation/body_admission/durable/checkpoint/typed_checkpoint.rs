//! Isolated v9 checkpoint: original typed visibility stays authoritative until
//! one exact physical Full and bounded canonical settlement commit.
use super::super::super::shared_records::SharedCheckpointTransport;
use super::debt::directory_overlay::typed;
use super::*;
pub(super) mod scalable;
use super::debt::frontier::paged::PagedPrefixProof;
use crate::error::{Result as TapeResult, TapeError};
use crate::ltfs::volume::DeferredVolumeSession;
use crate::scsi::transport::ScsiTransport;
use crate::tape::commands::TapeDrive;

pub(super) const VERSION: u8 = 8;
pub(super) const DP_ONLY_VERSION: u8 = 9;
pub(super) const COMMON_VERSION: u8 = 10;
pub(super) const COMMON_DP_ONLY_VERSION: u8 = 11;
const ISSUE_SUBTYPE: u8 = 26;
const SETTLED_SUBTYPE: u8 = 27;
const COMMON_SETTLEMENT_SUBTYPE: u8 = 29;
// Leave space in the bounded settlement transaction for the exact original
// reservation releases, physical history and append tail. Larger prefixes
// need a durable retirement cursor rather than a larger FDB transaction.
const MAX_ATOMIC_TYPED_MIGRATION_BYTES: usize = 4 * 1024 * 1024;

fn can_reuse_checkpoint_lane(
    device: &dyn ScsiTransport,
    unsealed: bool,
    dp_only: bool,
    retained: bool,
) -> bool {
    unsealed
        && (dp_only || retained)
        && crate::scsi::transport::shared_medium_evidence(device).is_ok()
}

fn take_retained_paged_session(
    retained: &mut Option<Box<DeferredVolumeSession>>,
    eligible: bool,
    prefix: &PagedPrefixProof,
    device: &dyn ScsiTransport,
    reservation: ReservationKey,
) -> Option<Box<DeferredVolumeSession>> {
    retained.take().filter(|session| {
        eligible
            && session
                .paged_route_witness(device, reservation)
                .is_some_and(|witness| {
                    witness.base == prefix.base
                        && witness.source == prefix.source_proof
                        && witness.after == prefix.after
                        && witness.end == prefix.end
                        && witness.groups == prefix.group_count
                })
    })
}

fn save_retained_paged_session(
    volume: LtfsVolume<'_>,
    usage: Option<(usize, u64)>,
) -> Option<Box<DeferredVolumeSession>> {
    volume.into_deferred_session().map(|mut session| {
        session.mark_paged();
        if let Some((files, bytes)) = usage {
            session.record_first_group_usage(files, bytes);
        }
        Box::new(session)
    })
}

pub(super) fn issue_key(intent: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(intent, ISSUE_SUBTYPE)
}
pub(super) fn settled_key(intent: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(intent, SETTLED_SUBTYPE)
}
fn bad() -> CatalogError {
    CatalogError::Corrupt("分页原检查点与目录封存不同")
}
fn catalog(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}
fn keyed(domain: &[u8], key: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut raw = Sha256::new()
        .chain_update(domain)
        .chain_update(key)
        .chain_update(payload)
        .finalize()
        .to_vec();
    raw.extend_from_slice(payload);
    raw
}
fn issue_value(leader: &ActiveFileIntent, root: [u8; 32], raw: &[u8], guard: [u8; 32]) -> Vec<u8> {
    keyed(
        b"tape-rs/typed-checkpoint-issue/1",
        &issue_key(leader),
        &[root.as_slice(), Sha256::digest(raw).as_slice(), &guard].concat(),
    )
}
fn require_issue(
    leader: &ActiveFileIntent,
    root: [u8; 32],
    raw: &[u8],
    issue: &[u8],
) -> Result<()> {
    if issue.len() != 128
        || issue[96..128] == [0; 32]
        || issue
            != issue_value(
                leader,
                root,
                raw,
                issue[96..128].try_into().expect("checked issue"),
            )
    {
        return Err(bad());
    }
    Ok(())
}
fn settled_value(leader: &ActiveFileIntent, issue: &[u8], eod: u64, files: u64) -> Vec<u8> {
    keyed(
        b"tape-rs/typed-checkpoint-settled/1",
        &settled_key(leader),
        &[
            Sha256::digest(issue).as_slice(),
            &eod.to_be_bytes(),
            &files.to_be_bytes(),
        ]
        .concat(),
    )
}

pub(super) fn common_settlement_key(leader: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(leader, COMMON_SETTLEMENT_SUBTYPE)
}

pub(super) async fn authority_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<u64> {
    let first = &members.first().ok_or(CatalogError::Incomplete)?.0.admission;
    let intent = &first.original;
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &intent.library_serial,
        route,
        epoch,
        intent.volume_id,
        reservation,
    )
    .await?;
    volume_write_binding::require_execution_at(tr, namespace, intent.volume_id, epoch).await?;
    let (scan, current) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    if namespace != intent.namespace
        || route != first.route
        || scan.id != intent.volume_scan_id
        || current != first.index
        || active_volume::recovery_active(tr, intent.volume_id).await?
        || active_volume::deferred_ip_debt_at(tr, intent.volume_id)
            .await?
            .is_some_and(|debt| debt != current)
    {
        return Err(bad());
    }
    active_volume::require_checkpoint_target_unoccupied_at(tr, current).await?;
    for key in [
        active_batch::batch_key(intent.volume_id, intent.volume_generation),
        active_batch::prepared_batch_key(intent.volume_id, intent.volume_generation),
    ] {
        if tr.get(&key, false).await?.is_some() {
            return Err(bad());
        }
    }
    control::node_attempts::require_no_node_pending_at(tr, intent.volume_id).await?;
    active_volume::file_count_at(tr, &intent.library_serial, intent.volume_id)
        .await?
        .checked_add(members.iter().map(|(_, debt)| debt.added_files()).sum())
        .ok_or_else(bad)
}

#[derive(PartialEq, Eq)]
struct PublishedAuthority {
    files: u64,
    prefix: [u8; 32],
    root: [u8; 32],
    migrations: Vec<typed::PreparedCheckpointMigration>,
}

/// Authenticate every group in the exact active prefix before physical
/// checkpointing. Canonical mutations are prepared, verified as disjoint and
/// bounded, but never applied until an exact physical receipt exists.
async fn published_authority_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<PublishedAuthority> {
    let files = authority_at(tr, members, route, epoch, reservation).await?;
    let leader = &members[0].0.admission.original;
    let (fresh, proof) = Box::pin(super::debt::frontier::paged::load_published_prefix_at(
        tr, leader,
    ))
    .await?;
    require_same_group(members, &fresh)?;
    if proof.source_proof != checkpoint_common::source_proof(&member_refs(members))? {
        return Err(bad());
    }
    let mut migrations = Vec::new();
    let mut roots = Vec::new();
    let mut keys = std::collections::HashSet::new();
    let mut bytes = 0usize;
    if checkpoint_common::groups(members).count() != 1 {
        return Err(CatalogError::Invalid("分页原检查点前缀超出已验证结清范围"));
    }
    for group in checkpoint_common::groups(members) {
        let original = &group[0].0.admission.original;
        if tr
            .get(&common_settlement_key(original), false)
            .await?
            .is_some()
        {
            return Err(bad());
        }
        // The checkpoint is owned by the first leader only. A separately
        // sealed plan for a later original would conflict with this prefix.
        if original != leader {
            for key in [
                key_for(original),
                issue_key(original),
                settled_key(original),
            ] {
                if tr.get(&key, false).await?.is_some() {
                    return Err(bad());
                }
            }
        }
        let migration = Box::pin(typed::prepare_checkpoint_migration_at(
            tr,
            original,
            route,
            epoch,
            reservation,
        ))
        .await?;
        bytes = bytes
            .checked_add(migration.mutation_keys_and_bytes(&mut keys)?)
            .ok_or(CatalogError::Invalid("分页结清目录预算溢出"))?;
        if bytes > MAX_ATOMIC_TYPED_MIGRATION_BYTES {
            return Err(CatalogError::Invalid("分页结清目录预算超限"));
        }
        roots.push(migration.root);
        migrations.push(migration);
    }
    let [root] = roots.as_slice() else {
        return Err(bad());
    };
    Ok(PublishedAuthority {
        files,
        prefix: proof.prefix,
        root: *root,
        migrations,
    })
}

async fn require_unpublished_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<()> {
    // Only the first registered-but-unpublished group can be recovered by
    // this route. A later interrupted group may not shorten the prefix to
    // issue an index or release any claim.
    let admissions = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    super::super::super::require_checkpoint_groups_at(tr, &[admissions]).await?;
    for key in [
        key_for(leader),
        issue_key(leader),
        settled_key(leader),
        common_settlement_key(leader),
        scalable::cursor_key(leader),
    ] {
        if tr.get(&key, false).await?.is_some() {
            return Err(bad());
        }
    }
    super::debt::frontier::paged::require_registered_at(tr, &member_refs(members)).await?;
    super::debt::directory_overlay::require_pending_typed_at(
        tr,
        leader,
        members,
        route,
        epoch,
        reservation,
    )
    .await
}

async fn original_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Vec<(DurableBodyEvidence, IndexDebt)>> {
    let (members, frontier) = checkpoint_common::load_at(tr, leader)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if frontier
        || members
            .first()
            .is_none_or(|(proof, _)| proof.admission.original != *leader)
        || members
            .iter()
            .any(|(proof, _)| !proof.admission.paged_visibility)
    {
        return Err(bad());
    }
    Ok(members)
}

/// A later real reservation may reuse the original logical target. Authenticate
/// the replacement against its exact original Q and both claim keys.
async fn require_later_claim_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    claim_key: Vec<u8>,
) -> Result<()> {
    let Some(raw) = tr.get(&claim_key, false).await? else {
        return Ok(());
    };
    let original = super::super::super::super::claim_value(intent);
    if raw.len() != original.len() || raw.as_ref() == original {
        return Err(bad());
    }
    let epoch = read_u64(&raw[..8]);
    let operation = uuid_from(&raw[8..])?;
    if epoch == 0 || operation.is_nil() {
        return Err(bad());
    }
    let key = [
        requests::epoch_prefix(b'0', intent.namespace, epoch),
        operation.as_bytes().to_vec(),
    ]
    .concat();
    let saved = tr.get(&key, false).await?.ok_or_else(bad)?;
    let (later, _) =
        super::super::super::super::decode(&saved, intent.namespace, epoch, operation)?;
    if (claim_key != path_key(&later) && claim_key != file_key(&later))
        || !claims_match(tr, &later).await?
        || tr.get(&volume_key(&later), false).await?.as_deref() != Some(later.namespace.as_bytes())
    {
        return Err(bad());
    }
    Ok(())
}

async fn require_retired_members_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> Result<()> {
    for (proof, _) in members {
        let member = &proof.admission.original;
        let stub = receipt_stub(member);
        if matching_at(tr, &stub).await?.is_some()
            || tr.get(&volume_key(member), false).await?.is_some()
            || tr
                .get(&super::super::super::super::upgraded_key_for(&stub), false)
                .await?
                .is_some()
            || tr.get(&requests::intent_key(&stub), false).await?.is_some()
            || tr
                .get(&active_batch::claim_key(&stub), false)
                .await?
                .is_some()
            || tr.get(&record_key(member), false).await?.is_some()
        {
            return Err(bad());
        }
        require_later_claim_at(tr, member, path_key(member)).await?;
        require_later_claim_at(tr, member, file_key(member)).await?;
    }
    Ok(())
}

/// Authenticate the original frozen directory even after its active locators
/// and original Q are removed. The old immutable pages are retained.
pub(super) async fn require_history_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    raw: &[u8],
    history: &active_volume::DeferredCheckpointHistory,
) -> Result<()> {
    let leader = &members
        .first()
        .ok_or(CatalogError::Incomplete)?
        .0
        .admission
        .original;
    let (archived, proof) = Box::pin(super::debt::frontier::paged::load_checkpoint_prefix_at(
        tr, leader,
    ))
    .await?
    .ok_or_else(bad)?;
    require_same_group(members, &archived)?;
    if proof.source_proof != history.source_proof
        || checkpoint_common::source_proof(&member_refs(members))? != history.source_proof
    {
        return Err(bad());
    }
    let mut roots = Vec::new();
    for group in checkpoint_common::groups(members) {
        let source = debt::ordered_source_proof(&member_refs(group))?;
        roots.push(
            typed::checkpoint_history_root_at(tr, &group[0].0.admission.original, source).await?,
        );
    }
    let [root] = roots.as_slice() else {
        return Err(bad());
    };
    if tr
        .get(&common_settlement_key(leader), false)
        .await?
        .is_some()
    {
        return Err(bad());
    }
    let plan = decode(members, raw)?;
    if completion_history(members, &plan, raw, history.file_count)? != *history {
        return Err(bad());
    }
    require_history_for_leader_at(tr, leader, *root, raw, history).await?;
    require_retired_members_at(tr, members).await
}

pub(super) async fn require_history_for_leader_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    root: [u8; 32],
    raw: &[u8],
    history: &active_volume::DeferredCheckpointHistory,
) -> Result<()> {
    let issue = tr.get(&issue_key(leader), false).await?.ok_or_else(bad)?;
    require_issue(leader, root, raw, &issue)?;
    let settled = tr.get(&settled_key(leader), false).await?.ok_or_else(bad)?;
    if settled.len() != 80 {
        return Err(bad());
    }
    let eod = read_u64(&settled[64..72]);
    let files = read_u64(&settled[72..80]);
    if files != history.file_count
        || eod <= history.index.location.start_block
        || settled.as_ref() != settled_value(leader, &issue, eod, files)
    {
        return Err(bad());
    }
    Ok(())
}

/// The ordinary history reader must fail closed for migrated v9 groups even
/// if a historical typed issue marker disappears. Decode the original leader
/// evidence and independently require original directory/root/settlement.
pub(super) async fn require_optional_history_at(
    tr: &Transaction,
    raw: &[u8],
    history: &active_volume::DeferredCheckpointHistory,
) -> Result<bool> {
    if !is_typed_plan(raw) {
        return Ok(false);
    }
    let key = record_key_for_identity(
        history.namespace,
        history.index.volume_uuid,
        history.request_epoch,
        history.operation,
        super::super::SUBTYPE,
    );
    let Some(proof) = tr.get(&key, false).await? else {
        // A common checkpoint can be anchored by the exact first shared
        // original, whose durable proof is stored in SRD rather than typed Q.
        if !valid_plan_encoding(raw)
            || !matches!(raw.get(32), Some(&COMMON_VERSION | &COMMON_DP_ONLY_VERSION))
        {
            return Err(bad());
        }
        let leader = super::super::super::shared_records::load_original_member_identity_at(
            tr,
            history.namespace,
            history.index.volume_uuid,
            history.request_epoch,
            history.operation,
        )
        .await?;
        if leader.volume_scan_id != history.scan
            || leader.volume_generation != history.index.generation
        {
            return Err(bad());
        }
        if !Box::pin(scalable::require_history_at(tr, &leader, raw, history)).await? {
            return Err(bad());
        }
        return Ok(true);
    };
    let original = DurableBodyEvidence::decode_for_key(
        history.namespace,
        history.index.volume_uuid,
        history.request_epoch,
        history.operation,
        &proof,
    )?;
    if !original.admission.paged_visibility
        || !valid_plan_encoding(raw)
        || original.receipt.volume_scan_id != history.scan
        || original.receipt.volume_generation != history.index.generation
        || active_volume::decode_index(history.index.volume_uuid, &raw[65..115])?
            != original.admission.index
    {
        return Err(bad());
    }
    let leader = &original.admission.original;
    // An observed index or an IP maintenance transaction only needs its
    // exact issued and settled physical origin. Member reads still use the
    // full archived prefix and retired claims in require_history_at.
    if matches!(raw.get(32), Some(&COMMON_VERSION | &COMMON_DP_ONLY_VERSION)) {
        return Box::pin(scalable::require_history_at(tr, leader, raw, history)).await;
    }
    let root = {
        if tr
            .get(&common_settlement_key(leader), false)
            .await?
            .is_some()
        {
            return Err(bad());
        }
        super::debt::frontier::paged::require_archived_prefix_identity_at(
            tr,
            &original.admission,
            None,
            history.source_proof,
            1,
        )
        .await?;
        typed::checkpoint_history_root_at(tr, leader, history.source_proof).await?
    };
    require_history_for_leader_at(tr, leader, root, raw, history).await?;
    Ok(false)
}

pub(super) fn is_typed_plan(raw: &[u8]) -> bool {
    matches!(
        raw.get(32),
        Some(&VERSION | &DP_ONLY_VERSION | &COMMON_VERSION | &COMMON_DP_ONLY_VERSION)
    )
}

async fn require_completed_typed_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    plan: &DeferredCheckpointDescription,
    raw: &[u8],
    history: &active_volume::DeferredCheckpointHistory,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<()> {
    let first = &members.first().ok_or(CatalogError::Incomplete)?.0.admission;
    let intent = &first.original;
    let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &intent.library_serial,
        route,
        epoch,
        intent.volume_id,
        reservation,
    )
    .await?;
    volume_write_binding::require_execution_at(tr, ns, intent.volume_id, epoch).await?;
    let (scan, current) =
        active_volume::observed_at(tr, &intent.library_serial, intent.volume_id).await?;
    if ns != intent.namespace
        || scan.id != intent.volume_scan_id
        || current != history.index
        || completion_history(members, plan, raw, history.file_count)? != *history
        || active_volume::recovery_active(tr, intent.volume_id).await?
    {
        return Err(bad());
    }
    require_available(tr, intent, None, true).await?;
    for (proof, debt) in members {
        let source = DeferredBodySource::from_evidence(proof, debt)?;
        source.require_publication_at(tr).await?;
        let (binding, _) = body_layouts::CopyLayoutBinding::from_deferred(&source)?;
        let digests = body_layouts::load_deferred_digests_at(tr, &binding).await?;
        debt.require_digest_root(proof, &digests)?;
    }
    Ok(())
}

/// Preserve the exact independently checked body read through the later
/// FDB reauthorization. A successful read does not authorize remounting on
/// an altered lane or cartridge before recovering the sealed index.
struct BodyReadWitness {
    handle: uuid::Uuid,
    execution: (u64, usize),
    session: u64,
    medium: Option<[u8; 32]>,
}

impl BodyReadWitness {
    fn check(&self, device: &dyn ScsiTransport) -> TapeResult<()> {
        if device.guarded_handle_id() != Some(self.handle)
            || device.execution_guard() != Some(self.execution)
            || device.session_epoch() != Some(self.session)
            || device.medium_change_token() != self.medium
        {
            return Err(TapeError::ReadIntegrity("分页原正文读回通道改变"));
        }
        Ok(())
    }
}

/// Verify original physical body bytes after a sealed DP is already present.
/// Never infer success from matching DP generation alone.
fn verify_body_after_checkpoint(
    members: &[(DurableBodyEvidence, IndexDebt)],
    volume: &LtfsVolume<'_>,
    device: &dyn ScsiTransport,
    reservation: ReservationKey,
) -> TapeResult<BodyReadWitness> {
    let handle = device
        .guarded_handle_id()
        .ok_or(TapeError::ReadIntegrity("分页原设备通道缺失"))?;
    let execution = device
        .execution_guard()
        .ok_or(TapeError::ReadIntegrity("分页原执行许可缺失"))?;
    let lane = device.pin_guarded_lane(Some(handle))?;
    let medium = device.medium_change_token();
    let mut session = device
        .session_epoch()
        .ok_or(TapeError::ReadIntegrity("分页原设备代次缺失"))?;
    let drive = TapeDrive::new(device);
    let block_size = volume.block_size() as u64;
    let mut buffer = crate::scsi::buffer::TransferBuffer::new(block_size as usize);
    for (proof, debt) in members {
        let ContentDigest::Sha256(digest) = proof.receipt.content_digest else {
            return Err(TapeError::ReadIntegrity("分页原正文缺少 SHA-256"));
        };
        if proof.receipt.size == 0 {
            if !debt.file.extents.is_empty() || digest != <[u8; 32]>::from(Sha256::digest([])) {
                return Err(TapeError::ReadIntegrity("分页原空正文证明不同"));
            }
            continue;
        }
        let [extent] = debt.file.extents.as_slice() else {
            return Err(TapeError::ReadIntegrity("分页原正文范围不同"));
        };
        if extent.partition != volume.label().data_partition
            || extent.byte_offset != 0
            || extent.file_offset != 0
            || extent.byte_count != proof.receipt.size
            || extent.start_block != proof.admission.start_block
            || extent
                .start_block
                .checked_add(extent.byte_count.div_ceil(block_size))
                != Some(proof.admission.end_block)
        {
            return Err(TapeError::ReadIntegrity("分页原正文范围不同"));
        }
        crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
        drive.deferred_locate(1, Some(extent.start_block))?;
        session = session
            .checked_add(1)
            .ok_or(TapeError::ReadIntegrity("分页原设备代次溢出"))?;
        if device.session_epoch() != Some(session) {
            return Err(TapeError::ReadIntegrity("分页原正文定位通道改变"));
        }
        drive.deferred_position(1, extent.start_block)?;
        let mut remaining = extent.byte_count;
        let mut hash = Sha256::new();
        for block in extent.start_block..proof.admission.end_block {
            let used = remaining.min(block_size) as usize;
            drive.deferred_read_record(&mut buffer.as_mut_slice()[..used])?;
            drive.deferred_position(1, block + 1)?;
            hash.update(&buffer.as_slice()[..used]);
            remaining -= used as u64;
        }
        if <[u8; 32]>::from(hash.finalize()) != digest {
            return Err(TapeError::ReadIntegrity("分页原正文回读摘要不同"));
        }
    }
    crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
    let witness = BodyReadWitness {
        handle,
        execution,
        session,
        medium,
    };
    witness.check(device)?;
    drop(lane);
    Ok(witness)
}

impl ManagedCatalog {
    // Only called after winning the new seal. A retained session passed
    // the complete paged prefix comparison under SharedCheckpointTransport.
    fn fresh_sg_home_pair(
        &self,
        device: &dyn ScsiTransport,
        prefix: &PagedPrefixProof,
        hot: bool,
        dp_only: bool,
    ) -> bool {
        hot && !dp_only
            && self.home_checkpoint.is_some()
            && !prefix.has_shared
            && device.has_sg_session_epoch()
            && device.medium_change_token().is_none()
    }

    #[cfg(test)]
    pub(crate) async fn fixture_checkpoint_common_typed_dp(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        lose_reply: bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.run_typed_checkpoint(
            leader,
            route,
            epoch,
            reservation,
            device,
            true,
            &mut Default::default(),
            || true,
            false,
            lose_reply,
            false,
            &mut 0,
            || Ok(()),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_checkpoint_common_typed_retire_once(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.run_typed_checkpoint(
            leader,
            route,
            epoch,
            reservation,
            device,
            true,
            &mut Default::default(),
            || true,
            false,
            false,
            true,
            &mut 0,
            || Ok(()),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_common_settlement_corruption_refuses_ip(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
    ) {
        let index = self
            .observed_active_volume_index(&leader.library_serial, leader.volume_id)
            .await
            .unwrap();
        let tr = self.db.create_trx().unwrap();
        let mut history = active_volume::deferred_checkpoint_history_at(&tr, index)
            .await
            .unwrap()
            .unwrap();
        let plan = read_optional_history_plan_at(&tr, &history)
            .await
            .unwrap()
            .unwrap();
        require_optional_history_at(&tr, &plan, &history)
            .await
            .unwrap();
        history.scan = Uuid::new_v4();
        assert!(
            require_optional_history_at(&tr, &plan, &history)
                .await
                .is_err()
        );
        drop(tr);
        let key = common_settlement_key(leader);
        let tr = self.db.create_trx().unwrap();
        let original = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        let mut damaged = original.clone();
        damaged[64] ^= 1;
        tr.set(&key, &damaged);
        tr.commit().await.unwrap();
        assert!(
            self.deferred_ip_maintenance_due(
                &leader.library_serial,
                route,
                epoch,
                leader.volume_id,
                reservation,
                true,
            )
            .await
            .is_err()
        );
        let tr = self.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&key, false).await.unwrap().unwrap().as_ref(),
            damaged.as_slice()
        );
        tr.set(&key, &original);
        tr.commit().await.unwrap();
        assert!(
            self.deferred_ip_maintenance_due(
                &leader.library_serial,
                route,
                epoch,
                leader.volume_id,
                reservation,
                true,
            )
            .await
            .unwrap()
        );
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) fn fixture_typed_checkpoint_history_keys(
        &self,
        leader: &ActiveFileIntent,
    ) -> [Vec<u8>; 4] {
        [
            key_for(leader),
            super::super::key_for(leader),
            issue_key(leader),
            settled_key(leader),
        ]
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_checkpoint_typed_directory(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        lose_reply: bool,
    ) -> TapeResult<ActiveIndexIdentity> {
        let mut old_version = 0;
        self.fixture_checkpoint_typed_directory_with_version(
            leader,
            route,
            epoch,
            reservation,
            device,
            lose_reply,
            &mut old_version,
        )
        .await
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_checkpoint_typed_directory_with_version(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        lose_reply: bool,
        old_version: &mut i64,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.fixture_checkpoint_typed_directory_with_hooks(
            leader,
            route,
            epoch,
            reservation,
            device,
            lose_reply,
            old_version,
            || Ok(()),
        )
        .await
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_checkpoint_typed_directory_with_hooks(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        lose_reply: bool,
        old_version: &mut i64,
        after_body_reads: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.run_typed_checkpoint(
            leader,
            route,
            epoch,
            reservation,
            device,
            false,
            &mut Default::default(),
            || true,
            true,
            lose_reply,
            false,
            old_version,
            after_body_reads,
        )
        .await?
        .ok_or_else(|| catalog(bad()))
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_checkpoint_ordinary_typed_with_hooks(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        after_body_reads: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.run_typed_checkpoint(
            leader,
            route,
            epoch,
            reservation,
            device,
            true,
            &mut Default::default(),
            || true,
            false,
            false,
            false,
            &mut 0,
            after_body_reads,
        )
        .await
    }

    /// An exact registered v9 body may remain unpublished when its writer
    /// fails before the marker. Reauthenticate the original under the current
    /// writer, then prove the complete physical body and the durable barrier.
    /// This resolves the original request even if new index maintenance is
    /// not currently admitted.
    async fn recover_unpublished_typed_group(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        #[cfg(test)] after_verified: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<()> {
        let (members, expected_files) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            if !super::debt::directory_overlay::typed_marker_absent_at(&tr, leader)
                .await
                .map_err(catalog)?
            {
                return Ok(());
            }
            let members = original_at(&tr, leader).await.map_err(catalog)?;
            let expected_files = authority_at(&tr, &members, route, epoch, reservation)
                .await
                .map_err(catalog)?;
            require_unpublished_at(&tr, leader, &members, route, epoch, reservation)
                .await
                .map_err(catalog)?;
            (members, expected_files)
        };
        let (_, _pin) = crate::scsi::transport::pin_recovery_lane(device)?;
        let mut volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
        let mut physical_files = 0u64;
        volume.index().walk_files(|_, _| physical_files += 1);
        if physical_files.checked_add(members.iter().map(|(_, debt)| debt.added_files()).sum())
            != Some(expected_files)
        {
            return Err(catalog(bad()));
        }
        let recovery = checkpoint_common::recover_members(&member_refs(&members), &mut volume)?;
        let mut admission = Ok(());
        let restored =
            volume.restore_previously_persisted_deferred_body_with_admission(recovery, || {
                admission = futures_executor::block_on(tokio::task::unconstrained(async {
                    let tr = self
                        .db
                        .create_trx()
                        .map_err(CatalogError::from)
                        .map_err(catalog)?;
                    let current = original_at(&tr, leader).await.map_err(catalog)?;
                    require_same_group(&members, &current).map_err(catalog)?;
                    if authority_at(&tr, &members, route, epoch, reservation)
                        .await
                        .map_err(catalog)?
                        != expected_files
                    {
                        return Err(catalog(bad()));
                    }
                    require_unpublished_at(&tr, leader, &members, route, epoch, reservation)
                        .await
                        .map_err(catalog)
                }));
                admission.is_ok()
            })?;
        admission?;
        if !restored {
            return Err(catalog(CatalogError::Incomplete));
        }
        // The exact body proof remains bound to this lane as the two FDB
        // transactions await. No SCSI side effect can occur inside a retry.
        let witness = volume.paged_registration_witness(reservation)?;
        #[cfg(test)]
        after_verified()?;
        let source = debt::ordered_source_proof(&member_refs(&members)).map_err(catalog)?;
        let lane = super::debt::directory_overlay::TypedPublicationLane::capture(device, source)
            .map_err(catalog)?;
        volume.require_paged_registration_witness(&witness)?;
        self.publish_typed_deferred_group(leader, route, epoch, reservation, &lane)
            .await
            .map_err(catalog)?;
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::managed_catalog) async fn fixture_recover_unpublished_typed_after_verified(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        after_verified: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<()> {
        self.recover_unpublished_typed_group(
            leader,
            route,
            epoch,
            reservation,
            device,
            after_verified,
        )
        .await
    }

    pub(super) async fn run_typed_checkpoint(
        &self,
        leader: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        dp_only: bool,
        retained: &mut crate::ltfs::volume::PagedCheckpointSession,
        mut admit: impl FnMut() -> bool,
        #[cfg(test)] strict: bool,
        #[cfg(test)] lose_reply: bool,
        #[cfg(test)] stop_after_one: bool,
        #[cfg(test)] old_version: &mut i64,
        #[cfg(test)] after_body_reads: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.recover_unpublished_typed_group(
            leader,
            route,
            epoch,
            reservation,
            device,
            #[cfg(test)]
            || Ok(()),
        )
        .await?;
        let prefix = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let (prefix, ordinal) =
                super::debt::frontier::paged::checkpoint_prefix_for_member_at(&tr, leader)
                    .await
                    .map_err(catalog)?;
            if ordinal != 0 || prefix.first_leader != *leader {
                return Err(catalog(bad()));
            }
            prefix
        };
        if prefix.group_count > 1 {
            return Box::pin(self.run_scalable_checkpoint(
                &prefix,
                route,
                epoch,
                reservation,
                device,
                dp_only,
                retained,
                admit,
                #[cfg(test)]
                stop_after_one,
                #[cfg(test)]
                lose_reply,
            ))
            .await;
        }
        let (members, authority, plan) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let members = original_at(&tr, leader).await.map_err(catalog)?;
            let raw = tr
                .get(&key_for(leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let plan = raw
                .as_ref()
                .map(|raw| decode(&members, raw))
                .transpose()
                .map_err(catalog)?;
            if let (Some(raw), Some(plan)) = (&raw, &plan) {
                if let Some(history) =
                    active_volume::deferred_checkpoint_history_at(&tr, plan.dp.into())
                        .await
                        .map_err(catalog)?
                {
                    require_history_at(&tr, &members, raw, &history)
                        .await
                        .map_err(catalog)?;
                    // A replay needs the exact historical settlement, not 17
                    // nested complete-group proofs via ordinary read lookup.
                    // Validate original receipt/contents in one read version.
                    require_completed_typed_at(
                        &tr,
                        &members,
                        plan,
                        raw,
                        &history,
                        route,
                        epoch,
                        reservation,
                    )
                    .await
                    .map_err(catalog)?;
                    return Ok(Some(plan.dp.into()));
                }
            }
            if tr
                .get(&settled_key(leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .is_some()
            {
                return Err(catalog(bad()));
            }
            let authority = published_authority_at(&tr, &members, route, epoch, reservation)
                .await
                .map_err(catalog)?;
            let issue = tr
                .get(&issue_key(leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            match (&raw, issue.as_deref()) {
                (None, None) => {}
                (Some(raw), Some(issue)) => {
                    require_issue(leader, authority.root, raw, issue).map_err(catalog)?
                }
                _ => return Err(catalog(bad())),
            }
            (members, authority, plan)
        };
        let expected_files = authority.files;
        let root = authority.root;
        if plan.is_none() && !admit() {
            return Ok(None);
        }
        let strict_lane =
            can_reuse_checkpoint_lane(device, plan.is_none(), dp_only, retained.pending.is_some());
        let fresh_dp = strict_lane && dp_only;
        #[cfg(test)]
        let strict_lane = strict_lane || strict;
        let strict_transport = strict_lane
            .then(|| SharedCheckpointTransport::new(device))
            .transpose()?;
        let device = strict_transport
            .as_ref()
            .map_or(device, |transport| transport as &dyn ScsiTransport);
        let (_, _lane) = crate::scsi::transport::pin_recovery_lane(device)?;
        let session = take_retained_paged_session(
            &mut retained.pending,
            strict_lane,
            &prefix,
            device,
            reservation,
        );
        let hot = session.is_some();
        log::debug!(
            "分页 DP 检查点实际会话复用 volume={} continuous={hot}",
            prefix.base.volume_uuid
        );
        let usage = session
            .as_ref()
            .and_then(|session| session.first_group_usage());
        let mut volume = if let Some(session) = session {
            strict_transport
                .as_ref()
                .ok_or_else(|| catalog(bad()))?
                .require_unmodified_mount(device)?;
            session.resume_paged_checkpoint(device, reservation)?
        } else {
            LtfsVolume::mount_for_deferred_recovery(device, reservation)?
        };
        let current = volume.verified_deferred_recovery_index_construct()?;
        let mut physical_files = 0u64;
        volume.index().walk_files(|_, _| physical_files += 1);
        let added_files: u64 = members.iter().map(|(_, debt)| debt.added_files()).sum();
        let physical_checkpoint_files = if let Some(plan) = &plan {
            if current != plan.dp {
                return Err(TapeError::RecoveryRestricted {
                    reason: "分页原检查点发令结果未明".into(),
                });
            }
            Some(physical_files)
        } else {
            physical_files.checked_add(added_files)
        };
        if physical_checkpoint_files != Some(expected_files) {
            return Err(catalog(bad()));
        }
        let receipt = if let Some(plan) = plan {
            let body_witness =
                verify_body_after_checkpoint(&members, &volume, device, reservation)?;
            #[cfg(test)]
            after_body_reads()?;
            // Re-authorize original source after physical reads, before repair.
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                if published_authority_at(&tr, &members, route, epoch, reservation)
                    .await
                    .map_err(catalog)?
                    != authority
                {
                    return Err(catalog(bad()));
                }
                let raw = encode(&members, &plan).map_err(catalog)?;
                let saved = tr
                    .get(&key_for(leader), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .ok_or_else(|| catalog(bad()))?;
                let issue = tr
                    .get(&issue_key(leader), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .ok_or_else(|| catalog(bad()))?;
                if saved.as_ref() != raw {
                    return Err(catalog(bad()));
                }
                require_issue(leader, root, &raw, &issue).map_err(catalog)?;
            }
            if let Some(transport) = &strict_transport {
                transport.permit_mutations()?;
            }
            body_witness.check(device)?;
            volume.recover_completed_deferred_checkpoint(&RecordedDeferredCheckpoint {
                description: plan,
                reservation,
            })?
        } else {
            let recovery = checkpoint_common::recover_members(&member_refs(&members), &mut volume)?;
            // The existing cold restore admission callback runs after exact
            // original body SHA readback and immediately before WFM0. FDB's
            // independent network thread supports this scoped synchronous
            // authority recheck, without changing the ordinary PUT path.
            let mut admission = Ok(());
            let restored = if hot {
                volume.verify_retained_paged_checkpoint(recovery)?;
                #[cfg(test)]
                after_body_reads()?;
                true
            } else {
                volume.restore_deferred_body_with_admission(recovery, || {
                    if !admit() {
                        return false;
                    }
                    #[cfg(test)]
                    let hook = after_body_reads();
                    #[cfg(not(test))]
                    let hook = Ok(());
                    admission = hook.and_then(|()| {
                        // A synchronous device callback cannot yield to Tokio to
                        // replenish its cooperative budget. Limit unconstrained
                        // execution to this original bounded FDB recheck.
                        futures_executor::block_on(tokio::task::unconstrained(async {
                            let tr = self
                                .db
                                .create_trx()
                                .map_err(CatalogError::from)
                                .map_err(catalog)?;
                            if published_authority_at(&tr, &members, route, epoch, reservation)
                                .await
                                .map_err(catalog)?
                                != authority
                            {
                                return Err(catalog(bad()));
                            }
                            if tr
                                .get(&key_for(leader), false)
                                .await
                                .map_err(CatalogError::from)
                                .map_err(catalog)?
                                .is_some()
                                || tr
                                    .get(&issue_key(leader), false)
                                    .await
                                    .map_err(CatalogError::from)
                                    .map_err(catalog)?
                                    .is_some()
                            {
                                return Err(catalog(bad()));
                            }
                            if let Some(transport) = &strict_transport {
                                transport.permit_recovery_body_barrier()?;
                            }
                            Ok(())
                        }))
                    });
                    admission.is_ok()
                })?
            };
            admission?;
            if !restored {
                return Ok(None);
            }
            if !admit() {
                if hot {
                    retained.pending = save_retained_paged_session(volume, usage);
                }
                return Ok(None);
            }
            let prepared = if dp_only {
                volume.prepare_deferred_checkpoint(
                    crate::ltfs::label::ltfs_time_now(),
                    false,
                    false,
                )?
            } else {
                volume.prepare_deferred_full_checkpoint(crate::ltfs::label::ltfs_time_now())?
            };
            #[cfg(test)]
            let strict_guard = strict
                .then(|| volume.shared_checkpoint_issue_guard(&prepared))
                .transpose()?;
            let ordinary_fingerprint =
                volume.original_checkpoint_issue_fingerprint(&prepared, epoch)?;
            let fingerprint = ordinary_fingerprint;
            #[cfg(test)]
            let fingerprint = strict_guard
                .as_ref()
                .map_or(fingerprint, |guard| guard.fingerprint());
            let raw = encode(&members, prepared.description()).map_err(catalog)?;
            let issue = issue_value(leader, root, &raw, fingerprint);
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let fresh = original_at(&tr, leader).await.map_err(catalog)?;
            require_same_group(&members, &fresh).map_err(catalog)?;
            if published_authority_at(&tr, &fresh, route, epoch, reservation)
                .await
                .map_err(catalog)?
                != authority
            {
                return Err(catalog(bad()));
            }
            if tr
                .get(&key_for(leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .is_some()
                || tr
                    .get(&issue_key(leader), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
            {
                return Err(catalog(bad()));
            }
            #[cfg(test)]
            if let Some(guard) = &strict_guard {
                guard.check()?;
            }
            if volume.original_checkpoint_issue_fingerprint(&prepared, epoch)?
                != ordinary_fingerprint
            {
                return Err(TapeError::ReadIntegrity("分页原封存发令通道改变"));
            }
            // Foreground requests may arrive while preparation or the FDB
            // checks wait. Do not seal fresh background work after admission
            // has closed; the original successful body barrier stays valid.
            let admitted = self
                .checkpoint_turn_at(
                    &tr,
                    &leader.library_serial,
                    route,
                    leader.volume_id,
                    epoch,
                    dp_only,
                )
                .await
                .map_err(catalog)?
                && admit();
            let sealed = if admitted {
                tr.set(&key_for(leader), &raw);
                tr.set(&issue_key(leader), &issue);
                Self::commit_checkpoint_seal(tr).await.map_err(catalog)?
            } else {
                false
            };
            if !sealed {
                if hot {
                    retained.pending = save_retained_paged_session(volume, usage);
                }
                return Ok(None);
            }
            // Recheck the committed plan and current FDB authority just
            // before the first index mutation. Never use a cached writer.
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                if published_authority_at(&tr, &members, route, epoch, reservation)
                    .await
                    .map_err(catalog)?
                    != authority
                {
                    return Err(catalog(bad()));
                }
                if tr
                    .get(&key_for(leader), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .as_deref()
                    != Some(raw.as_slice())
                    || tr
                        .get(&issue_key(leader), false)
                        .await
                        .map_err(CatalogError::from)
                        .map_err(catalog)?
                        .as_deref()
                        != Some(issue.as_slice())
                {
                    return Err(catalog(bad()));
                }
            }
            #[cfg(test)]
            if let Some(guard) = &strict_guard {
                guard.check()?;
            }
            if volume.original_checkpoint_issue_fingerprint(&prepared, epoch)?
                != ordinary_fingerprint
            {
                return Err(TapeError::ReadIntegrity("分页原封存发令通道改变"));
            }
            if let Some(transport) = &strict_transport {
                transport.permit_mutations()?;
            }
            let sealed = SealedDeferredCheckpoint { prepared };
            if fresh_dp {
                let transport = strict_transport
                    .as_ref()
                    .expect("fresh DP checkpoint has strict lane");
                volume.commit_fresh_dp_checkpoint(&sealed, &mut retained.read_label, || {
                    transport.check()
                })?
            } else if retained.original_home_writer
                && self.fresh_sg_home_pair(device, &prefix, hot, dp_only)
            {
                volume.commit_paged_home_pair(&sealed, retained)?
            } else {
                volume.commit_sealed_deferred_checkpoint(&sealed)?
            }
        };
        if let Some(transport) = &strict_transport {
            transport.check()?;
        }
        volume.require_original_checkpoint_witness(&receipt)?;
        #[cfg(test)]
        let witness = if strict {
            let witness = volume.shared_verified_checkpoint_witness(&receipt)?;
            volume.verify_shared_checkpoint_vci(
                receipt.description(),
                receipt.dp_eod(),
                &witness,
            )?;
            Some(witness)
        } else {
            None
        };
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        let fresh = original_at(&tr, leader).await.map_err(catalog)?;
        require_same_group(&members, &fresh).map_err(catalog)?;
        let fresh_authority = published_authority_at(&tr, &fresh, route, epoch, reservation)
            .await
            .map_err(catalog)?;
        if fresh_authority != authority {
            return Err(catalog(bad()));
        }
        let raw = encode(&members, receipt.description()).map_err(catalog)?;
        let saved = tr
            .get(&key_for(leader), false)
            .await
            .map_err(CatalogError::from)
            .map_err(catalog)?
            .ok_or_else(|| catalog(bad()))?;
        let issue = tr
            .get(&issue_key(leader), false)
            .await
            .map_err(CatalogError::from)
            .map_err(catalog)?
            .ok_or_else(|| catalog(bad()))?;
        if saved.as_ref() != raw {
            return Err(catalog(bad()));
        }
        require_issue(leader, root, &raw, &issue).map_err(catalog)?;
        Box::pin(super::debt::frontier::paged::retire_prefix_at(
            &tr,
            &members,
            authority.prefix,
        ))
        .await
        .map_err(catalog)?;
        // All original groups' canonical rows were prepared and checked
        // against the same read version before retiring the active head.
        // Apply them only in the exact physical history/Q transaction.
        for migration in fresh_authority.migrations {
            migration.apply(&tr);
        }
        if receipt.file_count() != expected_files {
            return Err(catalog(bad()));
        }
        let history =
            completion_history(&members, receipt.description(), &raw, receipt.file_count())
                .map_err(catalog)?;
        active_volume::record_deferred_checkpoint_at(
            &tr,
            &leader.library_serial,
            receipt.description().base.into(),
            &history,
            added_files,
        )
        .await
        .map_err(catalog)?;
        for (evidence, _) in &members {
            let member = &evidence.admission.original;
            let (original, permit) = matching_at(&tr, &evidence.receipt)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(bad()))?;
            if original != *member {
                return Err(catalog(bad()));
            }
            maintenance::release(&tr, member.namespace, permit)
                .await
                .map_err(catalog)?
                .apply(&tr);
            super::super::super::super::clear(&tr, member);
        }
        volume_write_binding::record_deferred_append_tail_at(
            &tr,
            leader.namespace,
            epoch,
            receipt.description().dp.into(),
            receipt.dp_eod(),
        )
        .await
        .map_err(catalog)?;
        tr.set(
            &settled_key(leader),
            &settled_value(leader, &issue, receipt.dp_eod(), receipt.file_count()),
        );
        // Capture a fresh read version immediately before the final atomic
        // switch (no longer pin a version across mechanical recovery).
        #[cfg(test)]
        {
            *old_version = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .get_read_version()
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?;
        }
        volume.require_original_checkpoint_witness(&receipt)?;
        #[cfg(test)]
        if let Some(witness) = &witness {
            witness.check(device)?;
        }
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        #[cfg(test)]
        if lose_reply {
            return Err(catalog(CatalogError::Client(
                foundationdb::FdbError::from_code(1021),
            )));
        }
        let settled = SettledDeferredCheckpoint {
            description: receipt.description().clone(),
            reservation,
        };
        volume.finish_deferred_checkpoint(&settled)?;
        Ok(Some(settled.description().dp.into()))
    }
}
