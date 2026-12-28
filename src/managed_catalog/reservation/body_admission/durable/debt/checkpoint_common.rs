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
        if group[0].0.admission.paged_visibility {
            if leaders.len() != 1 || frontier {
                return Err(CatalogError::Corrupt("分页检查点与普通前沿混用"));
            }
            // The same immutable original session survives physical
            // retirement, so later receipt lookups recover the whole plan.
            if let Some((prefix, proof)) =
                Box::pin(frontier::paged::load_checkpoint_prefix_at(tr, leader)).await?
            {
                let refs = prefix
                    .iter()
                    .map(|(evidence, debt)| (evidence, debt))
                    .collect::<Vec<_>>();
                if source_proof(&refs)? != proof.source_proof {
                    return Err(CatalogError::Corrupt("分页检查点累计物理证明不同"));
                }
                return Ok(Some((prefix, false)));
            }
            // A single registered group without a typed marker still needs
            // cold publication. The loader must refuse an incomplete later
            // group, never provide a shorter checkpointable prefix.
        }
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
    let first = groups.first().ok_or(CatalogError::Incomplete)?;
    if groups.len() == 1 {
        return ordered_source_proof(first);
    }
    let chain = groups
        .iter()
        .map(|group| frontier::Group::capture(group))
        .collect::<Result<Vec<_>>>()?;
    if members
        .iter()
        .any(|(proof, _)| proof.admission.paged_visibility != first[0].0.admission.paged_visibility)
    {
        return Err(CatalogError::Corrupt("分页检查点与普通前沿混用"));
    }
    if first[0].0.admission.paged_visibility {
        frontier::require_paged_chain(&chain)?;
    } else {
        frontier::require_chain(&chain)?;
    }
    let mut proof = ordered_source_proof(first)?;
    for group in &groups[1..] {
        proof = Sha256::new()
            .chain_update(b"tape-rs/deferred-common-checkpoint/1")
            .chain_update(proof)
            .chain_update(ordered_source_proof(group)?)
            .finalize()
            .into();
    }
    Ok(proof)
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

/// Reconstruct one immutable original group into the physical base's
/// in-memory directory. Only this group's FDB debt and digest rows need
/// to be resident; the resulting index and extent proofs are the actual
/// bounded-by-media recovery material.
pub(in super::super) fn replay_paged_group(
    members: &[(DurableBodyEvidence, IndexDebt)],
    physical_base: ActiveIndexIdentity,
    working: LtfsIndex,
    bodies: &mut Vec<(Extent, [u8; 32])>,
) -> Result<LtfsIndex> {
    let refs = members
        .iter()
        .map(|(proof, debt)| (proof, debt))
        .collect::<Vec<_>>();
    replay_paged_refs(&refs, physical_base, working, bodies)
}

pub(in super::super) fn replay_paged_refs(
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    physical_base: ActiveIndexIdentity,
    mut working: LtfsIndex,
    bodies: &mut Vec<(Extent, [u8; 32])>,
) -> Result<LtfsIndex> {
    for (evidence, debt) in members {
        if !evidence.admission.paged_visibility {
            return Err(CatalogError::Corrupt("分页检查点原组准入不同"));
        }
        working = debt.replay(evidence, physical_base, &working)?;
        let ContentDigest::Sha256(digest) = evidence.receipt.content_digest else {
            return Err(CatalogError::Corrupt("分页检查点原正文缺少 SHA-256"));
        };
        if let Some(extent) = debt.file.extents.first() {
            bodies.push((extent.clone(), digest));
        }
    }
    Ok(working)
}

pub(in super::super) fn finish_paged_recovery(
    physical_base: ActiveIndexIdentity,
    working: LtfsIndex,
    bodies: Vec<(Extent, [u8; 32])>,
    end_block: u64,
    source_proof: [u8; 32],
    after_view: [u8; 32],
) -> Result<DeferredBodyRecovery> {
    if view_fingerprint(&working)? != after_view {
        return Err(CatalogError::Corrupt("分页检查点原累计目录不同"));
    }
    Ok(DeferredBodyRecovery {
        physical_base,
        working,
        bodies,
        end_block,
        source_proof,
        after_view,
    })
}
