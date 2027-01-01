//! Isolated two-kind common Full. The common issue and history are
//! independent of the old homogeneous and singleton shared checkpoint codecs.
use super::super::deferred_checkpoint::SharedCheckpointTransport;
use super::*;
use crate::ltfs::volume::{
    CommittedIndexConstruct, DeferredCheckpointDescription, DeferredIncrementalProof,
};
use crate::scsi::reservation::ReservationKey;

type History = active_volume::DeferredCheckpointHistory;

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("混合共同 Full 原检查点证明不同")
}
fn tape(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}
/// A direct mixed DP Full can only settle into the primary maintenance
/// history slot. A secondary slot belongs to a preceding maintenance Full;
/// mixed direct checkpoints never have that predecessor at this generation.
async fn require_mixed_ip_catchup_at(tr: &Transaction, index: ActiveIndexIdentity) -> Result<()> {
    if active_volume::deferred_ip_debt_at(tr, index.volume_uuid).await? == Some(index)
        || tr
            .get(
                &active_volume::deferred_maintenance_history_key(index),
                false,
            )
            .await?
            .is_none()
        || tr
            .get(
                &active_volume::deferred_ip_catchup_history_key(index),
                false,
            )
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    super::super::super::durable::require_deferred_ip_catchup_at(tr, index).await
}

fn committed(index: ActiveIndexIdentity) -> CommittedIndexConstruct {
    CommittedIndexConstruct {
        volume_uuid: index.volume_uuid,
        generation: index.generation,
        location: index.location,
        sha256: index.sha256,
        incremental: index.incremental,
    }
}
fn history_key(namespace: Uuid, index: ActiveIndexIdentity) -> Vec<u8> {
    [
        PREFIX,
        b"mixed-checkpoint-history/1/",
        namespace.as_bytes(),
        index.volume_uuid.as_bytes(),
        &index.generation.to_be_bytes(),
    ]
    .concat()
}
pub(in crate::managed_catalog::reservation::body_admission::shared_records) async fn require_no_target_history_at(
    tr: &Transaction,
    original: &DeferredSharedReservation,
) -> Result<()> {
    let first = original.plan().members()[0].intent();
    let mut target = original.plan().index();
    target.generation = target.generation.checked_add(1).ok_or_else(corrupt)?;
    if tr
        .get(&history_key(first.namespace, target), false)
        .await?
        .is_some()
    {
        return Err(corrupt());
    }
    Ok(())
}

fn encode_plan(
    group: &deferred_publish::Group,
    root: [u8; 32],
    plan: &DeferredCheckpointDescription,
) -> Result<Vec<u8>> {
    let original = group.pending.plan();
    if plan.source_proof != root
        || plan.after_view != group.after_view
        || ActiveIndexIdentity::from(plan.base) != original.index()
        || plan.dp.volume_uuid != original.index().volume_uuid
        || plan.dp.incremental
        || plan.updates_ip() == plan.incremental_proof.is_some()
        || plan.dp.sha256 == [0; 32]
        || plan.body_end != original.end_block()
        || plan.dp.location.partition != original.index().location.partition
        || original.end_block().checked_add(1) != Some(plan.dp.location.start_block)
        || original.index().generation.checked_add(1) != Some(plan.dp.generation)
        || plan.update_time.len() != 30
        || chrono::DateTime::parse_from_rfc3339(&plan.update_time).is_err()
    {
        return Err(corrupt());
    }
    let (magic, domain) = if plan.updates_ip() {
        (b"MCP1", b"tape-rs/mixed-checkpoint-plan/1")
    } else {
        (b"MCP2", b"tape-rs/mixed-checkpoint-plan/2")
    };
    let mut raw = magic.to_vec();
    raw.extend_from_slice(&root);
    active_volume::encode_index(&mut raw, plan.base.into());
    active_volume::encode_index(&mut raw, plan.dp.into());
    raw.extend_from_slice(&plan.ip_sha256);
    raw.extend_from_slice(&plan.body_end.to_be_bytes());
    raw.extend_from_slice(plan.update_time.as_bytes());
    raw.extend_from_slice(&plan.after_view);
    if let Some(proof) = &plan.incremental_proof {
        let ip = proof.retained_ip;
        if ip.volume_uuid != plan.dp.volume_uuid
            || ip.incremental
            || ip.generation == 0
            || ip.generation > plan.base.generation
            || ip.location.partition == plan.dp.location.partition
            || !matches!(ip.location.partition, 'a' | 'b')
            || ip.location.start_block == 0
            || ip.sha256 == [0; 32]
            || proof.materialized_sha256 == [0; 32]
            || proof.ip_update_time.len() != 30
            || chrono::DateTime::parse_from_rfc3339(&proof.ip_update_time).is_err()
        {
            return Err(corrupt());
        }
        active_volume::encode_index(&mut raw, ip.into());
        raw.extend_from_slice(&proof.materialized_sha256);
        raw.extend_from_slice(proof.ip_update_time.as_bytes());
    }
    let seal = Sha256::new()
        .chain_update(domain)
        .chain_update(group.pending.phase_key(b"mixed-plan/"))
        .chain_update(group.pending.fingerprint())
        .chain_update(&raw)
        .finalize();
    raw.extend_from_slice(&seal);
    Ok(raw)
}
fn decode_plan(
    group: &deferred_publish::Group,
    root: [u8; 32],
    raw: &[u8],
) -> Result<DeferredCheckpointDescription> {
    let dp_only = raw.len() == 382 && raw.starts_with(b"MCP2");
    if !dp_only && !(raw.len() == 270 && raw.starts_with(b"MCP1")) {
        return Err(corrupt());
    }
    let volume = group.pending.plan().index().volume_uuid;
    let plan = DeferredCheckpointDescription {
        source_proof: raw[4..36].try_into().expect("plan length"),
        base: committed(active_volume::decode_index(volume, &raw[36..86])?),
        dp: committed(active_volume::decode_index(volume, &raw[86..136])?),
        ip_sha256: raw[136..168].try_into().expect("plan length"),
        body_end: read_u64(&raw[168..176]),
        update_time: std::str::from_utf8(&raw[176..206])
            .map_err(|_| corrupt())?
            .into(),
        after_view: raw[206..238].try_into().expect("plan length"),
        incremental_proof: if dp_only {
            Some(DeferredIncrementalProof {
                retained_ip: committed(active_volume::decode_index(volume, &raw[238..288])?),
                materialized_sha256: raw[288..320].try_into().expect("plan length"),
                ip_update_time: std::str::from_utf8(&raw[320..350])
                    .map_err(|_| corrupt())?
                    .into(),
            })
        } else {
            None
        },
    };
    if encode_plan(group, root, &plan)? != raw {
        return Err(corrupt());
    }
    Ok(plan)
}
fn issue_value(
    original: &DeferredSharedReservation,
    raw: &[u8],
    epoch: u64,
    key: ReservationKey,
    guard: [u8; 32],
) -> Vec<u8> {
    let mut value = [
        b"MCI1".as_slice(),
        Sha256::digest(raw).as_slice(),
        &epoch.to_be_bytes(),
        &key.0.to_be_bytes(),
        &guard,
    ]
    .concat();
    let seal = Sha256::new()
        .chain_update(b"tape-rs/mixed-checkpoint-issue/1")
        .chain_update(original.phase_key(b"mixed-issued/"))
        .chain_update(&value)
        .finalize();
    value.extend_from_slice(&seal);
    value
}
fn require_issue(original: &DeferredSharedReservation, raw: &[u8], value: &[u8]) -> Result<()> {
    if value.len() != 116 || !value.starts_with(b"MCI1") {
        return Err(corrupt());
    }
    let epoch = read_u64(&value[36..44]);
    let key = ReservationKey(read_u64(&value[44..52]));
    let guard = value[52..84].try_into().expect("issue length");
    if epoch == 0
        || key.0 == 0
        || guard == [0; 32]
        || issue_value(original, raw, epoch, key, guard) != value
    {
        return Err(corrupt());
    }
    Ok(())
}
fn settlement_value(
    original: &DeferredSharedReservation,
    raw: &[u8],
    eod: u64,
    count: u64,
) -> Vec<u8> {
    let mut value = [
        b"MCS1".as_slice(),
        Sha256::digest(raw).as_slice(),
        &eod.to_be_bytes(),
        &count.to_be_bytes(),
    ]
    .concat();
    let seal = Sha256::new()
        .chain_update(b"tape-rs/mixed-checkpoint-settlement/1")
        .chain_update(original.phase_key(b"mixed-settled/"))
        .chain_update(original.fingerprint())
        .chain_update(&value)
        .finalize();
    value.extend_from_slice(&seal);
    value
}
fn history(
    mixed: &MixedReservation,
    plan: &DeferredCheckpointDescription,
    raw: &[u8],
    count: u64,
) -> History {
    let leader = mixed.leader();
    History {
        operation: leader.operation_id,
        namespace: leader.namespace,
        request_epoch: leader.request_epoch,
        scan: leader.volume_scan_id,
        source_proof: plan.source_proof,
        plan_sha: Sha256::digest(raw).into(),
        ip_sha: plan.ip_sha256,
        index: plan.dp.into(),
        file_count: count,
    }
}
struct Sealed {
    plan: DeferredCheckpointDescription,
    raw: Vec<u8>,
    issue: Vec<u8>,
}
async fn sealed_at(
    tr: &Transaction,
    group: &deferred_publish::Group,
    envelope: &[u8],
    root: [u8; 32],
) -> Result<Option<Sealed>> {
    let original = &group.pending;
    let raw = tr.get(&original.phase_key(b"mixed-plan/"), false).await?;
    let issue = tr.get(&original.phase_key(b"mixed-issued/"), false).await?;
    let saved = tr
        .get(&original.phase_key(b"mixed-envelope/"), false)
        .await?;
    match (raw, issue, saved) {
        (None, None, None) => Ok(None),
        (Some(raw), Some(issue), Some(saved)) if saved.as_ref() == envelope => {
            require_issue(original, &raw, &issue)?;
            Ok(Some(Sealed {
                plan: decode_plan(group, root, &raw)?,
                raw: raw.to_vec(),
                issue: issue.to_vec(),
            }))
        }
        _ => Err(corrupt()),
    }
}
struct Historical {
    mixed: MixedReservation,
    group: deferred_publish::Group,
    history: History,
    plan: DeferredCheckpointDescription,
    eod: u64,
}

async fn require_retired(tr: &Transaction, mixed: &MixedReservation) -> Result<()> {
    let leader = mixed.leader();
    if tr.get(&mixed.shared.0.key(), false).await?.is_some()
        || tr
            .get(&mixed.shared.phase_key(b"cancelled/"), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    if let Some(raw) = tr.get(&mixed.live_key(), false).await? {
        if durable::mixed_live_shared_proof(&raw, &mixed.live_key())?
            == Some(mixed.shared.fingerprint())
        {
            return Err(corrupt());
        }
    }
    for intent in mixed
        .ordinary
        .admissions
        .iter()
        .map(|admission| &admission.original)
        .chain(
            mixed
                .shared
                .plan()
                .members()
                .iter()
                .map(SharedRecordMember::intent),
        )
    {
        require_retired_member_at(tr, intent).await?;
    }
    if leader.volume_id != mixed.shared.plan().index().volume_uuid {
        return Err(corrupt());
    }
    Ok(())
}
async fn historical_inner(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    group_id: Uuid,
) -> Result<Option<Historical>> {
    let original_key = shared_phase_key(ns, volume, group_id, b"mixed-original/");
    let settled_key = shared_phase_key(ns, volume, group_id, b"mixed-settled/");
    let raw = tr.get(&original_key, false).await?;
    let settlement = tr.get(&settled_key, false).await?;
    let (raw, settlement) = match (raw, settlement) {
        (None, None) => return Ok(None),
        (Some(raw), Some(settlement)) => (raw, settlement),
        _ => return Err(corrupt()),
    };
    let pending = DeferredSharedReservation::decode(&raw)?;
    let first = pending.plan().members()[0].intent();
    if pending.phase_key(b"mixed-original/") != original_key
        || first.namespace != ns
        || first.volume_id != volume
    {
        return Err(corrupt());
    }
    let envelope = tr
        .get(&pending.phase_key(b"mixed-envelope/"), false)
        .await?
        .ok_or_else(corrupt)?;
    let live = live_frontier_key(ns, volume);
    if durable::mixed_live_shared_proof(&envelope, &live)? != Some(pending.fingerprint()) {
        return Err(corrupt());
    }
    let (epoch, operation) = durable::mixed_live_leader(&envelope, &live)?;
    let plan = pending.plan();
    let ordinary = MixedOrdinary::historical_at(
        tr,
        ns,
        volume,
        epoch,
        operation,
        plan.members().len(),
        plan.valid_bytes as u64,
        (plan.members().len() + 1) * deferred_debt::MAX_MEMBER_BYTES,
    )
    .await?;
    if envelope.get(36..36 + ordinary.original_live.len())
        != Some(ordinary.original_live.as_slice())
    {
        return Err(corrupt());
    }
    MixedReservation::require_pair(&ordinary, &pending)?;
    let metadata = SharedMetadata::load_at(tr, &pending).await?;
    require_no_standalone_mixed_scope_at(tr, &pending).await?;
    let mixed = MixedReservation {
        ordinary,
        shared: pending,
    };
    let shared = &mixed.shared;
    let issue = tr
        .get(&shared.phase_key(b"issued/"), false)
        .await?
        .ok_or_else(corrupt)?;
    let time = mixed_issue_time(&mixed, &envelope, &issue)?;
    let raw = tr
        .get(&shared.phase_key(b"body/"), false)
        .await?
        .ok_or_else(corrupt)?;
    let proof = DeferredSharedBodyProof::decode(shared, &issue, &raw)?;
    let debt = deferred_debt::Debt::load_at(tr, shared, &proof).await?;
    debt.require_metadata(time, &metadata.attributes(shared.plan())?)?;
    if debt.base_view()? != mixed.ordinary.published.after_view() {
        return Err(corrupt());
    }
    let group = deferred_publish::Group {
        pending: DeferredSharedReservation::decode(&shared.encode())?,
        members: debt.prepared_members(shared, &proof)?,
        after_view: debt.after_view()?,
        paged_summary: None,
        proof,
        settled: true,
    };
    let root = checkpoint_root(&mixed, &group, &envelope);
    let sealed = sealed_at(tr, &group, &envelope, root)
        .await?
        .ok_or_else(corrupt)?;
    if settlement.len() != 84 || !settlement.starts_with(b"MCS1") {
        return Err(corrupt());
    }
    let eod = read_u64(&settlement[36..44]);
    let count = read_u64(&settlement[44..52]);
    let history = history(&mixed, &sealed.plan, &sealed.raw, count);
    if eod <= sealed.plan.dp.location.start_block
        || settlement.as_ref() != settlement_value(shared, &sealed.raw, eod, count)
        || active_volume::deferred_checkpoint_history_at(tr, history.index).await?
            != Some(history.clone())
        || active_volume::stored_file_count_at(tr, history.index).await? != Some(count)
        || tr
            .get(&history_key(ns, history.index), false)
            .await?
            .as_deref()
            != Some(group_id.as_bytes())
    {
        return Err(corrupt());
    }
    require_retired(tr, &mixed).await?;
    group.require_published(tr).await?;
    Ok(Some(Historical {
        mixed,
        group,
        history,
        plan: sealed.plan,
        eod,
    }))
}
fn historical_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    group: Uuid,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<Historical>>> + Send + '_>> {
    Box::pin(historical_inner(tr, ns, volume, group))
}
pub(super) async fn settled_shared_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    group: Uuid,
) -> Result<Option<deferred_publish::Group>> {
    Ok(historical_at(tr, ns, volume, group)
        .await?
        .map(|value| value.group))
}
pub(in crate::managed_catalog) async fn mixed_history_description_at(
    tr: &Transaction,
    history: &History,
) -> Result<Option<DeferredCheckpointDescription>> {
    let Some(raw) = tr
        .get(&history_key(history.namespace, history.index), false)
        .await?
    else {
        return Ok(None);
    };
    let group = uuid_from(&raw)?;
    let saved = historical_at(tr, history.namespace, history.index.volume_uuid, group)
        .await?
        .ok_or_else(corrupt)?;
    if saved.history != *history {
        return Err(corrupt());
    }
    Ok(Some(saved.plan))
}

pub(in crate::managed_catalog) async fn confirmed_historical_ordinary_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    receipt: &CommitReceipt,
    history: &History,
) -> Result<bool> {
    let index = history.index;
    let Some(raw) = tr
        .get(&history_key(receipt.namespace, index), false)
        .await?
    else {
        return Ok(false);
    };
    let saved = historical_at(tr, receipt.namespace, receipt.volume_id, uuid_from(&raw)?)
        .await?
        .ok_or_else(corrupt)?;
    if saved.history != *history
        || !saved
            .mixed
            .ordinary
            .admissions
            .iter()
            .zip(&saved.mixed.ordinary.receipts)
            .any(|(admission, original)| {
                admission.original.request() == *request && original == receipt
            })
    {
        return Err(corrupt());
    }
    Ok(true)
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn checkpoint_mixed_dp_only(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.checkpoint_mixed(
            DeferredSharedReservation::new(packed).map_err(tape)?,
            route,
            epoch,
            key,
            device,
            false,
            async { Ok(()) },
            || Ok(()),
            &mut || true,
        )
        .await?
        .ok_or_else(|| tape(CatalogError::PoolBusy))
    }

    #[cfg(test)]
    pub(crate) async fn checkpoint_mixed_group(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.fixture_checkpoint_mixed_with_hooks(
            packed,
            route,
            epoch,
            key,
            device,
            async { Ok(()) },
            || Ok(()),
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_checkpoint_mixed_with_hooks(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_issue: impl std::future::Future<Output = TapeResult<()>>,
        after_settlement: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<ActiveIndexIdentity> {
        self.checkpoint_mixed(
            DeferredSharedReservation::new(packed).map_err(tape)?,
            route,
            epoch,
            key,
            device,
            true,
            after_issue,
            after_settlement,
            &mut || true,
        )
        .await?
        .ok_or_else(|| tape(CatalogError::PoolBusy))
    }

    #[cfg(test)]
    pub(crate) async fn checkpoint_mixed_ip_catchup(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.fixture_checkpoint_mixed_ip_after_body(
            packed,
            route,
            epoch,
            reservation,
            device,
            async { Ok(()) },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_checkpoint_mixed_ip_after_body(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_body: impl std::future::Future<Output = TapeResult<()>>,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        self.checkpoint_mixed_ip_inner(
            DeferredSharedReservation::new(packed).map_err(tape)?,
            route,
            epoch,
            reservation,
            device,
            after_body,
            &mut || true,
        )
        .await
    }

    pub(crate) async fn checkpoint_original_mixed_shared_ip_debt(
        &self,
        namespace: Uuid,
        volume: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        admit: &mut dyn FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        if !admit() {
            return Ok(None);
        }
        let original = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let Some(base) = active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .map_err(tape)?
            else {
                return Ok(None);
            };
            let raw = tr
                .get(&history_key(namespace, base), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
                .ok_or_else(|| tape(corrupt()))?;
            historical_at(&tr, namespace, volume, uuid_from(&raw).map_err(tape)?)
                .await
                .map_err(tape)?
                .ok_or_else(|| tape(corrupt()))?
                .group
                .pending
        };
        self.checkpoint_mixed_ip_inner(
            original,
            route,
            epoch,
            reservation,
            device,
            async { Ok(()) },
            admit,
        )
        .await
    }

    async fn checkpoint_mixed_ip_inner(
        &self,
        original: DeferredSharedReservation,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_body: impl std::future::Future<Output = TapeResult<()>>,
        admit: &mut dyn FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        if !admit() {
            return Ok(None);
        }
        let first = original.plan().members()[0].intent();
        let (description, dp_eod, plan_sha, start, bodies) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let saved = historical_at(
                &tr,
                first.namespace,
                first.volume_id,
                original.plan().group(),
            )
            .await
            .map_err(tape)?
            .ok_or_else(|| tape(corrupt()))?;
            if saved.group.pending.fingerprint() != original.fingerprint()
                || saved.plan.updates_ip()
            {
                return Err(tape(corrupt()));
            }
            if active_volume::deferred_ip_debt_at(&tr, first.volume_id)
                .await
                .map_err(tape)?
                != Some(saved.history.index)
            {
                require_mixed_ip_catchup_at(&tr, saved.history.index)
                    .await
                    .map_err(tape)?;
                return Ok(None);
            }
            for history in [
                active_volume::deferred_maintenance_history_key(saved.history.index),
                active_volume::deferred_ip_catchup_history_key(saved.history.index),
            ] {
                if tr
                    .get(&history, false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(tape)?
                    .is_some()
                {
                    return Err(tape(corrupt()));
                }
            }
            let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
                &tr,
                &first.library_serial,
                route,
                epoch,
                first.volume_id,
                reservation,
            )
            .await
            .map_err(tape)?;
            volume_write_binding::require_execution_at(&tr, ns, first.volume_id, epoch)
                .await
                .map_err(tape)?;
            let (scan, current) =
                active_volume::observed_at(&tr, &first.library_serial, first.volume_id)
                    .await
                    .map_err(tape)?;
            if ns != first.namespace
                || scan.id != first.volume_scan_id
                || current != saved.history.index
                || active_volume::ordinary_recovery_active(&tr, first.volume_id)
                    .await
                    .map_err(tape)?
            {
                return Err(tape(corrupt()));
            }
            (
                saved.plan,
                saved.eod,
                saved.history.plan_sha,
                saved.mixed.ordinary.admissions[0].start_block,
                saved.mixed.ordinary.bodies_at(&tr).await.map_err(tape)?,
            )
        };
        let transport = SharedCheckpointTransport::new(device)?;
        {
            let volume = LtfsVolume::mount_for_deferred_recovery(&transport, reservation)?;
            if volume.verified_deferred_recovery_index_construct()? != description.dp
                || volume.recovery().dp.eod != dp_eod
            {
                return Err(TapeError::ReadIntegrity("混合 IP 追平原 DP 不同"));
            }
            let witness = volume.verify_mixed_checkpoint_body(
                original.plan(),
                original.proof(),
                dp_eod,
                start,
                &bodies,
            )?;
            witness.check(&transport)?;
        }
        after_body.await?;
        if !admit() {
            return Ok(None);
        }
        // The strict maintenance path rechecks the original history, writer,
        // debt and quiet state before any mutating commands.
        transport.permit_mutations()?;
        let result = self
            .checkpoint_proven_mixed_ip_maintenance(
                &first.library_serial,
                route,
                epoch,
                first.volume_id,
                reservation,
                &transport,
                description.dp.into(),
                plan_sha,
                dp_eod,
                admit,
            )
            .await?;
        transport.check()?;
        Ok(result)
    }

    pub(crate) async fn checkpoint_original_mixed_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        force_ip: bool,
        admit: &mut dyn FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        if !admit() {
            return Ok(None);
        }
        let (original, dp_only) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let loaded = load_group_at(&tr, namespace, volume, group)
                .await
                .map_err(tape)?
                .ok_or_else(|| tape(corrupt()))?;
            loaded.require_published(&tr).await.map_err(tape)?;
            let raw = tr
                .get(&loaded.pending.phase_key(b"mixed-plan/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?;
            (
                loaded.pending,
                raw.as_ref().is_some_and(|raw| raw.starts_with(b"MCP2")),
            )
        };
        let catchup_original = (force_ip && dp_only).then(|| original.encode());
        let result = self
            .checkpoint_mixed(
                original,
                route,
                epoch,
                key,
                device,
                force_ip && !dp_only,
                async { Ok(()) },
                || Ok(()),
                admit,
            )
            .await?;
        if let (Some(encoded), Some(expected)) = (catchup_original, result) {
            // A replay of an old original must never catch up a later
            // volume's IP obligation merely because the volume is the same.
            self.checkpoint_mixed_ip_inner(
                DeferredSharedReservation::decode(&encoded).map_err(tape)?,
                route,
                epoch,
                key,
                device,
                async { Ok(()) },
                admit,
            )
            .await?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            if active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .map_err(tape)?
                == Some(expected)
            {
                return Ok(None);
            }
            require_mixed_ip_catchup_at(&tr, expected)
                .await
                .map_err(tape)?;
        }
        Ok(result)
    }

    async fn checkpoint_mixed(
        &self,
        original: DeferredSharedReservation,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        force_ip: bool,
        after_issue: impl std::future::Future<Output = TapeResult<()>>,
        after_settlement: impl FnOnce() -> TapeResult<()>,
        admit: &mut dyn FnMut() -> bool,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        if !admit() {
            return Ok(None);
        }
        let first = original.plan().members()[0].intent();
        // Settled retries return the exact published original history, even if
        // the volume has subsequently advanced to another generation.
        {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            if let Some(saved) = historical_at(
                &tr,
                first.namespace,
                first.volume_id,
                original.plan().group(),
            )
            .await
            .map_err(tape)?
            {
                if saved.group.pending.fingerprint() != original.fingerprint() {
                    return Err(tape(corrupt()));
                }
                if force_ip && !saved.plan.updates_ip() {
                    require_mixed_ip_catchup_at(&tr, saved.history.index)
                        .await
                        .map_err(tape)?;
                }
                return Ok(Some(saved.history.index));
            }
        }
        let transport = SharedCheckpointTransport::new(device)?;
        let mut volume = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        transport.check()?;
        let current = volume.verified_deferred_recovery_index_construct()?;
        let (group, root, envelope, source_plan, bodies, start, working) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (mixed, group, root) = checkpoint_source_at(&tr, &original, route, epoch, key)
                .await
                .map_err(tape)?;
            let envelope = mixed.require_exact_at(&tr).await.map_err(tape)?;
            let sealed = sealed_at(&tr, &group, &envelope, root)
                .await
                .map_err(tape)?;
            if force_ip
                && sealed
                    .as_ref()
                    .is_some_and(|sealed| !sealed.plan.updates_ip())
            {
                return Err(TapeError::RecoveryRestricted {
                    reason: "混合原 DP Full 计划仍需单独 IP 追平".into(),
                });
            }
            let start = mixed.ordinary.admissions[0].start_block;
            let (bodies, working) = if let Some(ref sealed) = sealed {
                if current != sealed.plan.dp {
                    return Err(TapeError::RecoveryRestricted {
                        reason: "混合共同 Full 原发令结果未明".into(),
                    });
                }
                (mixed.ordinary.bodies_at(&tr).await.map_err(tape)?, None)
            } else {
                let (base, prior, bodies, end, source, view) = mixed
                    .ordinary
                    .recovery_prefix_at(&tr, &mut volume)
                    .await?
                    .into_parts();
                if base != group.pending.plan().index()
                    || end != group.pending.plan().start_block()
                    || source != mixed.ordinary.published.source_proof()
                    || view != mixed.ordinary.published.after_view()
                {
                    return Err(tape(corrupt()));
                }
                let debt = deferred_debt::Debt::load_at(&tr, &group.pending, &group.proof)
                    .await
                    .map_err(tape)?;
                let working = debt.replay(&group.pending, &prior).map_err(tape)?;
                (bodies, Some(working))
            };
            (group, root, envelope, sealed, bodies, start, working)
        };
        let receipt = if let Some(sealed) = source_plan {
            let witness = volume.verify_mixed_checkpoint_body(
                original.plan(),
                original.proof(),
                volume.recovery().dp.eod,
                start,
                &bodies,
            )?;
            // Recheck current original authority and exact sealed plan before
            // recovering only the already-observed index construct.
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (mixed, fresh, fresh_root) =
                checkpoint_source_at(&tr, &original, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if fresh_root != root
                || mixed.require_exact_at(&tr).await.map_err(tape)? != envelope
                || sealed_at(&tr, &fresh, &envelope, root)
                    .await
                    .map_err(tape)?
                    .is_none_or(|value| value.raw != sealed.raw || value.issue != sealed.issue)
            {
                return Err(tape(corrupt()));
            }
            drop(tr);
            transport.permit_mutations()?;
            volume.recover_verified_shared_checkpoint(
                &crate::managed_catalog::RecordedDeferredCheckpoint::from_shared_issue(
                    sealed.plan,
                    key,
                ),
                &witness,
            )?
        } else {
            volume.restore_verified_mixed_checkpoint(
                original.plan(),
                original.proof(),
                working.ok_or_else(|| tape(corrupt()))?,
                root,
                group.after_view,
                start,
                &bodies,
            )?;
            let prepared = volume.prepare_deferred_checkpoint(
                crate::ltfs::label::ltfs_time_now(),
                false,
                force_ip,
            )?;
            let guard = volume.shared_checkpoint_issue_guard(&prepared)?;
            let raw = encode_plan(&group, root, prepared.description()).map_err(tape)?;
            let issue = issue_value(&original, &raw, epoch, key, guard.fingerprint());
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (mixed, fresh, fresh_root) =
                checkpoint_source_at(&tr, &original, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if fresh_root != root
                || mixed.require_exact_at(&tr).await.map_err(tape)? != envelope
                || encode_plan(&fresh, root, prepared.description()).map_err(tape)? != raw
                || sealed_at(&tr, &fresh, &envelope, root)
                    .await
                    .map_err(tape)?
                    .is_some()
            {
                return Err(tape(corrupt()));
            }
            if !self
                .checkpoint_turn_at(
                    &tr,
                    &first.library_serial,
                    route,
                    first.volume_id,
                    epoch,
                    !force_ip,
                )
                .await
                .map_err(tape)?
                || !admit()
            {
                return Ok(None);
            }
            guard.check()?;
            tr.set(&original.phase_key(b"mixed-envelope/"), &envelope);
            tr.set(&original.phase_key(b"mixed-plan/"), &raw);
            tr.set(&original.phase_key(b"mixed-issued/"), &issue);
            if !Self::commit_checkpoint_seal(tr).await.map_err(tape)? {
                return Ok(None);
            }
            after_issue.await?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (mixed, fresh, fresh_root) =
                checkpoint_source_at(&tr, &original, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if fresh_root != root
                || mixed.require_exact_at(&tr).await.map_err(tape)? != envelope
                || sealed_at(&tr, &fresh, &envelope, root)
                    .await
                    .map_err(tape)?
                    .is_none_or(|value| value.raw != raw || value.issue != issue)
            {
                return Err(tape(corrupt()));
            }
            guard.check()?;
            drop(tr);
            transport.permit_mutations()?;
            volume.commit_sealed_deferred_checkpoint(
                &crate::managed_catalog::SealedDeferredCheckpoint::from_shared_issue(prepared),
            )?
        };
        let witness = volume.shared_verified_checkpoint_witness(&receipt)?;
        volume.verify_shared_checkpoint_vci(receipt.description(), receipt.dp_eod(), &witness)?;
        transport.check()?;
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let (mixed, fresh, fresh_root) = checkpoint_source_at(&tr, &original, route, epoch, key)
            .await
            .map_err(tape)?;
        if fresh_root != root || mixed.require_exact_at(&tr).await.map_err(tape)? != envelope {
            return Err(tape(corrupt()));
        }
        let sealed = sealed_at(&tr, &fresh, &envelope, root)
            .await
            .map_err(tape)?
            .ok_or_else(|| tape(corrupt()))?;
        if sealed.plan != *receipt.description() {
            return Err(tape(corrupt()));
        }
        let history = history(&mixed, &sealed.plan, &sealed.raw, receipt.file_count());
        let locator = history_key(first.namespace, history.index);
        if tr
            .get(&locator, false)
            .await
            .map_err(CatalogError::from)
            .map_err(tape)?
            .is_some()
            || tr
                .get(&original.phase_key(b"mixed-original/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
                .is_some()
            || tr
                .get(&original.phase_key(b"mixed-settled/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
                .is_some()
        {
            return Err(tape(corrupt()));
        }
        active_volume::record_deferred_checkpoint_at(
            &tr,
            &first.library_serial,
            sealed.plan.base.into(),
            &history,
            (mixed.ordinary.admissions.len() + fresh.members.len()) as u64,
        )
        .await
        .map_err(tape)?;
        for (intent, original_receipt) in mixed
            .ordinary
            .admissions
            .iter()
            .map(|a| &a.original)
            .zip(&mixed.ordinary.receipts)
            .chain(fresh.members.iter().map(|m| (&m.intent, &m.source.receipt)))
        {
            let (saved, permit) = matching_at(&tr, original_receipt)
                .await
                .map_err(tape)?
                .ok_or_else(|| tape(corrupt()))?;
            if saved != *intent {
                return Err(tape(corrupt()));
            }
            maintenance::release(&tr, intent.namespace, permit)
                .await
                .map_err(tape)?
                .apply(&tr);
            super::super::super::super::clear(&tr, intent);
        }
        tr.set(&locator, original.plan().group().as_bytes());
        tr.set(&original.phase_key(b"mixed-original/"), &original.encode());
        tr.set(
            &original.phase_key(b"mixed-settled/"),
            &settlement_value(
                &original,
                &sealed.raw,
                receipt.dp_eod(),
                receipt.file_count(),
            ),
        );
        tr.clear(&original.0.key());
        tr.clear(&mixed.live_key());
        volume_write_binding::record_deferred_append_tail_at(
            &tr,
            first.namespace,
            epoch,
            sealed.plan.dp.into(),
            receipt.dp_eod(),
        )
        .await
        .map_err(tape)?;
        transport.check()?;
        witness.check(&transport)?;
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(tape)?;
        after_settlement()?;
        transport.check()?;
        let settled = crate::managed_catalog::SettledDeferredCheckpoint::from_shared_settlement(
            sealed.plan,
            key,
        );
        volume.finish_deferred_checkpoint(&settled)?;
        Ok(Some(settled.description().dp.into()))
    }
}
