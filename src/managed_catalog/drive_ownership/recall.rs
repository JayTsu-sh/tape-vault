//! A physical library has one outstanding drive recall. Only the invocation
//! that commits a movement intent may issue its CDB. Successors observe it.
use super::*;
use crate::changer::element::ElementAddressMap;
use serde::{Deserialize, Serialize};
use std::time::Duration;

mod read_waiters;
mod turns;
use read_waiters::ReadWaiters;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DriveRecall {
    pub(crate) id: Uuid,
    pub(crate) volume: Uuid,
    pub(crate) pool: Uuid,
    pub(crate) barcode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_unix_ms: Option<u64>,
    pub(crate) phase: RecallPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    yield_after_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timing: Option<RecallTiming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) write: Option<WriteRecall>,
    admitted_step: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unload_rejection: Option<RecallRejection>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RecallTiming {
    timeout_ms: u64,
    yield_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    writer_yield_ready: bool,
}

impl RecallTiming {
    fn valid(self, read: bool) -> bool {
        self.timeout_ms != 0
            && self
                .yield_after_ms
                .is_none_or(|after| read && after != 0 && after < self.timeout_ms)
            && (!self.writer_yield_ready || self.yield_after_ms.is_some())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallRejection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inventory: Option<RejectionInventory>,
    status: u8,
    sense: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RejectionInventory {
    changer: DeviceClaim,
    command: Uuid,
    drive_claim: DeviceClaim,
    sampled_version: i64,
    pub(crate) revision: Option<[u8; 24]>,
}

#[derive(Clone, Copy)]
pub(crate) struct InventorySample {
    version: i64,
    drive_claim: DeviceClaim,
}

impl RecallRejection {
    fn valid(&self) -> bool {
        self.status == 2
            && crate::scsi::sense::SenseInfo::from_bytes(&self.sense)
                .current_condition()
                .is_some_and(|(key, _, _)| key == 5)
    }
}

const RECALL_REJECTED: &str = "本次召回的 UNLOAD 已被设备拒绝";

impl CatalogError {
    pub(crate) fn recall_rejected(&self) -> bool {
        matches!(self.domain(), Self::Invalid(RECALL_REJECTED))
    }
}

impl DriveRecall {
    pub(crate) fn unstarted(&self) -> bool {
        matches!(
            self.phase,
            RecallPhase::Waiting
                | RecallPhase::Offered { .. }
                | RecallPhase::Accepted {
                    plan: RecallPlan { eviction: None, .. }
                }
        )
    }

    fn timing(&self) -> RecallTiming {
        self.timing.unwrap_or_else(|| {
            // An upgraded owner cannot reconstruct the age of a legacy
            // request. Give it a fresh observation window and keep its phase.
            let deferred = self
                .write
                .as_ref()
                .is_some_and(|write| write.resume.is_some());
            RecallTiming {
                timeout_ms: if deferred { 30_000 } else { 600_000 },
                yield_after_ms: self.yield_after_unix_ms.map(|_| 5_000),
                writer_yield_ready: false,
            }
        })
    }

    fn can_yield_writer(&self) -> bool {
        self.write.is_none() && self.timing().yield_after_ms.is_some()
    }

    pub(crate) fn may_yield_writer(&self) -> bool {
        self.can_yield_writer() && self.timing().writer_yield_ready
    }

    fn rotates_for_write(&self) -> bool {
        self.write.as_ref().is_some_and(|write| write.rotate_writer)
    }

    pub(crate) fn may_rotate_writer(&self) -> bool {
        self.rotates_for_write() || self.may_yield_writer()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, tag = "phase", rename_all = "snake_case")]
pub(crate) enum RecallPhase {
    Waiting,
    Unthreading {
        plan: RecallPlan,
    },
    Unthreaded {
        plan: RecallPlan,
    },
    Returning {
        plan: RecallPlan,
        changer: DeviceClaim,
    },
    Offered {
        plan: RecallPlan,
    },
    Accepted {
        plan: RecallPlan,
    },
    Moving {
        plan: RecallPlan,
        changer: DeviceClaim,
    },
    Moved {
        plan: RecallPlan,
        changer: DeviceClaim,
    },
    Threading {
        plan: RecallPlan,
        changer: DeviceClaim,
    },
}

/// In-memory reference to an existing checkpoint. Never persisted independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChangerMoveIntent {
    pub(crate) operation: Uuid,
    pub(crate) command: Option<Uuid>,
    pub(crate) source: u16,
    pub(crate) destination: u16,
}

impl ManagedCatalog {
    /// Scheduling only. A recorded intent cannot establish dispatch, success,
    /// permission, or even that the previous executor is still running.
    pub(crate) async fn changer_probe_intent(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: DeviceClaim,
        remaining: Duration,
    ) -> Result<Option<ChangerMoveIntent>> {
        owner.validate()?;
        let tr = self.db.create_trx()?;
        tr.set_option(foundationdb::options::TransactionOption::Timeout(
            remaining.as_millis().clamp(1, 250) as i32,
        ))?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if ready_changer_at(&tr, ns, serial).await? != Some(owner) {
            return Ok(None);
        }
        if let Some(recall) = pending(&tr, ns, serial).await?
            && let Some(intent) = recall.move_intent(owner)
        {
            return Ok(Some(intent));
        }
        control::management::moves::pending_probe_intent(&tr, ns, serial, owner).await
    }
}

impl ChangerMoveIntent {
    async fn require_pending(
        self,
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        prior: DeviceClaim,
    ) -> Result<()> {
        let matches = match self.command {
            Some(command) => {
                control::management::moves::matches_interrupted_move(
                    tr, ns, serial, prior, self, command,
                )
                .await?
            }
            None => {
                pending(tr, ns, serial)
                    .await?
                    .and_then(|r| r.move_intent(prior))
                    == Some(self)
            }
        };
        if matches {
            Ok(())
        } else {
            Err(CatalogError::OwnerFenced)
        }
    }
}

impl DriveRecall {
    fn move_intent(self, owner: DeviceClaim) -> Option<ChangerMoveIntent> {
        let (source, destination) = match self.phase {
            RecallPhase::Moving { plan, changer } if changer == owner => {
                (plan.source, plan.destination)
            }
            RecallPhase::Returning { plan, changer } if changer == owner => {
                (plan.destination, plan.eviction?.home)
            }
            _ => return None,
        };
        Some(ChangerMoveIntent {
            operation: self.id,
            command: None,
            source,
            destination,
        })
    }

    pub(crate) fn matches_read_movement(&self, request: &RecallRequest) -> bool {
        request.write.is_none()
            && self.write.is_none()
            && self.pool == request.pool
            && self.volume == request.volume
            && matches!(
                self.phase,
                RecallPhase::Moving { .. } | RecallPhase::Threading { .. }
            )
    }
}

impl RecallPhase {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Waiting | Self::Offered { .. } | Self::Accepted { .. } => "waiting",
            Self::Unthreaded { .. } | Self::Moved { .. } => "recovering",
            Self::Unthreading { .. }
            | Self::Returning { .. }
            | Self::Moving { .. }
            | Self::Threading { .. } => "unconfirmed",
        }
    }

    pub(crate) fn plan(&self) -> Option<&RecallPlan> {
        match self {
            Self::Waiting => None,
            Self::Unthreading { plan }
            | Self::Unthreaded { plan }
            | Self::Returning { plan, .. }
            | Self::Offered { plan }
            | Self::Accepted { plan }
            | Self::Moving { plan, .. }
            | Self::Moved { plan, .. }
            | Self::Threading { plan, .. } => Some(plan),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallPlan {
    pub(crate) drive: String,
    pub(crate) claim: DeviceClaim,
    pub(crate) density: u16,
    pub(crate) source: u16,
    pub(crate) destination: u16,
    pub(crate) eviction: Option<RecallEviction>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) eviction_only: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallEviction {
    pub(crate) map: ElementAddressMap,
    pub(crate) media_identity: Option<Uuid>,
    pub(crate) volume: Uuid,
    pub(crate) pool: Uuid,
    pub(crate) barcode: String,
    pub(crate) home: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) writer_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    other_writer: Option<String>,
}

// An absent replacement writer is valid for a cold read only when the
// physical map and the active library configuration agree on one drive.
fn sole_drive(devices: &[String], serial: &str, drive: &str, drive_count: u16) -> bool {
    drive_count == 1
        && devices.len() == 2
        && serial != drive
        && devices.iter().any(|device| device == serial)
        && devices.iter().any(|device| device == drive)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteRecall {
    pub(crate) avoid_node: Option<u8>,
    /// A postponed body is stored on this drive worker's node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resume: Option<(String, u8)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) member: Option<Uuid>,
    /// Native upload identity survives individual scheduler waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) upload: Option<Uuid>,
    /// The original management epoch for a node task whose UUID is `recall.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) node_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) rotate_writer: bool,
    /// Ordinary write rotation is limited to a volume with known insufficient
    /// body or closing capacity for this original request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) capacity_required: Option<u64>,
}

enum RecallAdmission {
    Advance,
    UnloadGood,
    Unload(Option<ActiveIndexIdentity>),
    NotIssued,
}

pub(crate) struct RecallRequest {
    pub(crate) id: Uuid,
    pub(crate) volume: Uuid,
    pub(crate) pool: Uuid,
    pub(crate) timeout: Duration,
    pub(crate) yield_after: Option<Duration>,
    pub(crate) write: Option<WriteRecall>,
}

impl RecallRequest {
    // Resolve the staged body's operation domain in the transaction that
    // checks its refusal and persists the recall. Do not trust a worker hint.
    async fn resolved_write(&self, tr: &Transaction, ns: Uuid) -> Result<Option<WriteRecall>> {
        let mut intent = self.write.clone();
        if let Some(write) = intent.as_mut().filter(|w| w.resume.is_some()) {
            let member = control::replicated_pools::archive::authorize_recall(
                tr, ns, self.pool, self.id, None, true,
            )
            .await?;
            write.member = member.then_some(self.id);
            write.upload = (!member).then_some(self.id);
        }
        Ok(intent)
    }
}

pub(crate) struct RecallCandidate<'a> {
    pub(crate) map: &'a ElementAddressMap,
    pub(crate) drive: &'a str,
    pub(crate) density: u16,
    pub(crate) source: u16,
    pub(crate) destination: u16,
    pub(crate) loaded: Option<(&'a str, u16, Option<Uuid>)>,
    pub(crate) mounted: &'a [&'a str],
    pub(crate) other_drives: &'a [String],
    pub(crate) allow_writer: bool,
    pub(crate) kind: RecallCandidateKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecallCandidateKind {
    Load,
    BlockedByMountLimit,
    FreeMount,
}

fn recall_key(ns: Uuid, serial: &str) -> Vec<u8> {
    [PREFIX, b"drive-recall/1/", ns.as_bytes(), serial.as_bytes()].concat()
}

fn clear_recall(tr: &Transaction, ns: Uuid, serial: &str, recall: &DriveRecall) {
    tr.clear(&recall_key(ns, serial));
    if recall.write.is_none() {
        ReadWaiters::new(ns, serial, recall.id).clear(tr);
    }
}

// A scheduler invocation owns timeout/cancellation. A refused eviction belongs
// to the durable operation even if the next invocation generates another UUID.
fn rejection_key(
    ns: Uuid,
    serial: &str,
    id: Uuid,
    pool: Uuid,
    write: Option<&WriteRecall>,
) -> Vec<u8> {
    let (domain, operation, epoch) = match write {
        Some(WriteRecall {
            node_epoch: Some(epoch),
            ..
        }) => ("node", id, *epoch),
        Some(WriteRecall {
            member: Some(member),
            ..
        }) => ("member", *member, 0),
        Some(write) => ("write", write.upload.unwrap_or(id), 0),
        None => ("read", id, 0),
    };
    [
        PREFIX,
        b"drive-recall-rejected/2/",
        ns.as_bytes(),
        serial.as_bytes(),
        b"/",
        domain.as_bytes(),
        b"/",
        pool.as_bytes(),
        &epoch.to_be_bytes(),
        operation.as_bytes(),
    ]
    .concat()
}

impl DriveRecall {
    fn rejection_key(&self, ns: Uuid, serial: &str) -> Vec<u8> {
        rejection_key(ns, serial, self.id, self.pool, self.write.as_ref())
    }
}

fn recent_read_key(ns: Uuid, serial: &str, drive: &str) -> Vec<u8> {
    [
        PREFIX,
        b"drive-read-recency/1/",
        ns.as_bytes(),
        serial.as_bytes(),
        b"/",
        drive.as_bytes(),
    ]
    .concat()
}

#[derive(Deserialize, Serialize)]
struct RecentRead {
    claim: DeviceClaim,
    volume: Uuid,
    version: i64,
}

pub(in crate::managed_catalog) async fn record_access_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: &DriveReadOwner,
) -> Result<()> {
    let version = tr.get_read_version().await?;
    write(
        tr,
        &recent_read_key(ns, serial, &owner.drive),
        &RecentRead {
            claim: owner.claim,
            volume: owner.volume,
            version,
        },
    )
}

pub(in crate::managed_catalog) async fn node_recall_to_clear(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
    finishing: bool,
) -> Result<Option<Vec<u8>>> {
    let Some(recall) = pending(tr, ns, serial).await?.filter(|recall| {
        recall.id == operation
            && recall.write.as_ref().and_then(|write| write.node_epoch) == Some(epoch)
    }) else {
        return Ok(None);
    };
    if recall.unstarted() {
        return Ok(Some(recall_key(ns, serial)));
    }
    if finishing {
        Ok(None)
    } else {
        Err(CatalogError::Incomplete)
    }
}

fn changer_key(ns: Uuid, serial: &str) -> Vec<u8> {
    [
        PREFIX,
        b"drive-recall-changer/1/",
        ns.as_bytes(),
        serial.as_bytes(),
    ]
    .concat()
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Changer {
    pub(super) claim: DeviceClaim,
    previous: Option<DeviceClaim>,
    ready: bool,
}

fn invalid() -> CatalogError {
    CatalogError::Corrupt("驱动器冷读检查点无效")
}

/// Resolve a frozen changer to the physical holder, never to an unissued
/// successor. The caller verifies the final receipt before retiring any rekeys.
pub(super) async fn fc_switch_changer_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    ordinary: Option<&super::OrdinaryFence>,
    quiesced: Option<&super::QuiescedDevice>,
    original_pr: Option<&super::PrRegistrationEvidence>,
) -> Result<Option<Changer>> {
    let Some(saved) = changer_at(tr, ns, serial).await? else {
        return if ordinary.is_none() && quiesced.is_none() {
            Ok(None)
        } else {
            Err(CatalogError::OnboardFenceUnconfirmed)
        };
    };
    let pending = quiesced.is_some_and(super::QuiescedDevice::pending);
    if saved.ready && ordinary.is_none() && !pending {
        return Ok(Some(saved));
    }
    let prior = saved
        .previous
        .filter(|prior| !saved.ready && prior.round < saved.claim.round)
        .ok_or(CatalogError::OnboardFenceUnconfirmed)?;
    if let Some(intent) = ordinary.filter(|o| o.issue.is_some()) {
        if prior.node == saved.claim.node
            || intent.claim != saved.claim
            || !quiesced.is_none_or(|stop| stop.superseded_by(prior, saved.claim))
        {
            return Err(CatalogError::OnboardFenceUnconfirmed);
        }
        return Ok(Some(Changer {
            previous: None,
            ..saved
        }));
    }
    if let Some(stop) = quiesced.filter(|s| s.pending()) {
        // A delayed conditional REGISTER may have replaced the stopped
        // key after a later claim was admitted. All competing rekeys require
        // that same (now absent) key. An issued cross-node claim was handled above.
        let successor_valid = if prior.node == saved.claim.node {
            ordinary.is_none()
        } else {
            ordinary.is_some_and(|o| o.claim == saved.claim)
        };
        if !successor_valid
            || stop.prior != prior
            || !stop.targets.iter().all(|c| {
                c.node == prior.node && c.round > prior.round && c.round <= saved.claim.round
            })
            || !stop
                .target_issues
                .iter()
                .all(|(c, _)| stop.targets.contains(c))
        {
            return Err(CatalogError::OnboardFenceUnconfirmed);
        }
        let holder = original_pr
            .map(|proof| &proof.status)
            .and_then(|status| stop.confirmed_holder(status).ok())
            // A recorded receipt for the latest claim can still settle
            // without an original-port observation. The caller verifies it.
            .unwrap_or(saved.claim);
        if holder == prior
            || stop.targets.iter().filter(|&&c| c == holder).count() != 1
            || stop
                .target_issues
                .iter()
                .filter(|(c, _)| *c == holder)
                .count()
                != 1
        {
            return Err(CatalogError::OnboardFenceUnconfirmed);
        }
        return Ok(Some(Changer {
            claim: holder,
            previous: None,
            ready: false,
        }));
    }
    let unissued = if prior.node == saved.claim.node {
        ordinary.is_none() && quiesced.is_some_and(|stop| stop.prior == prior)
    } else {
        ordinary.is_some_and(|intent| intent.claim == saved.claim)
    };
    if !unissued {
        return Err(CatalogError::OnboardFenceUnconfirmed);
    }
    Ok(Some(Changer {
        claim: prior,
        previous: None,
        ready: false,
    }))
}

pub(super) fn fence_changer_for_fc_switch_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    saved: Changer,
) -> Result<()> {
    write(
        tr,
        &changer_key(ns, serial),
        &Changer {
            ready: false,
            ..saved
        },
    )
}

pub(in crate::managed_catalog) async fn release_claim(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DeviceClaim>> {
    Ok(changer_at(tr, ns, serial).await?.map(|record| record.claim))
}

pub(in crate::managed_catalog) async fn settled_release_claim(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DeviceClaim>> {
    match changer_at(tr, ns, serial).await? {
        Some(record) if record.ready => Ok(Some(record.claim)),
        Some(_) => Err(CatalogError::PoolBusy),
        None => Ok(None),
    }
}

async fn load<T: serde::de::DeserializeOwned>(tr: &Transaction, key: &[u8]) -> Result<Option<T>> {
    tr.get(key, false)
        .await?
        .map(|raw| serde_json::from_slice(&raw).map_err(|_| invalid()))
        .transpose()
}

fn write<T: Serialize>(tr: &Transaction, key: &[u8], value: &T) -> Result<()> {
    tr.set(key, &serde_json::to_vec(value).map_err(|_| invalid())?);
    Ok(())
}

pub(in crate::managed_catalog) async fn pending(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DriveRecall>> {
    let Some(recall) = load::<DriveRecall>(tr, &recall_key(ns, serial)).await? else {
        return Ok(None);
    };
    let valid_timing = match (
        recall.timing,
        recall.expires_unix_ms,
        recall.yield_after_unix_ms,
    ) {
        (Some(timing), None, None) => timing.valid(recall.write.is_none()),
        (None, Some(expires), legacy_yield) => {
            expires != 0
                && legacy_yield.is_none_or(|at| at != 0 && at < expires && recall.write.is_none())
        }
        _ => false,
    };
    if recall.unload_rejection.as_ref().is_some_and(|proof| {
        !proof.valid()
            || !matches!(&recall.phase,RecallPhase::Unthreading{plan} if plan.eviction.is_some())
    }) || recall.id.is_nil()
        || recall.volume.is_nil()
        || recall.pool.is_nil()
        || !valid_timing
        || recall.write.as_ref().is_some_and(|write| {
            write.upload.is_some_and(|id| {
                id.is_nil() || write.member.is_some() || write.node_epoch.is_some()
            }) || write.member.is_some_and(|member| member.is_nil())
                || write.rotate_writer
                    && write.member.is_none()
                    && write.node_epoch.is_none()
                    && write.capacity_required.is_none()
                || write.capacity_required.is_some()
                    && (!write.rotate_writer
                        || write.member.is_some()
                        || write.node_epoch.is_some()
                        || write.resume.is_some())
                || write
                    .node_epoch
                    .is_some_and(|epoch| epoch == 0 || write.member.is_some())
        })
        || matches!(recall.phase, RecallPhase::Waiting) != recall.admitted_step.is_none()
        || recall.admitted_step.is_some_and(|id| id.is_nil())
    {
        return Err(invalid());
    }
    control::validate_barcode(&recall.barcode)?;
    if let Some(plan) = recall.phase.plan() {
        control::validate_physical_serial(&plan.drive)?;
        plan.claim.validate()?;
        if plan.source == plan.destination || !plan.density.is_power_of_two() {
            return Err(invalid());
        }
        if plan.eviction_only
            && (plan
                .eviction
                .as_ref()
                .is_none_or(|old| old.pool != recall.pool)
                || !matches!(
                    recall.phase,
                    RecallPhase::Offered { .. }
                        | RecallPhase::Unthreading { .. }
                        | RecallPhase::Unthreaded { .. }
                        | RecallPhase::Returning { .. }
                ))
        {
            return Err(invalid());
        }
        if let Some(eviction) = &plan.eviction {
            control::validate_barcode(&eviction.barcode)?;
            if let Some(drive) = &eviction.other_writer {
                control::validate_physical_serial(drive)?;
            }
            if (eviction.other_writer.is_some() && eviction.writer_epoch.is_none())
                || (!recall.rotates_for_write()
                    && eviction.writer_epoch.is_some()
                    && eviction.other_writer.is_none()
                    && (recall.write.is_some() || plan.eviction_only || eviction.map.dt_count != 1))
                || eviction.other_writer.as_ref() == Some(&plan.drive)
                || eviction.media_identity.is_some_and(|id| id.is_nil())
                || eviction.volume.is_nil()
                || eviction.pool.is_nil()
                || eviction.volume == recall.volume
                || eviction.barcode == recall.barcode
                || eviction.home == plan.source
                || eviction.home == plan.destination
                || eviction.writer_epoch.is_some_and(|epoch| {
                    (!recall.rotates_for_write() && !recall.can_yield_writer())
                        || !volume_write_binding::is_drive_epoch(epoch)
                })
            {
                return Err(invalid());
            }
        }
        match &recall.phase {
            RecallPhase::Returning { changer, .. }
            | RecallPhase::Moving { changer, .. }
            | RecallPhase::Moved { changer, .. }
            | RecallPhase::Threading { changer, .. } => changer.validate()?,
            _ => {}
        }
    }
    Ok(Some(recall))
}

async fn changer_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<Changer>> {
    let value = load::<Changer>(tr, &changer_key(ns, serial)).await?;
    if let Some(changer) = value {
        changer.claim.validate()?;
        if let Some(old) = changer.previous {
            old.validate()?;
            if old.round >= changer.claim.round {
                return Err(invalid());
            }
        }
    }
    Ok(value)
}

pub(super) async fn latest_changer_claim_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DeviceClaim>> {
    Ok(changer_at(tr, ns, serial)
        .await?
        .map(|changer| changer.claim))
}

pub(in crate::managed_catalog) async fn changer_fencing_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DeviceClaim>> {
    Ok(changer_at(tr, ns, serial)
        .await?
        .filter(|changer| !changer.ready)
        .map(|changer| changer.claim))
}

pub(in crate::managed_catalog) async fn store_acquired_changer_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
) -> Result<()> {
    if changer_at(tr, ns, serial)
        .await?
        .is_some_and(|old| old.claim.round >= claim.round)
    {
        return Err(CatalogError::OwnerFenced);
    }
    write(
        tr,
        &changer_key(ns, serial),
        &Changer {
            claim,
            previous: None,
            ready: true,
        },
    )
}

pub(in crate::managed_catalog) async fn require_changer(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
) -> Result<()> {
    if ready_changer_at(tr, ns, serial).await? != Some(claim) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn ready_changer_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DeviceClaim>> {
    Ok(changer_at(tr, ns, serial)
        .await?
        .filter(|changer| changer.ready)
        .map(|changer| changer.claim))
}

pub(in crate::managed_catalog) async fn inventory_changer_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DeviceClaim>> {
    match control::management::handoff::drive::require_admitting(tr, ns, serial).await {
        Ok(()) => ready_changer_at(tr, ns, serial).await,
        Err(CatalogError::OwnerFenced) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) async fn require_drive_fence_available(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<Option<(DeviceClaim, Uuid)>> {
    if let Some(recall) = pending(tr, ns, serial).await?
        && recall.phase.plan().is_some_and(|plan| plan.drive == drive)
    {
        if recall.unload_rejection.is_some()
            && let RecallPhase::Unthreading { plan } = &recall.phase
            && let Some(old) = &plan.eviction
        {
            require_rejection_inventory(tr, ns, serial, &recall).await?;
            return Ok(Some((plan.claim, old.volume)));
        }
        // An offer has issued no device command. The replacement drive owner
        // must first recover its original writer, then the same recall can be offered again.
        if matches!(recall.phase, RecallPhase::Offered { .. }) {
            write(
                tr,
                &recall_key(ns, serial),
                &DriveRecall {
                    phase: RecallPhase::Waiting,
                    admitted_step: None,
                    ..recall
                },
            )?;
        } else if recall.write.is_some() || !matches!(recall.phase, RecallPhase::Moved { .. }) {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(None)
}

async fn require_target(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    recall: &DriveRecall,
) -> Result<()> {
    let placement = control::verified_placement(tr, recall.volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.namespace != ns
        || placement.library_serial != serial
        || placement.pool_id != recall.pool
        || placement.barcode != recall.barcode
    {
        return Err(CatalogError::OwnerFenced);
    }
    write_isolation::require_volume_at(tr, recall.volume).await?;
    control::logical_libraries::require_business_pool_at(tr, ns, serial, recall.pool).await?;
    if volume_write_binding::volume_has_writer(tr, ns, recall.volume).await? {
        return Err(CatalogError::OwnerFenced);
    }
    if let Some(write) = &recall.write {
        if let Some(epoch) = write.node_epoch {
            // Once admitted for a physical step, finish from the immutable
            // placement even if the logical node task was subsequently canceled.
            if recall.unstarted() {
                control::fs_node_tasks::require_node_recall_at(tr, ns, serial, epoch, recall)
                    .await?;
            }
            return Ok(());
        }
        if write.rotate_writer
            && write.capacity_required.is_none()
            && !control::replicated_pools::archive::authorize_recall(
                tr,
                ns,
                recall.pool,
                write.member.ok_or(CatalogError::OwnerFenced)?,
                Some((recall.volume, &recall.barcode)),
                recall.unstarted(),
            )
            .await?
        {
            return Err(CatalogError::OwnerFenced);
        }
        if recall.unstarted()
            && let Some(requested) = write.capacity_required
            && !volume_write_binding::capacity_fits(
                volume_write_binding::known_remaining_at(tr, recall.volume).await?,
                requested,
            )
        {
            return Err(CatalogError::PoolBusy);
        }
        volume_write_binding::require_appendable_at(
            tr,
            ns,
            serial,
            recall.pool,
            recall.volume,
            write.member,
            recall.unstarted(),
        )
        .await?;
    }
    Ok(())
}

// A rejected operation cannot free another mount. Check the whole physical
// library even when the staged upload can use only one drive on this node.
async fn has_mount_capacity(tr: &Transaction, ns: Uuid, serial: &str, pool: Uuid) -> Result<bool> {
    let settings = control::decode_pool(
        pool,
        &tr.get(&control::pool_key(ns, pool), false)
            .await?
            .ok_or(CatalogError::Incomplete)?,
    )?;
    let limit = settings.policy.mount_limit;
    if limit == 0 {
        return Ok(true);
    }
    let drives = match control::logical_libraries::pool_resources_at(tr, ns, serial, pool).await? {
        Some(resources) => resources.drives,
        None => control::management::handoff::drive::devices_at(tr, ns, serial).await?,
    };
    mount_space_at(tr, ns, serial, pool, limit, &drives).await
}

async fn mount_space_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    mut remaining: u16,
    drives: &[String],
) -> Result<bool> {
    for drive in drives {
        if drive == serial {
            continue;
        }
        let phase = current(tr, &owner_key(ns, serial, drive))
            .await?
            .map(|record| record.phase);
        let occupied = match phase {
            Some(
                Phase::Reading { volume }
                | Phase::Inspecting { volume }
                | Phase::Draining { volume },
            ) => control::verified_placement(tr, volume)
                .await?
                .is_none_or(|v| v.pool_id == pool),
            Some(Phase::Idle) => false,
            // An unverified drive can occupy at most one of this pool's mounts.
            Some(Phase::Fencing { .. } | Phase::UnassignedLoaded) | None => true,
        };
        if occupied {
            remaining -= 1;
            if remaining == 0 {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

async fn serving_writer_at(tr: &Transaction, ns: Uuid, serial: &str, drive: &str) -> Result<bool> {
    let Some(Record {
        claim,
        phase: Phase::Reading { volume },
        identity_wait: false,
        ..
    }) = current(tr, &owner_key(ns, serial, drive)).await?
    else {
        return Ok(false);
    };
    let owner = DriveReadOwner {
        drive: drive.into(),
        claim,
        volume,
    };
    if !write_isolation::drive_eligible_at(tr, drive, claim.node).await?
        || !write_isolation::volume_eligible_at(tr, volume).await?
    {
        return Ok(false);
    }
    match volume_write_binding::eviction_epoch_at(tr, ns, &owner).await {
        Ok(Some(epoch)) if !active_volume::recovery_active(tr, volume).await? => {
            match volume_write_binding::require_volume_owner(tr, ns, serial, epoch, volume).await {
                Err(error) if matches!(error.domain(), CatalogError::OwnerFenced) => Ok(false),
                result => result,
            }
        }
        Ok(_) => Ok(false),
        Err(error) if matches!(error.domain(), CatalogError::OwnerFenced) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn require_eviction_home(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    old: &RecallEviction,
    issuing: bool,
) -> Result<()> {
    use control::management::shared_ie::history::{HomeLocation, checked_home_address};
    let assignment = ManagedCatalog::verified_assignment(tr, serial, &old.barcode).await?;
    if !assignment.as_ref().is_some_and(|a| {
        (!issuing || a.allows_io())
            && a.namespace == ns
            && a.pool_id == old.pool
            && a.volume_id == Some(old.volume)
    }) {
        return Err(CatalogError::OwnerFenced);
    }
    if let Err(error) = control::management::shared_ie::history::check_robot_identity(
        tr,
        serial,
        &old.barcode,
        old.media_identity,
        false,
    )
    .await
    {
        return match error.domain() {
            CatalogError::Invalid(_) | CatalogError::Incomplete => Err(CatalogError::OwnerFenced),
            _ => Err(error),
        };
    }
    let logical = control::logical_libraries::pool_library_at(tr, ns, serial, old.pool).await?;
    match checked_home_address(
        tr,
        ns,
        serial,
        &old.barcode,
        logical,
        HomeLocation::DriveSource {
            map: &old.map,
            address: old.home,
        },
        assignment.as_ref(),
    )
    .await
    {
        Ok(Some(home)) if home == old.home => {}
        Ok(_) | Err(CatalogError::HomeConflict) => return Err(CatalogError::OwnerFenced),
        Err(error) => return Err(error),
    }
    Ok(())
}

async fn require_rejection_inventory(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    recall: &DriveRecall,
) -> Result<()> {
    let evidence = recall
        .unload_rejection
        .as_ref()
        .and_then(|r| r.inventory)
        .ok_or(CatalogError::PoolBusy)?;
    let plan = recall.phase.plan().ok_or_else(invalid)?;
    let old = plan.eviction.as_ref().ok_or_else(invalid)?;
    let record = current(tr, &owner_key(ns, serial, &plan.drive))
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    if record.claim != evidence.drive_claim {
        return Err(CatalogError::PoolBusy);
    }
    let version = tr.get_read_version().await?;
    if recall.admitted_step != Some(evidence.command)
        || !version
            .checked_sub(evidence.sampled_version)
            .is_some_and(|age| (0..10_000_000).contains(&age))
    {
        return Err(CatalogError::PoolBusy);
    }
    if ready_changer_at(tr, ns, serial).await? != Some(evidence.changer) {
        return Err(CatalogError::PoolBusy);
    }
    require_eviction_home(tr, ns, serial, old, false).await
}

async fn require_plan(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    recall: &DriveRecall,
    plan: &RecallPlan,
    expected: Phase,
) -> Result<Record> {
    require_target(tr, ns, serial, recall).await?;
    require_read_role(tr, ns, &plan.drive).await?;
    if !plan.eviction_only {
        control::logical_libraries::require_automatic_resource_claims(
            tr,
            ns,
            serial,
            recall.pool,
            &plan.drive,
            Some(plan.source),
        )
        .await?;
    }
    if plan.eviction_only
        && (expected == Phase::Idle
            || plan
                .eviction
                .as_ref()
                .is_none_or(|old| old.pool != recall.pool))
    {
        return Err(CatalogError::OwnerFenced);
    }
    let state = current(tr, &owner_key(ns, serial, &plan.drive))
        .await?
        .filter(|record| {
            record.claim == plan.claim
                && (!matches!(expected, Phase::Reading { .. }) || !record.identity_wait)
                && record.phase == expected
                && (plan.eviction_only || record.densities & plan.density != 0)
        })
        .ok_or(CatalogError::OwnerFenced)?;
    if !write_isolation::drive_eligible_at(tr, &plan.drive, plan.claim.node).await? {
        return Err(CatalogError::OwnerFenced);
    }
    if let Some(old) = &plan.eviction {
        write_isolation::require_volume_at(tr, old.volume).await?;
    }
    if let Some(write) = recall.write.as_ref().filter(|_| !plan.eviction_only) {
        if let Some((drive, node)) = &write.resume {
            if *drive != plan.drive || *node != plan.claim.node {
                return Err(CatalogError::OwnerFenced);
            }
        } else if plan.eviction.is_some() && !write.rotate_writer {
            return Err(CatalogError::OwnerFenced);
        }
        let policy = control::management::extensions::settings(tr, ns, &plan.drive).await?;
        if state.write_densities & plan.density == 0
            || write.avoid_node == Some(plan.claim.node)
            || !policy["role"]
                .as_str()
                .is_some_and(|role| role.contains('m'))
        {
            return Err(CatalogError::OwnerFenced);
        }
    }
    if let Some(old) = &plan.eviction {
        if state.recall_mount.is_some_and(|mount| {
            mount.address != plan.destination
                || mount.volume != old.volume
                || mount.identity.is_some() && mount.identity != old.media_identity
        }) {
            return Err(CatalogError::OwnerFenced);
        }
        if matches!(expected, Phase::Reading { .. })
            && tr
                .get(&recall.rejection_key(ns, serial), false)
                .await?
                .is_some()
        {
            return Err(CatalogError::OwnerFenced);
        }
        let issuing = matches!(expected, Phase::Reading { .. })
            || matches!(recall.phase, RecallPhase::Unthreaded { .. });
        require_eviction_home(tr, ns, serial, old, issuing).await?;
    }
    if let Some(old) = plan.eviction.as_ref().filter(|_| expected != Phase::Idle) {
        let owner = DriveReadOwner {
            drive: plan.drive.clone(),
            claim: plan.claim,
            volume: old.volume,
        };
        if matches!(expected, Phase::Reading { .. })
            && let Some(drive) = old.other_writer.as_deref()
            && !serving_writer_at(tr, ns, serial, drive).await?
        {
            return Err(CatalogError::OwnerFenced);
        }
        if volume_write_binding::eviction_epoch_at(tr, ns, &owner).await? != old.writer_epoch
            || (old.writer_epoch.is_some()
                && matches!(recall.phase, RecallPhase::Waiting)
                && !recall.may_rotate_writer())
        {
            return Err(CatalogError::OwnerFenced);
        }
        if matches!(recall.phase, RecallPhase::Waiting)
            && let Some(requested) = recall
                .write
                .as_ref()
                .and_then(|write| write.capacity_required)
            && !volume_write_binding::capacity_rotation_required_at(
                tr,
                ns,
                serial,
                recall.pool,
                old.volume,
                requested,
            )
            .await?
        {
            return Err(CatalogError::OwnerFenced);
        }
        if matches!(expected, Phase::Reading { .. })
            && recall.write.is_none()
            && old.writer_epoch.is_some()
            && old.other_writer.is_none()
        {
            let devices = control::management::handoff::drive::devices_at(tr, ns, serial).await?;
            if plan.eviction_only || !sole_drive(&devices, serial, &plan.drive, old.map.dt_count) {
                return Err(CatalogError::OwnerFenced);
            }
            if matches!(recall.phase, RecallPhase::Waiting) {
                let (_, index) = active_volume::observed_at(tr, serial, old.volume).await?;
                volume_write_binding::require_eviction_preflight(tr, serial, old.volume, index)
                    .await?;
            }
        }
        let placement = control::verified_placement(tr, old.volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != ns
            || placement.library_serial != serial
            || placement.pool_id != old.pool
            || placement.barcode != old.barcode
        {
            return Err(CatalogError::OwnerFenced);
        }
        control::logical_libraries::require_automatic_resource_claims(
            tr,
            ns,
            serial,
            old.pool,
            &plan.drive,
            Some(old.home),
        )
        .await?;
    }
    Ok(state)
}

pub(super) async fn require_recalled_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
) -> Result<Uuid> {
    let ns = read_namespace(tr, serial, route).await?;
    let recall = pending(tr, ns, serial)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    if recall.volume != owner.volume {
        return Err(CatalogError::OwnerFenced);
    }
    let (RecallPhase::Moved { plan, .. } | RecallPhase::Threading { plan, .. }) = &recall.phase
    else {
        return Err(CatalogError::OwnerFenced);
    };
    if plan.claim != owner.claim || plan.drive != owner.drive {
        return Err(CatalogError::OwnerFenced);
    }
    require_plan(tr, ns, serial, &recall, plan, Phase::Idle).await?;
    Ok(ns)
}

impl ManagedCatalog {
    /// Resume an original recall after a successor has fenced the drive. Moved
    /// proves the changer finished and the predecessor never admitted LOAD.
    pub(crate) async fn recover_moved_read_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        densities: (u16, u16),
    ) -> Result<Option<Uuid>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        let Some(mut recall) = pending(&tr, ns, serial).await? else {
                            return Ok(None);
                        };
                        let RecallPhase::Moved { plan, changer } = &recall.phase else {
                            return Ok(None);
                        };
                        if plan.drive != drive || recall.write.is_some() {
                            return Ok(None);
                        }
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key)
                            .await?
                            .filter(|record| record.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if record.phase == Phase::Idle && plan.claim == claim {
                            return Ok(Some(recall.id));
                        }
                        if !matches!(record.phase, Phase::Fencing { .. })
                            || plan.claim.round >= claim.round
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut plan = plan.clone();
                        plan.claim = claim;
                        recall.phase = RecallPhase::Moved {
                            plan: plan.clone(),
                            changer: *changer,
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: Phase::Idle,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        require_plan(&tr, ns, serial, &recall, &plan, Phase::Idle).await?;
                        write(&tr, &recall_key(ns, serial), &recall)?;
                        Ok(Some(recall.id))
                    }
                    .await,
                )
            })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn fence_test_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<()> {
        self.begin_recall_changer(
            serial,
            route,
            claim,
            &PrStatus {
                generation: 0,
                keys: Vec::new(),
                holder: None,
            },
        )
        .await?;
        let issue = Uuid::new_v4();
        for update in [
            super::InitialRegistrationUpdate::Issue,
            super::InitialRegistrationUpdate::Confirm,
        ] {
            self.update_initial_registration(serial, route, serial, claim, issue, update)
                .await?;
        }
        self.confirm_recall_changer(serial, route, claim).await
    }

    #[cfg(test)]
    pub(crate) async fn begin_recall_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        observed: &PrStatus,
    ) -> Result<super::DeviceFencePlan> {
        self.begin_recall_changer_on_target(serial, route, claim, observed, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn changer_reentry_blocked(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        prior: DeviceClaim,
    ) -> Result<bool> {
        self.changer_reentry_after_move(serial, route, prior, None)
            .await
    }

    /// Only used after a negative capability and a successful reopen.
    /// True means an independent stop proof is still required on this node.
    pub(crate) async fn changer_reentry_after_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        prior: DeviceClaim,
        intent: Option<ChangerMoveIntent>,
    ) -> Result<bool> {
        prior.validate()?;
        let tr = self.db.create_trx()?;
        tr.set_option(foundationdb::options::TransactionOption::Timeout(250))?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if ready_changer_at(&tr, ns, serial).await? != Some(prior) {
            return Ok(false);
        }
        // An explicit reload has its own release proof and admission path.
        if control::management::handoff::read_at(&tr, ns, serial, None)
            .await?
            .is_some_and(|h| h.phase == LibraryHandoffPhase::Acquiring)
        {
            return Ok(false);
        }
        let key = super::quiesced_device_key(ns, serial, serial);
        let saved = super::load_quiesced_device(&tr, &key).await?;
        if let Some(intent) = intent {
            if saved.as_ref().is_some_and(|s| s.prior != prior) {
                return Err(CatalogError::OwnerFenced);
            }
            if saved.is_none() {
                intent.require_pending(&tr, ns, serial, prior).await?;
            }
        }
        Ok(saved.is_none_or(|saved| saved.prior != prior))
    }

    #[cfg(test)]
    pub(crate) async fn begin_recall_changer_on_target(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        observed: &PrStatus,
        scope: Option<super::FcPrNexus>,
    ) -> Result<super::DeviceFencePlan> {
        self.begin_changer_fence(serial, route, claim, observed, scope, None)
            .await
    }

    pub(crate) async fn begin_changer_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        observed: &PrStatus,
        scope: Option<super::FcPrNexus>,
        stopped: Option<(DeviceClaim, ChangerMoveIntent)>,
    ) -> Result<super::DeviceFencePlan> {
        claim.validate()?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        crate::managed_catalog::library_registry::require_onboard_changer_round_at(
                            &tr, serial, claim,
                        )
                        .await?;
                        crate::managed_catalog::library_registry::require_onboard_advance_at(
                            &tr, serial,
                        )
                        .await?;
                        if !control::reclaim::drive_pair::has_layout_at(&tr, ns, serial).await? {
                            control::management::moves::require_changer_recovery_at(
                                &tr, ns, serial,
                            )
                            .await?;
                        }
                        control::management::handoff::drive::require_unsealed(&tr, ns, serial)
                            .await?;
                        let plan = match changer_at(&tr, ns, serial).await? {
                            Some(old) if old.claim == claim && !old.ready => {
                                return super::existing_fence_plan(
                                    &tr,
                                    ns,
                                    serial,
                                    serial,
                                    claim,
                                    old.previous,
                                    observed,
                                    scope,
                                )
                                .await;
                            }
                            Some(old) if old.ready && old.claim.round < claim.round => {
                                let prior = if old.claim.node == claim.node {
                                    if let Some((prior, intent)) = stopped {
                                        if prior != old.claim
                                            || scope.is_none()
                                            || inventory_changer_at(&tr, ns, serial).await?
                                                != Some(prior)
                                        {
                                            return Err(CatalogError::OwnerFenced);
                                        }
                                        intent.require_pending(&tr, ns, serial, prior).await?;
                                        let key = super::quiesced_device_key(ns, serial, serial);
                                        if super::load_quiesced_device(&tr, &key).await?.is_some() {
                                            return Err(CatalogError::OwnerFenced);
                                        }
                                        // Publish the stop proof only with admission of the
                                        // new fence. Any mismatch rolls back both writes.
                                        write(
                                            &tr,
                                            &key,
                                            &super::QuiescedDevice {
                                                prior,
                                                targets: vec![],
                                                target_issues: vec![],
                                                target_paths: vec![],
                                            },
                                        )?;
                                    }
                                    super::admit_quiesced_rekey(
                                        &tr, ns, serial, serial, old.claim, claim, observed,
                                    )
                                    .await?
                                } else {
                                    old.claim
                                };
                                super::DeviceFencePlan::Existing(Some(prior))
                            }
                            Some(old) if !old.ready && old.claim.round < claim.round => {
                                super::resume_interrupted_fence(
                                    &tr,
                                    ns,
                                    serial,
                                    serial,
                                    claim,
                                    old.claim,
                                    old.previous,
                                    observed,
                                    scope,
                                )
                                .await?
                            }
                            Some(_) => return Err(CatalogError::OwnerFenced),
                            None => {
                                super::admit_initial_fence(&tr, ns, serial, serial, claim, observed)
                                    .await?
                            }
                        };
                        write(
                            &tr,
                            &changer_key(ns, serial),
                            &Changer {
                                claim,
                                previous: plan.prior(),
                                ready: false,
                            },
                        )?;
                        super::track_ordinary_fence(&tr, ns, serial, serial, claim, &plan);
                        Ok(plan)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_recall_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        crate::managed_catalog::library_registry::require_onboard_changer_round_at(
                            &tr, serial, claim,
                        )
                        .await?;
                        if !control::reclaim::drive_pair::has_layout_at(&tr, ns, serial).await? {
                            control::management::moves::require_changer_recovery_at(
                                &tr, ns, serial,
                            )
                            .await?;
                        }
                        let saved = changer_at(&tr, ns, serial)
                            .await?
                            .filter(|c| c.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        super::finish_device_fence(&tr, ns, serial, serial, claim, saved.previous)
                            .await?;
                        write(
                            &tr,
                            &changer_key(ns, serial),
                            &Changer {
                                ready: true,
                                ..saved
                            },
                        )
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn check_recall_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        require_changer(&tr, ns, serial, claim).await
    }

    pub(crate) async fn confirm_idle_read_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        densities: (u16, u16),
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        require_read_role(&tr, ns, drive).await?;
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        let phase = Phase::Idle;
                        if record.identity_wait
                            || record.loaded_volume().is_some()
                            || record.claim != claim
                            || !(matches!(record.phase, Phase::Fencing { .. })
                                || record.phase == phase)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    /// A loaded, unfamiliar cartridge remains in place and cannot be scheduled as idle.
    pub(crate) async fn confirm_unassigned_loaded_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        densities: (u16, u16),
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        library_registry::require_device_onboard_advance_at(&tr, serial, drive)
                            .await?;
                        require_read_role(&tr, ns, drive).await?;
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        if record.claim != claim
                            || record.identity_wait
                            || record.loaded_volume().is_some()
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if record.phase == Phase::UnassignedLoaded
                            && (record.densities, record.write_densities) == densities
                        {
                            return Ok(());
                        }
                        let Phase::Fencing {
                            prior_unassigned, ..
                        } = record.phase
                        else {
                            return Err(CatalogError::OwnerFenced);
                        };
                        if !prior_unassigned
                            && !library_registry::pending_onboard_at(&tr, serial)
                                .await?
                                .is_some_and(|record| record.namespace == ns)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: Phase::UnassignedLoaded,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn idle_read_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<Option<DeviceClaim>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        let Some(record) = current(&tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|r| r.phase == Phase::Idle)
        else {
            return Ok(None);
        };
        Ok(
            write_isolation::drive_eligible_at(&tr, drive, record.claim.node)
                .await?
                .then_some(record.claim),
        )
    }

    pub(crate) async fn select_recall_plan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        recall: &DriveRecall,
        candidate: RecallCandidate<'_>,
    ) -> Result<Option<(RecallPlan, i64)>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        let pool = control::decode_pool(
            recall.pool,
            &tr.get(&control::pool_key(ns, recall.pool), false)
                .await?
                .ok_or(CatalogError::Incomplete)?,
        )?;
        let mut occupied = 0;
        if pool.policy.mount_limit != 0 {
            for barcode in candidate.mounted {
                if let Some(assignment) =
                    ManagedCatalog::verified_assignment(&tr, serial, barcode).await?
                {
                    if assignment.namespace != ns {
                        return Err(CatalogError::OwnerFenced);
                    }
                    occupied += usize::from(assignment.pool_id == recall.pool);
                }
            }
        }
        let Some(record) = current(&tr, &owner_key(ns, serial, candidate.drive)).await? else {
            return Ok(None);
        };
        if !write_isolation::drive_eligible_at(&tr, candidate.drive, record.claim.node).await? {
            return Ok(None);
        }
        let eviction = match (record.phase, candidate.loaded) {
            (Phase::Idle, None) => None,
            (Phase::Reading { volume }, Some((barcode, home, media_identity))) => {
                if record.identity_wait
                    || !write_isolation::volume_eligible_at(&tr, volume).await?
                    || tr
                        .get(&recall.rejection_key(ns, serial), false)
                        .await?
                        .is_some()
                {
                    return Ok(None);
                }
                let placement = control::verified_placement(&tr, volume)
                    .await?
                    .ok_or(CatalogError::Incomplete)?;
                if placement.barcode != barcode {
                    return Ok(None);
                }
                let owner = DriveReadOwner {
                    drive: candidate.drive.into(),
                    claim: record.claim,
                    volume,
                };
                let writer_epoch =
                    match volume_write_binding::eviction_epoch_at(&tr, ns, &owner).await {
                        Ok(epoch) => epoch,
                        Err(error) if matches!(error.domain(), CatalogError::OwnerFenced) => {
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    };
                let mut other_writer = None;
                if writer_epoch.is_some() && !candidate.allow_writer {
                    return Ok(None);
                }
                if writer_epoch.is_some() && !recall.rotates_for_write() {
                    if !recall.may_yield_writer() {
                        return Ok(None);
                    }
                    for drive in candidate
                        .other_drives
                        .iter()
                        .filter(|d| d.as_str() != candidate.drive)
                    {
                        if serving_writer_at(&tr, ns, serial, drive).await? {
                            other_writer = Some(drive.clone());
                            break;
                        }
                    }
                    if other_writer.is_none()
                        && (recall.write.is_some()
                            || candidate.kind != RecallCandidateKind::Load
                            || candidate.map.dt_count != 1
                            || candidate.other_drives != [candidate.drive])
                    {
                        return Ok(None);
                    }
                }
                Some(RecallEviction {
                    map: candidate.map.clone(),
                    media_identity,
                    volume,
                    pool: placement.pool_id,
                    barcode: placement.barcode,
                    home,
                    writer_epoch,
                    other_writer,
                })
            }
            _ => return Ok(None),
        };
        let plan = RecallPlan {
            drive: candidate.drive.into(),
            claim: record.claim,
            density: candidate.density,
            source: candidate.source,
            destination: candidate.destination,
            eviction,
            eviction_only: candidate.kind == RecallCandidateKind::FreeMount,
        };
        let evicts_same_pool = plan
            .eviction
            .as_ref()
            .is_some_and(|old| old.pool == recall.pool);
        let limit = usize::from(pool.policy.mount_limit);
        let exceeds = limit != 0 && occupied + usize::from(!evicts_same_pool) > limit;
        let eligible = match candidate.kind {
            RecallCandidateKind::Load => !exceeds,
            RecallCandidateKind::BlockedByMountLimit => exceeds && plan.eviction.is_none(),
            RecallCandidateKind::FreeMount => limit != 0 && occupied >= limit && evicts_same_pool,
        };
        if !eligible {
            return Ok(None);
        }
        match require_plan(&tr, ns, serial, recall, &plan, record.phase).await {
            Ok(_) => {
                let recent = if let Some(old) = &plan.eviction {
                    load::<RecentRead>(&tr, &recent_read_key(ns, serial, candidate.drive))
                        .await?
                        .filter(|read| read.claim == record.claim && read.volume == old.volume)
                        .map_or(0, |read| read.version)
                } else {
                    0
                };
                Ok(Some((plan, recent)))
            }
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::OwnerFenced
                        | CatalogError::Invalid(_)
                        | CatalogError::PoolBusy
                        | CatalogError::Incomplete
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn request_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &RecallRequest,
        drives: &[&str],
    ) -> Result<Option<DriveRecall>> {
        self.poll_drive_recall(serial, route, request, drives, None)
            .await
    }

    /// A reader carries the last matching turn it joined across polls.
    pub(crate) async fn poll_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &RecallRequest,
        drives: &[&str],
        prior_read_turn: Option<Uuid>,
    ) -> Result<Option<DriveRecall>> {
        let millis = |duration: Duration| {
            u64::try_from(duration.as_millis())
                .map_err(|_| CatalogError::Invalid("冷读等待预算超出范围"))
        };
        let timing = RecallTiming {
            timeout_ms: millis(request.timeout)?,
            yield_after_ms: request.yield_after.map(millis).transpose()?,
            writer_yield_ready: false,
        };
        if !timing.valid(request.write.is_none()) {
            return Err(CatalogError::Invalid("冷读等待预算无效"));
        }
        // A live reader can win more than one turn. A fresh recall UUID
        // prevents an old admission from matching a new scheduling turn.
        let recall_id = if request.write.is_some() {
            request.id
        } else {
            Uuid::new_v4()
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        if request.write.is_none() {
                            ReadWaiters::exits(ns, serial)
                                .require_open(&tr, request.id)
                                .await?;
                        }
                        let current_recall = pending(&tr, ns, serial).await?;
                        if let Some(turn) = prior_read_turn.filter(|_| request.write.is_none()) {
                            let rejected = |recall: &DriveRecall| {
                                recall.id == turn
                                    && recall.pool == request.pool
                                    && recall.volume == request.volume
                                    && recall.write.is_none()
                                    && recall.unload_rejection.is_some()
                            };
                            let refused = match current_recall.as_ref().filter(|r| r.id == turn) {
                                Some(current) => rejected(current),
                                None => load::<DriveRecall>(
                                    &tr,
                                    &rejection_key(ns, serial, turn, request.pool, None),
                                )
                                .await?
                                .as_ref()
                                .is_some_and(rejected),
                            };
                            if refused {
                                return Err(CatalogError::Invalid(RECALL_REJECTED));
                            }
                        }
                        if let Some(recall) = current_recall {
                            if request.write.is_none()
                                && recall.write.is_none()
                                && recall.pool == request.pool
                                && recall.volume == request.volume
                                && recall.unstarted()
                            {
                                ReadWaiters::new(ns, serial, recall.id)
                                    .renew(&tr, request.id)
                                    .await?;
                            } else if request.write.is_none()
                                && recall.write.is_none()
                                && (recall.pool, recall.volume) != (request.pool, request.volume)
                            {
                                turns::wait(&tr, ns, serial, request).await?;
                            }
                            return Ok(Some(recall));
                        }
                        if !turns::may_start(&tr, ns, serial, request).await? {
                            return Ok(None);
                        }
                        if let Some((drive, _)) =
                            request.write.as_ref().and_then(|w| w.resume.as_ref())
                            && current(&tr, &owner_key(ns, serial, drive))
                                .await?
                                .is_none_or(|r| {
                                    r.identity_wait || matches!(r.phase, Phase::Fencing { .. })
                                })
                        {
                            // Keep the staged body on its original worker, without reserving the library.
                            return Ok(None);
                        }
                        let write_intent = request.resolved_write(&tr, ns).await?;
                        let refused = tr
                            .get(
                                &rejection_key(
                                    ns,
                                    serial,
                                    request.id,
                                    request.pool,
                                    write_intent.as_ref(),
                                ),
                                false,
                            )
                            .await?
                            .is_some();
                        if request
                            .write
                            .as_ref()
                            .is_none_or(|write| write.node_epoch.is_none())
                        {
                            control::management::handoff::drive::require_admitting(&tr, ns, serial)
                                .await?;
                        }
                        let placement = control::verified_placement(&tr, request.volume)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let density = crate::tape::barcode_density(&placement.barcode)
                            .map(crate::tape::recall_density)
                            .unwrap_or(0);
                        let mut idle = false;
                        // A spool can restrict the destination to one drive. Occupancy
                        // still has to be checked on every drive in the physical library.
                        let devices =
                            control::management::handoff::drive::devices_at(&tr, ns, serial)
                                .await?;
                        for drive in devices.iter().filter(|d| *d != serial) {
                            let Some(record) = current(&tr, &owner_key(ns, serial, drive)).await?
                            else {
                                continue;
                            };
                            if record.loaded_volume() == Some(request.volume) {
                                return Ok(None);
                            }
                            if refused
                                && drives.contains(&drive.as_str())
                                && !idle
                                && let Some(w) = &request.write
                                && w.resume.as_ref().is_none_or(|(name, node)| {
                                    name == drive && *node == record.claim.node
                                })
                                && w.avoid_node != Some(record.claim.node)
                                && record.densities & density != 0
                                && Self::write_recall_drive_at(
                                    &tr,
                                    ns,
                                    serial,
                                    drive,
                                    request.pool,
                                    false,
                                )
                                .await?
                                .is_some_and(|candidate| candidate.densities & density != 0)
                            {
                                idle = true;
                            }
                        }
                        if refused
                            && (!idle || !has_mount_capacity(&tr, ns, serial, request.pool).await?)
                        {
                            return Err(CatalogError::Invalid(RECALL_REJECTED));
                        }
                        let recall = DriveRecall {
                            id: recall_id,
                            volume: request.volume,
                            pool: request.pool,
                            expires_unix_ms: None,
                            yield_after_unix_ms: None,
                            timing: Some(timing),
                            barcode: placement.barcode,
                            phase: RecallPhase::Waiting,
                            write: write_intent,
                            unload_rejection: None,
                            admitted_step: None,
                        };
                        require_target(&tr, ns, serial, &recall).await?;
                        control::native_device::require_library_available(&tr, ns, serial).await?;
                        write(&tr, &recall_key(ns, serial), &recall)?;
                        turns::started(&tr, ns, serial, request).await?;
                        if recall.write.is_none() {
                            let waiters = ReadWaiters::new(ns, serial, recall.id);
                            waiters.track(&tr);
                            waiters.renew(&tr, request.id).await?;
                        }
                        Ok(Some(recall))
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn pending_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Option<DriveRecall>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        pending(&tr, ns, serial).await
    }

    /// Use a changed pending record only as a wakeup. Route and owner are
    /// checked by the caller again before it can use a drive.
    pub(crate) async fn subscribe_read_recall_movement(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        original: &DriveRecall,
    ) -> Result<Option<impl std::future::Future<Output = Result<()>> + Send + use<>>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        if pending(&tr, ns, serial).await?.as_ref() != Some(original) {
            return Ok(None);
        }
        let wake = tr.watch(&recall_key(ns, serial));
        tr.commit()
            .await
            .map_err(|error| FdbBindingError::from(foundationdb::FdbError::from(error)))?;
        Ok(Some(async move {
            wake.await.map_err(FdbBindingError::from)?;
            Ok(())
        }))
    }

    /// The current changer measures elapsed time locally. Only the original
    /// unstarted request can change, and another owner can reuse a committed
    /// yield decision without comparing its clock with the previous owner's.
    pub(crate) async fn update_drive_recall_wait(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        original: DriveRecall,
        waited: Duration,
    ) -> Result<Option<DriveRecall>> {
        let timing = original.timing();
        let expired = original.unstarted() && waited >= Duration::from_millis(timing.timeout_ms);
        let ready = matches!(original.phase, RecallPhase::Waiting)
            && !timing.writer_yield_ready
            && timing
                .yield_after_ms
                .is_some_and(|after| waited >= Duration::from_millis(after));
        let check_read_waiters = original.unstarted() && original.write.is_none();
        if !expired && !ready && !check_read_waiters {
            return Ok(Some(original));
        }
        let original = &original;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        let Some(saved) = pending(&tr, ns, serial).await? else {
                            return Ok(None);
                        };
                        if &saved != original {
                            return Ok(None);
                        }
                        require_changer(&tr, ns, serial, claim).await?;
                        let has_live_waiters = if check_read_waiters {
                            let waiters = ReadWaiters::new(ns, serial, saved.id);
                            waiters.prune_expired(&tr).await?;
                            waiters.has_live(&tr).await?
                        } else {
                            None
                        };
                        if expired || has_live_waiters == Some(false) {
                            if expired && check_read_waiters {
                                turns::yield_to_move(&tr, ns, serial).await?;
                            }
                            clear_recall(&tr, ns, serial, &saved);
                            return Ok(None);
                        }
                        if !ready {
                            return Ok(Some(saved));
                        }
                        let key = recall_key(ns, serial);
                        let updated = DriveRecall {
                            expires_unix_ms: None,
                            yield_after_unix_ms: None,
                            timing: Some(RecallTiming {
                                writer_yield_ready: true,
                                ..timing
                            }),
                            ..saved
                        };
                        write(&tr, &key, &updated)?;
                        Ok(Some(updated))
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn advance_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: DeviceClaim,
        original: &DriveRecall,
        next: &RecallPhase,
    ) -> Result<bool> {
        self.advance_drive_recall_checked(
            serial,
            route,
            authority,
            original,
            next,
            RecallAdmission::Advance,
        )
        .await
        .map(|saved| saved.is_some())
    }

    pub(crate) async fn record_recall_unload_good(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: DeviceClaim,
        original: &DriveRecall,
    ) -> Result<bool> {
        let RecallPhase::Unthreading { plan } = &original.phase else {
            return Err(CatalogError::OwnerFenced);
        };
        self.advance_drive_recall_checked(
            serial,
            route,
            authority,
            original,
            &RecallPhase::Unthreaded { plan: plan.clone() },
            RecallAdmission::UnloadGood,
        )
        .await
        .map(|saved| saved.is_some())
    }

    pub(crate) async fn record_recall_rejection(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        intent: &DriveRecall,
        sense: &[u8],
    ) -> Result<()> {
        let RecallPhase::Unthreading { plan } = &intent.phase else {
            return Err(CatalogError::OwnerFenced);
        };
        let proof = RecallRejection {
            inventory: None,
            status: 2,
            sense: sense.to_vec(),
        };
        if !proof.valid() || intent.unload_rejection.is_some() || plan.eviction.is_none() {
            return Err(CatalogError::OwnerFenced);
        }
        let rejected = &DriveRecall {
            unload_rejection: Some(proof),
            ..intent.clone()
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        let key = intent.rejection_key(ns, serial);
                        if let Some(saved) = load::<DriveRecall>(&tr, &key).await? {
                            return if &saved == rejected {
                                Ok(())
                            } else {
                                Err(CatalogError::OwnerFenced)
                            };
                        }
                        if pending(&tr, ns, serial).await?.as_ref() != Some(intent) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        write(&tr, &key, rejected)?;
                        write(&tr, &recall_key(ns, serial), rejected)
                    }
                    .await,
                )
            })
            .await?
    }

    // Invalidate the prior sample before touching hardware. An error, a
    // contradictory observation or a worker exit cannot leave it usable.
    pub(crate) async fn refresh_rejected_recall_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        changer: DeviceClaim,
        original: &DriveRecall,
        sample: Option<(InventorySample, Option<[u8; 24]>)>,
    ) -> Result<InventorySample> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        require_changer(&tr, ns, serial, changer).await?;
                        let mut updated = pending(&tr, ns, serial)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let command = updated.admitted_step.ok_or_else(invalid)?;
                        if original.admitted_step != Some(command) || original.id != updated.id {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let plan = updated.phase.plan().ok_or_else(invalid)?;
                        let drive = current(&tr, &owner_key(ns, serial, &plan.drive))
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let version = InventorySample {
                            version: tr.get_read_version().await?,
                            drive_claim: drive.claim,
                        };
                        let rejection = updated.unload_rejection.as_mut().ok_or_else(invalid)?;
                        if let Some((
                            InventorySample {
                                version: sampled_version,
                                drive_claim,
                            },
                            revision,
                        )) = sample
                        {
                            rejection.inventory = Some(RejectionInventory {
                                changer,
                                command,
                                drive_claim,
                                sampled_version,
                                revision,
                            });
                            require_rejection_inventory(&tr, ns, serial, &updated).await?;
                        } else if rejection.inventory.take().is_none() {
                            return Ok(version);
                        }
                        write(&tr, &recall_key(ns, serial), &updated)?;
                        Ok(version)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(super) async fn clear_rejection_at(
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        owner: &DriveReadOwner,
        record: Record,
    ) -> Result<bool> {
        let Some(saved) = pending(tr, ns, serial).await? else {
            return Ok(false);
        };
        let RecallPhase::Unthreading { plan } = &saved.phase else {
            return Ok(false);
        };
        if saved.unload_rejection.is_none() || plan.drive != owner.drive {
            return Ok(false);
        }
        require_rejection_inventory(tr, ns, serial, &saved).await?;
        let mut original = saved.clone();
        original
            .unload_rejection
            .as_mut()
            .ok_or_else(invalid)?
            .inventory = None;

        let old = plan.eviction.as_ref().ok_or_else(invalid)?;
        let reading = Phase::Reading {
            volume: owner.volume,
        };
        if old.volume != owner.volume
            || record.claim != owner.claim
            || record.recall_mount
                != Some(RecallMount {
                    address: plan.destination,
                    identity: old.media_identity,
                    volume: old.volume,
                })
            || !(matches!(record.phase, Phase::Fencing { .. })
                || record.phase == reading
                || (owner.claim == plan.claim
                    && record.phase
                        == (Phase::Draining {
                            volume: owner.volume,
                        })))
            || load::<DriveRecall>(tr, &saved.rejection_key(ns, serial))
                .await?
                .as_ref()
                != Some(&original)
        {
            return Err(CatalogError::OwnerFenced);
        }
        clear_recall(tr, ns, serial, &saved);
        Ok(true)
    }

    // Never re-offer an attempted command. Only release the pending recall
    // after the drive has verified the original mounted volume and reservation.
    pub(crate) async fn settle_recall_rejection(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        if matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if !Self::clear_rejection_at(&tr, ns, serial, owner, record).await? {
                            return Ok(());
                        }
                        let reading = Phase::Reading {
                            volume: owner.volume,
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: reading,
                                ..record
                            },
                        )?;
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn start_recall_unthreading(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: DeviceClaim,
        original: &DriveRecall,
        next: &RecallPhase,
        index: Option<ActiveIndexIdentity>,
    ) -> Result<Option<DriveRecall>> {
        self.advance_drive_recall_checked(
            serial,
            route,
            authority,
            original,
            next,
            RecallAdmission::Unload(index),
        )
        .await
    }

    // Only the caller holding the exact admission receipt, before attempting
    // the CDB, can return this drain to preflight. Never infer non-issue on recovery.
    pub(crate) async fn restore_unsent_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: DeviceClaim,
        intent: &DriveRecall,
    ) -> Result<()> {
        let RecallPhase::Unthreading { plan } = &intent.phase else {
            return Err(CatalogError::OwnerFenced);
        };
        let next = RecallPhase::Offered { plan: plan.clone() };
        self.advance_drive_recall_checked(
            serial,
            route,
            authority,
            intent,
            &next,
            RecallAdmission::NotIssued,
        )
        .await?;
        // A different saved step also settles this withdrawal. In particular
        // a retry after a lost response must never roll back a later admission.
        Ok(())
    }

    async fn advance_drive_recall_checked(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: DeviceClaim,
        original: &DriveRecall,
        next: &RecallPhase,
        admission: RecallAdmission,
    ) -> Result<Option<DriveRecall>> {
        if original.unload_rejection.is_some() {
            return Err(CatalogError::OwnerFenced);
        }
        let admission = &admission;
        let admitted_step = (!matches!(next, RecallPhase::Waiting)).then(Uuid::new_v4);
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        let saved = pending(&tr, ns, serial).await?;
                        if saved.as_ref() != Some(original) {
                            // Only the invocation that durably advanced the step can
                            // dispatch it, including when FDB retries a lost commit reply.
                            return Ok(saved.filter(|r| {
                                admitted_step.is_some()
                                    && r.id == original.id
                                    && r.phase == *next
                                    && r.admitted_step == admitted_step
                            }));
                        }
                        if original.unstarted()
                            && original.write.is_none()
                            && ReadWaiters::new(ns, serial, original.id)
                                .has_live(&tr)
                                .await?
                                == Some(false)
                        {
                            clear_recall(&tr, ns, serial, original);
                            return Ok(None);
                        }
                        let expected = next
                            .plan()
                            .or_else(|| original.phase.plan())
                            .ok_or(CatalogError::OwnerFenced)?;
                        let eviction = expected.eviction.as_ref();
                        let reading = || {
                            eviction
                                .map(|e| Phase::Reading { volume: e.volume })
                                .ok_or(CatalogError::OwnerFenced)
                        };
                        let draining = || {
                            eviction
                                .map(|e| Phase::Draining { volume: e.volume })
                                .ok_or(CatalogError::OwnerFenced)
                        };
                        let on_drive = authority == expected.claim;
                        let is_original_plan = original.phase.plan() == Some(expected);
                        let mut drive_change = None;
                        let phase = match (&original.phase, next) {
                            (RecallPhase::Waiting, RecallPhase::Offered { .. }) => {
                                require_changer(&tr, ns, serial, authority).await?;
                                eviction
                                    .map_or(Phase::Idle, |e| Phase::Reading { volume: e.volume })
                            }
                            (RecallPhase::Offered { .. }, RecallPhase::Accepted { .. })
                                if is_original_plan && on_drive && eviction.is_none() =>
                            {
                                Phase::Idle
                            }
                            (RecallPhase::Unthreading { .. }, RecallPhase::Offered { .. })
                                if is_original_plan
                                    && on_drive
                                    && matches!(admission, RecallAdmission::NotIssued) =>
                            {
                                drive_change = Some(reading()?);
                                draining()?
                            }
                            (RecallPhase::Offered { .. }, RecallPhase::Unthreading { .. })
                                if is_original_plan && on_drive =>
                            {
                                let old = eviction.ok_or(CatalogError::OwnerFenced)?;
                                if old.writer_epoch.is_none() {
                                    volume_write_binding::require_deferred_release_at(
                                        &tr, ns, old.volume,
                                    )
                                    .await?;
                                } else {
                                    let RecallAdmission::Unload(Some(index)) = admission else {
                                        return Err(CatalogError::Incomplete);
                                    };
                                    volume_write_binding::require_settled_eviction(
                                        &tr, serial, old.volume, *index,
                                    )
                                    .await?;
                                }
                                let RecallAdmission::Unload(index) = admission else {
                                    return Err(CatalogError::Incomplete);
                                };
                                crate::managed_catalog::unload::prepare_at(
                                    &tr,
                                    serial,
                                    old.volume,
                                    original.id,
                                    *index,
                                )
                                .await?;
                                drive_change = Some(draining()?);
                                reading()?
                            }
                            (RecallPhase::Unthreading { .. }, RecallPhase::Unthreaded { .. })
                                if is_original_plan && on_drive =>
                            {
                                let old = eviction.ok_or(CatalogError::OwnerFenced)?;
                                crate::managed_catalog::unload::confirm_at(
                                    &tr,
                                    old.volume,
                                    original.id,
                                    if matches!(admission, RecallAdmission::UnloadGood) {
                                        crate::managed_catalog::UnloadEvidence::CommandGood
                                    } else {
                                        crate::managed_catalog::UnloadEvidence::Observed
                                    },
                                )
                                .await?;
                                draining()?
                            }
                            (
                                RecallPhase::Unthreaded { .. },
                                RecallPhase::Returning { changer, .. },
                            ) if is_original_plan && *changer == authority => {
                                require_changer(&tr, ns, serial, authority).await?;
                                draining()?
                            }
                            (
                                RecallPhase::Returning { changer, .. },
                                RecallPhase::Accepted { .. },
                            ) if is_original_plan
                                && !expected.eviction_only
                                && authority.round >= changer.round =>
                            {
                                require_changer(&tr, ns, serial, authority).await?;
                                drive_change = Some(Phase::Idle);
                                draining()?
                            }
                            (RecallPhase::Returning { changer, .. }, RecallPhase::Waiting)
                                if expected.eviction_only && authority.round >= changer.round =>
                            {
                                require_changer(&tr, ns, serial, authority).await?;
                                drive_change = Some(Phase::Idle);
                                draining()?
                            }
                            (RecallPhase::Accepted { .. }, RecallPhase::Moving { changer, .. })
                                if is_original_plan && *changer == authority =>
                            {
                                require_changer(&tr, ns, serial, authority).await?;
                                Phase::Idle
                            }
                            (
                                RecallPhase::Moving { changer, .. },
                                RecallPhase::Moved { changer: saved, .. },
                            ) if is_original_plan
                                && changer == saved
                                && authority.round >= changer.round =>
                            {
                                require_changer(&tr, ns, serial, authority).await?;
                                Phase::Idle
                            }
                            (
                                RecallPhase::Moved { changer, .. },
                                RecallPhase::Threading { changer: saved, .. },
                            ) if is_original_plan && changer == saved && on_drive => Phase::Idle,
                            _ => return Err(CatalogError::OwnerFenced),
                        };
                        let mut record =
                            require_plan(&tr, ns, serial, original, expected, phase).await?;
                        if matches!(next, RecallPhase::Offered { .. })
                            && let Some(old) = eviction
                        {
                            if original
                                .write
                                .as_ref()
                                .is_some_and(|write| write.capacity_required.is_some())
                            {
                                volume_write_binding::preserve_capacity_observation_at(
                                    &tr, ns, old.volume,
                                )
                                .await?;
                            }
                            record.recall_mount = Some(RecallMount {
                                address: expected.destination,
                                identity: old.media_identity,
                                volume: old.volume,
                            });
                            drive_change = Some(reading()?);
                        }
                        if let Some(phase) = drive_change {
                            if phase == Phase::Idle
                                && let Some(old) = eviction.filter(|old| old.writer_epoch.is_some())
                            {
                                // The changer has now observed the original cartridge in its home.
                                volume_write_binding::retire_evicted_writer(&tr, ns, old.volume);
                            }
                            store(
                                &tr,
                                &owner_key(ns, serial, &expected.drive),
                                Record { phase, ..record },
                            )?;
                        }
                        let updated = DriveRecall {
                            phase: next.clone(),
                            admitted_step,
                            ..original.clone()
                        };
                        if matches!(
                            next,
                            RecallPhase::Moving { .. } | RecallPhase::Returning { .. }
                        ) {
                            control::logical_libraries::note_mechanical_observation_stale(
                                &tr, ns, serial,
                            );
                        }
                        write(&tr, &recall_key(ns, serial), &updated)?;
                        Ok(Some(updated))
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn cancel_unstarted_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        id: Uuid,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        if let Some(recall) = pending(&tr, ns, serial)
                            .await?
                            .filter(|r| r.id == id && r.unstarted())
                            && (recall.write.is_some()
                                || ReadWaiters::new(ns, serial, id).has_live(&tr).await?
                                    != Some(true))
                        {
                            clear_recall(&tr, ns, serial, &recall);
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn release_read_recall_waiter(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        id: Uuid,
        waiter: Uuid,
    ) -> Result<()> {
        self.release_read_waiter(serial, route, waiter, None, Some(id))
            .await
    }

    pub(crate) async fn release_read_waiter(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        waiter: Uuid,
        queued: Option<(Uuid, Uuid)>,
        recall: Option<Uuid>,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        // Exit is cleanup and needs the original route, even while
                        // foreground reads are blocked by library maintenance.
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        ReadWaiters::exits(ns, serial)
                            .record_exit(&tr, waiter)
                            .await?;
                        if let Some((pool, volume)) = queued {
                            turns::release(&tr, ns, serial, pool, volume, waiter).await?;
                        }
                        let Some(recall) = pending(&tr, ns, serial).await?.filter(|r| {
                            r.write.is_none()
                                && (recall == Some(r.id) || queued == Some((r.pool, r.volume)))
                        }) else {
                            return Ok(());
                        };
                        let waiters = ReadWaiters::new(ns, serial, recall.id);
                        if waiters.remove(&tr, waiter).await?
                            && recall.unstarted()
                            && waiters.has_live(&tr).await? == Some(false)
                        {
                            clear_recall(&tr, ns, serial, &recall);
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn require_recalled_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        require_recalled_at(&self.db.create_trx()?, serial, route, owner)
            .await
            .map(|_| ())
    }

    pub(crate) async fn record_loaded_read_access(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = require_at(&tr, serial, route, owner).await?;
                        record_access_at(&tr, ns, serial, owner).await
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn publish_recalled_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        if require_at(&tr, serial, route, owner).await.is_ok() {
                            return Ok(());
                        }
                        let ns = require_recalled_at(&tr, serial, route, owner).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        // A cold read that claimed a writer gets a short exclusive
                        // read window. This also lets the spool ask for the old write
                        // volume before new PUTs bind the just-loaded read cartridge.
                        let recall = pending(&tr, ns, serial)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let yielded_writer = recall.write.is_none()
                            && recall
                                .phase
                                .plan()
                                .and_then(|plan| plan.eviction.as_ref())
                                .is_some_and(|old| old.writer_epoch.is_some());
                        let write_after_unix_ms = if yielded_writer {
                            Some(
                                std::time::SystemTime::UNIX_EPOCH
                                    .elapsed()
                                    .ok()
                                    .and_then(|now| u64::try_from(now.as_millis() + 5000).ok())
                                    .ok_or(CatalogError::Invalid("冷读调度时间无效"))?,
                            )
                        } else {
                            None
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: Phase::Reading {
                                    volume: owner.volume,
                                },
                                write_after_unix_ms,
                                ..record
                            },
                        )?;
                        clear_recall(&tr, ns, serial, &recall);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_writer_yield_requires_one_physical_and_registered_drive() {
        let mut devices = vec!["D1".to_owned(), "LIB".to_owned()];
        assert!(sole_drive(&devices, "LIB", "D1", 1));
        assert!(!sole_drive(&devices, "LIB", "D1", 2));
        assert!(!sole_drive(&devices, "LIB", "D2", 1));
        devices.insert(1, "D2".into());
        assert!(!sole_drive(&devices, "LIB", "D1", 1));
    }

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER"]
    async fn single_writer_recall_checkpoint_keeps_original_eviction_identity() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let ns = Uuid::new_v4();
        let serial = &format!("LIB-{ns}");
        let drive = format!("D-{ns}");
        let LibraryOnboardOutcome::Admitted {
            library,
            route,
            record,
        } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                namespace: ns,
                changer_serial: serial.clone(),
                drive_serials: vec![drive.clone()],
                name: None,
                changer_target_port: Some("0x500507630f001111".into()),
                requested_changer_target_port: None,
                auto_resume: None,
            })
            .await
            .unwrap()
        else {
            panic!("new library expected")
        };
        catalog
            .confirm_onboard_raft_registration(&library.to_library_config())
            .await
            .unwrap();
        let online = catalog.mark_library_onboard_online(serial).await.unwrap();
        let mut plan = RecallPlan {
            drive: drive.clone(),
            claim: DeviceClaim {
                node: 1,
                round: 100,
            },
            density: 1,
            source: 12,
            destination: 1,
            eviction: Some(RecallEviction {
                map: ElementAddressMap {
                    transport_start: 0,
                    transport_count: 1,
                    storage_start: 11,
                    storage_count: 2,
                    ie_start: 20,
                    ie_count: 0,
                    dt_start: 1,
                    dt_count: 1,
                },
                media_identity: None,
                volume: Uuid::new_v4(),
                pool: Uuid::new_v4(),
                barcode: "TEST01L8".into(),
                home: 11,
                writer_epoch: Some((1 << 63) + 1),
                other_writer: None,
            }),
            eviction_only: false,
        };
        let mut recall = DriveRecall {
            id: Uuid::new_v4(),
            volume: Uuid::new_v4(),
            pool: Uuid::new_v4(),
            barcode: "TEST02L8".into(),
            expires_unix_ms: None,
            phase: RecallPhase::Offered { plan: plan.clone() },
            yield_after_unix_ms: None,
            timing: Some(RecallTiming {
                timeout_ms: 30_000,
                yield_after_ms: Some(5_000),
                writer_yield_ready: true,
            }),
            write: None,
            admitted_step: Some(Uuid::new_v4()),
            unload_rejection: None,
        };
        let key = recall_key(ns, serial);
        write(&tr, &key, &recall).unwrap();
        assert_eq!(
            pending(&tr, ns, serial).await.unwrap(),
            Some(recall.clone())
        );

        tr.commit().await.unwrap();
        // A stale onboarding snapshot cannot reopen FC switching while
        // a single-drive recall owns the writer's eviction checkpoint.
        for basis in [&record, &online] {
            assert!(catalog.start_onboard_fc_switch(basis, None).await.is_err());
        }
        let next = RecallPhase::Unthreading { plan: plan.clone() };
        let stale = DeviceClaim {
            node: 1,
            round: plan.claim.round - 1,
        };
        for (claim, expected) in [
            (stale, CatalogError::OwnerFenced),
            (plan.claim, CatalogError::Incomplete),
        ] {
            let error = catalog
                .start_recall_unthreading(serial, route, claim, &recall, &next, None)
                .await
                .unwrap_err();
            assert_eq!(
                std::mem::discriminant(error.domain()),
                std::mem::discriminant(&expected),
                "{error:?}"
            );
        }
        let mut moving = recall.clone();
        moving.phase = RecallPhase::Moving {
            plan: plan.clone(),
            changer: DeviceClaim { node: 2, round: 90 },
        };
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &key, &moving).unwrap();
        tr.commit().await.unwrap();
        assert!(
            catalog
                .subscribe_read_recall_movement(serial, route, &recall)
                .await
                .unwrap()
                .is_none()
        );

        let wake = catalog
            .subscribe_read_recall_movement(serial, route, &moving)
            .await
            .unwrap()
            .expect("watch attached to the original record");
        tokio::pin!(wake);
        let cancelled = catalog
            .subscribe_read_recall_movement(serial, route, &moving)
            .await
            .unwrap()
            .unwrap();
        drop(cancelled);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut wake)
                .await
                .is_err()
        );
        let mut advanced = moving.clone();
        advanced.phase = RecallPhase::Moved {
            plan: plan.clone(),
            changer: DeviceClaim { node: 2, round: 90 },
        };
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &key, &advanced).unwrap();
        tr.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), wake)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            catalog.pending_drive_recall(serial, route).await.unwrap(),
            Some(advanced.clone())
        );
        let tr = catalog.db.create_trx().unwrap();
        let owner = DriveReadOwner {
            drive,
            claim: stale,
            volume: recall.volume,
        };
        assert!(matches!(
            require_recalled_at(&tr, serial, route, &owner).await,
            Err(CatalogError::OwnerFenced)
        ));
        assert_eq!(pending(&tr, ns, serial).await.unwrap(), Some(advanced));
        drop(tr);

        let mut threading = moving.clone();
        threading.phase = RecallPhase::Threading {
            plan: plan.clone(),
            changer: DeviceClaim { node: 2, round: 90 },
        };
        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &key, &threading).unwrap();
        tr.commit().await.unwrap();
        let wake = catalog
            .subscribe_read_recall_movement(serial, route, &threading)
            .await
            .unwrap()
            .unwrap();
        let tr = catalog.db.create_trx().unwrap();
        tr.clear(&key);
        tr.commit().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), wake)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            catalog.pending_drive_recall(serial, route).await.unwrap(),
            None
        );

        let tr = catalog.db.create_trx().unwrap();
        write(&tr, &key, &moving).unwrap();
        tr.commit().await.unwrap();
        catalog
            .db
            .set_option(foundationdb::options::DatabaseOption::MaxWatches(0))
            .unwrap();
        let error = match catalog
            .subscribe_read_recall_movement(serial, route, &moving)
            .await
        {
            Ok(Some(wake)) => tokio::time::timeout(Duration::from_secs(3), wake)
                .await
                .unwrap()
                .unwrap_err(),
            Err(error) => error,
            Ok(None) => panic!("the watched record did not change"),
        };
        assert!(matches!(
            error.domain(),
            CatalogError::Fdb(error)
                if error.get_fdb_error().is_some_and(|error| error.code() == 1032)
        ));
        assert_eq!(
            catalog.pending_drive_recall(serial, route).await.unwrap(),
            Some(moving)
        );

        let tr = catalog.db.create_trx().unwrap();
        let old = plan.eviction.as_mut().unwrap();
        old.map.dt_count = 2;
        recall.phase = RecallPhase::Offered { plan: plan.clone() };
        write(&tr, &key, &recall).unwrap();
        assert!(pending(&tr, ns, serial).await.is_err());

        plan.eviction.as_mut().unwrap().other_writer = Some("D2".into());
        recall.phase = RecallPhase::Offered { plan };
        write(&tr, &key, &recall).unwrap();
        assert_eq!(pending(&tr, ns, serial).await.unwrap(), Some(recall));
    }

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER，模拟隔离、缺少占用记录和空驱"]
    async fn fencing_reserves_one_mount_without_blocking_remaining_capacity() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let ns = Uuid::new_v4();
        let pool = Uuid::new_v4();
        let serial = "LIB";
        let drives = vec!["A".to_string(), "B".into(), "C".into()];
        let record = Record {
            claim: DeviceClaim {
                node: 1,
                round: 100,
            },
            phase: Phase::Idle,
            densities: 1,
            write_densities: 1,
            write_after_unix_ms: None,
            recall_mount: None,
            identity_wait: false,
        };
        store(&tr, &owner_key(ns, serial, "B"), record).unwrap();
        store(
            &tr,
            &owner_key(ns, serial, "C"),
            Record {
                phase: Phase::Fencing {
                    prior: None,
                    prior_volume: None,
                    prior_unassigned: false,
                },
                ..record
            },
        )
        .unwrap();
        // A has no trustworthy owner, C is fencing. Neither can occupy two mounts.
        assert!(
            !mount_space_at(&tr, ns, serial, pool, 2, &drives)
                .await
                .unwrap()
        );
        assert!(
            mount_space_at(&tr, ns, serial, pool, 3, &drives)
                .await
                .unwrap()
        );
        store(&tr, &owner_key(ns, serial, "A"), record).unwrap();
        assert!(
            !mount_space_at(&tr, ns, serial, pool, 1, &drives)
                .await
                .unwrap()
        );
        assert!(
            mount_space_at(&tr, ns, serial, pool, 2, &drives)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    #[ignore = "需要独立 FDB_TEST_CLUSTER"]
    async fn deferred_ordinary_upload_shares_http_refusal_across_wait_ids() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let ns = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let mut request = RecallRequest {
            id: operation,
            volume: Uuid::new_v4(),
            pool: Uuid::new_v4(),
            timeout: Duration::from_secs(30),
            yield_after: None,
            write: Some(WriteRecall {
                resume: Some(("DRV".into(), 1)),
                member: None,
                upload: None,
                node_epoch: None,
                avoid_node: None,
                rotate_writer: false,
                capacity_required: None,
            }),
        };
        let deferred = request.resolved_write(&tr, ns).await.unwrap().unwrap();
        assert_eq!(deferred.member, None);
        assert_eq!(deferred.upload, Some(operation));
        let key = rejection_key(ns, "LIB", request.id, request.pool, Some(&deferred));
        tr.set(&key, b"refused");
        request.id = Uuid::new_v4();
        let http = request.write.as_mut().unwrap();
        http.resume = None;
        http.upload = Some(operation);
        let retry = request.resolved_write(&tr, ns).await.unwrap();
        let lookup = rejection_key(ns, "LIB", request.id, request.pool, retry.as_ref());
        assert!(tr.get(&lookup, false).await.unwrap().is_some());
    }

    #[test]
    fn eviction_refusal_is_scoped_to_the_original_business_operation() {
        let ns = Uuid::new_v4();
        let pool = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let key = |id, write: Option<&WriteRecall>| rejection_key(ns, "LIB", id, pool, write);
        let mut write = WriteRecall {
            member: Some(operation),
            upload: None,
            node_epoch: None,
            resume: None,
            rotate_writer: true,
            capacity_required: None,
            avoid_node: None,
        };
        let member = key(Uuid::new_v4(), Some(&write));
        assert_eq!(member, key(Uuid::new_v4(), Some(&write)));
        assert_ne!(member, key(operation, None));
        assert_ne!(
            member,
            rejection_key(ns, "LIB", operation, Uuid::new_v4(), Some(&write))
        );
        write.member = None;
        write.upload = Some(operation);
        let ordinary = key(Uuid::new_v4(), Some(&write));
        assert_ne!(ordinary, member);
        assert_eq!(ordinary, key(Uuid::new_v4(), Some(&write)));
        write.upload = None;
        write.node_epoch = Some(1);
        let rename = key(operation, Some(&write));
        assert_ne!(member, rename);
        write.node_epoch = Some(2);
        assert_ne!(rename, key(operation, Some(&write)));
    }

    #[test]
    fn legacy_recall_wait_can_be_recovered_without_trusting_the_old_wall_clock() {
        let id = Uuid::new_v4();
        let legacy = serde_json::json!({
            "id": id,
            "volume": Uuid::new_v4(),
            "pool": Uuid::new_v4(),
            "barcode": "RECALL01L8",
            "expires_unix_ms": 100_000,
            "yield_after_unix_ms": 95_000,
            "phase": {"phase": "waiting"}
        });
        let recall: DriveRecall = serde_json::from_value(legacy).unwrap();
        assert_eq!(recall.id, id);
        assert!(recall.unstarted());
        assert!(!recall.may_yield_writer());
        assert_eq!(recall.timing().yield_after_ms, Some(5_000));

        let ready = DriveRecall {
            expires_unix_ms: None,
            yield_after_unix_ms: None,
            timing: Some(RecallTiming {
                writer_yield_ready: true,
                ..recall.timing()
            }),
            ..recall
        };
        let raw = serde_json::to_value(&ready).unwrap();
        assert!(raw.get("expires_unix_ms").is_none());
        let resumed: DriveRecall = serde_json::from_value(raw).unwrap();
        assert_eq!(resumed.id, id);
        assert!(resumed.may_yield_writer());
    }
}
