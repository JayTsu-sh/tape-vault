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

    pub(in crate::managed_catalog::reservation::body_admission) async fn require_uncheckpointed_at(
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
        Ok(())
    }

    pub(in crate::managed_catalog::reservation::body_admission) async fn retire_at(
        &self,
        tr: &Transaction,
    ) -> Result<()> {
        self.require_uncheckpointed_at(tr).await?;
        let group = &self.group;
        let original = &group.pending;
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

/// Temporary physical verification ranges only. The catalog retains the
/// original shared member layout (including nonzero byte/file offsets).
/// Hash each entire record, including any final padding; adjacent logical
/// members therefore never cause two reads of a physical record.
pub(in crate::managed_catalog::reservation::body_admission) fn shared_physical_records(
    plan: &SharedRecordPlan,
    proof: &SharedRecordProof,
) -> TapeResult<Vec<(Extent, [u8; 32])>> {
    let invalid =
        || TapeError::Catalog(CatalogError::Corrupt("分页共享物理记录计划不同").to_string());
    let records = proof.records();
    let count = u64::try_from(records.len()).map_err(|_| invalid())?;
    if plan.start_block().checked_add(count) != Some(plan.end_block()) {
        return Err(invalid());
    }
    records
        .iter()
        .enumerate()
        .map(|(ordinal, (size, digest))| {
            if *size == 0 || *size > crate::tape::commands::BATCH_RECORD_BYTES || *digest == [0; 32]
            {
                return Err(invalid());
            }
            Ok((
                Extent {
                    partition: plan.index().location.partition,
                    start_block: plan.start_block() + ordinal as u64,
                    byte_offset: 0,
                    byte_count: *size as u64,
                    file_offset: 0,
                },
                *digest,
            ))
        })
        .collect()
}
