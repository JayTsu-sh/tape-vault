//! Shared originals in the same authenticated group prefix as typed ordinary originals.
use super::*;

pub(in crate::managed_catalog::reservation::body_admission) type SharedGroupSummary =
    ([u8; 32], [u8; 32], [u8; 32], u64, u64, usize);

pub(super) fn shared_summary(
    proof: &DeferredSharedBodyProof,
    debt: &deferred_debt::Debt,
) -> Result<SharedGroupSummary> {
    let (before_uid, after_uid, debt_bytes) = debt.group_bounds()?;
    Ok((
        Sha256::digest(proof.encode()).into(),
        debt.base_view()?,
        debt.after_view()?,
        before_uid,
        after_uid,
        debt_bytes,
    ))
}

pub(in crate::managed_catalog::reservation::body_admission) struct PagedSharedGroup {
    pub(super) group: deferred_publish::Group,
    debt: deferred_debt::Debt,
}

impl PagedSharedGroup {
    pub(in crate::managed_catalog::reservation::body_admission) async fn load_at(
        tr: &Transaction,
        original: &ActiveFileIntent,
        id: Uuid,
        historical: bool,
    ) -> Result<Self> {
        let group =
            deferred_publish::Group::load_at(tr, original.namespace, original.volume_id, id)
                .await?;
        if group.settled != historical || group.pending.plan().members()[0].intent() != original {
            return Err(CatalogError::Corrupt("分页共享原组状态不同"));
        }
        let debt = deferred_debt::Debt::load_at(tr, &group.pending, &group.proof).await?;
        Ok(Self { group, debt })
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn require_published(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        self.group.require_published(tr).await
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn pending(
        &self,
    ) -> &DeferredSharedReservation {
        &self.group.pending
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn publication(&self) -> Vec<u8> {
        self.group.publication()
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn plan(
        &self,
    ) -> &SharedRecordPlan {
        self.group.pending.plan()
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn proof(
        &self,
    ) -> &SharedRecordProof {
        self.group.pending.proof()
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn members(
        &self,
    ) -> &[deferred_debt::PreparedMember] {
        &self.group.members
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn replay(
        &self,
        working: crate::ltfs::index::LtfsIndex,
    ) -> Result<crate::ltfs::index::LtfsIndex> {
        self.debt.replay(&self.group.pending, &working)
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn publication_keys(
        &self,
    ) -> Result<Vec<Vec<u8>>> {
        let mut keys = Vec::new();
        for member in self.members() {
            keys.extend(
                deferred_publish::logical_rows(member)?
                    .into_iter()
                    .map(|(key, _)| key),
            );
        }
        Ok(keys)
    }
    pub(in crate::managed_catalog::reservation::body_admission) fn summary(
        &self,
    ) -> Result<SharedGroupSummary> {
        shared_summary(&self.group.proof, &self.debt)
    }
}

pub(in crate::managed_catalog::reservation::body_admission) async fn load_pending_at(
    tr: &Transaction,
    original: &ActiveFileIntent,
    group: Uuid,
    historical: bool,
) -> Result<DeferredSharedReservation> {
    let key = if historical {
        shared_phase_key(
            original.namespace,
            original.volume_id,
            group,
            b"settled-original/",
        )
    } else {
        [volume_prefix(original).as_slice(), group.as_bytes()].concat()
    };
    let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
    let pending = DeferredSharedReservation::decode(&raw)?;
    if pending.plan().group() != group
        || pending.plan().members()[0].intent().namespace != original.namespace
        || pending.plan().index().volume_uuid != original.volume_id
    {
        return Err(CatalogError::Corrupt("分页共享原预约身份不同"));
    }
    Ok(pending)
}

/// A compact identity read for the authenticated MMR leaf. Full logical
/// publication and retirement checks must be left to the caller to avoid
/// recursive checkpoint proof loading.
pub(in crate::managed_catalog::reservation::body_admission) async fn load_original_identity_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    group: Uuid,
) -> Result<DeferredSharedReservation> {
    let active_key = [
        volume_prefix_for(namespace, volume).as_slice(),
        group.as_bytes(),
    ]
    .concat();
    let historical_key = shared_phase_key(namespace, volume, group, b"settled-original/");
    let (active, historical) = futures_util::try_join!(
        async { Ok::<_, CatalogError>(tr.get(&active_key, false).await?) },
        async { Ok::<_, CatalogError>(tr.get(&historical_key, false).await?) },
    )?;
    let raw = match (active, historical) {
        (Some(raw), None) | (None, Some(raw)) => raw,
        _ => return Err(CatalogError::Corrupt("分页共享原身份重复或缺失")),
    };
    let pending = DeferredSharedReservation::decode(&raw)?;
    let plan = pending.plan();
    if plan.group() != group
        || plan.index().volume_uuid != volume
        || plan.members()[0].intent().namespace != namespace
    {
        return Err(CatalogError::Corrupt("分页共享原身份不同"));
    }
    Ok(pending)
}

pub(in crate::managed_catalog::reservation::body_admission) async fn load_original_member_identity_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    epoch: u64,
    operation: Uuid,
) -> Result<ActiveFileIntent> {
    let raw = tr
        .get(
            &deferred_publish::source_key(namespace, volume, epoch, operation),
            false,
        )
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if raw.len() != 52 || !raw.starts_with(b"SDS1") {
        return Err(CatalogError::Corrupt("分页共享原发布身份不同"));
    }
    let pending = load_original_identity_at(tr, namespace, volume, uuid_from(&raw[4..20])?).await?;
    let member = pending
        .plan()
        .members()
        .iter()
        .find(|member| {
            let intent = member.intent();
            intent.request_epoch == epoch && intent.operation_id == operation
        })
        .ok_or(CatalogError::Incomplete)?;
    Ok(member.intent().clone())
}

use crate::ltfs::volume::DeferredSharedIssueGuard;
use durable::debt::frontier::paged;
fn catalog(error: CatalogError) -> TapeError {
    TapeError::Catalog(error.to_string())
}
pub(super) async fn require_initial_paged_attempt_at(
    tr: &Transaction,
    pending: &DeferredSharedReservation,
) -> Result<bool> {
    paged::require_initial_shared_at(tr, pending).await
}
async fn require_attempt_at(tr: &Transaction, pending: &DeferredSharedReservation) -> Result<()> {
    let plan = pending.plan();
    let first = plan.members()[0].intent();
    if !paged::require_current_shared_at(tr, pending).await? {
        return Err(CatalogError::PoolBusy);
    }
    volume_write_binding::require_for_route(
        tr,
        &first.library_serial,
        plan.route,
        first.owner_epoch,
        first.volume_id,
    )
    .await?;
    volume_write_binding::require_execution_at(
        tr,
        first.namespace,
        first.volume_id,
        first.owner_epoch,
    )
    .await?;
    volume_write_binding::require_body_reservation_at(tr, first, plan.reservation()).await?;
    if tr.get(&pending.0.key(), false).await?.as_deref() != Some(pending.encode().as_slice()) {
        return Err(CatalogError::Corrupt("分页共享原预约改变"));
    }
    standalone::require_body_only_at(tr, pending).await?;
    standalone::require_original_metadata_at(tr, pending).await?;
    Ok(())
}
impl ManagedCatalog {
    pub(crate) async fn reserve_paged_shared_records_with_guard(
        &self,
        volume: &LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &DeferredSharedIssueGuard<'_>,
    ) -> TapeResult<()> {
        Box::pin(
            self.reserve_paged_shared_records_queueable_with_guard(
                volume, prior, packed, guard, false,
            ),
        )
        .await
    }

    pub(crate) async fn reserve_paged_shared_records_queueable_with_guard(
        &self,
        volume: &LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &DeferredSharedIssueGuard<'_>,
        queueable: bool,
    ) -> TapeResult<()> {
        volume.require_shared_mixed_baseline(prior, guard)?;
        let pending = DeferredSharedReservation::new(packed).map_err(catalog)?;
        let start = volume.next_deferred_body_start(prior)?;
        let plan = pending.plan();
        if start.block != plan.start_block()
            || ActiveIndexIdentity::from(start.index) != plan.index()
            || start.reservation != plan.reservation()
            || start.partition != plan.partition()
        {
            return Err(TapeError::ReadIntegrity("分页共享实际起点不同"));
        }
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        let first = plan.members()[0].intent();
        standalone::require_body_only_at(&tr, &pending)
            .await
            .map_err(catalog)?;
        deferred_debt::Debt::require_absent_at(&tr, &pending)
            .await
            .map_err(catalog)?;
        SharedMetadata::require_absent_at(&tr, &pending)
            .await
            .map_err(catalog)?;
        packed
            .metadata
            .require_source_at(&tr, plan)
            .await
            .map_err(catalog)?;
        for phase in [b"issued/".as_slice(), b"body/", b"cancelled/"] {
            if tr
                .get(&pending.phase_key(phase), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .is_some()
            {
                return Err(catalog(CatalogError::PoolBusy));
            }
        }
        if tr
            .get(&pending.0.key(), false)
            .await
            .map_err(CatalogError::from)
            .map_err(catalog)?
            .is_some()
        {
            return Err(catalog(CatalogError::PoolBusy));
        }
        paged::reserve_shared_next_at(&tr, &pending, prior)
            .await
            .map_err(catalog)?;
        let pool = first
            .pool_id
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        let raw = tr
            .get(&control::pool_key(first.namespace, pool), false)
            .await
            .map_err(CatalogError::from)
            .map_err(catalog)?
            .ok_or_else(|| catalog(CatalogError::Incomplete))?;
        let policy = control::decode_pool(pool, &raw).map_err(catalog)?;
        let count = active_volume::file_count_at(&tr, &first.library_serial, first.volume_id)
            .await
            .map_err(catalog)?
            .checked_add(prior.files() as u64)
            .and_then(|count| count.checked_add(plan.members().len() as u64))
            .ok_or_else(|| catalog(CatalogError::PoolBusy))?;
        if count > policy.file_limit {
            return Err(catalog(CatalogError::PoolBusy));
        }
        control::fs_node_tasks::require_pool_writable_in(&tr, first.namespace, pool, true)
            .await
            .map_err(catalog)?;
        for member in plan.members() {
            mixed::require_independent_member_at(&tr, member.intent())
                .await
                .map_err(catalog)?;
            if Self::reserve_active_file_at(
                &tr,
                member.intent(),
                control::reclaim::ReclaimProtocolContext::Single,
                None,
                GroupVerification::PagedShared,
            )
            .await
            .map_err(catalog)?
                != PublishOutcome::Registered
            {
                return Err(catalog(CatalogError::PoolBusy));
            }
        }
        let padding = (plan.physical_bytes - plan.valid_bytes) as u64;
        if padding != 0 {
            volume_write_binding::plan_space_debit_bytes(&tr, first, padding, false)
                .await
                .map_err(catalog)?
                .ok_or_else(|| catalog(CatalogError::OwnerFenced))?
                .apply(&tr);
        }
        packed.metadata.store_at(&tr, &pending);
        tr.set(&pending.0.key(), &pending.encode());
        if !paged::require_current_shared_at(&tr, &pending)
            .await
            .map_err(catalog)?
        {
            return Err(catalog(CatalogError::PoolBusy));
        }
        if queueable {
            Box::pin(volume_write_binding::qualify_open_paged_route_at(
                &tr,
                plan.route,
                first,
                plan.reservation(),
                true,
            ))
            .await
            .map_err(catalog)?;
        }
        guard.check()?;
        tr.commit()
            .await
            .map_err(foundationdb::FdbError::from)
            .map_err(CatalogError::from)
            .map_err(catalog)?;
        guard.check()
    }
    pub(crate) async fn append_publish_paged_shared_group_on_lane(
        &self,
        volume: &mut LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &DeferredSharedIssueGuard<'_>,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let pending = DeferredSharedReservation::new(packed).map_err(catalog)?;
        let plan = pending.plan();
        let first = plan.members()[0].intent();
        volume.require_shared_mixed_baseline(prior, guard)?;
        let result = async {
            let base = volume.staged_index().clone();
            let issue = {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                require_attempt_at(&tr, &pending).await.map_err(catalog)?;
                deferred_debt::Debt::require_absent_at(&tr, &pending)
                    .await
                    .map_err(catalog)?;
                let key = pending.phase_key(b"issued/");
                if tr
                    .get(&key, false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
                {
                    return Err(catalog(CatalogError::PoolBusy));
                }
                let raw = standalone::issue_value(
                    &pending,
                    guard.fingerprint(),
                    &crate::ltfs::label::ltfs_time_now(),
                );
                guard.check()?;
                tr.set(&key, &raw);
                tr.commit()
                    .await
                    .map_err(foundationdb::FdbError::from)
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                raw
            };
            let time = standalone::issue_time(&pending, &issue).map_err(catalog)?;
            let attrs = packed.metadata.attributes(plan).map_err(catalog)?;
            let mut end = volume.append_mixed_shared_records(
                mixed::IssuedMixedSharedRecords {
                    prior,
                    packed,
                    time,
                    attributes: &attrs,
                },
                guard,
            )?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            require_attempt_at(&tr, &pending).await.map_err(catalog)?;
            if tr
                .get(&pending.phase_key(b"issued/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(catalog)?
                .as_deref()
                != Some(issue.as_slice())
                || tr
                    .get(&pending.phase_key(b"body/"), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
            {
                return Err(catalog(CatalogError::PoolBusy));
            }
            let mut proof = DeferredSharedBodyProof {
                original: pending.fingerprint(),
                issued: Sha256::digest(&issue).into(),
                device: volume.verify_deferred_shared_body_end(&mut end)?,
                debt: [0; 32],
            };
            let debt = deferred_debt::Debt::capture(&pending, &proof, &base, volume.staged_index())
                .map_err(catalog)?;
            debt.require_metadata(time, &attrs).map_err(catalog)?;
            proof.debt = debt.fingerprint();
            debt.store_at(&tr, &pending).await.map_err(catalog)?;
            tr.set(&pending.phase_key(b"body/"), &proof.encode());
            let group = PagedSharedGroup::load_at(&tr, first, plan.group(), false)
                .await
                .map_err(catalog)?;
            paged::prepare_shared_registered_at(&tr, &group)
                .await
                .map_err(catalog)?;
            volume.require_mixed_shared_body_witness(&end)?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            volume.require_mixed_shared_body_witness(&end)?;
            let source = Sha256::digest(proof.encode()).into();
            let after = debt.after_view().map_err(catalog)?;
            let witness = standalone::PublicationWitness::new(
                plan.route,
                first.owner_epoch,
                plan.reservation(),
                &proof,
                volume,
                &end,
            );
            let outcomes = self
                .publish_verified_standalone_shared_group(
                    DeferredSharedReservation::new(packed).map_err(catalog)?,
                    &witness,
                )
                .await
                .map_err(catalog)?;
            witness.check().map_err(catalog)?;
            volume.activate_paged_shared_tail(prior, &end, source, after)?;
            Ok::<_, TapeError>(outcomes)
        }
        .await;
        if result.is_err() {
            volume.retain_deferred_body_attempt(plan.reservation());
        }
        result
    }
}
