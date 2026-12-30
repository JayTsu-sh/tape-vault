//! Active media index observation, separate from the immutable import scan.
//! This records a successful on-tape generation without publishing file heads.

use super::*;
use crate::catalog::volume_extents::ExpectedIndex;
use crate::ltfs::index::IndexLocation;

const INDEX_LEN: usize = 50;
const RECORD_LEN: usize = 1 + 2 * INDEX_LEN;
const HISTORY_LEN: usize = 1 + 16 + INDEX_LEN;
// Uppercase B belongs to request quota shards and is cleared by namespace
// maintenance. Active volume evidence must have a disjoint top-level prefix.
const ACTIVE_VOLUME_KIND: u8 = b'r';
const RECOVERY_KIND: u8 = b'3';

/// Exact on-tape index construct. An incremental construct is not a full
/// source for `VolumeExtentCache::build`; its chain must be materialized first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveIndexIdentity {
    pub volume_uuid: Uuid,
    pub generation: u64,
    pub location: IndexLocation,
    pub sha256: [u8; 32],
    pub incremental: bool,
}

/// One already-loaded cartridge bound to the current Active library owner.
/// This is FDB metadata evidence only; the device label and physical DP tail
/// must still be checked before any file content can be served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveLoadedVolumeHead {
    pub volume_id: Uuid,
    pub pool_id: Uuid,
    pub index: ActiveIndexIdentity,
    pub policy_revision: u64,
    pub online: bool,
    pub blacklisted: bool,
}

impl From<ExpectedIndex> for ActiveIndexIdentity {
    fn from(source: ExpectedIndex) -> Self {
        Self {
            volume_uuid: source.volume_uuid,
            generation: source.generation,
            location: source.location,
            sha256: source.sha256,
            incremental: false,
        }
    }
}

impl From<crate::ltfs::volume::CommittedIndexConstruct> for ActiveIndexIdentity {
    fn from(construct: crate::ltfs::volume::CommittedIndexConstruct) -> Self {
        Self {
            volume_uuid: construct.volume_uuid,
            generation: construct.generation,
            location: construct.location,
            sha256: construct.sha256,
            incremental: construct.incremental,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveIndexOutcome {
    Recorded,
    AlreadyRecorded,
    StaleOwner,
    IndexConflict,
    BatchConflict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveRecoveryOutcome {
    Begun,
    AlreadyBegun,
    Recorded,
    AlreadyRecorded,
    Cleared,
    StaleOwner,
    IndexConflict,
    BatchConflict,
    ReservationsPending,
}

fn recovery_key(volume: Uuid) -> Vec<u8> {
    let mut out = key(RECOVERY_KIND);
    out.extend_from_slice(volume.as_bytes());
    out
}

pub(super) async fn ordinary_recovery_active(tr: &Transaction, volume: Uuid) -> Result<bool> {
    Ok(tr.get(&recovery_key(volume), false).await?.is_some())
}

pub(super) async fn recovery_active(tr: &Transaction, volume: Uuid) -> Result<bool> {
    Ok(ordinary_recovery_active(tr, volume).await?
        || tr
            .get(&deferred_maintenance_key(volume), false)
            .await?
            .is_some())
}

#[cfg(test)]
pub(super) fn fixture_deferred_ip_debt_key(volume: Uuid) -> Vec<u8> {
    deferred_ip_debt_key(volume)
}

fn deferred_ip_debt_key(volume: Uuid) -> Vec<u8> {
    let mut key = observed_key(volume);
    key.push(b'i');
    key
}

pub(super) fn deferred_maintenance_key(volume: Uuid) -> Vec<u8> {
    let mut key = observed_key(volume);
    key.push(b'm');
    key
}

pub(super) async fn deferred_ip_debt_at(
    tr: &Transaction,
    volume: Uuid,
) -> Result<Option<ActiveIndexIdentity>> {
    let (debt, observed) = tokio::join!(
        tr.get(&deferred_ip_debt_key(volume), false),
        tr.get(&observed_key(volume), false),
    );
    let debt = debt?
        .as_deref()
        .map(|raw| decode_index(volume, raw))
        .transpose()?;
    let observed = observed?
        .as_deref()
        .map(|raw| decode_record(volume, raw).map(|(_, index)| (index, raw[0])))
        .transpose()?;
    #[cfg(feature = "fdb")]
    if let Some((current, 3 | 5)) = observed {
        reservation::require_deferred_ip_catchup_at(tr, current).await?;
    }
    let expected = if let Some((current, version)) =
        observed.filter(|(index, version)| index.incremental || matches!(*version, 2 | 4))
    {
        let versioned_debt = matches!(version, 2 | 4);
        let raw = tr
            .get(&generation_key(volume, current.generation), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let (kind, index) = decode_history(volume, &raw)?;
        if index != current {
            return Err(CatalogError::Corrupt("周期 IP 欠账索引历史不同"));
        }
        if let IndexKind::DeferredCheckpoint(operation) = kind {
            let history = deferred_checkpoint_history_at(tr, current)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if version == 4 || history.operation != operation || history.ip_sha != [0; 32] {
                return Err(CatalogError::Corrupt("周期 IP 欠账原检查点不同"));
            }
            Some(current)
        } else if version == 4 && matches!(kind, IndexKind::DeferredMaintenance(_)) {
            #[cfg(feature = "fdb")]
            if !reservation::deferred_maintenance_retains_ip_at(tr, current).await? {
                return Err(CatalogError::Corrupt("DP Full 维护计划未保留 IP"));
            }
            Some(current)
        } else if versioned_debt {
            return Err(CatalogError::Corrupt("DP Full 欠账缺少原检查点"));
        } else {
            None
        }
    } else {
        None
    };
    if expected != debt {
        return Err(CatalogError::Corrupt("周期 IP 欠账与当前检查点历史不同"));
    }
    Ok(debt)
}

fn observed_key(volume: Uuid) -> Vec<u8> {
    let mut out = key(ACTIVE_VOLUME_KIND);
    out.extend_from_slice(volume.as_bytes());
    out
}

/// The unassign transaction has fenced the owner and proved no retained or
/// in-flight references. Clear only the current cursor: immutable generation
/// history remains available, and a future import establishes its own baseline.
pub(super) fn clear_unassigned_cursor_at(tr: &Transaction, volume: Uuid) {
    unload::forget_custody(tr, volume);
    tr.clear(&observed_key(volume));
    volume_write_binding::clear_capacity_observation_at(tr, volume);
}

pub(super) fn generation_key(volume: Uuid, generation: u64) -> Vec<u8> {
    let mut out = observed_key(volume);
    out.extend_from_slice(&generation.to_be_bytes());
    out
}

fn valid_index(volume: Uuid, index: ActiveIndexIdentity) -> bool {
    index.volume_uuid == volume
        && index.generation > 0
        && matches!(index.location.partition, 'a' | 'b')
        && index.location.start_block > 0
}

pub(super) fn encode_index(out: &mut Vec<u8>, index: ActiveIndexIdentity) {
    out.extend_from_slice(&index.generation.to_be_bytes());
    out.push(index.location.partition as u8);
    out.extend_from_slice(&index.location.start_block.to_be_bytes());
    out.extend_from_slice(&index.sha256);
    out.push(u8::from(index.incremental));
}

pub(super) fn decode_index(volume: Uuid, bytes: &[u8]) -> Result<ActiveIndexIdentity> {
    if bytes.len() != INDEX_LEN || bytes[49] > 1 {
        return Err(CatalogError::Corrupt("活动卷索引身份长度"));
    }
    let index = ActiveIndexIdentity {
        volume_uuid: volume,
        generation: read_u64(bytes),
        location: IndexLocation {
            partition: bytes[8] as char,
            start_block: read_u64(&bytes[9..17]),
        },
        sha256: bytes[17..49].try_into().expect("validated length"),
        incremental: bytes[49] == 1,
    };
    if !valid_index(volume, index) {
        return Err(CatalogError::Corrupt("活动卷索引身份或位置"));
    }
    Ok(index)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IndexKind {
    FileBatch(Uuid),
    EmptyRecovery,
    NodeMutation(Uuid),
    NodeDiscard(Uuid),
    NodeRename(Uuid),
    NodeRenameDiscard(Uuid),
    ReclaimMetadata(Uuid),
    ReclaimRecovery(Uuid),
    DeferredCheckpoint(Uuid),
    DeferredMaintenance(Uuid),
}

fn encode_history(kind: IndexKind, index: ActiveIndexIdentity) -> Vec<u8> {
    let mut out = Vec::with_capacity(HISTORY_LEN);
    let (tag, id) = match kind {
        IndexKind::FileBatch(id) => (1, id),
        IndexKind::EmptyRecovery => (2, Uuid::nil()),
        IndexKind::NodeMutation(id) => (3, id),
        IndexKind::NodeDiscard(id) => (4, id),
        IndexKind::NodeRename(id) => (5, id),
        IndexKind::NodeRenameDiscard(id) => (6, id),
        IndexKind::ReclaimMetadata(id) => (7, id),
        IndexKind::ReclaimRecovery(id) => (8, id),
        IndexKind::DeferredCheckpoint(id) => (9, id),
        IndexKind::DeferredMaintenance(id) => (10, id),
    };
    out.push(tag);
    out.extend_from_slice(id.as_bytes());
    encode_index(&mut out, index);
    out
}

fn decode_history(volume: Uuid, bytes: &[u8]) -> Result<(IndexKind, ActiveIndexIdentity)> {
    if bytes.len() != HISTORY_LEN || (!matches!(bytes[0], 1..=8) && !matches!(bytes[0], 9 | 10)) {
        return Err(CatalogError::Corrupt("活动卷历史批次版本或长度"));
    }
    let id = uuid_from(&bytes[1..17])?;
    if id.is_nil() != (bytes[0] == 2) {
        return Err(CatalogError::Corrupt("活动卷历史批次 ID"));
    }
    let kind = match bytes[0] {
        1 => IndexKind::FileBatch(id),
        2 => IndexKind::EmptyRecovery,
        3 => IndexKind::NodeMutation(id),
        4 => IndexKind::NodeDiscard(id),
        5 => IndexKind::NodeRename(id),
        6 => IndexKind::NodeRenameDiscard(id),
        7 => IndexKind::ReclaimMetadata(id),
        8 => IndexKind::ReclaimRecovery(id),
        9 => IndexKind::DeferredCheckpoint(id),
        10 => IndexKind::DeferredMaintenance(id),
        _ => unreachable!("validated tag"),
    };
    Ok((kind, decode_index(volume, &bytes[17..])?))
}

pub(super) async fn history_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    generation: u64,
) -> Result<(IndexKind, ActiveIndexIdentity)> {
    let raw = tr
        .get(&generation_key(volume, generation), false)
        .await?
        .ok_or(CatalogError::Corrupt("活动卷历史代数缺少索引身份"))?;
    let (kind, index) = decode_history(volume, &raw)?;
    if index.generation != generation {
        return Err(CatalogError::Corrupt("历史索引键值代数不符"));
    }
    if let IndexKind::NodeMutation(attempt) = kind {
        control::node_attempts::require_observation_at(tr, serial, attempt, index).await?;
    }
    if let IndexKind::NodeDiscard(attempt) = kind {
        control::node_attempts::require_discard_at(tr, serial, attempt, index).await?;
    }
    if let IndexKind::NodeRename(intent) = kind {
        control::require_rename_observation_at(tr, serial, intent, index).await?;
    }
    if let IndexKind::NodeRenameDiscard(intent) = kind {
        control::require_rename_discard_at(tr, serial, intent, index).await?;
    }
    if let IndexKind::ReclaimMetadata(attempt) = kind {
        control::require_reclaim_metadata_publication_at(tr, serial, attempt, index).await?;
    }
    if let IndexKind::ReclaimRecovery(attempt) = kind {
        control::require_reclaim_metadata_resolution_at(tr, serial, attempt, index).await?;
    }
    #[cfg(feature = "fdb")]
    if let IndexKind::DeferredCheckpoint(operation) = kind {
        require_deferred_checkpoint_history_at(tr, index, operation).await?;
    }
    #[cfg(feature = "fdb")]
    if let IndexKind::DeferredMaintenance(operation) = kind {
        reservation::require_deferred_maintenance_history_at(tr, index, operation).await?;
    }
    Ok((kind, index))
}

fn encode_record(previous: ActiveIndexIdentity, current: ActiveIndexIdentity) -> Vec<u8> {
    let mut out = Vec::with_capacity(RECORD_LEN);
    out.push(1);
    encode_index(&mut out, previous);
    encode_index(&mut out, current);
    out
}

fn decode_record(volume: Uuid, bytes: &[u8]) -> Result<(ActiveIndexIdentity, ActiveIndexIdentity)> {
    if bytes.len() != RECORD_LEN || (!matches!(bytes[0], 1 | 2) && !matches!(bytes[0], 3..=5)) {
        return Err(CatalogError::Corrupt("活动卷索引记录版本或长度"));
    }
    let previous = decode_index(volume, &bytes[1..1 + INDEX_LEN])?;
    let current = decode_index(volume, &bytes[1 + INDEX_LEN..])?;
    if previous.generation.checked_add(1) != Some(current.generation) {
        return Err(CatalogError::Corrupt("活动卷索引代数不连续"));
    }
    Ok((previous, current))
}

fn require_after_baseline(
    baseline: ActiveIndexIdentity,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
) -> Result<()> {
    if previous.generation < baseline.generation
        || (previous.generation == baseline.generation && previous != baseline)
        || current.generation <= baseline.generation
    {
        return Err(CatalogError::Corrupt("活动卷索引早于或偏离导入基线"));
    }
    Ok(())
}

async fn active_baseline(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<(Uuid, VolumeScan, ActiveIndexIdentity)> {
    let placement = control::verified_placement(tr, volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.library_serial != serial {
        return Err(CatalogError::Invalid("活动卷与带库序列号不一致"));
    }
    let scan = require_volume_ready(tr, volume, None).await?;
    let ready = tr
        .get(&ready_volume_key(volume), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let (ready_scan, ready_serial) = decode_ready_volume(&ready)?;
    if ready_scan != scan || ready_serial != serial {
        return Err(CatalogError::Corrupt("活动卷就绪扫描带库序列号不一致"));
    }
    Ok((
        placement.namespace,
        scan,
        index_evidence::require_identity(tr, volume, scan)
            .await?
            .head()
            .into(),
    ))
}

pub(super) async fn observed_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<(VolumeScan, ActiveIndexIdentity)> {
    let head = observed_head_at(tr, serial, volume).await?;
    Ok((head.scan, head.index))
}

/// A plain import or an ordinary DP update is not evidence about IP.
/// The validated deferred history includes the original IP digest or
/// a separate checked catch-up. The caller must also check live debt.
pub(super) async fn unload_head_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<(VolumeScan, ActiveIndexIdentity, bool)> {
    let head = observed_head_at(tr, serial, volume).await?;
    if head.index.incremental {
        return Err(CatalogError::PoolBusy);
    }
    let deferred = matches!(
        head.kind,
        Some(IndexKind::DeferredCheckpoint(_) | IndexKind::DeferredMaintenance(_))
    );
    Ok((head.scan, head.index, deferred))
}

pub(super) async fn observed_index_with_namespace_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<(Uuid, ActiveIndexIdentity)> {
    let head = observed_head_at(tr, serial, volume).await?;
    Ok((head.namespace, head.index))
}

struct ObservedHead {
    namespace: Uuid,
    scan: VolumeScan,
    index: ActiveIndexIdentity,
    kind: Option<IndexKind>,
}

async fn observed_head_at(tr: &Transaction, serial: &str, volume: Uuid) -> Result<ObservedHead> {
    let (namespace, scan, baseline) = active_baseline(tr, serial, volume).await?;
    let Some(value) = tr.get(&observed_key(volume), false).await? else {
        return Ok(ObservedHead {
            namespace,
            scan,
            index: baseline,
            kind: None,
        });
    };
    let (kind, index) = validate_observed_head_at(tr, serial, baseline, &value).await?;
    Ok(ObservedHead {
        namespace,
        scan,
        index,
        kind: Some(kind),
    })
}

async fn validate_observed_head_at(
    tr: &Transaction,
    serial: &str,
    baseline: ActiveIndexIdentity,
    value: &[u8],
) -> Result<(IndexKind, ActiveIndexIdentity)> {
    let volume = baseline.volume_uuid;
    let (previous, current) = decode_record(volume, value)?;
    require_after_baseline(baseline, previous, current)?;
    let (kind, index) = history_at(tr, serial, volume, current.generation).await?;
    if index != current {
        return Err(CatalogError::Corrupt("活动卷最新代数与索引身份不一致"));
    }
    if let IndexKind::DeferredCheckpoint(operation) = kind {
        if matches!(value[0], 4 | 5) {
            return Err(CatalogError::Corrupt("DP Full 正文检查点游标不同"));
        }
        if !current.incremental || value[0] == 2 {
            let history = deferred_checkpoint_history_at(tr, current)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if history.operation != operation
                || (history.ip_sha == [0; 32]) != matches!(value[0], 2 | 3)
            {
                return Err(CatalogError::Corrupt("DP Full 原检查点与 IP 欠账游标不同"));
            }
        }
    } else if matches!(kind, IndexKind::DeferredMaintenance(_)) {
        #[cfg(feature = "fdb")]
        if reservation::deferred_maintenance_retains_ip_at(tr, current).await?
            != matches!(value[0], 4 | 5)
            || matches!(value[0], 2 | 3)
        {
            return Err(CatalogError::Corrupt("DP Full 维护历史与 IP 欠账游标不同"));
        }
    } else if matches!(value[0], 2..=5) {
        return Err(CatalogError::Corrupt("DP Full 欠账游标缺少原检查点"));
    }
    #[cfg(feature = "fdb")]
    if matches!(value[0], 3 | 5) {
        reservation::require_deferred_ip_catchup_at(tr, current).await?;
    }
    Ok((kind, current))
}

/// Raw current observation and original/current generation rows, from the
/// caller's single read version. Keep the key construction in this module.
pub(super) async fn body_layout_snapshot_rows_at(
    tr: &Transaction,
    serial: &str,
    source: ActiveIndexIdentity,
) -> Result<Vec<(Vec<u8>, Option<Vec<u8>>)>> {
    let (_, current) = observed_at(tr, serial, source.volume_uuid).await?;
    let mut keys = vec![
        observed_key(source.volume_uuid),
        generation_key(source.volume_uuid, source.generation),
        generation_key(source.volume_uuid, current.generation),
    ];
    keys.sort();
    keys.dedup();
    let mut rows = Vec::with_capacity(keys.len());
    for key in keys {
        let value = tr.get(&key, false).await?;
        if value.as_ref().is_some_and(|value| value.len() > 100_000) {
            return Err(CatalogError::Corrupt("正文布局卷观察快照值过长"));
        }
        rows.push((key, value.map(|value| value.to_vec())));
    }
    Ok(rows)
}

fn file_count_key(volume: Uuid, generation: u64) -> Vec<u8> {
    let mut key = generation_key(volume, generation);
    key.push(b'f');
    key
}

// The source and each observed S4 generation carry their exact file count.
// Missing current records fail closed; old counts are never guessed or reused.
pub(super) async fn file_count_at(tr: &Transaction, serial: &str, volume: Uuid) -> Result<u64> {
    let (scan, index) = observed_at(tr, serial, volume).await?;
    if index.generation == scan.generation {
        return index_evidence::require_source_file_count(tr, volume, scan).await;
    }
    stored_file_count_at(tr, index)
        .await?
        .ok_or(CatalogError::Incomplete)
}

pub(super) async fn stored_file_count_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
) -> Result<Option<u64>> {
    let Some(raw) = tr
        .get(&file_count_key(index.volume_uuid, index.generation), false)
        .await?
    else {
        return Ok(None);
    };
    if raw.len() != 41 || raw[0] != 1 || raw[1..33] != index.sha256 {
        return Err(CatalogError::Corrupt("卷文件数与已观察索引摘要不符"));
    }
    Ok(Some(read_u64(&raw[33..41])))
}
fn encode_file_count(index: ActiveIndexIdentity, count: u64) -> Vec<u8> {
    [
        &[1],
        index.sha256.as_slice(),
        count.to_be_bytes().as_slice(),
    ]
    .concat()
}

fn deferred_completed_key(index: ActiveIndexIdentity) -> Vec<u8> {
    let mut key = generation_key(index.volume_uuid, index.generation);
    key.push(b'd');
    key
}

/// The experimental original-group checkpoint paths require an unoccupied
/// next generation before enabling physical mutations. Check raw keys because
/// even a malformed row must fence the original attempt.
#[cfg(feature = "fdb")]
pub(super) fn checkpoint_target_keys(previous: ActiveIndexIdentity) -> Result<[Vec<u8>; 3]> {
    let mut target = previous;
    target.generation = target
        .generation
        .checked_add(1)
        .ok_or(CatalogError::Invalid("延迟索引目标代次溢出"))?;
    Ok([
        generation_key(target.volume_uuid, target.generation),
        file_count_key(target.volume_uuid, target.generation),
        deferred_completed_key(target),
    ])
}

#[cfg(feature = "fdb")]
pub(super) async fn require_checkpoint_target_unoccupied_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
) -> Result<()> {
    for key in checkpoint_target_keys(previous)? {
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::Corrupt("延迟索引目标历史已被占用"));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeferredCheckpointHistory {
    pub operation: Uuid,
    pub namespace: Uuid,
    pub request_epoch: u64,
    pub scan: Uuid,
    pub source_proof: [u8; 32],
    pub plan_sha: [u8; 32],
    pub ip_sha: [u8; 32],
    pub index: ActiveIndexIdentity,
    pub file_count: u64,
}

impl DeferredCheckpointHistory {
    fn encode(&self) -> Result<Vec<u8>> {
        use sha2::{Digest, Sha256};
        if self.operation.is_nil()
            || self.namespace.is_nil()
            || self.scan.is_nil()
            || self.request_epoch == 0
            || self.file_count == 0
            || self.source_proof == [0; 32]
            || self.plan_sha == [0; 32]
            || (self.index.incremental && self.ip_sha != [0; 32])
            || !valid_index(self.index.volume_uuid, self.index)
        {
            return Err(CatalogError::Invalid("延迟索引检查点原结清记录无效"));
        }
        let mut payload = vec![1];
        payload.extend_from_slice(self.operation.as_bytes());
        payload.extend_from_slice(self.namespace.as_bytes());
        payload.extend_from_slice(&self.request_epoch.to_be_bytes());
        payload.extend_from_slice(self.scan.as_bytes());
        payload.extend_from_slice(&self.source_proof);
        payload.extend_from_slice(&self.plan_sha);
        payload.extend_from_slice(&self.ip_sha);
        encode_index(&mut payload, self.index);
        payload.extend_from_slice(&self.file_count.to_be_bytes());
        let mut raw = Sha256::new()
            .chain_update(b"tape-rs/deferred-checkpoint-complete/1")
            .chain_update(deferred_completed_key(self.index))
            .chain_update(&payload)
            .finalize()
            .to_vec();
        raw.extend_from_slice(&payload);
        Ok(raw)
    }
    fn decode(index: ActiveIndexIdentity, raw: &[u8]) -> Result<Self> {
        let corrupt = || CatalogError::Corrupt("延迟索引检查点结清记录无效");
        if raw.len() != 243 || raw[32] != 1 {
            return Err(corrupt());
        }
        let history = Self {
            operation: uuid_from(&raw[33..49])?,
            namespace: uuid_from(&raw[49..65])?,
            request_epoch: read_u64(&raw[65..73]),
            scan: uuid_from(&raw[73..89])?,
            source_proof: raw[89..121].try_into().expect("fixed source proof"),
            plan_sha: raw[121..153].try_into().expect("fixed plan hash"),
            ip_sha: raw[153..185].try_into().expect("fixed IP hash"),
            index: decode_index(index.volume_uuid, &raw[185..235])?,
            file_count: read_u64(&raw[235..243]),
        };
        if history.index != index || history.encode()? != raw {
            return Err(corrupt());
        }
        Ok(history)
    }
}

pub(super) async fn deferred_checkpoint_history_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
) -> Result<Option<DeferredCheckpointHistory>> {
    tr.get(&deferred_completed_key(index), false)
        .await?
        .map(|raw| DeferredCheckpointHistory::decode(index, &raw))
        .transpose()
}

#[cfg(feature = "fdb")]
async fn require_deferred_checkpoint_history_at(
    tr: &Transaction,
    index: ActiveIndexIdentity,
    operation: Uuid,
) -> Result<()> {
    let history = deferred_checkpoint_history_at(tr, index)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if history.operation != operation
        || stored_file_count_at(tr, index).await? != Some(history.file_count)
    {
        return Err(CatalogError::Corrupt("延迟索引历史与原结清记录不同"));
    }
    reservation::require_history_plan_at(tr, &history).await?;
    Ok(())
}

#[cfg(feature = "fdb")]
pub(super) async fn record_deferred_checkpoint_at(
    tr: &Transaction,
    serial: &str,
    previous: ActiveIndexIdentity,
    history: &DeferredCheckpointHistory,
    added_files: u64,
) -> Result<()> {
    let (scan, current) = observed_at(tr, serial, previous.volume_uuid).await?;
    if current != previous
        || scan.id != history.scan
        || history.index.volume_uuid != previous.volume_uuid
        || previous.generation.checked_add(1) != Some(history.index.generation)
        || previous.location.partition != history.index.location.partition
        || previous.location.start_block >= history.index.location.start_block
        || recovery_active(tr, previous.volume_uuid).await?
        || deferred_ip_debt_at(tr, previous.volume_uuid)
            .await?
            .is_some_and(|debt| debt != previous)
        || file_count_at(tr, serial, previous.volume_uuid)
            .await?
            .checked_add(added_files)
            != Some(history.file_count)
    {
        return Err(CatalogError::Invalid("延迟索引结清基线、代次或文件数不同"));
    }
    if tr
        .get(
            &generation_key(history.index.volume_uuid, history.index.generation),
            false,
        )
        .await?
        .is_some()
        || stored_file_count_at(tr, history.index).await?.is_some()
        || deferred_checkpoint_history_at(tr, history.index)
            .await?
            .is_some()
    {
        return Err(CatalogError::Corrupt("延迟索引目标历史已被占用"));
    }
    let raw = history.encode()?;
    if history.ip_sha == [0; 32] {
        let mut debt = Vec::new();
        encode_index(&mut debt, history.index);
        tr.set(&deferred_ip_debt_key(history.index.volume_uuid), &debt);
    } else {
        unload::record_pair_at(tr, serial, scan.id, history.index).await?;
        tr.clear(&deferred_ip_debt_key(history.index.volume_uuid));
    }
    tr.set(&deferred_completed_key(history.index), &raw);
    tr.set(
        &file_count_key(history.index.volume_uuid, history.index.generation),
        &encode_file_count(history.index, history.file_count),
    );
    let mut observation = encode_record(previous, history.index);
    let previous_versioned_debt = tr
        .get(&observed_key(previous.volume_uuid), false)
        .await?
        .is_some_and(|raw| matches!(raw.first(), Some(2 | 4)));
    if history.ip_sha == [0; 32] && (!history.index.incremental || previous_versioned_debt) {
        // Retain the new cursor through subsequent increments until IP is
        // settled. Older executors cannot mistake this volume for legacy debt.
        observation[0] = 2;
    }
    tr.set(&observed_key(previous.volume_uuid), &observation);
    tr.set(
        &generation_key(history.index.volume_uuid, history.index.generation),
        &encode_history(
            IndexKind::DeferredCheckpoint(history.operation),
            history.index,
        ),
    );
    Ok(())
}

#[cfg(feature = "fdb")]
pub(super) fn deferred_maintenance_history_key(index: ActiveIndexIdentity) -> Vec<u8> {
    let mut key = generation_key(index.volume_uuid, index.generation);
    key.push(b'm');
    key
}

#[cfg(feature = "fdb")]
pub(super) fn deferred_ip_catchup_history_key(index: ActiveIndexIdentity) -> Vec<u8> {
    let mut key = deferred_maintenance_history_key(index);
    key.push(b'i');
    key
}

#[cfg(feature = "fdb")]
pub(super) async fn record_deferred_maintenance_at(
    tr: &Transaction,
    serial: &str,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    operation: Uuid,
    scan_id: Uuid,
    file_count: u64,
    raw: &[u8],
    ip_catchup: bool,
    dp_only: bool,
) -> Result<()> {
    let history_key = if ip_catchup
        && tr
            .get(&deferred_maintenance_history_key(current), false)
            .await?
            .is_some()
    {
        deferred_ip_catchup_history_key(current)
    } else {
        deferred_maintenance_history_key(current)
    };
    let (scan, observed) = observed_at(tr, serial, previous.volume_uuid).await?;
    if (ip_catchup && dp_only)
        || observed != previous
        || scan.id != scan_id
        || deferred_ip_debt_at(tr, previous.volume_uuid).await? != Some(previous)
        || tr
            .get(&deferred_maintenance_key(previous.volume_uuid), false)
            .await?
            .as_deref()
            != Some(raw)
        || tr
            .get(&recovery_key(previous.volume_uuid), false)
            .await?
            .is_some()
        || current.incremental
        || current.volume_uuid != previous.volume_uuid
        || current.location.partition != previous.location.partition
        || (ip_catchup && previous != current)
        || (!ip_catchup
            && (current.location.start_block <= previous.location.start_block
                || previous.generation.checked_add(1) != Some(current.generation)
                || tr
                    .get(
                        &generation_key(current.volume_uuid, current.generation),
                        false,
                    )
                    .await?
                    .is_some()
                || stored_file_count_at(tr, current).await?.is_some()))
        || file_count_at(tr, serial, current.volume_uuid).await? != file_count
        || tr.get(&history_key, false).await?.is_some()
    {
        return Err(CatalogError::Incomplete);
    }
    tr.set(&history_key, raw);
    if !dp_only {
        unload::record_pair_at(tr, serial, scan.id, current).await?;
    }
    if ip_catchup {
        let key = observed_key(current.volume_uuid);
        let mut observation = tr
            .get(&key, false)
            .await?
            .ok_or(CatalogError::Incomplete)?
            .to_vec();
        if !matches!(observation[0], 2 | 4) {
            return Err(CatalogError::Corrupt("IP 追平缺少原 DP Full 欠账游标"));
        }
        observation[0] = if observation[0] == 4 { 5 } else { 3 };
        tr.set(&key, &observation);
        tr.clear(&deferred_ip_debt_key(current.volume_uuid));
        tr.clear(&deferred_maintenance_key(current.volume_uuid));
        return Ok(());
    }
    tr.set(
        &file_count_key(current.volume_uuid, current.generation),
        &encode_file_count(current, file_count),
    );
    let mut observation = encode_record(previous, current);
    if dp_only {
        observation[0] = 4;
        let mut debt = Vec::new();
        encode_index(&mut debt, current);
        tr.set(&deferred_ip_debt_key(current.volume_uuid), &debt);
    } else {
        tr.clear(&deferred_ip_debt_key(current.volume_uuid));
    }
    tr.set(&observed_key(current.volume_uuid), &observation);
    tr.set(
        &generation_key(current.volume_uuid, current.generation),
        &encode_history(IndexKind::DeferredMaintenance(operation), current),
    );
    tr.clear(&deferred_maintenance_key(current.volume_uuid));
    Ok(())
}

/// The caller already checked the Active route and owner in this transaction.
/// Return None for a receipt bound to an obsolete import scan or placement.
pub(super) async fn request_current_index(
    tr: &Transaction,
    receipt: &CommitReceipt,
) -> Result<Option<ActiveIndexIdentity>> {
    let placement = control::verified_placement(tr, receipt.volume_id)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.namespace != receipt.namespace
        || placement.library_serial != receipt.library_serial
    {
        return Ok(None);
    }
    let (scan, current) = observed_at(tr, &receipt.library_serial, receipt.volume_id).await?;
    Ok((scan.id == receipt.volume_scan_id).then_some(current))
}

/// Resolve the immutable batch proof at one observed generation using the
/// caller's FDB read version. An unobserved generation is not a tape commit.
pub(super) async fn observed_batch_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    generation: u64,
) -> Result<Option<(Uuid, ActiveIndexIdentity)>> {
    Ok(
        match observed_history_at(tr, serial, volume, generation).await? {
            Some((IndexKind::FileBatch(id), index)) => {
                active_batch::require_stored_checkpoint_at(tr, id, index, None).await?;
                Some((id, index))
            }
            _ => None,
        },
    )
}

/// Completed batches may predate a re-import of their exact index. The
/// immutable history remains valid at the new baseline only when the full
/// physical identity matches the imported source, not merely its generation.
pub(super) async fn observed_completed_batch_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    generation: u64,
) -> Result<Option<(Uuid, ActiveIndexIdentity)>> {
    let (scan, _) = observed_at(tr, serial, volume).await?;
    if generation != scan.generation {
        return observed_batch_at(tr, serial, volume, generation).await;
    }
    let (_, _, baseline) = active_baseline(tr, serial, volume).await?;
    let (kind, index) = history_at(tr, serial, volume, generation).await?;
    if index != baseline {
        return Err(CatalogError::Corrupt("已完成批次与导入基线索引身份不一致"));
    }
    Ok(match kind {
        IndexKind::FileBatch(id) => {
            active_batch::require_stored_checkpoint_at(tr, id, index, None).await?;
            Some((id, index))
        }
        _ => None,
    })
}

/// Readable copy sources include typed node S4, but never turn them into a
/// sealed file batch or accept generic empty recovery as a new file source.
pub(super) async fn observed_copy_index_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    generation: u64,
) -> Result<Option<ActiveIndexIdentity>> {
    Ok(
        match observed_history_at(tr, serial, volume, generation).await? {
            Some((
                IndexKind::FileBatch(_)
                | IndexKind::NodeMutation(_)
                | IndexKind::NodeRename(_)
                | IndexKind::ReclaimMetadata(_)
                | IndexKind::DeferredCheckpoint(_),
                index,
            )) => Some(index),
            Some((IndexKind::ReclaimRecovery(attempt), index)) => {
                if control::require_reclaim_metadata_resolution_commit_at(
                    tr, serial, attempt, index,
                )
                .await?
                {
                    Some(index)
                } else {
                    None
                }
            }
            _ => None,
        },
    )
}

/// A deferred body proves its exact original physical baseline independently
/// of which operation established that index. Maintenance and recovery can
/// therefore be valid append baselines without becoming new file sources.
#[cfg(feature = "fdb")]
pub(super) async fn observed_deferred_base_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    generation: u64,
) -> Result<Option<ActiveIndexIdentity>> {
    Ok(observed_history_at(tr, serial, volume, generation)
        .await?
        .map(|(_, index)| index))
}

async fn observed_history_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    generation: u64,
) -> Result<Option<(IndexKind, ActiveIndexIdentity)>> {
    let head = observed_head_at(tr, serial, volume).await?;
    if generation <= head.scan.generation || generation > head.index.generation {
        return Ok(None);
    }
    if generation == head.index.generation {
        // The same transaction has already verified this exact typed row,
        // including any proof required by its publication kind.
        #[cfg(feature = "hardware-fault-tests")]
        log::trace!("复用活动卷当前历史 volume={volume} generation={generation}");
        return Ok(head.kind.map(|kind| (kind, head.index)));
    }
    history_at(tr, serial, volume, generation).await.map(Some)
}

/// The reclaim publisher calls this after validating live media evidence and
/// all reads/encodings. These sets must have no fallible work afterward.
pub(super) fn set_reclaim_observation_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    attempt: Uuid,
    file_count: u64,
) {
    set_node_index_at(
        tr,
        previous,
        current,
        IndexKind::ReclaimMetadata(attempt),
        file_count,
    );
}

pub(super) fn set_reclaim_recovery_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    attempt: Uuid,
    file_count: u64,
) {
    set_node_index_at(
        tr,
        previous,
        current,
        IndexKind::ReclaimRecovery(attempt),
        file_count,
    );
}

pub(super) async fn require_empty_generation(
    tr: &Transaction,
    volume: Uuid,
    generation: u64,
) -> Result<()> {
    if tr
        .get(&generation_key(volume, generation), false)
        .await?
        .is_some()
        || tr
            .get(&file_count_key(volume, generation), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::Corrupt(
            "新活动卷代次已有索引或计数，不得覆盖",
        ));
    }
    Ok(())
}

pub(super) fn set_node_observation_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    attempt: Uuid,
    file_count: u64,
) {
    set_node_index_at(
        tr,
        previous,
        current,
        IndexKind::NodeMutation(attempt),
        file_count,
    );
}

pub(super) fn set_rename_observation_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    intent: Uuid,
    file_count: u64,
) {
    set_node_index_at(
        tr,
        previous,
        current,
        IndexKind::NodeRename(intent),
        file_count,
    );
}

pub(super) fn set_rename_discard_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    intent: Uuid,
    file_count: u64,
) {
    set_node_index_at(
        tr,
        previous,
        current,
        IndexKind::NodeRenameDiscard(intent),
        file_count,
    );
}

pub(super) fn set_node_discard_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    attempt: Uuid,
    file_count: u64,
) {
    set_node_index_at(
        tr,
        previous,
        current,
        IndexKind::NodeDiscard(attempt),
        file_count,
    );
}

fn set_node_index_at(
    tr: &Transaction,
    previous: ActiveIndexIdentity,
    current: ActiveIndexIdentity,
    kind: IndexKind,
    file_count: u64,
) {
    let volume = current.volume_uuid;
    tr.set(
        &file_count_key(volume, current.generation),
        &encode_file_count(current, file_count),
    );
    tr.set(&observed_key(volume), &encode_record(previous, current));
    tr.set(
        &generation_key(volume, current.generation),
        &encode_history(kind, current),
    );
}

fn loaded_fence(epoch: u64, barcode: &str) -> ReadCatalogFence<'_> {
    if volume_write_binding::is_drive_epoch(epoch) {
        ReadCatalogFence::Writing(epoch, barcode)
    } else {
        ReadCatalogFence::Library(epoch)
    }
}

impl ManagedCatalog {
    /// Read-only, owner-fenced evidence for deferring an unexplained clean
    /// medium. Any pending write/recovery/rename keeps the strict recovery path.
    pub(crate) async fn may_defer_unobserved_media(
        &self,
        serial: &str,
        owner: u64,
        observed: ActiveIndexIdentity,
        current: ActiveIndexIdentity,
    ) -> Result<bool> {
        let route = self
            .active_library_route(serial)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if observed.volume_uuid != current.volume_uuid {
            return Err(CatalogError::Incomplete);
        }
        let tr = self.db.create_trx()?;
        let namespace = volume_write_binding::require_for_route(
            &tr,
            serial,
            route,
            owner,
            observed.volume_uuid,
        )
        .await?;
        let placement = control::verified_placement(&tr, observed.volume_uuid)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.library_serial != serial
            || placement.namespace != namespace
            || observed_at(&tr, serial, observed.volume_uuid).await?.1 != observed
        {
            return Err(CatalogError::Incomplete);
        }
        let volume = observed.volume_uuid;
        let next = observed
            .generation
            .checked_add(1)
            .ok_or(CatalogError::Invalid("卷代数溢出"))?;
        let mut pool_hold = control::node_hold_prefix(namespace);
        pool_hold.extend_from_slice(placement.pool_id.as_bytes());
        if recovery_active(&tr, volume).await?
            || tr.get(&pool_hold, false).await?.is_some()
            || tr
                .get(&control::node_attempts::volume_key(volume), false)
                .await?
                .is_some()
            || requests::prefix_has_rows(&tr, &reservation::volume_prefix(volume, next)).await?
            || requests::prefix_has_rows(&tr, &reservation::upgraded_prefix(volume, next)).await?
        {
            return Ok(false);
        }
        for generation in [next, current.generation] {
            // Completed history at/before the observed head is not pending work.
            if generation <= observed.generation {
                continue;
            }
            if tr
                .get(&active_batch::batch_key(volume, generation), false)
                .await?
                .is_some()
                || tr
                    .get(&active_batch::prepared_batch_key(volume, generation), false)
                    .await?
                    .is_some()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub async fn active_volume_file_count(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        volume: Uuid,
    ) -> Result<u64> {
        let tr = self.db.create_trx()?;
        Self::active_volume_file_count_at(&tr, serial, route, owner, volume).await
    }

    async fn active_volume_file_count_at(
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        volume: Uuid,
    ) -> Result<u64> {
        let ns = volume_write_binding::require_for_route(tr, serial, route, owner, volume).await?;
        let placement = control::verified_placement(tr, volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != ns || placement.library_serial != serial {
            return Err(CatalogError::Invalid("文件数卷与带库作用域不符"));
        }
        file_count_at(tr, serial, volume).await
    }

    /// One read version for the group decision. Reservation still checks the
    /// writer and physical head again before issuing any body commands.
    pub(crate) async fn loaded_write_group_inputs(
        &self,
        serial: &str,
        barcode: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
        pool: Uuid,
    ) -> Result<Option<(ActiveLoadedVolumeHead, u64, u64)>> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let fence = loaded_fence(epoch, barcode);
        let (head, policy, count) = tokio::join!(
            async {
                let ns = fence.namespace(&tr, serial, route).await?;
                Self::loaded_volume_head_at(&tr, serial, barcode, ns, fence).await
            },
            Self::active_pool_for_route_at(&tr, serial, route, pool),
            Self::active_volume_file_count_at(&tr, serial, route, epoch, volume)
        );
        let Some(head) = head?
            .filter(|h| h.volume_id == volume && h.pool_id == pool && h.online && !h.blacklisted)
        else {
            return Ok(None);
        };
        let Some(policy) = policy? else {
            return Ok(None);
        };
        Ok(Some((head, policy.file_limit, count?)))
    }

    /// Resolve loaded-tape placement and the observed DP head from one FDB
    /// read version, after verifying the exact route and owner epoch.
    /// Unassigned, unbound and explicitly unavailable/unimported cartridges return None and must
    /// not be probed by the device executor.
    pub async fn active_loaded_volume_head(
        &self,
        serial: &str,
        barcode: &str,
        route: ActiveLibraryRoute,
        owner_epoch: u64,
    ) -> Result<Option<ActiveLoadedVolumeHead>> {
        let fence = loaded_fence(owner_epoch, barcode);
        self.active_loaded_volume_head_with_fence(serial, barcode, route, fence)
            .await
    }

    pub(crate) async fn active_loaded_volume_head_with_fence(
        &self,
        serial: &str,
        barcode: &str,
        route: ActiveLibraryRoute,
        fence: ReadCatalogFence<'_>,
    ) -> Result<Option<ActiveLoadedVolumeHead>> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let namespace = fence.namespace(&tr, serial, route).await?;
        Self::loaded_volume_head_at(&tr, serial, barcode, namespace, fence).await
    }

    pub(super) async fn loaded_volume_head_at(
        tr: &Transaction,
        serial: &str,
        barcode: &str,
        namespace: Uuid,
        fence: ReadCatalogFence<'_>,
    ) -> Result<Option<ActiveLoadedVolumeHead>> {
        let Some(assignment) = Self::verified_assignment(tr, serial, barcode).await? else {
            return Ok(None);
        };
        if assignment.namespace != namespace {
            return Err(CatalogError::Corrupt("已装载磁带与活动带库命名空间不一致"));
        }
        let Some(volume_id) = assignment.volume_id else {
            return Ok(None);
        };
        fence.require_volume(volume_id)?;
        if let Some(unavailable) = tr
            .get(&unavailable_volume_key(namespace, volume_id), false)
            .await?
        {
            if !unavailable.is_empty() {
                return Err(CatalogError::Corrupt("未就绪卷标记字段无效"));
            }
            if tr.get(&ready_volume_key(volume_id), false).await?.is_none() {
                // A successful assign has a bound physical identity but no
                // imported baseline yet. It must not prevent other tapes or
                // management jobs from recovering on an owner takeover.
                control::verified_placement(tr, volume_id)
                    .await?
                    .ok_or(CatalogError::Corrupt("未导入卷缺少分配放置证明"))?;
                return Ok(None);
            }
        }
        let (_, index) = observed_at(tr, serial, volume_id).await?;
        Ok(Some(ActiveLoadedVolumeHead {
            volume_id,
            pool_id: assignment.pool_id,
            index,
            policy_revision: assignment.revision,
            online: assignment.online,
            blacklisted: assignment.blacklisted,
        }))
    }

    /// Bind every predecessor consumed by disk-backed media replay to an
    /// immutable FDB identity at the current owner's single read version.
    /// This never authorizes an unobserved or pre-import history construct.
    pub async fn verify_active_index_predecessors(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner_epoch: u64,
        head: ActiveIndexIdentity,
        predecessors: &[ActiveIndexIdentity],
    ) -> Result<()> {
        self.verify_active_index_predecessors_with_fence(
            serial,
            route,
            ReadCatalogFence::Library(owner_epoch),
            head,
            predecessors,
        )
        .await
    }

    pub(crate) async fn verify_active_index_predecessors_with_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        fence: ReadCatalogFence<'_>,
        head: ActiveIndexIdentity,
        predecessors: &[ActiveIndexIdentity],
    ) -> Result<()> {
        control::validate_physical_serial(serial)?;
        if predecessors.len() > 64 || head.incremental == predecessors.is_empty() {
            return Err(CatalogError::Invalid("活动索引前驱数量或类型不符"));
        }
        let tr = self.db.create_trx()?;
        let namespace = fence.namespace(&tr, serial, route).await?;
        fence.require_volume(head.volume_uuid)?;
        let placement = control::verified_placement(&tr, head.volume_uuid)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace || placement.library_serial != serial {
            return Err(CatalogError::Corrupt("活动索引重放卷与带库路由不一致"));
        }
        let (_, current) = observed_at(&tr, serial, head.volume_uuid).await?;
        if current != head {
            return Err(CatalogError::Incomplete);
        }
        let (_, scan, baseline) = active_baseline(&tr, serial, head.volume_uuid).await?;
        let source = index_evidence::require_identity(&tr, head.volume_uuid, scan).await?;
        let mut successor = head;
        for (offset, predecessor) in predecessors.iter().enumerate() {
            if predecessor.volume_uuid != head.volume_uuid
                || predecessor.location.partition != head.location.partition
                || predecessor.location.start_block >= successor.location.start_block
                || predecessor.generation >= successor.generation
                || predecessor.incremental != (offset + 1 != predecessors.len())
            {
                return Err(CatalogError::Invalid("活动索引前驱顺序或身份不符"));
            }
            let recorded = if predecessor.generation == baseline.generation {
                baseline
            } else {
                if predecessor.generation < baseline.generation {
                    source
                        .predecessors()
                        .iter()
                        .find(|index| index.generation == predecessor.generation)
                        .copied()
                        .ok_or(CatalogError::Incomplete)?
                        .into()
                } else {
                    history_at(&tr, serial, head.volume_uuid, predecessor.generation)
                        .await?
                        .1
                }
            };
            if recorded != *predecessor {
                return Err(CatalogError::Corrupt("介质重放前驱与 FDB 索引身份不符"));
            }
            successor = *predecessor;
        }
        Ok(())
    }

    /// Read the latest observed committed index. It is a recovery cursor, not
    /// a file read plan; the import scan and file heads remain unchanged.
    pub async fn observed_active_volume_index(
        &self,
        serial: &str,
        volume: Uuid,
    ) -> Result<ActiveIndexIdentity> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let namespace = routing::require_active_namespace(&tr, serial).await?;
        let placement = control::verified_placement(&tr, volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace {
            return Err(CatalogError::Invalid("活动卷与活动命名空间不一致"));
        }
        let (_, current) = observed_at(&tr, serial, volume).await?;
        Ok(current)
    }

    /// Look up a durable index identity for an older Active copy. The import
    /// baseline remains in its immutable source record; each later generation
    /// has a separate immutable record. This is recovery evidence only, not a
    /// file read plan or proof that a local extent cache is available.
    pub async fn observed_active_volume_generation(
        &self,
        serial: &str,
        volume: Uuid,
        generation: u64,
    ) -> Result<Option<ActiveIndexIdentity>> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let namespace = routing::require_active_namespace(&tr, serial).await?;
        let placement = control::verified_placement(&tr, volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != namespace {
            return Err(CatalogError::Invalid("活动卷与活动命名空间不一致"));
        }
        let (_, _, baseline) = active_baseline(&tr, serial, volume).await?;
        if generation < baseline.generation {
            return Ok(None);
        }
        let latest = tr.get(&observed_key(volume), false).await?;
        // The IP-catchup cursor must be verified in this read version even
        // when recovering an older physical index or the import baseline.
        if let Some(raw) = latest
            .as_ref()
            .filter(|raw| matches!(raw.first(), Some(3..=5)))
        {
            let (_, current) = validate_observed_head_at(&tr, serial, baseline, raw).await?;
            if generation == current.generation {
                return Ok(Some(current));
            }
        }
        if generation == baseline.generation {
            return Ok(Some(baseline));
        }
        let Some(latest) = latest else {
            return Ok(None);
        };
        let (previous, current) = decode_record(volume, &latest)?;
        require_after_baseline(baseline, previous, current)?;
        if generation > current.generation {
            return Ok(None);
        }
        let (_, index) = history_at(&tr, serial, volume, generation).await?;
        if index.generation != generation || (generation == current.generation && index != current)
        {
            return Err(CatalogError::Corrupt("活动卷历史代数与最新游标不一致"));
        }
        Ok(Some(index))
    }

    /// Record an already successful LTFS commit after device PR verification.
    /// This does not publish any file: a later runtime batch must reconcile
    /// and atomically publish the media delta with its logical head/copy rows.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_active_volume_index(
        &self,
        serial: &str,
        owner_epoch: u64,
        volume: Uuid,
        batch_id: Uuid,
        previous: ActiveIndexIdentity,
        current: ActiveIndexIdentity,
        file_count: u64,
    ) -> Result<ActiveIndexOutcome> {
        self.record_active_volume_index_with_tail(
            serial,
            owner_epoch,
            volume,
            batch_id,
            previous,
            current,
            file_count,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_active_volume_index_with_tail(
        &self,
        serial: &str,
        owner_epoch: u64,
        volume: Uuid,
        batch_id: Uuid,
        previous: ActiveIndexIdentity,
        current: ActiveIndexIdentity,
        file_count: u64,
        actual_eod: Option<u64>,
    ) -> Result<ActiveIndexOutcome> {
        self.record_active_volume_index_inner(
            serial,
            owner_epoch,
            volume,
            batch_id,
            previous,
            current,
            file_count,
            actual_eod,
            None,
        )
        .await
    }

    #[cfg(feature = "fdb")]
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn record_shared_active_volume_index(
        &self,
        serial: &str,
        owner_epoch: u64,
        volume: Uuid,
        batch_id: Uuid,
        previous: ActiveIndexIdentity,
        current: ActiveIndexIdentity,
        file_count: u64,
        eod: u64,
        pending_key: &[u8],
        pending_value: &[u8],
        history_key: &[u8],
        history_value: &[u8],
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<ActiveIndexOutcome> {
        self.record_active_volume_index_inner(
            serial,
            owner_epoch,
            volume,
            batch_id,
            previous,
            current,
            file_count,
            Some(eod),
            Some((
                pending_key,
                pending_value,
                history_key,
                history_value,
                reservation,
            )),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_active_volume_index_inner(
        &self,
        serial: &str,
        owner_epoch: u64,
        volume: Uuid,
        batch_id: Uuid,
        previous: ActiveIndexIdentity,
        current: ActiveIndexIdentity,
        file_count: u64,
        actual_eod: Option<u64>,
        shared: Option<(
            &[u8],
            &[u8],
            &[u8],
            &[u8],
            crate::scsi::reservation::ReservationKey,
        )>,
    ) -> Result<ActiveIndexOutcome> {
        control::validate_physical_serial(serial)?;
        if batch_id.is_nil()
            || !valid_index(volume, previous)
            || !valid_index(volume, current)
            || previous.generation.checked_add(1) != Some(current.generation)
        {
            return Err(CatalogError::Invalid("活动卷索引提交身份或连续代数无效"));
        }
        let observed = observed_key(volume);
        let generation = generation_key(volume, current.generation);
        self.db
            .run(|tr, _| {
                let observed = observed.clone();
                let generation = generation.clone();
                async move {
                    requests::retry_result(
                        async {
                            let placement = control::verified_placement(&tr, volume)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                            if placement.library_serial != serial {
                                return Err(CatalogError::Invalid("活动卷与带库序列号不一致"));
                            }
                            if !volume_write_binding::require_volume_owner(
                                &tr,
                                placement.namespace,
                                serial,
                                owner_epoch,
                                volume,
                            )
                            .await?
                            {
                                return Ok(ActiveIndexOutcome::StaleOwner);
                            }
                            if let Some((key, value, history_key, history_value, reservation)) =
                                shared
                            {
                                volume_write_binding::require_execution_at(
                                    &tr,
                                    placement.namespace,
                                    volume,
                                    owner_epoch,
                                )
                                .await?;
                                #[cfg(feature = "fdb")]
                                reservation::shared_records::require_shared_observation_at(
                                    &tr,
                                    key,
                                    value,
                                    history_key,
                                    history_value,
                                    previous,
                                    current,
                                    actual_eod,
                                    batch_id,
                                    owner_epoch,
                                    reservation,
                                )
                                .await?;
                                #[cfg(not(feature = "fdb"))]
                                return Err(CatalogError::PoolBusy);
                            } else {
                                reservation::require_no_deferred_at(
                                    &tr,
                                    placement.namespace,
                                    volume,
                                )
                                .await?;
                            }
                            control::node_attempts::require_no_pending_at(&tr, volume).await?;
                            let (_, scan, baseline) = active_baseline(&tr, serial, volume).await?;
                            let saved = tr.get(&observed, false).await?;
                            let observed_index = if let Some(bytes) = saved {
                                let (saved_previous, saved_current) =
                                    decode_record(volume, &bytes)?;
                                require_after_baseline(baseline, saved_previous, saved_current)?;
                                let (recorded_kind, recorded_index) =
                                    history_at(&tr, serial, volume, saved_current.generation)
                                        .await?;
                                if recorded_index != saved_current {
                                    return Err(CatalogError::Corrupt(
                                        "活动卷最新代数与索引身份不一致",
                                    ));
                                }
                                if saved_previous == previous && saved_current == current {
                                    active_batch::require_stored_checkpoint_at(
                                        &tr,
                                        batch_id,
                                        current,
                                        Some(file_count),
                                    )
                                    .await?;
                                    if tr
                                        .get(&file_count_key(volume, current.generation), false)
                                        .await?
                                        .as_deref()
                                        != Some(encode_file_count(current, file_count).as_slice())
                                    {
                                        return Err(CatalogError::Corrupt(
                                            "已观察卷文件数缺失或冲突",
                                        ));
                                    }
                                    if let Some(eod) = actual_eod {
                                        let key = volume_write_binding::append_tail_key(
                                            placement.namespace,
                                            volume,
                                        );
                                        let expected = volume_write_binding::append_tail(
                                            owner_epoch,
                                            current,
                                            eod,
                                        )?;
                                        if tr.get(&key, false).await?.as_deref()
                                            != Some(expected.as_slice())
                                        {
                                            return Err(CatalogError::Corrupt(
                                                "重放提交的卷尾缺失或冲突",
                                            ));
                                        }
                                    }
                                    return Ok(
                                        if recorded_kind == IndexKind::FileBatch(batch_id) {
                                            ActiveIndexOutcome::AlreadyRecorded
                                        } else {
                                            ActiveIndexOutcome::BatchConflict
                                        },
                                    );
                                }
                                saved_current
                            } else {
                                baseline
                            };
                            if observed_index != previous {
                                return Ok(ActiveIndexOutcome::IndexConflict);
                            }
                            if recovery_active(&tr, volume).await? {
                                return Ok(ActiveIndexOutcome::IndexConflict);
                            }
                            if tr.get(&generation, false).await?.is_some() {
                                let (existing_kind, existing_index) =
                                    history_at(&tr, serial, volume, current.generation).await?;
                                if existing_index != current {
                                    return Ok(ActiveIndexOutcome::IndexConflict);
                                }
                                if existing_kind != IndexKind::FileBatch(batch_id) {
                                    return Ok(ActiveIndexOutcome::BatchConflict);
                                }
                            }
                            if !active_batch::sealed_for_checkpoint(
                                &tr,
                                placement.namespace,
                                volume,
                                (current, file_count),
                                batch_id,
                                owner_epoch,
                                scan.id,
                            )
                            .await?
                            {
                                return Ok(ActiveIndexOutcome::BatchConflict);
                            }
                            tr.set(
                                &file_count_key(volume, current.generation),
                                &encode_file_count(current, file_count),
                            );
                            if let Some(eod) = actual_eod {
                                tr.set(
                                    &volume_write_binding::append_tail_key(
                                        placement.namespace,
                                        volume,
                                    ),
                                    &volume_write_binding::append_tail(owner_epoch, current, eod)?,
                                );
                            }
                            tr.set(&observed, &encode_record(previous, current));
                            tr.set(
                                &generation,
                                &encode_history(IndexKind::FileBatch(batch_id), current),
                            );
                            if let Some((key, _, _, _, _)) = shared {
                                tr.clear(key);
                            }
                            Ok(ActiveIndexOutcome::Recorded)
                        }
                        .await,
                    )
                }
            })
            .await?
    }

    /// Fence new admissions while a PR-holding owner reconciles an unindexed
    /// tail. The marker survives owner changes and unknown FDB outcomes.
    pub async fn begin_active_volume_recovery(
        &self,
        serial: &str,
        owner_epoch: u64,
        previous: ActiveIndexIdentity,
    ) -> Result<ActiveRecoveryOutcome> {
        control::validate_physical_serial(serial)?;
        if owner_epoch == 0 || !valid_index(previous.volume_uuid, previous) {
            return Err(CatalogError::Invalid("活动卷收尾身份无效"));
        }
        let volume = previous.volume_uuid;
        let marker = recovery_key(volume);
        let mut evidence = Vec::with_capacity(INDEX_LEN);
        encode_index(&mut evidence, previous);
        self.db
            .run(|tr, _| {
                let marker = marker.clone();
                let evidence = evidence.clone();
                async move {
                    requests::retry_result(
                        async {
                            let placement = control::verified_placement(&tr, volume)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                            if placement.library_serial != serial {
                                return Err(CatalogError::Invalid("活动卷收尾带库不一致"));
                            }
                            if !volume_write_binding::require_volume_owner(
                                &tr,
                                placement.namespace,
                                serial,
                                owner_epoch,
                                volume,
                            )
                            .await?
                            {
                                return Ok(ActiveRecoveryOutcome::StaleOwner);
                            }
                            reservation::require_no_deferred_at(&tr, placement.namespace, volume)
                                .await?;
                            control::node_attempts::require_no_pending_at(&tr, volume).await?;
                            let (_, current) = observed_at(&tr, serial, volume).await?;
                            if current != previous {
                                return Ok(ActiveRecoveryOutcome::IndexConflict);
                            }
                            let next = previous
                                .generation
                                .checked_add(1)
                                .ok_or(CatalogError::Invalid("活动卷代数溢出"))?;
                            if !active_batch::unsealed_or_absent_for_recovery(&tr, volume, next)
                                .await?
                            {
                                return Ok(ActiveRecoveryOutcome::BatchConflict);
                            }
                            if let Some(saved) = tr.get(&marker, false).await? {
                                return Ok(if saved.as_ref() == evidence {
                                    ActiveRecoveryOutcome::AlreadyBegun
                                } else {
                                    ActiveRecoveryOutcome::IndexConflict
                                });
                            }
                            tr.set(&marker, &evidence);
                            Ok(ActiveRecoveryOutcome::Begun)
                        }
                        .await,
                    )
                }
            })
            .await?
    }

    /// Complete a media-proven empty close-tail generation, or clear the gate
    /// when power loss left no persistent tail. All Q rows must be drained.
    pub async fn finish_active_volume_recovery(
        &self,
        serial: &str,
        owner_epoch: u64,
        previous: ActiveIndexIdentity,
        recovered: Option<ActiveIndexIdentity>,
    ) -> Result<ActiveRecoveryOutcome> {
        control::validate_physical_serial(serial)?;
        let volume = previous.volume_uuid;
        if owner_epoch == 0
            || !valid_index(volume, previous)
            || recovered.is_some_and(|index| {
                !valid_index(volume, index)
                    || previous.generation.checked_add(1) != Some(index.generation)
            })
        {
            return Err(CatalogError::Invalid("活动卷收尾索引身份无效"));
        }
        let marker = recovery_key(volume);
        let next = previous
            .generation
            .checked_add(1)
            .ok_or(CatalogError::Invalid("活动卷代数溢出"))?;
        let observed = observed_key(volume);
        let history = generation_key(volume, next);
        self.db
            .run(|tr, _| {
                let marker = marker.clone();
                let observed = observed.clone();
                let history = history.clone();
                async move {
                    requests::retry_result(
                        async {
                            let placement = control::verified_placement(&tr, volume)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                            if placement.library_serial != serial {
                                return Err(CatalogError::Invalid("活动卷收尾带库不一致"));
                            }
                            if !volume_write_binding::require_volume_owner(
                                &tr,
                                placement.namespace,
                                serial,
                                owner_epoch,
                                volume,
                            )
                            .await?
                            {
                                return Ok(ActiveRecoveryOutcome::StaleOwner);
                            }
                            control::node_attempts::require_no_pending_at(&tr, volume).await?;
                            let (_, current) = observed_at(&tr, serial, volume).await?;
                            if let Some(index) = recovered
                                && current == index
                            {
                                file_count_at(&tr, serial, volume).await?;
                                let saved = tr
                                    .get(&history, false)
                                    .await?
                                    .ok_or(CatalogError::Corrupt("空收尾历史缺失"))?;
                                return Ok(
                                    if decode_history(volume, &saved)?
                                        == (IndexKind::EmptyRecovery, index)
                                    {
                                        ActiveRecoveryOutcome::AlreadyRecorded
                                    } else {
                                        ActiveRecoveryOutcome::IndexConflict
                                    },
                                );
                            }
                            if current != previous {
                                return Ok(ActiveRecoveryOutcome::IndexConflict);
                            }
                            let mut evidence = Vec::with_capacity(INDEX_LEN);
                            encode_index(&mut evidence, previous);
                            if tr.get(&marker, false).await?.as_deref() != Some(evidence.as_slice())
                            {
                                return Ok(ActiveRecoveryOutcome::IndexConflict);
                            }
                            if tr
                                .get(&active_batch::batch_key(volume, next), false)
                                .await?
                                .is_some()
                            {
                                return Ok(ActiveRecoveryOutcome::BatchConflict);
                            }
                            if !reservation::volume_reservations_empty(&tr, volume, next).await? {
                                return Ok(ActiveRecoveryOutcome::ReservationsPending);
                            }
                            if let Some(index) = recovered {
                                if tr.get(&history, false).await?.is_some() {
                                    return Ok(ActiveRecoveryOutcome::IndexConflict);
                                }
                                // Tail discard creates no files; preserve the proven prior count.
                                let count = file_count_at(&tr, serial, volume).await?;
                                tr.set(
                                    &file_count_key(volume, index.generation),
                                    &encode_file_count(index, count),
                                );
                                tr.set(&observed, &encode_record(previous, index));
                                tr.set(&history, &encode_history(IndexKind::EmptyRecovery, index));
                            }
                            tr.clear(&marker);
                            Ok(if recovered.is_some() {
                                ActiveRecoveryOutcome::Recorded
                            } else {
                                ActiveRecoveryOutcome::Cleared
                            })
                        }
                        .await,
                    )
                }
            })
            .await?
    }
}

#[cfg(test)]
pub(in crate::managed_catalog) async fn fixture_check_observed_history_reuse(
    catalog: &ManagedCatalog,
    serial: &str,
    volume: Uuid,
) {
    let tr = catalog.db.create_trx().unwrap();
    let (_, _, baseline) = active_baseline(&tr, serial, volume).await.unwrap();
    assert!(
        tr.get(&observed_key(volume), false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        observed_history_at(&tr, serial, volume, baseline.generation)
            .await
            .unwrap()
            .is_none()
    );
    let previous = ActiveIndexIdentity {
        generation: baseline.generation + 1,
        incremental: true,
        ..baseline
    };
    let current = ActiveIndexIdentity {
        generation: previous.generation + 1,
        sha256: [0x5c; 32],
        ..previous
    };
    let batch = Uuid::new_v4();
    set_node_index_at(&tr, baseline, previous, IndexKind::EmptyRecovery, 2);
    set_node_index_at(&tr, previous, current, IndexKind::FileBatch(batch), 2);
    tr.commit().await.unwrap();

    let snapshot = catalog.db.create_trx().unwrap();
    assert_eq!(
        observed_history_at(&snapshot, serial, volume, previous.generation)
            .await
            .unwrap(),
        Some((IndexKind::EmptyRecovery, previous))
    );
    assert_eq!(
        observed_history_at(&snapshot, serial, volume, current.generation)
            .await
            .unwrap(),
        Some((IndexKind::FileBatch(batch), current))
    );
    assert!(
        observed_copy_index_at(&snapshot, serial, volume, previous.generation)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        observed_copy_index_at(&snapshot, serial, volume, current.generation)
            .await
            .unwrap(),
        Some(current)
    );
    assert!(
        observed_history_at(&snapshot, serial, volume, current.generation + 1)
            .await
            .unwrap()
            .is_none()
    );

    let current_key = generation_key(volume, current.generation);
    let tr = catalog.db.create_trx().unwrap();
    let corrupted = ActiveIndexIdentity {
        sha256: [0x7d; 32],
        ..current
    };
    tr.set(
        &current_key,
        &encode_history(IndexKind::FileBatch(batch), corrupted),
    );
    tr.commit().await.unwrap();
    assert_eq!(
        observed_copy_index_at(&snapshot, serial, volume, current.generation)
            .await
            .unwrap(),
        Some(current)
    );
    snapshot.set(
        &file_count_key(volume, current.generation),
        &encode_file_count(current, 2),
    );
    assert_eq!(snapshot.commit().await.unwrap_err().code(), 1020);
    let tr = catalog.db.create_trx().unwrap();
    assert!(matches!(
        observed_copy_index_at(&tr, serial, volume, current.generation).await,
        Err(CatalogError::Corrupt("活动卷最新代数与索引身份不一致"))
    ));
    tr.set(
        &current_key,
        &encode_history(IndexKind::NodeMutation(Uuid::new_v4()), current),
    );
    tr.commit().await.unwrap();

    let tr = catalog.db.create_trx().unwrap();
    assert!(matches!(
        observed_copy_index_at(&tr, serial, volume, current.generation).await,
        Err(CatalogError::Corrupt("节点历史索引缺少 S4 观察"))
    ));
    tr.clear(&current_key);
    tr.commit().await.unwrap();

    let tr = catalog.db.create_trx().unwrap();
    assert!(matches!(
        observed_copy_index_at(&tr, serial, volume, current.generation).await,
        Err(CatalogError::Corrupt("活动卷历史代数缺少索引身份"))
    ));
    tr.clear(&observed_key(volume));
    tr.clear(&generation_key(volume, previous.generation));
    tr.clear(&file_count_key(volume, current.generation));
    tr.clear(&file_count_key(volume, previous.generation));
    tr.commit().await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_index_codec_rejects_truncation_corruption_and_generation_gaps() {
        let volume = Uuid::new_v4();
        let previous = ActiveIndexIdentity {
            volume_uuid: volume,
            generation: 8,
            location: IndexLocation {
                partition: 'b',
                start_block: 17,
            },
            sha256: [4; 32],
            incremental: false,
        };
        let current = ActiveIndexIdentity {
            generation: 9,
            location: IndexLocation {
                partition: 'b',
                start_block: 23,
            },
            sha256: [5; 32],
            incremental: true,
            ..previous
        };
        let encoded = encode_record(previous, current);
        assert_eq!(
            decode_record(volume, &encoded).unwrap(),
            (previous, current)
        );
        for end in 0..encoded.len() {
            assert!(decode_record(volume, &encoded[..end]).is_err());
        }
        for offset in [0, 9, 59] {
            let mut invalid = encoded.clone();
            invalid[offset] = 0;
            assert!(decode_record(volume, &invalid).is_err());
        }
        let mut invalid = encoded;
        invalid[51..59].copy_from_slice(&11_u64.to_be_bytes());
        assert!(decode_record(volume, &invalid).is_err());
        invalid[51..59].copy_from_slice(&9_u64.to_be_bytes());
        invalid[100] = 2;
        assert!(decode_record(volume, &invalid).is_err());

        let batch_id = Uuid::new_v4();
        let history = encode_history(IndexKind::FileBatch(batch_id), current);
        assert_eq!(
            decode_history(volume, &history).unwrap(),
            (IndexKind::FileBatch(batch_id), current)
        );
        for end in 0..history.len() {
            assert!(decode_history(volume, &history[..end]).is_err());
        }
        let mut invalid = history.clone();
        invalid[0] = 2;
        assert!(decode_history(volume, &invalid).is_err());
        invalid = history.clone();
        invalid[1..17].fill(0);
        assert!(decode_history(volume, &invalid).is_err());
        invalid = history;
        invalid[25] = 0;
        assert!(decode_history(volume, &invalid).is_err());

        let metadata = encode_history(IndexKind::ReclaimMetadata(batch_id), current);
        assert_eq!(
            decode_history(volume, &metadata).unwrap(),
            (IndexKind::ReclaimMetadata(batch_id), current)
        );
        let recovery = encode_history(IndexKind::ReclaimRecovery(batch_id), current);
        assert_ne!(recovery, metadata);
        assert_eq!(
            decode_history(volume, &recovery).unwrap(),
            (IndexKind::ReclaimRecovery(batch_id), current)
        );
        let mut unknown = metadata.clone();
        unknown[0] = u8::MAX;
        assert!(decode_history(volume, &unknown).is_err());
        let mut nil = metadata;
        nil[1..17].fill(0);
        assert!(decode_history(volume, &nil).is_err());
        let node = encode_history(IndexKind::NodeMutation(batch_id), current);
        assert_ne!(
            node,
            encode_history(IndexKind::FileBatch(batch_id), current)
        );
        assert_eq!(
            decode_history(volume, &node).unwrap(),
            (IndexKind::NodeMutation(batch_id), current)
        );
        let discarded = encode_history(IndexKind::NodeDiscard(batch_id), current);
        assert_ne!(discarded, node);
        assert_ne!(
            discarded,
            encode_history(IndexKind::FileBatch(batch_id), current)
        );
        assert_eq!(
            decode_history(volume, &discarded).unwrap(),
            (IndexKind::NodeDiscard(batch_id), current)
        );
        let renamed = encode_history(IndexKind::NodeRename(batch_id), current);
        assert_ne!(renamed, node);
        assert_ne!(renamed, discarded);
        assert_eq!(
            decode_history(volume, &renamed).unwrap(),
            (IndexKind::NodeRename(batch_id), current)
        );
        let rename_discard = encode_history(IndexKind::NodeRenameDiscard(batch_id), current);
        assert_ne!(rename_discard, discarded);
        assert_ne!(rename_discard, renamed);
        assert_eq!(
            decode_history(volume, &rename_discard).unwrap(),
            (IndexKind::NodeRenameDiscard(batch_id), current)
        );
        let mut invalid = renamed.clone();
        invalid[0] = u8::MAX;
        assert!(decode_history(volume, &invalid).is_err());
        invalid = renamed;
        invalid[1..17].fill(0);
        assert!(decode_history(volume, &invalid).is_err());
        let empty = encode_history(IndexKind::EmptyRecovery, current);
        assert_eq!(empty[0], 2);
        assert_eq!(
            decode_history(volume, &empty).unwrap(),
            (IndexKind::EmptyRecovery, current)
        );
        let mut invalid = empty.clone();
        invalid[0] = 1;
        assert!(decode_history(volume, &invalid).is_err());
        invalid = empty;
        invalid[1..17].copy_from_slice(batch_id.as_bytes());
        assert!(decode_history(volume, &invalid).is_err());
    }
}
