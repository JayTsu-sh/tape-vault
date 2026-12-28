//! Isolated mixed frontier. The old live frontier and admission decoders
//! independently refuse this format. A separate one-shot mixed issue is
//! required before mutating the shared tail.
mod checkpoint;
use super::*;
pub(super) use checkpoint::require_no_target_history_at;
pub(in crate::managed_catalog) use checkpoint::{
    confirmed_historical_ordinary_at, mixed_history_description_at,
};
use durable::MixedOrdinary;

struct MixedReservation {
    ordinary: MixedOrdinary,
    shared: DeferredSharedReservation,
}

impl MixedReservation {
    async fn load_at(
        tr: &Transaction,
        leader: &ActiveFileIntent,
        shared: DeferredSharedReservation,
    ) -> Result<Self> {
        Self::load_mode(tr, leader, shared, true).await
    }

    async fn load_mode(
        tr: &Transaction,
        leader: &ActiveFileIntent,
        shared: DeferredSharedReservation,
        write: bool,
    ) -> Result<Self> {
        let plan = shared.plan();
        // Reserve every maximum shared member debt value and one extra
        // value for the fixed-size manifest before any physical work.
        let shared_debt_bytes = (plan.members.len() + 1) * deferred_debt::MAX_MEMBER_BYTES;
        let ordinary = MixedOrdinary::load_at(
            tr,
            leader,
            plan.members.len(),
            plan.valid_bytes as u64,
            shared_debt_bytes,
            write,
        )
        .await?;
        Self::require_pair(&ordinary, &shared)?;
        let first = &ordinary.admissions[0];
        if !write {
            return Ok(Self { ordinary, shared });
        }
        let namespace = leader.namespace;
        let volume = leader.volume_id;
        volume_write_binding::require_execution_at(tr, namespace, volume, leader.owner_epoch)
            .await?;
        ManagedCatalog::verify_reserved_append_tail_at(
            tr,
            &leader.library_serial,
            plan.route,
            leader.owner_epoch,
            first.index,
            first.start_block,
        )
        .await?;
        if active_volume::deferred_ip_debt_at(tr, volume)
            .await?
            .is_some()
            || tr
                .get(&active_volume::deferred_maintenance_key(volume), false)
                .await?
                .is_some()
            || tr
                .get(
                    &active_batch::batch_key(volume, leader.volume_generation),
                    false,
                )
                .await?
                .is_some()
            || tr
                .get(
                    &active_batch::prepared_batch_key(volume, leader.volume_generation),
                    false,
                )
                .await?
                .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        control::node_attempts::require_no_node_pending_at(tr, volume).await?;
        let pool = leader.pool_id.ok_or(CatalogError::Incomplete)?;
        control::fs_node_tasks::require_pool_writable_in(tr, namespace, pool, true).await?;
        for admission in &ordinary.admissions {
            require_independent_member_at(tr, &admission.original).await?;
        }
        for member in plan.members() {
            require_independent_member_at(tr, member.intent()).await?;
        }
        Ok(Self { ordinary, shared })
    }

    fn require_pair(ordinary: &MixedOrdinary, shared: &DeferredSharedReservation) -> Result<()> {
        shared.require_multiple_members()?;
        Self::require_pair_plan(ordinary, shared.plan())
    }

    fn require_pair_plan(ordinary: &MixedOrdinary, plan: &SharedRecordPlan) -> Result<()> {
        let leader = ordinary.published.leader();
        let first = &ordinary.admissions[0];
        let shared_first = plan.members[0].intent();
        if first.route != plan.route
            || first.index != plan.index
            || first.reservation != plan.reservation
            || first.partition != plan.partition
            || first.block_size as usize != BATCH_RECORD_BYTES
            || first.batch == plan.group
            || ordinary.published.body_end() != plan.start_block
            || leader.namespace != shared_first.namespace
            || leader.library_serial != shared_first.library_serial
            || leader.volume_id != shared_first.volume_id
            || leader.volume_generation != shared_first.volume_generation
            || leader.volume_scan_id != shared_first.volume_scan_id
            || leader.pool_id != shared_first.pool_id
            || leader.owner_epoch != shared_first.owner_epoch
        {
            return Err(CatalogError::PoolBusy);
        }
        for prior in &ordinary.admissions {
            let original = &prior.original;
            if plan.members.iter().any(|member| {
                let next = member.intent();
                (original.request_epoch, original.operation_id)
                    == (next.request_epoch, next.operation_id)
                    || original.file_id == next.file_id
                    || (original.parent == next.parent && original.name == next.name)
            }) {
                return Err(CatalogError::PoolBusy);
            }
        }
        Ok(())
    }

    fn leader(&self) -> &ActiveFileIntent {
        self.ordinary.published.leader()
    }

    fn live_key(&self) -> Vec<u8> {
        let original = self.leader();
        live_frontier_key(original.namespace, original.volume_id)
    }

    /// Exact full admission union and original claim values, including each
    /// original Q reservation's encoded permit. No subset can authorize a
    /// rollback or an ordinary prefix checkpoint.
    async fn claims_at(&self, tr: &Transaction, include_shared: bool) -> Result<[u8; 32]> {
        let leader = self.leader();
        let mut admissions = self
            .ordinary
            .admissions
            .iter()
            .map(|admission| (record_key(&admission.original), admission.encode()))
            .collect::<Vec<_>>();
        let mut intents = self
            .ordinary
            .admissions
            .iter()
            .map(|admission| &admission.original)
            .collect::<Vec<_>>();
        if include_shared {
            admissions.push((self.shared.0.key(), self.shared.encode()));
            intents.extend(
                self.shared
                    .plan()
                    .members()
                    .iter()
                    .map(SharedRecordMember::intent),
            );
        }
        let found = read_page(
            tr,
            &volume_prefix(leader),
            None,
            MAX_DEFERRED_GROUP_FILES,
            false,
        )
        .await?;
        if found.next.is_some()
            || found.items.len() != admissions.len()
            || !admissions
                .iter()
                .all(|(key, value)| found.items.iter().any(|(k, v)| k == key && v == value))
        {
            return Err(CatalogError::Corrupt("混合前沿原预约范围不同"));
        }
        let found = read_page(
            tr,
            &super::super::super::volume_prefix(leader.volume_id, leader.volume_generation),
            None,
            MAX_DEFERRED_GROUP_FILES,
            false,
        )
        .await?;
        if found.next.is_some()
            || found.items.len() != intents.len()
            || !read_page(
                tr,
                &super::super::super::upgraded_prefix(leader.volume_id, leader.volume_generation),
                None,
                1,
                false,
            )
            .await?
            .items
            .is_empty()
        {
            return Err(CatalogError::Corrupt("混合前沿原卷占用不同"));
        }
        let mut root = Sha256::new().chain_update(b"tape-rs/mixed-frontier-claims/1");
        for intent in intents {
            let key = super::super::super::reservation_key(intent);
            let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
            let (saved, _) = matching_at(tr, &receipt_stub(intent))
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if saved != *intent
                || !claims_match(tr, intent).await?
                || !found.items.iter().any(|(key, value)| {
                    *key == super::super::super::volume_key(intent)
                        && value.as_slice() == intent.namespace.as_bytes()
                })
            {
                return Err(CatalogError::Corrupt("混合前沿原成员占用不同"));
            }
            root.update((key.len() as u64).to_be_bytes());
            root.update(key);
            root.update((raw.len() as u64).to_be_bytes());
            root.update(raw.as_ref());
        }
        Ok(root.finalize().into())
    }

    fn envelope(&self, claims: [u8; 32]) -> Vec<u8> {
        durable::encode_mixed_live(
            &self.live_key(),
            &self.ordinary.original_live,
            self.shared.fingerprint(),
            claims,
        )
    }

    async fn require_exact_at(&self, tr: &Transaction) -> Result<Vec<u8>> {
        SharedMetadata::load_at(tr, &self.shared).await?;
        let claims = self.claims_at(tr, true).await?;
        let expected = self.envelope(claims);
        if tr.get(&self.live_key(), false).await?.as_deref() != Some(expected.as_slice()) {
            return Err(CatalogError::PoolBusy);
        }
        Ok(expected)
    }

    fn cancelled_value(leader: &ActiveFileIntent, shared: &DeferredSharedReservation) -> Vec<u8> {
        let proof = Sha256::new()
            .chain_update(b"tape-rs/mixed-frontier-cancelled/1")
            .chain_update(live_frontier_key(leader.namespace, leader.volume_id))
            .chain_update(leader.request_epoch.to_be_bytes())
            .chain_update(leader.operation_id.as_bytes())
            .chain_update(super::super::super::encode(leader, 0))
            .chain_update(shared.fingerprint())
            .finalize();
        [b"MFC1".as_slice(), proof.as_slice()].concat()
    }
}

pub(super) async fn require_independent_member_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<()> {
    if control::reclaim::require_intent_in(
        tr,
        intent,
        control::reclaim::ReclaimProtocolContext::Single,
    )
    .await?
    .is_some()
        || control::replicated_pools::archive::authorize_deferred_member(tr, intent, false).await?
        || s3_upload::parents::for_receipt(tr, &receipt_stub(intent))
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

/// These original rows are impossible in the mixed live protocol, regardless
/// of whether the shared directory publication has already committed.
async fn require_exclusive_mixed_scope_at(
    tr: &Transaction,
    shared: &DeferredSharedReservation,
) -> Result<()> {
    for phase in [b"mixed-original/".as_slice(), b"mixed-settled/"] {
        if tr.get(&shared.phase_key(phase), false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    checkpoint::require_no_target_history_at(tr, shared).await?;
    require_no_standalone_mixed_scope_at(tr, shared).await
}

async fn require_no_standalone_mixed_scope_at(
    tr: &Transaction,
    shared: &DeferredSharedReservation,
) -> Result<()> {
    if tr.get(&shared.0.execution_key(), false).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    for phase in [
        b"checkpoint/".as_slice(),
        b"checkpoint-issued/",
        b"settled/",
        b"settled-original/",
    ] {
        if tr.get(&shared.phase_key(phase), false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    for member in shared.plan().members() {
        let intent = member.intent();
        let stub = receipt_stub(intent);
        if tr.get(&requests::intent_key(&stub), false).await?.is_some()
            || tr.get(&record_key(intent), false).await?.is_some()
            || tr
                .get(&super::super::super::upgraded_key_for(&stub), false)
                .await?
                .is_some()
            || tr
                .get(&active_batch::claim_key(&stub), false)
                .await?
                .is_some()
            || durable::group_manifest_exists(tr, intent).await?
            || durable::member_evidence_exists(tr, intent).await?
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

pub(super) async fn require_body_only_scope_at(
    tr: &Transaction,
    shared: &DeferredSharedReservation,
) -> Result<()> {
    require_exclusive_mixed_scope_at(tr, shared).await?;
    for phase in [
        b"mixed-envelope/".as_slice(),
        b"mixed-plan/",
        b"mixed-issued/",
    ] {
        if tr.get(&shared.phase_key(phase), false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    if tr
        .get(&shared.phase_key(b"published/"), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    for member in shared.plan().members() {
        let intent = member.intent();
        let stub = receipt_stub(intent);
        durable::DeferredBodySource::require_ordinary_receipt_at(tr, &stub).await?;
        if tr
            .get(
                &upload_receipts::record_key(
                    intent.namespace,
                    intent.request_epoch,
                    intent.operation_id,
                ),
                false,
            )
            .await?
            .is_some()
            || tr
                .get(
                    &deferred_publish::source_key(
                        intent.namespace,
                        intent.volume_id,
                        intent.request_epoch,
                        intent.operation_id,
                    ),
                    false,
                )
                .await?
                .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

async fn require_no_execution_at(
    tr: &Transaction,
    shared: &DeferredSharedReservation,
) -> Result<()> {
    require_body_only_scope_at(tr, shared).await?;
    if tr
        .get(&shared.phase_key(b"issued/"), false)
        .await?
        .is_some()
        || tr.get(&shared.phase_key(b"body/"), false).await?.is_some()
        || tr
            .get(&shared.phase_key(b"suffix-issued/"), false)
            .await?
            .is_some()
        || !read_page(tr, &shared.phase_key(b"suffix-history/"), None, 1, false)
            .await?
            .items
            .is_empty()
    {
        return Err(CatalogError::PoolBusy);
    }
    deferred_debt::Debt::require_absent_at(tr, shared).await
}

async fn require_unpublished_at(
    tr: &Transaction,
    shared: &DeferredSharedReservation,
) -> Result<()> {
    for member in shared.plan().members() {
        let intent = member.intent();
        if tr
            .get(
                &op_key(intent.namespace, intent.request_epoch, intent.operation_id),
                false,
            )
            .await?
            .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

async fn require_unissued_at(tr: &Transaction, shared: &DeferredSharedReservation) -> Result<()> {
    require_no_execution_at(tr, shared).await?;
    require_unpublished_at(tr, shared).await
}

impl ManagedCatalog {
    pub(crate) async fn prepare_mixed_shared_metadata(
        &self,
        prior: &PublishedDeferredGroup,
        plan: &SharedRecordPlan,
    ) -> Result<SharedMetadata> {
        let tr = self.db.create_trx()?;
        let ordinary = MixedOrdinary::load_at(
            &tr,
            prior.leader(),
            plan.members.len(),
            plan.valid_bytes as u64,
            (plan.members.len() + 1) * deferred_debt::MAX_MEMBER_BYTES,
            true,
        )
        .await?;
        if ordinary.published != *prior {
            return Err(CatalogError::PoolBusy);
        }
        MixedReservation::require_pair_plan(&ordinary, plan)?;
        let metadata = SharedMetadata::capture_at(&tr, plan).await?;
        metadata.preflight(plan)?;
        Ok(metadata)
    }

    #[cfg(test)]
    pub(crate) async fn reserve_mixed_shared_records(
        &self,
        volume: &LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
    ) -> TapeResult<()> {
        let guard = volume.deferred_shared_issue_guard()?;
        self.reserve_mixed_shared_records_with_guard(volume, prior, packed, &guard)
            .await
    }

    pub(crate) async fn reserve_mixed_shared_records_with_guard(
        &self,
        volume: &LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
    ) -> TapeResult<()> {
        let catalog = |e: CatalogError| TapeError::Catalog(e.to_string());
        volume.require_shared_mixed_baseline(prior, guard)?;
        let start = volume.next_deferred_body_start(prior)?;
        let plan = packed.plan();
        if start.block_size as usize != BATCH_RECORD_BYTES
            || ActiveIndexIdentity::from(start.index) != plan.index
            || start.partition != plan.partition
            || start.block != plan.start_block
            || start.reservation != plan.reservation
        {
            return Err(TapeError::ReadIntegrity("混合共享预约原卷或连续位置不同"));
        }
        for member in plan.members() {
            let path = member.intent().ltfs_path().map_err(catalog)?;
            let (parent, _) = path
                .rsplit_once('/')
                .ok_or(TapeError::ReadIntegrity("混合共享原父目录缺失"))?;
            if volume.index().find_directory(parent).is_none()
                || volume.staged_index().find_file(&path).is_some()
            {
                return Err(TapeError::ReadIntegrity("混合共享仅允许现有父目录新文件"));
            }
        }
        guard.check()?;
        self.reserve_mixed_shared_at(prior, packed, guard)
            .await
            .map_err(catalog)?;
        guard.check()
    }

    async fn reserve_mixed_shared_at(
        &self,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
    ) -> Result<()> {
        let pending = DeferredSharedReservation::new(packed)?;
        let tr = self.db.create_trx()?;
        let reservation = MixedReservation::load_at(&tr, prior.leader(), pending).await?;
        if reservation.ordinary.published != *prior {
            return Err(CatalogError::PoolBusy);
        }
        let shared = &reservation.shared;
        packed
            .metadata
            .require_source_at(&tr, shared.plan())
            .await?;
        require_unissued_at(&tr, shared).await?;
        if tr
            .get(&shared.phase_key(b"cancelled/"), false)
            .await?
            .is_some()
        {
            return Err(CatalogError::PoolBusy);
        }
        let key = reservation.live_key();
        let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
        if raw.as_ref() != reservation.ordinary.original_live {
            SharedMetadata::load_at(&tr, shared).await?;
            let claims = reservation.claims_at(&tr, true).await?;
            if raw.as_ref() != reservation.envelope(claims) {
                return Err(CatalogError::PoolBusy);
            }
            return Ok(());
        }
        reservation.claims_at(&tr, false).await?;
        SharedMetadata::require_absent_at(&tr, shared).await?;
        // Candidate preparation saw only the last committed physical file
        // count. Both independent new-file groups consume the same volume's
        // remaining file slots, even while its DP index is still old.
        let leader = reservation.leader();
        let pool = leader.pool_id.ok_or(CatalogError::Incomplete)?;
        let raw = tr
            .get(&control::pool_key(leader.namespace, pool), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let policy = control::decode_pool(pool, &raw)?;
        let count = active_volume::file_count_at(&tr, &leader.library_serial, leader.volume_id)
            .await?
            .checked_add(
                (reservation.ordinary.admissions.len() + shared.plan().members().len()) as u64,
            )
            .ok_or(CatalogError::Invalid("混合前沿卷文件数溢出"))?;
        if count > policy.file_limit {
            return Err(CatalogError::PoolBusy);
        }
        for member in shared.plan().members() {
            if Self::reserve_active_file_at(
                &tr,
                member.intent(),
                control::reclaim::ReclaimProtocolContext::Single,
                None,
                GroupVerification::Verified,
            )
            .await?
                != PublishOutcome::Registered
            {
                return Err(CatalogError::PoolBusy);
            }
        }
        let plan = shared.plan();
        let padding = (plan.physical_bytes - plan.valid_bytes) as u64;
        if padding != 0 {
            volume_write_binding::plan_space_debit_bytes(
                &tr,
                plan.members[0].intent(),
                padding,
                false,
            )
            .await?
            .ok_or(CatalogError::OwnerFenced)?
            .apply(&tr);
        }
        tr.set(&shared.0.key(), &shared.encode());
        packed.metadata.store_at(&tr, shared);
        let claims = reservation.claims_at(&tr, true).await?;
        tr.set(&key, &reservation.envelope(claims));
        guard.check().map_err(|_| CatalogError::OwnerFenced)?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(crate) async fn cancel_mixed_shared_records(
        &self,
        leader: &ActiveFileIntent,
        packed: &PackedSharedRecords,
    ) -> Result<()> {
        validate_active_file_intent(leader)?;
        let shared = DeferredSharedReservation::new(packed)?;
        let tr = self.db.create_trx()?;
        let cancelled = shared.phase_key(b"cancelled/");
        let value = MixedReservation::cancelled_value(leader, &shared);
        if tr.get(&cancelled, false).await?.as_deref() == Some(value.as_slice()) {
            require_no_execution_at(&tr, &shared).await?;
            SharedMetadata::require_absent_at(&tr, &shared).await?;
            if tr.get(&shared.0.key(), false).await?.is_some() {
                return Err(CatalogError::PoolBusy);
            }
            let key = live_frontier_key(leader.namespace, leader.volume_id);
            if let Some(raw) = tr.get(&key, false).await?
                && durable::mixed_live_shared_proof(&raw, &key)? == Some(shared.fingerprint())
            {
                return Err(CatalogError::PoolBusy);
            }
            for member in shared.plan().members() {
                let intent = member.intent();
                if tr
                    .get(&super::super::super::reservation_key(intent), false)
                    .await?
                    .is_some()
                    || tr
                        .get(&super::super::super::volume_key(intent), false)
                        .await?
                        .is_some()
                    || tr
                        .get(
                            &op_key(intent.namespace, intent.request_epoch, intent.operation_id),
                            false,
                        )
                        .await?
                        .as_deref()
                        != Some(
                            requests::terminal_value(&cancellation_fingerprint(intent), None)
                                .as_slice(),
                        )
                {
                    return Err(CatalogError::PoolBusy);
                }
                let original_claim = super::super::super::claim_value(intent);
                for claim_key in [
                    super::super::super::path_key(intent),
                    super::super::super::file_key(intent),
                ] {
                    if let Some(claim) = tr.get(&claim_key, false).await?
                        && (claim.len() != original_claim.len() || claim.as_ref() == original_claim)
                    {
                        return Err(CatalogError::PoolBusy);
                    }
                }
            }
            return Ok(());
        }
        if tr.get(&cancelled, false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
        let reservation = MixedReservation::load_at(&tr, leader, shared).await?;
        let shared = &reservation.shared;
        require_unissued_at(&tr, shared).await?;
        let claims = reservation.claims_at(&tr, true).await?;
        let key = reservation.live_key();
        if tr.get(&key, false).await?.as_deref() != Some(reservation.envelope(claims).as_slice()) {
            return Err(CatalogError::PoolBusy);
        }
        for member in shared.plan().members() {
            let intent = member.intent();
            let (_, permit) = matching_at(&tr, &receipt_stub(intent))
                .await?
                .ok_or(CatalogError::Incomplete)?;
            maintenance::release(&tr, intent.namespace, permit)
                .await?
                .apply(&tr);
            tr.set(
                &op_key(intent.namespace, intent.request_epoch, intent.operation_id),
                &requests::terminal_value(&cancellation_fingerprint(intent), None),
            );
            super::super::super::clear(&tr, intent);
        }
        volume_write_binding::refund_unissued_shared_space_at(
            &tr,
            shared.plan().members[0].intent(),
            shared.plan().physical_bytes as u64,
        )
        .await?;
        let metadata = SharedMetadata::load_at(&tr, shared).await?;
        metadata.clear_at(&tr, shared);
        tr.clear(&shared.0.key());
        tr.set(&key, &reservation.ordinary.original_live);
        tr.set(&cancelled, &value);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }
}

/// The separate mixed issue token can only be minted after the exact SDI2
/// transaction commits. It carries the original published ordinary prefix.
pub(crate) struct IssuedMixedSharedRecords<'a> {
    pub(super) prior: &'a PublishedDeferredGroup,
    pub(super) packed: &'a PackedSharedRecords,
    pub(super) time: &'a str,
    pub(super) attributes: &'a [Option<crate::ltfs::volume::FileMetadata>],
}

impl<'a> IssuedMixedSharedRecords<'a> {
    pub(crate) fn parts(
        self,
    ) -> (
        &'a PublishedDeferredGroup,
        &'a PackedSharedRecords,
        &'a str,
        &'a [Option<crate::ltfs::volume::FileMetadata>],
    ) {
        (self.prior, self.packed, self.time, self.attributes)
    }
}

fn mixed_issue_value(
    reservation: &MixedReservation,
    envelope: &[u8],
    guard: [u8; 32],
    time: &str,
) -> Vec<u8> {
    let mut raw = [
        b"SDI2".as_slice(),
        &reservation.shared.fingerprint(),
        Sha256::digest(envelope).as_slice(),
        &guard,
        time.as_bytes(),
    ]
    .concat();
    let seal = Sha256::new()
        .chain_update(b"tape-rs/mixed-shared-issue/2")
        .chain_update(reservation.shared.phase_key(b"issued/"))
        .chain_update(&raw)
        .finalize();
    raw.extend_from_slice(&seal);
    raw
}

/// The original creation time is part of the one-shot issue, so cold
/// reconstruction does not invent new file attributes after lost registration.
fn mixed_issue_time<'a>(
    reservation: &MixedReservation,
    envelope: &[u8],
    issue: &'a [u8],
) -> Result<&'a str> {
    let corrupt = || CatalogError::Corrupt("混合共享原发令证明不同");
    if issue.len() != 162 || issue[68..100] == [0; 32] {
        return Err(corrupt());
    }
    let time = std::str::from_utf8(&issue[100..130]).map_err(|_| corrupt())?;
    crate::ltfs::index::MetadataChange {
        modify_time: Some(time.to_owned()),
        ..Default::default()
    }
    .validate()
    .map_err(|_| corrupt())?;
    if mixed_issue_value(
        reservation,
        envelope,
        issue[68..100].try_into().expect("issue length"),
        time,
    ) != issue
    {
        return Err(corrupt());
    }
    Ok(time)
}

async fn require_mixed_issued_at(
    tr: &Transaction,
    reservation: &MixedReservation,
) -> Result<Vec<u8>> {
    require_body_only_scope_at(tr, &reservation.shared).await?;
    require_unpublished_at(tr, &reservation.shared).await?;
    let metadata = SharedMetadata::load_at(tr, &reservation.shared).await?;
    metadata
        .require_source_at(tr, reservation.shared.plan())
        .await?;
    require_sealed_mixed_issue_at(tr, reservation).await
}

async fn require_sealed_mixed_issue_at(
    tr: &Transaction,
    reservation: &MixedReservation,
) -> Result<Vec<u8>> {
    let envelope = reservation.require_exact_at(tr).await?;
    let shared = &reservation.shared;
    require_exclusive_mixed_scope_at(tr, shared).await?;
    if tr
        .get(&shared.phase_key(b"cancelled/"), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    let issued = tr
        .get(&shared.phase_key(b"issued/"), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    mixed_issue_time(reservation, &envelope, &issued)?;
    Ok(issued.to_vec())
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn append_mixed_shared_body(
        &self,
        volume: &mut LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
    ) -> TapeResult<DeferredSharedBodyProof> {
        self.fixture_append_mixed_with_hooks(
            volume,
            prior,
            packed,
            async { Ok(()) },
            async { Ok(()) },
            || Ok(()),
        )
        .await
    }

    pub(crate) async fn append_publish_mixed_shared_group_on_lane(
        &self,
        volume: &mut LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let tape = |e: CatalogError| TapeError::Catalog(e.to_string());
        let pending = DeferredSharedReservation::new(packed).map_err(tape)?;
        let (proof, body) = self
            .append_mixed_body_inner(
                volume,
                prior,
                packed,
                guard,
                async { Ok(()) },
                async { Ok(()) },
                || Ok(()),
            )
            .await?;
        let first = pending.plan().members()[0].intent();
        let route = pending.plan().route;
        let epoch = first.owner_epoch;
        let key = pending.plan().reservation();
        let root = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (_, loaded, root) = registered_source_at(
                &tr,
                first.namespace,
                first.volume_id,
                pending.plan().group(),
                route,
                epoch,
                key,
            )
            .await
            .map_err(tape)?;
            if loaded.pending.fingerprint() != pending.fingerprint() || loaded.proof != proof {
                return Err(TapeError::ReadIntegrity("混合共享登记原证明改变"));
            }
            root
        };
        let witness = RecoveredMixedPublication {
            route,
            epoch,
            key,
            root,
            body,
            lane: MixedPublicationLane::Mounted(volume),
        };
        witness.check().map_err(tape)?;
        let result = self
            .publish_recovered_mixed_shared_group(pending, &witness)
            .await
            .map_err(tape)?;
        witness.check().map_err(tape)?;
        Ok(result)
    }

    #[cfg(test)]
    pub(crate) async fn fixture_append_mixed_with_hooks(
        &self,
        volume: &mut LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        after_issue: impl std::future::Future<Output = TapeResult<()>>,
        after_persist: impl std::future::Future<Output = TapeResult<()>>,
        after_registration: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<DeferredSharedBodyProof> {
        let guard = volume.deferred_shared_issue_guard()?;
        self.append_mixed_body_inner(
            volume,
            prior,
            packed,
            &guard,
            after_issue,
            after_persist,
            after_registration,
        )
        .await
        .map(|(proof, _)| proof)
    }

    async fn append_mixed_body_inner(
        &self,
        volume: &mut LtfsVolume<'_>,
        prior: &PublishedDeferredGroup,
        packed: &PackedSharedRecords,
        guard: &crate::ltfs::volume::DeferredSharedIssueGuard<'_>,
        after_issue: impl std::future::Future<Output = TapeResult<()>>,
        after_persist: impl std::future::Future<Output = TapeResult<()>>,
        after_registration: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<(DeferredSharedBodyProof, crate::ltfs::volume::SharedBodyEnd)> {
        let catalog = |error: CatalogError| TapeError::Catalog(error.to_string());
        let pending = DeferredSharedReservation::new(packed).map_err(catalog)?;
        let result = async {
            guard.check()?;
            let start = volume.next_deferred_body_start(prior)?;
            let plan = packed.plan();
            if ActiveIndexIdentity::from(start.index) != plan.index()
                || start.block != plan.start_block()
                || start.partition != plan.partition()
                || start.reservation != plan.reservation()
                || start.block_size as usize != BATCH_RECORD_BYTES
            {
                return Err(TapeError::ReadIntegrity("混合共享原连续带位不同"));
            }
            let base = volume.staged_index().clone();
            let issue_key = pending.phase_key(b"issued/");
            let body_key = pending.phase_key(b"body/");
            let issue = {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                let original = MixedReservation::load_at(
                    &tr,
                    prior.leader(),
                    DeferredSharedReservation::new(packed).map_err(catalog)?,
                )
                .await
                .map_err(catalog)?;
                if original.ordinary.published != *prior {
                    return Err(catalog(CatalogError::PoolBusy));
                }
                let envelope = original.require_exact_at(&tr).await.map_err(catalog)?;
                packed
                    .metadata
                    .require_source_at(&tr, pending.plan())
                    .await
                    .map_err(catalog)?;
                require_unissued_at(&tr, &pending).await.map_err(catalog)?;
                if tr
                    .get(&pending.phase_key(b"cancelled/"), false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(catalog)?
                    .is_some()
                {
                    return Err(catalog(CatalogError::PoolBusy));
                }
                let issue = mixed_issue_value(
                    &original,
                    &envelope,
                    guard.fingerprint(),
                    &crate::ltfs::label::ltfs_time_now(),
                );
                guard.check()?;
                tr.set(&issue_key, &issue);
                tr.commit()
                    .await
                    .map_err(foundationdb::FdbError::from)
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                issue
            };
            after_issue.await?;
            // Recheck the exact committed issue and live owner after the
            // durable claim, before any tape command is issued.
            {
                let tr = self
                    .db
                    .create_trx()
                    .map_err(CatalogError::from)
                    .map_err(catalog)?;
                let original = MixedReservation::load_at(
                    &tr,
                    prior.leader(),
                    DeferredSharedReservation::new(packed).map_err(catalog)?,
                )
                .await
                .map_err(catalog)?;
                if original.ordinary.published != *prior
                    || require_mixed_issued_at(&tr, &original)
                        .await
                        .map_err(catalog)?
                        != issue
                    || tr
                        .get(&body_key, false)
                        .await
                        .map_err(CatalogError::from)
                        .map_err(catalog)?
                        .is_some()
                {
                    return Err(catalog(CatalogError::PoolBusy));
                }
                deferred_debt::Debt::require_absent_at(&tr, &pending)
                    .await
                    .map_err(catalog)?;
                guard.check()?;
            }
            let time = std::str::from_utf8(&issue[100..130]).expect("validated issue time");
            let attributes = packed
                .metadata
                .attributes(pending.plan())
                .map_err(catalog)?;
            let mut end = volume.append_mixed_shared_records(
                IssuedMixedSharedRecords {
                    prior,
                    packed,
                    time,
                    attributes: &attributes,
                },
                guard,
            )?;
            after_persist.await?;
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            let original = MixedReservation::load_at(
                &tr,
                prior.leader(),
                DeferredSharedReservation::new(packed).map_err(catalog)?,
            )
            .await
            .map_err(catalog)?;
            if original.ordinary.published != *prior
                || require_mixed_issued_at(&tr, &original)
                    .await
                    .map_err(catalog)?
                    != issue
                || tr
                    .get(&body_key, false)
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
                device: volume.verify_mixed_shared_body_end(&mut end)?,
                debt: [0; 32],
            };
            let debt = deferred_debt::Debt::capture(&pending, &proof, &base, volume.staged_index())
                .map_err(catalog)?;
            debt.require_metadata(time, &attributes).map_err(catalog)?;
            proof.debt = debt.fingerprint();
            debt.store_at(&tr, &pending).await.map_err(catalog)?;
            tr.set(&body_key, &proof.encode());
            volume.require_mixed_shared_body_witness(&end)?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(catalog)?;
            after_registration()?;
            volume.require_mixed_shared_body_witness(&end)?;
            Ok((proof, end))
        }
        .await;
        // Unknown issue, body response, or registration never opens a third
        // append or the ordinary-prefix checkpoint path.
        volume.retain_deferred_body_attempt(pending.plan().reservation());
        result
    }

    #[cfg(test)]
    pub(crate) async fn mixed_shared_body_proof(
        &self,
        leader: &ActiveFileIntent,
        packed: &PackedSharedRecords,
    ) -> Result<Option<DeferredSharedBodyProof>> {
        let tr = self.db.create_trx()?;
        let original =
            MixedReservation::load_at(&tr, leader, DeferredSharedReservation::new(packed)?).await?;
        let shared = &original.shared;
        let issue = require_mixed_issued_at(&tr, &original).await?;
        let Some(raw) = tr.get(&shared.phase_key(b"body/"), false).await? else {
            deferred_debt::Debt::require_absent_at(&tr, shared).await?;
            return Ok(None);
        };
        let proof = DeferredSharedBodyProof::decode(shared, &issue, &raw)?;
        let debt = deferred_debt::Debt::load_at(&tr, shared, &proof).await?;
        let metadata = SharedMetadata::load_at(&tr, shared).await?;
        debt.require_metadata(
            std::str::from_utf8(&issue[100..130]).expect("validated issue time"),
            &metadata.attributes(shared.plan())?,
        )?;
        if debt.base_view()? != original.ordinary.published.after_view() {
            return Err(CatalogError::Corrupt("混合共享目录原前沿不同"));
        }
        debt.prepared_members(shared, &proof)?;
        Ok(Some(proof))
    }
}

/// Discover exactly the two original kinds from the sealed live envelope and
/// bounded admission prefix. Never grant an ordinary append from this read.
fn discover_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    write: bool,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<MixedReservation>>> + Send + '_>,
> {
    Box::pin(discover_inner(tr, ns, volume, write))
}

async fn discover_inner(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    write: bool,
) -> Result<Option<MixedReservation>> {
    let key = live_frontier_key(ns, volume);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    if raw.get(32..36) != Some(b"MFX1") {
        return Ok(None);
    }
    let fingerprint =
        durable::mixed_live_shared_proof(&raw, &key)?.ok_or(CatalogError::Incomplete)?;
    let (leader_epoch, leader_operation) = durable::mixed_live_leader(&raw, &key)?;
    let prefix = volume_prefix_for(ns, volume);
    let rows = read_page(tr, &prefix, None, MAX_DEFERRED_GROUP_FILES, false).await?;
    if rows.next.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    let mut leader = None;
    let mut shared = None;
    for (key, value) in rows.items {
        let suffix = key
            .strip_prefix(prefix.as_slice())
            .ok_or(CatalogError::Incomplete)?;
        match suffix.len() {
            16 => {
                let pending = DeferredSharedReservation::decode(&value)?;
                if pending.0.key() != key
                    || pending.fingerprint() != fingerprint
                    || shared.replace(pending).is_some()
                {
                    return Err(CatalogError::Corrupt("混合共享原预约不同"));
                }
            }
            24 => {
                let admission = BodyAppendAdmission::decode(
                    &value,
                    ns,
                    read_u64(suffix),
                    uuid_from(&suffix[8..])?,
                )?;
                if admission.original.request_epoch == leader_epoch
                    && admission.original.operation_id == leader_operation
                    && leader.replace(admission.original).is_some()
                {
                    return Err(CatalogError::Corrupt("混合普通原组首成员重复"));
                }
            }
            _ => return Err(CatalogError::Corrupt("混合前沿原预约键无效")),
        }
    }
    let reservation = MixedReservation::load_mode(
        tr,
        &leader.ok_or(CatalogError::Incomplete)?,
        shared.ok_or(CatalogError::Incomplete)?,
        write,
    )
    .await?;
    reservation.require_exact_at(tr).await?;
    Ok(Some(reservation))
}

/// Discovery authenticates the original mixed envelope/claim union before
/// reporting a pending phase. It cannot grant permission to continue WRITE.
pub(super) async fn require_pending_at(
    tr: &Transaction,
    pending: &DeferredSharedReservation,
    issue: Option<&[u8]>,
) -> Result<()> {
    let first = pending.plan().members()[0].intent();
    let mixed = discover_at(tr, first.namespace, first.volume_id, false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if mixed.shared.fingerprint() != pending.fingerprint() {
        return Err(CatalogError::Corrupt("混合共享原预约不同"));
    }
    if let Some(issue) = issue {
        if require_sealed_mixed_issue_at(tr, &mixed).await? != issue {
            return Err(CatalogError::Corrupt("混合共享原发令不同"));
        }
    } else {
        require_unissued_at(tr, pending).await?;
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn confirmed_mixed_ordinary_receipt_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    receipt: &CommitReceipt,
    attempt: Option<&ActiveFileIntent>,
) -> Result<bool> {
    if attempt.is_none() {
        return Err(CatalogError::Incomplete);
    }
    let Some(mixed) = discover_at(tr, receipt.namespace, receipt.volume_id, false).await? else {
        return Ok(false);
    };
    let Some(member) = mixed
        .ordinary
        .admissions
        .iter()
        .find(|member| member.original.request() == *request)
    else {
        return Err(CatalogError::Corrupt("混合普通原成员缺失"));
    };
    if attempt != Some(&member.original)
        || !mixed.ordinary.receipts.contains(receipt)
        || !matches_receipt(&member.original, receipt)
    {
        return Err(CatalogError::Corrupt("混合普通原回执不同"));
    }
    Ok(true)
}

pub(super) fn load_group_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    group: Uuid,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<Option<deferred_publish::Group>>> + Send + '_>,
> {
    Box::pin(load_group_inner(tr, ns, volume, group))
}

async fn load_group_inner(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    group: Uuid,
) -> Result<Option<deferred_publish::Group>> {
    let mut key = volume_prefix_for(ns, volume);
    key.extend_from_slice(group.as_bytes());
    let Some(raw) = tr.get(&key, false).await? else {
        return checkpoint::settled_shared_at(tr, ns, volume, group).await;
    };
    let pending = DeferredSharedReservation::decode(&raw)?;
    let Some(issue) = tr.get(&pending.phase_key(b"issued/"), false).await? else {
        return Ok(None);
    };
    if !issue.starts_with(b"SDI2") {
        return Ok(None);
    }
    let mixed = discover_at(tr, ns, volume, false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let shared = &mixed.shared;
    if shared.plan().group() != group {
        return Err(CatalogError::Corrupt("混合共享原组不同"));
    }
    let issue = require_sealed_mixed_issue_at(tr, &mixed).await?;
    let raw = tr
        .get(&shared.phase_key(b"body/"), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let proof = DeferredSharedBodyProof::decode(shared, &issue, &raw)?;
    let debt = deferred_debt::Debt::load_at(tr, shared, &proof).await?;
    let metadata = SharedMetadata::load_at(tr, shared).await?;
    debt.require_metadata(
        std::str::from_utf8(&issue[100..130]).expect("validated issue time"),
        &metadata.attributes(shared.plan())?,
    )?;
    if debt.base_view()? != mixed.ordinary.published.after_view() {
        return Err(CatalogError::Corrupt("混合共享目录原前沿不同"));
    }
    Ok(Some(deferred_publish::Group {
        members: debt.prepared_members(shared, &proof)?,
        after_view: debt.after_view()?,
        paged_summary: None,
        pending: mixed.shared,
        proof,
        settled: false,
    }))
}

pub(super) async fn require_publication_writer_at(
    tr: &Transaction,
    pending: &DeferredSharedReservation,
) -> Result<()> {
    let first = pending.plan().members()[0].intent();
    let mixed = discover_at(tr, first.namespace, first.volume_id, true)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if mixed.shared.fingerprint() != pending.fingerprint() {
        return Err(CatalogError::PoolBusy);
    }
    require_mixed_issued_at(tr, &mixed).await?;
    Ok(())
}

// Cold recovery and checkpoint authority share the same exact current
// writer, volume baseline, and exclusion of alternate recovery paths.
pub(super) async fn require_cold_scope_at(
    tr: &Transaction,
    original: &DeferredSharedReservation,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
    paged: bool,
) -> Result<Uuid> {
    let first = original.plan().members()[0].intent();
    let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &first.library_serial,
        route,
        epoch,
        first.volume_id,
        key,
    )
    .await?;
    volume_write_binding::require_execution_at(tr, namespace, first.volume_id, epoch).await?;
    let (scan, current) =
        active_volume::observed_at(tr, &first.library_serial, first.volume_id).await?;
    if namespace != first.namespace
        || route != original.plan().route
        || scan.id != first.volume_scan_id
        || current != original.plan().index()
        || active_volume::recovery_active(tr, first.volume_id).await?
        || active_volume::deferred_ip_debt_at(tr, first.volume_id)
            .await?
            .is_some_and(|debt| !paged || debt != current)
    {
        return Err(CatalogError::PoolBusy);
    }
    active_volume::require_checkpoint_target_unoccupied_at(tr, current).await?;
    for attempt in [
        active_batch::batch_key(first.volume_id, first.volume_generation),
        active_batch::prepared_batch_key(first.volume_id, first.volume_generation),
    ] {
        if tr.get(&attempt, false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    control::node_attempts::require_no_node_pending_at(tr, first.volume_id).await?;
    Ok(namespace)
}

// A mixed checkpoint is a single compound proof over the authenticated
// ordinary frontier and the independent physical shared tail.
async fn checkpoint_source_at(
    tr: &Transaction,
    original: &DeferredSharedReservation,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
) -> Result<(MixedReservation, deferred_publish::Group, [u8; 32])> {
    let first = original.plan().members()[0].intent();
    let namespace = require_cold_scope_at(tr, &original, route, epoch, key, false).await?;
    let mixed = discover_at(tr, namespace, first.volume_id, false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if mixed.shared.fingerprint() != original.fingerprint() {
        return Err(CatalogError::PoolBusy);
    }
    let group = load_group_at(tr, namespace, first.volume_id, original.plan().group())
        .await?
        .ok_or(CatalogError::Incomplete)?;
    group.require_published(tr).await?;
    let root = checkpoint_root(&mixed, &group, &mixed.require_exact_at(tr).await?);
    Ok((mixed, group, root))
}

fn checkpoint_root(
    mixed: &MixedReservation,
    group: &deferred_publish::Group,
    envelope: &[u8],
) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/mixed-common-checkpoint/1")
        .chain_update(envelope)
        .chain_update(mixed.ordinary.published.source_proof())
        .chain_update(group.pending.fingerprint())
        .chain_update(group.proof.encode())
        .chain_update(group.after_view)
        .finalize()
        .into()
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn prepare_mixed_checkpoint(
        &self,
        packed: &PackedSharedRecords,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<crate::ltfs::volume::DeferredCheckpointDescription> {
        let tape = |e: CatalogError| TapeError::Catalog(e.to_string());
        let transport = super::deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mut volume = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        transport.check()?;
        let (group, root, working, bodies, start) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (mixed, group, root) = checkpoint_source_at(
                &tr,
                &DeferredSharedReservation::new(packed).map_err(tape)?,
                route,
                epoch,
                key,
            )
            .await
            .map_err(tape)?;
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
                return Err(tape(CatalogError::Corrupt("混合普通原恢复前沿不符")));
            }
            let debt = deferred_debt::Debt::load_at(&tr, &group.pending, &group.proof)
                .await
                .map_err(tape)?;
            let working = debt.replay(&group.pending, &prior).map_err(tape)?;
            (
                group,
                root,
                working,
                bodies,
                mixed.ordinary.admissions[0].start_block,
            )
        };
        volume.restore_verified_mixed_checkpoint(
            group.pending.plan(),
            group.pending.proof(),
            working,
            root,
            group.after_view,
            start,
            &bodies,
        )?;
        let prepared =
            volume.prepare_deferred_checkpoint(crate::ltfs::label::ltfs_time_now(), false, true)?;
        // Read the original compound source again after media verification;
        // the result is a description, not a write permit. No mutation has
        // been enabled in the strict transport.
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let (_, _, fresh) = checkpoint_source_at(
            &tr,
            &DeferredSharedReservation::new(packed).map_err(tape)?,
            route,
            epoch,
            key,
        )
        .await
        .map_err(tape)?;
        if fresh != root {
            return Err(tape(CatalogError::Corrupt("混合原检查点来源改变")));
        }
        transport.check()?;
        Ok(prepared.description().clone())
    }
}

async fn unpublished_source_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    group: Uuid,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
) -> Result<(MixedReservation, Vec<u8>)> {
    let mixed = discover_at(tr, namespace, volume, false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let first = mixed.shared.plan().members()[0].intent();
    if first.namespace != namespace
        || first.volume_id != volume
        || mixed.shared.plan().group() != group
    {
        return Err(CatalogError::PoolBusy);
    }
    require_cold_scope_at(tr, &mixed.shared, route, epoch, key, false).await?;
    let issue = require_mixed_issued_at(tr, &mixed).await?;
    control::fs_node_tasks::require_pool_writable_in(
        tr,
        namespace,
        first.pool_id.ok_or(CatalogError::Incomplete)?,
        true,
    )
    .await?;
    for admission in &mixed.ordinary.admissions {
        require_independent_member_at(tr, &admission.original).await?;
    }
    for member in mixed.shared.plan().members() {
        require_independent_member_at(tr, member.intent()).await?;
    }
    Ok((mixed, issue))
}

async fn registered_source_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    group: Uuid,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
) -> Result<(MixedReservation, deferred_publish::Group, [u8; 32])> {
    let (mixed, _) = unpublished_source_at(tr, namespace, volume, group, route, epoch, key).await?;
    let loaded = load_group_at(tr, namespace, volume, group)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if loaded.settled || loaded.pending.fingerprint() != mixed.shared.fingerprint() {
        return Err(CatalogError::PoolBusy);
    }
    let root = checkpoint_root(&mixed, &loaded, &mixed.require_exact_at(tr).await?);
    Ok((mixed, loaded, root))
}

/// Only the cold reader can construct this witness. Publication revalidates
/// the complete immutable original and current writer in its committing
/// transaction, while this pinned transport remains unable to write tape.
pub(super) struct RecoveredMixedPublication<'a, 'device> {
    route: ActiveLibraryRoute,
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
    root: [u8; 32],
    body: crate::ltfs::volume::SharedBodyEnd,
    lane: MixedPublicationLane<'a, 'device>,
}

enum MixedPublicationLane<'a, 'device> {
    Mounted(&'a LtfsVolume<'device>),
    Cold(&'a super::deferred_checkpoint::SharedCheckpointTransport<'device>),
}

impl RecoveredMixedPublication<'_, '_> {
    pub(super) fn check(&self) -> Result<()> {
        match &self.lane {
            MixedPublicationLane::Mounted(volume) => {
                volume.require_mixed_shared_body_witness(&self.body)
            }
            MixedPublicationLane::Cold(transport) => {
                transport.check().and_then(|()| self.body.check(*transport))
            }
        }
        .map_err(|_| CatalogError::OwnerFenced)
    }

    pub(super) async fn require_at(
        &self,
        tr: &Transaction,
        requested: &DeferredSharedReservation,
    ) -> Result<()> {
        self.check()?;
        let first = requested.plan().members()[0].intent();
        let (_, loaded, root) = registered_source_at(
            tr,
            first.namespace,
            first.volume_id,
            requested.plan().group(),
            self.route,
            self.epoch,
            self.key,
        )
        .await?;
        if loaded.pending.fingerprint() != requested.fingerprint() || root != self.root {
            return Err(CatalogError::Corrupt("混合共享接管发布原证明不同"));
        }
        self.check()
    }
}

impl ManagedCatalog {
    pub(crate) async fn recover_registered_mixed_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<Vec<PublishOutcome>> {
        self.fixture_recover_registered_mixed_with_hook(
            namespace,
            volume,
            group,
            route,
            epoch,
            key,
            device,
            async { Ok(()) },
        )
        .await
    }

    pub(crate) async fn fixture_recover_registered_mixed_with_hook(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_body: impl std::future::Future<Output = TapeResult<()>>,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let tape = |e: CatalogError| TapeError::Catalog(e.to_string());
        // A previously published original is an exact catalog replay and does
        // not need a drive or the original client's payload.
        {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let loaded = load_group_at(&tr, namespace, volume, group)
                .await
                .map_err(tape)?
                .ok_or_else(|| tape(CatalogError::Incomplete))?;
            if tr
                .get(&loaded.pending.phase_key(b"published/"), false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
                .is_some()
            {
                return loaded.replay_at(&tr).await.map_err(tape);
            }
            require_cold_scope_at(&tr, &loaded.pending, route, epoch, key, false)
                .await
                .map_err(tape)?;
        }
        let transport = super::deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mut mounted = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        let (loaded, root, start, bodies) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (mixed, loaded, root) =
                registered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            let (base, prior, bodies, end, source, view) = mixed
                .ordinary
                .recovery_prefix_at(&tr, &mut mounted)
                .await?
                .into_parts();
            if base != loaded.pending.plan().index()
                || end != loaded.pending.plan().start_block()
                || source != mixed.ordinary.published.source_proof()
                || view != mixed.ordinary.published.after_view()
            {
                return Err(TapeError::ReadIntegrity("混合共享接管原普通前沿不同"));
            }
            let debt = deferred_debt::Debt::load_at(&tr, &loaded.pending, &loaded.proof)
                .await
                .map_err(tape)?;
            debt.replay(&loaded.pending, &prior).map_err(tape)?;
            (
                loaded,
                root,
                mixed.ordinary.admissions[0].start_block,
                bodies,
            )
        };
        let body = mounted.verify_mixed_checkpoint_body(
            loaded.pending.plan(),
            loaded.pending.proof(),
            loaded.pending.plan().end_block(),
            start,
            &bodies,
        )?;
        drop(mounted);
        let witness = RecoveredMixedPublication {
            route,
            epoch,
            key,
            root,
            body,
            lane: MixedPublicationLane::Cold(&transport),
        };
        witness.check().map_err(tape)?;
        after_body.await?;
        let result = self
            .publish_recovered_mixed_shared_group(loaded.pending, &witness)
            .await
            .map_err(tape)?;
        witness.check().map_err(tape)?;
        Ok(result)
    }
}

async fn unregistered_source_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    group: Uuid,
    route: ActiveLibraryRoute,
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
) -> Result<(MixedReservation, Vec<u8>)> {
    let (mixed, issue) =
        unpublished_source_at(tr, namespace, volume, group, route, epoch, key).await?;
    if tr
        .get(&mixed.shared.phase_key(b"body/"), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    deferred_debt::Debt::require_absent_at(tr, &mixed.shared).await?;
    if let Some(raw) = tr
        .get(&mixed.shared.phase_key(b"suffix-issued/"), false)
        .await?
    {
        let (issued_epoch, issued_key, _) = suffix_issue_decode(&mixed, &issue, &raw)?;
        if issued_epoch > epoch
            || (issued_epoch == epoch && issued_key != key)
            || tr
                .get(&suffix_history_key(&mixed, issued_epoch), false)
                .await?
                .as_deref()
                != Some(raw.as_ref())
        {
            return Err(CatalogError::PoolBusy);
        }
    } else if !read_page(
        tr,
        &mixed.shared.phase_key(b"suffix-history/"),
        None,
        1,
        false,
    )
    .await?
    .items
    .is_empty()
    {
        return Err(CatalogError::Corrupt("混合原后缀尝试没有活动发令证明"));
    }
    Ok((mixed, issue))
}

impl ManagedCatalog {
    pub(crate) async fn recover_original_mixed_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<Vec<PublishOutcome>> {
        Box::pin(self.recover_unregistered_mixed_shared_group(
            namespace, volume, group, route, epoch, key, device,
        ))
        .await
    }

    pub(crate) async fn recover_unregistered_mixed_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
    ) -> TapeResult<Vec<PublishOutcome>> {
        self.fixture_recover_unregistered_mixed_with_hooks(
            namespace,
            volume,
            group,
            route,
            epoch,
            key,
            device,
            async { Ok(()) },
            async { Ok(()) },
            || Ok(()),
        )
        .await
    }

    pub(crate) async fn fixture_recover_unregistered_mixed_with_hooks(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        after_reads: impl std::future::Future<Output = TapeResult<()>>,
        after_barrier: impl std::future::Future<Output = TapeResult<()>>,
        after_registration: impl FnOnce() -> TapeResult<()>,
    ) -> TapeResult<Vec<PublishOutcome>> {
        let tape = |e: CatalogError| TapeError::Catalog(e.to_string());
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        if tr
            .get(&shared_phase_key(namespace, volume, group, b"body/"), false)
            .await
            .map_err(CatalogError::from)
            .map_err(tape)?
            .is_some()
        {
            drop(tr);
            // A registration commit may already have won despite the lost
            // response. Never rebarrier this verified registered original.
            return self
                .recover_registered_mixed_shared_group(
                    namespace, volume, group, route, epoch, key, device,
                )
                .await;
        }
        let (original, issue) =
            unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                .await
                .map_err(tape)?;
        drop(tr);
        let transport = super::deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mut mounted = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        let (prior, bodies, start) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved_issue) =
                unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if saved_issue != issue
                || fresh.shared.fingerprint() != original.shared.fingerprint()
                || fresh.ordinary.published != original.ordinary.published
            {
                return Err(TapeError::ReadIntegrity("混合恢复原发令来源改变"));
            }
            let (base, prior, bodies, end, source, view) = fresh
                .ordinary
                .recovery_prefix_at(&tr, &mut mounted)
                .await?
                .into_parts();
            if base != fresh.shared.plan().index()
                || end != fresh.shared.plan().start_block()
                || source != fresh.ordinary.published.source_proof()
                || view != fresh.ordinary.published.after_view()
            {
                return Err(TapeError::ReadIntegrity("混合未登记正文原普通前沿不同"));
            }
            (prior, bodies, fresh.ordinary.admissions[0].start_block)
        };
        let time = std::str::from_utf8(&issue[100..130]).expect("validated issue time");
        let attributes = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let metadata = SharedMetadata::load_at(&tr, &original.shared)
                .await
                .map_err(tape)?;
            metadata.attributes(original.shared.plan()).map_err(tape)?
        };
        let mut body = mounted.restore_unregistered_shared_body(
            original.shared.plan(),
            original.shared.proof(),
            &prior,
            time,
            start,
            &bodies,
            &attributes,
        )?;
        after_reads.await?;
        // Acquire fresh exact source authority only after the full physical
        // body was proven. This grants the pinned transport a single WFM0,
        // never a WRITE or an index mutation.
        {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved_issue) =
                unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if saved_issue != issue
                || fresh.shared.fingerprint() != original.shared.fingerprint()
                || fresh.ordinary.published != original.ordinary.published
            {
                return Err(TapeError::ReadIntegrity("混合恢复原屏障来源改变"));
            }
            body.check(&transport)?;
            transport.permit_recovery_body_barrier()?;
        }
        let mut proof = DeferredSharedBodyProof {
            original: original.shared.fingerprint(),
            issued: Sha256::digest(&issue).into(),
            device: mounted.persist_unregistered_mixed_body(&mut body)?,
            debt: [0; 32],
        };
        after_barrier.await?;
        let debt =
            deferred_debt::Debt::capture(&original.shared, &proof, &prior, mounted.staged_index())
                .map_err(tape)?;
        debt.require_metadata(time, &attributes).map_err(tape)?;
        proof.debt = debt.fingerprint();
        {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved_issue) =
                unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if saved_issue != issue
                || fresh.shared.fingerprint() != original.shared.fingerprint()
                || fresh.ordinary.published != original.ordinary.published
            {
                return Err(TapeError::ReadIntegrity("混合恢复原正文登记来源改变"));
            }
            debt.store_at(&tr, &original.shared).await.map_err(tape)?;
            tr.set(&original.shared.phase_key(b"body/"), &proof.encode());
            mounted.require_mixed_shared_body_witness(&body)?;
            transport.check()?;
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(tape)?;
        }
        after_registration()?;
        drop(mounted);
        let (loaded, root) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (_, loaded, root) =
                registered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if loaded.pending.fingerprint() != original.shared.fingerprint()
                || loaded.proof != proof
            {
                return Err(TapeError::ReadIntegrity("混合恢复正文登记结果不同"));
            }
            (loaded, root)
        };
        let witness = RecoveredMixedPublication {
            route,
            epoch,
            key,
            root,
            body,
            lane: MixedPublicationLane::Cold(&transport),
        };
        witness.check().map_err(tape)?;
        let result = self
            .publish_recovered_mixed_shared_group(loaded.pending, &witness)
            .await
            .map_err(tape)?;
        witness.check().map_err(tape)?;
        Ok(result)
    }
}

fn suffix_history_key(original: &MixedReservation, epoch: u64) -> Vec<u8> {
    let mut key = original.shared.phase_key(b"suffix-history/");
    key.extend_from_slice(&epoch.to_be_bytes());
    key
}

/// Original-only suffix issue. One attempt's authority is bound to the
/// observed physical record boundary, writer round and PR. An unsuccessful
/// attempt may be superseded only by a newer writer after cold verification.
fn suffix_issue_value(
    original: &MixedReservation,
    issue: &[u8],
    epoch: u64,
    key: crate::scsi::reservation::ReservationKey,
    end: u64,
) -> Vec<u8> {
    let mut raw = [
        b"MSR1".as_slice(),
        &original.shared.fingerprint(),
        Sha256::digest(issue).as_slice(),
        &epoch.to_be_bytes(),
        &key.0.to_be_bytes(),
        &end.to_be_bytes(),
    ]
    .concat();
    let seal = Sha256::new()
        .chain_update(b"tape-rs/mixed-suffix-issue/1")
        .chain_update(original.shared.phase_key(b"suffix-issued/"))
        .chain_update(&raw)
        .finalize();
    raw.extend_from_slice(&seal);
    raw
}

fn suffix_issue_decode(
    original: &MixedReservation,
    issue: &[u8],
    raw: &[u8],
) -> Result<(u64, crate::scsi::reservation::ReservationKey, u64)> {
    let corrupt = || CatalogError::Corrupt("混合原后缀发令证明不同");
    if raw.len() != 124 {
        return Err(corrupt());
    }
    let epoch = u64::from_be_bytes(raw[68..76].try_into().expect("length"));
    let key = crate::scsi::reservation::ReservationKey(u64::from_be_bytes(
        raw[76..84].try_into().expect("length"),
    ));
    let end = u64::from_be_bytes(raw[84..92].try_into().expect("length"));
    if end < original.shared.plan().start_block()
        || end >= original.shared.plan().end_block()
        || suffix_issue_value(original, issue, epoch, key, end) != raw
    {
        return Err(corrupt());
    }
    Ok((epoch, key, end))
}

#[cfg(test)]
impl ManagedCatalog {
    /// Resume only an exact original physical record suffix. The caller
    /// retains the bounded missing record bytes; no server-side durable
    /// body is created. Fresh physical verification precedes every issue.
    pub(crate) async fn resume_partial_mixed_shared_group(
        &self,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        route: ActiveLibraryRoute,
        epoch: u64,
        key: crate::scsi::reservation::ReservationKey,
        device: &dyn crate::scsi::transport::ScsiTransport,
        suffix: &[&[u8]],
    ) -> TapeResult<Vec<PublishOutcome>> {
        // The partial suffix adapter currently requires a positive medium
        // mutation witness across the cold inspection and each remaining
        // WRITE. Other guarded checkpoint transports may use different
        // physical evidence, which needs independent suffix qualification.
        if !device.supports_single_medium_mutation() || device.medium_change_token().is_none() {
            return Err(TapeError::ReadIntegrity("混合后缀恢复缺少正向介质变化证明"));
        }
        let tape = |e: CatalogError| TapeError::Catalog(e.to_string());
        let tr = self
            .db
            .create_trx()
            .map_err(CatalogError::from)
            .map_err(tape)?;
        let (original, issue) =
            unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                .await
                .map_err(tape)?;
        drop(tr);
        let transport = super::deferred_checkpoint::SharedCheckpointTransport::new(device)?;
        let mut mounted = LtfsVolume::mount_for_deferred_recovery(&transport, key)?;
        let (prior, bodies, start) = {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved_issue) =
                unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if saved_issue != issue
                || fresh.shared.fingerprint() != original.shared.fingerprint()
                || fresh.ordinary.published != original.ordinary.published
            {
                return Err(TapeError::ReadIntegrity("混合恢复原后缀来源改变"));
            }
            let (base, prior, bodies, end, source, view) = fresh
                .ordinary
                .recovery_prefix_at(&tr, &mut mounted)
                .await?
                .into_parts();
            if base != fresh.shared.plan().index()
                || end != fresh.shared.plan().start_block()
                || source != fresh.ordinary.published.source_proof()
                || view != fresh.ordinary.published.after_view()
            {
                return Err(TapeError::ReadIntegrity("混合恢复原普通前沿不同"));
            }
            (prior, bodies, fresh.ordinary.admissions[0].start_block)
        };
        let (mut witness, end) = mounted.verify_partial_mixed_body(
            original.shared.plan(),
            original.shared.proof(),
            &prior,
            start,
            &bodies,
            suffix,
        )?;
        let issue_key = original.shared.phase_key(b"suffix-issued/");
        let attempt = suffix_issue_value(&original, &issue, epoch, key, end);
        {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved_issue) =
                unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if saved_issue != issue
                || fresh.shared.fingerprint() != original.shared.fingerprint()
                || fresh.ordinary.published != original.ordinary.published
            {
                return Err(TapeError::ReadIntegrity("混合恢复原后缀发令来源改变"));
            }
            if let Some(old) = tr
                .get(&issue_key, false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
            {
                let (old_epoch, _, old_end) =
                    suffix_issue_decode(&original, &issue, &old).map_err(tape)?;
                if old_epoch >= epoch || old_end > end {
                    return Err(TapeError::ReadIntegrity("混合恢复原后缀尝试需新执行者复核"));
                }
            }
            let history = suffix_history_key(&original, epoch);
            if tr
                .get(&history, false)
                .await
                .map_err(CatalogError::from)
                .map_err(tape)?
                .is_some()
            {
                return Err(TapeError::ReadIntegrity("混合恢复原后缀历史已经存在"));
            }
            witness.check(&transport)?;
            tr.set(&history, &attempt);
            tr.set(&issue_key, &attempt);
            tr.commit()
                .await
                .map_err(foundationdb::FdbError::from)
                .map_err(CatalogError::from)
                .map_err(tape)?;
        }
        let records = original.shared.proof().records();
        let offset = (end - original.shared.plan().start_block()) as usize;
        for (bytes, &(size, digest)) in suffix.iter().zip(&records[offset..]) {
            let tr = self
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(tape)?;
            let (fresh, saved_issue) =
                unregistered_source_at(&tr, namespace, volume, group, route, epoch, key)
                    .await
                    .map_err(tape)?;
            if saved_issue != issue
                || fresh.shared.fingerprint() != original.shared.fingerprint()
                || fresh.ordinary.published != original.ordinary.published
                || tr
                    .get(&issue_key, false)
                    .await
                    .map_err(CatalogError::from)
                    .map_err(tape)?
                    .as_deref()
                    != Some(attempt.as_slice())
            {
                return Err(TapeError::ReadIntegrity("混合恢复原后缀执行来源改变"));
            }
            witness.check(&transport)?;
            transport.permit_recovery_record(size, digest)?;
            mounted.write_recovered_mixed_record(&mut witness, bytes)?;
        }
        // Reopen under the same live owner and re-read the actual exact full
        // original body. Reuse the one original WFM0/registration/publication
        // path; never publish from a successful suffix WRITE alone.
        drop(mounted);
        drop(transport);
        self.recover_unregistered_mixed_shared_group(
            namespace, volume, group, route, epoch, key, device,
        )
        .await
    }
}
