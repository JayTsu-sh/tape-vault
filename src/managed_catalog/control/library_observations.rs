//! Owner-fenced historical observations, never an authority to issue device I/O.
//! Only semantic changes append events; poll timestamps remain in the cache.
use super::*;
use crate::changer::element::{ElementAddressMap, ElementType};
use crate::managed_catalog::DeviceClaim;
use crate::managed_catalog::drive_ownership::recall::inventory_changer_at;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_RECORD: usize = 90_000;
const MAX_ITEMS: usize = 4096;
pub(crate) const MAX_INVENTORY_OWNER_EPOCH: u64 = 0xFFFF_FFFF_FFFF;
const MAX_MONITOR_RECORD: usize = 16 * 1024;
const INVENTORY_ENTITY: &str = "library-inventory";
const MONITOR_ENTITY: &str = "library-monitor";
const INVENTORY_EVENT: &str = "library.inventory.changed";
const MONITOR_EVENT: &str = "library.monitor.changed";
const LIBRARY_INVENTORY: u8 = 1;
const CHANGER_INVENTORY: u8 = 2;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoragePlacementProof {
    pub(crate) claim: DeviceClaim,
    pub(crate) address: u16,
    pub(crate) generation: Option<[u8; 24]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) robot_map: Option<crate::changer::element::ElementAddressMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) identity: Option<Uuid>,
}

pub(crate) enum ChangerRescanSample {
    Inventory(Value),
    Failed { captured_at: String, error: String },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Volume {
    barcode: String,
    address: u16,
    element_type: u8,
    medium_type: Option<u8>,
    source_address: Option<u16>,
    home_slot: Option<u32>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Drive {
    serial: String,
    address: u16,
    barcode: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotLayout {
    storage_start: u16,
    ie_start: u16,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    library_serial: String,
    owner: u64,
    round: u64,
    observed_at: String,
    volumes: Vec<Volume>,
    drives: Vec<Drive>,
    num_of_slots: u16,
    num_of_ieslots: u16,
    scsi_vendor_id: String,
    scsi_product_id: String,
    scsi_firmware_revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot_layout: Option<SlotLayout>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryRecord {
    version: u8,
    namespace: String,
    owner_epoch: u64,
    observation: Observation,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MonitorRecord {
    version: u8,
    namespace: String,
    library_serial: String,
    owner_epoch: u64,
    interval_seconds: u16,
    last_attempt: String,
    last_success: Option<String>,
    error: Option<String>,
}
pub(super) fn valid_time(value: &str) -> bool {
    value.len() <= 64 && chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

pub(crate) fn inventory_observation_is_fresh(
    observed_at: chrono::DateTime<chrono::FixedOffset>,
) -> bool {
    let age = chrono::Utc::now().signed_duration_since(observed_at);
    age >= chrono::TimeDelta::seconds(-5) && age <= chrono::TimeDelta::seconds(90)
}
fn cache_key(ns: Uuid, serial: &str, kind: &[u8]) -> Vec<u8> {
    let mut key = owner_key(serial);
    key.extend_from_slice(kind);
    key.extend_from_slice(ns.as_bytes());
    key
}
fn inventory_key(ns: Uuid, serial: &str) -> Vec<u8> {
    cache_key(ns, serial, b"/inventory/")
}
fn monitor_key(ns: Uuid, serial: &str) -> Vec<u8> {
    cache_key(ns, serial, b"/monitor/")
}

fn placement_prefix(ns: Uuid, serial: &str) -> Vec<u8> {
    cache_key(ns, serial, b"/storage-placements/")
}

fn placement_stamp(ns: Uuid, serial: &str) -> Vec<u8> {
    cache_key(ns, serial, b"/storage-placement-stamp/")
}

fn element_sample_key(ns: Uuid, serial: &str) -> Vec<u8> {
    cache_key(ns, serial, b"/element-sample/1/")
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ElementSample {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unavailable_storage: BTreeSet<u16>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unavailable_drives: BTreeSet<u16>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    deposit_slots: BTreeSet<u16>,
    observed_at: String,
    map: crate::changer::element::ElementAddressMap,
    drive_media: BTreeMap<u16, Uuid>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    ie_media: BTreeMap<u16, Uuid>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    storage_media: BTreeMap<u16, Uuid>,
}

impl ElementSample {
    fn contains_outside_ie(&self, identity: Uuid, except: Option<u16>) -> bool {
        self.storage_media
            .values()
            .chain(self.drive_media.values())
            .any(|id| *id == identity)
            || self
                .ie_media
                .iter()
                .any(|(address, id)| Some(*address) != except && *id == identity)
    }
}

async fn element_sample_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    observed_at: &str,
) -> Result<Option<ElementSample>> {
    let Some(raw) = tr.get(&element_sample_key(ns, serial), false).await? else {
        return Ok(None);
    };
    let sample: ElementSample = serde_json::from_slice(&raw)
        .map_err(|_| CatalogError::Corrupt("机械布局或驱动器介质证据损坏"))?;
    Ok((sample.observed_at == observed_at).then_some(sample))
}

pub(super) fn invalidate_element_placements(tr: &Transaction, ns: Uuid, serial: &str) {
    tr.clear(&placement_stamp(ns, serial));
    tr.clear(&element_sample_key(ns, serial));
}

fn placement_key(prefix: &[u8], address: u16) -> Vec<u8> {
    [prefix, &address.to_be_bytes()].concat()
}
fn json_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value)
        .expect("typed observation contains only JSON scalars and collections")
}
fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let raw = json_value(value).to_string().into_bytes();
    if raw.len() > MAX_RECORD {
        return Err(CatalogError::Invalid("完整带库观测超过单条FDB记录上限"));
    }
    Ok(raw)
}
fn normalize(value: &mut Observation, serial: &str, owner: u64) -> Result<()> {
    validate_physical_serial(serial)?;
    for (text, limit, required) in [
        (&value.scsi_vendor_id, 8, true),
        (&value.scsi_product_id, 16, true),
        (&value.scsi_firmware_revision, 4, false),
    ] {
        if (required && text.is_empty())
            || text.len() > limit
            || !text.bytes().all(|b| (0x20..=0x7e).contains(&b))
        {
            return Err(CatalogError::Invalid("带库 INQUIRY 描述字段无效"));
        }
    }
    if value.library_serial != serial
        || owner == 0
        || owner > MAX_INVENTORY_OWNER_EPOCH
        || value.round != owner
        || value.owner == 0
        || !valid_time(&value.observed_at)
        || value.volumes.len() > MAX_ITEMS
        || value.drives.len() > MAX_ITEMS
    {
        return Err(CatalogError::Invalid("带库观测身份、时间或条目数无效"));
    }
    let mut barcodes = BTreeSet::new();
    let mut addresses = BTreeSet::new();
    for v in &value.volumes {
        validate_barcode(&v.barcode)?;
        if !barcodes.insert(&v.barcode)
            || !addresses.insert(v.address)
            || !(1..=4).contains(&v.element_type)
            || v.home_slot.is_some_and(|n| n == 0 || v.element_type != 2)
        {
            return Err(CatalogError::Invalid(
                "带库观测条码、地址重复或元素类型无效",
            ));
        }
    }
    let mut serials = BTreeSet::new();
    let mut addresses = BTreeSet::new();
    for d in &value.drives {
        if d.serial.is_empty()
            || d.serial.chars().any(char::is_control)
            || d.serial.len() > 255
            || d.serial.contains('/')
            || d.serial.chars().any(char::is_whitespace)
        {
            return Err(CatalogError::Invalid("驱动器序列号无效"));
        }
        if !serials.insert(&d.serial) || !addresses.insert(d.address) {
            return Err(CatalogError::Invalid("带库观测驱动器身份或地址重复"));
        }
        if let Some(barcode) = &d.barcode {
            validate_barcode(barcode)?;
        }
        let volume = value.volumes.iter().find(|v| v.address == d.address);
        match (volume, d.barcode.as_deref()) {
            (None, None) => {}
            (Some(v), Some(barcode)) if v.element_type == 4 && v.barcode == barcode => {}
            _ => return Err(CatalogError::Invalid("驱动器装载状态与完整库存观测不一致")),
        }
    }
    if let Some(layout) = &value.slot_layout {
        let (storage, ie) = (
            u32::from(layout.storage_start)
                ..u32::from(layout.storage_start) + u32::from(value.num_of_slots),
            u32::from(layout.ie_start)
                ..u32::from(layout.ie_start) + u32::from(value.num_of_ieslots),
        );
        if storage.end > u32::from(u16::MAX) + 1
            || ie.end > u32::from(u16::MAX) + 1
            || !storage.is_empty()
                && !ie.is_empty()
                && storage.start < ie.end
                && ie.start < storage.end
            || usize::from(value.num_of_slots)
                + usize::from(value.num_of_ieslots)
                + value.drives.len()
                > crate::logical_library::MAX_RESOURCES
            || value.drives.iter().any(|drive| {
                let address = u32::from(drive.address);
                storage.contains(&address) || ie.contains(&address)
            })
            || value.volumes.iter().any(|medium| {
                let address = u32::from(medium.address);
                (medium.element_type == 2) != storage.contains(&address)
                    || (medium.element_type == 3) != ie.contains(&address)
            })
        {
            return Err(CatalogError::Invalid("带库槽位布局与库存元素不符"));
        }
    }
    value.volumes.sort_by_key(|v| v.address);
    value.drives.sort_by_key(|d| d.address);
    Ok(())
}
fn fields(value: &Value, names: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|v| v.len() == names.len() && v.keys().all(|k| names.contains(&k.as_str())))
}
fn number(value: &Value, max: u64) -> bool {
    value.as_u64().is_some_and(|n| n <= max)
}
fn optional_number(value: &Value, max: u64) -> bool {
    value.is_null() || number(value, max)
}
fn input(serial: &str, owner: u64, value: &Value) -> Result<Observation> {
    // Validate scalar shape and limits before cloning any input subtree.
    let volumes = value["volumes"]
        .as_array()
        .ok_or(CatalogError::Invalid("库存volumes必须是数组"))?;
    let drives = value["drives"]
        .as_array()
        .ok_or(CatalogError::Invalid("库存drives必须是数组"))?;
    let mut names = vec![
        "library_serial",
        "owner",
        "round",
        "observed_at",
        "volumes",
        "drives",
        "num_of_slots",
        "num_of_ieslots",
        "scsi_vendor_id",
        "scsi_product_id",
        "scsi_firmware_revision",
    ];
    if let Some(layout) = value.get("slot_layout") {
        if !fields(layout, &["storage_start", "ie_start"])
            || !number(&layout["storage_start"], u16::MAX.into())
            || !number(&layout["ie_start"], u16::MAX.into())
        {
            return Err(CatalogError::Invalid("带库库存槽位布局无效"));
        }
        names.push("slot_layout");
    }
    let move_map = if let Some(map) = value.get("move_map") {
        if !fields(
            map,
            &[
                "transport_start",
                "transport_count",
                "storage_start",
                "storage_count",
                "ie_start",
                "ie_count",
                "dt_start",
                "dt_count",
            ],
        ) || !map
            .as_object()
            .expect("validated map")
            .values()
            .all(|v| number(v, u16::MAX.into()))
            || value.get("slot_layout").is_none()
            || map["storage_start"] != value["slot_layout"]["storage_start"]
            || map["ie_start"] != value["slot_layout"]["ie_start"]
            || map["storage_count"] != value["num_of_slots"]
            || map["ie_count"] != value["num_of_ieslots"]
        {
            return Err(CatalogError::Invalid("带库库存搬带布局无效"));
        }
        let map: ElementAddressMap = serde_json::from_value(map.clone())
            .map_err(|_| CatalogError::Invalid("带库库存搬带布局无效"))?;
        map.validate_ranges().map_err(CatalogError::Invalid)?;
        if map.resource_count() > crate::logical_library::MAX_RESOURCES {
            return Err(CatalogError::Invalid("机械手库存资源总数超过上限"));
        }
        for (field, kind) in [
            ("unavailable_storage", ElementType::Storage),
            ("unavailable_drives", ElementType::DataTransfer),
            ("deposit_slots", ElementType::ImportExport),
        ] {
            if let Some(addresses) = value.get(field) {
                if !addresses.as_array().is_some_and(|items| {
                    items.iter().all(|v| {
                        v.as_u64()
                            .and_then(|n| u16::try_from(n).ok())
                            .is_some_and(|address| map.contains(kind, address))
                    })
                }) {
                    return Err(CatalogError::Invalid("库存槽位能力清单无效"));
                }
                names.push(field);
            }
        }
        names.push("move_map");
        Some(map)
    } else {
        None
    };
    if !fields(value, &names)
        || !number(&value["num_of_slots"], u16::MAX.into())
        || !number(&value["num_of_ieslots"], u16::MAX.into())
        || [
            ("scsi_vendor_id", 8),
            ("scsi_product_id", 16),
            ("scsi_firmware_revision", 4),
        ]
        .iter()
        .any(|(key, limit)| value[*key].as_str().is_none_or(|s| s.len() > *limit))
        || volumes.len() > MAX_ITEMS
        || drives.len() > MAX_ITEMS
        || !number(&value["owner"], u64::MAX)
        || !number(&value["round"], u64::MAX)
        || value["library_serial"]
            .as_str()
            .is_none_or(|s| s.len() > 64)
        || value["observed_at"].as_str().is_none_or(|s| s.len() > 64)
        || volumes.iter().any(|v| {
            let mut names = vec![
                "barcode",
                "address",
                "element_type",
                "medium_type",
                "source_address",
                "home_slot",
            ];
            if let Some(identity) = v.get("media_identity") {
                if !identity
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .is_some_and(|id| !id.is_nil())
                {
                    return true;
                }
                names.push("media_identity");
            }
            !fields(v, &names)
                || v["barcode"].as_str().is_none_or(|s| s.len() > 64)
                || !number(&v["address"], u16::MAX.into())
                || !number(&v["element_type"], u8::MAX.into())
                || !optional_number(&v["medium_type"], u8::MAX.into())
                || !optional_number(&v["source_address"], u16::MAX.into())
                || !optional_number(&v["home_slot"], u32::MAX.into())
        })
        || drives.iter().any(|d| {
            !fields(d, &["serial", "address", "barcode"])
                || d["serial"].as_str().is_none_or(|s| s.len() > 255)
                || !number(&d["address"], u16::MAX.into())
                || !(d["barcode"].is_null() || d["barcode"].as_str().is_some_and(|s| s.len() <= 64))
        })
    {
        return Err(CatalogError::Invalid("带库观测字段或大小无效"));
    }
    // Keep the inventory/event encoding readable by existing owners. The
    // sample-only evidence is published in its own key in the same transaction.
    let mut inventory = value.clone();
    for field in [
        "move_map",
        "unavailable_storage",
        "unavailable_drives",
        "deposit_slots",
    ] {
        inventory
            .as_object_mut()
            .expect("validated inventory")
            .remove(field);
    }
    for volume in inventory["volumes"]
        .as_array_mut()
        .expect("validated volumes")
    {
        volume
            .as_object_mut()
            .expect("validated volume")
            .remove("media_identity");
    }
    let mut observation: Observation = serde_json::from_value(inventory)
        .map_err(|_| CatalogError::Invalid("带库观测字段类型无效"))?;
    normalize(&mut observation, serial, owner)?;
    if let Some(map) = move_map
        && (observation
            .drives
            .iter()
            .any(|drive| !map.contains(ElementType::DataTransfer, drive.address))
            || observation.volumes.iter().any(|volume| {
                ElementType::from_u8(volume.element_type)
                    .is_none_or(|kind| !map.contains(kind, volume.address))
            }))
    {
        return Err(CatalogError::Invalid(
            "带库库存元素类型或地址与搬带布局不符",
        ));
    }
    Ok(observation)
}
fn inventory_view(observation: &Observation) -> Value {
    let mut physical = json!({"volumes":observation.volumes,"drives":observation.drives,
        "num_of_slots":observation.num_of_slots,"num_of_ieslots":observation.num_of_ieslots,
        "scsi_vendor_id":observation.scsi_vendor_id,"scsi_product_id":observation.scsi_product_id,
        "scsi_firmware_revision":observation.scsi_firmware_revision});
    if let Some(layout) = &observation.slot_layout {
        physical["slot_layout"] = json_value(layout);
    }
    json!({"num_of_volumes":observation.volumes.len(),"num_of_drives":observation.drives.len(),
        "snapshot_sha256":format!("{:x}",Sha256::digest(physical.to_string()))})
}
fn monitor_view(record: &MonitorRecord) -> Value {
    json!({"error":record.error,"status":if record.error.is_some(){"error"}else{"ok"}})
}
#[cfg(test)]
thread_local! {
    pub(super) static INVENTORY_POINT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

async fn inventory_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<InventoryRecord>> {
    #[cfg(test)]
    INVENTORY_POINT_READS.set(INVENTORY_POINT_READS.get() + 1);
    let raw = tr.get(&inventory_key(ns, serial), false).await?;
    let record = if let Some(raw) = raw {
        if raw.len() > MAX_RECORD {
            return Err(CatalogError::Corrupt("带库观测记录超过上限"));
        }
        let mut r: InventoryRecord =
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("带库观测编码"))?;
        if !matches!(r.version, LIBRARY_INVENTORY | CHANGER_INVENTORY)
            || r.namespace != ns.to_string()
            || r.version == CHANGER_INVENTORY
                && (r.observation.slot_layout.is_none()
                    || u8::try_from(r.observation.owner).is_err())
        {
            return Err(CatalogError::Corrupt("带库观测作用域"));
        }
        normalize(&mut r.observation, serial, r.owner_epoch)
            .map_err(|_| CatalogError::Corrupt("带库观测身份或内容"))?;
        if encode(&r)
            .map_err(|_| CatalogError::Corrupt("带库观测大小"))?
            .as_slice()
            != raw.as_ref()
        {
            return Err(CatalogError::Corrupt("带库观测非规范编码"));
        }
        Some(r)
    } else {
        None
    };
    let before = record.as_ref().map(|r| inventory_view(&r.observation));
    notifications::require_changed_at(
        tr,
        ns,
        serial,
        INVENTORY_ENTITY,
        INVENTORY_EVENT,
        before.as_ref(),
    )
    .await?;
    Ok(record)
}
async fn monitor_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<MonitorRecord>> {
    let raw = tr.get(&monitor_key(ns, serial), false).await?;
    let record = if let Some(raw) = raw {
        if raw.len() > MAX_MONITOR_RECORD {
            return Err(CatalogError::Corrupt("带库巡检记录超过上限"));
        }
        let r: MonitorRecord =
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("带库巡检记录编码"))?;
        if r.version != 1
            || r.namespace != ns.to_string()
            || r.library_serial != serial
            || r.owner_epoch == 0
            || r.owner_epoch > MAX_INVENTORY_OWNER_EPOCH
            || r.interval_seconds != 30
            || !valid_time(&r.last_attempt)
            || (r.error.is_none() && r.last_success.as_deref() != Some(r.last_attempt.as_str()))
            || r.last_success.as_ref().is_some_and(|s| !valid_time(s))
            || r.error.as_ref().is_some_and(|s| s.len() > 2048)
            || encode(&r)
                .map_err(|_| CatalogError::Corrupt("带库巡检大小"))?
                .as_slice()
                != raw.as_ref()
        {
            return Err(CatalogError::Corrupt("带库巡检作用域、内容或规范编码"));
        }
        Some(r)
    } else {
        None
    };
    let before = record.as_ref().map(monitor_view);
    notifications::require_changed_at(
        tr,
        ns,
        serial,
        MONITOR_ENTITY,
        MONITOR_EVENT,
        before.as_ref(),
    )
    .await?;
    Ok(record)
}
async fn observation_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<Value>> {
    Ok(inventory_at(tr, ns, serial)
        .await?
        .map(|r| json_value(&r.observation)))
}

pub(super) async fn observations_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<(Option<Value>, Option<Value>)> {
    let inventory = observation_at(tr, ns, serial).await?;
    let monitor = inventory_monitor_at(tr, ns, serial).await?;
    Ok((inventory, monitor))
}

pub(in crate::managed_catalog) async fn inventory_monitor_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<Value>> {
    Ok(monitor_at(tr, ns, serial)
        .await?
        .map(|record| json_value(&record)))
}

pub(in crate::managed_catalog) fn inventory_monitor_failed(
    monitor: &Value,
    epoch: u64,
    observed_at: chrono::DateTime<chrono::FixedOffset>,
) -> bool {
    monitor["owner_epoch"].as_u64() == Some(epoch)
        && !monitor["error"].is_null()
        && monitor["last_attempt"]
            .as_str()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .is_some_and(|attempt| attempt >= observed_at)
}

pub(super) async fn rescan_result_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
    captured_at: &str,
    error: Option<&str>,
) -> Result<Value> {
    if !valid_time(captured_at) || error.is_some_and(|s| s.len() > 2048) {
        return Err(CatalogError::Invalid("rescan采样时间或诊断长度无效"));
    }
    let monitor = monitor_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Corrupt("rescan巡检回执尚未发布"))?;
    if monitor.owner_epoch != owner
        || monitor.last_attempt != captured_at
        || monitor.error.as_deref() != error
    {
        return Err(CatalogError::Corrupt("rescan巡检事实与原采样不符"));
    }
    if let Some(error) = error {
        return Ok(json!({"captured_at":captured_at,"error":error}));
    }
    let inventory = inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Corrupt("rescan完整库存尚未发布"))?;
    if inventory.owner_epoch != owner || inventory.observation.observed_at != captured_at {
        return Err(CatalogError::Corrupt("rescan库存事实与原采样不符"));
    }
    Ok(rescan_receipt(&inventory.observation))
}

fn rescan_receipt(observation: &Observation) -> Value {
    let mut result = inventory_view(observation);
    result["captured_at"] = json!(observation.observed_at);
    result["node"] = json!(observation.owner);
    result["round"] = json!(observation.round);
    result
}

pub(super) async fn commit_changer_rescan_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    sample: &ChangerRescanSample,
) -> Result<Value> {
    match sample {
        ChangerRescanSample::Inventory(value) => {
            commit_changer_inventory_at(tr, ns, serial, claim, value).await
        }
        ChangerRescanSample::Failed { captured_at, error } => {
            validate_monitor(claim.round, captured_at, Some(error))?;
            record_monitor_at(tr, ns, serial, claim.round, captured_at, Some(error)).await?;
            Ok(json!({"captured_at":captured_at,"error":error}))
        }
    }
}

pub(super) async fn commit_changer_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    value: &Value,
) -> Result<Value> {
    commit_changer_observation(tr, ns, serial, claim, value, InventoryElements::Unrecorded).await
}

pub(super) async fn commit_changer_inventory_with_elements_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    value: &Value,
    placements: Option<&BTreeMap<u16, [u8; 24]>>,
) -> Result<Value> {
    validate_element_placements(serial, claim, value, placements)?;
    commit_changer_observation(
        tr,
        ns,
        serial,
        claim,
        value,
        InventoryElements::Captured(placements),
    )
    .await
}

#[derive(Clone, Copy)]
enum InventoryElements<'a> {
    Unrecorded,
    Captured(Option<&'a BTreeMap<u16, [u8; 24]>>),
}

async fn commit_changer_observation(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    value: &Value,
    elements: InventoryElements<'_>,
) -> Result<Value> {
    let observation = changer_inventory(serial, claim, value)?;
    record_inventory(
        tr,
        serial,
        ns,
        claim.round,
        value,
        CHANGER_INVENTORY,
        elements,
    )
    .await?;
    record_monitor_at(tr, ns, serial, claim.round, &observation.observed_at, None).await?;
    Ok(rescan_receipt(&observation))
}

fn changer_inventory(serial: &str, claim: DeviceClaim, value: &Value) -> Result<Observation> {
    let observation = input(serial, claim.round, value)?;
    if observation.owner != u64::from(claim.node) || observation.slot_layout.is_none() {
        return Err(CatalogError::Invalid("机械手库存身份或布局不完整"));
    }
    Ok(observation)
}

pub(super) fn validate_element_placements(
    serial: &str,
    claim: DeviceClaim,
    value: &Value,
    placements: Option<&BTreeMap<u16, [u8; 24]>>,
) -> Result<()> {
    let observation = changer_inventory(serial, claim, value)?;
    if let Some(placements) = placements {
        let ie_start = u32::from(
            observation
                .slot_layout
                .as_ref()
                .expect("validated layout")
                .ie_start,
        );
        let ie_range = ie_start..ie_start + u32::from(observation.num_of_ieslots);
        let observed: BTreeSet<_> = observation
            .volumes
            .iter()
            .filter(|volume| {
                matches!(volume.element_type, 2 | 4) && matches!(volume.medium_type, Some(1 | 4))
            })
            .map(|volume| volume.address)
            .collect();
        if placements
            .keys()
            .any(|address| !observed.contains(address) && !ie_range.contains(&u32::from(*address)))
        {
            return Err(CatalogError::Invalid("元素凭证与本次库存不符"));
        }
    }
    Ok(())
}

fn element_sample(value: &Value, observed_at: &str) -> Option<ElementSample> {
    let map = value.get("move_map")?;
    let media = |kind: u8| {
        value["volumes"]
            .as_array()
            .expect("validated volumes")
            .iter()
            .filter(|volume| volume["element_type"] == json!(kind))
            .filter_map(|volume| {
                let identity = volume["media_identity"].as_str()?.parse().ok()?;
                let address = u16::try_from(volume["address"].as_u64()?).ok()?;
                Some((address, identity))
            })
            .collect()
    };
    Some(ElementSample {
        deposit_slots: value
            .get("deposit_slots")
            .map(|v| serde_json::from_value(v.clone()).expect("validated deposit slots"))
            .unwrap_or_default(),
        unavailable_drives: value
            .get("unavailable_drives")
            .map(|v| serde_json::from_value(v.clone()).expect("validated drive addresses"))
            .unwrap_or_default(),
        unavailable_storage: value
            .get("unavailable_storage")
            .map(|v| serde_json::from_value(v.clone()).expect("validated storage addresses"))
            .unwrap_or_default(),
        observed_at: observed_at.to_owned(),
        map: serde_json::from_value(map.clone()).expect("validated map"),
        drive_media: media(4),
        ie_media: media(3),
        storage_media: media(2),
    })
}

async fn same_element_evidence(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    value: &Value,
    observed_at: &str,
    elements: InventoryElements<'_>,
) -> Result<bool> {
    let (expected, placements) = match elements {
        InventoryElements::Unrecorded => (None, None),
        InventoryElements::Captured(placements) => (element_sample(value, observed_at), placements),
    };
    let saved: Option<ElementSample> = tr
        .get(&element_sample_key(ns, serial), false)
        .await?
        .map(|raw| {
            serde_json::from_slice(&raw)
                .map_err(|_| CatalogError::Corrupt("机械布局或驱动器介质证据损坏"))
        })
        .transpose()?;
    if saved != expected {
        return Ok(false);
    }
    let stamp = tr.get(&placement_stamp(ns, serial), false).await?;
    let Some(placements) = placements.filter(|slots| !slots.is_empty()) else {
        // Invalidating a sample removes its stamp; old unstamped rows are not evidence.
        return Ok(stamp.is_none());
    };
    if stamp.as_deref() != Some(observed_at.as_bytes()) {
        return Ok(false);
    }
    let prefix = placement_prefix(ns, serial);
    let saved = read_page(tr, &prefix, None, placements.len(), false).await?;
    Ok(saved.next.is_none()
        && saved
            .items
            .iter()
            .map(|(key, value)| (key.clone(), value.as_slice()))
            .eq(placements.iter().map(|(&address, generation)| {
                (placement_key(&prefix, address), generation.as_slice())
            })))
}

async fn write_element_placements_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    value: &Value,
    placements: Option<&BTreeMap<u16, [u8; 24]>>,
) -> Result<()> {
    let observed_at = value["observed_at"]
        .as_str()
        .expect("validated observation time");
    if let Some(sample) = element_sample(value, observed_at) {
        management::shared_ie::record_pickup_conflicts_at(tr, ns, serial, &sample.ie_media).await?;
        tr.set(
            &element_sample_key(ns, serial),
            &json_value(&sample).to_string().into_bytes(),
        );
    }
    if let Some(placements) = placements.filter(|slots| !slots.is_empty()) {
        let prefix = placement_prefix(ns, serial);
        tr.clear_range(&prefix, &prefix_end(&prefix));
        for (&address, generation) in placements {
            tr.set(&placement_key(&prefix, address), generation);
        }
        tr.set(&placement_stamp(ns, serial), observed_at.as_bytes());
    }
    Ok(())
}

/// Check the full persisted representation without accessing a transaction.
pub(crate) fn validate_changer_inventory(
    serial: &str,
    claim: DeviceClaim,
    value: &Value,
) -> Result<()> {
    let observation = changer_inventory(serial, claim, value)?;
    inventory_record(Uuid::nil(), claim.round, CHANGER_INVENTORY, observation).map(|_| ())
}

fn inventory_record(
    namespace: Uuid,
    owner_epoch: u64,
    version: u8,
    observation: Observation,
) -> Result<(InventoryRecord, Vec<u8>)> {
    let record = InventoryRecord {
        version,
        namespace: namespace.to_string(),
        owner_epoch,
        observation,
    };
    let raw = encode(&record)?;
    Ok((record, raw))
}

pub(super) fn canonical_inventory(serial: &str, owner: u64, value: &Value) -> Result<Value> {
    input(serial, owner, value).map(|observation| json_value(&observation))
}

pub(super) async fn record_inventory_at(
    tr: &Transaction,
    serial: &str,
    ns: Uuid,
    owner: u64,
    value: &Value,
) -> Result<()> {
    record_inventory(
        tr,
        serial,
        ns,
        owner,
        value,
        LIBRARY_INVENTORY,
        InventoryElements::Unrecorded,
    )
    .await
}

async fn record_inventory(
    tr: &Transaction,
    serial: &str,
    ns: Uuid,
    owner: u64,
    value: &Value,
    version: u8,
    elements: InventoryElements<'_>,
) -> Result<()> {
    let observation = input(serial, owner, value)?;
    let (record, raw) = inventory_record(ns, owner, version, observation)?;
    let old = inventory_at(tr, ns, serial).await?;
    // Within one changer grant, a late response must not supersede a newer
    // capture. A retry at the same instant must match all published evidence.
    if version == CHANGER_INVENTORY
        && let Some(previous) = &old
        && previous.version == version
        && previous.owner_epoch == owner
        && previous.observation.owner == record.observation.owner
    {
        let captured = |time: &str| {
            chrono::DateTime::parse_from_rfc3339(time)
                .map_err(|_| CatalogError::Corrupt("机械手库存观测时间无效"))
        };
        let current = captured(&record.observation.observed_at)?;
        let last = captured(&previous.observation.observed_at)?;
        if current == last
            && raw == encode(previous)?
            && same_element_evidence(
                tr,
                ns,
                serial,
                value,
                &record.observation.observed_at,
                elements,
            )
            .await?
        {
            return Ok(());
        }
        if current <= last {
            return Err(CatalogError::Invalid(
                "机械手库存观测版本落后或冲突，须重新盘点",
            ));
        }
    }
    logical_libraries::reconcile_after_acquire(tr, ns, serial, owner, value).await?;
    let before = old.as_ref().map(|r| inventory_view(&r.observation));
    notifications::changed_at(
        tr,
        ns,
        serial,
        INVENTORY_ENTITY,
        INVENTORY_EVENT,
        before.as_ref(),
        inventory_view(&record.observation),
    )
    .await?;
    tr.set(&inventory_key(ns, serial), &raw);
    // Every new inventory invalidates the previous proof set. The specific
    // changer sample can publish new proof in this same transaction.
    invalidate_element_placements(tr, ns, serial);
    if let InventoryElements::Captured(placements) = elements {
        write_element_placements_at(tr, ns, serial, value, placements).await?;
    }
    let mut names = std::collections::BTreeSet::new();
    for observation in [
        old.as_ref().map(|r| json_value(&r.observation)),
        Some(value.clone()),
    ]
    .into_iter()
    .flatten()
    {
        for v in observation["volumes"].as_array().into_iter().flatten() {
            if let Some(name) = v["barcode"].as_str() {
                names.insert(name.to_owned());
            }
        }
    }
    for name in names {
        notifications::tape_changed_at(tr, ns, serial, &name, "inventory_observed").await?;
    }
    Ok(())
}

pub(super) async fn matches_changer_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
) -> Result<bool> {
    Ok(inventory_at(tr, ns, serial).await?.is_some_and(|record| {
        record.version == CHANGER_INVENTORY
            && record.owner_epoch == claim.round
            && record.observation.owner == u64::from(claim.node)
    }))
}

/// Return drive occupancy keyed by serial, and sample time for the current changer claim.
pub(in crate::managed_catalog) async fn changer_inventory_scope_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
) -> Result<
    Option<(
        BTreeMap<String, bool>,
        chrono::DateTime<chrono::FixedOffset>,
    )>,
> {
    let Some(record) = inventory_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if record.version != CHANGER_INVENTORY
        || record.owner_epoch != claim.round
        || record.observation.owner != u64::from(claim.node)
    {
        return Ok(None);
    }
    let observed_at = chrono::DateTime::parse_from_rfc3339(&record.observation.observed_at)
        .map_err(|_| CatalogError::Corrupt("机械手库存观测时间无效"))?;
    let drives = record
        .observation
        .drives
        .into_iter()
        .map(|d| (d.serial, d.barcode.is_some()))
        .collect();
    Ok(Some((drives, observed_at)))
}

pub(super) async fn management_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: Option<u64>,
    drive_ha: bool,
) -> Result<(Option<Value>, Option<bool>)> {
    let inventory = inventory_at(tr, ns, serial).await?;
    let current = match &inventory {
        Some(record) if drive_ha => Some(
            record.version == CHANGER_INVENTORY
                && inventory_changer_at(tr, ns, serial)
                    .await?
                    .is_some_and(|claim| {
                        u64::from(claim.node) == record.observation.owner
                            && claim.round == record.owner_epoch
                    }),
        ),
        Some(record) => {
            Some(record.version == LIBRARY_INVENTORY && Some(record.owner_epoch) == owner)
        }
        None => None,
    };
    Ok((
        inventory.map(|record| json_value(&record.observation)),
        current,
    ))
}

pub(super) async fn management_observations_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
    drive_ha: bool,
) -> Result<(Option<Value>, Option<Value>, Option<bool>)> {
    let (inventory, current) =
        management_inventory_at(tr, ns, serial, Some(owner), drive_ha).await?;
    let monitor = monitor_at(tr, ns, serial).await?.map(|r| json_value(&r));
    Ok((inventory, monitor, current))
}

fn validate_monitor(owner: u64, captured_at: &str, error: Option<&str>) -> Result<()> {
    if owner == 0
        || owner > MAX_INVENTORY_OWNER_EPOCH
        || !valid_time(captured_at)
        || error.is_some_and(|s| s.len() > 2048)
    {
        return Err(CatalogError::Invalid(
            "带库巡检轮次、采样时间或错误长度无效",
        ));
    }
    Ok(())
}

async fn record_monitor_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
    captured_at: &str,
    error: Option<&str>,
) -> Result<()> {
    let old = monitor_at(tr, ns, serial).await?;
    let record = MonitorRecord {
        version: 1,
        namespace: ns.to_string(),
        library_serial: serial.into(),
        owner_epoch: owner,
        interval_seconds: 30,
        last_attempt: captured_at.into(),
        last_success: if error.is_none() {
            Some(captured_at.into())
        } else {
            old.as_ref().and_then(|r| r.last_success.clone())
        },
        error: error.map(str::to_owned),
    };
    let raw = encode(&record)?;
    if raw.len() > MAX_MONITOR_RECORD {
        return Err(CatalogError::Invalid("带库巡检记录超过上限"));
    }
    let before = old.as_ref().map(monitor_view);
    notifications::changed_at(
        tr,
        ns,
        serial,
        MONITOR_ENTITY,
        MONITOR_EVENT,
        before.as_ref(),
        monitor_view(&record),
    )
    .await?;
    tr.set(&monitor_key(ns, serial), &raw);
    Ok(())
}

/// Report only evidence tied to the current owner and this inventory. The
/// stamp proves that a non-empty placement sample exists, never that a
/// particular tape can be moved or that the station is locked.
pub(super) async fn shared_ie_evidence_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Value> {
    let Some((claim, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Ok(json!({"inventory":"unavailable"}));
    };
    let obs = inventory.observation;
    let placements = tr
        .get(&placement_stamp(ns, serial), false)
        .await?
        .as_deref()
        == Some(obs.observed_at.as_bytes());
    let media = element_sample_at(tr, ns, serial, &obs.observed_at).await?;
    Ok(
        json!({"inventory":"current","observed_at":obs.observed_at,"owner":claim.node,"round":claim.round,
        "product":obs.scsi_product_id,"firmware":obs.scsi_firmware_revision,"ie_slots":obs.num_of_ieslots,
        "placement_sample":placements,"storage_media_identities":media.as_ref().map(|m|m.storage_media.len())}),
    )
}

async fn current_changer_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<(DeviceClaim, InventoryRecord)>> {
    let Some((claim, inventory)) = owned_changer_inventory_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    Ok(fresh_inventory(&inventory.observation.observed_at)?.then_some((claim, inventory)))
}

async fn owned_changer_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<(DeviceClaim, InventoryRecord)>> {
    let Some(claim) = inventory_changer_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    let Some(inventory) = inventory_at(tr, ns, serial).await?.filter(|inventory| {
        inventory.version == CHANGER_INVENTORY
            && inventory.owner_epoch == claim.round
            && inventory.observation.owner == u64::from(claim.node)
    }) else {
        return Ok(None);
    };
    Ok(Some((claim, inventory)))
}

fn fresh_inventory(observed_at: &str) -> Result<bool> {
    let at = chrono::DateTime::parse_from_rfc3339(observed_at)
        .map_err(|_| CatalogError::Corrupt("存储槽凭证采样时间无效"))?;
    let age = chrono::Utc::now().signed_duration_since(at);
    Ok((chrono::TimeDelta::seconds(-5)..=chrono::TimeDelta::seconds(90)).contains(&age))
}

pub(super) async fn require_legacy_move_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    plan: &crate::managed_catalog::MovePlan,
    (occupied, empty, kind): (u16, u16, u8),
) -> Result<(DeviceClaim, String)> {
    let Some((claim, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Err(CatalogError::Incomplete);
    };
    let observation = inventory.observation;
    if element_sample_at(tr, ns, serial, &observation.observed_at)
        .await?
        .is_none_or(|sample| sample.map != plan.map)
        || observation
            .volumes
            .iter()
            .any(|row| row.element_type == 1 || row.address == empty)
        || !observation.volumes.iter().any(|row| {
            row.address == occupied
                && row.element_type == kind
                && row.barcode == plan.barcode
                && matches!(row.medium_type, Some(1 | 4))
        })
        || !observation.drives.iter().any(|drive| {
            drive.address == plan.source.address
                && Some(drive.serial.as_str()) == plan.source.drive_serial.as_deref()
        })
    {
        return Err(CatalogError::Invalid("完整库存与旧直出原路径不符"));
    }
    Ok((claim, observation.observed_at))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportPickupInventory {
    pub(super) changer: DeviceClaim,
    pub(super) observed_at: String,
    pub(super) placement: [u8; 24],
    pub(super) medium: Option<ReplacementMedium>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReplacementMedium {
    pub(super) barcode: String,
    pub(super) identity: Uuid,
}

pub(super) async fn export_pickup_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    plan: &crate::managed_catalog::MovePlan,
    original: Uuid,
) -> Result<ExportPickupInventory> {
    let (changer, inventory) = current_changer_inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Invalid("当前执行者缺少完整库存"))?;
    let observation = inventory.observation;
    let address = plan.destination.address;
    let source = plan.source.address;
    let sample = element_sample_at(tr, ns, serial, &observation.observed_at)
        .await?
        .filter(|sample| sample.map == plan.map)
        .ok_or(CatalogError::Invalid("当前库存缺少原地址布局证明"))?;
    if sample.contains_outside_ie(original, None)
        || observation.volumes.iter().any(|row| {
            row.element_type == 1
                || row.address == source
                || (row.address != address && row.barcode == plan.barcode)
        })
    {
        return Err(CatalogError::Invalid("完整库存与原取走结论不符"));
    }
    let placement = placement_generation_at(tr, ns, serial, address, &observation.observed_at)
        .await?
        .ok_or(CatalogError::Invalid("当前库存缺少原 I/E 槽的在位代次"))?;
    let medium = observation
        .volumes
        .iter()
        .find(|row| row.address == address)
        .map(|row| {
            let identity = sample
                .ie_media
                .get(&address)
                .copied()
                .filter(|id| {
                    !id.is_nil() && row.element_type == 3 && matches!(row.medium_type, Some(1 | 4))
                })
                .ok_or(CatalogError::Invalid("当前介质缺少可核对的 I/E 实物身份"))?;
            if sample.contains_outside_ie(identity, Some(address)) {
                return Err(CatalogError::Invalid("当前放入的实物身份在库内重复"));
            }
            Ok::<_, CatalogError>(ReplacementMedium {
                barcode: row.barcode.clone(),
                identity,
            })
        })
        .transpose()?;
    Ok(ExportPickupInventory {
        changer,
        observed_at: observation.observed_at,
        placement,
        medium,
    })
}

pub(super) async fn inbound_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    plan: &crate::managed_catalog::MovePlan,
    identity: Uuid,
    arrived: bool,
) -> Result<(DeviceClaim, String, [u8; 24])> {
    let (claim, inventory) = current_changer_inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let observed = inventory.observation;
    let sample = element_sample_at(tr, ns, serial, &observed.observed_at)
        .await?
        .filter(|s| s.map == plan.map)
        .ok_or(CatalogError::Incomplete)?;
    let source = plan.source.address;
    let home = plan.destination.address;
    let (address, empty, kind, media) = if arrived {
        (home, source, 2, sample.storage_media)
    } else {
        (source, home, 3, sample.ie_media)
    };
    if media.get(&address) != Some(&identity)
        || observed.volumes.iter().any(|row| {
            row.address == empty
                || row.element_type == 1
                || (row.barcode == plan.barcode && row.address != address)
        })
        || !observed.volumes.iter().any(|row| {
            row.address == address
                && row.barcode == plan.barcode
                && row.element_type == kind
                && matches!(row.medium_type, Some(1 | 4))
        })
    {
        return Err(CatalogError::Invalid("入向核对的实物、原位置或目标不符"));
    }
    let placement = placement_generation_at(tr, ns, serial, address, &observed.observed_at)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    Ok((claim, observed.observed_at, placement))
}

pub(super) struct IeInventory {
    pub(super) map: Option<crate::changer::element::ElementAddressMap>,
    pub(super) unavailable_storage: BTreeSet<u16>,
    pub(super) deposit_slots: BTreeSet<u16>,
    pub(super) claim: DeviceClaim,
    pub(super) observed_at: String,
    pub(super) slots: BTreeMap<u16, Option<String>>,
    pub(super) occupied_storage: BTreeSet<u16>,
    pub(super) data_slots: BTreeSet<u16>,
    pub(super) ie_media: BTreeMap<u16, Uuid>,
}

impl IeInventory {
    pub(super) fn storage_blocked(&self, address: u16) -> bool {
        self.occupied_storage.contains(&address) || self.unavailable_storage.contains(&address)
    }
}

pub(super) async fn current_ie_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<IeInventory>> {
    let Some((claim, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    Ok(Some(
        ie_inventory_from(tr, ns, serial, claim, &inventory.observation).await?,
    ))
}

async fn ie_inventory_from(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    observation: &Observation,
) -> Result<IeInventory> {
    let layout = observation
        .slot_layout
        .as_ref()
        .ok_or(CatalogError::Incomplete)?;
    let mut slots = BTreeMap::new();
    for offset in 0..observation.num_of_ieslots {
        let address = layout
            .ie_start
            .checked_add(offset)
            .ok_or(CatalogError::Corrupt("I/E 库存元素地址溢出"))?;
        let barcode = observation
            .volumes
            .iter()
            .find(|volume| volume.element_type == 3 && volume.address == address)
            .map(|volume| volume.barcode.clone());
        slots.insert(address, barcode);
    }
    let sample = element_sample_at(tr, ns, serial, &observation.observed_at).await?;
    Ok(IeInventory {
        map: sample.as_ref().map(|v| v.map.clone()),
        deposit_slots: sample
            .as_ref()
            .map(|v| v.deposit_slots.clone())
            .unwrap_or_default(),
        ie_media: sample
            .as_ref()
            .map(|v| v.ie_media.clone())
            .unwrap_or_default(),
        unavailable_storage: sample.map(|v| v.unavailable_storage).unwrap_or_default(),
        data_slots: observation
            .volumes
            .iter()
            .filter(|row| row.element_type == 3 && matches!(row.medium_type, Some(1 | 4)))
            .map(|row| row.address)
            .collect(),
        claim,
        slots,
        observed_at: observation.observed_at.clone(),
        occupied_storage: observation
            .volumes
            .iter()
            .filter(|volume| volume.element_type == 2)
            .map(|volume| volume.address)
            .collect(),
    })
}

/// One physical library during read-only MOVE or intake resolution.
/// Drop before any inventory or ownership mutation. Freshness is checked
/// for each use, including when a previously future-dated sample becomes valid.
pub(super) struct MoveInventory<'a> {
    tr: &'a Transaction,
    ns: Uuid,
    serial: &'a str,
    owned: tokio::sync::OnceCell<Option<(DeviceClaim, InventoryRecord)>>,
}

impl<'a> MoveInventory<'a> {
    pub(super) fn new(tr: &'a Transaction, ns: Uuid, serial: &'a str) -> Self {
        Self {
            tr,
            ns,
            serial,
            owned: Default::default(),
        }
    }

    pub(super) fn scope(&self) -> (&'a Transaction, Uuid, &'a str) {
        (self.tr, self.ns, self.serial)
    }

    async fn current(&self) -> Result<Option<(DeviceClaim, &Observation)>> {
        let Some((claim, record)) = self
            .owned
            .get_or_try_init(|| owned_changer_inventory_at(self.tr, self.ns, self.serial))
            .await?
        else {
            return Ok(None);
        };
        Ok(fresh_inventory(&record.observation.observed_at)?
            .then_some((*claim, &record.observation)))
    }

    pub(super) async fn ie_inventory(&self) -> Result<Option<IeInventory>> {
        let Some((claim, observation)) = self.current().await? else {
            return Ok(None);
        };
        Ok(Some(
            ie_inventory_from(self.tr, self.ns, self.serial, claim, observation).await?,
        ))
    }

    pub(super) async fn barcode_location(
        &self,
        barcode: &str,
    ) -> Result<Option<Option<(u8, u16)>>> {
        Ok(self.current().await?.map(|(_, observed)| {
            observed
                .volumes
                .iter()
                .find(|volume| volume.barcode == barcode)
                .map(|volume| (volume.element_type, volume.address))
        }))
    }
}

pub(super) async fn current_barcode_location_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<Option<Option<(u8, u16)>>> {
    Ok(current_changer_inventory_at(tr, ns, serial)
        .await?
        .map(|(_, inventory)| {
            inventory
                .observation
                .volumes
                .iter()
                .find(|volume| volume.barcode == barcode)
                .map(|volume| (volume.element_type, volume.address))
        }))
}

pub(super) async fn current_loaded_drive_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<Option<String>> {
    let Some((_, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Err(CatalogError::PoolBusy);
    };
    Ok(inventory
        .observation
        .drives
        .into_iter()
        .find(|drive| drive.barcode.as_deref() == Some(barcode))
        .map(|drive| drive.serial))
}

/// Require the generation of the *current* empty I/E slot, attested by the
/// current changer claim and published with the same complete inventory.
pub(super) async fn current_ie_generation_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    barcode: Option<&str>,
) -> Result<Option<[u8; 24]>> {
    let Some(inventory) = current_ie_inventory_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    ie_generation_from(tr, ns, serial, &inventory, address, barcode).await
}

async fn ie_generation_from(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    inventory: &IeInventory,
    address: u16,
    barcode: Option<&str>,
) -> Result<Option<[u8; 24]>> {
    if inventory.slots.get(&address).map(|value| value.as_deref()) != Some(barcode) {
        return Ok(None);
    }
    placement_generation_at(tr, ns, serial, address, &inventory.observed_at).await
}

// Reuse the conflict-protected inventory only inside this read-only check.
// Check freshness again after the placement read, before trusting identity.
pub(super) async fn current_ie_placement_matches(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    barcode: &str,
    generation: [u8; 24],
    identity: Uuid,
) -> Result<bool> {
    let Some(inventory) = current_ie_inventory_at(tr, ns, serial).await? else {
        return Ok(false);
    };
    Ok(
        ie_generation_from(tr, ns, serial, &inventory, address, Some(barcode)).await?
            == Some(generation)
            && fresh_inventory(&inventory.observed_at)?
            && inventory.ie_media.get(&address) == Some(&identity),
    )
}

pub(super) async fn placement_generation_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    observed_at: &str,
) -> Result<Option<[u8; 24]>> {
    if tr
        .get(&placement_stamp(ns, serial), false)
        .await?
        .as_deref()
        != Some(observed_at.as_bytes())
    {
        return Ok(None);
    }
    tr.get(
        &placement_key(&placement_prefix(ns, serial), address),
        false,
    )
    .await?
    .map(|raw| {
        raw.as_ref()
            .try_into()
            .map_err(|_| CatalogError::Corrupt("元素在位代次无效"))
    })
    .transpose()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::managed_catalog::control) struct DriveMountProof {
    pub(in crate::managed_catalog::control) drive_claim: DeviceClaim,
    pub(in crate::managed_catalog::control) changer_claim: DeviceClaim,
    pub(in crate::managed_catalog::control) address: u16,
    pub(in crate::managed_catalog::control) drive: String,
    pub(in crate::managed_catalog::control) generation:
        crate::scsi::transport::DriveMountGeneration,
    pub(in crate::managed_catalog::control) media_identity: Uuid,
    pub(in crate::managed_catalog::control) map: crate::changer::element::ElementAddressMap,
}

// One read-only resolution in one transaction. Keep only the matching drive,
// never the full library inventory or a proof reusable across attempts.
pub(super) struct DriveObservation<'a> {
    tr: &'a Transaction,
    ns: Uuid,
    serial: &'a str,
    changer_claim: DeviceClaim,
    observed_at: String,
    drive: Option<Drive>,
}

impl<'a> MoveInventory<'a> {
    pub(super) async fn drive_observation(
        &self,
        barcode: &str,
    ) -> Result<Option<DriveObservation<'a>>> {
        let Some((changer_claim, observed)) = self.current().await? else {
            return Ok(None);
        };
        Ok(Some(DriveObservation {
            tr: self.tr,
            ns: self.ns,
            serial: self.serial,
            changer_claim,
            observed_at: observed.observed_at.clone(),
            drive: observed
                .drives
                .iter()
                .find(|drive| drive.barcode.as_deref() == Some(barcode))
                .cloned(),
        }))
    }
}

impl DriveObservation<'_> {
    pub(super) fn drive_serial(&self) -> Option<&str> {
        self.drive.as_ref().map(|drive| drive.serial.as_str())
    }

    // Scope and pool authorization can take time. Recheck the age before
    // reading any mount evidence, just as a second inventory lookup would.
    pub(super) async fn mount_after_authorization(
        self,
    ) -> Result<Option<(DriveMountProof, String)>> {
        if !fresh_inventory(&self.observed_at)? {
            return Ok(None);
        }
        self.mount().await
    }

    async fn mount(self) -> Result<Option<(DriveMountProof, String)>> {
        use crate::managed_catalog::drive_ownership::{current, owner_key};
        let Self {
            tr,
            ns,
            serial,
            changer_claim,
            observed_at,
            drive,
        } = self;
        let Some(sample) = element_sample_at(tr, ns, serial, &observed_at).await? else {
            return Ok(None);
        };
        let Some(drive) = drive else {
            return Ok(None);
        };
        let Some(&media_identity) = sample
            .drive_media
            .get(&drive.address)
            .filter(|id| !id.is_nil())
        else {
            return Ok(None);
        };
        let Some(device) = current(tr, &owner_key(ns, serial, &drive.serial)).await? else {
            return Ok(None);
        };
        let Some(generation) =
            placement_generation_at(tr, ns, serial, drive.address, &observed_at).await?
        else {
            return Ok(None);
        };
        Ok(Some((
            DriveMountProof {
                drive_claim: device.claim,
                changer_claim,
                address: drive.address,
                drive: drive.serial,
                generation: crate::scsi::transport::DriveMountGeneration(generation),
                media_identity,
                map: sample.map,
            },
            observed_at,
        )))
    }
}

// The mount and its owners can stay unchanged while the read session
// is temporarily unavailable. MOVE readiness is checked separately.
pub(super) async fn current_drive_mount_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<Option<(DriveMountProof, String)>> {
    let Some(observation) = MoveInventory::new(tr, ns, serial)
        .drive_observation(barcode)
        .await?
    else {
        return Ok(None);
    };
    observation.mount().await
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum SourceEvidence {
    Missing,
    Changed,
    Current,
}

// A missing sample says nothing about a queued source. A fresh observation
// placing the barcode elsewhere is evidence for the normal stale-path check.
pub(super) async fn waiting_for_source_sample(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    address: u16,
    generation: Option<[u8; 24]>,
    identity: Option<Uuid>,
) -> Result<bool> {
    Ok(
        source_evidence_at(tr, ns, serial, barcode, address, generation, identity).await?
            == SourceEvidence::Missing,
    )
}

pub(super) async fn source_evidence_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    address: u16,
    generation: Option<[u8; 24]>,
    identity: Option<Uuid>,
) -> Result<SourceEvidence> {
    let Some((_, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Ok(SourceEvidence::Missing);
    };
    let observed = inventory.observation;
    let sample = element_sample_at(tr, ns, serial, &observed.observed_at).await?;
    let Some(volume) = observed.volumes.iter().find(|v| v.barcode == barcode) else {
        // No volume row is not proof of departure when the source drive
        // descriptor was unreliable. A positive location elsewhere still wins.
        if observed.drives.iter().any(|d| d.address == address)
            && sample
                .as_ref()
                .is_none_or(|s| s.unavailable_drives.contains(&address))
        {
            return Ok(SourceEvidence::Missing);
        }
        return Ok(SourceEvidence::Changed);
    };
    if volume.address != address {
        return Ok(SourceEvidence::Changed);
    }
    let Some(sample) = sample else {
        return Ok(SourceEvidence::Missing);
    };
    let observed_identity = match volume.element_type {
        2 => sample.storage_media.get(&address),
        3 => sample.ie_media.get(&address),
        4 => sample.drive_media.get(&address),
        _ => return Ok(SourceEvidence::Changed),
    }
    .copied()
    .filter(|id| !id.is_nil());
    let observed_generation =
        placement_generation_at(tr, ns, serial, address, &observed.observed_at).await?;
    Ok(source_evidence(
        generation,
        identity,
        observed_generation,
        observed_identity,
    ))
}

// A known mismatch wins even if a different proof is absent. Use the same
// rule for the published inventory and for the final locked device sample.
pub(super) fn source_evidence_missing(
    generation: Option<[u8; 24]>,
    identity: Option<Uuid>,
    observed_generation: Option<[u8; 24]>,
    observed_identity: Option<Uuid>,
) -> bool {
    source_evidence(generation, identity, observed_generation, observed_identity)
        == SourceEvidence::Missing
}

fn source_evidence(
    generation: Option<[u8; 24]>,
    identity: Option<Uuid>,
    observed_generation: Option<[u8; 24]>,
    observed_identity: Option<Uuid>,
) -> SourceEvidence {
    if identity.zip(observed_identity).is_some_and(|(a, b)| a != b)
        || generation
            .zip(observed_generation)
            .is_some_and(|(a, b)| a != b)
    {
        return SourceEvidence::Changed;
    }
    if (identity.is_some() && observed_identity.is_none())
        || (generation.is_some() && observed_generation.is_none())
    {
        SourceEvidence::Missing
    } else {
        SourceEvidence::Current
    }
}

// Both the authorization location and the stronger motion proof are derived
// from the same conflict-protected inventory in one read-only decision.
pub(super) struct MoveSourceObservation {
    pub(super) placement: Option<(
        StoragePlacementProof,
        Option<crate::changer::element::ElementAddressMap>,
    )>,
    pub(super) storage_address: Option<u16>,
}

impl MoveInventory<'_> {
    pub(super) async fn move_source(
        &self,
        barcode: &str,
        robot_only: bool,
        from_ie: bool,
    ) -> Result<Option<MoveSourceObservation>> {
        let Some((claim, observed)) = self.current().await? else {
            return Ok(None);
        };
        let volume = observed
            .volumes
            .iter()
            .find(|volume| volume.barcode == barcode);
        let placement = move_source_proof(
            self.tr,
            self.ns,
            self.serial,
            robot_only,
            from_ie,
            (claim, observed),
            volume,
        )
        .await?;
        let storage_address =
            if placement.is_none() && !from_ie && fresh_inventory(&observed.observed_at)? {
                volume
                    .filter(|volume| volume.element_type == 2)
                    .map(|volume| volume.address)
            } else {
                None
            };
        Ok(Some(MoveSourceObservation {
            placement,
            storage_address,
        }))
    }
}

#[cfg(test)]
pub(super) async fn current_move_source_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    robot_only: bool,
    from_ie: bool,
) -> Result<Option<MoveSourceObservation>> {
    MoveInventory::new(tr, ns, serial)
        .move_source(barcode, robot_only, from_ie)
        .await
}

async fn move_source_proof(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    robot_only: bool,
    from_ie: bool,
    (claim, observed): (DeviceClaim, &Observation),
    volume: Option<&Volume>,
) -> Result<
    Option<(
        StoragePlacementProof,
        Option<crate::changer::element::ElementAddressMap>,
    )>,
> {
    let Some(volume) = volume.filter(|volume| {
        volume.element_type == if from_ie { 3 } else { 2 }
            && matches!(volume.medium_type, Some(1 | 4))
    }) else {
        return Ok(None);
    };
    let address = volume.address;
    let generation =
        placement_generation_at(tr, ns, serial, address, &observed.observed_at).await?;
    if !robot_only && (generation.is_none() || from_ie) {
        return Ok(None);
    }
    let sample = element_sample_at(tr, ns, serial, &observed.observed_at).await?;
    if robot_only && sample.is_none() {
        return Ok(None);
    }
    let identity = sample.as_ref().and_then(|sample| {
        let media = if from_ie {
            &sample.ie_media
        } else {
            &sample.storage_media
        };
        media.get(&address).copied()
    });
    // Only robot layouts persist geometry in the proof. Controlled home
    // checks still need the same observation's map even when UUID is absent.
    let map = sample.map(|s| s.map);
    Ok(Some((
        StoragePlacementProof {
            claim,
            address,
            generation,
            robot_map: if robot_only { map.clone() } else { None },
            identity,
        },
        map,
    )))
}

impl ManagedCatalog {
    pub(crate) async fn begin_changer_inventory_observation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<Option<Vec<u8>>> {
        let operation = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
                        match crate::managed_catalog::library_registry::require_device_onboard_advance_at(
                            &tr, serial, serial,
                        )
                        .await
                        {
                            Err(CatalogError::OnboardPaused) => return Ok(None),
                            result => result?,
                        }
                        if !routing::drive_mode_at(&tr, serial).await?
                            || inventory_changer_at(&tr, ns, serial).await? != Some(claim)
                        {
                            return Ok(None);
                        }
                        Ok(Some(management::handoff::read_activity::record_at(
                            &tr, ns, serial, serial, claim, operation,
                        )))
                    }
                    .await,
                )
            })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn record_changer_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        value: &Value,
    ) -> Result<()> {
        self.record_changer_inventory_sample(serial, route, claim, value, None)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn record_changer_inventory_sample(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        value: &Value,
        placements: Option<&BTreeMap<u16, [u8; 24]>>,
    ) -> Result<()> {
        self.publish_changer_inventory(serial, route, claim, value, &[], placements, None)
            .await
    }

    pub(crate) async fn publish_changer_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        value: &Value,
        rows: &[crate::changer::element::ElementStatus],
        placements: Option<&BTreeMap<u16, [u8; 24]>>,
        gateway: Option<(Uuid, bool)>,
    ) -> Result<()> {
        validate_element_placements(serial, claim, value, placements)?;
        let discovery = gateway
            .map(|(domain, robot_only)| {
                management::shared_ie::SharedIeLayout::for_discovery(value, robot_only)
                    .map(|layout| (domain, layout))
            })
            .transpose()?;
        let discovery = discovery.as_ref();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await?
                            || inventory_changer_at(&tr, ns, serial).await? != Some(claim)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        crate::managed_catalog::library_registry::require_device_onboard_advance_at(&tr,serial,serial).await?;
                        use crate::managed_catalog::library_registry as registry;
                        let onboarding = registry::pending_onboard_at(&tr,serial).await?.is_some();
                        if onboarding {
                            let raw=tr.get(&registry::library_key(serial),false).await?.ok_or(CatalogError::OwnerFenced)?;
                            let library=registry::decode_library(&raw)?;
                            if !library.device_models.get(serial).is_some_and(|(vendor, product)| {
                                value["scsi_vendor_id"].as_str() == Some(vendor.as_str())
                                    && value["scsi_product_id"].as_str() == Some(product.as_str())
                            }) {
                                return Err(CatalogError::Invalid("首次库存机械手厂商或型号与登记不一致"));
                            }
                            for row in rows.iter().filter(|row| row.element_type==crate::changer::element::ElementType::DataTransfer) {
                                if row.exception || row.disabled {
                                    return Err(CatalogError::Invalid("首次库存存在异常或禁用的驱动器元素"));
                                }
                                let drive=row.drive_serial().ok_or(CatalogError::Invalid("首次库存缺少驱动器身份"))?;
                                if let Some((vendor,product))=row.drive_identifier.as_ref().and_then(|id|id.t10_model())
                                    && !library.device_models.get(drive).is_some_and(|(v,p)|v==vendor && p==product)
                                {
                                    return Err(CatalogError::Invalid("首次库存 DVCID 型号与登记不一致"));
                                }
                            }
                        }
                        // Ownership checks are read-only. Preserve their domain errors.
                        // Once discovery can stage index writes, any error must abort.
                        if let Some((domain, layout)) = discovery {
                            management::shared_ie::discover_at(
                                &tr, ns, serial, value, *domain, layout,
                            )
                            .await
                            .map_err(notifications::atomic_error)?;
                        }
                        if onboarding {
                            management::moves::onboard_homes::record_at(&tr, ns, serial, value, rows)
                                .await
                                .map_err(notifications::atomic_error)?;
                        }
                        record_inventory(&tr, serial, ns, claim.round, value, CHANGER_INVENTORY, InventoryElements::Captured(placements))
                            .await
                            .map_err(notifications::atomic_error)?;
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn current_storage_placement(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        barcode: &str,
    ) -> Result<Option<StoragePlacementProof>> {
        validate_barcode(barcode)?;
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        current_move_source_at(&tr, ns, serial, barcode, false, false)
            .await
            .map(|entry| {
                entry.and_then(|observation| observation.placement.map(|(proof, _)| proof))
            })
    }

    /// Reconcile an expired sample whose original publish result may have been lost.
    pub(crate) async fn changer_inventory_was_recorded(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        value: &Value,
    ) -> Result<bool> {
        let expected = json_value(&changer_inventory(serial, claim, value)?);
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if inventory_changer_at(&tr, ns, serial).await? != Some(claim) {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(inventory_at(&tr, ns, serial).await?.is_some_and(|record| {
            record.version == CHANGER_INVENTORY
                && record.owner_epoch == claim.round
                && json_value(&record.observation) == expected
        }))
    }

    /// Persist one complete observation from a current, externally guarded owner.
    /// Identical physical inventory updates its timestamp without another event.
    pub async fn record_active_library_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        value: &Value,
    ) -> Result<()> {
        input(serial, owner, value)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        record_inventory_at(&tr, serial, ns, owner, value).await
                    }
                    .await,
                )
            })
            .await?
    }
    /// Return a cached observation with its original node, round and timestamp.
    /// A later owner may have taken over; this is never proof of current location.
    pub async fn active_library_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        observation_at(&tr, ns, serial).await
    }
    /// Record a completed monitor attempt. The actual periodic device poller is
    /// separate; an absent error must only be supplied after a successful poll.
    /// Capture the completion timestamp before submitting; retries preserve it.
    pub async fn record_library_monitor(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        captured_at: &str,
        error: Option<&str>,
    ) -> Result<()> {
        validate_monitor(owner, captured_at, error)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        record_monitor_at(&tr, ns, serial, owner, captured_at, error).await
                    }
                    .await,
                )
            })
            .await?
    }
    /// Stored attempt timestamps and outcome only. Callers must assess freshness
    /// and current owner before displaying real-time health.
    pub async fn active_library_monitor(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        Ok(monitor_at(&tr, ns, serial).await?.map(|r| json_value(&r)))
    }
}

#[cfg(test)]
mod tests;
