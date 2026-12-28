//! Standalone delayed shared record producer and cold original recovery.
//! No client body is persisted. An incomplete physical append remains fenced.
use super::*;
use crate::ltfs::volume::SharedBodyEnd;
use crate::scsi::{reservation::ReservationKey, transport::ScsiTransport};
use durable::debt::frontier::paged::{self, PagedPrefixProof};

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("独立共享原发令、正文或者阶段不同")
}

fn tape(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}

pub(super) fn issue_value(
    pending: &DeferredSharedReservation,
    guard: [u8; 32],
    time: &str,
) -> Vec<u8> {
    let mut issue = [
        b"SDI3".as_slice(),
        &pending.fingerprint(),
        &guard,
        time.as_bytes(),
    ]
    .concat();
    let seal = Sha256::new()
        .chain_update(b"tape-rs/shared-original-issue/3")
        .chain_update(pending.phase_key(b"issued/"))
        .chain_update(&issue)
        .finalize();
    issue.extend_from_slice(&seal);
    issue
}

pub(super) fn issue_time<'a>(
    pending: &DeferredSharedReservation,
    issue: &'a [u8],
) -> Result<&'a str> {
    if issue.len() != 130 || issue[36..68] == [0; 32] {
        return Err(corrupt());
    }
    let time = std::str::from_utf8(&issue[68..98]).map_err(|_| corrupt())?;
    crate::ltfs::index::MetadataChange {
        modify_time: Some(time.to_owned()),
        ..Default::default()
    }
    .validate()
    .map_err(|_| corrupt())?;
    if issue_value(
        pending,
        issue[36..68].try_into().expect("guard length"),
        time,
    ) != issue
    {
        return Err(corrupt());
    }
    Ok(time)
}

/// Standalone originals never have mixed suffix issue/history.
pub(super) async fn require_no_suffix_at(
    tr: &Transaction,
    pending: &DeferredSharedReservation,
) -> Result<()> {
    if tr
        .get(&pending.phase_key(b"suffix-issued/"), false)
        .await?
        .is_some()
        || !read_page(tr, &pending.phase_key(b"suffix-history/"), None, 1, false)
            .await?
            .items
            .is_empty()
    {
        return Err(corrupt());
    }
    Ok(())
}

pub(super) async fn require_body_only_at(
    tr: &Transaction,
    pending: &DeferredSharedReservation,
) -> Result<()> {
    mixed::require_body_only_scope_at(tr, pending).await?;
    require_no_suffix_at(tr, pending).await
}

pub(super) async fn require_original_metadata_at(
    tr: &Transaction,
    pending: &DeferredSharedReservation,
) -> Result<SharedMetadata> {
    let metadata = SharedMetadata::load_at(tr, pending).await?;
    metadata.require_source_at(tr, pending.plan()).await?;
    Ok(metadata)
}

// Every phase lookup uses the same original reservation range. No ordinary
// request enters this path; exact current owner and base are mandatory.
async fn pending_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    group: Uuid,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: ReservationKey,
) -> Result<(
    DeferredSharedReservation,
    Vec<u8>,
    Option<DeferredSharedBodyProof>,
    SharedMetadata,
)> {
    let requested_key = [
        volume_prefix_for(namespace, volume).as_slice(),
        group.as_bytes(),
    ]
    .concat();
    let raw = tr.get(&requested_key, false).await?.ok_or_else(corrupt)?;
    let pending = DeferredSharedReservation::decode(&raw)?;
    let first = pending.plan().members()[0].intent();
    if pending.0.key() != requested_key
        || pending.plan().group() != group
        || first.namespace != namespace
        || first.volume_id != volume
    {
        return Err(corrupt());
    }
    let paged = paged::require_current_shared_at(tr, &pending).await?;
    mixed::require_cold_scope_at(tr, &pending, route, epoch, key, paged).await?;
    if !paged {
        pending.require_multiple_members()?;
        let rows = read_page(tr, &volume_prefix_for(namespace, volume), None, 2, false).await?;
        if rows.next.is_some()
            || !matches!(rows.items.as_slice(),[(saved,value)] if *saved==requested_key && value.as_slice()==raw.as_ref())
        {
            return Err(corrupt());
        }
        require_no_live_frontier_at(tr, namespace, volume).await?;
        pending.0.require_original_claims(tr).await?;
    }
    require_body_only_at(tr, &pending).await?;
    let metadata = require_original_metadata_at(tr, &pending).await?;
    for member in pending.plan().members() {
        mixed::require_independent_member_at(tr, member.intent()).await?;
    }
    control::fs_node_tasks::require_pool_writable_in(
        tr,
        namespace,
        first.pool_id.ok_or_else(corrupt)?,
        true,
    )
    .await?;
    let issue = tr
        .get(&pending.phase_key(b"issued/"), false)
        .await?
        .ok_or_else(corrupt)?
        .to_vec();
    issue_time(&pending, &issue)?;
    if tr
        .get(&pending.phase_key(b"cancelled/"), false)
        .await?
        .is_some()
    {
        return Err(corrupt());
    }
    let proof = if let Some(raw) = tr.get(&pending.phase_key(b"body/"), false).await? {
        let proof = DeferredSharedBodyProof::decode(&pending, &issue, &raw)?;
        let debt = deferred_debt::Debt::load_at(tr, &pending, &proof).await?;
        debt.require_metadata(
            issue_time(&pending, &issue)?,
            &metadata.attributes(pending.plan())?,
        )?;
        Some(proof)
    } else {
        deferred_debt::Debt::require_absent_at(tr, &pending).await?;
        None
    };
    Ok((pending, issue, proof, metadata))
}

async fn require_paged_prefix_at(
    tr: &Transaction,
    prefix: &PagedPrefixProof,
    pending: &DeferredSharedReservation,
) -> Result<()> {
    let Some((fresh, saved)) = paged::pending_shared_recovery_at(tr, &prefix.first_leader).await?
    else {
        return Err(CatalogError::Incomplete);
    };
    if saved != *prefix || fresh.fingerprint() != pending.fingerprint() {
        return Err(CatalogError::OwnerFenced);
    }
    for tag in [b"checkpoint/".as_slice(), b"checkpoint-issued/"] {
        if tr.get(&pending.phase_key(tag), false).await?.is_some() {
            return Err(corrupt());
        }
    }
    Ok(())
}

// The only pre-issue recovery allowed for an initial shared reservation.
// Authenticate unchanged original Q, scope, metadata and all absent later
// phases. Issued attempts are never eligible for retry by this path.
async fn unissued_initial_at(
    tr: &Transaction,
    first: &ActiveFileIntent,
    group: Uuid,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: ReservationKey,
) -> Result<Option<(DeferredSharedReservation, SharedMetadata)>> {
    let pending = load_paged_shared_at(tr, first, group, false).await?;
    if pending.plan().members()[0].intent() != first
        || !paged::require_initial_shared_at(tr, &pending).await?
    {
        return Err(corrupt());
    }
    mixed::require_cold_scope_at(tr, &pending, route, epoch, key, true).await?;
    if tr
        .get(&pending.phase_key(b"issued/"), false)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let rows = read_page(tr, &volume_prefix(first), None, 2, false).await?;
    if rows.next.is_some()
        || !matches!(rows.items.as_slice(), [(saved, raw)] if *saved == pending.0.key() && raw.as_slice() == pending.encode().as_slice())
        || tr.get(&pending.phase_key(b"body/"), false).await?.is_some()
        || tr
            .get(&pending.phase_key(b"cancelled/"), false)
            .await?
            .is_some()
    {
        return Err(corrupt());
    }
    pending.0.require_original_claims(tr).await?;
    require_body_only_at(tr, &pending).await?;
    deferred_debt::Debt::require_absent_at(tr, &pending).await?;
    let metadata = require_original_metadata_at(tr, &pending).await?;
    for member in pending.plan().members() {
        let intent = member.intent();
        mixed::require_independent_member_at(tr, intent).await?;
        let stub = receipt_stub(intent);
        for key in [
            op_key(intent.namespace, intent.request_epoch, intent.operation_id),
            requests::intent_key(&stub),
            active_batch::claim_key(&stub),
        ] {
            if tr.get(&key, false).await?.is_some() {
                return Err(corrupt());
            }
        }
    }
    Ok(Some((pending, metadata)))
}

impl ManagedCatalog {
    /// A lost reserve reply does not authorize a body write. Under the
    /// current physical grant prove the original index and clean exact EOD,
    /// then remove only the still-unissued original Q and paged seed. Leave
    /// the request's client-visible operation identity retryable.
    pub(in crate::managed_catalog::reservation::body_admission) async fn recover_unissued_initial_shared(
        &self,
        first: &ActiveFileIntent,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
    ) -> TapeResult<Option<ActiveIndexIdentity>> {
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let Some((original, _)) = unissued_initial_at(&tr, first, group, route, epoch, key)
            .await
            .map_err(tape)?
        else {
            return Ok(None);
        };
        drop(tr);
        let transport = deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mounted = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        let base = ActiveIndexIdentity::from(mounted.verified_deferred_recovery_index_construct()?);
        if base != original.plan().index()
            || mounted.recovery().dp.eod != original.plan().start_block()
            || mounted.append_position() != original.plan().start_block()
        {
            return Err(TapeError::ReadIntegrity("未发令共享原组实际卷尾不同"));
        }
        transport.check()?;
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let Some((pending, metadata)) = unissued_initial_at(&tr, first, group, route, epoch, key)
            .await
            .map_err(tape)?
        else {
            return Err(tape(CatalogError::PoolBusy));
        };
        if pending.fingerprint() != original.fingerprint() {
            return Err(tape(corrupt()));
        }
        paged::cancel_shared_first_at(&tr, &pending)
            .await
            .map_err(tape)?;
        for member in pending.plan().members() {
            let intent = member.intent();
            let (_, permit) = matching_at(&tr, &receipt_stub(intent))
                .await
                .map_err(tape)?
                .ok_or_else(|| tape(corrupt()))?;
            maintenance::release(&tr, intent.namespace, permit)
                .await
                .map_err(tape)?
                .apply(&tr);
            // Retain the immutable request fingerprint in the existing
            // operation key. Only a matching retry can consume it with new Q.
            tr.set(
                &op_key(intent.namespace, intent.request_epoch, intent.operation_id),
                &requests::retryable_upload_value(&cancellation_fingerprint(intent)),
            );
            super::super::super::clear(&tr, intent);
        }
        volume_write_binding::refund_unissued_shared_recovery_at(
            &tr,
            first,
            epoch,
            pending.plan().physical_bytes as u64,
        )
        .await
        .map_err(tape)?;
        metadata.clear_at(&tr, &pending);
        tr.set(&pending.phase_key(b"cancelled/"), &pending.encode());
        tr.clear(&pending.0.key());
        transport.check()?;
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(tape)?;
        transport.check()?;
        Ok(Some(base))
    }
}

impl ManagedCatalog {
    /// Rebuild the authenticated earlier directory and physical verification
    /// ranges with at most one original group's evidence per transaction.
    async fn paged_shared_recovery_prefix(
        &self,
        mounted: &LtfsVolume<'_>,
        prefix: &PagedPrefixProof,
        pending: &DeferredSharedReservation,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
    ) -> TapeResult<(crate::ltfs::index::LtfsIndex, Vec<(Extent, [u8; 32])>)> {
        let first = pending.plan().members()[0].intent();
        let base = ActiveIndexIdentity::from(mounted.verified_deferred_recovery_index_construct()?);
        if base != prefix.base
            || pending.plan().start_block() != prefix.end
            || pending.plan().index() != base
        {
            return Err(TapeError::ReadIntegrity("分页共享恢复原物理基线不同"));
        }
        let current = async |tr: &Transaction| {
            require_paged_prefix_at(tr, prefix, pending).await?;
            mixed::require_cold_scope_at(tr, pending, route, epoch, key, true).await?;
            Ok::<(), CatalogError>(())
        };
        let expected = prefix
            .files
            .checked_add(pending.plan().members().len() as u64)
            .ok_or_else(|| tape(corrupt()))?;
        for reverse in [false, true] {
            let mut after = None;
            let mut count = 0u64;
            loop {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(tape)?;
                current(&tr).await.map_err(tape)?;
                let (next, page_count) = paged::validate_pending_claim_page_at(
                    &tr,
                    first,
                    prefix,
                    reverse,
                    after.as_deref(),
                )
                .await
                .map_err(tape)?;
                count = count
                    .checked_add(page_count)
                    .ok_or_else(|| tape(corrupt()))?;
                if count > expected || next.is_some() && next == after {
                    return Err(tape(corrupt()));
                }
                if next.is_none() {
                    break;
                }
                after = next;
            }
            if count != expected {
                return Err(tape(corrupt()));
            }
        }
        let mut working = mounted.index().clone();
        let mut bodies = Vec::new();
        let mut files = 0u64;
        for ordinal in 0..prefix.group_count {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            current(&tr).await.map_err(tape)?;
            let group = paged::pending_predecessor_any_group_at(&tr, first, ordinal, prefix)
                .await
                .map_err(tape)?;
            let (view, added) =
                paged::replay_pending_predecessor(group, base, working, &mut bodies)?;
            working = view;
            files = files.checked_add(added).ok_or_else(|| tape(corrupt()))?;
        }
        if files != prefix.files
            || working.highest_file_uid != prefix.after_uid
            || durable::DeferredBodyRecovery::fingerprint_view(&working)? != prefix.after
        {
            return Err(TapeError::ReadIntegrity("分页共享恢复原累计目录不同"));
        }
        Ok((working, bodies))
    }
}

pub(super) struct PublicationWitness<'a, 'device> {
    route: ActiveLibraryRoute,
    epoch: u64,
    key: ReservationKey,
    proof: &'a DeferredSharedBodyProof,
    volume: &'a LtfsVolume<'device>,
    end: &'a SharedBodyEnd,
    paged_prefix: Option<&'a PagedPrefixProof>,
}

impl<'a, 'device> PublicationWitness<'a, 'device> {
    pub(super) fn new(
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        proof: &'a DeferredSharedBodyProof,
        volume: &'a LtfsVolume<'device>,
        end: &'a SharedBodyEnd,
    ) -> Self {
        Self {
            route,
            epoch,
            key,
            proof,
            volume,
            end,
            paged_prefix: None,
        }
    }
    pub(super) fn check(&self) -> Result<()> {
        self.volume
            .require_mixed_shared_body_witness(self.end)
            .map_err(|_| CatalogError::OwnerFenced)
    }
    pub(super) async fn require_at(
        &self,
        tr: &Transaction,
        original: &DeferredSharedReservation,
        proof: &DeferredSharedBodyProof,
    ) -> Result<()> {
        self.check()?;
        let first = original.plan().members()[0].intent();
        let (fresh, _, saved, _) = pending_at(
            tr,
            first.namespace,
            first.volume_id,
            original.plan().group(),
            self.route,
            self.epoch,
            self.key,
        )
        .await?;
        if let Some(prefix) = self.paged_prefix {
            require_paged_prefix_at(tr, prefix, original).await?;
        }
        if fresh.fingerprint() != original.fingerprint()
            || saved.as_ref() != Some(proof)
            || proof != self.proof
        {
            return Err(corrupt());
        }
        self.check()
    }
}

impl ManagedCatalog {
    /// Normal actor's one-shot body execution and atomic publication. A pinned
    /// physical witness spans the metadata publication; no blind retry.
    pub(crate) async fn append_publish_deferred_shared_group(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let _lane = volume.deferred_shared_issue_guard()?;
        self.append_publish_standalone(volume, packed, None).await
    }

    pub(crate) async fn append_publish_deferred_shared_group_on_lane(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
    ) -> TapeResult<Vec<PublishOutcome>> {
        self.append_publish_standalone(volume, packed, Some(guard))
            .await
    }

    async fn append_publish_standalone(
        &self,
        volume: &mut LtfsVolume<'_>,
        packed: &PackedSharedRecords,
        verified_lane: Option<&crate::ltfs::volume::DeferredSharedIssueGuard<'_>>,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let pending = DeferredSharedReservation::new(packed).map_err(tape)?;
        let (proof, end) = self
            .append_standalone_body(volume, packed, verified_lane, || {})
            .await?;
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let paged = paged::require_initial_shared_at(&tr, &pending)
            .await
            .map_err(tape)?;
        let after = if paged {
            Some(
                deferred_debt::Debt::load_at(&tr, &pending, &proof)
                    .await
                    .map_err(tape)?
                    .after_view()
                    .map_err(tape)?,
            )
        } else {
            None
        };
        drop(tr);
        let first = pending.plan().members()[0].intent();
        let witness = PublicationWitness {
            route: pending.plan().route,
            epoch: first.owner_epoch,
            key: pending.plan().reservation(),
            proof: &proof,
            volume,
            end: &end,
            paged_prefix: None,
        };
        let outcomes = self
            .publish_verified_standalone_shared_group(pending, &witness)
            .await
            .map_err(tape)?;
        witness.check().map_err(tape)?;
        if let Some(after) = after {
            volume.activate_first_paged_shared(
                &end,
                Sha256::digest(proof.encode()).into(),
                after,
            )?;
        }
        Ok(outcomes)
    }

    /// Exact cold registered or complete-but-unregistered original. Published
    /// replay requires no drive. Unknown partial bodies never grant WRITE.
    pub(crate) async fn recover_original_standalone_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
    ) -> TapeResult<Vec<PublishOutcome>> {
        self.recover_standalone_or_paged_shared(
            namespace,
            volume,
            group,
            route,
            epoch,
            key,
            device,
            None,
            #[cfg(test)]
            false,
        )
        .await
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn recover_pending_paged_shared_original(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
    ) -> TapeResult<()> {
        self.recover_pending_paged_shared_inner(
            first,
            route,
            epoch,
            key,
            device,
            #[cfg(test)]
            false,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_recover_paged_shared_original(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
        stop_after_registration: bool,
    ) -> TapeResult<()> {
        self.recover_pending_paged_shared_inner(
            first,
            route,
            epoch,
            key,
            device,
            stop_after_registration,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn fixture_paged_shared_metadata_refuses_recovery(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
    ) {
        let tr = self.db.create_trx().unwrap();
        let (pending, _) = paged::pending_shared_recovery_at(&tr, first)
            .await
            .unwrap()
            .unwrap();
        let page = read_page(&tr, &pending.phase_key(b"metadata-member/"), None, 1, false)
            .await
            .unwrap();
        let (metadata_key, raw) = page.items.first().unwrap();
        let mut damaged = raw.clone();
        *damaged.last_mut().unwrap() ^= 1;
        tr.set(metadata_key, &damaged);
        tr.commit().await.unwrap();
        let rejected = self
            .recover_pending_paged_shared_inner(first, route, epoch, key, device, false)
            .await;
        let tr = self.db.create_trx().unwrap();
        tr.set(metadata_key, raw);
        tr.commit().await.unwrap();
        assert!(rejected.is_err());
    }

    async fn recover_pending_paged_shared_inner(
        &self,
        first: &ActiveFileIntent,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
        #[cfg(test)] stop_after_registration: bool,
    ) -> TapeResult<()> {
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let Some((pending, prefix)) = paged::pending_shared_recovery_at(&tr, first)
            .await
            .map_err(tape)?
        else {
            return Ok(());
        };
        drop(tr);
        Box::pin(self.recover_standalone_or_paged_shared(
            first.namespace,
            first.volume_id,
            pending.plan().group(),
            route,
            epoch,
            key,
            device,
            Some(&prefix),
            #[cfg(test)]
            stop_after_registration,
        ))
        .await?;
        Ok(())
    }

    async fn recover_standalone_or_paged_shared(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: ReservationKey,
        device: &dyn ScsiTransport,
        paged_prefix: Option<&PagedPrefixProof>,
        #[cfg(test)] stop_after_registration: bool,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        if tr
            .get(
                &shared_phase_key(namespace, volume, group, b"published/"),
                false,
            )
            .await
            .map_err(CatalogError::from)
            .map_err(tape)?
            .is_some()
        {
            return deferred_publish::Group::load_at(&tr, namespace, volume, group)
                .await
                .map_err(tape)?
                .replay_at(&tr)
                .await
                .map_err(tape);
        }
        let (pending, issue, registered, metadata) =
            pending_at(&tr, namespace, volume, group, route, epoch, key)
                .await
                .map_err(tape)?;
        match paged_prefix {
            Some(prefix) => require_paged_prefix_at(&tr, prefix, &pending)
                .await
                .map_err(tape)?,
            None if paged::require_current_shared_at(&tr, &pending)
                .await
                .map_err(tape)? =>
            {
                // Only an authenticated ordinal-zero shared reservation may
                // recover without a preceding published prefix.
                paged::require_initial_shared_at(&tr, &pending)
                    .await
                    .map_err(tape)?;
            }
            None => {}
        }
        let initial_paged = paged_prefix.is_none()
            && paged::require_initial_shared_at(&tr, &pending)
                .await
                .map_err(tape)?;
        drop(tr);
        let transport = deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mut mounted = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        let (base, bodies, start) = if let Some(prefix) = paged_prefix {
            let (working, bodies) = self
                .paged_shared_recovery_prefix(&mounted, prefix, &pending, route, epoch, key)
                .await?;
            (working, bodies, prefix.start)
        } else {
            (
                mounted.index().clone(),
                Vec::new(),
                pending.plan().start_block(),
            )
        };
        let time = issue_time(&pending, &issue).map_err(tape)?;
        let attributes = metadata.attributes(pending.plan()).map_err(tape)?;
        let mut end = mounted.restore_unregistered_shared_body(
            pending.plan(),
            pending.proof(),
            &base,
            time,
            start,
            &bodies,
            &attributes,
        )?;
        let proof = if let Some(proof) = registered {
            let actual =
                deferred_debt::Debt::capture(&pending, &proof, &base, mounted.staged_index())
                    .map_err(tape)?;
            if actual.fingerprint() != proof.debt {
                return Err(tape(corrupt()));
            }
            proof
        } else {
            // Fresh original authority after reading every exact record.
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved, proof, _) =
                pending_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if fresh.fingerprint() != pending.fingerprint() || saved != issue || proof.is_some() {
                return Err(tape(corrupt()));
            }
            if let Some(prefix) = paged_prefix {
                require_paged_prefix_at(&tr, prefix, &pending)
                    .await
                    .map_err(tape)?;
            }
            end.check(&transport)?;
            transport.permit_recovery_body_barrier()?;
            drop(tr);
            let mut proof = DeferredSharedBodyProof {
                original: pending.fingerprint(),
                issued: Sha256::digest(&issue).into(),
                device: mounted.persist_unregistered_mixed_body(&mut end)?,
                debt: [0; 32],
            };
            let debt =
                deferred_debt::Debt::capture(&pending, &proof, &base, mounted.staged_index())
                    .map_err(tape)?;
            debt.require_metadata(time, &attributes).map_err(tape)?;
            proof.debt = debt.fingerprint();
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved, registered, _) =
                pending_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if fresh.fingerprint() != pending.fingerprint()
                || saved != issue
                || registered.is_some()
            {
                return Err(tape(corrupt()));
            }
            if let Some(prefix) = paged_prefix {
                require_paged_prefix_at(&tr, prefix, &pending)
                    .await
                    .map_err(tape)?;
            }
            debt.store_at(&tr, &pending).await.map_err(tape)?;
            tr.set(&pending.phase_key(b"body/"), &proof.encode());
            if initial_paged || paged_prefix.is_some() {
                if initial_paged
                    && !paged::require_initial_shared_at(&tr, &pending)
                        .await
                        .map_err(tape)?
                {
                    return Err(tape(corrupt()));
                }
                let first = pending.plan().members()[0].intent();
                let group = PagedSharedGroup::load_at(&tr, first, pending.plan().group(), false)
                    .await
                    .map_err(tape)?;
                paged::prepare_shared_registered_at(&tr, &group)
                    .await
                    .map_err(tape)?;
            }
            end.check(&transport)?;
            transport.check()?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(tape)?;
            #[cfg(test)]
            if stop_after_registration {
                return Err(tape(CatalogError::Client(
                    foundationdb::FdbError::from_code(1021),
                )));
            }
            proof
        };
        let witness = PublicationWitness {
            route,
            epoch,
            key,
            proof: &proof,
            volume: &mounted,
            end: &end,
            paged_prefix,
        };
        witness.check().map_err(tape)?;
        let outcomes = self
            .publish_verified_standalone_shared_group(pending, &witness)
            .await
            .map_err(tape)?;
        witness.check().map_err(tape)?;
        Ok(outcomes)
    }
}
