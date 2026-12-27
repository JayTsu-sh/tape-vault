//! A bounded physical checkpoint can cover two immutable original groups.
use super::*;

pub(in super::super) type Members = Vec<(DurableBodyEvidence, IndexDebt)>;

pub(in super::super) async fn load_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
) -> Result<Option<(Members, bool)>> {
    let leaders = super::frontier_leaders_at(tr, leader).await?;
    let mut members = Vec::new();
    let mut has_frontier = false;
    for leader in &leaders {
        let Some((group, frontier)) = load_ordered_group_with_frontier(tr, leader).await? else {
            return if leaders.len() == 1 {
                Ok(None)
            } else {
                Err(CatalogError::Incomplete)
            };
        };
        has_frontier |= frontier;
        members.extend(group);
    }
    source_proof(
        &members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>(),
    )?;
    Ok(Some((members, has_frontier)))
}

pub(in super::super) fn groups(
    members: &[(DurableBodyEvidence, IndexDebt)],
) -> impl Iterator<Item = &[(DurableBodyEvidence, IndexDebt)]> {
    members.chunk_by(|a, b| a.0.admission.batch == b.0.admission.batch)
}

pub(in super::super) fn source_proof(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<[u8; 32]> {
    let groups: Vec<_> = members
        .chunk_by(|a, b| a.0.admission.batch == b.0.admission.batch)
        .collect();
    match groups.as_slice() {
        [only] => ordered_source_proof(only),
        [first, second] => {
            let first_proof = ordered_source_proof(first)?;
            let second_proof = ordered_source_proof(second)?;
            frontier::require_chain(&[
                frontier::Group::capture(first)?,
                frontier::Group::capture(second)?,
            ])?;
            Ok(Sha256::new()
                .chain_update(b"tape-rs/deferred-common-checkpoint/1")
                .chain_update(first_proof)
                .chain_update(second_proof)
                .finalize()
                .into())
        }
        _ => Err(CatalogError::Invalid("延迟检查点原正文组数不同")),
    }
}

pub(in super::super) fn recover_members(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    volume: &mut LtfsVolume<'_>,
) -> crate::error::Result<DeferredBodyRecovery> {
    let map_error = |error: CatalogError| crate::error::TapeError::Catalog(error.to_string());
    let source_proof = source_proof(members).map_err(map_error)?;
    let first = &members[0].0.admission;
    let physical_base =
        ActiveIndexIdentity::from(volume.verified_deferred_recovery_index_construct()?);
    if physical_base != first.index {
        return Err(map_error(CatalogError::Invalid("原延迟正文组物理基线不同")));
    }
    let mut working = volume.index().clone();
    let mut bodies = Vec::with_capacity(members.len());
    for (evidence, debt) in members {
        working = debt
            .replay(evidence, physical_base, &working)
            .map_err(map_error)?;
        let ContentDigest::Sha256(digest) = evidence.receipt.content_digest else {
            return Err(crate::error::TapeError::ReadIntegrity(
                "延迟正文恢复缺少原 SHA-256",
            ));
        };
        if let Some(extent) = debt.file.extents.first() {
            bodies.push((extent.clone(), digest));
        }
    }
    let (last, debt) = members[members.len() - 1];
    Ok(DeferredBodyRecovery {
        physical_base,
        working,
        bodies,
        end_block: last.admission.end_block,
        source_proof,
        after_view: debt.after_view,
    })
}
