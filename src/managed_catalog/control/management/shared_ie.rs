//! FDB journal for physical I/E reservations and their original export.

use super::*;
use crate::changer::commands::MediumChanger;
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use crate::managed_catalog::{MoveLocationKind, MovePlan};
use crate::scsi::transport::ScsiTransport;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};

mod layout;
pub(crate) use layout::SharedIeLayoutIntent;

const MAX_RECORD_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog) struct SharedIeSlot {
    pub(in crate::managed_catalog) station: String,
    pub(in crate::managed_catalog) libraries: BTreeSet<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog) struct SharedIeLayout {
    pub(in crate::managed_catalog) generation: Uuid,
    pub(in crate::managed_catalog) slots: BTreeMap<u16, SharedIeSlot>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog) struct SharedExport {
    pub(in crate::managed_catalog) namespace: Uuid,
    pub(in crate::managed_catalog) operation: Uuid,
    pub(in crate::managed_catalog) principal: Uuid,
    pub(in crate::managed_catalog) logical_library: Uuid,
    pub(in crate::managed_catalog) layout: Uuid,
    pub(in crate::managed_catalog) plan: MovePlan,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::managed_catalog) enum SharedExportPhase {
    Reserved,
    Moving { command: Uuid },
    AwaitingPickup { command: Uuid },
    Cancelled,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExportRecord {
    binding: SharedExport,
    station_continuity: [u8; 24],
    source_placement: [u8; 24],
    phase: SharedExportPhase,
}

pub(in crate::managed_catalog) struct SharedIeObservation<'a> {
    device: &'a dyn ScsiTransport,
    inventory_revision: [u8; 24],
    map: ElementAddressMap,
    address: u16,
    continuity: [u8; 24],
    source_address: u16,
    source_placement: Option<[u8; 24]>,
    elements: Vec<ElementStatus>,
}

impl<'a> SharedIeObservation<'a> {
    pub(in crate::managed_catalog) fn capture(
        device: &'a dyn ScsiTransport,
        address: u16,
        source_address: u16,
    ) -> crate::error::Result<Self> {
        let unproven = || crate::error::TapeError::Refused {
            reason: "共享 I/E 站缺少连续性证明".into(),
        };
        let before = device.ie_station_continuity(address).ok_or_else(unproven)?;
        let inventory_revision = device.changer_inventory_revision().ok_or_else(unproven)?;
        let source_placement = device.storage_placement(source_address);
        let mut changer = MediumChanger::new(device);
        let map = changer.load_address_map()?.clone();
        let elements = changer.read_all_status()?;
        let observation = Self {
            device,
            inventory_revision,
            map,
            address,
            continuity: before,
            source_address,
            source_placement,
            elements,
        };
        if !observation.is_current() {
            return Err(unproven());
        }
        Ok(observation)
    }

    fn is_current(&self) -> bool {
        self.device.changer_inventory_revision() == Some(self.inventory_revision)
            && self.device.ie_station_continuity(self.address) == Some(self.continuity)
            && self.device.storage_placement(self.source_address) == self.source_placement
            && self.device.changer_inventory_revision() == Some(self.inventory_revision)
    }

    fn confirms(&self, export: &SharedExport, arrived: bool) -> bool {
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
}

impl SharedIeLayout {
    fn valid(&self) -> bool {
        !self.generation.is_nil()
            && !self.slots.is_empty()
            && self.slots.len() <= 256
            && self.slots.values().all(|slot| {
                !slot.station.is_empty()
                    && slot.station.len() <= 64
                    && slot
                        .station
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    && !slot.libraries.is_empty()
                    && slot.libraries.iter().all(|library| !library.is_nil())
            })
    }
}

impl SharedExport {
    fn validate(&self) -> Result<()> {
        self.plan.validate()?;
        if [
            self.namespace,
            self.operation,
            self.principal,
            self.logical_library,
            self.layout,
        ]
        .iter()
        .any(Uuid::is_nil)
            || self.plan.source.kind != MoveLocationKind::Storage
            || self.plan.destination.kind != MoveLocationKind::ImportExport
            || self.plan.home_address != Some(self.plan.source.address)
        {
            return Err(CatalogError::Invalid("共享出库原操作或位置无效"));
        }
        Ok(())
    }
}

fn physical_key(serial: &str, kind: u8, suffix: &[u8]) -> Vec<u8> {
    let mut key = [PREFIX, b"shared-ie/1/"].concat();
    append_component(&mut key, serial.as_bytes());
    key.push(kind);
    key.extend_from_slice(suffix);
    key
}

async fn read<T: DeserializeOwned + Serialize>(tr: &Transaction, key: &[u8]) -> Result<Option<T>> {
    let Some(raw) = tr.get(key, false).await? else {
        return Ok(None);
    };
    let corrupt = || CatalogError::Corrupt("共享 I/E 记录编码无效");
    if raw.len() > MAX_RECORD_BYTES {
        return Err(corrupt());
    }
    let value = serde_json::from_slice(&raw).map_err(|_| corrupt())?;
    if serde_json::to_vec(&value).map_err(|_| corrupt())? != raw.as_ref() {
        return Err(corrupt());
    }
    Ok(Some(value))
}

fn write<T: Serialize>(tr: &Transaction, key: &[u8], value: &T) -> Result<()> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| CatalogError::Corrupt("共享 I/E 记录无法编码"))?;
    if bytes.len() > MAX_RECORD_BYTES {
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

#[cfg(test)]
async fn install_layout_at(tr: &Transaction, serial: &str, layout: &SharedIeLayout) -> Result<()> {
    validate_physical_serial(serial)?;
    if !layout.valid() || layout_at(tr, serial).await?.is_some() {
        return Err(CatalogError::Invalid("共享 I/E 布局无效或已存在"));
    }
    write(tr, &physical_key(serial, b'l', &[]), layout)
}

pub(in crate::managed_catalog) async fn require_exclusive_ie_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<()> {
    if layout_at(tr, serial)
        .await?
        .is_some_and(|layout| layout.slots.contains_key(&address))
        || tr
            .get(&physical_key(serial, b's', &address.to_be_bytes()), false)
            .await?
            .is_some()
    {
        return Err(CatalogError::Invalid("共享 I/E 槽须通过原交接操作使用"));
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn configured_ie_at(
    tr: &Transaction,
    serial: &str,
) -> Result<Vec<u16>> {
    Ok(layout_at(tr, serial)
        .await?
        .map_or_else(Vec::new, |layout| layout.slots.into_keys().collect()))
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

pub(super) async fn require_unreserved_barcode_at(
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

async fn require_reservation(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
) -> Result<ExportRecord> {
    let record = find_export(tr, serial, binding)
        .await?
        .ok_or(CatalogError::Invalid("缺少原共享 I/E 操作"))?;
    for key in reservation_keys(serial, binding) {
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
    let source_placement = observed.source_placement.ok_or(CatalogError::Incomplete)?;
    save_export(
        tr,
        serial,
        &ExportRecord {
            binding: binding.clone(),
            station_continuity: observed.continuity,
            source_placement,
            phase: SharedExportPhase::Reserved,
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
        || !layout
            .slots
            .get(&binding.plan.destination.address)
            .is_some_and(|slot| slot.libraries.contains(&binding.logical_library))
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
        || Some(record.source_placement) != observed.source_placement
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
    record.phase = SharedExportPhase::AwaitingPickup { command };
    save_export(tr, serial, &record)
}

pub(in crate::managed_catalog) async fn cancel_export_at(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
    observed: &SharedIeObservation<'_>,
) -> Result<()> {
    if export_phase_at(tr, serial, binding).await? == SharedExportPhase::Cancelled {
        return Ok(());
    }
    let mut record = require_reservation(tr, serial, binding).await?;
    if record.phase != SharedExportPhase::Reserved {
        return Err(CatalogError::PoolBusy);
    }
    require_layout_slot(tr, serial, binding).await?;
    if record.station_continuity != observed.continuity
        || Some(record.source_placement) != observed.source_placement
        || !observed.confirms(binding, false)
    {
        return Err(CatalogError::Incomplete);
    }
    record.phase = SharedExportPhase::Cancelled;
    save_export(tr, serial, &record)?;
    for key in &reservation_keys(serial, binding) {
        tr.clear(key);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn export_phase_at(
    tr: &Transaction,
    serial: &str,
    binding: &SharedExport,
) -> Result<SharedExportPhase> {
    find_export(tr, serial, binding)
        .await?
        .map(|record| record.phase)
        .ok_or(CatalogError::Invalid("缺少原共享 I/E 操作"))
}

fn management_domain_key() -> Vec<u8> {
    [PREFIX, b"shared-ie/domain/1"].concat()
}

async fn require_management_domain(tr: &Transaction, domain: Uuid) -> Result<()> {
    if tr.get(&management_domain_key(), false).await?.as_deref()
        != Some(domain.as_bytes().as_slice())
    {
        return Err(CatalogError::Invalid("共享 I/E 管理域与 FDB 不符"));
    }
    Ok(())
}

impl ManagedCatalog {
    pub(crate) async fn bind_shared_ie_management_domain(&self, domain: Uuid) -> Result<()> {
        if domain.is_nil() {
            return Err(CatalogError::Invalid("共享 I/E 管理域 UUID 无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let key = management_domain_key();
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
        let mut slots = Vec::new();
        if let Some(layout) = &layout {
            for (&address, slot) in &layout.slots {
                let reservation = if let Some(raw) = tr
                    .get(&physical_key(serial, b's', &address.to_be_bytes()), false)
                    .await?
                {
                    let operation = uuid_from(&raw)?;
                    let record = read_export(&tr, serial, operation)
                        .await?
                        .ok_or(CatalogError::Corrupt("共享 I/E 预约缺少原操作"))?;
                    if record.binding.plan.destination.address != address
                        || record.phase == SharedExportPhase::Cancelled
                        || record.binding.layout != layout.generation
                    {
                        return Err(CatalogError::Corrupt("共享 I/E 预约与原操作不符"));
                    }
                    let state = match record.phase {
                        SharedExportPhase::Reserved => "reserved",
                        SharedExportPhase::Moving { .. } => "outcome_unconfirmed",
                        SharedExportPhase::AwaitingPickup { .. } => "awaiting_pickup",
                        SharedExportPhase::Cancelled => unreachable!("checked occupancy"),
                    };
                    Some(
                        json!({"operation":operation,"namespace":record.binding.namespace,
                        "logical_library":record.binding.logical_library,"barcode":record.binding.plan.barcode,
                        "source":record.binding.plan.source.address,"state":state}),
                    )
                } else {
                    None
                };
                slots.push(json!({"address":address,"station":slot.station,
                    "logical_libraries":slot.libraries,"reservation":reservation}));
            }
        }
        Ok(
            json!({"version":1,"management_domain":domain,"library_serial":serial,
            "namespace":ns,"layout_generation":layout.map(|layout| layout.generation),"slots":slots}),
        )
    }
}

#[cfg(test)]
mod tests;
