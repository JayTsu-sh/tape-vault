//! A v3 group can outlive the writer before the durable manifest exists.
//! Physical observations alone cannot replace the missing barrier evidence.
use super::*;
use crate::error::TapeError;
use crate::scsi::transport::ScsiTransport;

pub(super) struct Pending {
    group: Vec<BodyAppendAdmission>,
    proofs: Vec<segment_proof::Proof>,
    published_members: usize,
}

pub(super) async fn load_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<Pending> {
    let group = deferred_group_rows(tr, leader).await?;
    load_group_at(tr, leader, route, epoch, reservation, group, false).await
}

/// A staged v4 prefix has no durable-body certificate. It nevertheless
/// names an original reserved group that can be inspected after rebind.
pub(super) async fn load_staged_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<Option<Pending>> {
    let group = deferred_group_rows(tr, leader).await?;
    if group.is_empty() || !debt::require_unsealed_paged_group_at(tr, &group).await? {
        return Ok(None);
    }
    load_group_at(tr, leader, route, epoch, reservation, group, true)
        .await
        .map(Some)
}

async fn load_group_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
    group: Vec<BodyAppendAdmission>,
    staged: bool,
) -> Result<Pending> {
    let ns = volume_write_binding::require_deferred_checkpoint_writer_at(
        tr,
        &leader.library_serial,
        route,
        epoch,
        leader.volume_id,
        reservation,
    )
    .await?;
    let first = group.first().ok_or(CatalogError::Incomplete)?;
    let (scan, index) =
        active_volume::observed_at(tr, &leader.library_serial, leader.volume_id).await?;
    if ns != leader.namespace
        || first.original != *leader
        || first.route != route
        || scan.id != leader.volume_scan_id
        || index != first.index
        || active_volume::recovery_active(tr, leader.volume_id).await?
    {
        return Err(CatalogError::Corrupt("原延迟正文组与当前物理基线不同"));
    }
    let admissions = group.iter().collect::<Vec<_>>();
    if staged {
        require_exact_group_at(tr, &admissions).await?;
        require_no_live_frontier_at(tr, ns, leader.volume_id).await?;
        for (index, member) in group.iter().enumerate() {
            if member_evidence_exists(tr, &member.original).await?
                || (index != 0 && group_manifest_exists(tr, &member.original).await?)
            {
                return Err(CatalogError::Corrupt("原分页暂存组出现正文证明或额外清单"));
            }
        }
    } else {
        require_open_group_at(tr, &admissions).await?;
    }
    for member in &group {
        let original = &member.original;
        if tr.get(&key_for(original), false).await?.is_some()
            || tr
                .get(
                    &op_key(ns, original.request_epoch, original.operation_id),
                    false,
                )
                .await?
                .is_some()
        {
            return Err(CatalogError::Corrupt("未登记原组已有检查点或终态"));
        }
    }
    let proofs = if group.len() == 1 && first.original.expected_size > MAX_UPLOAD_DIGEST_BYTES {
        vec![segment_proof::Proof::default()]
    } else {
        segment_proof::load_at(tr, &group.iter().collect::<Vec<_>>()).await?
    };
    // A second open original group shares the previously published group's
    // physical base. The open-group check above authenticates that prior
    // group, every original Q, the live frontier and its publication.
    let mut prior = if first.frontier_group {
        let all = deferred_volume_rows(tr, leader).await?;
        all.into_iter()
            .take_while(|member| member.batch != first.batch)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let published_members = prior.len();
    let mut all_proofs = (0..published_members)
        .map(|_| segment_proof::Proof::default())
        .collect::<Vec<_>>();
    all_proofs.extend(proofs);
    prior.extend(group);
    Ok(Pending {
        group: prior,
        proofs: all_proofs,
        published_members,
    })
}

/// A common checkpoint may only cover registered original groups. Discover
/// an open following group before loading any sealed plan or mounting for
/// checkpoint writes; its original range requires read-only inspection.
pub(super) async fn load_following_at(
    tr: &Transaction,
    members: &[(DurableBodyEvidence, IndexDebt)],
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
) -> Result<Option<Pending>> {
    let first = &members.first().ok_or(CatalogError::Incomplete)?.0.admission;
    if !first.frontier_group {
        return Ok(None);
    }
    // A settled historical group may be queried while an unrelated original
    // append occupies the same volume. Only inspect a live first group.
    if matching_at(tr, &members[0].0.receipt).await?.is_none() {
        return Ok(None);
    }
    let all = deferred_volume_rows(tr, &first.original).await?;
    if all
        .first()
        .is_none_or(|admission| admission.original != first.original)
    {
        // Historical receipt or unrelated next physical generation.
        return Ok(None);
    }
    let split = members.len();
    if split == all.len() {
        return Ok(None);
    }
    if split > all.len() {
        return Err(CatalogError::Corrupt("原正文前沿范围不足"));
    }
    let expected = members
        .iter()
        .map(|(proof, _)| &proof.admission)
        .collect::<Vec<_>>();
    if !admission_group_matches(&all[..split], &expected) {
        return Err(CatalogError::Corrupt("首组已发布预约不同"));
    }
    Ok(Some(
        load_at(tr, &all[split].original, route, epoch, reservation).await?,
    ))
}

/// Original v3 rows without supplementary evidence still establish only
/// whole-file commitments. Never extrapolate beyond the intersection of
/// evidence and the physically observed prefix.
pub(super) fn inspect(
    catalog: &ManagedCatalog,
    pending: &Pending,
    reservation: ReservationKey,
    device: &dyn ScsiTransport,
) -> crate::error::Result<String> {
    let Pending {
        group,
        proofs,
        published_members,
    } = pending;
    let invalid = || TapeError::ReadIntegrity("原延迟正文组实际卷尾超出预约");
    let first = group.first().ok_or_else(invalid)?;
    let last = group.last().ok_or_else(invalid)?;
    let volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
    let end = volume.recovery().dp.eod;
    let unpublished_start = group
        .get(*published_members)
        .ok_or_else(invalid)?
        .start_block;
    if end > last.end_block || end < unpublished_start {
        return Err(invalid());
    }
    let records = end.checked_sub(first.start_block).ok_or_else(invalid)?;
    let lengths = || {
        group.iter().flat_map(|member| {
            let present = end
                .saturating_sub(member.start_block)
                .min(member.end_block - member.start_block);
            let record_size = u64::from(member.block_size);
            (0..present).map(move |record| {
                (member.original.expected_size - record * record_size).min(record_size) as usize
            })
        })
    };
    let mut verified = 0;
    let mut bytes = 0;
    let mut hash = Sha256::new();
    let mut chunk = Sha256::new();
    let mut matched = 0;
    let large = group
        .get(*published_members)
        .filter(|member| member.original.expected_size > MAX_UPLOAD_DIGEST_BYTES);
    if let Some(member) = large {
        futures_executor::block_on(Box::pin(segment_proof::verify_large(catalog, member, None)))
            .map_err(|error| TapeError::Catalog(error.to_string()))?;
    }
    let mut large_cursor = large.map(|member| segment_proof::LargeCursor::new(catalog, member));
    let skip_empty = |verified: &mut usize| {
        while group
            .get(*verified)
            .is_some_and(|member| member.original.expected_size == 0)
        {
            *verified += 1;
        }
    };
    skip_empty(&mut verified);
    volume.inspect_body_records(
        first.index,
        reservation,
        first.start_block,
        records,
        lengths(),
        |block| {
            let member = group.get(verified).ok_or_else(invalid)?;
            hash.update(block);
            // Segment digests are cumulative at logical 512 KiB boundaries
            // inside each 2 MiB range chunk. Physical records follow the
            // actual LTFS label, which may cross or fall inside a boundary.
            let mut input = block;
            let proof_bytes = crate::tape::commands::BATCH_RECORD_BYTES as u64;
            while !input.is_empty() {
                let take = input
                    .len()
                    .min((proof_bytes - bytes % proof_bytes) as usize);
                chunk.update(&input[..take]);
                input = &input[take..];
                bytes += take as u64;
                if bytes.is_multiple_of(proof_bytes) {
                    let record = bytes / proof_bytes - 1;
                    let expected = if verified == *published_members && large_cursor.is_some() {
                        large_cursor
                            .as_mut()
                            .unwrap()
                            .next_record()
                            .map_err(|error| TapeError::Catalog(error.to_string()))?
                    } else {
                        proofs[verified].records.get(record as usize).copied()
                    };
                    if let Some(expected) = expected {
                        if <[u8; 32]>::from(chunk.clone().finalize()) != expected {
                            return Err(TapeError::ReadIntegrity("原组部分正文与分段证明不同"));
                        }
                        matched = bytes;
                    }
                    if bytes.is_multiple_of(RANGE_CHUNK_BYTES) {
                        chunk = Sha256::new();
                    }
                }
            }
            if bytes == member.original.expected_size {
                let digest = ContentDigest::Sha256(std::mem::take(&mut hash).finalize().into());
                if digest != member.original.expected_digest {
                    return Err(TapeError::ReadIntegrity(
                        "中断前原组成员的正文与承诺摘要不同",
                    ));
                }
                verified += 1;
                skip_empty(&mut verified);
                bytes = 0;
                matched = 0;
                chunk = Sha256::new();
            }
            Ok(())
        },
    )?;
    if verified < *published_members {
        return Err(TapeError::ReadIntegrity("此前各已发布正文组缺失或不完整"));
    }
    if *published_members != 0 && end == unpublished_start {
        return Ok(format!(
            "此前已发布正文完整成员摘要匹配 {published_members}/{published_members}，后续原组 EOD={end}，未观察到正文，无法排除迟到命令，保留全部原组预约"
        ));
    }
    if records == 0 {
        return Ok(format!(
            "原组 EOD={end}，未观察到正文，无法排除迟到命令，保留整组预约"
        ));
    }
    let partial = if bytes == 0 {
        String::new()
    } else if matched != 0 {
        format!(
            "，下一成员分段证明匹配 {matched} 字节，已读但缺证 {} 字节，未观察到后续 {} 字节，整文件未确认",
            bytes - matched,
            group[verified].original.expected_size - bytes
        )
    } else {
        format!(
            "，下一成员前 {bytes} 字节实测 SHA-256={:x}，缺少前缀承诺",
            hash.finalize()
        )
    };
    if *published_members != 0 {
        return Ok(format!(
            "此前已发布正文完整成员摘要匹配 {published_members}/{published_members}，后续原组 EOD={end}，完整成员摘要匹配 {}/{}{partial}，持久性未确认，保留全部原组预约",
            verified - published_members,
            group.len() - published_members
        ));
    }
    Ok(format!(
        "原组 EOD={end}，完整成员摘要匹配 {verified}/{}{partial}，持久性未确认，保留整组预约",
        group.len()
    ))
}
