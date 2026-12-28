//! Logical resource assignments are metadata. This module never operates devices.

use super::*;
use crate::logical_library::{
    ChangeLogicalLibrary, CreateLogicalLibrary, LogicalLibraryResources, MAX_REQUEST_BYTES,
    MAX_RESOURCES, valid_name,
};
use chrono::DateTime;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod reconciliation;
pub(super) use reconciliation::{reconcile_after_acquire, require_acquire_reconciliation};
mod activation;

#[derive(Debug)]
pub(crate) enum Creation {
    Created(Value),
    Replayed(Value),
    Conflict(&'static str),
    InventoryUnavailable,
}

pub(crate) enum Change {
    Applied(Value),
    Conflict(&'static str),
    InventoryUnavailable,
}

fn at(ns: Uuid, serial: &str, kind: u8) -> Vec<u8> {
    let mut key = owner_key(serial);
    key.extend_from_slice(b"/logical-libraries/");
    key.extend_from_slice(ns.as_bytes());
    key.push(kind);
    key
}

fn by_id(mut key: Vec<u8>, id: Uuid) -> Vec<u8> {
    key.extend_from_slice(id.as_bytes());
    key
}

fn by_name(mut key: Vec<u8>, name: &str) -> Vec<u8> {
    append_component(&mut key, name.as_bytes());
    key
}

pub(super) async fn logical_business_enabled_at(tr: &Transaction, serial: &str) -> Result<bool> {
    let route = tr
        .get(&routing::active_key(serial), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let live = routing::verified_live_active_at(tr, serial, &route).await?;
    let active = live.identity;
    match live.mode {
        routing::LOGICAL_ROUTE_VERSION => Ok(true),
        mode if routing::is_drive_route(mode) => {
            if library_registry::has_managed_library_at(tr, serial).await? {
                return Ok(true);
            }
            requests::prefix_has_rows(tr, &at(active.route.namespace, serial, b'E')).await
        }
        _ => Ok(false),
    }
}

pub(super) async fn require_explicit_scope_at(tr: &Transaction, serial: &str) -> Result<()> {
    if logical_business_enabled_at(tr, serial).await? {
        return Err(CatalogError::Invalid(
            "已启用逻辑带库，业务请求须指定逻辑带库 UUID",
        ));
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_business_route_at(
    tr: &Transaction,
    serial: &str,
) -> Result<()> {
    if !logical_business_enabled_at(tr, serial).await? {
        return Err(CatalogError::Invalid("物理带库尚未启用逻辑带库业务"));
    }
    Ok(())
}

pub(super) async fn require_business_scope_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
) -> Result<()> {
    match logical {
        Some(id) => {
            require_business_route_at(tr, serial).await?;
            require_library_at(tr, ns, serial, id).await
        }
        None => require_explicit_scope_at(tr, serial).await,
    }
}

pub(in crate::managed_catalog) async fn require_business_pool_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
) -> Result<()> {
    require_pool_library(tr, ns, pool, serial).await?;
    let logical = pool_library_at(tr, ns, serial, pool).await?;
    require_business_scope_at(tr, ns, serial, logical).await
}

fn drive_key(prefix: &[u8], drive: &str) -> Vec<u8> {
    let mut key = prefix.to_vec();
    key.push(b'd');
    append_component(&mut key, drive.as_bytes());
    key
}

#[cfg(test)]
pub(in crate::managed_catalog) fn test_ie_index(ns: Uuid, serial: &str, address: u16) -> Vec<u8> {
    slot_key(&at(ns, serial, b'r'), b'i', address)
}

fn slot_key(prefix: &[u8], kind: u8, addr: u16) -> Vec<u8> {
    let mut key = prefix.to_vec();
    key.push(kind);
    key.extend_from_slice(&addr.to_be_bytes());
    key
}

fn resource_keys<'a>(
    prefix: &'a [u8],
    resources: &'a LogicalLibraryResources,
) -> impl Iterator<Item = Vec<u8>> + 'a {
    resources
        .drives
        .iter()
        .map(move |drive| drive_key(prefix, drive))
        .chain(
            resources
                .storage_slots
                .iter()
                .map(move |&addr| slot_key(prefix, b's', addr)),
        )
        .chain(
            resources
                .ie_slots
                .iter()
                .map(move |&addr| slot_key(prefix, b'i', addr)),
        )
}

fn decode(id: Uuid, raw: &[u8]) -> Result<CreateLogicalLibrary> {
    let error = || CatalogError::Corrupt("逻辑带库记录编码、身份或资源无效");
    if raw.len() > MAX_REQUEST_BYTES {
        return Err(error());
    }
    let mut record: CreateLogicalLibrary = serde_json::from_slice(raw).map_err(|_| error())?;
    record.normalize_stored().map_err(|_| error())?;
    if record.id != id || serde_json::to_vec(&record).map_err(|_| error())? != raw {
        return Err(error());
    }
    Ok(record)
}

#[cfg(test)]
pub(super) fn seed_logical_definition_fixture(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    mut request: CreateLogicalLibrary,
) {
    request.normalize().unwrap();
    let encoded = serde_json::to_vec(&request).unwrap();
    tr.set(&by_id(at(ns, serial, b'l'), request.id), &encoded);
    tr.set(&by_id(at(ns, serial, b'c'), request.id), &encoded);
    tr.set(
        &by_id(at(ns, serial, b'v'), request.id),
        &1u64.to_be_bytes(),
    );
    tr.set(
        &by_name(at(ns, serial, b'n'), &request.name),
        request.id.as_bytes(),
    );
    for key in resource_keys(&at(ns, serial, b'r'), &request.resources) {
        tr.set(&key, request.id.as_bytes());
    }
}

pub(super) async fn definitions_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Vec<CreateLogicalLibrary>> {
    let prefix = at(ns, serial, b'l');
    let page = read_page(tr, &prefix, None, MAX_RESOURCES, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("逻辑带库数量超过库存容量上限"));
    }
    page.items
        .into_iter()
        .map(|(key, value)| decode(uuid_from(&key[prefix.len()..])?, &value))
        .collect()
}

fn definition(record: &CreateLogicalLibrary, revision: u64) -> Value {
    json!({"version":record.version,"id":record.id,"name":record.name,"revision":revision,
        "resources":record.resources})
}

pub(super) async fn revision_at(tr: &Transaction, ns: Uuid, serial: &str, id: Uuid) -> Result<u64> {
    let raw = tr
        .get(&by_id(at(ns, serial, b'v'), id), false)
        .await?
        .ok_or(CatalogError::Corrupt("逻辑带库缺少修订号"))?;
    if raw.len() != 8 || read_u64(&raw) == 0 {
        return Err(CatalogError::Corrupt("逻辑带库修订号无效"));
    }
    Ok(read_u64(&raw))
}

pub(super) async fn library_exists_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    id: Uuid,
) -> Result<bool> {
    Ok(tr
        .get(&by_id(at(ns, serial, b'l'), id), false)
        .await?
        .is_some())
}

pub(in crate::managed_catalog) async fn require_library_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    id: Uuid,
) -> Result<()> {
    let raw = tr
        .get(&by_id(at(ns, serial, b'l'), id), false)
        .await?
        .ok_or(CatalogError::Invalid("目标逻辑带库不存在"))?;
    decode(id, &raw)?;
    Ok(())
}

pub(super) async fn drive_library_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<Option<(Uuid, u64)>> {
    let Some(raw) = tr
        .get(&drive_key(&at(ns, serial, b'r'), drive), false)
        .await?
    else {
        return Ok(None);
    };
    let library = uuid_from(&raw)?;
    let raw = tr
        .get(&by_id(at(ns, serial, b'l'), library), false)
        .await?
        .ok_or(CatalogError::Corrupt("驱动器索引缺少逻辑带库"))?;
    if !decode(library, &raw)?
        .resources
        .drives
        .iter()
        .any(|owned| owned == drive)
    {
        return Err(CatalogError::Corrupt("驱动器索引与逻辑带库不符"));
    }
    Ok(Some((library, revision_at(tr, ns, serial, library).await?)))
}

pub(super) async fn storage_library_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
) -> Result<Option<(Uuid, u64)>> {
    let Some(raw) = tr
        .get(&slot_key(&at(ns, serial, b'r'), b's', address), false)
        .await?
    else {
        return Ok(None);
    };
    let library = uuid_from(&raw)?;
    let raw = tr
        .get(&by_id(at(ns, serial, b'l'), library), false)
        .await?
        .ok_or(CatalogError::Corrupt("存储槽索引缺少逻辑带库"))?;
    if !decode(library, &raw)?
        .resources
        .storage_slots
        .contains(&address)
    {
        return Err(CatalogError::Corrupt("存储槽索引与逻辑带库不符"));
    }
    Ok(Some((library, revision_at(tr, ns, serial, library).await?)))
}

pub(in crate::managed_catalog) async fn transfer_ie_slots_to_shared(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    addresses: impl Iterator<Item = u16>,
) -> Result<()> {
    let prefix = at(ns, serial, b'r');
    // The shared layout is bounded at 256 addresses. Keep the point reads
    // conflict-protected in one transaction, but fetch them concurrently.
    let rows = futures_util::future::try_join_all(addresses.map(|address| {
        let key = slot_key(&prefix, b'i', address);
        async move {
            let raw = tr.get(&key, false).await?;
            Ok::<_, CatalogError>((address, key, raw))
        }
    }))
    .await?;
    let mut released = BTreeMap::<Uuid, BTreeSet<u16>>::new();
    let mut cleared = Vec::new();
    for (address, key, raw) in rows {
        if let Some(raw) = raw {
            released
                .entry(uuid_from(&raw)?)
                .or_default()
                .insert(address);
            cleared.push(key);
        }
    }
    let changes = futures_util::future::try_join_all(released.into_iter().map(
        |(library, slots)| async move {
            let key = by_id(at(ns, serial, b'l'), library);
            let raw = tr
                .get(&key, false)
                .await?
                .ok_or(CatalogError::Corrupt("共享 I/E 原独占库不存在"))?;
            let mut record = decode(library, &raw)?;
            if slots
                .iter()
                .any(|address| !record.resources.ie_slots.contains(address))
            {
                return Err(CatalogError::Corrupt("共享 I/E 原独占索引不符"));
            }
            record
                .resources
                .ie_slots
                .retain(|address| !slots.contains(address));
            record.normalize_stored().map_err(CatalogError::Invalid)?;
            let revision = revision_at(tr, ns, serial, library)
                .await?
                .checked_add(1)
                .ok_or(CatalogError::Invalid("逻辑带库修订号超限"))?;
            let encoded = serde_json::to_vec(&record).expect("logical library serializes");
            Ok::<_, CatalogError>((key, encoded, library, revision))
        },
    ))
    .await?;
    for key in cleared {
        tr.clear(&key);
    }
    for (key, encoded, library, revision) in changes {
        tr.set(&key, &encoded);
        tr.set(
            &by_id(at(ns, serial, b'v'), library),
            &revision.to_be_bytes(),
        );
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_shared_ie_original_layout(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    observation: &Value,
) -> Result<()> {
    reconciliation::establish_layout(tr, ns, serial, observation).await
}

pub(super) async fn require_pool_scope_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    logical: Option<Uuid>,
) -> Result<()> {
    if logical.is_some() {
        require_pool_library(tr, ns, pool, serial).await?;
    }
    if pool_library_at(tr, ns, serial, pool).await? != logical {
        return Err(CatalogError::Invalid("介质请求的池不属于指定逻辑带库范围"));
    }
    match logical {
        Some(logical) => reconciliation::require_ready(tr, ns, serial, logical).await,
        None => require_explicit_scope_at(tr, serial).await,
    }
}

pub(in crate::managed_catalog) async fn require_pool_inventory_ready_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
) -> Result<()> {
    if let Some(logical) = pool_library_at(tr, ns, serial, pool).await? {
        reconciliation::require_ready(tr, ns, serial, logical).await?;
    }
    Ok(())
}

pub(super) async fn mechanical_resources_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Option<LogicalLibraryResources>> {
    let change = &request.value()["change"];
    // New requests are gated at durable admission. An original, already
    // admitted request may still need observation and settlement before cutover.
    let logical = request.logical_library();
    if let Some(pool) = change["pool"].as_str() {
        let pool = Uuid::parse_str(pool).expect("validated pool");
        require_pool_scope_at(tr, ns, serial, pool, logical).await?;
    } else if let Some(id) = logical {
        reconciliation::require_ready(tr, ns, serial, id).await?;
    }
    let Some(logical) = logical else {
        require_explicit_scope_at(tr, serial).await?;
        return Ok(None);
    };
    let raw = tr
        .get(&by_id(at(ns, serial, b'l'), logical), false)
        .await?
        .ok_or(CatalogError::Invalid("目标逻辑带库不存在"))?;
    revision_at(tr, ns, serial, logical).await?;
    Ok(Some(decode(logical, &raw)?.resources))
}

// Check capacity in the transaction that pins the plan under the
// exclusive library gate. Command intents deliberately invalidate the
// inventory, so subsequent checks use the original plan and gate and
// still verify ownership, reservations, history and logical scope below.
pub(super) async fn require_plan_capacity(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    locations: &[&management::moves::MoveLocation],
    home: Option<u16>,
) -> Result<()> {
    use management::moves::MoveLocationKind;
    let ns = request.namespace();
    let expected = request.logical_library();
    let storage: Vec<_> = locations
        .iter()
        .filter(|l| l.kind == MoveLocationKind::Storage)
        .map(|l| l.address)
        .chain(home)
        .collect();
    management::shared_ie::require_return_capacity(tr, ns, serial, expected, &storage).await
}

pub(super) async fn require_mechanical_locations(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    locations: &[&management::moves::MoveLocation],
    home: Option<u16>,
) -> Result<()> {
    require_plan_capacity(tr, serial, request, locations, home).await?;
    recheck_mechanical_locations(tr, ns, serial, request, locations, home).await
}

pub(super) async fn recheck_mechanical_locations(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    locations: &[&management::moves::MoveLocation],
    home: Option<u16>,
) -> Result<()> {
    mechanical_resources_at(tr, ns, serial, request).await?;
    check_locations_for(tr, ns, serial, request, locations, home, None).await
}

// The physical-library recovery path expects both endpoints to be unclaimed.
// Read their claim keys in the same transaction as the original move guard.
pub(super) async fn recheck_unclaimed_drive_return_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    plan: &management::moves::MovePlan,
) -> Result<()> {
    if request.logical_library().is_some() {
        return Err(CatalogError::Invalid("未划分资源归槽必须使用物理库范围"));
    }
    check_locations_for(
        tr,
        ns,
        serial,
        request,
        &[&plan.source, &plan.destination],
        plan.home_address,
        None,
    )
    .await
}

pub(super) async fn recheck_eviction(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    drive: &management::moves::MoveLocation,
    barcode: &str,
    home: u16,
) -> Result<()> {
    let ns = request.namespace();
    mechanical_resources_at(tr, ns, serial, request).await?;
    check_locations_for(tr, ns, serial, request, &[drive], Some(home), Some(barcode)).await
}

async fn check_locations_for(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    locations: &[&management::moves::MoveLocation],
    home: Option<u16>,
    victim: Option<&str>,
) -> Result<()> {
    use management::moves::MoveLocationKind;
    let expected = request.logical_library();
    let prefix = at(ns, serial, b'r');
    let mut keys = Vec::with_capacity(locations.len() + 1);
    // The original pool reservation belongs to the incoming cartridge only.
    let own = if victim.is_none() {
        selected_pool::original_tape_at(tr, request).await?
    } else {
        None
    };
    let own_pool = own.and_then(|_| {
        request.value()["change"]["pool"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
    });
    let barcode = victim.or_else(|| request.value()["change"]["barcode"].as_str());
    if let Some(home) = home {
        tokio::try_join!(
            management::moves::onboard_homes::require_slot_available(tr, ns, serial, home, barcode),
            management::shared_ie::require_unreserved_storage_at(tr, serial, home),
            management::shared_ie::history::require_home_for_barcode(tr, serial, home, barcode),
            selected_pool::require_home_available(tr, ns, serial, home, own_pool),
        )?;
        keys.push(slot_key(&prefix, b's', home));
    }
    for location in locations {
        if location.kind == MoveLocationKind::ImportExport {
            management::shared_ie::require_exclusive_ie_at(tr, serial, location.address).await?;
        }
        if location.kind == MoveLocationKind::Storage && Some(location.address) != home {
            tokio::try_join!(
                management::moves::onboard_homes::require_slot_available(
                    tr,
                    ns,
                    serial,
                    location.address,
                    barcode
                ),
                management::shared_ie::require_unreserved_storage_at(tr, serial, location.address),
                management::shared_ie::history::require_home_for_barcode(
                    tr,
                    serial,
                    location.address,
                    barcode
                ),
                selected_pool::require_home_available(tr, ns, serial, location.address, own_pool),
            )?;
        }
        keys.push(match location.kind {
            MoveLocationKind::Storage => slot_key(&prefix, b's', location.address),
            MoveLocationKind::ImportExport => slot_key(&prefix, b'i', location.address),
            MoveLocationKind::Drive => {
                let drive = location
                    .drive_serial
                    .as_deref()
                    .ok_or(CatalogError::Corrupt("机械计划缺少驱动器序列号"))?;
                drive_key(&prefix, drive)
            }
        });
    }
    require_resource_claims(tr, keys, expected).await
}

async fn require_resource_claims(
    tr: &Transaction,
    keys: impl IntoIterator<Item = Vec<u8>>,
    expected: Option<Uuid>,
) -> Result<()> {
    for key in keys {
        let claim = tr.get(&key, false).await?;
        if claim.as_deref() != expected.as_ref().map(|id| id.as_bytes().as_slice()) {
            return Err(CatalogError::Invalid(
                "介质位置、驱动器或 home 超出指定逻辑带库范围",
            ));
        }
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_automatic_resource_claims(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    drive: &str,
    storage: Option<u16>,
) -> Result<()> {
    if let Some(storage) = storage {
        management::moves::onboard_homes::require_slot_available(tr, ns, serial, storage, None)
            .await?;
        selected_pool::require_home_available(tr, ns, serial, storage, None).await?;
    }
    let expected = pool_library_at(tr, ns, serial, pool).await?;
    if let Some(id) = expected {
        reconciliation::require_ready(tr, ns, serial, id).await?;
    } else {
        require_explicit_scope_at(tr, serial).await?;
    }
    let prefix = at(ns, serial, b'r');
    let keys = std::iter::once(drive_key(&prefix, drive))
        .chain(storage.map(|address| slot_key(&prefix, b's', address)));
    require_resource_claims(tr, keys, expected).await
}

pub(in crate::managed_catalog) fn pool_binding_key(ns: Uuid, serial: &str, pool: Uuid) -> Vec<u8> {
    by_id(at(ns, serial, b'p'), pool)
}

pub(super) fn pool_create_receipt_key(
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    pool: Uuid,
) -> Vec<u8> {
    // Logical library IDs are nonzero, so nil identifies the physical scope.
    by_id(
        by_id(at(ns, serial, b'P'), logical.unwrap_or(Uuid::nil())),
        pool,
    )
}

pub(in crate::managed_catalog) fn pool_membership_prefix(
    ns: Uuid,
    serial: &str,
    library: Uuid,
) -> Vec<u8> {
    by_id(at(ns, serial, b'm'), library)
}

pub(in crate::managed_catalog) fn pool_membership_key(
    ns: Uuid,
    serial: &str,
    library: Uuid,
    pool: Uuid,
) -> Vec<u8> {
    by_id(pool_membership_prefix(ns, serial, library), pool)
}

pub(in crate::managed_catalog) async fn pool_library_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
) -> Result<Option<Uuid>> {
    let Some(raw) = tr.get(&pool_binding_key(ns, serial, pool), false).await? else {
        return Ok(None);
    };
    let id = uuid_from(&raw)?;
    let indexed = tr
        .get(&pool_membership_key(ns, serial, id, pool), false)
        .await?;
    if id.is_nil() || !indexed.is_some_and(|value| value.is_empty()) {
        return Err(CatalogError::Corrupt("池与逻辑带库的归属索引不一致"));
    }
    Ok(Some(id))
}

pub(in crate::managed_catalog) async fn pool_resources_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
) -> Result<Option<LogicalLibraryResources>> {
    let Some(id) = pool_library_at(tr, ns, serial, pool).await? else {
        require_explicit_scope_at(tr, serial).await?;
        return Ok(None);
    };
    let key = by_id(at(ns, serial, b'l'), id);
    let (ready, raw, revision) = tokio::join!(
        reconciliation::require_ready(tr, ns, serial, id),
        tr.get(&key, false),
        revision_at(tr, ns, serial, id),
    );
    ready?;
    let raw = raw?.ok_or(CatalogError::Corrupt("池引用的逻辑带库缺少配置"))?;
    revision?;
    Ok(Some(decode(id, &raw)?.resources))
}

pub(in crate::managed_catalog) async fn require_business_pool_scope_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    logical: Option<Uuid>,
) -> Result<()> {
    require_business_scope_at(tr, ns, serial, logical).await?;
    if pool_library_at(tr, ns, serial, pool).await? != logical {
        return Err(CatalogError::Invalid("池不属于请求的逻辑带库范围"));
    }
    Ok(())
}

pub(in crate::managed_catalog) fn note_mechanical_observation_stale(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) {
    library_observations::invalidate_element_placements(tr, ns, serial);
    tr.set(
        &at(ns, serial, b't'),
        crate::ltfs::label::ltfs_time_now().as_bytes(),
    );
}

pub(in crate::managed_catalog) async fn inventory_mechanically_stale_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    observed_at: DateTime<chrono::FixedOffset>,
) -> Result<bool> {
    let Some(raw) = tr.get(&at(ns, serial, b't'), false).await? else {
        return Ok(false);
    };
    let changed_at = std::str::from_utf8(&raw)
        .ok()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .ok_or(CatalogError::Corrupt("逻辑带库库存变更时间无效"))?;
    Ok(changed_at >= observed_at)
}

struct Inventory {
    observation: Option<Value>,
    resources: Option<LogicalLibraryResources>,
    status: &'static str,
}

impl Inventory {
    async fn read(tr: &Transaction, ns: Uuid, serial: &str, epoch: u64) -> Result<Self> {
        let (observation, monitor) = library_observations::observations_at(tr, ns, serial).await?;
        let Some(observation) = observation else {
            return Ok(Self {
                observation: None,
                resources: None,
                status: "unavailable",
            });
        };
        let timestamp = observation["observed_at"]
            .as_str()
            .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
            .ok_or(CatalogError::Corrupt("逻辑带库库存观测时间无效"))?;
        let changed_after_observation =
            inventory_mechanically_stale_at(tr, ns, serial, timestamp).await?;
        let fresh = inventory_observation_is_fresh(timestamp);
        let owner_current = if routing::drive_mode_at(tr, serial).await? {
            let claim =
                crate::managed_catalog::drive_ownership::recall::ready_changer_at(tr, ns, serial)
                    .await?;
            if let Some(claim) = claim.filter(|claim| claim.round == epoch) {
                library_observations::matches_changer_inventory_at(tr, ns, serial, claim).await?
            } else {
                false
            }
        } else {
            observation["round"].as_u64() == Some(epoch)
                && management::handoff::allows_owner(tr, ns, serial, epoch).await?
        };
        let recent_failure = monitor.as_ref().is_some_and(|monitor| {
            library_observations::inventory_monitor_failed(monitor, epoch, timestamp)
        });
        let mut resources = None;
        let status = if !fresh || !owner_current || changed_after_observation {
            "stale"
        } else if recent_failure || observation["slot_layout"].is_null() {
            "incomplete"
        } else {
            resources = Some(observed_resources(&observation));
            "current"
        };
        Ok(Self {
            observation: Some(observation),
            resources,
            status,
        })
    }

    fn view(&self, selection: Option<&LogicalLibraryResources>) -> Value {
        let Some(mut observation) = self.observation.clone() else {
            return json!({"status":self.status,"observation":null});
        };
        if let Some(selection) = selection {
            let drives = observation["drives"]
                .as_array_mut()
                .expect("validated drives");
            drives.retain(|drive| selection.drives.iter().any(|id| drive["serial"] == *id));
            let drive_addresses: BTreeSet<_> = drives
                .iter()
                .filter_map(|d| d["address"].as_u64())
                .collect();
            observation["volumes"]
                .as_array_mut()
                .expect("validated volumes")
                .retain(|medium| {
                    let addr = medium["address"].as_u64().expect("validated address");
                    match medium["element_type"].as_u64() {
                        Some(2) => selection.storage_slots.contains(&(addr as u16)),
                        Some(3) => selection.ie_slots.contains(&(addr as u16)),
                        Some(4) => drive_addresses.contains(&addr),
                        _ => false,
                    }
                });
        }
        json!({"status":self.status,"observation":observation})
    }
}

fn observed_resources(observation: &Value) -> LogicalLibraryResources {
    let slots = |start: &str, count: &str| {
        let start = observation["slot_layout"][start]
            .as_u64()
            .expect("validated layout");
        let count = observation[count].as_u64().expect("validated slot count");
        (start..start + count).map(|addr| addr as u16).collect()
    };
    LogicalLibraryResources {
        drives: observation["drives"]
            .as_array()
            .expect("validated drives")
            .iter()
            .map(|drive| {
                drive["serial"]
                    .as_str()
                    .expect("validated drive serial")
                    .to_owned()
            })
            .collect(),
        storage_slots: slots("storage_start", "num_of_slots"),
        ie_slots: slots("ie_start", "num_of_ieslots"),
    }
}

fn preview_tape_location(
    medium: &Value,
    observation: &Value,
    scope: &LogicalLibraryResources,
) -> std::result::Result<u16, &'static str> {
    let address = medium["address"].as_u64().expect("validated address") as u16;
    let home = match medium["element_type"].as_u64() {
        Some(2) => address,
        Some(4) => {
            let in_scope = observation["drives"]
                .as_array()
                .expect("validated drives")
                .iter()
                .any(|drive| {
                    drive["address"] == address
                        && drive["serial"]
                            .as_str()
                            .is_some_and(|serial| scope.drives.iter().any(|id| id == serial))
                });
            if !in_scope {
                return Err("out_of_scope");
            }
            let home = medium["source_address"].as_u64().ok_or("home_unknown")? as u16;
            if !scope.storage_slots.contains(&home) {
                return Err("out_of_scope");
            }
            home
        }
        _ => return Err("not_in_storage"),
    };
    if !scope.storage_slots.contains(&home) {
        return Err("out_of_scope");
    }
    let medium_type = medium["medium_type"].as_u64().map(|value| value as u8);
    if crate::changer::element::cleaning_source(medium_type, medium["barcode"].as_str()).is_some() {
        return Err("cleaning");
    }
    if observation["volumes"]
        .as_array()
        .expect("validated volumes")
        .iter()
        .any(|row| {
            row["barcode"] != medium["barcode"]
                && (row["address"] == home
                    || (row["element_type"] == 4 && row["source_address"] == home))
        })
    {
        return Err("home_occupied");
    }
    Ok(home)
}

fn ensure_subset(
    selected: &LogicalLibraryResources,
    physical: &LogicalLibraryResources,
) -> Result<()> {
    if !selected.belongs_to(physical) {
        return Err(CatalogError::Invalid(
            "请求的逻辑带库资源不属于本物理带库或元素类型不符",
        ));
    }
    Ok(())
}

pub(super) fn validate_pool_selection(tapes: &[String]) -> Result<()> {
    if !(1..=100).contains(&tapes.len()) {
        return Err(CatalogError::Invalid("条码数量须在 1..=100"));
    }
    let mut distinct = BTreeSet::new();
    for tape in tapes {
        validate_barcode(tape)?;
        if !distinct.insert(tape) {
            return Err(CatalogError::Invalid("创建池的条码不可重复"));
        }
    }
    Ok(())
}

pub(super) async fn pool_creation_inventory_status(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
) -> Result<&'static str> {
    Ok(Inventory::read(tr, ns, serial, owner).await?.status)
}

pub(super) async fn pool_selection_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
    logical: Option<Uuid>,
    tapes: &[String],
) -> Result<(Value, Vec<Value>)> {
    require_business_scope_at(tr, ns, serial, logical).await?;
    let inventory = Inventory::read(tr, ns, serial, owner).await?;
    let physical = inventory
        .resources
        .as_ref()
        .ok_or(CatalogError::Incomplete)?;
    let observation = inventory
        .observation
        .as_ref()
        .ok_or(CatalogError::Incomplete)?;
    let logical_resources = if let Some(id) = logical {
        reconciliation::require_ready(tr, ns, serial, id).await?;
        let raw = tr
            .get(&by_id(at(ns, serial, b'l'), id), false)
            .await?
            .ok_or(CatalogError::Corrupt("逻辑带库定义缺失"))?;
        let resources = decode(id, &raw)?.resources;
        ensure_subset(&resources, physical)?;
        Some(resources)
    } else {
        None
    };
    let scope = logical_resources.as_ref().unwrap_or(physical);
    let mut results = Vec::with_capacity(tapes.len());
    let volumes = observation["volumes"]
        .as_array()
        .expect("validated volumes");
    let candidates = tapes
        .iter()
        .map(|barcode| {
            let medium = volumes
                .iter()
                .find(|row| row["barcode"] == barcode.as_str());
            let location = medium
                .ok_or("not_observed")
                .and_then(|row| preview_tape_location(row, observation, scope));
            (barcode, medium, location)
        })
        .collect::<Vec<_>>();
    let homes = candidates
        .iter()
        .filter_map(|(_, _, location)| location.ok())
        .collect::<Vec<_>>();
    let mut claims = native_device::home_claims_in(tr, ns, serial, &homes).await?;
    claims.extend(management::moves::home_claims_in(tr, ns, serial, &homes).await?);
    for (barcode, medium, location) in candidates {
        let status = match location {
            Err(reason) => reason,
            Ok(_)
                if management::moves::onboard_homes::pending_return_at(tr, ns, serial, barcode)
                    .await? =>
            {
                "reserved"
            }
            Ok(_)
                if ManagedCatalog::verified_assignment(tr, serial, barcode)
                    .await?
                    .is_some() =>
            {
                "assigned"
            }
            Ok(home) => {
                let move_home = management::moves::home_at(tr, ns, serial, barcode)
                    .await?
                    .and_then(|plan| plan.home_address);
                let device_home =
                    ManagedCatalog::native_device_home_at(tr, ns, serial, barcode, None).await?;
                if [move_home, device_home]
                    .into_iter()
                    .flatten()
                    .any(|address| address != home)
                    || claims.iter().any(|(address, assigned)| {
                        *address == home && assigned != barcode.as_bytes()
                    })
                {
                    "home_conflict"
                } else if selected_pool::reserved_at(tr, ns, serial, barcode, home).await? {
                    "reserved"
                } else {
                    "eligible"
                }
            }
        };
        results.push(json!({
            "barcode":barcode,"status":status,"home_address":location.ok(),
            "source_address":medium.map(|row| &row["address"]),
        }));
    }
    Ok((observation["observed_at"].clone(), results))
}

pub(super) async fn selection_authority_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    tapes: &[String],
) -> Result<(Uuid, u64)> {
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    if routing::drive_mode_at(tr, serial).await? {
        management::handoff::drive::require_admitting(tr, ns, serial).await?;
        if tapes.is_empty() {
            return Ok((ns, route.initial_owner_epoch));
        }
        let claim =
            crate::managed_catalog::drive_ownership::recall::ready_changer_at(tr, ns, serial)
                .await?
                .ok_or(CatalogError::Incomplete)?;
        return Ok((ns, claim.round));
    }
    let raw = tr
        .get(&owner_key(serial), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if raw.len() != 8 || read_u64(&raw) == 0 {
        return Err(CatalogError::Corrupt("带库 owner 轮次无效"));
    }
    let owner = read_u64(&raw);
    routing::require_runtime_active_owner(tr, serial, route, owner).await?;
    Ok((ns, owner))
}

async fn logical_mutation_epoch(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    library_epoch: Option<u64>,
) -> Result<(Uuid, u64)> {
    if let Some(epoch) = library_epoch {
        let ns = routing::require_runtime_active_owner(tr, serial, route, epoch).await?;
        return Ok((ns, epoch));
    }
    let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
    management::handoff::drive::require_admitting(tr, ns, serial).await?;
    management::moves::require_readable_at(tr, ns, serial).await?;
    let changer = crate::managed_catalog::drive_ownership::recall::ready_changer_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    management::rescan::require_changer_inflight_at(tr, ns, serial, changer).await?;
    Ok((ns, changer.round))
}

impl ManagedCatalog {
    /// Verify a proposed tape list against one read version of the current
    /// owner's inventory. The result neither reserves media nor proves format.
    pub(crate) async fn preview_pool_create(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        logical: Option<Uuid>,
        name: &str,
        file_limit: u64,
        tapes: &[String],
    ) -> Result<Value> {
        validate_pool_name(name)?;
        if file_limit == 0 {
            return Err(CatalogError::Invalid("池文件上限须大于零"));
        }
        validate_pool_selection(tapes)?;
        let tr = self.db.create_trx()?;
        let (ns, owner) = selection_authority_at(&tr, serial, route, tapes).await?;
        let (observed_at, results) =
            pool_selection_at(&tr, ns, serial, owner, logical, tapes).await?;
        let name_available = tr.get(&pool_name_key(ns, name), false).await?.is_none()
            && super::selected_pool::name_available_at(&tr, ns, name).await?;
        let eligible = name_available && results.iter().all(|row| row["status"] == "eligible");
        Ok(json!({
            "version":1,"library_serial":serial,"namespace":ns,"logical_library":logical,
            "status":if eligible {"eligible"} else {"blocked"}, "name":name,"name_available":name_available,
            "file_limit":file_limit,"inventory_observed_at":observed_at,"owner_epoch":owner,
            "tapes":results,
        }))
    }

    #[cfg(test)]
    pub(crate) async fn enable_logical_business_fixture(&self, serial: &str) -> Result<()> {
        let tr = self.db.create_trx()?;
        let key = routing::active_key(serial);
        let raw = tr
            .get(&key, false)
            .await?
            .ok_or(CatalogError::Incomplete)?
            .to_vec();
        tr.set(
            &key,
            &routing::change_live_mode(&raw, routing::LOGICAL_ROUTE_VERSION)?,
        );
        tr.commit().await.expect("提交测试带库的逻辑路由");
        Ok(())
    }

    pub(crate) async fn active_mechanical_resources(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
    ) -> Result<Option<LogicalLibraryResources>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        mechanical_resources_at(&tr, ns, serial, request).await
    }

    pub(crate) async fn active_logical_pool_resources(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        pool: Uuid,
    ) -> Result<Option<LogicalLibraryResources>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_runtime_active_owner(&tr, serial, route, epoch).await?;
        pool_resources_at(&tr, ns, serial, pool).await
    }

    pub(crate) async fn active_pool_business_scopes(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        pools: Vec<PoolRecord>,
    ) -> Result<Vec<(PoolRecord, Option<Uuid>)>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let mut scopes = Vec::with_capacity(pools.len());
        let logical_business = logical_business_enabled_at(&tr, serial).await?;
        let mut verified = BTreeSet::new();
        for pool in pools {
            if super::replicated_pools::parent_at(&tr, ns, pool.id)
                .await?
                .is_some()
            {
                continue;
            }
            if !logical_business {
                scopes.push((pool, None));
                continue;
            }
            let Some(id) = pool_library_at(&tr, ns, serial, pool.id).await? else {
                continue;
            };
            if verified.insert(id) {
                require_library_at(&tr, ns, serial, id).await?;
            }
            scopes.push((pool, Some(id)));
        }
        Ok(scopes)
    }

    pub(crate) async fn require_logical_pool_scope(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        pool: Uuid,
        logical: Option<Uuid>,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        require_business_pool_scope_at(&tr, ns, serial, pool, logical).await?;
        require_pool_library(&tr, ns, pool, serial).await
    }
    pub(crate) async fn create_logical_library(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        library_epoch: Option<u64>,
        mut request: CreateLogicalLibrary,
    ) -> Result<Creation> {
        request.normalize().map_err(CatalogError::Invalid)?;
        let encoded = serde_json::to_vec(&request)
            .map_err(|_| CatalogError::Invalid("逻辑带库请求编码无效"))?;
        if encoded.len() > MAX_REQUEST_BYTES {
            return Err(CatalogError::Invalid("逻辑带库资源清单超过上限"));
        }
        self.db
            .run(|tr, _| {
                let request = &request;
                let encoded = &encoded;
                async move {
                    requests::retry_result(
                        async {
                            let (ns, epoch) =
                                logical_mutation_epoch(&tr, serial, route, library_epoch).await?;
                            let receipt = by_id(at(ns, serial, b'c'), request.id);
                            if let Some(raw) = tr.get(&receipt, false).await? {
                                let original = decode(request.id, &raw)?;
                                return Ok(if original == *request {
                                    Creation::Replayed(definition(&original, 1))
                                } else {
                                    Creation::Conflict("同一逻辑带库 UUID 已绑定不同的原请求")
                                });
                            }
                            if !logical_business_enabled_at(&tr, serial).await? {
                                return Ok(Creation::Conflict(
                                    "物理带库尚未启用逻辑带库，请先离线启用并保留原池",
                                ));
                            }
                            if library_registry::pending_onboard_at(&tr, serial)
                                .await?
                                .is_some()
                            {
                                return Ok(Creation::Conflict("物理带库尚未完成首次在线纳管"));
                            }
                            let primary = by_id(at(ns, serial, b'l'), request.id);
                            if tr.get(&primary, false).await?.is_some() {
                                return Err(CatalogError::Corrupt("逻辑带库存在但缺少原创建回执"));
                            }
                            let name = by_name(at(ns, serial, b'n'), &request.name);
                            if tr.get(&name, false).await?.is_some() {
                                return Ok(Creation::Conflict("本物理带库已使用该逻辑带库名称"));
                            }
                            let inventory = Inventory::read(&tr, ns, serial, epoch).await?;
                            let Some(physical) = inventory.resources.as_ref() else {
                                return Ok(Creation::InventoryUnavailable);
                            };
                            ensure_subset(&request.resources, physical)?;
                            for &slot in &request.resources.ie_slots {
                                management::shared_ie::require_exclusive_ie_at(&tr, serial, slot)
                                    .await?;
                            }
                            require_resources_available(
                                &tr,
                                ns,
                                serial,
                                request.id,
                                &[&request.resources],
                            )
                            .await?;
                            if !resources_reassignable(
                                &tr,
                                ns,
                                serial,
                                &inventory,
                                &request.resources,
                            )
                            .await?
                            {
                                return Ok(Creation::Conflict(
                                    "待划分资源存在不可划入的介质或 home 引用",
                                ));
                            }
                            let resources: Vec<_> =
                                resource_keys(&at(ns, serial, b'r'), &request.resources).collect();
                            for batch in resources.chunks(64) {
                                let reads: Vec<_> =
                                    batch.iter().map(|key| tr.get(key, false)).collect();
                                for read in reads {
                                    if read.await?.is_some() {
                                        return Ok(Creation::Conflict(
                                            "请求的资源已归属其他逻辑带库",
                                        ));
                                    }
                                }
                            }
                            reconciliation::establish_layout(
                                &tr,
                                ns,
                                serial,
                                inventory.observation.as_ref().expect("current inventory"),
                            )
                            .await?;
                            for key in &resources {
                                tr.set(key, request.id.as_bytes());
                            }
                            tr.set(&name, request.id.as_bytes());
                            tr.set(&primary, encoded);
                            tr.set(&receipt, encoded);
                            tr.set(
                                &by_id(at(ns, serial, b'v'), request.id),
                                &1u64.to_be_bytes(),
                            );
                            Ok(Creation::Created(definition(request, 1)))
                        }
                        .await,
                    )
                }
            })
            .await?
    }

    pub(crate) async fn logical_library_view(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        selector: Option<&str>,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let epoch = if routing::drive_mode_at(&tr, serial).await? {
            crate::managed_catalog::drive_ownership::recall::ready_changer_at(&tr, ns, serial)
                .await?
                .map(|claim| claim.round)
                .unwrap_or(0)
        } else {
            let epoch = tr
                .get(&owner_key(serial), false)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if epoch.len() != 8 {
                return Err(CatalogError::Corrupt("活动 owner epoch 长度"));
            }
            read_u64(&epoch)
        };
        let prefix = at(ns, serial, b'l');
        if let Some(selector) = selector {
            let id = if let Ok(id) = Uuid::parse_str(selector) {
                if id.is_nil() || id.to_string() != selector {
                    return Err(CatalogError::Invalid("逻辑带库 UUID 无效"));
                }
                id
            } else {
                if !valid_name(selector) {
                    return Err(CatalogError::Invalid("逻辑带库名称无效"));
                }
                let key = by_name(at(ns, serial, b'n'), selector);
                let Some(raw) = tr.get(&key, false).await? else {
                    return Ok(None);
                };
                uuid_from(&raw)?
            };
            let Some(raw) = tr.get(&by_id(prefix, id), false).await? else {
                if selector == id.to_string() {
                    return Ok(None);
                }
                return Err(CatalogError::Corrupt("逻辑带库名称索引缺少主记录"));
            };
            let record = decode(id, &raw)?;
            if selector != record.name && selector != id.to_string() {
                return Err(CatalogError::Corrupt("逻辑带库名称索引与主记录不符"));
            }
            let inventory = Inventory::read(&tr, ns, serial, epoch).await?;
            let revision = revision_at(&tr, ns, serial, id).await?;
            let reconciliation = reconciliation::conflict_at(&tr, ns, serial, id).await?;
            let mut result = json!({"logical_library":definition(&record, revision),
                "inventory":inventory.view(Some(&record.resources)), "reconciliation":reconciliation});
            let physical = inventory.view(None);
            if let Some(shared) =
                management::shared_ie::logical_ie_status_at(&tr, ns, serial, id, &physical).await?
            {
                result["shared_ie"] = shared;
            }
            return Ok(Some(result));
        }

        let page = read_page(&tr, &prefix, None, MAX_RESOURCES, false).await?;
        if page.next.is_some() {
            return Err(CatalogError::Corrupt("逻辑带库数量超过库存容量上限"));
        }
        let records = page
            .items
            .into_iter()
            .map(|(key, raw)| {
                let id = uuid_from(&key[prefix.len()..])?;
                decode(id, &raw)
            })
            .collect::<Result<Vec<_>>>()?;
        let inventory = Inventory::read(&tr, ns, serial, epoch).await?;
        let resource_prefix = at(ns, serial, b'r');
        let allocated = records
            .iter()
            .flat_map(|r| resource_keys(&resource_prefix, &r.resources))
            .collect::<BTreeSet<_>>();
        let shared = management::shared_ie::configured_ie_at(&tr, serial).await?;
        let available = inventory.resources.clone().map(|mut resources| {
            resources
                .drives
                .retain(|drive| !allocated.contains(&drive_key(&resource_prefix, drive)));
            for (kind, slots) in [
                (b's', &mut resources.storage_slots),
                (b'i', &mut resources.ie_slots),
            ] {
                slots.retain(|&addr| !allocated.contains(&slot_key(&resource_prefix, kind, addr)));
            }
            resources
                .ie_slots
                .retain(|addr| shared.binary_search(addr).is_err());
            resources
        });
        let mut items = Vec::with_capacity(records.len());
        for record in &records {
            let mut item = definition(record, revision_at(&tr, ns, serial, record.id).await?);
            item["reconciliation"] =
                json!(reconciliation::conflict_at(&tr, ns, serial, record.id).await?);
            items.push(item);
        }
        Ok(Some(json!({"items": items,
            "inventory": inventory.view(None), "unallocated_resources": available})))
    }
}

// Storage ownership may change with data media that have no catalog ownership or active claim.
async fn resources_reassignable(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    inventory: &Inventory,
    resources: &LogicalLibraryResources,
) -> Result<bool> {
    let Some(observation) = inventory.observation.as_ref() else {
        return Ok(false);
    };
    let mut allowed = BTreeSet::new();
    let mut barcodes = Vec::new();
    for medium in observation["volumes"]
        .as_array()
        .expect("validated volumes")
    {
        if medium["element_type"] != 2 {
            continue;
        }
        let slot = medium["address"].as_u64().expect("validated address") as u16;
        if !resources.storage_slots.contains(&slot) {
            continue;
        }
        let Some(barcode) = medium["barcode"].as_str().filter(|label| !label.is_empty()) else {
            return Ok(false);
        };
        if !matches!(medium["medium_type"].as_u64(), Some(1 | 4))
            || preview_tape_location(medium, observation, resources).is_err()
            || ManagedCatalog::verified_assignment(tr, serial, barcode)
                .await?
                .is_some()
            || tr
                .get(&native_device::home_key(ns, serial, barcode), false)
                .await?
                .is_some()
            || management::moves::home_at(tr, ns, serial, barcode)
                .await?
                .is_some()
            || selected_pool::reserved_at(tr, ns, serial, barcode, slot).await?
            || !management::shared_ie::history::unclaimed_for_logical_change(tr, serial, barcode)
                .await?
        {
            return Ok(false);
        }
        management::shared_ie::require_unreserved_barcode_at(tr, serial, barcode).await?;
        allowed.insert(slot);
        barcodes.push(barcode.to_owned());
    }
    if !barcodes.is_empty() {
        management::require_selected_tapes_idle(tr, ns, serial, &barcodes).await?;
    }
    let released = management::shared_ie::released_sources_at(tr, ns, serial).await?;
    Ok(
        !inventory.has_occupied_resource(resources, &released, &allowed)
            && !management::shared_ie::history::uses_storage_at(
                tr,
                serial,
                &resources.storage_slots,
            )
            .await?
            && native_device::home_claims_in(tr, ns, serial, &resources.storage_slots)
                .await?
                .is_empty()
            && management::moves::home_claims_in(tr, ns, serial, &resources.storage_slots)
                .await?
                .is_empty(),
    )
}

async fn require_resources_available(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Uuid,
    resources: &[&LogicalLibraryResources],
) -> Result<()> {
    for &slot in resources
        .iter()
        .flat_map(|resource| &resource.storage_slots)
    {
        management::shared_ie::require_unreserved_storage_at(tr, serial, slot).await?;
    }
    if selected_pool::pending_in_scope(tr, ns, serial, logical).await? {
        return Err(CatalogError::PoolBusy);
    }
    management::require_logical_resources_available(tr, ns, serial, logical, resources).await?;
    let overlaps = |drive: &str, home: Option<u16>| {
        resources.iter().any(|part| {
            part.drives.iter().any(|id| id == drive)
                || home.is_some_and(|home| part.storage_slots.contains(&home))
        })
    };
    if let Some(command) = automatic_media::pending_at(tr, ns, serial).await? {
        let plan = &command.plan;
        use automatic_media::AutomaticMediaAction;
        let home = match plan.action {
            AutomaticMediaAction::Load => None,
            AutomaticMediaAction::MoveIn => Some(plan.source),
            AutomaticMediaAction::UnloadMove => Some(plan.destination),
        };
        if overlaps(&plan.drive_serial, home) {
            return Err(CatalogError::PoolBusy);
        }
    }
    reclaim::require_resources_idle_at(tr, ns, serial, |drive, home| overlaps(drive, Some(home)))
        .await
}

impl Inventory {
    fn has_occupied_resource(
        &self,
        removed: &LogicalLibraryResources,
        released: &BTreeSet<(u16, u16, String)>,
        allowed_storage: &BTreeSet<u16>,
    ) -> bool {
        let view = self.view(Some(removed));
        view["observation"]["volumes"]
            .as_array()
            .is_none_or(|volumes| {
                volumes.iter().any(|medium| {
                    medium["element_type"] != 2
                        || !allowed_storage.contains(
                            &(medium["address"].as_u64().expect("validated address") as u16),
                        )
                })
            })
            || self.observation.as_ref().is_some_and(|current| {
                current["volumes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|volume| {
                        if volume["element_type"] == 3
                            && released.iter().any(|(ie, source, label)| {
                                volume["address"] == *ie
                                    && volume["source_address"] == *source
                                    && volume["barcode"] == *label
                            })
                        {
                            return false;
                        }
                        // 磁带已在存储槽时，设备的来源地址只记录上一次移动。
                        volume["element_type"]
                            != crate::changer::element::ElementType::Storage as u8
                            && volume["source_address"]
                                .as_u64()
                                .and_then(|n| u16::try_from(n).ok())
                                .is_some_and(|source| removed.storage_slots.contains(&source))
                    })
            })
    }
}

async fn saved_change_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    operation: Uuid,
) -> Result<Option<Value>> {
    let Some(raw) = tr
        .get(&by_id(at(ns, serial, b'o'), operation), false)
        .await?
    else {
        return Ok(None);
    };
    let result: Value = serde_json::from_slice(&raw)
        .map_err(|_| CatalogError::Corrupt("逻辑带库变更回执编码无效"))?;
    if result["operation"] != operation.to_string()
        || !result["fingerprint"]
            .as_str()
            .is_some_and(|v| v.len() == 64)
        || result["deleted"].as_bool().is_none()
        || !result["logical_library"].is_object()
    {
        return Err(CatalogError::Corrupt("逻辑带库变更回执身份或内容无效"));
    }
    Ok(Some(result))
}

impl ManagedCatalog {
    pub(crate) async fn logical_library_change_receipt(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        id: Uuid,
        operation: Uuid,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        Ok(saved_change_at(&tr, ns, serial, operation)
            .await?
            .filter(|saved| saved["logical_library"]["id"] == id.to_string()))
    }

    pub(crate) async fn change_logical_library(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        library_epoch: Option<u64>,
        id: Uuid,
        request: ChangeLogicalLibrary,
    ) -> Result<Change> {
        let revision = request
            .revision
            .checked_add(1)
            .filter(|_| request.revision != 0)
            .ok_or(CatalogError::Invalid("逻辑带库修订号无效或已耗尽"))?;
        if id.is_nil() || request.version != 1 || request.operation.is_nil() {
            return Err(CatalogError::Invalid("逻辑带库变更版本或身份无效"));
        }
        let replacement = request
            .replacement
            .map(|replacement| {
                let mut desired = CreateLogicalLibrary {
                    version: 1,
                    id,
                    name: replacement.name,
                    resources: replacement.resources,
                };
                desired.normalize().map_err(CatalogError::Invalid)?;
                Ok::<_, CatalogError>(desired)
            })
            .transpose()?;
        let fingerprint = format!(
            "{:x}",
            Sha256::digest(
                json!({"id":id,"revision":request.revision,"replacement":replacement}).to_string()
            )
        );
        self.db.run(|tr, _| {
            let replacement = &replacement;
            let fingerprint = &fingerprint;
            async move { requests::retry_result(async {
                let (ns, epoch) = logical_mutation_epoch(&tr, serial, route, library_epoch).await?;
                if let Some(saved) = saved_change_at(&tr, ns, serial, request.operation).await? {
                    return Ok(if saved["fingerprint"] == *fingerprint {
                        Change::Applied(saved)
                    } else {
                        Change::Conflict("变更操作 UUID 已绑定不同请求")
                    });
                }
                let primary = by_id(at(ns, serial, b'l'), id);
                let Some(raw) = tr.get(&primary, false).await? else {
                    return Ok(Change::Conflict("目标逻辑带库不存在"));
                };
                let old = decode(id, &raw)?;
                if revision_at(&tr, ns, serial, id).await? != request.revision {
                    return Ok(Change::Conflict("逻辑带库修订号已改变"));
                }
                if replacement.is_none() && requests::prefix_has_rows(&tr, &pool_membership_prefix(ns, serial, id)).await? {
                    return Ok(Change::Conflict("逻辑带库仍有 pool，不能删除"));
                }
                if replacement.is_none() && management::shared_ie::history::uses_library_at(&tr, serial, id).await? {
                    return Ok(Change::Conflict("逻辑带库仍有共享 I/E 历史归属，不能删除"));
                }
                let result_record = replacement.as_ref().unwrap_or(&old);
                let deleting = replacement.is_none();
                let resource_change = deleting || result_record.resources != old.resources;
                if resource_change {
                    if library_registry::pending_onboard_at(&tr, serial).await?.is_some() {
                        return Ok(Change::Conflict("物理带库尚未完成首次在线纳管"));
                    }
                    let inventory = Inventory::read(&tr, ns, serial, epoch).await?;
                    let Some(physical) = inventory.resources.as_ref() else { return Ok(Change::InventoryUnavailable) };
                    ensure_subset(&old.resources, physical)?;
                    ensure_subset(&result_record.resources, physical)?;
                    let removed = old.resources.removed_by(replacement.as_ref().map(|r| &r.resources));
                    let added = replacement.as_ref()
                        .map(|next| next.resources.removed_by(Some(&old.resources)))
                        .unwrap_or_default();
                    for &slot in &added.ie_slots {
                        management::shared_ie::require_exclusive_ie_at(&tr, serial, slot).await?;
                    }
                    management::shared_ie::require_return_capacity(&tr,ns,serial,Some(id),&removed.storage_slots).await?;
                    require_resources_available(&tr, ns, serial, id, &[&removed, &added]).await?;
                    if !resources_reassignable(&tr, ns, serial, &inventory, &removed).await? {
                        return Ok(Change::Conflict("待释放资源存在不可释放的介质或 home 引用"));
                    }
                    if !resources_reassignable(&tr, ns, serial, &inventory, &added).await? {
                        return Ok(Change::Conflict("待加入资源存在不可划入的介质或 home 引用"));
                    }
                }

                let old_name = by_name(at(ns, serial, b'n'), &old.name);
                let new_name = by_name(at(ns, serial, b'n'), &result_record.name);
                if tr.get(&old_name, false).await?.as_deref() != Some(id.as_bytes().as_slice()) {
                    return Err(CatalogError::Corrupt("逻辑带库名称索引与主记录不符"));
                }
                if new_name != old_name && tr.get(&new_name, false).await?.is_some() {
                    return Ok(Change::Conflict("本物理带库已使用该逻辑带库名称"));
                }
                let prefix = at(ns, serial, b'r');
                let old_keys: BTreeSet<_> = resource_keys(&prefix, &old.resources).collect();
                let new_keys: BTreeSet<_> = replacement.iter().flat_map(|next| resource_keys(&prefix, &next.resources)).collect();
                for key in old_keys.difference(&new_keys) {
                    if tr.get(key, false).await?.as_deref() != Some(id.as_bytes().as_slice()) {
                        return Err(CatalogError::Corrupt("待释放资源的逻辑带库归属不符"));
                    }
                }
                for key in new_keys.difference(&old_keys) {
                    if tr.get(key, false).await?.is_some() {
                        return Ok(Change::Conflict("请求的资源已归属其他逻辑带库"));
                    }
                }
                let receipt = json!({"operation":request.operation,"deleted":deleting,
                    "logical_library":definition(result_record, revision),"fingerprint":fingerprint});
                let encoded = serde_json::to_vec(result_record).expect("logical library serializes");
                let receipt_bytes = receipt.to_string();
                if encoded.len() > MAX_REQUEST_BYTES || receipt_bytes.len() > MAX_REQUEST_BYTES + 1024 {
                    return Err(CatalogError::Invalid("逻辑带库变更或回执超过大小上限"));
                }
                for key in old_keys.difference(&new_keys) { tr.clear(key); }
                for key in new_keys.difference(&old_keys) { tr.set(key, id.as_bytes()); }
                if deleting || old_name != new_name { tr.clear(&old_name); }
                if deleting { tr.clear(&primary); } else {
                    tr.set(&primary, &encoded);
                    tr.set(&new_name, id.as_bytes());
                }
                tr.set(&by_id(at(ns, serial, b'v'), id), &revision.to_be_bytes());
                tr.set(&by_id(at(ns, serial, b'o'), request.operation), receipt_bytes.as_bytes());
                Ok(Change::Applied(receipt))
            }.await) }
        }).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returned_cartridge_does_not_occupy_its_previous_storage_slot() {
        let removed = LogicalLibraryResources {
            drives: Vec::new(),
            storage_slots: vec![1008],
            ie_slots: Vec::new(),
        };
        let mut inventory = Inventory {
            observation: Some(json!({"drives":[],"volumes":[
                {"barcode":"L00284L8","element_type":2,"address":1004,"source_address":1008}
            ]})),
            resources: None,
            status: "current",
        };
        assert!(!inventory.has_occupied_resource(&removed, &BTreeSet::new(), &BTreeSet::new()));

        let volume = &mut inventory.observation.as_mut().unwrap()["volumes"][0];
        volume["element_type"] = json!(3);
        volume["address"] = json!(102);
        assert!(inventory.has_occupied_resource(&removed, &BTreeSet::new(), &BTreeSet::new()));
        let released = BTreeSet::from([(102, 1008, "L00284L8".to_string())]);
        assert!(!inventory.has_occupied_resource(&removed, &released, &BTreeSet::new()));
        inventory.observation.as_mut().unwrap()["volumes"][0]["element_type"] = json!(4);
        assert!(inventory.has_occupied_resource(&removed, &released, &BTreeSet::new()));

        let volume = &mut inventory.observation.as_mut().unwrap()["volumes"][0];
        volume["element_type"] = json!(2);
        volume["address"] = json!(1008);
        assert!(inventory.has_occupied_resource(&removed, &BTreeSet::new(), &BTreeSet::new()));
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
    async fn unassigned_occupied_storage_can_be_created_added_and_released() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let ns = Uuid::new_v4();
        let serial = format!("LOGICAL-{}", ns);
        let route = catalog
            .init_test_whole_library_route(&serial, ns)
            .await
            .unwrap();
        let owner = route.initial_owner_epoch;
        catalog
            .enable_logical_business_fixture(&serial)
            .await
            .unwrap();
        let mut volumes = Vec::new();
        for n in 1..=5 {
            volumes.push(
                json!({"barcode":format!("T00{n}L8"),"element_type":2,"address":1000+n,
                "source_address":1000+n,"home_slot":n,"medium_type":1}),
            );
        }
        volumes.push(json!({"barcode":"DRVL8","element_type":4,"address":2,"source_address":null,"home_slot":null,"medium_type":1}));
        volumes.push(json!({"barcode":"IEL8","element_type":3,"address":101,"source_address":null,"home_slot":null,"medium_type":1}));
        let observation = json!({"library_serial":serial,"owner":2,"round":owner,
            "observed_at":crate::ltfs::label::ltfs_time_now(),"volumes":volumes,
            "drives":[{"serial":"DRVA","address":1,"barcode":null},{"serial":"DRVB","address":2,"barcode":"DRVL8"}],
            "num_of_slots":6,"num_of_ieslots":1,"slot_layout":{"storage_start":1001,"ie_start":101},
            "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001"});
        catalog
            .record_active_library_inventory(&serial, route, owner, &observation)
            .await
            .unwrap();
        let id = Uuid::new_v4();
        let resources = |slots: Vec<u16>| LogicalLibraryResources {
            drives: vec!["DRVA".into()],
            storage_slots: slots,
            ie_slots: vec![],
        };
        let request = CreateLogicalLibrary {
            version: 1,
            id,
            name: "allowed".into(),
            resources: resources(vec![1001]),
        };
        let created = catalog
            .create_logical_library(&serial, route, Some(owner), request.clone())
            .await
            .unwrap();
        assert!(matches!(created, Creation::Created(_)), "{created:?}");
        assert!(matches!(
            catalog
                .create_logical_library(&serial, route, Some(owner), request)
                .await
                .unwrap(),
            Creation::Replayed(_)
        ));
        let change = |revision, slots| {
            serde_json::from_value::<ChangeLogicalLibrary>(
                json!({"version":1,"operation":Uuid::new_v4(),"revision":revision,
            "replacement":{"name":"allowed","resources":resources(slots)}}),
            )
            .unwrap()
        };
        let result = catalog
            .change_logical_library(&serial, route, Some(owner), id, change(1, vec![1001, 1002]))
            .await
            .unwrap();
        assert!(matches!(result, Change::Applied(_)));
        // The same physical resources cannot be granted to another logical library.
        let conflicting = CreateLogicalLibrary {
            version: 1,
            id: Uuid::new_v4(),
            name: "other".into(),
            resources: LogicalLibraryResources {
                drives: vec![],
                storage_slots: vec![1001],
                ie_slots: vec![],
            },
        };
        assert!(matches!(
            catalog
                .create_logical_library(&serial, route, Some(owner), conflicting)
                .await
                .unwrap(),
            Creation::Conflict(_)
        ));
        // A barcode with a pool assignment or a durable home elsewhere is not unowned.
        let pool = PoolRecord {
            id: Uuid::new_v4(),
            library_serial: serial.clone(),
            name: "test-pool".into(),
            file_limit: 100,
            created_at_millis: management::now(),
            policy: PoolPolicy::default(),
            revision: 1,
        };
        catalog
            .create_admin_pool(&serial, route, owner, Some(id), &pool)
            .await
            .unwrap();
        // Seed the existing assignment and its index, modeling media left by an
        // earlier ownership layout. Active namespaces accept assignments through tasks.
        let tr = catalog.db.create_trx().unwrap();
        tr.set(
            &assignment_key(&serial, "T003L8"),
            &encode_assignment(ns, pool.id, None),
        );
        tr.set(
            &namespace_assignment_key(ns, pool.id, &serial, "T003L8"),
            &encode_namespace_assignment(&serial, "T003L8"),
        );
        let home = json!({"version":1,"namespace":ns,"library":serial,"barcode":"T004L8","pool":null,"volume":null,"home":1006,"epoch":owner,"operation":Uuid::new_v4(),"fingerprint":"0".repeat(64)});
        tr.set(
            &native_device::home_key(ns, &serial, "T004L8"),
            &serde_json::to_vec(&home).unwrap(),
        );
        selected_pool::set_barcode_reservation_fixture(&tr, ns, &serial, "T005L8", true);
        tr.commit().await.unwrap();
        for slot in [1003, 1004, 1005] {
            let result = catalog
                .change_logical_library(
                    &serial,
                    route,
                    Some(owner),
                    id,
                    change(2, vec![1001, 1002, slot]),
                )
                .await
                .unwrap();
            assert!(matches!(result, Change::Conflict(_)), "slot {slot}");
        }
        // Release and reallocate an unassigned occupied slot without changing its tape.
        let removal = change(2, vec![1002]);
        let result = catalog
            .change_logical_library(&serial, route, Some(owner), id, removal.clone())
            .await
            .unwrap();
        assert!(matches!(result, Change::Applied(_)));
        assert!(matches!(
            catalog
                .change_logical_library(&serial, route, Some(owner), id, removal)
                .await
                .unwrap(),
            Change::Applied(_)
        ));
        let other = Uuid::new_v4();
        let request = CreateLogicalLibrary {
            version: 1,
            id: other,
            name: "reallocated".into(),
            resources: LogicalLibraryResources {
                drives: vec![],
                storage_slots: vec![1001],
                ie_slots: vec![],
            },
        };
        assert!(matches!(
            catalog
                .create_logical_library(&serial, route, Some(owner), request)
                .await
                .unwrap(),
            Creation::Created(_)
        ));
        let deletion = ChangeLogicalLibrary {
            version: 1,
            operation: Uuid::new_v4(),
            revision: 1,
            replacement: None,
        };
        assert!(matches!(
            catalog
                .change_logical_library(&serial, route, Some(owner), other, deletion)
                .await
                .unwrap(),
            Change::Applied(_)
        ));

        // A reservation or pool assignment prevents release of a currently assigned slot.
        let tr = catalog.db.create_trx().unwrap();
        selected_pool::set_barcode_reservation_fixture(&tr, ns, &serial, "T002L8", true);
        tr.commit().await.unwrap();
        assert!(matches!(
            catalog
                .change_logical_library(&serial, route, Some(owner), id, change(3, vec![]))
                .await
                .unwrap(),
            Change::Conflict(_)
        ));
        let tr = catalog.db.create_trx().unwrap();
        selected_pool::set_barcode_reservation_fixture(&tr, ns, &serial, "T002L8", false);
        tr.set(
            &assignment_key(&serial, "T002L8"),
            &encode_assignment(ns, pool.id, None),
        );
        tr.set(
            &namespace_assignment_key(ns, pool.id, &serial, "T002L8"),
            &encode_namespace_assignment(&serial, "T002L8"),
        );
        tr.commit().await.unwrap();
        assert!(matches!(
            catalog
                .change_logical_library(&serial, route, Some(owner), id, change(3, vec![]))
                .await
                .unwrap(),
            Change::Conflict(_)
        ));
        for resources in [
            LogicalLibraryResources {
                drives: vec!["DRVB".into()],
                storage_slots: vec![],
                ie_slots: vec![],
            },
            LogicalLibraryResources {
                drives: vec![],
                storage_slots: vec![],
                ie_slots: vec![101],
            },
        ] {
            let request = CreateLogicalLibrary {
                version: 1,
                id: Uuid::new_v4(),
                name: "occupied".into(),
                resources,
            };
            assert!(matches!(
                catalog
                    .create_logical_library(&serial, route, Some(owner), request)
                    .await
                    .unwrap(),
                Creation::Conflict(_)
            ));
        }
        let tr = catalog.db.create_trx().unwrap();
        assert_eq!(revision_at(&tr, ns, &serial, id).await.unwrap(), 3);
        assert!(
            ManagedCatalog::verified_assignment(&tr, &serial, "T001L8")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            ManagedCatalog::verified_assignment(&tr, &serial, "T002L8")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER"]
    async fn shared_ie_transfer_preserves_other_resources_and_all_revisions() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let ns = Uuid::new_v4();
        let serial = format!("LOGICAL-{ns}");
        let prefix = at(ns, &serial, b'r');
        let tr = catalog.db.create_trx().unwrap();
        let mut owners = Vec::new();
        for address in 101..=356 {
            let id = Uuid::new_v4();
            let mut ie_slots = vec![address];
            if address == 101 {
                ie_slots.push(400);
            }
            seed_logical_definition_fixture(
                &tr,
                ns,
                &serial,
                CreateLogicalLibrary {
                    version: 1,
                    id,
                    name: format!("library-{address}"),
                    resources: LogicalLibraryResources {
                        drives: Vec::new(),
                        storage_slots: vec![1000 + address],
                        ie_slots,
                    },
                },
            );
            owners.push(id);
        }
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        // A corrupt reverse index must be rejected before any resource or
        // revision is changed, even when the caller retains this transaction.
        let last = slot_key(&prefix, b'i', 356);
        tr.set(&last, owners[0].as_bytes());
        let error = transfer_ie_slots_to_shared(&tr, ns, &serial, 101..=356)
            .await
            .unwrap_err();
        assert!(matches!(error.domain(), CatalogError::Corrupt(_)));
        let rows = definitions_at(&tr, ns, &serial).await.unwrap();
        assert_eq!(rows.len(), 256);
        assert_eq!(
            rows.iter()
                .map(|row| row.resources.ie_slots.len())
                .sum::<usize>(),
            257
        );
        let first = slot_key(&prefix, b'i', 101);
        assert_eq!(
            tr.get(&first, false).await.unwrap().as_deref(),
            Some(owners[0].as_bytes().as_slice())
        );
        assert_eq!(revision_at(&tr, ns, &serial, owners[0]).await.unwrap(), 1);
        tr.set(&last, owners[255].as_bytes());
        transfer_ie_slots_to_shared(&tr, ns, &serial, 101..=356)
            .await
            .unwrap();
        tr.commit().await.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let rows = definitions_at(&tr, ns, &serial).await.unwrap();
        for row in rows {
            let address = row.resources.storage_slots[0] - 1000;
            assert_eq!(row.id, owners[usize::from(address - 101)]);
            assert_eq!(
                row.resources.ie_slots,
                if address == 101 { vec![400] } else { vec![] }
            );
        }
        let revisions = read_page(&tr, &at(ns, &serial, b'v'), None, 256, false)
            .await
            .unwrap();
        assert_eq!(revisions.items.len(), 256);
        assert!(
            revisions
                .items
                .iter()
                .all(|(_, value)| value == &2u64.to_be_bytes())
        );
        let mut ie_prefix = prefix.clone();
        ie_prefix.push(b'i');
        let remaining = read_page(&tr, &ie_prefix, None, 256, false).await.unwrap();
        assert_eq!(
            remaining.items,
            vec![(slot_key(&prefix, b'i', 400), owners[0].as_bytes().to_vec())]
        );
    }
}
