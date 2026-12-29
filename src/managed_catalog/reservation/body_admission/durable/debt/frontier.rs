//! Versioned volume frontier for the original published body group. The
//! original manifest and per-member proof remain the receipt authority.
use super::*;

pub(in crate::managed_catalog) mod paged;

const MAX_GROUPS: usize = super::super::super::MAX_DEFERRED_GROUP_FILES;
const DOMAIN: &[u8] = b"tape-rs/published-deferred-frontier/1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Group {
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

fn scope_for(admission: &BodyAppendAdmission) -> [u8; 32] {
    scope_for_parts(
        &admission.original,
        admission.route,
        admission.index,
        admission.partition,
        admission.block_size,
        admission.reservation,
    )
}

fn scope_for_parts(
    original: &ActiveFileIntent,
    route: ActiveLibraryRoute,
    base: ActiveIndexIdentity,
    partition: char,
    block_size: u32,
    reservation: crate::scsi::reservation::ReservationKey,
) -> [u8; 32] {
    let mut scope = Sha256::new();
    // Bind the continuously required original route and physical base,
    // partition, record size and PR. The scope deliberately omits the
    // original batch ID and body range, which differ for each group.
    scope.update(routing::encode_active(route));
    let mut index = Vec::new();
    active_volume::encode_index(&mut index, base);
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
    scope.update([partition as u8]);
    scope.update(block_size.to_be_bytes());
    scope.update(reservation.0.to_be_bytes());
    scope.finalize().into()
}

impl Group {
    pub(super) fn capture(members: &[(&DurableBodyEvidence, &IndexDebt)]) -> Result<Self> {
        let proof = ordered_source_proof(members)?;
        let (first, before) = members[0];
        let (last, after) = members[members.len() - 1];
        let admission = &first.admission;
        let original = &admission.original;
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
            scope: scope_for(admission),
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

    fn capture_shared(
        group: &super::super::super::shared_records::PagedSharedGroup,
    ) -> Result<Self> {
        Self::capture_shared_parts(group.plan(), group.summary()?)
    }

    fn capture_shared_parts(
        plan: &super::super::super::shared_records::SharedRecordPlan,
        summary: super::super::super::shared_records::SharedGroupSummary,
    ) -> Result<Self> {
        let original = plan.members()[0].intent();
        let (proof, before, after, before_uid, after_uid, debt_bytes) = summary;
        let bytes = plan.members().iter().try_fold(0u64, |bytes, member| {
            bytes
                .checked_add(member.intent().expected_size)
                .ok_or(CatalogError::Invalid("共享前沿容量溢出"))
        })?;
        Ok(Self {
            scope: scope_for_parts(
                original,
                plan.route,
                plan.index(),
                plan.partition(),
                crate::tape::commands::BATCH_RECORD_BYTES as u32,
                plan.reservation(),
            ),
            batch: plan.group(),
            epoch: original.request_epoch,
            operation: original.operation_id,
            proof,
            start: plan.start_block(),
            end: plan.end_block(),
            before,
            after,
            before_uid,
            after_uid,
            files: plan.members().len(),
            bytes,
            debt_bytes,
        })
    }

    fn require_mixed_budget(
        &self,
        shared_files: usize,
        shared_bytes: u64,
        shared_debt_bytes: usize,
    ) -> Result<()> {
        let invalid = || CatalogError::Invalid("混合前沿组容量或欠账预算超限");
        let count = self.files.checked_add(shared_files).ok_or_else(invalid)?;
        let bytes = self.bytes.checked_add(shared_bytes).ok_or_else(invalid)?;
        let debt_bytes = self
            .debt_bytes
            .checked_add(shared_debt_bytes)
            .ok_or_else(invalid)?;
        if count > super::super::super::MAX_DEFERRED_GROUP_FILES
            || bytes > super::super::super::MAX_DEFERRED_GROUP_BYTES
            || debt_bytes > MAX_GROUP_DEBT_BYTES
        {
            return Err(invalid());
        }
        Ok(())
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

/// Typed prefixes retain per-group bounds, not an aggregate session limit.
pub(super) fn require_paged_chain(groups: &[Group]) -> Result<()> {
    let invalid = || CatalogError::Invalid("分页正文前沿组不连续");
    if groups.is_empty() {
        return Err(invalid());
    }
    let mut batches = std::collections::HashSet::new();
    let mut originals = std::collections::HashSet::new();
    for group in groups {
        if group.start >= group.end
            || group.bytes == 0
            || group.bytes > MAX_DEFERRED_GROUP_BYTES
            || group.files == 0
            || group.files > MAX_PAGED_GROUP_FILES
            || group.before_uid >= group.after_uid
            || group.debt_bytes == 0
            || group.debt_bytes > MAX_GROUP_DEBT_BYTES
            || !batches.insert(group.batch)
            || !originals.insert((group.epoch, group.operation))
        {
            return Err(invalid());
        }
    }
    for pair in groups.windows(2) {
        let (prior, next) = (&pair[0], &pair[1]);
        if prior.scope != next.scope
            || prior.end != next.start
            || prior.after != next.before
            || prior.after_uid != next.before_uid
        {
            return Err(invalid());
        }
    }
    Ok(())
}

pub(super) fn require_chain(groups: &[Group]) -> Result<()> {
    let invalid = || CatalogError::Invalid("正文前沿组数、卷尾、目录或容量预算不符");
    if groups.is_empty() || groups.len() > MAX_GROUPS {
        return Err(invalid());
    }
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut debt_bytes = 0usize;
    let mut batches = std::collections::HashSet::new();
    let mut originals = std::collections::HashSet::new();
    for group in groups {
        if group.start > group.end
            || (group.start == group.end) != (group.bytes == 0)
            || !batches.insert(group.batch)
            || !originals.insert((group.epoch, group.operation))
            || group.before_uid >= group.after_uid
            || group.files == 0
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
        || (files > 1 && bytes > super::super::super::MAX_DEFERRED_GROUP_BYTES)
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

const GROUP_BYTES: usize = 224;

fn decode_group(raw: &[u8]) -> Result<Group> {
    let corrupt = || CatalogError::Corrupt("正文前沿记录无效");
    if raw.len() != GROUP_BYTES {
        return Err(corrupt());
    }
    Ok(Group {
        scope: raw[0..32].try_into().unwrap(),
        batch: uuid_from(&raw[32..48])?,
        epoch: read_u64(&raw[48..56]),
        operation: uuid_from(&raw[56..72])?,
        proof: raw[72..104].try_into().unwrap(),
        start: read_u64(&raw[104..112]),
        end: read_u64(&raw[112..120]),
        before: raw[120..152].try_into().unwrap(),
        after: raw[152..184].try_into().unwrap(),
        before_uid: read_u64(&raw[184..192]),
        after_uid: read_u64(&raw[192..200]),
        files: usize::try_from(read_u64(&raw[200..208])).map_err(|_| corrupt())?,
        bytes: read_u64(&raw[208..216]),
        debt_bytes: usize::try_from(read_u64(&raw[216..224])).map_err(|_| corrupt())?,
    })
}

fn encode_live(groups: &[(Group, bool)], key: &[u8]) -> Result<Vec<u8>> {
    require_chain(
        &groups
            .iter()
            .map(|(group, _)| group.clone())
            .collect::<Vec<_>>(),
    )?;
    if groups.len() == 1 {
        return encode(&groups[0].0, key, groups[0].1);
    }
    if groups[..groups.len() - 1]
        .iter()
        .any(|(_, published)| !published)
    {
        return Err(CatalogError::Incomplete);
    }
    let mut payload = if groups.len() == 2 {
        vec![2, 2]
    } else {
        vec![3, groups.len() as u8]
    };
    for (group, published) in groups {
        payload.push(u8::from(*published));
        group.encode(&mut payload);
    }
    let mut value = Sha256::new()
        .chain_update(DOMAIN)
        .chain_update(key)
        .chain_update(&payload)
        .finalize()
        .to_vec();
    value.extend_from_slice(&payload);
    Ok(value)
}

fn decode_live(raw: &[u8], key: &[u8]) -> Result<Vec<(Group, bool)>> {
    let corrupt = || CatalogError::Corrupt("正文卷前沿编码无效");
    let payload = raw.get(32..).ok_or_else(corrupt)?;
    let mut groups = Vec::new();
    match payload {
        [1, status @ 0..=1, 1, rest @ ..] => {
            groups.push((decode_group(rest)?, *status == 1));
        }
        [2, 2, rest @ ..] if rest.len() == 2 * (GROUP_BYTES + 1) => {
            for chunk in rest.chunks_exact(GROUP_BYTES + 1) {
                if chunk[0] > 1 {
                    return Err(corrupt());
                }
                groups.push((decode_group(&chunk[1..])?, chunk[0] == 1));
            }
        }
        [3, count @ 3..=16, rest @ ..] if rest.len() == usize::from(*count) * (GROUP_BYTES + 1) => {
            for chunk in rest.chunks_exact(GROUP_BYTES + 1) {
                if chunk[0] > 1 {
                    return Err(corrupt());
                }
                groups.push((decode_group(&chunk[1..])?, chunk[0] == 1));
            }
        }
        _ => return Err(corrupt()),
    }
    if encode_live(&groups, key)? != raw {
        return Err(corrupt());
    }
    Ok(groups)
}

/// The test-only mixed envelope occupies the same old live key. Its payload
/// binds the authenticated singleton ordinary value and the exact shared
/// reservation and claims. The ordinary decoder above rejects its version.
pub(in crate::managed_catalog::reservation::body_admission) fn encode_mixed_live(
    key: &[u8],
    original_live: &[u8],
    shared: [u8; 32],
    claims: [u8; 32],
) -> Vec<u8> {
    let payload = [b"MFX1".as_slice(), original_live, &shared, &claims].concat();
    let mut value = Sha256::new()
        .chain_update(b"tape-rs/mixed-frontier/1")
        .chain_update(key)
        .chain_update(&payload)
        .finalize()
        .to_vec();
    value.extend_from_slice(&payload);
    value
}

/// Identify the exact shared original in a current valid mixed envelope.
/// A later valid ordinary frontier has no shared original. Unknown or damaged
/// live encodings cannot establish a successful cancelled-result replay.
pub(in crate::managed_catalog::reservation::body_admission) fn mixed_live_shared_proof(
    raw: &[u8],
    key: &[u8],
) -> Result<Option<[u8; 32]>> {
    let corrupt = || CatalogError::Corrupt("混合前沿编码无效");
    let payload = raw.get(32..).ok_or_else(corrupt)?;
    let Some(mixed) = payload.strip_prefix(b"MFX1") else {
        decode_live(raw, key)?;
        return Ok(None);
    };
    const ORIGINAL_BYTES: usize = 32 + 3 + GROUP_BYTES;
    if mixed.len() != ORIGINAL_BYTES + 64 {
        return Err(corrupt());
    }
    let original = &mixed[..ORIGINAL_BYTES];
    if !matches!(decode_live(original, key)?.as_slice(), [(_, true)]) {
        return Err(corrupt());
    }
    let shared = mixed[ORIGINAL_BYTES..ORIGINAL_BYTES + 32]
        .try_into()
        .unwrap();
    let claims = mixed[ORIGINAL_BYTES + 32..].try_into().unwrap();
    if encode_mixed_live(key, original, shared, claims) != raw {
        return Err(corrupt());
    }
    Ok(Some(shared))
}

pub(in crate::managed_catalog::reservation::body_admission) fn mixed_live_leader(
    raw: &[u8],
    key: &[u8],
) -> Result<(u64, Uuid)> {
    mixed_live_shared_proof(raw, key)?.ok_or(CatalogError::Incomplete)?;
    let original = &raw[36..36 + 32 + 3 + GROUP_BYTES];
    let groups = decode_live(original, key)?;
    let first = &groups[0].0;
    Ok((first.epoch, first.operation))
}

async fn live_at(tr: &Transaction, intent: &ActiveFileIntent) -> Result<Vec<(Group, bool)>> {
    let key = live_frontier_key(intent.namespace, intent.volume_id);
    tr.get(&key, false)
        .await?
        .map_or(Ok(Vec::new()), |raw| decode_live(&raw, &key))
}

fn pair_key_for(intent: &ActiveFileIntent) -> Vec<u8> {
    let mut key = group_key(intent);
    key.push(b'p');
    key
}

async fn leader_for(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    group: &Group,
) -> Result<BodyAppendAdmission> {
    let key = super::super::record_key_for_identity(
        intent.namespace,
        intent.volume_id,
        group.epoch,
        group.operation,
        super::super::SUBTYPE,
    );
    let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
    let evidence = DurableBodyEvidence::decode_for_key(
        intent.namespace,
        intent.volume_id,
        group.epoch,
        group.operation,
        &raw,
    )?;
    if evidence.admission.batch != group.batch {
        return Err(CatalogError::Corrupt("正文前沿原组不同"));
    }
    Ok(evidence.admission)
}

pub(super) async fn leaders_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<Vec<ActiveFileIntent>> {
    let group_key = group_key(intent);
    let pair_key = pair_key_for(intent);
    let mut chain = live_at(tr, intent).await?;
    let live = chain.iter().any(|(group, _)| {
        (group.epoch, group.operation) == (intent.request_epoch, intent.operation_id)
    });
    if !live {
        chain = match tr.get(&pair_key, false).await? {
            Some(value) => decode_live(&value, &pair_key)?,
            None => return Ok(vec![intent.clone()]),
        };
    }
    let mut leaders = Vec::with_capacity(chain.len());
    for (group, published) in &chain {
        let admission = leader_for(tr, intent, group).await?;
        let historical_pair = admission.sequence.is_none() && chain.len() == 2 && chain[1].1;
        let leader = admission.original;
        let key = self::group_key(&leader);
        if tr.get(&key, false).await?.as_deref()
            != Some(encode(group, &key, *published)?.as_slice())
        {
            return Err(CatalogError::Corrupt("原正文前沿历史不同"));
        }
        if historical_pair || (chain.len() > 1 && !live) {
            let pair = pair_key_for(&leader);
            if tr.get(&pair, false).await?.as_deref()
                != Some(encode_live(&chain, &pair)?.as_slice())
            {
                return Err(CatalogError::Corrupt("原正文共同前沿历史缺失或不同"));
            }
        }
        leaders.push(leader);
    }
    if !leaders.iter().any(|leader| leader == intent) || tr.get(&group_key, false).await?.is_none()
    {
        return Err(CatalogError::Corrupt("原正文前沿组不在链中"));
    }
    Ok(leaders)
}

/// Reconstruct only a single published ordinary original, reserving the
/// maximum encoded member debt for the new shared group before admission.
pub(super) async fn require_mixed_prefix_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
    shared_files: usize,
    shared_bytes: u64,
    shared_debt_bytes: usize,
) -> Result<Vec<u8>> {
    let group = Group::capture(members)?;
    group.require_mixed_budget(shared_files, shared_bytes, shared_debt_bytes)?;
    let original = &members[0].0.admission.original;
    let history = group_key(original);
    if tr.get(&history, false).await?.as_deref() != Some(encode(&group, &history, true)?.as_slice())
    {
        return Err(CatalogError::Corrupt("原普通前沿发布历史不同"));
    }
    encode(
        &group,
        &live_frontier_key(original.namespace, original.volume_id),
        true,
    )
}

pub(super) async fn require_append_at(
    tr: &Transaction,
    prior: &[&BodyAppendAdmission],
    next: &BodyAppendAdmission,
) -> Result<()> {
    let leader = &prior[0].original;
    let chain = live_at(tr, leader).await?;
    if chain.is_empty()
        || chain.iter().any(|(_, published)| !published)
        || chain.last().unwrap().0.end != next.start_block
        || tr
            .get(&super::super::record_key_for(leader, 13), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    let window = requests::window(tr, leader.namespace).await?;
    let leaders = leaders_at(tr, leader).await?;
    let mut offset = 0;
    for (leader, (entry, _)) in leaders.iter().zip(&chain) {
        let members = load_ordered_group(tr, leader)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let refs = members
            .iter()
            .map(|(proof, debt)| (proof, debt))
            .collect::<Vec<_>>();
        let group = Group::capture(&refs)?;
        let end = offset + members.len();
        if group != *entry
            || prior.get(offset..end).is_none_or(|expected| {
                members
                    .iter()
                    .zip(expected)
                    .any(|((proof, _), original)| proof.admission.encode() != original.encode())
            })
        {
            return Err(CatalogError::PoolBusy);
        }
        for (proof, debt) in refs {
            checkpoint::require_published_at(tr, proof, debt, leader.namespace, Some(window))
                .await?;
        }
        offset = end;
    }
    if offset != prior.len() {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(super) async fn require_new_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    let group = Group::capture(members)?;
    let original = &members[0].0.admission.original;
    if tr.get(&group_key(original), false).await?.is_some() {
        return Err(CatalogError::PoolBusy);
    }
    let mut chain = live_at(tr, original).await?;
    if !chain.is_empty()
        && (!members[0].0.admission.frontier_group || chain.iter().any(|(_, published)| !published))
    {
        return Err(CatalogError::PoolBusy);
    }
    if !chain.is_empty() {
        let rows = deferred_volume_rows(tr, original).await?;
        let prior = rows
            .iter()
            .filter(|admission| admission.batch != group.batch)
            .collect::<Vec<_>>();
        if prior.is_empty() {
            return Err(CatalogError::Incomplete);
        }
        require_append_at(tr, &prior, &members[0].0.admission).await?;
    }
    chain.push((group, false));
    require_chain(&chain.into_iter().map(|(g, _)| g).collect::<Vec<_>>())
}

pub(super) async fn register_at(
    tr: &Transaction,
    members: &[(&DurableBodyEvidence, &IndexDebt)],
) -> Result<()> {
    require_new_at(tr, members).await?;
    let original = &members[0].0.admission.original;
    let group = Group::capture(members)?;
    let history = group_key(original);
    tr.set(&history, &encode(&group, &history, false)?);
    let mut chain = live_at(tr, original).await?;
    chain.push((group, false));
    let key = live_frontier_key(original.namespace, original.volume_id);
    tr.set(&key, &encode_live(&chain, &key)?);
    Ok(())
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
    let source = DeferredBodySource::from_evidence(members[0].0, members[0].1)?;
    let published = match tr.get(&source.publication_key(), false).await? {
        Some(value) => {
            if value.as_ref() != source.publication_value()? {
                return Err(CatalogError::Corrupt("原正文前沿发布记录不同"));
            }
            true
        }
        None => false,
    };
    if saved.as_ref() != encode(&group, &history_key, published)? {
        return Err(CatalogError::Corrupt("原正文前沿发布证明不同"));
    }
    let chain = live_at(tr, original).await?;
    let contains = chain
        .iter()
        .any(|(candidate, status)| *candidate == group && *status == published);
    if matching_at(tr, &members[0].0.receipt).await?.is_some() {
        if !contains {
            return Err(CatalogError::Corrupt("未结清原正文卷前沿缺失或改变"));
        }
    } else if !published || contains {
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
    let mut chain = live_at(tr, original).await?;
    let latest = chain.last_mut().ok_or(CatalogError::Incomplete)?;
    if latest.0 != group || latest.1 {
        return Err(CatalogError::Corrupt("发布正文前沿不同"));
    }
    latest.1 = true;
    let history = group_key(original);
    tr.set(&history, &encode(&group, &history, true)?);
    let key = live_frontier_key(original.namespace, original.volume_id);
    tr.set(&key, &encode_live(&chain, &key)?);
    if chain.len() == 2 && members[0].0.admission.sequence.is_none() {
        for (group, _) in &chain {
            let leader = leader_for(tr, original, group).await?.original;
            let key = pair_key_for(&leader);
            if tr.get(&key, false).await?.is_some() {
                return Err(CatalogError::Corrupt("原正文前沿组合历史已存在"));
            }
            tr.set(&key, &encode_live(&chain, &key)?);
        }
    }
    Ok(())
}

pub(super) async fn retire_at(tr: &Transaction, original: &ActiveFileIntent) -> Result<()> {
    let chain = live_at(tr, original).await?;
    if chain.is_empty() || chain.iter().any(|(_, published)| !published) {
        return Err(CatalogError::Incomplete);
    }
    if chain.len() > 1 {
        for (group, _) in &chain {
            let leader = leader_for(tr, original, group).await?.original;
            let key = pair_key_for(&leader);
            let value = encode_live(&chain, &key)?;
            match tr.get(&key, false).await? {
                Some(saved) if saved.as_ref() != value => {
                    return Err(CatalogError::Corrupt("原正文前沿组合历史不同"));
                }
                Some(_) => {}
                None => tr.set(&key, &value),
            }
        }
    }
    tr.clear(&live_frontier_key(original.namespace, original.volume_id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_frontier_combined_budget_checks_exact_boundaries() {
        let shared_debt = 3 * MAX_VALUE_BYTES;
        let ordinary = Group {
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
            after_uid: 15,
            files: super::super::super::super::MAX_DEFERRED_GROUP_FILES - 2,
            bytes: super::super::super::super::MAX_DEFERRED_GROUP_BYTES - 2,
            debt_bytes: MAX_GROUP_DEBT_BYTES - shared_debt,
        };
        ordinary.require_mixed_budget(2, 2, shared_debt).unwrap();
        assert!(ordinary.require_mixed_budget(3, 2, shared_debt).is_err());
        assert!(ordinary.require_mixed_budget(2, 3, shared_debt).is_err());
        assert!(
            ordinary
                .require_mixed_budget(2, 2, shared_debt + 1)
                .is_err()
        );
        assert!(
            ordinary
                .require_mixed_budget(2, u64::MAX, shared_debt)
                .is_err()
        );
        assert!(ordinary.require_mixed_budget(2, 2, usize::MAX).is_err());
    }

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
        for groups in [
            vec![(first.clone(), false)],
            vec![(first.clone(), true), (second.clone(), false)],
            vec![(first.clone(), true), (second.clone(), true)],
        ] {
            let key = b"test-frontier";
            let encoded = encode_live(&groups, key).unwrap();
            assert_eq!(decode_live(&encoded, key).unwrap(), groups);
            assert!(decode_live(&encoded, b"wrong-key").is_err());
            let mut damaged = encoded;
            let end = damaged.len() - 1;
            damaged[end] ^= 1;
            assert!(decode_live(&damaged, key).is_err());
        }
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
