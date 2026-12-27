//! Versioned volume frontier for the original published body group. The
//! original manifest and per-member proof remain the receipt authority.
use super::*;

const MAX_GROUPS: usize = 2;
const DOMAIN: &[u8] = b"tape-rs/published-deferred-frontier/1";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Group {
    scope: [u8; 32],
    batch: Uuid,
    epoch: u64,
    operation: Uuid,
    proof: [u8; 32],
    start: u64,
    end: u64,
    before: [u8; 32],
    after: [u8; 32],
    before_uid: u64,
    after_uid: u64,
    files: usize,
    bytes: u64,
    debt_bytes: usize,
}

impl Group {
    fn capture(members: &[(&DurableBodyEvidence, &IndexDebt)]) -> Result<Self> {
        let proof = ordered_source_proof(members)?;
        let (first, before) = members[0];
        let (last, after) = members[members.len() - 1];
        let admission = &first.admission;
        let original = &admission.original;
        let mut scope = Sha256::new();
        // Bind the continuously required original route and physical base,
        // partition, record size and PR. The scope deliberately omits the
        // original batch ID and body range, which differ for each group.
        scope.update(routing::encode_active(admission.route));
        let mut index = Vec::new();
        active_volume::encode_index(&mut index, admission.index);
        scope.update(index);
        scope.update(original.namespace.as_bytes());
        scope.update(original.volume_id.as_bytes());
        scope.update(original.volume_scan_id.as_bytes());
        scope.update(original.owner_epoch.to_be_bytes());
        scope.update(original.volume_generation.to_be_bytes());
        scope.update((original.library_serial.len() as u64).to_be_bytes());
        scope.update(original.library_serial.as_bytes());
        scope.update([u8::from(original.pool_id.is_some())]);
        if let Some(pool) = original.pool_id {
            scope.update(pool.as_bytes());
        }
        scope.update([admission.partition as u8]);
        scope.update(admission.block_size.to_be_bytes());
        scope.update(admission.reservation.0.to_be_bytes());
        let mut bytes = 0u64;
        let mut debt_bytes = 0usize;
        for (evidence, debt) in members {
            bytes = bytes
                .checked_add(evidence.admission.original.expected_size)
                .ok_or(CatalogError::Invalid("正文前沿容量溢出"))?;
            debt_bytes = debt_bytes
                .checked_add(debt.encode(evidence)?.len())
                .ok_or(CatalogError::Invalid("正文前沿欠账预算溢出"))?;
        }
        Ok(Self {
            scope: scope.finalize().into(),
            batch: admission.batch,
            epoch: original.request_epoch,
            operation: original.operation_id,
            proof,
            start: admission.start_block,
            end: last.admission.end_block,
            before: before.base_view,
            after: after.after_view,
            before_uid: before.before_uid,
            after_uid: after.after_uid,
            files: members.len(),
            bytes,
            debt_bytes,
        })
    }

    fn encode(&self, raw: &mut Vec<u8>) {
        raw.extend_from_slice(&self.scope);
        raw.extend_from_slice(self.batch.as_bytes());
        raw.extend_from_slice(&self.epoch.to_be_bytes());
        raw.extend_from_slice(self.operation.as_bytes());
        raw.extend_from_slice(&self.proof);
        raw.extend_from_slice(&self.start.to_be_bytes());
        raw.extend_from_slice(&self.end.to_be_bytes());
        raw.extend_from_slice(&self.before);
        raw.extend_from_slice(&self.after);
        raw.extend_from_slice(&self.before_uid.to_be_bytes());
        raw.extend_from_slice(&self.after_uid.to_be_bytes());
        raw.extend_from_slice(&(self.files as u64).to_be_bytes());
        raw.extend_from_slice(&self.bytes.to_be_bytes());
        raw.extend_from_slice(&(self.debt_bytes as u64).to_be_bytes());
    }
}

fn require_chain(groups: &[Group]) -> Result<()> {
    let invalid = || CatalogError::Invalid("正文前沿组数、卷尾、目录或容量预算不符");
    if groups.is_empty() || groups.len() > MAX_GROUPS {
        return Err(invalid());
    }
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut debt_bytes = 0usize;
    for group in groups {
        if group.start >= group.end
            || group.before_uid >= group.after_uid
            || group.files == 0
            || group.bytes == 0
            || group.debt_bytes == 0
        {
            return Err(invalid());
        }
        files = files.checked_add(group.files).ok_or_else(invalid)?;
        bytes = bytes.checked_add(group.bytes).ok_or_else(invalid)?;
        debt_bytes = debt_bytes
            .checked_add(group.debt_bytes)
            .ok_or_else(invalid)?;
    }
    for pair in groups.windows(2) {
        let (prior, next) = (&pair[0], &pair[1]);
        if prior.scope != next.scope
            || prior.batch == next.batch
            || (prior.epoch, prior.operation) == (next.epoch, next.operation)
            || prior.end != next.start
            || prior.after != next.before
            || prior.after_uid != next.before_uid
        {
            return Err(invalid());
        }
    }
    if files > super::super::super::MAX_DEFERRED_GROUP_FILES
        || bytes > super::super::super::MAX_DEFERRED_GROUP_BYTES
        || debt_bytes > MAX_GROUP_DEBT_BYTES
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn group_key(intent: &ActiveFileIntent) -> Vec<u8> {
    super::super::record_key_for(intent, FRONTIER_SUBTYPE)
}

fn encode(group: &Group, key: &[u8], published: bool) -> Result<Vec<u8>> {
    require_chain(std::slice::from_ref(group))?;
    let mut payload = vec![1, u8::from(published), 1];
    group.encode(&mut payload);
    let mut value = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(key)
        .chain_update(&payload)
        .finalize()
        .to_vec();
    value.extend_from_slice(&payload);
    Ok(value)
}

async fn store(
    tr: &Transaction,
    group: &Group,
    intent: &ActiveFileIntent,
    published: bool,
) -> Result<()> {
    for key in [
        group_key(intent),
        live_frontier_key(intent.namespace, intent.volume_id),
    ] {
        tr.set(&key, &encode(group, &key, published)?);
    }
    Ok(())
}

pub(super) async fn require_new_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    let group = Group::capture(members)?;
    require_chain(std::slice::from_ref(&group))?;
    let original = &members[0].0.admission.original;
    if tr.get(&group_key(original), false).await?.is_some()
        || tr
            .get(
                &live_frontier_key(original.namespace, original.volume_id),
                false,
            )
            .await?
            .is_some()
    {
        // Current one-group reservation and LTFS session cannot yet reopen
        // an occupied frontier. Preserve all outstanding original claims.
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(super) async fn register_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    require_new_at(tr, members).await?;
    let original = &members[0].0.admission.original;
    let group = Group::capture(members)?;
    store(tr, &group, original, false).await
}

pub(super) async fn require_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    let original = &members[0].0.admission.original;
    let group = Group::capture(members)?;
    let history_key = group_key(original);
    let saved = tr
        .get(&history_key, false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let published = tr
        .get(
            &DeferredBodySource::from_evidence(members[0].0, members[0].1)?.publication_key(),
            false,
        )
        .await?
        .is_some();
    if saved.as_ref() != encode(&group, &history_key, published)? {
        return Err(CatalogError::Corrupt("原正文前沿发布证明不同"));
    }
    let key = live_frontier_key(original.namespace, original.volume_id);
    let actual = tr.get(&key, false).await?;
    let expected = encode(&group, &key, published)?;
    if matching_at(tr, &members[0].0.receipt).await?.is_some() {
        if actual.as_deref() != Some(expected.as_slice()) {
            return Err(CatalogError::Corrupt("未结清原正文卷前沿缺失或改变"));
        }
    } else if !published || actual.as_deref() == Some(expected.as_slice()) {
        return Err(CatalogError::Corrupt("原正文前沿与结清状态不同"));
    }
    Ok(())
}

pub(super) async fn publish_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    let original = &members[0].0.admission.original;
    let group = Group::capture(members)?;
    store(tr, &group, original, true).await
}

pub(super) fn retire_at(tr: &Transaction, original: &ActiveFileIntent) {
    // The caller has loaded and validated the required original manifest and
    // live frontier in this same transaction, before recording physical history.
    tr.clear(&live_frontier_key(original.namespace, original.volume_id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_original_groups_require_contiguous_scope_view_and_bounded_debt() {
        let first = Group {
            scope: [1; 32],
            batch: Uuid::new_v4(),
            epoch: 1,
            operation: Uuid::new_v4(),
            proof: [2; 32],
            start: 10,
            end: 20,
            before: [3; 32],
            after: [4; 32],
            before_uid: 1,
            after_uid: 9,
            files: 8,
            bytes: 32 << 30,
            debt_bytes: 2 << 20,
        };
        let second = Group {
            batch: Uuid::new_v4(),
            operation: Uuid::new_v4(),
            proof: [5; 32],
            start: 20,
            end: 30,
            before: [4; 32],
            after: [6; 32],
            before_uid: 9,
            after_uid: 17,
            ..first.clone()
        };
        require_chain(&[first.clone(), second.clone()]).unwrap();
        assert!(require_chain(&[second.clone(), first.clone()]).is_err());
        for invalid in [
            Group {
                start: 21,
                ..second.clone()
            },
            Group {
                before: [7; 32],
                ..second.clone()
            },
            Group {
                scope: [8; 32],
                ..second.clone()
            },
            Group {
                batch: first.batch,
                ..second.clone()
            },
            Group {
                operation: first.operation,
                ..second.clone()
            },
            Group {
                files: 9,
                ..second.clone()
            },
            Group {
                bytes: (32 << 30) + 1,
                ..second.clone()
            },
            Group {
                debt_bytes: (2 << 20) + 1,
                ..second.clone()
            },
        ] {
            assert!(require_chain(&[first.clone(), invalid]).is_err());
        }
        assert!(require_chain(&[first.clone(), second.clone(), second]).is_err());
    }
}
