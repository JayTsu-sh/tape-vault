//! FDB authority for append and recovery on one loaded data drive.
use super::drive_ownership::{
    Phase, Record, current, drive_namespace, owner_key, read_namespace, require_read_role_policy,
    require_volume_placement,
};
use super::*;

/// Advisory queue eligibility is installed in the original reserve transaction.
/// It confers no physical issue authority.
#[cfg(feature = "fdb")]
pub(in crate::managed_catalog) async fn qualify_open_paged_route_at(
    tr: &Transaction,
    route: ActiveLibraryRoute,
    original: &ActiveFileIntent,
    reservation: crate::scsi::reservation::ReservationKey,
    shared: bool,
) -> Result<()> {
    let ns = require_for_route(
        tr,
        &original.library_serial,
        route,
        original.owner_epoch,
        original.volume_id,
    )
    .await?;
    let mut writer = writer_at(tr, ns, original.volume_id)
        .await?
        .filter(|writer| {
            writer.epoch == original.owner_epoch
                && !writer.recovering
                && writer.claim.reservation() == reservation
        })
        .ok_or(CatalogError::OwnerFenced)?;
    let hint =
        super::reservation::qualify_open_route_at(tr, original, route, reservation, shared).await?;
    writer.qualified_paged = None;
    writer.open_paged = Some(hint);
    store_writer(tr, ns, original.volume_id, &writer)
}

const DRIVE_EPOCH: u64 = 1 << 63;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct VolumeWriteBinding {
    drive: String,
    claim: DeviceClaim,
    epoch: u64,
    #[serde(default)]
    recovering: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    space: Option<WriteSpace>,
    #[cfg(feature = "fdb")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    qualified_paged: Option<reservation::QualifiedPagedRoute>,
    #[cfg(feature = "fdb")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_paged: Option<reservation::OpenPagedRoute>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct WriteSpace {
    generation: u64,
    remaining: u64,
}

fn capacity_key(volume: Uuid) -> Vec<u8> {
    [PREFIX, b"drive-write-capacity/1/", volume.as_bytes()].concat()
}

pub(super) fn clear_capacity_observation_at(tr: &Transaction, volume: Uuid) {
    tr.clear(&capacity_key(volume));
}

pub(super) async fn known_remaining_at(tr: &Transaction, volume: Uuid) -> Result<Option<u64>> {
    match tr.get(&capacity_key(volume), false).await? {
        Some(raw) if raw.len() == 8 => Ok(Some(read_u64(&raw))),
        Some(_) => Err(CatalogError::Corrupt("写卷容量记录损坏")),
        None => Ok(None),
    }
}

pub(super) fn capacity_fits(remaining: Option<u64>, requested: u64) -> bool {
    remaining.is_none_or(|remaining| remaining != 0 && remaining >= requested)
}

pub(super) async fn capacity_rotation_required_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    volume: Uuid,
    requested: u64,
) -> Result<bool> {
    let Some(placement) = control::verified_placement(tr, volume).await? else {
        return Ok(false);
    };
    if placement.namespace != ns || placement.library_serial != serial || placement.pool_id != pool
    {
        return Ok(false);
    }
    let raw = tr
        .get(&control::pool_key(ns, pool), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let policy = control::decode_pool(pool, &raw)?;
    let writer = writer_at(tr, ns, volume).await?;
    if writer.as_ref().is_some_and(|writer| writer.recovering) {
        // Original recovery owns this loaded drive until its physical
        // attempt and index obligations have been resolved.
        return Ok(false);
    }
    let remaining = match writer.and_then(|writer| writer.space) {
        Some(space) => Some(space.remaining),
        None => known_remaining_at(tr, volume).await?,
    };
    if !capacity_fits(remaining, requested) {
        return Ok(true);
    }
    match reservation::occupied_file_count_at(tr, ns, serial, volume).await {
        Ok(count) => Ok(count >= policy.file_limit),
        Err(CatalogError::Incomplete | CatalogError::PoolBusy) => Ok(false),
        Err(error) => Err(error),
    }
}

fn key(ns: Uuid, volume: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"drive-write-owner/1/",
        ns.as_bytes(),
        volume.as_bytes(),
    ]
    .concat()
}

// A writer binding identifies the admitted physical command lane. Keep
// recent bindings independent of the mutable current writer and of body
// reservation lifetime, including index/recovery commands on that lane.
// Permission, PR and operation admission still gate every command.
const FAULT_AUTHORITY_LIMIT: usize = 16;
const FAULT_AUTHORITY_BYTES: usize = 16_384;

#[derive(serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FaultAuthority {
    library: String,
    route: Vec<u8>,
    drive: String,
    claim: DeviceClaim,
    epoch: u64,
}

fn fault_authority_key(ns: Uuid, volume: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"drive-write-fault-authority/1/",
        ns.as_bytes(),
        volume.as_bytes(),
    ]
    .concat()
}

async fn fault_authorities_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
) -> Result<Vec<FaultAuthority>> {
    let Some(raw) = tr.get(&fault_authority_key(ns, volume), false).await? else {
        return Ok(Vec::new());
    };
    if raw.len() > FAULT_AUTHORITY_BYTES {
        return Err(CatalogError::Corrupt("原写驱授权历史过大"));
    }
    let history: Vec<FaultAuthority> = serde_json::from_slice(&raw)
        .map_err(|_| CatalogError::Corrupt("原写驱授权历史无法解码"))?;
    if history.len() > FAULT_AUTHORITY_LIMIT
        || history
            .windows(2)
            .any(|pair| pair[0].epoch >= pair[1].epoch)
        || history.iter().any(|entry| {
            !is_drive_epoch(entry.epoch)
                || entry.epoch == DRIVE_EPOCH
                || entry.claim.validate().is_err()
                || control::validate_physical_serial(&entry.library).is_err()
                || control::validate_physical_serial(&entry.drive).is_err()
                || !routing::decode_active(&entry.route)
                    .is_ok_and(|route| route.route.namespace == ns)
        })
    {
        return Err(CatalogError::Corrupt("原写驱授权历史身份损坏"));
    }
    Ok(history)
}

async fn prepare_fault_authority(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
    epoch: u64,
) -> Result<Option<Vec<u8>>> {
    let ns = route.route.namespace;
    let mut history = fault_authorities_at(tr, ns, owner.volume).await?;
    let entry = FaultAuthority {
        library: serial.into(),
        route: routing::encode_active(route).to_vec(),
        drive: owner.drive.clone(),
        claim: owner.claim,
        epoch,
    };
    if let Some(last) = history.last() {
        if last == &entry {
            return Ok(None);
        }
        if last.epoch >= epoch {
            return Err(CatalogError::OwnerFenced);
        }
    }
    if history.len() == FAULT_AUTHORITY_LIMIT {
        history.remove(0);
    }
    history.push(entry);
    let raw = serde_json::to_vec(&history)
        .map_err(|_| CatalogError::Invalid("原写驱授权历史无法编码"))?;
    if raw.len() > FAULT_AUTHORITY_BYTES {
        return Err(CatalogError::Invalid("原写驱授权历史过大"));
    }
    Ok(Some(raw))
}

pub(super) async fn has_fault_authority_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
    epoch: u64,
) -> Result<bool> {
    let route_bytes = routing::encode_active(route);
    Ok(
        fault_authorities_at(tr, route.route.namespace, owner.volume)
            .await?
            .iter()
            .any(|entry| {
                entry.epoch == epoch
                    && entry.library == serial
                    && entry.route == route_bytes
                    && entry.drive == owner.drive
                    && entry.claim == owner.claim
            }),
    )
}

// Never extend the strict writer codec:
// a legacy writer ignores this key and cannot create an eligible local proof.
pub(super) fn append_tail_key(ns: Uuid, volume: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"drive-append-tail/1/",
        ns.as_bytes(),
        volume.as_bytes(),
    ]
    .concat()
}

pub(super) fn append_tail(epoch: u64, head: ActiveIndexIdentity, eod: u64) -> Result<Vec<u8>> {
    if !is_drive_epoch(epoch) || eod <= head.location.start_block || eod > u64::from(u32::MAX) {
        return Err(CatalogError::Invalid("追加卷尾或写驱代次无效"));
    }
    let mut bytes = epoch.to_be_bytes().to_vec();
    active_volume::encode_index(&mut bytes, head);
    bytes.extend_from_slice(&eod.to_be_bytes());
    Ok(bytes)
}

#[derive(Clone, Copy)]
pub(crate) enum DriveAppendBoundary {
    Confirmed(u64),
    Mounted(u64),
}

#[derive(PartialEq, Eq)]
enum StoredAppendTail {
    Missing,
    Current,
    Older,
}

// Validate the saved identity even when a caller has no measured end yet.
// A stale writer can force a remount. It cannot excuse a same-generation
// contradiction. Only the matching writer may use an end as a read hint.
pub(super) fn current_append_eod(
    raw: &[u8],
    epoch: u64,
    head: ActiveIndexIdentity,
) -> Result<Option<u64>> {
    let (prior_epoch, prior, eod) = checked_append_tail(raw, epoch, head)?;
    Ok((prior_epoch == epoch && prior == head).then_some(eod))
}

fn checked_append_tail(
    raw: &[u8],
    epoch: u64,
    head: ActiveIndexIdentity,
) -> Result<(u64, ActiveIndexIdentity, u64)> {
    if raw.len() < 16 {
        return Err(CatalogError::Corrupt("追加卷尾记录长度错误"));
    }
    let prior_epoch = read_u64(raw);
    let end = raw.len() - 8;
    let prior = active_volume::decode_index(head.volume_uuid, &raw[8..end])?;
    let prior_eod = read_u64(&raw[end..]);
    if prior_epoch <= DRIVE_EPOCH
        || prior_epoch > epoch
        || prior_eod <= prior.location.start_block
        || prior_eod > u64::from(u32::MAX)
        || prior.generation > head.generation
        || (prior.generation == head.generation && prior != head)
    {
        return Err(CatalogError::Corrupt("已确认的 FDB 卷尾与恢复证据冲突"));
    }
    Ok((prior_epoch, prior, prior_eod))
}

// A new owner may renew the proof only after independently checking the
// physical boundary. Never erase a contradictory same-generation observation.
async fn check_mounted_tail(
    tr: &Transaction,
    ns: Uuid,
    epoch: u64,
    head: ActiveIndexIdentity,
    eod: u64,
) -> Result<(Vec<u8>, StoredAppendTail)> {
    let volume = head.volume_uuid;
    let expected = append_tail(epoch, head, eod)?;
    let saved = tr.get(&append_tail_key(ns, volume), false).await?;
    let state = match saved.as_deref() {
        None => StoredAppendTail::Missing,
        Some(raw) if raw == expected.as_slice() => StoredAppendTail::Current,
        Some(_) => StoredAppendTail::Older,
    };
    if let Some(raw) = saved {
        if raw.len() != expected.len() {
            return Err(CatalogError::Corrupt("追加卷尾记录长度错误"));
        }
        let (_, prior, prior_eod) = checked_append_tail(&raw, epoch, head)?;
        if prior.generation == head.generation && prior_eod != eod {
            return Err(CatalogError::Corrupt("已确认的 FDB 卷尾与恢复证据冲突"));
        }
    }
    Ok((expected, state))
}

/// A controlled volume review can run while ordinary writer admission is
/// fenced. It must still compare the measured EOD to any previously confirmed
/// boundary. This check does not renew the writer or create new tail evidence.
pub(super) async fn require_review_tail_at(
    tr: &Transaction,
    ns: Uuid,
    head: ActiveIndexIdentity,
    eod: u64,
) -> Result<()> {
    if let Some(writer) = writer_at(tr, ns, head.volume_uuid).await? {
        check_mounted_tail(tr, ns, writer.epoch, head, eod).await?;
    } else if tr
        .get(&append_tail_key(ns, head.volume_uuid), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::Corrupt("追加卷尾缺少对应写驱绑定"));
    }
    Ok(())
}

/// Record the actual DP tail proved by a deferred checkpoint, in the same
/// transaction that publishes its physical index identity. The caller has
/// already checked the current writer/PR and exact checkpoint proof.
#[cfg(feature = "fdb")]
pub(super) async fn record_deferred_append_tail_at(
    tr: &Transaction,
    ns: Uuid,
    epoch: u64,
    head: ActiveIndexIdentity,
    eod: u64,
) -> Result<()> {
    let (tail, _) = check_mounted_tail(tr, ns, epoch, head, eod).await?;
    tr.set(&append_tail_key(ns, head.volume_uuid), &tail);
    Ok(())
}

/// Called only after the exact live deferred frontier and current writer
/// have been authenticated in this transaction. The historical debit
/// remains in force; a fresh physical shortfall can only reduce it.
#[cfg(feature = "fdb")]
pub(super) async fn reduce_deferred_write_space_at(
    tr: &Transaction,
    namespace: Uuid,
    epoch: u64,
    head: ActiveIndexIdentity,
    remaining: u64,
) -> Result<()> {
    let mut writer = writer_at(tr, namespace, head.volume_uuid)
        .await?
        .filter(|writer| writer.epoch == epoch && !writer.recovering)
        .ok_or(CatalogError::OwnerFenced)?;
    let space = writer
        .space
        .as_mut()
        .filter(|space| head.generation.checked_add(1) == Some(space.generation))
        .ok_or(CatalogError::Incomplete)?;
    space.remaining = space.remaining.min(remaining);
    let remaining = space.remaining;
    store_writer(tr, namespace, head.volume_uuid, &writer)?;
    tr.set(&capacity_key(head.volume_uuid), &remaining.to_be_bytes());
    Ok(())
}

async fn writer_at(tr: &Transaction, ns: Uuid, volume: Uuid) -> Result<Option<VolumeWriteBinding>> {
    tr.get(&key(ns, volume), false)
        .await?
        .map(|bytes| {
            let writer: VolumeWriteBinding = serde_json::from_slice(&bytes)
                .map_err(|_| CatalogError::Corrupt("写驱绑定无法解码"))?;
            if writer.epoch <= DRIVE_EPOCH {
                return Err(CatalogError::Corrupt("写驱目录代次无效"));
            }
            Ok(writer)
        })
        .transpose()
}

fn encode_writer(writer: &VolumeWriteBinding) -> Result<Vec<u8>> {
    serde_json::to_vec(writer).map_err(|_| CatalogError::Invalid("写驱绑定无法编码"))
}

fn store_writer(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    writer: &VolumeWriteBinding,
) -> Result<()> {
    let bytes = encode_writer(writer)?;
    tr.set(&key(ns, volume), &bytes);
    Ok(())
}

pub(super) struct SpaceDebit {
    key: Vec<u8>,
    writer: Vec<u8>,
    capacity: (Uuid, u64),
}

impl SpaceDebit {
    pub(super) fn apply(self, tr: &Transaction) {
        tr.set(&self.key, &self.writer);
        tr.set(
            &capacity_key(self.capacity.0),
            &self.capacity.1.to_be_bytes(),
        );
    }
}

// Validate before mutating any quota or claim. The caller applies the debit
// with the new reservation, only after identity and path checks succeed.
pub(super) async fn plan_space_debit(
    tr: &Transaction,
    intent: &ActiveFileIntent,
) -> Result<Option<SpaceDebit>> {
    plan_space_debit_bytes(tr, intent, intent.expected_size, true).await
}

pub(super) async fn plan_space_debit_bytes(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    bytes: u64,
    new_reservation: bool,
) -> Result<Option<SpaceDebit>> {
    if !is_drive_epoch(intent.owner_epoch) {
        return Ok(None);
    }
    let Some(mut writer) = writer_at(tr, intent.namespace, intent.volume_id)
        .await?
        .filter(|writer| writer.epoch == intent.owner_epoch)
    else {
        if control::reclaim::drive_pair::is_reclaim_destination_at(
            tr,
            intent.namespace,
            &intent.library_serial,
            intent.owner_epoch,
            intent.volume_id,
        )
        .await?
        {
            return Ok(None);
        }
        return Err(CatalogError::OwnerFenced);
    };
    // The original reservation and the changer's offer conflict at the
    // same read version. Previously admitted attempts retain their debit.
    if new_reservation
        && recall_reserves_drive(tr, intent.namespace, &intent.library_serial, &writer.drive)
            .await?
    {
        return Err(CatalogError::PoolBusy);
    }
    let space = writer
        .space
        .as_mut()
        .filter(|space| space.generation == intent.volume_generation)
        .ok_or(CatalogError::Incomplete)?;
    if new_reservation && space.remaining == 0 {
        return Err(CatalogError::PoolBusy);
    }
    space.remaining = space
        .remaining
        .checked_sub(bytes)
        .ok_or(CatalogError::Invalid("目标写卷的剩余容量不足"))?;
    let remaining = space.remaining;
    let writer =
        serde_json::to_vec(&writer).map_err(|_| CatalogError::Invalid("写驱容量无法编码"))?;
    Ok(Some(SpaceDebit {
        key: key(intent.namespace, intent.volume_id),
        writer,
        capacity: (intent.volume_id, remaining),
    }))
}

/// Only the isolated deferred-shared fixture's exact never-issued group
/// cancellation may restore its single original physical debit.
pub(super) async fn refund_unissued_shared_space_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    bytes: u64,
) -> Result<()> {
    let mut writer = writer_at(tr, intent.namespace, intent.volume_id)
        .await?
        .filter(|writer| writer.epoch == intent.owner_epoch && !writer.recovering)
        .ok_or(CatalogError::OwnerFenced)?;
    let space = writer
        .space
        .as_mut()
        .filter(|space| space.generation == intent.volume_generation)
        .ok_or(CatalogError::Incomplete)?;
    if known_remaining_at(tr, intent.volume_id).await? != Some(space.remaining) {
        return Err(CatalogError::PoolBusy);
    }
    space.remaining = space
        .remaining
        .checked_add(bytes)
        .ok_or(CatalogError::Invalid("共享取消容量溢出"))?;
    let remaining = space.remaining;
    store_writer(tr, intent.namespace, intent.volume_id, &writer)?;
    tr.set(&capacity_key(intent.volume_id), &remaining.to_be_bytes());
    Ok(())
}

/// A recovering successor has no write-space budget until physical
/// recovery confirms its append boundary. Preserve the old conservative
/// remaining-space evidence; only an unchanged original writer may refund.
pub(super) async fn refund_unissued_shared_recovery_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    current_epoch: u64,
    bytes: u64,
) -> Result<()> {
    let writer = writer_at(tr, intent.namespace, intent.volume_id)
        .await?
        .filter(|writer| writer.epoch == current_epoch)
        .ok_or(CatalogError::OwnerFenced)?;
    if current_epoch == intent.owner_epoch && !writer.recovering {
        refund_unissued_shared_space_at(tr, intent, bytes).await
    } else if writer.recovering && writer.space.is_none() {
        Ok(())
    } else {
        Err(CatalogError::OwnerFenced)
    }
}

pub(super) fn is_drive_epoch(epoch: u64) -> bool {
    epoch & DRIVE_EPOCH != 0
}

pub(super) async fn next_epoch_at(tr: &Transaction, ns: Uuid) -> Result<(Vec<u8>, u64)> {
    let key = [PREFIX, b"drive-write-epoch/1/", ns.as_bytes()].concat();
    let prior = match tr.get(&key, false).await? {
        Some(raw) if raw.len() == 8 && read_u64(&raw) > DRIVE_EPOCH => read_u64(&raw),
        Some(_) => return Err(CatalogError::Corrupt("写驱目录代次计数损坏")),
        None => DRIVE_EPOCH,
    };
    let next = prior
        .checked_add(1)
        .ok_or(CatalogError::Invalid("写驱目录代次溢出"))?;
    Ok((key, next))
}

/// The physical reservation recorded at body admission must be the exact
/// claim of the current, recovered volume writer.
pub(super) async fn require_body_reservation_at(
    tr: &Transaction,
    intent: &ActiveFileIntent,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<()> {
    if !is_drive_epoch(intent.owner_epoch)
        || !writer_at(tr, intent.namespace, intent.volume_id)
            .await?
            .is_some_and(|writer| {
                writer.epoch == intent.owner_epoch
                    && !writer.recovering
                    && writer.claim.reservation() == reservation
            })
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

/// The deferred recovery checkpoint is allowed to settle an interrupted
/// writer while it is still in recovering state, but must match the exact
/// current loaded drive claim and reservation.
#[cfg(feature = "fdb")]
pub(super) async fn require_deferred_checkpoint_writer_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume: Uuid,
    reservation: crate::scsi::reservation::ReservationKey,
) -> Result<Uuid> {
    let namespace = require_for_route(tr, serial, route, epoch, volume).await?;
    if !is_drive_epoch(epoch)
        || !writer_at(tr, namespace, volume)
            .await?
            .is_some_and(|writer| {
                writer.epoch == epoch && writer.claim.reservation() == reservation
            })
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(namespace)
}

pub(super) async fn release_writer_owner_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    epoch: u64,
) -> Result<DriveReadOwner> {
    let writer = writer_at(tr, namespace, volume)
        .await?
        .filter(|writer| writer.epoch == epoch)
        .ok_or(CatalogError::OwnerFenced)?;
    Ok(DriveReadOwner {
        drive: writer.drive,
        claim: writer.claim,
        volume,
    })
}

pub(super) async fn volume_has_writer(tr: &Transaction, ns: Uuid, volume: Uuid) -> Result<bool> {
    Ok(writer_at(tr, ns, volume).await?.is_some())
}

pub(super) async fn eviction_epoch_at(
    tr: &Transaction,
    ns: Uuid,
    owner: &DriveReadOwner,
) -> Result<Option<u64>> {
    match writer_at(tr, ns, owner.volume).await? {
        Some(writer)
            if writer.drive == owner.drive && writer.claim == owner.claim && !writer.recovering =>
        {
            Ok(Some(writer.epoch))
        }
        Some(_) => Err(CatalogError::OwnerFenced),
        None => Ok(None),
    }
}

pub(super) async fn require_deferred_release_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
) -> Result<()> {
    require_deferred_release_work_at(tr, namespace, volume).await?;
    if active_volume::deferred_ip_debt_at(tr, volume)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(super) async fn require_deferred_release_work_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
) -> Result<()> {
    if tr
        .get(&active_volume::deferred_maintenance_key(volume), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    reservation::require_no_deferred_body_at(tr, namespace, volume).await
}

pub(super) async fn require_settled_eviction(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    index: ActiveIndexIdentity,
) -> Result<()> {
    if active_volume::deferred_ip_debt_at(tr, volume)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    require_eviction_preflight(tr, serial, volume, index).await
}

pub(super) async fn require_eviction_preflight(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    index: ActiveIndexIdentity,
) -> Result<()> {
    control::node_attempts::require_drive_eviction_at(tr, volume).await?;
    let (namespace, current) =
        active_volume::observed_index_with_namespace_at(tr, serial, volume).await?;
    let next = current
        .generation
        .checked_add(1)
        .ok_or(CatalogError::Corrupt("卷代次溢出"))?;
    if current != index || active_volume::recovery_active(tr, volume).await? {
        return Err(CatalogError::Incomplete);
    }
    // Completed history is compacted. An open batch, including a published
    // batch with unfinished finalization, still owns its header or reservations.
    for generation in [current.generation, next] {
        if !reservation::volume_reservations_empty(tr, volume, generation).await?
            || tr
                .get(&active_batch::batch_key(volume, generation), false)
                .await?
                .is_some()
            || tr
                .get(&active_batch::prepared_batch_key(volume, generation), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::Incomplete);
        }
    }
    reservation::require_no_live_frontier_at(tr, namespace, volume).await
}

/// A writer recovered from an older record can still have a verified budget
/// before the separate per-volume observation exists. Preserve it with the
/// original capacity recall offer so retirement cannot reopen that full volume.
pub(super) async fn preserve_capacity_observation_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
) -> Result<()> {
    if let Some(space) = writer_at(tr, ns, volume)
        .await?
        .and_then(|writer| writer.space)
    {
        tr.set(&capacity_key(volume), &space.remaining.to_be_bytes());
    }
    Ok(())
}

pub(super) fn retire_evicted_writer(tr: &Transaction, ns: Uuid, volume: Uuid) {
    tr.clear(&key(ns, volume));
    tr.clear(&append_tail_key(ns, volume));
}

async fn check_loaded(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: &DriveReadOwner,
) -> Result<()> {
    let owner_key = owner_key(ns, serial, &owner.drive);
    let (record, volume, settings) = tokio::join!(
        current(tr, &owner_key),
        require_volume_placement(tr, ns, serial, owner),
        control::management::extensions::settings(tr, ns, &owner.drive),
    );
    if !record?.is_some_and(|record| {
        !record.identity_wait
            && record.claim == owner.claim
            && record.phase
                == Phase::Reading {
                    volume: owner.volume,
                }
    }) {
        return Err(CatalogError::OwnerFenced);
    }
    // Both required roles use the exact same fresh policy row.
    let settings = settings?;
    require_read_role_policy(&settings)?;
    volume?;
    if settings["enabled"] != true
        || !settings["role"]
            .as_str()
            .is_some_and(|role| role.contains('m'))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

/// Check the exact volume in the transaction containing the reservation or
/// publication. Per-drive Raft rounds are local to their scopes. The stored
/// catalog epoch advances within the namespace and can never alias a legacy round.
pub(super) async fn require_volume_owner(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    volume: Uuid,
) -> Result<bool> {
    check_volume_owner(tr, ns, serial, epoch, volume, None, false).await
}

pub(super) async fn require_for_route(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume: Uuid,
) -> Result<Uuid> {
    let ns = route.route.namespace;
    if !check_volume_owner(tr, ns, serial, epoch, volume, Some(route), false).await? {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(ns)
}

/// One fresh transaction verifies the route and the associated execution
/// restrictions. Reuse the writer decoded by the owner check at this same
/// read version; the next command must query it again.
pub(super) async fn require_write_execution_for_route(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    volume: Uuid,
) -> Result<Uuid> {
    if !is_drive_epoch(epoch) {
        return Err(CatalogError::OwnerFenced);
    }
    let ns = route.route.namespace;
    if !check_volume_owner(tr, ns, serial, epoch, volume, Some(route), true).await? {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(ns)
}

// The exact route is mandatory for every outcome, including legacy and
// reclaim owners. Never reuse a result from an earlier command or transaction.
async fn check_volume_owner(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    volume: Uuid,
    expected: Option<ActiveLibraryRoute>,
    execution: bool,
) -> Result<bool> {
    let binding = async {
        let writer = writer_at(tr, ns, volume).await?;
        if !is_drive_epoch(epoch) {
            return if writer.is_none() {
                routing::require_active_owner(tr, ns, serial, epoch).await
            } else {
                Ok(false)
            };
        }
        let Some(writer) = writer.filter(|writer| writer.epoch == epoch) else {
            let allowed = control::reclaim::drive_pair::is_reclaim_destination_at(
                tr, ns, serial, epoch, volume,
            )
            .await?;
            if allowed && execution {
                write_isolation::require_volume_at(tr, volume).await?;
            }
            return Ok(allowed);
        };
        let loaded_owner = DriveReadOwner {
            drive: writer.drive,
            claim: writer.claim,
            volume,
        };
        let isolation = async {
            if execution {
                let (volume, drive) = tokio::join!(
                    write_isolation::require_volume_at(tr, volume),
                    write_isolation::require_drive_at(tr, &loaded_owner),
                );
                volume?;
                drive?;
            }
            Ok::<_, CatalogError>(())
        };
        let (route, handoff, readable, loaded, isolation) = tokio::join!(
            async {
                // The exact-route branch below already checks the same active
                // pointer, certificate and namespace at this read version.
                match expected {
                    Some(route) => Ok(route.route.namespace),
                    None => routing::require_expected_active_namespace(tr, serial, None).await,
                }
            },
            control::management::handoff::drive::allow_writer_inflight(
                tr,
                ns,
                serial,
                execution.then_some(volume)
            ),
            control::management::moves::require_drive_readable_at(tr, ns, serial),
            check_loaded(tr, ns, serial, &loaded_owner),
            isolation,
        );
        if route? != ns || !handoff? {
            return Ok(false);
        }
        readable?;
        loaded?;
        isolation?;
        Ok(true)
    };
    let Some(route) = expected else {
        return binding.await;
    };
    let (namespace, owner) = tokio::join!(
        routing::require_expected_active_namespace(tr, serial, Some(route)),
        binding,
    );
    if namespace? != ns {
        return Ok(false);
    }
    owner
}

pub(super) async fn require_for_barcode(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    epoch: u64,
    barcode: &str,
) -> Result<Uuid> {
    if !is_drive_epoch(epoch) {
        return routing::require_runtime_active_owner(tr, serial, route, epoch).await;
    }
    let volume = ManagedCatalog::verified_assignment(tr, serial, barcode)
        .await?
        .filter(|assignment| assignment.namespace == route.route.namespace)
        .and_then(|assignment| assignment.volume_id)
        .ok_or(CatalogError::OwnerFenced)?;
    require_for_route(tr, serial, route, epoch, volume).await
}

/// Same transaction as an ordinary write reservation or the next CDB.
pub(super) async fn require_execution_at(
    tr: &Transaction,
    ns: Uuid,
    volume: Uuid,
    epoch: u64,
) -> Result<()> {
    write_isolation::require_volume_at(tr, volume).await?;
    if is_drive_epoch(epoch)
        && let Some(writer) = writer_at(tr, ns, volume)
            .await?
            .filter(|w| w.epoch == epoch)
    {
        write_isolation::require_drive_at(
            tr,
            &DriveReadOwner {
                drive: writer.drive,
                claim: writer.claim,
                volume,
            },
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn require_for_intent(
    tr: &Transaction,
    route: ActiveLibraryRoute,
    intent: &ActiveFileIntent,
) -> Result<Uuid> {
    let ns = require_for_route(
        tr,
        &intent.library_serial,
        route,
        intent.owner_epoch,
        intent.volume_id,
    )
    .await?;
    if is_drive_epoch(intent.owner_epoch) {
        control::verified_placement(tr, intent.volume_id)
            .await?
            .filter(|placement| {
                placement.namespace == ns
                    && placement.library_serial == intent.library_serial
                    && Some(placement.pool_id) == intent.pool_id
                    && intent
                        .barcode_constraint
                        .as_ref()
                        .is_none_or(|barcode| *barcode == placement.barcode)
            })
            .ok_or(CatalogError::OwnerFenced)?;
    }
    Ok(ns)
}

pub(super) async fn require_for_request(
    tr: &Transaction,
    route: ActiveLibraryRoute,
    epoch: u64,
    request: &ActiveFileRequest,
) -> Result<Uuid> {
    if !is_drive_epoch(epoch) {
        return routing::require_runtime_active_owner(tr, &request.library_serial, route, epoch)
            .await;
    }
    let barcode = request.barcode.as_ref().ok_or(CatalogError::OwnerFenced)?;
    let volume = ManagedCatalog::verified_assignment(tr, &request.library_serial, barcode)
        .await?
        .filter(|assignment| {
            assignment.namespace == request.namespace && Some(assignment.pool_id) == request.pool_id
        })
        .and_then(|assignment| assignment.volume_id)
        .ok_or(CatalogError::OwnerFenced)?;
    require_for_route(tr, &request.library_serial, route, epoch, volume).await
}

pub(crate) struct LoadedWriteCandidate {
    pub(crate) owner: DriveReadOwner,
    pub(crate) barcode: String,
    pub(crate) pending: bool,
    pub(crate) bound: bool,
    pub(crate) writer_epoch: Option<u64>,
    pub(crate) densities: u16,
    pub(crate) remaining: Option<u64>,
    pub(crate) paged_continuation: Option<bool>,
}

async fn appendable_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Uuid,
    pool: &PoolRecord,
) -> Result<Option<String>> {
    let Some(barcode) = appendable_media_at(tr, ns, serial, volume, pool).await? else {
        return Ok(None);
    };
    if !file_slot_available_at(tr, ns, serial, volume, pool).await? {
        return Ok(None);
    }
    Ok(Some(barcode))
}

async fn appendable_media_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Uuid,
    pool: &PoolRecord,
) -> Result<Option<String>> {
    let Some(placement) = control::verified_placement(tr, volume)
        .await?
        .filter(|p| p.namespace == ns && p.library_serial == serial && p.pool_id == pool.id)
    else {
        return Ok(None);
    };
    if pool.policy.media_restriction != "none"
        && !placement.barcode.ends_with(&pool.policy.media_restriction)
    {
        return Ok(None);
    }
    if !ManagedCatalog::verified_assignment(tr, serial, &placement.barcode)
        .await?
        .is_some_and(|a| a.allows_io() && a.volume_id == Some(volume))
    {
        return Ok(None);
    }
    if !write_isolation::volume_eligible_at(tr, volume).await? {
        return Ok(None);
    }
    if let Err(error) =
        control::tape_monitor::require_data_writable(tr, ns, serial, &placement.barcode).await
    {
        return match error.domain() {
            CatalogError::MediaUnavailable => Ok(None),
            _ => Err(error),
        };
    }
    Ok(Some(placement.barcode))
}

async fn file_slot_available_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Uuid,
    pool: &PoolRecord,
) -> Result<bool> {
    match reservation::occupied_file_count_at(tr, ns, serial, volume).await {
        Ok(count) => Ok(count < pool.file_limit),
        Err(CatalogError::Incomplete | CatalogError::PoolBusy) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) async fn excluded_write_volumes(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    exclude_loaded: bool,
) -> Result<std::collections::BTreeSet<Uuid>> {
    // A paused owner is hidden from business lookups, but the medium
    // is still physically loaded. Filter it in the candidate page snapshot.
    let mut excluded = std::collections::BTreeSet::new();
    for drive in control::management::handoff::drive::devices_at(tr, ns, serial).await? {
        if drive != serial
            && let Some(record) = current(tr, &owner_key(ns, serial, &drive)).await?
            && let Some(volume) = record.loaded_volume()
            && (exclude_loaded
                || record.identity_wait
                || !write_isolation::drive_eligible_at(tr, &drive, record.claim.node).await?
                || matches!(
                    record.phase,
                    Phase::Fencing { .. } | Phase::Inspecting { .. }
                ))
        {
            excluded.insert(volume);
        }
    }
    Ok(excluded)
}

async fn require_append_pool(
    tr: &Transaction,
    ns: Uuid,
    pool: Uuid,
    member: Option<Uuid>,
    target: Option<(Uuid, &str)>,
    require_waiting: bool,
) -> Result<()> {
    if let Some(operation) = member
        && control::replicated_pools::archive::authorize_recall(
            tr,
            ns,
            pool,
            operation,
            target,
            require_waiting,
        )
        .await?
    {
        control::fs_node_tasks::require_pool_mutation_barriers_in(tr, ns, pool, true).await?;
        control::reclaim::require_pool_write_at(tr, ns, pool).await
    } else {
        control::fs_node_tasks::require_pool_writable_in(tr, ns, pool, true).await
    }
}

pub(in crate::managed_catalog) async fn require_appendable_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    volume: Uuid,
    member: Option<Uuid>,
    require_waiting: bool,
) -> Result<()> {
    control::logical_libraries::require_pool_inventory_ready_at(tr, ns, serial, pool).await?;
    let raw = tr
        .get(&control::pool_key(ns, pool), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let pool = control::decode_pool(pool, &raw)?;
    let barcode = appendable_at(tr, ns, serial, volume, &pool)
        .await?
        .ok_or(CatalogError::MediaUnavailable)?;
    require_append_pool(
        tr,
        ns,
        pool.id,
        member,
        Some((volume, &barcode)),
        require_waiting,
    )
    .await
}

pub(crate) struct WriteRecallDrive {
    pub(crate) claim: DeviceClaim,
    pub(crate) densities: u16,
    pub(crate) loaded_volume: Option<Uuid>,
}

async fn recall_reserves_drive(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<bool> {
    let recall = super::drive_ownership::recall::pending(tr, ns, serial).await?;
    Ok(recall.is_some_and(|recall| {
        recall
            .phase
            .plan()
            .is_some_and(|plan| plan.drive == drive && plan.eviction.is_some())
            || recall
                .write
                .as_ref()
                .and_then(|write| write.resume.as_ref())
                .is_some_and(|(resume_drive, _)| resume_drive == drive)
    }))
}

fn write_window_open(at: Option<u64>) -> bool {
    at.is_none_or(|deadline| {
        std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .is_ok_and(|now| now.as_millis() >= u128::from(deadline))
    })
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn fixture_occupied_files(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        volume: Uuid,
    ) -> Result<u64> {
        let tr = self.db.create_trx()?;
        let namespace = read_namespace(&tr, serial, route).await?;
        reservation::occupied_file_count_at(&tr, namespace, serial, volume).await
    }

    pub(crate) async fn write_recall_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        pool: Uuid,
        include_loaded: bool,
    ) -> Result<Option<WriteRecallDrive>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        Self::write_recall_drive_at(&tr, ns, serial, drive, pool, include_loaded).await
    }

    pub(crate) async fn write_capacity_recall_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        pool: Uuid,
        requested: u64,
    ) -> Result<Option<WriteRecallDrive>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        let Some(candidate) =
            Self::write_recall_drive_at(&tr, ns, serial, drive, pool, true).await?
        else {
            return Ok(None);
        };
        if let Some(volume) = candidate.loaded_volume
            && (!write_isolation::volume_eligible_at(&tr, volume).await?
                || !capacity_rotation_required_at(&tr, ns, serial, pool, volume, requested).await?)
        {
            return Ok(None);
        }
        Ok(Some(candidate))
    }

    pub(super) async fn write_recall_drive_at(
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        drive: &str,
        pool: Uuid,
        include_loaded: bool,
    ) -> Result<Option<WriteRecallDrive>> {
        let Some(record) = current(tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|r| {
                !r.identity_wait
                    && r.write_densities != 0
                    && (r.phase == Phase::Idle
                        || include_loaded && matches!(r.phase, Phase::Reading { .. }))
            })
        else {
            return Ok(None);
        };
        if !write_isolation::drive_eligible_at(tr, drive, record.claim.node).await? {
            return Ok(None);
        }
        let policy = control::management::extensions::settings(tr, ns, drive).await?;
        if policy["enabled"] != true
            || !policy["role"]
                .as_str()
                .is_some_and(|r| r.contains('m') && r.contains('r'))
            || control::logical_libraries::pool_resources_at(tr, ns, serial, pool)
                .await?
                .is_some_and(|r| !r.drives.iter().any(|candidate| candidate == drive))
        {
            return Ok(None);
        }
        Ok(Some(WriteRecallDrive {
            claim: record.claim,
            densities: record.write_densities,
            loaded_volume: record.loaded_volume(),
        }))
    }

    pub(crate) async fn appendable_pool_volumes(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        pool: &PoolRecord,
        after: Option<&[u8]>,
        member: Option<Uuid>,
        required_bytes: u64,
    ) -> Result<Page<(Uuid, String)>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        control::logical_libraries::require_business_pool_at(&tr, ns, serial, pool.id).await?;
        control::logical_libraries::require_pool_inventory_ready_at(&tr, ns, serial, pool.id)
            .await?;
        require_append_pool(&tr, ns, pool.id, member, None, true).await?;
        let excluded = excluded_write_volumes(&tr, ns, serial, member.is_none()).await?;
        let prefix = control::pool_assignment_prefix(ns, pool.id);
        if after.is_some_and(|after| !after.starts_with(&prefix)) {
            return Err(CatalogError::Invalid("写卷分页不属于原池"));
        }
        let page = read_page(&tr, &prefix, after, 64, false).await?;
        let mut volumes = Vec::new();
        for (key, value) in page.items {
            let (_, library, barcode) = control::decode_namespace_assignment(ns, &key, &value)?;
            if library != serial {
                return Err(CatalogError::Corrupt("写入池磁带索引跨库"));
            }
            let Some(volume) = ManagedCatalog::verified_assignment(&tr, serial, &barcode)
                .await?
                .and_then(|a| a.volume_id)
            else {
                continue;
            };
            if !excluded.contains(&volume)
                && capacity_fits(known_remaining_at(&tr, volume).await?, required_bytes)
                && writer_at(&tr, ns, volume).await?.is_none()
                && appendable_at(&tr, ns, serial, volume, pool)
                    .await?
                    .is_some()
            {
                volumes.push((volume, barcode));
            }
        }
        Ok(Page {
            items: volumes,
            next: page.next,
        })
    }

    pub(crate) async fn loaded_write_candidate(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        pool: &PoolRecord,
    ) -> Result<Option<LoadedWriteCandidate>> {
        let tr = self.db.create_trx()?;
        let ns = drive_namespace(&tr, serial, route).await?;
        let Some(Record {
            claim,
            phase: Phase::Reading { volume },
            write_densities,
            write_after_unix_ms,
            ..
        }) = current(&tr, &owner_key(ns, serial, drive)).await?
        else {
            return Ok(None);
        };
        if write_densities == 0
            || !write_isolation::drive_eligible_at(&tr, drive, claim.node).await?
            || !write_window_open(write_after_unix_ms)
            || recall_reserves_drive(&tr, ns, serial, drive).await?
        {
            return Ok(None);
        }
        let owner = DriveReadOwner {
            drive: drive.to_owned(),
            claim,
            volume,
        };
        if let Err(error) = check_loaded(&tr, ns, serial, &owner).await {
            return match error.domain() {
                CatalogError::OwnerFenced => Ok(None),
                _ => Err(error),
            };
        }
        let Some(barcode) = appendable_media_at(&tr, ns, serial, volume, pool).await? else {
            return Ok(None);
        };
        let (_, current) = active_volume::observed_at(&tr, serial, volume).await?;
        let next = current
            .generation
            .checked_add(1)
            .ok_or(CatalogError::Corrupt("卷代次溢出"))?;
        let pending_next = !reservation::volume_reservations_empty(&tr, volume, next).await?;
        let pending_current =
            !reservation::volume_reservations_empty(&tr, volume, current.generation).await?;
        let pending = pending_next || pending_current;
        let writer = writer_at(&tr, ns, volume).await?;
        if writer.as_ref().is_some_and(|writer| {
            writer.drive != drive || writer.claim != claim || writer.recovering
        }) {
            return Ok(None);
        }
        // A reservation at the already-observed generation is not a current
        // append attempt. It must be settled by its original recovery path.
        if pending_current {
            return Ok(None);
        }
        let mut paged_continuation = None;
        let group_remaining = if pending_next {
            let Some(writer) = writer.as_ref() else {
                return Ok(None);
            };
            if writer
                .space
                .as_ref()
                .is_none_or(|space| space.generation != next)
            {
                return Ok(None);
            }
            if let Some(qualified) = writer.qualified_paged.as_ref() {
                match reservation::qualified_route_at(
                    &tr,
                    serial,
                    route,
                    writer.epoch,
                    current,
                    claim.reservation(),
                    qualified,
                )
                .await
                {
                    Ok(true) => paged_continuation = Some(qualified.shared),
                    Ok(false) => return Ok(None),
                    Err(error)
                        if matches!(
                            error.domain(),
                            CatalogError::Incomplete
                                | CatalogError::PoolBusy
                                | CatalogError::OwnerFenced
                                | CatalogError::Corrupt(_)
                                | CatalogError::Invalid(_)
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                }
                None
            } else if let Some(open) = writer.open_paged.as_ref() {
                match reservation::open_route_at(
                    &tr,
                    serial,
                    route,
                    writer.epoch,
                    current,
                    claim.reservation(),
                    open,
                )
                .await
                {
                    Ok(true) => paged_continuation = Some(open.shared),
                    Ok(false) => return Ok(None),
                    Err(error)
                        if matches!(
                            error.domain(),
                            CatalogError::Incomplete
                                | CatalogError::PoolBusy
                                | CatalogError::OwnerFenced
                                | CatalogError::Corrupt(_)
                                | CatalogError::Invalid(_)
                        ) =>
                    {
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                }
                None
            } else {
                match reservation::pending_frontier_queueable_at(
                    &tr,
                    serial,
                    route,
                    writer.epoch,
                    current,
                    claim.reservation(),
                )
                .await
                {
                    Ok(Some(bytes)) => Some(bytes),
                    Ok(None) => return Ok(None),
                    Err(error)
                        if matches!(
                            error.domain(),
                            CatalogError::Incomplete
                                | CatalogError::PoolBusy
                                | CatalogError::OwnerFenced
                                | CatalogError::Corrupt(_)
                                | CatalogError::Invalid(_)
                        ) =>
                    {
                        log::debug!("写驱原正文暂不可继续 {}: {error}", volume);
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                }
            }
        } else {
            None
        };
        match file_slot_available_at(&tr, ns, serial, volume, pool).await {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error)
                if pending
                    && matches!(
                        error.domain(),
                        CatalogError::Incomplete
                            | CatalogError::PoolBusy
                            | CatalogError::OwnerFenced
                            | CatalogError::Corrupt(_)
                            | CatalogError::Invalid(_)
                    ) =>
            {
                log::debug!("写驱原正文占用暂不可继续 {}: {error}", volume);
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        let remaining = match writer.as_ref().and_then(|writer| writer.space.as_ref()) {
            Some(space) => Some(space.remaining),
            None => known_remaining_at(&tr, volume).await?,
        };
        if !capacity_fits(remaining, 0) {
            return Ok(None);
        }
        // Expose the smaller routing allowance without changing the durable
        // tape capacity used by recall/rotation. A group ceiling never makes
        // a tape physically full or forces a checkpoint.
        let remaining = match group_remaining {
            Some(group) => Some(remaining.map_or(group, |media| group.min(media))),
            None => remaining,
        };
        Ok(Some(LoadedWriteCandidate {
            owner,
            barcode,
            pending,
            bound: writer.is_some(),
            writer_epoch: writer.map(|writer| writer.epoch),
            densities: write_densities,
            remaining,
            paged_continuation,
        }))
    }

    pub(crate) async fn verify_append_tail(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        head: ActiveIndexIdentity,
        eod: u64,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        Self::verify_append_tail_at(&tr, serial, route, epoch, head, eod).await
    }

    /// The just-settled checkpoint's actual EOD must still match the current
    /// writer's durable tail, with all the obligations required for unloading
    /// absent in this same read version. The original unload transaction
    /// independently checks its own operation and eviction conditions again.
    pub(crate) async fn verify_settled_writer_boundary(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        head: ActiveIndexIdentity,
        eod: u64,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        Self::verify_append_tail_at(&tr, serial, route, epoch, head, eod).await?;
        let namespace = require_for_route(&tr, serial, route, epoch, head.volume_uuid).await?;
        require_deferred_release_work_at(&tr, namespace, head.volume_uuid).await?;
        require_settled_eviction(&tr, serial, head.volume_uuid, head).await
    }

    pub(super) async fn verify_append_tail_at(
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        head: ActiveIndexIdentity,
        eod: u64,
    ) -> Result<()> {
        Self::verify_reserved_append_tail_at(tr, serial, route, epoch, head, eod).await?;
        let generation = head
            .generation
            .checked_add(1)
            .ok_or(CatalogError::Invalid("卷代次溢出"))?;
        if !reservation::volume_reservations_empty(tr, head.volume_uuid, generation).await? {
            return Err(CatalogError::Incomplete);
        }
        Ok(())
    }

    /// Identity and physical boundary check for a caller that independently
    /// verifies the complete original set of occupied claims in this transaction.
    pub(super) async fn verify_reserved_append_tail_at(
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        head: ActiveIndexIdentity,
        eod: u64,
    ) -> Result<()> {
        let volume = head.volume_uuid;
        let ns = require_for_route(tr, serial, route, epoch, volume).await?;
        let expected = append_tail(epoch, head, eod)?;
        if !writer_at(tr, ns, volume)
            .await?
            .is_some_and(|w| w.epoch == epoch && !w.recovering)
            || active_volume::observed_at(tr, serial, volume).await?.1 != head
            || tr
                .get(&append_tail_key(ns, volume), false)
                .await?
                .as_deref()
                != Some(expected.as_slice())
            || active_volume::recovery_active(tr, volume).await?
        {
            return Err(CatalogError::Incomplete);
        }
        Ok(())
    }

    pub(crate) async fn confirm_recovered_writer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        head: ActiveIndexIdentity,
        eod: u64,
    ) -> Result<()> {
        let volume = head.volume_uuid;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = require_for_route(&tr, serial, route, epoch, volume).await?;
                        let mut writer = writer_at(&tr, ns, volume)
                            .await?
                            .filter(|writer| writer.epoch == epoch)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if active_volume::observed_at(&tr, serial, volume).await?.1 != head {
                            return Err(CatalogError::Incomplete);
                        }
                        let (tail, _) = check_mounted_tail(&tr, ns, epoch, head, eod).await?;
                        tr.set(&append_tail_key(ns, volume), &tail);
                        writer.recovering = false;
                        store_writer(&tr, ns, volume, &writer)
                    }
                    .await,
                )
            })
            .await?
    }

    /// Only the actor that fenced this drive may claim it. Takeover may
    /// advance the epoch on the same drive after verifying the same cartridge.
    pub(crate) async fn bind_volume_writer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<u64> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        check_loaded(&tr, ns, serial, owner).await?;
                        write_isolation::require_drive_at(&tr, owner).await?;
                        let previous = writer_at(&tr, ns, owner.volume).await?;
                        if let Some(previous) = &previous {
                            if previous.drive != owner.drive {
                                return Err(CatalogError::OwnerFenced);
                            }
                            if previous.claim == owner.claim {
                                if let Some(history) = prepare_fault_authority(
                                    &tr,
                                    serial,
                                    route,
                                    owner,
                                    previous.epoch,
                                )
                                .await?
                                {
                                    tr.set(&fault_authority_key(ns, owner.volume), &history);
                                }
                                return Ok(previous.epoch);
                            }
                        }
                        write_isolation::require_volume_at(&tr, owner.volume).await?;
                        let record = current(&tr, &owner_key(ns, serial, &owner.drive))
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        if !write_window_open(record.write_after_unix_ms)
                            || recall_reserves_drive(&tr, ns, serial, &owner.drive).await?
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        let (counter, epoch) = next_epoch_at(&tr, ns).await?;
                        let history =
                            prepare_fault_authority(&tr, serial, route, owner, epoch).await?;
                        let writer = encode_writer(&VolumeWriteBinding {
                            drive: owner.drive.clone(),
                            claim: owner.claim,
                            epoch,
                            recovering: previous.is_some(),
                            space: None,
                            #[cfg(feature = "fdb")]
                            qualified_paged: None,
                            #[cfg(feature = "fdb")]
                            open_paged: None,
                        })?;
                        // Domain errors returned by retry_result commit queued
                        // mutations. Finish all fallible preparation first.
                        tr.set(&counter, &epoch.to_be_bytes());
                        // Keep the previous boundary for recovery. Its epoch cannot authorize I/O.
                        tr.set(&key(ns, owner.volume), &writer);
                        if let Some(history) = history {
                            tr.set(&fault_authority_key(ns, owner.volume), &history);
                        }
                        Ok(epoch)
                    }
                    .await,
                )
            })
            .await?
    }

    /// Publish only the actor's exact retained paged session as a routing
    /// hint; the actual body reservation still proves the full write lane.
    #[cfg(feature = "fdb")]
    pub(crate) async fn qualify_paged_route(
        &self,
        route: ActiveLibraryRoute,
        original: &ActiveFileIntent,
        reservation: crate::scsi::reservation::ReservationKey,
        witness: &crate::ltfs::volume::PagedRouteWitness,
        shared: bool,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = require_for_route(
                            &tr,
                            &original.library_serial,
                            route,
                            original.owner_epoch,
                            original.volume_id,
                        )
                        .await?;
                        let mut writer = writer_at(&tr, ns, original.volume_id)
                            .await?
                            .filter(|writer| {
                                writer.epoch == original.owner_epoch
                                    && !writer.recovering
                                    && writer.claim.reservation() == reservation
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        let qualification = super::reservation::qualify_route_at(
                            &tr,
                            original,
                            route,
                            original.owner_epoch,
                            reservation,
                            witness,
                            shared,
                        )
                        .await?;
                        writer.qualified_paged = Some(qualification);
                        writer.open_paged = None;
                        store_writer(&tr, ns, original.volume_id, &writer)
                    }
                    .await,
                )
            })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn fixture_qualified_route_stale_witness(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        pool: &PoolRecord,
    ) {
        let key = key(route.route.namespace, owner.volume);
        let tr = self.db.create_trx().unwrap();
        let raw = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        for scenario in 0..3 {
            let mut forged: VolumeWriteBinding = serde_json::from_slice(&raw).unwrap();
            match scenario {
                0 => forged.qualified_paged = None,
                1 => forged.claim.round += 1,
                2 => forged
                    .qualified_paged
                    .as_mut()
                    .unwrap()
                    .fixture_stale_root(),
                _ => unreachable!(),
            }
            let tr = self.db.create_trx().unwrap();
            tr.set(&key, &encode_writer(&forged).unwrap());
            tr.commit().await.unwrap();
            assert!(
                self.loaded_write_candidate(serial, route, &owner.drive, pool)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        let tr = self.db.create_trx().unwrap();
        tr.set(&key, &raw);
        tr.commit().await.unwrap();
        assert!(
            self.loaded_write_candidate(serial, route, &owner.drive, pool)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[cfg(feature = "fdb")]
    pub(crate) async fn clear_qualified_paged_route(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = require_for_route(&tr, serial, route, epoch, volume).await?;
                        let mut writer = writer_at(&tr, ns, volume)
                            .await?
                            .filter(|writer| writer.epoch == epoch)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if writer.qualified_paged.take().is_some()
                            | writer.open_paged.take().is_some()
                        {
                            store_writer(&tr, ns, volume, &writer)?;
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn record_drive_write_space(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        previous: ActiveIndexIdentity,
        remaining: u64,
        boundary: DriveAppendBoundary,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let volume = previous.volume_uuid;
                        let ns = require_for_route(&tr, serial, route, epoch, volume).await?;
                        if active_volume::observed_at(&tr, serial, volume).await?.1 != previous {
                            return Err(CatalogError::Incomplete);
                        }
                        let generation = previous
                            .generation
                            .checked_add(1)
                            .ok_or(CatalogError::Invalid("卷代次溢出"))?;
                        if !reservation::volume_reservations_empty(&tr, volume, generation).await?
                            || active_volume::recovery_active(&tr, volume).await?
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        let mut writer = writer_at(&tr, ns, volume)
                            .await?
                            .filter(|writer| writer.epoch == epoch)
                            .ok_or(CatalogError::OwnerFenced)?;
                        // Revalidate the witness after positioning. A retained
                        // synchronous metadata S4 may already be observed while
                        // the durable append cursor still names its predecessor.
                        if writer.recovering {
                            return Err(CatalogError::Incomplete);
                        }
                        match boundary {
                            DriveAppendBoundary::Confirmed(eod) => {
                                let expected = append_tail(epoch, previous, eod)?;
                                if tr
                                    .get(&append_tail_key(ns, volume), false)
                                    .await?
                                    .as_deref()
                                    != Some(expected.as_slice())
                                {
                                    return Err(CatalogError::Incomplete);
                                }
                            }
                            DriveAppendBoundary::Mounted(eod) => {
                                let (tail, state) =
                                    check_mounted_tail(&tr, ns, epoch, previous, eod).await?;
                                if state != StoredAppendTail::Current {
                                    // A newly bound writer has no append cursor.
                                    // Its exact clean mount authenticates the
                                    // observed import or later settled index.
                                    // An existing older cursor can only advance
                                    // over an independently recorded legacy S4.
                                    if state == StoredAppendTail::Older {
                                        let (kind, index) = active_volume::history_at(
                                            &tr,
                                            serial,
                                            volume,
                                            previous.generation,
                                        )
                                        .await?;
                                        if index != previous
                                            || !matches!(
                                                kind,
                                                active_volume::IndexKind::NodeMutation(_)
                                                    | active_volume::IndexKind::NodeDiscard(_)
                                                    | active_volume::IndexKind::NodeRename(_)
                                                    | active_volume::IndexKind::NodeRenameDiscard(
                                                        _
                                                    )
                                                    | active_volume::IndexKind::ReclaimMetadata(_)
                                                    | active_volume::IndexKind::ReclaimRecovery(_)
                                            )
                                        {
                                            return Err(CatalogError::Incomplete);
                                        }
                                    }
                                    // Neither a fresh nor an older cursor may
                                    // bypass an unresolved original operation.
                                    reservation::require_no_deferred_at(&tr, ns, volume).await?;
                                    control::node_attempts::require_no_node_pending_at(&tr, volume)
                                        .await?;
                                    if !reservation::volume_reservations_empty(
                                        &tr,
                                        volume,
                                        previous.generation,
                                    )
                                    .await?
                                    {
                                        return Err(CatalogError::Incomplete);
                                    }
                                    tr.set(&append_tail_key(ns, volume), &tail);
                                }
                            }
                        }
                        writer.space = Some(WriteSpace {
                            generation,
                            remaining,
                        });
                        store_writer(&tr, ns, volume, &writer)?;
                        tr.set(&capacity_key(volume), &remaining.to_be_bytes());
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn current_volume_writer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<Option<u64>> {
        let tr = self.db.create_trx()?;
        let ns = drive_namespace(&tr, serial, route).await?;
        check_loaded(&tr, ns, serial, owner).await?;
        Ok(writer_at(&tr, ns, owner.volume)
            .await?
            .filter(|writer| writer.drive == owner.drive && writer.claim == owner.claim)
            .map(|writer| writer.epoch))
    }

    pub(crate) async fn loaded_writer_exists(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        volume: Uuid,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let ns = drive_namespace(&tr, serial, route).await?;
        volume_has_writer(&tr, ns, volume).await
    }

    pub(crate) async fn require_maintenance_writer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
        reservation: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns =
            require_deferred_checkpoint_writer_at(&tr, serial, route, epoch, volume, reservation)
                .await?;
        require_execution_at(&tr, ns, volume, epoch).await?;
        control::management::handoff::drive::require_unsealed(&tr, ns, serial).await?;
        if !control::management::handoff::drive::release_checkpoint_scoped_at(
            &tr, ns, serial, volume,
        )
        .await?
        {
            return Err(CatalogError::PoolBusy);
        }
        Ok(())
    }

    pub(crate) async fn require_volume_writer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        volume: Uuid,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_write_execution_for_route(&tr, serial, route, epoch, volume)
            .await
            .map(|_| ())
    }
}
