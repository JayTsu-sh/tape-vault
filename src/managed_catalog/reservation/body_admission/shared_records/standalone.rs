//! Standalone delayed shared record producer and cold original recovery.
//! No client body is persisted. An incomplete physical append remains fenced.
use super::*;
use crate::ltfs::volume::SharedBodyEnd;
use crate::scsi::{reservation::ReservationKey, transport::ScsiTransport};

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
    mixed::require_cold_scope_at(tr, &pending, route, epoch, key).await?;
    if !durable::debt::frontier::paged::require_current_shared_at(tr, &pending).await? {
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

pub(super) struct PublicationWitness<'a, 'device> {
    route: ActiveLibraryRoute,
    epoch: u64,
    key: ReservationKey,
    proof: &'a DeferredSharedBodyProof,
    volume: &'a LtfsVolume<'device>,
    end: &'a SharedBodyEnd,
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
        let first = pending.plan().members()[0].intent();
        let witness = PublicationWitness {
            route: pending.plan().route,
            epoch: first.owner_epoch,
            key: pending.plan().reservation(),
            proof: &proof,
            volume,
            end: &end,
        };
        let outcomes = self
            .publish_verified_standalone_shared_group(pending, &witness)
            .await
            .map_err(tape)?;
        witness.check().map_err(tape)?;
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
        // The standalone physical replay cannot authenticate the earlier typed
        // prefix. A paged shared pending original must await prefix recovery.
        if durable::debt::frontier::paged::require_current_shared_at(&tr, &pending)
            .await
            .map_err(tape)?
        {
            return Err(TapeError::Refused {
                reason: "分页共享原组等待完整前缀恢复".into(),
            });
        }
        drop(tr);
        let transport = deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mut mounted = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        let base = mounted.index().clone();
        let time = issue_time(&pending, &issue).map_err(tape)?;
        let attributes = metadata.attributes(pending.plan()).map_err(tape)?;
        let mut end = mounted.restore_unregistered_shared_body(
            pending.plan(),
            pending.proof(),
            &base,
            time,
            pending.plan().start_block(),
            &[],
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
            debt.store_at(&tr, &pending).await.map_err(tape)?;
            tr.set(&pending.phase_key(b"body/"), &proof.encode());
            end.check(&transport)?;
            transport.check()?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(tape)?;
            proof
        };
        let witness = PublicationWitness {
            route,
            epoch,
            key,
            proof: &proof,
            volume: &mounted,
            end: &end,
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
