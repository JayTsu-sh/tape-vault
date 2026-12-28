//! Exact preceding publication proof for a later interrupted typed original.
//! A later group's completed body cannot authorize a shorter DP checkpoint.
use super::*;
use frontier::paged::{self, PagedPrefixProof};

pub(in crate::managed_catalog::reservation::body_admission::durable) struct LaterRecoveryPrefix {
    pub leader: ActiveFileIntent,
    pub proof: PagedPrefixProof,
    pub members: checkpoint_common::Members,
}

impl LaterRecoveryPrefix {
    pub(in crate::managed_catalog::reservation::body_admission::durable) async fn capture_at(
        tr: &Transaction,
        first: &ActiveFileIntent,
    ) -> Result<Option<Self>> {
        let Some((leader, proof)) = paged::pending_recovery_at(tr, first).await? else {
            return Ok(None);
        };
        // The controlled physical tracer covers one published predecessor and
        // one independently staged later original. Longer interrupted prefixes
        // require paged reauthorization before any new device side effect.
        if proof.group_count != 1 || proof.first_leader != *first {
            return Err(CatalogError::PoolBusy);
        }
        let members = paged::pending_predecessor_group_at(tr, &leader, 0, &proof).await?;
        let prefix = Self {
            leader,
            proof,
            members,
        };
        prefix.require_exact_claims_at(tr).await?;
        prefix.require_no_checkpoint_at(tr).await?;
        Ok(Some(prefix))
    }

    /// In this bounded cold-recovery route, no additional original Q or
    /// upgrade may coexist with the authenticated predecessor and pending
    /// original. Never derive a physical proof from a shorter subset.
    async fn require_exact_claims_at(&self, tr: &Transaction) -> Result<()> {
        let latest = paged::live_group_at(tr, &self.leader).await?;
        let expected = self
            .members
            .iter()
            .map(|(proof, _)| &proof.admission)
            .chain(latest.iter())
            .collect::<Vec<_>>();
        let original = &self.proof.first_leader;
        let prefix = super::super::super::volume_prefix(original);
        let claims = super::super::super::super::volume_prefix(
            original.volume_id,
            original.volume_generation,
        );
        let upgraded = super::super::super::super::upgraded_prefix(
            original.volume_id,
            original.volume_generation,
        );
        let count = expected.len();
        let (rows, claims, upgrades) = futures_util::try_join!(
            read_page(tr, &prefix, None, count, false),
            read_page(tr, &claims, None, count, false),
            read_page(tr, &upgraded, None, 1, false),
        )?;
        if rows.next.is_some()
            || claims.next.is_some()
            || rows.items.len() != count
            || claims.items.len() != count
            || !upgrades.items.is_empty()
        {
            return Err(CatalogError::Corrupt("后继分页正文存在未认证的卷预约"));
        }
        for admission in expected {
            let member = &admission.original;
            let row = super::super::super::record_key(member);
            let reverse = super::super::super::super::volume_key(member);
            if !rows
                .items
                .iter()
                .any(|(k, v)| *k == row && *v == admission.encode())
                || !claims
                    .items
                    .iter()
                    .any(|(k, v)| *k == reverse && v.as_slice() == member.namespace.as_bytes())
            {
                return Err(CatalogError::Corrupt("后继分页正文原卷预约不同"));
            }
        }
        Ok(())
    }

    async fn require_no_checkpoint_at(&self, tr: &Transaction) -> Result<()> {
        checkpoint::require_no_unregistered_checkpoint_at(tr, &self.proof.first_leader).await?;
        checkpoint::require_no_unregistered_checkpoint_at(tr, &self.leader).await
    }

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
        let members = paged::pending_predecessor_group_at(tr, &self.leader, 0, &proof).await?;
        require_same_group(&self.members, &members)?;
        self.require_exact_claims_at(tr).await?;
        self.require_no_checkpoint_at(tr).await
    }
}
