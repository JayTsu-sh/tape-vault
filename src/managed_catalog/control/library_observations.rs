//! Owner-fenced historical observations, never an authority to issue device I/O.
//! Only semantic changes append events; poll timestamps remain in the cache.
use super::*;
use crate::managed_catalog::DeviceClaim;
use crate::managed_catalog::drive_ownership::recall::inventory_changer_at;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_RECORD: usize = 90_000;
const MAX_ITEMS: usize = 4096;
const MAX_OWNER_EPOCH: u64 = 0xFFFF_FFFF_FFFF;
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
    pub(crate) generation: [u8; 24],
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

pub(super) fn invalidate_storage_placements(tr: &Transaction, ns: Uuid, serial: &str) {
    tr.clear(&placement_stamp(ns, serial));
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
        || owner > MAX_OWNER_EPOCH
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
            !fields(
                v,
                &[
                    "barcode",
                    "address",
                    "element_type",
                    "medium_type",
                    "source_address",
                    "home_slot",
                ],
            ) || v["barcode"].as_str().is_none_or(|s| s.len() > 64)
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
    let mut observation: Observation = serde_json::from_value(value.clone())
        .map_err(|_| CatalogError::Invalid("带库观测字段类型无效"))?;
    normalize(&mut observation, serial, owner)?;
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
async fn inventory_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<InventoryRecord>> {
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
            || r.owner_epoch > MAX_OWNER_EPOCH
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
    let monitor = monitor_at(tr, ns, serial).await?.map(|r| json_value(&r));
    Ok((inventory, monitor))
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
    let observation = changer_inventory(serial, claim, value)?;
    record_inventory(tr, serial, ns, claim.round, value, CHANGER_INVENTORY).await?;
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

pub(super) fn validate_storage_placements(
    serial: &str,
    claim: DeviceClaim,
    value: &Value,
    placements: Option<&BTreeMap<u16, [u8; 24]>>,
) -> Result<()> {
    let observation = changer_inventory(serial, claim, value)?;
    if let Some(placements) = placements {
        let observed: BTreeSet<_> = observation
            .volumes
            .iter()
            .filter(|volume| volume.element_type == 2 && matches!(volume.medium_type, Some(1 | 4)))
            .map(|volume| volume.address)
            .collect();
        if placements.keys().any(|address| !observed.contains(address)) {
            return Err(CatalogError::Invalid("存储槽凭证与本次库存不符"));
        }
    }
    Ok(())
}

pub(super) fn write_storage_placements_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    value: &Value,
    placements: Option<&BTreeMap<u16, [u8; 24]>>,
) {
    if let Some(placements) = placements.filter(|slots| !slots.is_empty()) {
        let prefix = placement_prefix(ns, serial);
        tr.clear_range(&prefix, &prefix_end(&prefix));
        for (&address, generation) in placements {
            tr.set(&placement_key(&prefix, address), generation);
        }
        let observed_at = value["observed_at"]
            .as_str()
            .expect("validated observation time");
        tr.set(&placement_stamp(ns, serial), observed_at.as_bytes());
    }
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
    record_inventory(tr, serial, ns, owner, value, LIBRARY_INVENTORY).await
}

async fn record_inventory(
    tr: &Transaction,
    serial: &str,
    ns: Uuid,
    owner: u64,
    value: &Value,
    version: u8,
) -> Result<()> {
    let observation = input(serial, owner, value)?;
    let record = InventoryRecord {
        version,
        namespace: ns.to_string(),
        owner_epoch: owner,
        observation,
    };
    let raw = encode(&record)?;
    let old = inventory_at(tr, ns, serial).await?;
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
    invalidate_storage_placements(tr, ns, serial);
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
        || owner > MAX_OWNER_EPOCH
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

async fn current_changer_inventory_at(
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
    let at = chrono::DateTime::parse_from_rfc3339(&inventory.observation.observed_at)
        .map_err(|_| CatalogError::Corrupt("存储槽凭证采样时间无效"))?;
    let age = chrono::Utc::now().signed_duration_since(at);
    if age < chrono::TimeDelta::seconds(-5) || age > chrono::TimeDelta::seconds(90) {
        return Ok(None);
    }
    Ok(Some((claim, inventory)))
}

pub(super) struct IeInventory {
    pub(super) claim: DeviceClaim,
    pub(super) observed_at: String,
    pub(super) slots: BTreeMap<u16, Option<String>>,
    pub(super) occupied_storage: BTreeSet<u16>,
}

pub(super) async fn current_ie_inventory_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<IeInventory>> {
    let Some((claim, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    let observation = inventory.observation;
    let layout = observation.slot_layout.ok_or(CatalogError::Incomplete)?;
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
    Ok(Some(IeInventory {
        claim,
        slots,
        observed_at: observation.observed_at,
        occupied_storage: observation
            .volumes
            .iter()
            .filter(|volume| volume.element_type == 2)
            .map(|volume| volume.address)
            .collect(),
    }))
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

pub(super) async fn current_storage_placement_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<Option<StoragePlacementProof>> {
    let Some((claim, inventory)) = current_changer_inventory_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    let observed = &inventory.observation;
    if tr
        .get(&placement_stamp(ns, serial), false)
        .await?
        .as_deref()
        != Some(observed.observed_at.as_bytes())
    {
        return Ok(None);
    }
    let Some(volume) = observed.volumes.iter().find(|volume| {
        volume.barcode == barcode
            && volume.element_type == 2
            && matches!(volume.medium_type, Some(1 | 4))
    }) else {
        return Ok(None);
    };
    let address = volume.address;
    let Some(raw) = tr
        .get(
            &placement_key(&placement_prefix(ns, serial), address),
            false,
        )
        .await?
    else {
        return Ok(None);
    };
    let generation = raw
        .as_ref()
        .try_into()
        .map_err(|_| CatalogError::Corrupt("存储槽在位代次无效"))?;
    Ok(Some(StoragePlacementProof {
        claim,
        address,
        generation,
    }))
}

impl ManagedCatalog {
    pub(crate) async fn can_observe_changer_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        Ok(routing::drive_mode_at(&tr, serial).await?
            && inventory_changer_at(&tr, ns, serial).await? == Some(claim))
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

    pub(crate) async fn record_changer_inventory_sample(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        value: &Value,
        placements: Option<&BTreeMap<u16, [u8; 24]>>,
    ) -> Result<()> {
        validate_storage_placements(serial, claim, value, placements)?;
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
                        record_inventory(&tr, serial, ns, claim.round, value, CHANGER_INVENTORY)
                            .await?;
                        write_storage_placements_at(&tr, ns, serial, value, placements);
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
        current_storage_placement_at(&tr, ns, serial, barcode).await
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
