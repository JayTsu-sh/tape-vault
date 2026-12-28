//! FDB journal for physical I/E reservations and their original export.

use super::*;
use crate::changer::commands::MediumChanger;
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use crate::managed_catalog::{MoveLocation, MoveLocationKind, MovePlan};
use crate::scsi::transport::ScsiTransport;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};

mod batches;
mod station;
pub(crate) use station::StationTask;
mod door;
pub(in crate::managed_catalog::control) use batches::dispatch::shared_export_gate_at;
pub(crate) use batches::dispatch::{
    CleanupReason, DispatchPhase, ExportDispatch, ExportPickupPreview, ExportPickupReconciliation,
    ExportPositionReview, ExportWork, QueuedMove,
};
pub(crate) use batches::drive_return::DriveReturnBinding;
pub(in crate::managed_catalog::control) use batches::drive_return::binding_at as drive_return_binding_at;
pub(in crate::managed_catalog::control) use batches::drive_return::is_drive_return;
pub(super) use batches::drive_return::{leave_drive_queue, queued_child_at};
pub(crate) use batches::{MoveBatchScope, PrepareMoveBatch};
pub(crate) use door::{
    DoorDecision, DoorPhase, DoorRequest, DoorScope, RemovalReconciliation,
    RestorePickupReconciliation,
};
pub(in crate::managed_catalog::control) use door::{
    blocking_deposits_at, record_pickup_conflicts_at,
};
pub(in crate::managed_catalog) mod history;
pub(crate) use history::HistoryReview;
mod shared_handoff;
pub(crate) use shared_handoff::SharedIeHandoffRequest;
pub(in crate::managed_catalog::control) use shared_handoff::{
    reconcile_handoff_manifest_at, require_handoff_manifest_at,
};
mod intake;
pub(in crate::managed_catalog::control) use intake::available_storage_homes;
pub(crate) use intake::{
    InboundPreview, InboundReconciliation, IntakePhase, IntakeProof, IntakeRequest, PrepareIntake,
};
mod layout;
pub(crate) use layout::SharedIeLayoutIntent;
pub(in crate::managed_catalog) use layout::discover_at;

// A terminal CHECK CONDITION is evidence about exactly one submitted MOVE.
// Preserve it after the temporary gate and the source reservation are gone.
fn record_move_rejection(
    tr: &Transaction,
    serial: &str,
    operation: Uuid,
    command: Uuid,
    claim: DeviceClaim,
    raw: &[u8],
) -> Result<()> {
    let (key, asc, ascq) = crate::scsi::sense::SenseInfo::from_bytes(raw)
        .current_condition()
        .filter(|(key, _, _)| *key == 5)
        .ok_or(CatalogError::Incomplete)?;
    write(
        tr,
        &physical_key(serial, 0x1e, command.as_bytes()),
        &json!({
            "operation":operation,"command":command,"claim":claim,"phase":"moving",
            "status":2,"sense_key":key,"asc":asc,"ascq":ascq,"sense":raw
        }),
    )
}

#[derive(Clone, Copy)]
pub(crate) struct ExportCleanupEvidence<'a> {
    pub(crate) observed: &'a SharedIeObservation<'a>,
    pub(crate) inventory: &'a Value,
    pub(crate) placements: Option<&'a BTreeMap<u16, [u8; 24]>>,
}

const MAX_RECORD_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog) struct SharedIeLayout {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    robot_only: bool,
    pub(in crate::managed_catalog) generation: Uuid,
    pub(in crate::managed_catalog) slots: BTreeSet<u16>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedExport {
    pub(in crate::managed_catalog) namespace: Uuid,
    pub(in crate::managed_catalog) operation: Uuid,
    pub(crate) principal: Uuid,
    pub(in crate::managed_catalog) logical_library: Option<Uuid>,
    pub(in crate::managed_catalog) layout: Uuid,
    pub(crate) plan: MovePlan,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::managed_catalog) enum SharedExportPhase {
    Reserved,
    Moving { command: Uuid },
    AwaitingPickup { command: Uuid },
    Returning { command: Uuid },
    PickedUp { door: Uuid },
    Returned { operation: Uuid },
    NeedsReconciliation { door: Uuid },
    Cancelled,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExportRecord {
    binding: SharedExport,
    station_continuity: Option<[u8; 24]>,
    source_placement: Option<[u8; 24]>,
    phase: SharedExportPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    awaiting_pickup_since_millis: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_placement: Option<[u8; 24]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_identity: Option<Uuid>,
}

pub(crate) struct SharedIeObservation<'a> {
    device: &'a dyn ScsiTransport,
    robot_only: bool,
    inventory_revision: Option<[u8; 24]>,
    map: ElementAddressMap,
    address: u16,
    continuity: Option<[u8; 24]>,
    source_address: u16,
    source_placement: Option<[u8; 24]>,
    target_placement: Option<[u8; 24]>,
    source_identity: Option<Uuid>,
    target_identity: Option<Uuid>,
    elements: Vec<ElementStatus>,
}

impl<'a> SharedIeObservation<'a> {
    pub(crate) fn capture(
        device: &'a dyn ScsiTransport,
        address: u16,
        source_address: u16,
    ) -> crate::error::Result<Self> {
        Self::capture_move(device, address, source_address, false)
    }

    pub(crate) fn capture_move(
        device: &'a dyn ScsiTransport,
        address: u16,
        source_address: u16,
        robot_only: bool,
    ) -> crate::error::Result<Self> {
        let unproven = || crate::error::TapeError::Refused {
            reason: "共享 I/E 站缺少连续性证明".into(),
        };
        let before = device.ie_station_continuity(address);
        let inventory_revision = device.changer_inventory_revision();
        if !robot_only && (before.is_none() || inventory_revision.is_none()) {
            return Err(unproven());
        }
        let source_placement = device.storage_placement(source_address);
        let target_placement = device.ie_slot_generation(address);
        let source_identity = device.element_media_identity(source_address);
        let target_identity = device.element_media_identity(address);
        let mut changer = MediumChanger::new(device);
        let map = changer.load_address_map()?.clone();
        let elements = changer.read_all_status()?;
        let observation = Self {
            device,
            robot_only,
            inventory_revision,
            map,
            address,
            continuity: before,
            source_address,
            source_placement,
            target_placement,
            source_identity,
            target_identity,
            elements,
        };
        if !observation.is_current() {
            return Err(unproven());
        }
        Ok(observation)
    }

    fn is_current(&self) -> bool {
        self.device.changer_inventory_revision() == self.inventory_revision
            && self.device.ie_station_continuity(self.address) == self.continuity
            && self.device.storage_placement(self.source_address) == self.source_placement
            && self.device.ie_slot_generation(self.address) == self.target_placement
            && self.device.element_media_identity(self.source_address) == self.source_identity
            && self.device.element_media_identity(self.address) == self.target_identity
            && self.device.changer_inventory_revision() == self.inventory_revision
    }

    pub(crate) fn device(&self) -> &dyn ScsiTransport {
        self.device
    }

    pub(crate) fn versioned_inventory(
        &self,
    ) -> Option<([u8; 24], &ElementAddressMap, &[ElementStatus])> {
        self.inventory_revision
            .map(|revision| (revision, &self.map, self.elements.as_slice()))
    }

    pub(crate) fn matches_inventory(
        &self,
        map: &ElementAddressMap,
        elements: &[ElementStatus],
    ) -> bool {
        &self.map == map && self.elements == elements
    }

    // Two internally stable inventories can describe different cartridges.
    pub(crate) fn same_move_evidence(&self, other: &Self) -> bool {
        self.inventory_revision == other.inventory_revision
            && self.continuity == other.continuity
            && self.source_placement == other.source_placement
            && self.target_placement == other.target_placement
            && self.source_identity == other.source_identity
            && self.target_identity == other.target_identity
    }

    pub(crate) fn confirms(&self, export: &SharedExport, arrived: bool) -> bool {
        let plan = &export.plan;
        if self.address != plan.destination.address
            || self.source_address != plan.source.address
            || self.map != plan.map
        {
            return false;
        }
        let at = |addr| self.elements.iter().find(|element| element.address == addr);
        let (Some(source), Some(target)) = (at(plan.source.address), at(self.address)) else {
            return false;
        };
        let accessible = |element: &ElementStatus| {
            element.accessible == Some(true) && !element.exception && !element.disabled
        };
        if source.element_type != ElementType::Storage
            || target.element_type != ElementType::ImportExport
            || !accessible(source)
            || !accessible(target)
            || target.export_enabled != Some(true)
            || self.robot_only && target.import_enabled != Some(true)
            || target.operator_inserted != Some(false)
        {
            return false;
        }
        let (occupied, empty) = if arrived {
            (target, source)
        } else {
            (source, target)
        };
        occupied.is_data_medium()
            && occupied.volume_tag.as_deref() == Some(plan.barcode.as_str())
            && !empty.full
            && self
                .elements
                .iter()
                .filter(|element| {
                    element.full && element.volume_tag.as_deref() == Some(plan.barcode.as_str())
                })
                .count()
                == 1
            && self.is_current()
    }

    pub(crate) fn confirms_intake(&self, plan: &MovePlan, arrived: bool, deposited: bool) -> bool {
        if self.address != plan.source.address
            || self.source_address != plan.destination.address
            || self.map != plan.map
            || !self.is_current()
        {
            return false;
        }
        let at = |address| {
            self.elements.iter().find(|row| {
                row.address == address
                    && row.accessible == Some(true)
                    && !row.exception
                    && !row.disabled
            })
        };
        let (Some(ie), Some(storage)) = (at(self.address), at(self.source_address)) else {
            return false;
        };
        if ie.element_type != ElementType::ImportExport
            || storage.element_type != ElementType::Storage
            || ie.import_enabled != Some(true)
        {
            return false;
        }
        let (full, empty) = if arrived {
            (storage, ie)
        } else {
            (ie, storage)
        };
        full.is_data_medium()
            && full.volume_tag.as_deref() == Some(plan.barcode.as_str())
            && !empty.full
            && if arrived {
                self.source_placement.is_some()
            } else {
                ie.operator_inserted == Some(deposited) && self.source_placement.is_none()
            }
            && self
                .elements
                .iter()
                .filter(|row| row.full && row.volume_tag.as_deref() == Some(plan.barcode.as_str()))
                .count()
                == 1
    }
}

impl SharedIeLayout {
    fn valid(&self) -> bool {
        !self.generation.is_nil()
            && (1..=ElementAddressMap::MAX_SHARED_IE_SLOTS).contains(&self.slots.len())
    }
}

impl SharedExport {
    fn validate(&self) -> Result<()> {
        self.plan.validate()?;
        if [self.namespace, self.operation, self.principal, self.layout]
            .iter()
            .any(Uuid::is_nil)
            || self.logical_library.is_some_and(|id| id.is_nil())
            || self.plan.source.kind != MoveLocationKind::Storage
            || self.plan.destination.kind != MoveLocationKind::ImportExport
            || self.plan.home_address != Some(self.plan.source.address)
        {
            return Err(CatalogError::Invalid("共享出库原操作或位置无效"));
        }
        Ok(())
    }
}

pub(super) fn physical_key(serial: &str, kind: u8, suffix: &[u8]) -> Vec<u8> {
    let mut key = [PREFIX, b"shared-ie/1/"].concat();
    append_component(&mut key, serial.as_bytes());
    key.push(kind);
    key.extend_from_slice(suffix);
    key
}

// Batch keys end in three UUIDs. Suffix bytes are reserved for bounded
// continuations, read and written in the same transaction as the first part.
const MAX_BATCH_PARTS: usize = 4;
fn is_batch_key(key: &[u8]) -> bool {
    key.strip_prefix(PREFIX).is_some_and(|key| {
        [b"shared-ie/prepare/1/".as_slice(), b"shared-ie/batch/1/"]
            .iter()
            .any(|prefix| key.strip_prefix(*prefix).is_some_and(|ids| ids.len() == 48))
    })
}

pub(super) async fn read<T: DeserializeOwned + Serialize>(
    tr: &Transaction,
    key: &[u8],
) -> Result<Option<T>> {
    let Some(raw) = tr.get(key, false).await? else {
        return Ok(None);
    };
    let corrupt = || CatalogError::Corrupt("共享 I/E 记录编码无效");
    if raw.len() > MAX_RECORD_BYTES {
        return Err(corrupt());
    }
    let mut joined;
    let raw: &[u8] = if let [0xff, parts] = raw.as_ref() {
        if !is_batch_key(key) || !(2..=MAX_BATCH_PARTS).contains(&usize::from(*parts)) {
            return Err(corrupt());
        }
        joined = Vec::new();
        for part in 0..*parts {
            let bytes = tr
                .get(&[key, &[part]].concat(), false)
                .await?
                .ok_or_else(corrupt)?;
            if bytes.is_empty()
                || bytes.len() > MAX_RECORD_BYTES
                || (part + 1 < *parts && bytes.len() != MAX_RECORD_BYTES)
            {
                return Err(corrupt());
            }
            joined.extend_from_slice(&bytes);
        }
        &joined
    } else {
        raw.as_ref()
    };
    decode_record(raw).map(Some)
}

fn decode_record<T: DeserializeOwned + Serialize>(raw: &[u8]) -> Result<T> {
    let corrupt = || CatalogError::Corrupt("共享 I/E 记录编码无效");
    let value = serde_json::from_slice(raw).map_err(|_| corrupt())?;
    if serde_json::to_vec(&value).map_err(|_| corrupt())? != raw {
        return Err(corrupt());
    }
    Ok(value)
}

// All four protocols occupy the same key. Never reuse a result across calls:
// a transaction can change its own gate between two admission checks.
pub(super) struct MechanicalGate {
    pub(super) version: u64,
    pub(super) raw: foundationdb::future::FdbSlice,
}

pub(super) async fn mechanical_gate_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<MechanicalGate>> {
    let key = native_device::library_gate(ns, serial);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    if raw.len() > MAX_RECORD_BYTES {
        return Err(CatalogError::Corrupt("机械任务 gate 过大"));
    }
    #[derive(Deserialize)]
    struct Header {
        version: u64,
    }
    let header: Header =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("机械任务gate JSON损坏"))?;
    Ok(Some(MechanicalGate {
        version: header.version,
        raw,
    }))
}

pub(super) async fn shared_gate_from(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    gate: MechanicalGate,
) -> Result<Option<Value>> {
    match gate.version {
        1 => Ok(None),
        2 => batches::dispatch::shared_export_gate_from(tr, ns, serial, &gate.raw).await,
        3 => door::door_gate_from(tr, ns, serial, &gate.raw).await,
        4 => intake::intake_gate_from(tr, ns, serial, &gate.raw).await,
        _ => Err(CatalogError::Corrupt("未知机械任务 gate 版本")),
    }
}

pub(super) fn write<T: Serialize>(tr: &Transaction, key: &[u8], value: &T) -> Result<()> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| CatalogError::Corrupt("共享 I/E 记录无法编码"))?;
    if is_batch_key(key) {
        let parts = bytes.chunks(MAX_RECORD_BYTES);
        if parts.len() > MAX_BATCH_PARTS {
            return Err(CatalogError::Invalid("共享 MOVE 批次记录过大"));
        }
        tr.clear_range(
            &[key, &[0]].concat(),
            &[key, &[MAX_BATCH_PARTS as u8]].concat(),
        );
        if parts.len() > 1 {
            tr.set(key, &[0xff, parts.len() as u8]);
            for (part, data) in parts.enumerate() {
                tr.set(&[key, &[part as u8]].concat(), data);
            }
            return Ok(());
        }
    } else if bytes.len() > MAX_RECORD_BYTES {
        return Err(CatalogError::Invalid("共享 I/E 记录过大"));
    }
    tr.set(key, &bytes);
    Ok(())
}

async fn layout_at(tr: &Transaction, serial: &str) -> Result<Option<SharedIeLayout>> {
    let layout: Option<SharedIeLayout> = read(tr, &physical_key(serial, b'l', &[])).await?;
    if layout.as_ref().is_some_and(|layout| !layout.valid()) {
        return Err(CatalogError::Corrupt("共享 I/E 布局无效"));
    }
    Ok(layout)
}

pub(in crate::managed_catalog) async fn require_exclusive_ie_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<()> {
    if layout_at(tr, serial)
        .await?
        .is_some_and(|layout| layout.slots.contains(&address))
        || tr
            .get(&physical_key(serial, b's', &address.to_be_bytes()), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::Invalid("共享 I/E 槽须通过原交接操作使用"));
    }
    Ok(())
}

// Count live handoffs in the same transaction as the competing claim. No
// counter to repair on cancellation, abort, or a lost commit response.
pub(in crate::managed_catalog::control) async fn require_return_capacity(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    consumed: &[u16],
) -> Result<()> {
    if consumed.is_empty() {
        return Ok(());
    }
    let Some(layout) = layout_at(tr, serial).await?.filter(|l| l.robot_only) else {
        return Ok(());
    };
    let mut demand = 0;
    for address in &layout.slots {
        if let Some(record) = export_at_address(tr, serial, *address).await?
            && !record.holds_source()
            && record.binding.namespace == ns
            && record.binding.logical_library == logical
        {
            demand += 1;
        }
    }
    if demand == 0 {
        return Ok(());
    }
    let inventory = library_observations::current_ie_inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let map = inventory.map.as_ref().ok_or(CatalogError::Incomplete)?;
    let free = intake::eligible_homes(
        tr,
        ns,
        serial,
        logical,
        map,
        &inventory,
        intake::HomeSearch::All,
    )
    .await?;
    let remaining = free.iter().filter(|addr| !consumed.contains(addr)).count();
    if remaining < free.len() && remaining < demand {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

async fn export_at_address(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<Option<ExportRecord>> {
    let Some(raw) = tr
        .get(&physical_key(serial, b's', &address.to_be_bytes()), false)
        .await?
    else {
        return Ok(None);
    };
    let operation = uuid_from(&raw)?;
    let record = read_export(tr, serial, operation)
        .await?
        .filter(|record| {
            record.binding.plan.destination.address == address
                && !matches!(
                    record.phase,
                    SharedExportPhase::Cancelled
                        | SharedExportPhase::PickedUp { .. }
                        | SharedExportPhase::Returned { .. }
                )
        })
        .ok_or(CatalogError::Corrupt("共享 I/E 预约与原操作不符"))?;
    Ok(Some(record))
}

pub(in crate::managed_catalog::control) async fn released_sources_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<BTreeSet<(u16, u16, String)>> {
    let mut released = BTreeSet::new();
    if let Some(layout) = layout_at(tr, serial).await? {
        for address in &layout.slots {
            if let Some(record) = export_at_address(tr, serial, *address).await?
                && record.binding.namespace == ns
                && matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
            {
                require_reservation(tr, serial, &record.binding).await?;
                released.insert((
                    *address,
                    record.binding.plan.source.address,
                    record.binding.plan.barcode,
                ));
            }
        }
    }
    Ok(released)
}

pub(in crate::managed_catalog) async fn observed_export_library_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    barcode: &str,
) -> Result<Option<Uuid>> {
    let Some(record) = export_at_address(tr, serial, address).await? else {
        return Ok(None);
    };
    if record.binding.namespace == ns
        && record.binding.plan.barcode == barcode
        && matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
    {
        Ok(record.binding.logical_library)
    } else {
        Ok(None)
    }
}

fn reservation_state(
    record: &ExportRecord,
    robot_only: bool,
    gate: Option<&Value>,
) -> &'static str {
    match record.phase {
        SharedExportPhase::Reserved => "reserved",
        SharedExportPhase::Moving { .. } | SharedExportPhase::Returning { .. } => {
            "outcome_unconfirmed"
        }
        SharedExportPhase::AwaitingPickup { .. }
            if gate.is_some_and(|g| g["operation"] == json!(record.binding.operation)) =>
        {
            "unlocking"
        }
        SharedExportPhase::AwaitingPickup { .. } if robot_only => "at_ie",
        SharedExportPhase::AwaitingPickup { .. } => "awaiting_pickup",
        SharedExportPhase::NeedsReconciliation { .. } => "needs_reconciliation",
        SharedExportPhase::Cancelled
        | SharedExportPhase::PickedUp { .. }
        | SharedExportPhase::Returned { .. } => unreachable!("checked occupancy"),
    }
}

fn show_pickup_time(row: &mut Value, since: Option<i64>) {
    if row["state"] == "awaiting_pickup"
        && let Some(since) = since
    {
        row["awaiting_pickup_since_millis"] = json!(since);
    }
}

fn show_inbound(row: &mut Value, task: &intake::IntakeTask) -> Result<()> {
    row["move_operation"] = json!(task.request.request_id);
    if let Some(reason) = task.reason_code() {
        row["reason"] = json!(reason);
    }
    row["state"] = json!(match task.phase {
        IntakePhase::Locking => "dispatching",
        IntakePhase::Moving { command, .. }
        | IntakePhase::DeviceRejected { command, .. }
        | IntakePhase::NotIssued { command, .. } => {
            row["command"] = json!(command);
            "outcome_unconfirmed"
        }
        IntakePhase::Unlocking { .. } => "unlocking",
        _ => return Err(CatalogError::Incomplete),
    });
    Ok(())
}

struct StationActivity {
    export: Option<ExportDispatch>,
    inbound: Option<intake::IntakeTask>,
    queued: BTreeMap<(u16, Uuid), Uuid>,
}

impl StationActivity {
    fn show_cleanup(&self, address: u16, logical: Option<Uuid>, slot: &mut Value) {
        if let Some(gate) = &self.export
            && gate.binding.plan.destination.address == address
            && logical.is_none_or(|id| gate.binding.logical_library == Some(id))
            && let DispatchPhase::Cleaning { reason, .. } = gate.phase
        {
            slot["cleanup"] = json!({"operation":gate.name(),"state":"unlocking","reason":gate.cleanup_reason(reason)});
        } else if let Some(task) = &self.inbound
            && task.plan.source.address == address
            && logical.is_none_or(|id| task.scope.logical_library == Some(id))
            && matches!(task.phase, IntakePhase::Unlocking { arrived: false, .. })
        {
            slot["cleanup"] = json!({"operation":task.request.request_id,"state":"unlocking","reason":task.reason_code()});
        }
    }

    async fn load(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Self> {
        Ok(Self {
            inbound: intake::pending_at(tr, ns, serial).await?,
            export: batches::dispatch::dispatch_at(tr, ns, serial).await?,
            queued: batches::queued_returns(tr, serial).await?,
        })
    }
}

async fn project_station_activity(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    activity: &StationActivity,
    case: Option<Uuid>,
    row: &mut Value,
) -> Result<()> {
    let generation = row
        .get("handoff_generation")
        .unwrap_or(&row["generation"])
        .clone();
    let export = activity.export.as_ref().filter(|gate| {
        gate.binding.plan.destination.address == address
            && generation == json!(gate.returning.unwrap_or_else(|| gate.name()))
    });
    if let Some(gate) = export {
        gate.show_pending_command(row);
    }
    if case.is_some() {
        row["state"] = json!("needs_reconciliation");
    } else if let Some(task) = activity
        .inbound
        .as_ref()
        .filter(|t| t.plan.source.address == address && generation == json!(t.deposit))
    {
        show_inbound(row, task)?;
    } else if let Some(gate) = export.filter(|g| g.returning.is_some()) {
        row["move_operation"] = json!(gate.name());
        row["state"] = json!(if gate.phase == DispatchPhase::Locking {
            "dispatching"
        } else {
            "outcome_unconfirmed"
        });
    } else if !matches!(
        row["state"].as_str(),
        Some("awaiting_pickup" | "at_ie" | "pending_claim")
    ) {
        return Ok(());
    } else if let Some(wait) = intake::waiting::snapshot(tr, ns, serial, address).await?
        && generation == json!(wait.generation)
    {
        row["state"] = json!("waiting_resource");
        row["move_operation"] = json!(wait.request.request_id);
    } else if let Some(id) = generation.as_str().and_then(|s| Uuid::parse_str(s).ok())
        && let Some(operation) = activity.queued.get(&(address, id))
    {
        row["state"] = json!("waiting_resource");
        row["move_operation"] = json!(operation);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn logical_ie_status_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Uuid,
    inventory: &Value,
) -> Result<Option<Value>> {
    let Some(layout) = layout_at(tr, serial).await? else {
        return Ok(None);
    };
    let gate = shared_export_gate_at(tr, ns, serial).await?;
    let activity = StationActivity::load(tr, ns, serial).await?;
    let inbound = &activity.inbound;
    let mut slots = Vec::new();
    for address in layout.slots {
        let mut value = json!({"address":address,"state":"unverified"});
        let mut pickup_since = None;
        if let Some(record) = export_at_address(tr, serial, address).await? {
            value["state"] = json!("reserved");
            if record.binding.namespace == ns && record.binding.logical_library == Some(logical) {
                value["operation"] = json!(record.binding.operation);
                value["barcode"] = json!(record.binding.plan.barcode);
                let state = reservation_state(&record, layout.robot_only, gate.as_ref());
                value["state"] = json!(state);
                pickup_since = record.awaiting_pickup_since_millis;
                value["handoff_generation"] = json!(record.binding.operation);
                project_station_activity(
                    tr,
                    ns,
                    serial,
                    address,
                    &activity,
                    door::quarantine_case_at(tr, serial, address).await?,
                    &mut value,
                )
                .await?;
            }
        } else if inventory["status"] == "current"
            && let Some(volumes) = inventory["observation"]["volumes"].as_array()
        {
            value["state"] = json!(
                if volumes.iter().any(|volume| volume["address"] == address) {
                    "occupied"
                } else {
                    "unreserved"
                }
            );
        }
        if let Some(task) = inbound
            .as_ref()
            .filter(|t| t.plan.source.address == address)
        {
            if task.scope.logical_library == Some(logical) {
                value["barcode"] = json!(task.plan.barcode);
                show_inbound(&mut value, task)?;
            } else {
                value = json!({"address":address,"state":"reserved"});
            }
        }
        activity.show_cleanup(address, Some(logical), &mut value);
        show_pickup_time(&mut value, pickup_since);
        slots.push(value);
    }
    Ok(Some(
        json!({"layout_generation":layout.generation,"slots":slots}),
    ))
}

pub(in crate::managed_catalog) async fn configured_ie_at(
    tr: &Transaction,
    serial: &str,
) -> Result<Vec<u16>> {
    Ok(layout_at(tr, serial)
        .await?
        .map_or_else(Vec::new, |layout| layout.slots.into_iter().collect()))
}

pub(in crate::managed_catalog) async fn require_unreserved_storage_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<()> {
    if tr
        .get(&physical_key(serial, b'h', &address.to_be_bytes()), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_unreserved_barcode_at(
    tr: &Transaction,
    serial: &str,
    barcode: &str,
) -> Result<()> {
    if tr
        .get(&physical_key(serial, b'b', barcode.as_bytes()), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

pub(super) async fn blocking_exports_at(tr: &Transaction, serial: &str) -> Result<Vec<Uuid>> {
    let prefix = physical_key(serial, b's', &[]);
    let page = read_page(tr, &prefix, None, 16, false).await?;
    page.items
        .into_iter()
        .map(|(key, operation)| {
            if key.len() != prefix.len() + 2 {
                return Err(CatalogError::Corrupt("共享 I/E 预约索引地址无效"));
            }
            uuid_from(&operation)
        })
        .collect()
}

async fn read_export(
    tr: &Transaction,
    serial: &str,
    operation: Uuid,
) -> Result<Option<ExportRecord>> {
    let record: Option<ExportRecord> =
        read(tr, &physical_key(serial, b'o', operation.as_bytes())).await?;
    if let Some(record) = &record {
        record
            .binding
            .validate()
            .map_err(|_| CatalogError::Corrupt("共享 I/E 原操作无效"))?;
        if record.binding.operation != operation {
            return Err(CatalogError::Corrupt("共享 I/E 原操作索引不符"));
        }
        match record.phase {
            SharedExportPhase::Moving { command, .. }
            | SharedExportPhase::Returning { command, .. }
            | SharedExportPhase::AwaitingPickup { command, .. }
                if command.is_nil() =>
            {
                return Err(CatalogError::Corrupt("共享 I/E 命令身份无效"));
            }
            _ => {}
        }
    }
    Ok(record)
}

async fn find_export(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
) -> Result<Option<ExportRecord>> {
    let record = read_export(tr, serial, binding.operation).await?;
    if record
        .as_ref()
        .is_some_and(|record| &record.binding != binding)
    {
        return Err(CatalogError::Invalid("共享 I/E 操作身份已绑定不同请求"));
    }
    Ok(record)
}

fn reservation_keys(serial: &str, binding: &SharedExport) -> [Vec<u8>; 3] {
    [
        physical_key(
            serial,
            b's',
            &binding.plan.destination.address.to_be_bytes(),
        ),
        physical_key(serial, b'h', &binding.plan.source.address.to_be_bytes()),
        physical_key(serial, b'b', binding.plan.barcode.as_bytes()),
    ]
}

impl ExportRecord {
    // A device that reported a UUID must keep reporting it. A barcode-only
    // robot may still lack one after review, but cannot contradict evidence.
    fn matches_identity(&self, verified: Option<Uuid>, observed: Option<Uuid>) -> bool {
        match self.media_identity {
            Some(original) => {
                observed == Some(original) && verified.is_none_or(|id| id == original)
            }
            None => verified.zip(observed).is_none_or(|(a, b)| a == b),
        }
    }

    // A UUID first reported at settlement was absent from the command's
    // identity check. Read its global freeze and both mappings with conflicts
    // before changing the reservation, including on a proven non-submission.
    async fn require_observed_identity(
        &self,
        tr: &Transaction,
        serial: &str,
        verified: Option<Uuid>,
        observed: Option<Uuid>,
    ) -> Result<()> {
        if !self.matches_identity(verified, observed) {
            return Err(CatalogError::Incomplete);
        }
        if let (None, None, Some(identity)) = (self.media_identity, verified, observed)
            && (identity.is_nil()
                || history::check_identity(tr, serial, &self.binding.plan.barcode, identity, false)
                    .await?
                    .is_some())
        {
            return Err(CatalogError::Incomplete);
        }
        Ok(())
    }

    fn holds_source(&self) -> bool {
        matches!(
            self.phase,
            SharedExportPhase::Reserved | SharedExportPhase::Moving { .. }
        )
    }

    fn held_keys(&self, serial: &str) -> impl Iterator<Item = Vec<u8>> {
        let [ie, storage, barcode] = reservation_keys(serial, &self.binding);
        [ie, barcode]
            .into_iter()
            .chain(self.holds_source().then_some(storage))
    }
}

// Publish the first pickup time with gate release. Keep it on the
// reservation across a failed return, inspection or ownership change.
async fn begin_pickup_wait(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
    since: i64,
) -> Result<()> {
    let mut record = require_reservation(tr, serial, binding).await?;
    if !matches!(record.phase, SharedExportPhase::AwaitingPickup { .. }) {
        return Err(CatalogError::OwnerFenced);
    }
    record.awaiting_pickup_since_millis.get_or_insert(since);
    save_export(tr, serial, &record)
}

async fn require_reservation(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
) -> Result<ExportRecord> {
    let record = find_export(tr, serial, binding)
        .await?
        .ok_or(CatalogError::Invalid("缺少原共享 I/E 操作"))?;
    for key in record.held_keys(serial) {
        if tr.get(&key, false).await?.as_deref() != Some(binding.operation.as_bytes().as_slice()) {
            return Err(CatalogError::OwnerFenced);
        }
    }
    Ok(record)
}

fn save_export(tr: &Transaction, serial: &str, record: &ExportRecord) -> Result<()> {
    write(
        tr,
        &physical_key(serial, b'o', record.binding.operation.as_bytes()),
        record,
    )
}

// These transitions are called inside the device operation transaction. The
// caller must validate the active route, authorization and mechanical gate in
// the same transaction. Neither station evidence nor a reservation grants PR.
pub(in crate::managed_catalog) async fn reserve_export_at(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
    observed: &SharedIeObservation<'_>,
) -> Result<SharedExportPhase> {
    validate_physical_serial(serial)?;
    binding.validate()?;
    if let Some(record) = find_export(tr, serial, binding).await? {
        if record.phase != SharedExportPhase::Cancelled {
            require_reservation(tr, serial, binding).await?;
        }
        return Ok(record.phase);
    }
    require_layout_slot(tr, serial, binding).await?;
    let keys = reservation_keys(serial, binding);
    for key in &keys {
        if tr.get(key, false).await?.is_some() {
            return Err(CatalogError::PoolBusy);
        }
    }
    if !observed.confirms(binding, false) {
        return Err(CatalogError::Incomplete);
    }
    if !layout_at(tr, serial).await?.is_some_and(|l| l.robot_only)
        && (observed.source_placement.is_none()
            || observed.continuity.is_none()
            || observed.inventory_revision.is_none())
    {
        return Err(CatalogError::Incomplete);
    }
    save_export(
        tr,
        serial,
        &ExportRecord {
            binding: binding.clone(),
            station_continuity: observed.continuity,
            source_placement: observed.source_placement,
            phase: SharedExportPhase::Reserved,
            awaiting_pickup_since_millis: None,
            target_placement: None,
            media_identity: observed.source_identity,
        },
    )?;
    for key in &keys {
        tr.set(key, binding.operation.as_bytes());
    }
    Ok(SharedExportPhase::Reserved)
}

async fn require_layout_slot(tr: &Transaction, serial: &str, binding: &SharedExport) -> Result<()> {
    let layout = layout_at(tr, serial)
        .await?
        .ok_or(CatalogError::Invalid("物理库未启用共享 I/E 布局"))?;
    if layout.generation != binding.layout
        || !layout.slots.contains(&binding.plan.destination.address)
    {
        return Err(CatalogError::Invalid("共享 I/E 布局已改变或目标槽未授权"));
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn begin_export_at(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
    command: Uuid,
    observed: &SharedIeObservation<'_>,
) -> Result<bool> {
    let mut record = require_reservation(tr, serial, binding).await?;
    if record.phase != SharedExportPhase::Reserved {
        // A committed command can be observed by a successor, not reissued.
        return Ok(false);
    }
    require_layout_slot(tr, serial, binding).await?;
    if command.is_nil()
        || record.station_continuity != observed.continuity
        || record.source_placement != observed.source_placement
        || !observed.confirms(binding, false)
    {
        return Err(CatalogError::Incomplete);
    }
    record.phase = SharedExportPhase::Moving { command };
    save_export(tr, serial, &record)?;
    Ok(true)
}

pub(in crate::managed_catalog) async fn confirm_export_at(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
    completed_command: Uuid,
    verified_identity: Option<Uuid>,
    observed: &SharedIeObservation<'_>,
) -> Result<()> {
    let mut record = require_reservation(tr, serial, binding).await?;
    let command = match record.phase {
        SharedExportPhase::Moving { command } => command,
        SharedExportPhase::AwaitingPickup { command } if command == completed_command => {
            return Ok(());
        }
        _ => return Err(CatalogError::Invalid("共享 I/E 未提交原 MOVE 意图")),
    };
    require_layout_slot(tr, serial, binding).await?;
    if command != completed_command
        || observed.continuity != record.station_continuity
        || observed.source_placement.is_some()
        || !observed.confirms(binding, true)
    {
        return Err(CatalogError::Incomplete);
    }
    record
        .require_observed_identity(tr, serial, verified_identity, observed.target_identity)
        .await?;
    // require_reservation read all three keys with conflicts in this transaction.
    tr.clear(&physical_key(
        serial,
        b'h',
        &binding.plan.source.address.to_be_bytes(),
    ));
    record.phase = SharedExportPhase::AwaitingPickup { command };
    record.target_placement = observed.target_placement;
    record.media_identity = observed.target_identity;
    save_export(tr, serial, &record)
}

fn local_principal_key() -> Vec<u8> {
    [PREFIX, b"shared-ie/local-root/1"].concat()
}

// Scheduling may isolate malformed unarmed rows, but cannot use a partial
// snapshot when the durable queue itself exceeds the bounded scan.
async fn scheduling_rows(
    tr: &Transaction,
    prefix: &[u8],
    capacity: usize,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let page = read_page(tr, prefix, None, capacity * 2, false).await?;
    if page.next.is_some() {
        log::warn!("共享 I/E 等待队列超过调度扫描上限，保留全部等待记录");
        return Ok(Vec::new());
    }
    Ok(page.items)
}

fn management_domain_key() -> Vec<u8> {
    [PREFIX, b"shared-ie/domain/1"].concat()
}

pub(super) async fn require_management_domain(tr: &Transaction, domain: Uuid) -> Result<()> {
    if tr.get(&management_domain_key(), false).await?.as_deref()
        != Some(domain.as_bytes().as_slice())
    {
        return Err(CatalogError::Invalid("共享 I/E 管理域与 FDB 不符"));
    }
    Ok(())
}

impl ManagedCatalog {
    // The pair belongs to the catalog, never to a particular HA node. Read
    // both keys with conflicts so a concurrent external bind cannot win too.
    pub(crate) async fn local_ie_identity(&self, initialize: bool) -> Result<(Uuid, Uuid)> {
        let candidate = (Uuid::new_v4(), Uuid::new_v4());
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let key = management_domain_key();
                        let root = local_principal_key();
                        match (tr.get(&key, false).await?, tr.get(&root, false).await?) {
                            (None, None) if initialize => {
                                tr.set(&key, candidate.0.as_bytes());
                                tr.set(&root, candidate.1.as_bytes());
                                Ok(candidate)
                            }
                            (Some(domain), Some(operator)) => {
                                let parse = |bytes: &[u8]| {
                                    Uuid::from_slice(bytes)
                                        .ok()
                                        .filter(|id| !id.is_nil())
                                        .ok_or(CatalogError::Invalid("内置共享 I/E 身份损坏"))
                                };
                                let pair = (parse(&domain)?, parse(&operator)?);
                                if pair.0 == pair.1 {
                                    return Err(CatalogError::Invalid("共享 I/E 域和操作者重复"));
                                }
                                Ok(pair)
                            }
                            _ => Err(CatalogError::Invalid(
                                "未初始化内置共享 I/E 或已绑定外部网关",
                            )),
                        }
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn check_external_ie_domain(&self, domain: Uuid) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        if tr.get(&local_principal_key(), false).await?.is_some() {
            return Err(CatalogError::Invalid("已启用内置共享 I/E 管理"));
        }
        Ok(())
    }

    pub(crate) async fn bind_shared_ie_management_domain(&self, domain: Uuid) -> Result<()> {
        if domain.is_nil() {
            return Err(CatalogError::Invalid("共享 I/E 管理域 UUID 无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let key = management_domain_key();
                        if tr.get(&local_principal_key(), false).await?.is_some() {
                            return Err(CatalogError::Invalid("已启用内置共享 I/E 管理"));
                        }
                        if let Some(saved) = tr.get(&key, false).await? {
                            if saved.as_ref() != domain.as_bytes() {
                                return Err(CatalogError::Invalid("共享 I/E 管理域与 FDB 不符"));
                            }
                        } else {
                            tr.set(&key, domain.as_bytes());
                        }
                        Ok(())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn shared_ie_physical_view(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
    ) -> Result<Value> {
        validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let layout = layout_at(&tr, serial).await?;
        let gate = shared_export_gate_at(&tr, ns, serial).await?;
        let activity = StationActivity::load(&tr, ns, serial).await?;
        let inbound = &activity.inbound;
        // All slots share one FDB read version. The layout bound also caps
        // the number of independent lookups in flight.
        let slots = if let Some(layout) = &layout {
            let tr = &tr;
            let gate = &gate;
            let activity = &activity;
            futures_util::future::try_join_all(layout.slots.iter().map(|&address| async move {
                let mut pickup_since = None;
                let reservation = if let Some(raw) = tr
                    .get(&physical_key(serial, b's', &address.to_be_bytes()), false)
                    .await?
                {
                    let operation = uuid_from(&raw)?;
                    let record = read_export(tr, serial, operation)
                        .await?
                        .ok_or(CatalogError::Corrupt("共享 I/E 预约缺少原操作"))?;
                    if record.binding.plan.destination.address != address
                        || matches!(
                            record.phase,
                            SharedExportPhase::Cancelled
                                | SharedExportPhase::PickedUp { .. }
                                | SharedExportPhase::Returned { .. }
                        )
                        || record.binding.layout != layout.generation
                    {
                        return Err(CatalogError::Corrupt("共享 I/E 预约与原操作不符"));
                    }
                    let state = reservation_state(&record, layout.robot_only, gate.as_ref());
                    let mut reservation = json!({"operation":operation,"handoff_generation":operation,"namespace":record.binding.namespace,
                        "logical_library":record.binding.logical_library,"barcode":record.binding.plan.barcode,
                        "source":record.binding.plan.source.address,"state":state});
                    pickup_since = record.awaiting_pickup_since_millis;
                    if let SharedExportPhase::Moving { command }
                    | SharedExportPhase::Returning { command } = record.phase
                        && let Some(active) = gate
                    {
                        reservation["command"] = json!(command);
                        reservation["move_operation"] = active["operation"].clone();
                    }
                    Some(reservation)
                } else {
                    None
                };
                let mut reservation = if reservation.is_none() {
                    door::deposit_at(tr, serial, address).await?.map(|deposit| {
                        json!({"state":if deposit.quarantined {"needs_reconciliation"} else {"pending_claim"},"generation":deposit.generation,"barcode":deposit.barcode})
                    })
                } else {
                    reservation
                };
                // Arrival consumes the deposit or export reservation before the
                // station releases its lock. Keep the original source visible.
                if reservation.is_none()
                    && let Some(task) = inbound.as_ref().filter(|t| {
                        t.plan.source.address == address
                            && matches!(t.phase, IntakePhase::Unlocking { arrived: true, .. })
                    })
                {
                    let mut row = json!({"barcode":task.plan.barcode,"logical_library":task.scope.logical_library});
                    if task.is_return() {
                        row["operation"] = json!(task.deposit);
                        row["handoff_generation"] = json!(task.deposit);
                        row["namespace"] = json!(ns);
                    } else {
                        row["generation"] = json!(task.deposit);
                    }
                    reservation = Some(row);
                }
                let case = door::quarantine_case_at(tr, serial, address).await?;
                if let Some(row) = reservation.as_mut() {
                    project_station_activity(tr, ns, serial, address, activity, case, row)
                        .await?;
                    show_pickup_time(row, pickup_since);
                }
                let mut slot = json!({"address":address,"shared":true,"reservation":reservation,"case_id":case});
                activity.show_cleanup(address, None, &mut slot);
                Ok::<_, CatalogError>(slot)
            })).await?
        } else {
            Vec::new()
        };
        let evidence =
            crate::managed_catalog::control::library_observations::shared_ie_evidence_at(
                &tr, ns, serial,
            )
            .await?;
        Ok(
            json!({"version":1,"management_domain":domain,"library_serial":serial,"evidence":evidence,
            "namespace":ns,"robot_only":layout.as_ref().is_some_and(|l|l.robot_only),"layout_generation":layout.map(|layout| layout.generation),"slots":slots}),
        )
    }
}

#[cfg(test)]
mod tests;
