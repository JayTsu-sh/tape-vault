//! Exact preceding publication proof for a later interrupted typed original.
//! A later group's completed body cannot authorize a shorter DP checkpoint.
use super::*;
use crate::error::{Result as TapeResult, TapeError};
use crate::scsi::reservation::ReservationKey;
use frontier::paged::{self, CheckpointGroup, PagedPrefixProof};

pub(in crate::managed_catalog::reservation::body_admission::durable) struct LaterRecoveryPrefix {
    pub leader: ActiveFileIntent,
    pub proof: PagedPrefixProof,
    latest: Vec<BodyAppendAdmission>,
}

impl LaterRecoveryPrefix {
    pub(in crate::managed_catalog::reservation::body_admission::durable) async fn capture_at(
        tr: &Transaction,
        first: &ActiveFileIntent,
    ) -> Result<Option<Self>> {
        let Some((leader, proof)) = paged::pending_recovery_at(tr, first).await? else {
            return Ok(None);
        };
        if proof.group_count == 0 || proof.first_leader != *first {
            return Err(CatalogError::PoolBusy);
        }
        let latest = paged::live_group_at(tr, &leader).await?;
        let prefix = Self {
            leader,
            proof,
            latest,
        };
        prefix.require_no_checkpoint_at(tr).await?;
        Ok(Some(prefix))
    }

    async fn require_no_checkpoint_at(&self, tr: &Transaction) -> Result<()> {
        checkpoint::require_no_unregistered_checkpoint_at(tr, &self.proof.first_leader).await?;
        checkpoint::require_no_unregistered_checkpoint_at(tr, &self.leader).await
    }

    /// Reauthenticate the exact immutable earlier root and latest original
    /// in each short transaction. Prior group membership is rooted in the
    /// unchanged pending head; no ordinary body WRITE uses these scans.
    pub(in crate::managed_catalog::reservation::body_admission::durable) async fn require_current_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        let Some((leader, proof)) =
            paged::pending_recovery_at(tr, &self.proof.first_leader).await?
        else {
            return Err(CatalogError::Incomplete);
        };
        if leader != self.leader || proof != self.proof {
            return Err(CatalogError::OwnerFenced);
        }
        let latest = paged::live_group_at(tr, &self.leader).await?;
        if !admission_group_matches(&latest, &self.latest.iter().collect::<Vec<_>>()) {
            return Err(CatalogError::Corrupt("后继分页原预约改变"));
        }
        self.require_no_checkpoint_at(tr).await
    }

    async fn require_writer_at(
        &self,
        tr: &Transaction,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
    ) -> Result<()> {
        self.require_current_at(tr).await?;
        let namespace = volume_write_binding::require_deferred_checkpoint_writer_at(
            tr,
            &self.leader.library_serial,
            route,
            epoch,
            self.leader.volume_id,
            reservation,
        )
        .await?;
        if namespace != self.leader.namespace {
            return Err(CatalogError::OwnerFenced);
        }
        volume_write_binding::require_execution_at(tr, namespace, self.leader.volume_id, epoch)
            .await
    }

    async fn predecessor_at(&self, tr: &Transaction, ordinal: u64) -> Result<CheckpointGroup> {
        let group =
            paged::pending_predecessor_any_group_at(tr, &self.leader, ordinal, &self.proof).await?;
        if matches!(&group, CheckpointGroup::Shared(_)) && !self.proof.has_shared {
            return Err(CatalogError::Corrupt("后继分页前缀缺少共享原组标记"));
        }
        Ok(group)
    }

    /// Verify the complete live admission/reverse-Q sets by bounded pages.
    /// Every page shares the exact current head identity, and no legitimate
    /// append or checkpoint may change a predecessor while this head is pending.
    pub(in crate::managed_catalog::reservation::body_admission::durable) async fn require_all_at(
        &self,
        catalog: &ManagedCatalog,
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
    ) -> Result<()> {
        let expected = self
            .proof
            .files
            .checked_add(self.latest.len() as u64)
            .ok_or(CatalogError::Corrupt("后继分页正文文件数溢出"))?;
        for reverse in [false, true] {
            let mut after = None;
            let mut count = 0u64;
            loop {
                let tr = catalog.db.create_trx()?;
                self.require_writer_at(&tr, route, epoch, reservation)
                    .await?;
                let (next, page_count) = paged::validate_pending_claim_page_at(
                    &tr,
                    &self.leader,
                    &self.proof,
                    reverse,
                    after.as_deref(),
                )
                .await?;
                count = count
                    .checked_add(page_count)
                    .ok_or(CatalogError::Corrupt("后继分页预约计数溢出"))?;
                if count > expected || next.is_some() && next == after {
                    return Err(CatalogError::Corrupt("后继分页正文存在未认证的卷预约"));
                }
                if next.is_none() {
                    break;
                }
                after = next;
            }
            if count != expected {
                return Err(CatalogError::Corrupt("后继分页正文原卷预约不同"));
            }
        }
        // The claim scan proves membership. Check each immutable registered
        // predecessor's exact body, debt, marker and absence of a foreign
        // checkpoint as well. No transaction loads the entire prefix.
        for ordinal in 0..self.proof.group_count {
            let tr = catalog.db.create_trx()?;
            self.require_writer_at(&tr, route, epoch, reservation)
                .await?;
            self.predecessor_at(&tr, ordinal).await?;
        }
        Ok(())
    }

    /// Reconstruct the complete working index and bounded-by-media physical
    /// extent/SHA list, but retain FDB evidence only one original group at a
    /// time. The latest group's prepared evidence may still be in registration.
    pub(in crate::managed_catalog::reservation::body_admission::durable) async fn recovery_with_latest(
        &self,
        catalog: &ManagedCatalog,
        volume: &mut LtfsVolume<'_>,
        latest: &[(&DurableBodyEvidence, &IndexDebt)],
        route: ActiveLibraryRoute,
        epoch: u64,
        reservation: ReservationKey,
    ) -> TapeResult<DeferredBodyRecovery> {
        let map = |error: CatalogError| TapeError::Catalog(error.to_string());
        let base = ActiveIndexIdentity::from(volume.verified_deferred_recovery_index_construct()?);
        if base != self.proof.base {
            return Err(TapeError::ReadIntegrity("后继分页正文原物理基线不同"));
        }
        let mut working = volume.index().clone();
        let mut bodies = Vec::new();
        let mut accumulated = None;
        let mut end = self.proof.start;
        let mut files = 0u64;
        for ordinal in 0..self.proof.group_count {
            let tr = catalog
                .db
                .create_trx()
                .map_err(CatalogError::from)
                .map_err(map)?;
            self.require_writer_at(&tr, route, epoch, reservation)
                .await
                .map_err(map)?;
            let group = self.predecessor_at(&tr, ordinal).await.map_err(map)?;
            drop(tr);
            let (start, next, source) = match &group {
                CheckpointGroup::Typed(group) => {
                    let first = group.first().ok_or_else(|| map(CatalogError::Incomplete))?;
                    let last = group.last().ok_or_else(|| map(CatalogError::Incomplete))?;
                    let refs = group
                        .iter()
                        .map(|(proof, debt)| (proof, debt))
                        .collect::<Vec<_>>();
                    (
                        first.0.admission.start_block,
                        last.0.admission.end_block,
                        ordered_source_proof(&refs).map_err(map)?,
                    )
                }
                CheckpointGroup::Shared(shared) => {
                    let plan = shared.plan();
                    (
                        plan.start_block(),
                        plan.end_block(),
                        shared.summary().map_err(map)?.0,
                    )
                }
            };
            if start != end {
                return Err(TapeError::ReadIntegrity("后继分页正文前缀非连续"));
            }
            end = next;
            let (next_working, added) =
                paged::replay_pending_predecessor(group, base, working, &mut bodies)?;
            files = files
                .checked_add(added)
                .ok_or(TapeError::ReadIntegrity("后继分页正文文件数溢出"))?;
            accumulated = Some(accumulated.map_or(source, |prior| fold_source(prior, source)));
            working = next_working;
        }
        if accumulated != Some(self.proof.source_proof)
            || end != self.proof.end
            || files != self.proof.files
            || working.highest_file_uid != self.proof.after_uid
            || view_fingerprint(&working).map_err(map)? != self.proof.after
            || latest
                .first()
                .is_none_or(|(proof, _)| proof.admission.start_block != end)
            || latest.len() != self.latest.len()
            || latest
                .iter()
                .zip(&self.latest)
                .any(|((proof, _), admission)| proof.admission.encode() != admission.encode())
        {
            return Err(TapeError::ReadIntegrity("后继分页正文原累计前缀不同"));
        }
        let (last, debt) = latest.last().expect("nonempty exact latest group");
        let source = fold_source(
            self.proof.source_proof,
            ordered_source_proof(latest).map_err(map)?,
        );
        working = checkpoint_common::replay_paged_refs(latest, base, working, &mut bodies)
            .map_err(map)?;
        checkpoint_common::finish_paged_recovery(
            base,
            working,
            bodies,
            last.admission.end_block,
            source,
            debt.after_view,
        )
        .map_err(map)
    }
}

fn fold_source(prior: [u8; 32], next: [u8; 32]) -> [u8; 32] {
    Sha256::new()
        .chain_update(b"tape-rs/deferred-common-checkpoint/1")
        .chain_update(prior)
        .chain_update(next)
        .finalize()
        .into()
}
