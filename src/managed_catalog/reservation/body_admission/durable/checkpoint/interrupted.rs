//! A v3 group can outlive the writer before the durable manifest exists.
//! Physical observations alone cannot replace the missing barrier evidence.
use super::*;
use crate::error::TapeError;
use crate::scsi::transport::ScsiTransport;

pub(super) struct Pending {
    group: Vec<BodyAppendAdmission>,
    proofs: Vec<segment_proof::Proof>,
}

pub(super) async fn load_at(
    tr: &Transaction,
    leader: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    epoch: u64,
    reservation: ReservationKey,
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
    let group = deferred_group_rows(tr, leader).await?;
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
    require_open_group_at(tr, &group.iter().collect::<Vec<_>>()).await?;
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
    let proofs = segment_proof::load_at(tr, &group.iter().collect::<Vec<_>>()).await?;
    Ok(Pending { group, proofs })
}

/// Original v3 rows without supplementary evidence still establish only
/// whole-file commitments. Never extrapolate beyond the intersection of
/// evidence and the physically observed prefix.
pub(super) fn inspect(
    pending: &Pending,
    reservation: ReservationKey,
    device: &dyn ScsiTransport,
) -> crate::error::Result<String> {
    let Pending { group, proofs } = pending;
    let invalid = || TapeError::ReadIntegrity("原延迟正文组实际卷尾超出预约");
    let first = group.first().ok_or_else(invalid)?;
    let last = group.last().ok_or_else(invalid)?;
    let volume = LtfsVolume::mount_for_deferred_recovery(device, reservation)?;
    let end = volume.recovery().dp.eod;
    if end > last.end_block {
        return Err(invalid());
    }
    let length = end
        .checked_sub(first.start_block)
        .and_then(|n| n.checked_mul(u64::from(first.block_size)))
        .ok_or_else(invalid)?;
    let mut verified = 0;
    let mut bytes = 0;
    let mut hash = Sha256::new();
    let mut chunk = Sha256::new();
    let mut matched = 0;
    volume.inspect_body_prefix(
        first.index,
        reservation,
        first.start_block,
        length,
        |block| {
            let member = group.get(verified).ok_or_else(invalid)?;
            bytes += block.len() as u64;
            hash.update(block);
            let record = bytes / u64::from(member.block_size) - 1;
            if let Some(expected) = proofs[verified].records.get(record as usize) {
                chunk.update(block);
                if <[u8; 32]>::from(chunk.clone().finalize()) != *expected {
                    return Err(TapeError::ReadIntegrity("原组部分正文与分段证明不同"));
                }
                matched = bytes;
                if bytes.is_multiple_of(RANGE_CHUNK_BYTES) {
                    chunk = Sha256::new();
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
                bytes = 0;
                matched = 0;
                chunk = Sha256::new();
            }
            Ok(())
        },
    )?;
    if length == 0 {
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
    Ok(format!(
        "原组 EOD={end}，完整成员摘要匹配 {verified}/{}{partial}，持久性未确认，保留整组预约",
        group.len()
    ))
}
