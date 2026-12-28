//! Shared original retirement as one member of a confirmed paged prefix.
//! Shared logical rows are already canonical at publication. Retirement
//! only releases their original physical-Q claims and preserves the exact
//! original body and metadata records for receipt/layout history.
use super::*;

impl PagedSharedGroup {
    pub(in crate::managed_catalog::reservation::body_admission) async fn require_retired_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        if !self.group.settled {
            return Err(CatalogError::Corrupt("分页共享原组未退休"));
        }
        self.group.replay_at(tr).await?;
        for member in &self.group.members {
            require_retired_member_at(tr, &member.intent).await?;
        }
        Ok(())
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn retire_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        let group = &self.group;
        if group.settled {
            return Err(CatalogError::Corrupt("分页共享原组已经退休"));
        }
        let original = &group.pending;
        // A standalone or mixed settlement would be a contradictory claim
        // to the same physical original. Neither is used by paged retirement.
        for tag in [
            b"settled/".as_slice(),
            b"settled-original/",
            b"checkpoint/",
            b"checkpoint-issued/",
            b"mixed-settled/",
        ] {
            if tr.get(&original.phase_key(tag), false).await?.is_some() {
                return Err(CatalogError::Corrupt("分页共享原结清证据冲突"));
            }
        }
        group.require_published(tr).await?;
        for member in &group.members {
            let (saved, permit) = matching_at(tr, &member.source.receipt)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if saved != member.intent {
                return Err(CatalogError::Corrupt("分页共享原预约不同"));
            }
            maintenance::release(tr, member.intent.namespace, permit)
                .await?
                .apply(tr);
            super::super::super::clear(tr, &member.intent);
        }
        tr.set(
            &original.phase_key(b"settled-original/"),
            &original.encode(),
        );
        tr.clear(&original.0.key());
        // Caller advances the common retirement cursor in this same manual
        // FDB transaction. No shared-specific physical history is installed.
        Ok(())
    }
}
