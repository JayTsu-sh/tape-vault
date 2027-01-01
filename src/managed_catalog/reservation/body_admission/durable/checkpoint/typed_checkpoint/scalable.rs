//! One physical checkpoint followed by bounded original-group retirement.
//! The retained frontier and last Q fence append/maintenance.
use super::super::debt::frontier::paged::{self, CheckpointGroup, PagedPrefixProof};
use super::*;
use crate::ltfs::volume::VerifiedDeferredCheckpoint;
use crate::managed_catalog::reservation::body_admission::shared_records::{
    SharedCheckpointTransport, shared_physical_records,
};

const CURSOR_SUBTYPE: u8 = 30;
const PHYSICAL_DOMAIN: &[u8] = b"tape-rs/typed-common-physical/2";
const CURSOR_DOMAIN: &[u8] = b"tape-rs/typed-common-retirement/1";

pub(in super::super) fn cursor_key(leader: &ActiveFileIntent) -> Vec<u8> {
    record_key_for(leader, CURSOR_SUBTYPE)
}

fn root(prefix: &PagedPrefixProof) -> [u8; 32] {
    Sha256::new()
        .chain_update(if prefix.has_shared {
            b"tape-rs/typed-paged-prefix-checkpoint/shared/1".as_slice()
        } else {
            b"tape-rs/typed-paged-prefix-checkpoint/2".as_slice()
        })
        .chain_update(prefix.session.as_bytes())
        .chain_update(prefix.membership_root)
        .chain_update(prefix.scope)
        .chain_update(prefix.start.to_be_bytes())
        .chain_update(prefix.prefix)
        .chain_update(prefix.source_proof)
        .chain_update(prefix.group_count.to_be_bytes())
        .chain_update(prefix.files.to_be_bytes())
        .chain_update(prefix.bytes.to_be_bytes())
        .chain_update(prefix.end.to_be_bytes())
        .chain_update(prefix.after)
        .chain_update(prefix.after_uid.to_be_bytes())
        .finalize()
        .into()
}

fn plan_version(plan: &DeferredCheckpointDescription) -> u8 {
    if plan.updates_ip() {
        COMMON_VERSION
    } else {
        COMMON_DP_ONLY_VERSION
    }
}

fn require_plan(prefix: &PagedPrefixProof, plan: &DeferredCheckpointDescription) -> Result<()> {
    if (prefix.group_count < 2 && !prefix.has_shared)
        || prefix.group_count == 0
        || prefix.files == 0
        || plan.source_proof != prefix.source_proof
        || plan.after_view != prefix.after
        || ActiveIndexIdentity::from(plan.base) != prefix.base
        || plan.dp.volume_uuid != prefix.base.volume_uuid
        || plan.dp.incremental
        || plan.dp.sha256 == [0; 32]
        || plan.body_end != prefix.end
        || plan.dp.location.partition != prefix.base.location.partition
        || plan.dp.location.start_block.checked_sub(1) != Some(prefix.end)
        || prefix.base.generation.checked_add(1) != Some(plan.dp.generation)
        || (!plan.updates_ip() != plan.incremental_proof.is_some())
    {
        return Err(bad());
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
            return Err(bad());
        }
    }
    crate::ltfs::index::MetadataChange {
        modify_time: Some(plan.update_time.clone()),
        ..Default::default()
    }
    .validate()
    .map_err(|_| bad())
}

fn encoded_plan(
    prefix: &PagedPrefixProof,
    plan: &DeferredCheckpointDescription,
) -> Result<Vec<u8>> {
    require_plan(prefix, plan)?;
    Ok(encode_raw_plan(
        &prefix.first_leader,
        plan_version(plan),
        plan,
    ))
}

fn history(
    prefix: &PagedPrefixProof,
    plan: &DeferredCheckpointDescription,
    raw: &[u8],
    files: u64,
) -> active_volume::DeferredCheckpointHistory {
    let leader = &prefix.first_leader;
    active_volume::DeferredCheckpointHistory {
        operation: leader.operation_id,
        namespace: leader.namespace,
        request_epoch: leader.request_epoch,
        scan: leader.volume_scan_id,
        source_proof: prefix.source_proof,
        plan_sha: Sha256::digest(raw).into(),
        ip_sha: plan.ip_sha256,
        index: plan.dp.into(),
        file_count: files,
    }
}

#[derive(Clone)]
struct IssuedPlan {
    plan: DeferredCheckpointDescription,
    raw: Vec<u8>,
    issue: Vec<u8>,
}

async fn issued_at(tr: &Transaction, prefix: &PagedPrefixProof) -> Result<Option<IssuedPlan>> {
    let leader = &prefix.first_leader;
    let (raw, issue) = futures_util::try_join!(
        tr.get(&key_for(leader), false),
        tr.get(&issue_key(leader), false),
    )?;
    match (raw, issue) {
        (None, None) => Ok(None),
        (Some(raw), Some(issue)) => {
            let plan = parse_raw_plan(leader, &raw)?;
            if encoded_plan(prefix, &plan)? != raw.as_ref() {
                return Err(bad());
            }
            require_issue(leader, root(prefix), &raw, &issue)?;
            Ok(Some(IssuedPlan {
                plan,
                raw: raw.to_vec(),
                issue: issue.to_vec(),
            }))
        }
        _ => Err(bad()),
    }
}

/// Immutable seal stored only after actual DP/VCI and tail readback.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PhysicalSeal {
    eod: u64,
    files: u64,
}

impl PhysicalSeal {
    fn encode(&self, prefix: &PagedPrefixProof, issued: &IssuedPlan) -> Result<Vec<u8>> {
        if self.eod <= issued.plan.dp.location.start_block
            || self.files < prefix.files
            || self.files == 0
        {
            return Err(bad());
        }
        Ok(keyed(
            PHYSICAL_DOMAIN,
            &common_settlement_key(&prefix.first_leader),
            &[
                root(prefix).as_slice(),
                Sha256::digest(&issued.raw).as_slice(),
                Sha256::digest(&issued.issue).as_slice(),
                &self.eod.to_be_bytes(),
                &self.files.to_be_bytes(),
            ]
            .concat(),
        ))
    }

    fn decode(prefix: &PagedPrefixProof, issued: &IssuedPlan, raw: &[u8]) -> Result<Self> {
        if raw.len() != 144 {
            return Err(bad());
        }
        let seal = Self {
            eod: read_u64(&raw[128..136]),
            files: read_u64(&raw[136..144]),
        };
        if seal.encode(prefix, issued)? != raw {
            return Err(bad());
        }
        Ok(seal)
    }
}

fn cursor_value(leader: &ActiveFileIntent, raw: &[u8], ordinal: u64) -> Vec<u8> {
    keyed(
        CURSOR_DOMAIN,
        &cursor_key(leader),
        &[Sha256::digest(raw).as_slice(), &ordinal.to_be_bytes()].concat(),
    )
}

struct Retirement {
    physical: PhysicalSeal,
    raw: Vec<u8>,
    next: u64,
}

async fn retirement_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    issued: &IssuedPlan,
) -> Result<Option<Retirement>> {
    let leader = &prefix.first_leader;
    let (raw, cursor) = futures_util::try_join!(
        tr.get(&common_settlement_key(leader), false),
        tr.get(&cursor_key(leader), false),
    )?;
    match (raw, cursor) {
        (None, None) => Ok(None),
        (Some(raw), Some(cursor)) => {
            let physical = PhysicalSeal::decode(prefix, issued, &raw)?;
            if cursor.len() != 72 {
                return Err(bad());
            }
            let next = read_u64(&cursor[64..72]);
            if next > prefix.group_count || cursor_value(leader, &raw, next) != cursor.as_ref() {
                return Err(bad());
            }
            Ok(Some(Retirement {
                physical,
                raw: raw.to_vec(),
                next,
            }))
        }
        _ => Err(bad()),
    }
}

async fn writer_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<()> {
    writer_for_ip_at(tr, prefix, route, epoch, reservation, None).await
}

async fn writer_for_ip_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
    maintenance: Option<&[u8]>,
) -> Result<()> {
    let leader = &prefix.first_leader;
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &leader.library_serial,
        route,
        epoch,
        leader.volume_id,
        reservation,
    )
    .await?;
    volume_write_binding::require_execution_at(tr, namespace, leader.volume_id, epoch).await?;
    if namespace != leader.namespace
        || active_volume::ordinary_recovery_active(tr, leader.volume_id).await?
        || tr
            .get(
                &active_volume::deferred_maintenance_key(leader.volume_id),
                false,
            )
            .await?
            .as_deref()
            != maintenance
    {
        return Err(bad());
    }
    Ok(())
}

/// Point proof of the unchanged active prefix and original writer. Each
/// member is authenticated in its own bounded original-group transaction.
pub(in super::super) async fn active_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<u64> {
    writer_at(tr, prefix, route, epoch, reservation).await?;
    let leader = &prefix.first_leader;
    if paged::checkpoint_head_at(tr, leader).await? != *prefix
        || tr.get(&settled_key(leader), false).await?.is_some()
    {
        return Err(bad());
    }
    let (scan, current) =
        active_volume::observed_at(tr, &leader.library_serial, leader.volume_id).await?;
    if scan.id != leader.volume_scan_id
        || current != prefix.base
        || active_volume::deferred_ip_debt_at(tr, leader.volume_id)
            .await?
            .is_some_and(|debt| debt != current)
    {
        return Err(bad());
    }
    active_volume::require_checkpoint_target_unoccupied_at(tr, current).await?;
    for key in [
        active_batch::batch_key(leader.volume_id, leader.volume_generation),
        active_batch::prepared_batch_key(leader.volume_id, leader.volume_generation),
    ] {
        if tr.get(&key, false).await?.is_some() {
            return Err(bad());
        }
    }
    control::node_attempts::require_no_node_pending_at(tr, leader.volume_id).await?;
    active_volume::file_count_at(tr, &leader.library_serial, leader.volume_id)
        .await?
        .checked_add(prefix.files)
        .ok_or_else(bad)
}

async fn require_issued_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    expected: &IssuedPlan,
) -> Result<()> {
    let fresh = issued_at(tr, prefix).await?.ok_or_else(bad)?;
    if fresh.raw != expected.raw || fresh.issue != expected.issue {
        return Err(bad());
    }
    Ok(())
}

async fn require_settled_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    issued: &IssuedPlan,
    seal: &PhysicalSeal,
) -> Result<active_volume::DeferredCheckpointHistory> {
    paged::require_confirmed_archive_at(tr, &prefix.first_leader, prefix).await?;
    let expected = history(prefix, &issued.plan, &issued.raw, seal.files);
    let saved = active_volume::deferred_checkpoint_history_at(tr, expected.index)
        .await?
        .ok_or_else(bad)?;
    if saved != expected
        || tr
            .get(&settled_key(&prefix.first_leader), false)
            .await?
            .as_deref()
            != Some(
                settled_value(&prefix.first_leader, &issued.issue, seal.eod, seal.files).as_slice(),
            )
    {
        return Err(bad());
    }
    Ok(saved)
}

/// A retired member is canonical even while the final group still holds Q.
/// Bind its own immutable marker to the confirmed prefix and committed cursor,
/// independently of final observed history.
pub(in super::super) async fn retired_group_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
) -> Result<Option<Vec<(DurableBodyEvidence, IndexDebt)>>> {
    let (prefix, ordinal) = paged::checkpoint_prefix_for_member_at(tr, original).await?;
    if prefix.group_count < 2 {
        return Ok(None);
    }
    require_retired_position_at(tr, &prefix, ordinal, false).await?;
    let (members, confirmed, position) =
        paged::checkpoint_group_for_member_at(tr, original, true).await?;
    if confirmed != prefix || position != ordinal {
        return Err(bad());
    }
    require_retired_members_at(tr, &members).await?;
    Ok(Some(members))
}

// Authenticate a retired shared group without loading its own logical
// rows again (the shared original loader uses this during read/replay).
pub(in crate::managed_catalog::reservation::body_admission) async fn require_shared_retired_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    group: Uuid,
    archived_receipt: bool,
) -> Result<bool> {
    let Some((prefix, ordinal)) = paged::shared_member_identity_at(tr, original, group).await?
    else {
        return Ok(false);
    };
    if !prefix.has_shared || prefix.group_count == 0 {
        return Err(bad());
    }
    require_retired_position_at(tr, &prefix, ordinal, archived_receipt).await?;
    Ok(true)
}

async fn require_retired_position_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    ordinal: u64,
    archived_receipt: bool,
) -> Result<()> {
    let issued = issued_at(tr, prefix).await?.ok_or_else(bad)?;
    let retirement = retirement_at(tr, prefix, &issued).await?.ok_or_else(bad)?;
    if ordinal >= retirement.next {
        return Err(bad());
    }
    if retirement.next == prefix.group_count {
        let history = require_settled_at(tr, prefix, &issued, &retirement.physical).await?;
        if archived_receipt {
            // The caller proved the queried member's source was reclaimed.
            // Match the immutable DP generation and the exact settlement.
            let (kind, index) = Box::pin(active_volume::history_at(
                tr,
                &prefix.first_leader.library_serial,
                history.index.volume_uuid,
                history.index.generation,
            ))
            .await?;
            if kind != active_volume::IndexKind::DeferredCheckpoint(history.operation)
                || index != history.index
            {
                return Err(bad());
            }
        } else if active_volume::observed_copy_index_at(
            tr,
            &prefix.first_leader.library_serial,
            history.index.volume_uuid,
            history.index.generation,
        )
        .await?
            != Some(history.index)
        {
            return Err(bad());
        }
    } else {
        if archived_receipt {
            return Err(bad());
        }
        let leader = &prefix.first_leader;
        let (scan, observed) =
            active_volume::observed_at(tr, &leader.library_serial, leader.volume_id).await?;
        if paged::checkpoint_head_at(tr, leader).await? != *prefix
            || scan.id != leader.volume_scan_id
            || observed != prefix.base
            || tr.get(&settled_key(leader), false).await?.is_some()
        {
            return Err(bad());
        }
    }
    Ok(())
}

pub(super) async fn require_history_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    raw: &[u8],
    expected: &active_volume::DeferredCheckpointHistory,
) -> Result<bool> {
    let (prefix, position) = paged::checkpoint_prefix_for_member_at(tr, original).await?;
    if position != 0
        || prefix.first_leader != *original
        || (prefix.group_count < 2 && !prefix.has_shared)
        || prefix.group_count == 0
    {
        return Err(bad());
    }
    let issued = issued_at(tr, &prefix).await?.ok_or_else(bad)?;
    let retirement = retirement_at(tr, &prefix, &issued).await?.ok_or_else(bad)?;
    if retirement.next != prefix.group_count
        || issued.raw != raw
        || require_settled_at(tr, &prefix, &issued, &retirement.physical).await? != *expected
    {
        return Err(bad());
    }
    Ok(prefix.has_shared)
}

fn verify_checkpoint_group(
    group: &CheckpointGroup,
    volume: &LtfsVolume<'_>,
    device: &dyn ScsiTransport,
    reservation: ReservationKey,
) -> TapeResult<BodyReadWitness> {
    match group {
        CheckpointGroup::Typed(members) => {
            verify_body_after_checkpoint(members, volume, device, reservation)
        }
        CheckpointGroup::Shared(shared) => {
            let handle = device
                .guarded_handle_id()
                .ok_or(TapeError::ReadIntegrity("分页共享原设备通道缺失"))?;
            let _lane = device.pin_guarded_lane(Some(handle))?;
            let mut witness = BodyReadWitness {
                handle,
                execution: device
                    .execution_guard()
                    .ok_or(TapeError::ReadIntegrity("分页共享原执行许可缺失"))?,
                medium: crate::scsi::transport::shared_medium_evidence(device)?,
                session: device
                    .session_epoch()
                    .ok_or(TapeError::ReadIntegrity("分页共享原设备代次缺失"))?,
            };
            let drive = TapeDrive::new(device);
            let mut buffer = crate::scsi::buffer::TransferBuffer::new(volume.block_size() as usize);
            let records = shared_physical_records(shared.plan(), shared.proof())?;
            if records.is_empty() || shared.plan().index().volume_uuid != volume.label().volume_uuid
            {
                return Err(TapeError::ReadIntegrity("分页共享原记录范围不同"));
            }
            witness.check(device)?;
            crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
            drive.deferred_locate(1, Some(shared.plan().start_block()))?;
            witness.session = witness
                .session
                .checked_add(1)
                .ok_or(TapeError::ReadIntegrity("分页共享原定位代次溢出"))?;
            witness.check(device)?;
            drive.deferred_position(1, shared.plan().start_block())?;
            for (extent, digest) in records {
                if extent.partition != volume.label().data_partition
                    || extent.byte_count > u64::from(volume.block_size())
                {
                    return Err(TapeError::ReadIntegrity("分页共享原记录范围不同"));
                }
                let bytes = &mut buffer.as_mut_slice()[..extent.byte_count as usize];
                drive.deferred_read_record(bytes)?;
                drive.deferred_position(1, extent.start_block + 1)?;
                if <[u8; 32]>::from(Sha256::digest(bytes)) != digest {
                    return Err(TapeError::ReadIntegrity("分页共享原记录回读摘要不同"));
                }
            }
            crate::scsi::reservation::verify_holder_without_ua_retry(device, reservation)?;
            witness.check(device)?;
            Ok(witness)
        }
    }
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn fixture_joint_plan(
        &self,
        member: &ActiveFileIntent,
    ) -> DeferredCheckpointDescription {
        let tr = self.db.create_trx().unwrap();
        let (prefix, _) = paged::checkpoint_prefix_for_member_at(&tr, member)
            .await
            .unwrap();
        let issued = issued_at(&tr, &prefix).await.unwrap().unwrap();
        assert!(issued.plan.updates_ip());
        issued.plan
    }

    /// Read the exact archived heterogeneous prefix under the retained
    /// strict lane before authorizing same-generation IP catch-up.
    pub(in super::super) async fn verify_paged_shared_prefix_for_ip<'a>(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        base: ActiveIndexIdentity,
        plan_sha: [u8; 32],
        maintenance: Option<&[u8]>,
        transport: &'a SharedCheckpointTransport<'_>,
    ) -> TapeResult<(u64, LtfsVolume<'a>)> {
        let (prefix, issued, physical) = {
            let tr = self.scalable_tr()?;
            let history = active_volume::deferred_checkpoint_history_at(&tr, base)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(bad()))?;
            if history.plan_sha != plan_sha || history.ip_sha != [0; 32] || base.incremental {
                return Err(catalog(bad()));
            }
            let original_key = record_key_for_identity(
                history.namespace,
                base.volume_uuid,
                history.request_epoch,
                history.operation,
                super::super::super::SUBTYPE,
            );
            let leader = if let Some(raw) = tr
                .get(&original_key, false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
            {
                DurableBodyEvidence::decode_for_key(
                    history.namespace,
                    base.volume_uuid,
                    history.request_epoch,
                    history.operation,
                    &raw,
                )
                .map_err(catalog)?
                .admission
                .original
            } else {
                super::super::super::super::shared_records::load_original_member_identity_at(
                    &tr,
                    history.namespace,
                    base.volume_uuid,
                    history.request_epoch,
                    history.operation,
                )
                .await
                .map_err(catalog)?
            };
            let leader = &leader;
            let (prefix, ordinal) = paged::checkpoint_prefix_for_member_at(&tr, leader)
                .await
                .map_err(catalog)?;
            if ordinal != 0
                || prefix.first_leader != *leader
                || leader.library_serial != serial
                || leader.volume_scan_id != history.scan
                || !prefix.has_shared
            {
                return Err(catalog(bad()));
            }
            writer_for_ip_at(&tr, &prefix, route, epoch, reservation, maintenance)
                .await
                .map_err(catalog)?;
            let issued = issued_at(&tr, &prefix)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(bad()))?;
            let retirement = retirement_at(&tr, &prefix, &issued)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(bad()))?;
            if retirement.next != prefix.group_count
                || require_settled_at(&tr, &prefix, &issued, &retirement.physical)
                    .await
                    .map_err(catalog)?
                    != history
            {
                return Err(catalog(bad()));
            }
            (prefix, issued, retirement.physical)
        };
        let mut mounted = LtfsVolume::mount_for_deferred_recovery(transport, reservation)?;
        if mounted.verified_deferred_recovery_index_construct()? != issued.plan.dp
            || mounted.recovery().dp.eod != physical.eod
        {
            return Err(TapeError::ReadIntegrity("分页共享原 IP 追平 DP 或卷尾改变"));
        }
        transport.check()?;
        for ordinal in 0..prefix.group_count {
            let group = {
                let tr = self.scalable_tr()?;
                writer_for_ip_at(&tr, &prefix, route, epoch, reservation, maintenance)
                    .await
                    .map_err(catalog)?;
                require_issued_at(&tr, &prefix, &issued)
                    .await
                    .map_err(catalog)?;
                require_settled_at(&tr, &prefix, &issued, &physical)
                    .await
                    .map_err(catalog)?;
                let group = paged::checkpoint_any_group_at(
                    &tr,
                    &prefix.first_leader,
                    ordinal,
                    &prefix,
                    true,
                )
                .await
                .map_err(catalog)?;
                match &group {
                    CheckpointGroup::Typed(members) => require_retired_members_at(&tr, members)
                        .await
                        .map_err(catalog)?,
                    CheckpointGroup::Shared(shared) => {
                        shared.require_retired_at(&tr).await.map_err(catalog)?
                    }
                }
                group
            };
            transport.check()?;
            verify_checkpoint_group(&group, &mounted, transport, reservation)?.check(transport)?;
        }
        transport.check()?;
        mounted.retain_deferred_mount_after_shared_reads(transport)?;
        Ok((physical.eod, mounted))
    }

    fn scalable_tr(&self) -> TapeResult<Transaction> {
        self.db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(catalog)
    }

    async fn scalable_group(
        &self,
        prefix: &PagedPrefixProof,
        ordinal: u64,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        keys: &mut std::collections::HashSet<Vec<u8>>,
    ) -> TapeResult<CheckpointGroup> {
        let tr = self.scalable_tr()?;
        let leader = &prefix.first_leader;
        active_at(&tr, prefix, route, epoch, reservation)
            .await
            .map_err(catalog)?;
        let group = paged::checkpoint_any_group_at(&tr, leader, ordinal, prefix, false)
            .await
            .map_err(catalog)?;
        let original = match &group {
            CheckpointGroup::Typed(members) => {
                &members
                    .first()
                    .ok_or_else(|| catalog(bad()))?
                    .0
                    .admission
                    .original
            }
            CheckpointGroup::Shared(shared) => shared
                .plan()
                .members()
                .first()
                .ok_or_else(|| catalog(bad()))?
                .intent(),
        };
        if original != leader {
            for key in [
                key_for(original),
                issue_key(original),
                settled_key(original),
                common_settlement_key(original),
                cursor_key(original),
            ] {
                if tr
                    .get(&key, false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
                {
                    return Err(catalog(bad()));
                }
            }
        }
        match &group {
            CheckpointGroup::Typed(_) => {
                let migration = Box::pin(typed::prepare_checkpoint_migration_at(
                    &tr,
                    original,
                    route,
                    epoch,
                    reservation,
                ))
                .await
                .map_err(catalog)?;
                if migration.mutation_keys_and_bytes(keys).map_err(catalog)?
                    > MAX_ATOMIC_TYPED_MIGRATION_BYTES
                {
                    return Err(catalog(CatalogError::Invalid("分页原组目录预算超限")));
                }
            }
            CheckpointGroup::Shared(shared) => {
                if !prefix.has_shared {
                    return Err(catalog(bad()));
                }
                for key in shared.publication_keys().map_err(catalog)? {
                    if !keys.insert(key) {
                        return Err(catalog(bad()));
                    }
                }
            }
        }
        Ok(group)
    }

    /// Materialize one original group only after physical confirmation.
    /// Leave the final Q until archive, history and actual tail are stored
    /// in the last group's transaction.
    async fn finish_scalable_retirement(
        &self,
        prefix: &PagedPrefixProof,
        issued: &IssuedPlan,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        #[cfg(test)] stop_after_one: bool,
        #[cfg(test)] lose_reply: bool,
    ) -> TapeResult<ActiveIndexIdentity> {
        let leader = &prefix.first_leader;
        loop {
            let tr = self.scalable_tr()?;
            writer_at(&tr, prefix, route, epoch, reservation)
                .await
                .map_err(catalog)?;
            require_issued_at(&tr, prefix, issued)
                .await
                .map_err(catalog)?;
            let retirement = retirement_at(&tr, prefix, issued)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(bad()))?;
            if retirement.next == prefix.group_count {
                require_settled_at(&tr, prefix, issued, &retirement.physical)
                    .await
                    .map_err(catalog)?;
                let (_, observed) =
                    active_volume::observed_at(&tr, &leader.library_serial, leader.volume_id)
                        .await
                        .map_err(catalog)?;
                if observed != ActiveIndexIdentity::from(issued.plan.dp) {
                    return Err(catalog(bad()));
                }
                require_available(&tr, leader, None, true)
                    .await
                    .map_err(catalog)?;
                return Ok(issued.plan.dp.into());
            }
            let files = active_at(&tr, prefix, route, epoch, reservation)
                .await
                .map_err(catalog)?;
            if files != retirement.physical.files {
                return Err(catalog(bad()));
            }
            // The cursor is advanced only by an atomic preceding migration.
            if retirement.next != 0 {
                let previous =
                    paged::checkpoint_any_group_at(&tr, leader, retirement.next - 1, prefix, true)
                        .await
                        .map_err(catalog)?;
                match previous {
                    CheckpointGroup::Typed(members) => require_retired_members_at(&tr, &members)
                        .await
                        .map_err(catalog)?,
                    CheckpointGroup::Shared(shared) => {
                        shared.require_retired_at(&tr).await.map_err(catalog)?
                    }
                }
            }
            let group = paged::checkpoint_any_group_at(&tr, leader, retirement.next, prefix, false)
                .await
                .map_err(catalog)?;
            match group {
                CheckpointGroup::Typed(group) => {
                    let original = &group
                        .first()
                        .ok_or_else(|| catalog(bad()))?
                        .0
                        .admission
                        .original;
                    let migration = Box::pin(typed::prepare_checkpoint_migration_at(
                        &tr,
                        original,
                        route,
                        epoch,
                        reservation,
                    ))
                    .await
                    .map_err(catalog)?;
                    if migration
                        .mutation_keys_and_bytes(&mut Default::default())
                        .map_err(catalog)?
                        > MAX_ATOMIC_TYPED_MIGRATION_BYTES
                    {
                        return Err(catalog(CatalogError::Invalid("分页原组目录预算超限")));
                    }
                    migration.apply(&tr);
                    for (evidence, _) in &group {
                        let member = &evidence.admission.original;
                        let (saved, permit) = matching_at(&tr, &evidence.receipt)
                            .await
                            .map_err(catalog)?
                            .ok_or_else(|| catalog(bad()))?;
                        if saved != *member {
                            return Err(catalog(bad()));
                        }
                        maintenance::release(&tr, member.namespace, permit)
                            .await
                            .map_err(catalog)?
                            .apply(&tr);
                        super::super::super::super::super::clear(&tr, member);
                    }
                }
                CheckpointGroup::Shared(shared) => shared.retire_at(&tr).await.map_err(catalog)?,
            }
            let next = retirement
                .next
                .checked_add(1)
                .ok_or_else(|| catalog(bad()))?;
            let final_group = next == prefix.group_count;
            if final_group {
                // The head must never hide an extraneous original Q.
                if !super::super::super::super::super::volume_reservations_empty(
                    &tr,
                    leader.volume_id,
                    leader.volume_generation,
                )
                .await
                .map_err(catalog)?
                    || !read_page(
                        &tr,
                        &volume_prefix_for(leader.namespace, leader.volume_id),
                        None,
                        1,
                        false,
                    )
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .items
                    .is_empty()
                {
                    return Err(catalog(bad()));
                }
                paged::archive_confirmed_prefix_at(&tr, leader, prefix)
                    .await
                    .map_err(catalog)?;
                active_volume::record_deferred_checkpoint_at(
                    &tr,
                    &leader.library_serial,
                    prefix.base,
                    &history(prefix, &issued.plan, &issued.raw, files),
                    prefix.files,
                )
                .await
                .map_err(catalog)?;
                volume_write_binding::record_deferred_append_tail_at(
                    &tr,
                    leader.namespace,
                    epoch,
                    issued.plan.dp.into(),
                    retirement.physical.eod,
                )
                .await
                .map_err(catalog)?;
                tr.set(
                    &settled_key(leader),
                    &settled_value(leader, &issued.issue, retirement.physical.eod, files),
                );
            }
            tr.set(
                &cursor_key(leader),
                &cursor_value(leader, &retirement.raw, next),
            );
            // Manual commit: a domain error cannot persist a subset of these
            // canonical rows, original Q clears or cursor advance.
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            #[cfg(test)]
            if (stop_after_one && !final_group) || (lose_reply && final_group) {
                return Err(catalog(CatalogError::Client(
                    foundationdb::FdbError::from_code(1021),
                )));
            }
            if final_group {
                return Ok(issued.plan.dp.into());
            }
        }
    }
}

impl ManagedCatalog {
    async fn verify_scalable_claims(&self, prefix: &PagedPrefixProof) -> TapeResult<()> {
        for reverse in [false, true] {
            let mut after = None;
            let mut total = 0u64;
            loop {
                let tr = self.scalable_tr()?;
                let (next, count) = paged::validate_checkpoint_claim_page_at(
                    &tr,
                    prefix,
                    reverse,
                    after.as_deref(),
                )
                .await
                .map_err(catalog)?;
                total = total.checked_add(count).ok_or_else(|| catalog(bad()))?;
                if total > prefix.files {
                    return Err(catalog(bad()));
                }
                if next.is_none() {
                    break;
                }
                if next == after {
                    return Err(catalog(bad()));
                }
                after = next;
            }
            if total != prefix.files {
                return Err(catalog(bad()));
            }
        }
        Ok(())
    }

    /// Seal the device-verified physical result before any member's Q
    /// can retire. A subsequent caller needs no device access to continue.
    async fn confirm_scalable_physical(
        &self,
        prefix: &PagedPrefixProof,
        issued: &IssuedPlan,
        volume: &LtfsVolume<'_>,
        receipt: &VerifiedDeferredCheckpoint,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
    ) -> TapeResult<()> {
        let tr = self.scalable_tr()?;
        let files = active_at(&tr, prefix, route, epoch, reservation)
            .await
            .map_err(catalog)?;
        require_issued_at(&tr, prefix, issued)
            .await
            .map_err(catalog)?;
        if files != receipt.file_count()
            || *receipt.description() != issued.plan
            || retirement_at(&tr, prefix, issued)
                .await
                .map_err(catalog)?
                .is_some()
        {
            return Err(catalog(bad()));
        }
        let physical = PhysicalSeal {
            eod: receipt.dp_eod(),
            files,
        };
        let raw = physical.encode(prefix, issued).map_err(catalog)?;
        let leader = &prefix.first_leader;
        tr.set(&common_settlement_key(leader), &raw);
        tr.set(&cursor_key(leader), &cursor_value(leader, &raw, 0));
        volume.require_original_checkpoint_witness(receipt)?;
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        Ok(())
    }

    async fn verify_scalable_unissued_at(
        &self,
        prefix: &PagedPrefixProof,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        expected_files: u64,
    ) -> TapeResult<()> {
        let tr = self.scalable_tr()?;
        if active_at(&tr, prefix, route, epoch, reservation)
            .await
            .map_err(catalog)?
            != expected_files
            || issued_at(&tr, prefix).await.map_err(catalog)?.is_some()
            || tr
                .get(&common_settlement_key(&prefix.first_leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .is_some()
            || tr
                .get(&cursor_key(&prefix.first_leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .is_some()
        {
            return Err(catalog(bad()));
        }
        Ok(())
    }

    /// Physical stage. Read and authenticate original groups separately
    /// while the exact published head stays unchanged. Only the recovered
    /// LTFS working index and its extent hashes span the entire prefix.
    async fn run_scalable_physical(
        &self,
        prefix: &PagedPrefixProof,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        dp_only: bool,
        retained: &mut crate::ltfs::volume::PagedCheckpointSession,
        mut admit: impl FnMut() -> bool,
    ) -> TapeResult<Option<IssuedPlan>> {
        let (expected_files, recorded) = {
            let tr = self.scalable_tr()?;
            let files = active_at(&tr, prefix, route, epoch, reservation)
                .await
                .map_err(catalog)?;
            let recorded = issued_at(&tr, prefix).await.map_err(catalog)?;
            if tr
                .get(&common_settlement_key(&prefix.first_leader), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .is_some()
                || tr
                    .get(&cursor_key(&prefix.first_leader), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
            {
                return Err(catalog(bad()));
            }
            (files, recorded)
        };
        if recorded.is_none() && !admit() {
            return Ok(None);
        }
        self.verify_scalable_claims(prefix).await?;
        // A fresh DP-only checkpoint can retain its verified old IP and
        // body evidence only when the current lane proves every command
        // transition. This applies to ordinary qualified SG lanes too;
        // unsupported ordinary lanes keep the independent recovery path.
        let strict_lane = can_reuse_checkpoint_lane(
            device,
            recorded.is_none(),
            dp_only,
            retained.pending.is_some(),
        );
        let fresh_dp = strict_lane && dp_only;
        let strict = (prefix.has_shared || strict_lane)
            .then(|| SharedCheckpointTransport::new(device))
            .transpose()?;
        let device: &dyn ScsiTransport = strict
            .as_ref()
            .map_or(device, |transport| transport as &dyn ScsiTransport);
        let (handle, _lane) = crate::scsi::transport::pin_recovery_lane(device)?;
        let session = take_retained_paged_session(
            &mut retained.pending,
            strict_lane,
            prefix,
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
            strict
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
        let mut keys = std::collections::HashSet::new();
        let mut initial_witness = BodyReadWitness {
            handle,
            execution: device
                .execution_guard()
                .ok_or(TapeError::ReadIntegrity("分页原执行许可缺失"))?,
            session: device
                .session_epoch()
                .ok_or(TapeError::ReadIntegrity("分页原设备代次缺失"))?,
            medium: device.medium_change_token(),
        };
        let (receipt, issued) = if let Some(issued) = recorded {
            if current != issued.plan.dp || physical_files != expected_files {
                return Err(TapeError::RecoveryRestricted {
                    reason: "分页原检查点发令结果未明".into(),
                });
            }
            // Re-read actual original body hashes, one bounded group at a
            // time. Retain the exact guarded lane through every FDB await.
            for ordinal in 0..prefix.group_count {
                let members = self
                    .scalable_group(prefix, ordinal, route, epoch, reservation, &mut keys)
                    .await?;
                initial_witness.check(device)?;
                initial_witness = verify_checkpoint_group(&members, &volume, device, reservation)?;
            }
            {
                let tr = self.scalable_tr()?;
                if active_at(&tr, prefix, route, epoch, reservation)
                    .await
                    .map_err(catalog)?
                    != expected_files
                {
                    return Err(catalog(bad()));
                }
                require_issued_at(&tr, prefix, &issued)
                    .await
                    .map_err(catalog)?;
            }
            initial_witness.check(device)?;
            if let Some(transport) = &strict {
                transport.permit_mutations()?;
            }
            let receipt =
                volume.recover_completed_deferred_checkpoint(&RecordedDeferredCheckpoint {
                    description: issued.plan.clone(),
                    reservation,
                })?;
            (receipt, issued)
        } else {
            if ActiveIndexIdentity::from(current) != prefix.base
                || physical_files.checked_add(prefix.files) != Some(expected_files)
            {
                return Err(catalog(bad()));
            }
            let mut working = volume.index().clone();
            let mut bodies = Vec::new();
            for ordinal in 0..prefix.group_count {
                let members = self
                    .scalable_group(prefix, ordinal, route, epoch, reservation, &mut keys)
                    .await?;
                initial_witness.check(device)?;
                working = match members {
                    CheckpointGroup::Typed(members) => checkpoint_common::replay_paged_group(
                        &members,
                        prefix.base,
                        working,
                        &mut bodies,
                    )
                    .map_err(catalog)?,
                    CheckpointGroup::Shared(shared) => {
                        bodies.extend(shared_physical_records(shared.plan(), shared.proof())?);
                        shared.replay(working).map_err(catalog)?
                    }
                };
            }
            let recovery = checkpoint_common::finish_paged_recovery(
                prefix.base,
                working,
                bodies,
                prefix.end,
                prefix.source_proof,
                prefix.after,
            )
            .map_err(catalog)?;
            let mut admission = Ok(());
            let restored = if hot {
                volume.verify_retained_paged_checkpoint(recovery)?;
                self.verify_scalable_unissued_at(prefix, route, epoch, reservation, expected_files)
                    .await?;
                true
            } else {
                volume.restore_deferred_body_with_admission(recovery, || {
                    if !admit() {
                        return false;
                    }
                    admission = futures_executor::block_on(tokio::task::unconstrained(
                        self.verify_scalable_unissued_at(
                            prefix,
                            route,
                            epoch,
                            reservation,
                            expected_files,
                        ),
                    ));
                    if admission.is_ok()
                        && let Some(transport) = &strict
                    {
                        admission = transport.permit_recovery_body_barrier();
                    }
                    admission.is_ok()
                })?
            };
            admission?;
            if !restored || !admit() {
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
            let fingerprint = volume.original_checkpoint_issue_fingerprint(&prepared, epoch)?;
            let raw = encoded_plan(prefix, prepared.description()).map_err(catalog)?;
            let leader = &prefix.first_leader;
            let issue = issue_value(leader, root(prefix), &raw, fingerprint);
            let issued = IssuedPlan {
                plan: prepared.description().clone(),
                raw,
                issue,
            };
            let tr = self.scalable_tr()?;
            if active_at(&tr, prefix, route, epoch, reservation)
                .await
                .map_err(catalog)?
                != expected_files
                || issued_at(&tr, prefix).await.map_err(catalog)?.is_some()
            {
                return Err(catalog(bad()));
            }
            if volume.original_checkpoint_issue_fingerprint(&prepared, epoch)? != fingerprint {
                return Err(TapeError::ReadIntegrity("分页原封存发令通道改变"));
            }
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
                tr.set(&key_for(leader), &issued.raw);
                tr.set(&issue_key(leader), &issued.issue);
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
            {
                let tr = self.scalable_tr()?;
                if active_at(&tr, prefix, route, epoch, reservation)
                    .await
                    .map_err(catalog)?
                    != expected_files
                {
                    return Err(catalog(bad()));
                }
                require_issued_at(&tr, prefix, &issued)
                    .await
                    .map_err(catalog)?;
            }
            if volume.original_checkpoint_issue_fingerprint(&prepared, epoch)? != fingerprint {
                return Err(TapeError::ReadIntegrity("分页原封存发令通道改变"));
            }
            if let Some(transport) = &strict {
                transport.permit_mutations()?;
            }
            let sealed = SealedDeferredCheckpoint { prepared };
            let receipt = if fresh_dp {
                let transport = strict
                    .as_ref()
                    .expect("fresh DP checkpoint has strict lane");
                volume.commit_fresh_dp_checkpoint(&sealed, &mut retained.read_label, || {
                    transport.check()
                })?
            } else if retained.original_home_writer
                && self.fresh_sg_home_pair(device, prefix, hot, dp_only)
            {
                volume.commit_paged_home_pair(&sealed, retained)?
            } else {
                volume.commit_sealed_deferred_checkpoint(&sealed)?
            };
            (receipt, issued)
        };
        if let Some(transport) = &strict {
            transport.check()?;
            if prefix.has_shared {
                let witness = volume.shared_verified_checkpoint_witness(&receipt)?;
                volume.verify_shared_checkpoint_vci(
                    receipt.description(),
                    receipt.dp_eod(),
                    &witness,
                )?;
            }
            transport.check()?;
        }
        self.confirm_scalable_physical(
            prefix,
            &issued,
            &volume,
            &receipt,
            route,
            epoch,
            reservation,
        )
        .await?;
        Ok(Some(issued))
    }

    pub(in super::super) async fn run_scalable_checkpoint(
        &self,
        prefix: &PagedPrefixProof,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn ScsiTransport,
        dp_only: bool,
        retained: &mut crate::ltfs::volume::PagedCheckpointSession,
        admit: impl FnMut() -> bool,
        #[cfg(test)] stop_after_one: bool,
        #[cfg(test)] lose_reply: bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        let physically_confirmed = {
            let tr = self.scalable_tr()?;
            let issued = issued_at(&tr, prefix).await.map_err(catalog)?;
            if let Some(issued) = issued {
                retirement_at(&tr, prefix, &issued)
                    .await
                    .map_err(catalog)?
                    .map(|_| issued)
            } else {
                None
            }
        };
        let issued = match physically_confirmed {
            Some(issued) => issued,
            None => match self
                .run_scalable_physical(
                    prefix,
                    route,
                    epoch,
                    reservation,
                    device,
                    dp_only,
                    retained,
                    admit,
                )
                .await?
            {
                Some(issued) => issued,
                None => return Ok(None),
            },
        };
        let index = self
            .finish_scalable_retirement(
                prefix,
                &issued,
                route,
                epoch,
                reservation,
                #[cfg(test)]
                stop_after_one,
                #[cfg(test)]
                lose_reply,
            )
            .await?;
        Ok(Some(index))
    }
}
