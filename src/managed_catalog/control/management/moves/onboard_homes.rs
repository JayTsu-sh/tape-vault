//! Homes reserved for cartridges found in drives during the first complete inventory.
use super::*;
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OnboardHome {
    pub(crate) map: ElementAddressMap,
    pub(crate) source: MoveLocation,
    pub(crate) reported_source: Option<u16>,
    pub(crate) address: Option<u16>,
}

impl OnboardHome {
    pub(super) fn matches_plan(&self, plan: &MovePlan) -> bool {
        self.map == plan.map
            && self.source == plan.source
            && plan.destination.kind == MoveLocationKind::Storage
            && Some(plan.destination.address) == self.address
            && plan.home_address == self.address
    }
}

fn root(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = library_prefix(ns, serial, 0xA5);
    key.push(1);
    key
}

fn cartridge_prefix(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = root(ns, serial);
    key.push(b'c');
    key
}

fn cartridge_key(ns: Uuid, serial: &str, barcode: &str) -> Vec<u8> {
    let mut key = cartridge_prefix(ns, serial);
    append_component(&mut key, barcode.as_bytes());
    key
}

fn slot_prefix(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = root(ns, serial);
    key.push(b's');
    key
}

fn slot_key(ns: Uuid, serial: &str, address: u16) -> Vec<u8> {
    let mut key = slot_prefix(ns, serial);
    key.extend_from_slice(&address.to_be_bytes());
    key
}

pub(super) async fn home_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<Option<OnboardHome>> {
    let Some(raw) = tr.get(&cartridge_key(ns, serial, barcode), false).await? else {
        return Ok(None);
    };
    if raw.len() > 1024 {
        return Err(CatalogError::Corrupt("纳管归槽指派记录过大"));
    }
    let home: OnboardHome =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("纳管归槽指派记录损坏"))?;
    home.map.validate_ranges().map_err(CatalogError::Corrupt)?;
    if home.source.kind != MoveLocationKind::Drive
        || !home
            .source
            .drive_serial
            .as_deref()
            .is_some_and(|drive| validate_physical_serial(drive).is_ok())
        || !home
            .map
            .contains(ElementType::DataTransfer, home.source.address)
    {
        return Err(CatalogError::Corrupt(
            "纳管归槽指派与原驱动器、布局或槽位预约不符",
        ));
    }
    if let Some(address) = home.address
        && (!home.map.contains(ElementType::Storage, address)
            || tr
                .get(&slot_key(ns, serial, address), false)
                .await?
                .as_deref()
                != Some(barcode.as_bytes()))
    {
        return Err(CatalogError::Corrupt("纳管归槽指派的槽位预约缺失或冲突"));
    }
    Ok(Some(home))
}

pub(in crate::managed_catalog::control) async fn require_slot_available(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    barcode: Option<&str>,
) -> Result<()> {
    if let Some(owner) = tr.get(&slot_key(ns, serial, address), false).await?
        && Some(owner.as_ref()) != barcode.map(str::as_bytes)
    {
        return Err(CatalogError::HomeConflict);
    }
    Ok(())
}

pub(in crate::managed_catalog::control) async fn pending_return_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<bool> {
    Ok(tr
        .get(&cartridge_key(ns, serial, barcode), false)
        .await?
        .is_some())
}

pub(in crate::managed_catalog::control) async fn require_returned_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<()> {
    if pending_return_at(tr, ns, serial, barcode).await? {
        return Err(CatalogError::Invalid("纳管时已装载的磁带须先归槽"));
    }
    Ok(())
}

pub(in crate::managed_catalog::control) async fn require_library_returned_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<()> {
    if !read_page(tr, &cartridge_prefix(ns, serial), None, 1, false)
        .await?
        .items
        .is_empty()
    {
        return Err(CatalogError::Invalid(
            "首次纳管时已装载的磁带须先归槽，再交还带库",
        ));
    }
    Ok(())
}

pub(super) async fn claims_in(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    addresses: &[u16],
) -> Result<Vec<(u16, Vec<u8>)>> {
    let prefix = slot_prefix(ns, serial);
    let mut claims = Vec::new();
    let mut after = None;
    loop {
        let page = read_page(tr, &prefix, after.as_deref(), 100, false).await?;
        for (key, barcode) in page.items {
            let addr = key[prefix.len()..]
                .try_into()
                .map(u16::from_be_bytes)
                .map_err(|_| CatalogError::Corrupt("纳管归槽预约的目标地址损坏"))?;
            if addresses.contains(&addr) {
                claims.push((addr, barcode.to_vec()));
            }
        }
        after = page.next;
        if after.is_none() {
            return Ok(claims);
        }
    }
}

pub(in crate::managed_catalog::control) async fn record_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    value: &Value,
    rows: &[ElementStatus],
) -> Result<()> {
    let Some(raw_map) = value.get("move_map") else {
        return Ok(());
    };
    let marker = root(ns, serial);
    if rows.is_empty() || tr.get(&marker, false).await?.is_some() {
        return Ok(());
    }
    let map: ElementAddressMap = serde_json::from_value(raw_map.clone())
        .map_err(|_| CatalogError::Corrupt("首次库存缺少有效地址 map"))?;
    let mut counts = BTreeMap::new();
    for barcode in rows
        .iter()
        .filter(|row| row.full)
        .filter_map(|row| row.volume_tag.as_deref())
    {
        *counts.entry(barcode).or_insert(0_usize) += 1;
    }
    let mut drives = Vec::new();
    for row in rows.iter().filter(|row| row.is_data_medium()) {
        let (Some(barcode), Some(drive)) = (row.volume_tag.as_deref(), row.drive_serial()) else {
            continue;
        };
        if row.exception
            || row.disabled
            || counts.get(barcode) != Some(&1)
            || validate_barcode(barcode).is_err()
            || logical_libraries::drive_library_at(tr, ns, serial, drive)
                .await?
                .is_some()
            || ManagedCatalog::verified_assignment(tr, serial, barcode)
                .await?
                .is_some()
            || super::home_at(tr, ns, serial, barcode).await?.is_some()
            || tr
                .get(&native_device::home_key(ns, serial, barcode), false)
                .await?
                .is_some()
            || !shared_ie::history::unclaimed_for_logical_change(tr, serial, barcode).await?
        {
            continue;
        }
        drives.push((row, barcode, drive));
    }
    drives.sort_unstable_by_key(|(row, _, _)| row.address);
    let empty: BTreeSet<_> = rows
        .iter()
        .filter(|row| {
            row.element_type == ElementType::Storage
                && row.confirmed_empty()
                && row.accessible == Some(true)
        })
        .map(|row| row.address)
        .collect();
    let preferred: BTreeSet<_> = drives
        .iter()
        .filter_map(|(row, _, _)| row.source_address)
        .filter(|address| empty.contains(address))
        .collect();
    let candidates: Vec<_> = preferred
        .iter()
        .chain(empty.difference(&preferred))
        .copied()
        .collect();
    let mut available: BTreeSet<_> =
        shared_ie::available_storage_homes(tr, ns, serial, None, &candidates, drives.len())
            .await?
            .into_iter()
            .collect();
    let mut fallback = Vec::new();
    for (row, barcode, drive) in drives {
        if let Some(preferred) = row
            .source_address
            .filter(|address| available.remove(address))
        {
            reserve(tr, ns, serial, &map, row, (barcode, drive), Some(preferred))?;
        } else {
            fallback.push((row, barcode, drive));
        }
    }
    for (row, barcode, drive) in fallback {
        reserve(
            tr,
            ns,
            serial,
            &map,
            row,
            (barcode, drive),
            available.pop_first(),
        )?;
    }
    tr.set(&marker, &[]);
    Ok(())
}

fn reserve(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    map: &ElementAddressMap,
    row: &ElementStatus,
    medium: (&str, &str),
    address: Option<u16>,
) -> Result<()> {
    let (barcode, drive) = medium;
    let home = OnboardHome {
        map: map.clone(),
        source: MoveLocation {
            address: row.address,
            kind: MoveLocationKind::Drive,
            drive_serial: Some(drive.to_owned()),
        },
        reported_source: row.source_address,
        address,
    };
    let raw =
        serde_json::to_vec(&home).map_err(|_| CatalogError::Corrupt("纳管归槽记录编码失败"))?;
    tr.set(&cartridge_key(ns, serial, barcode), &raw);
    if let Some(address) = address {
        tr.set(&slot_key(ns, serial, address), barcode.as_bytes());
    }
    Ok(())
}

pub(super) async fn release_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    plan: &MovePlan,
) -> Result<()> {
    if let Some(home) = home_at(tr, ns, serial, &plan.barcode).await? {
        if !home.matches_plan(plan) {
            return Err(CatalogError::HomeConflict);
        }
        tr.clear(&cartridge_key(ns, serial, &plan.barcode));
        tr.clear(&slot_key(ns, serial, plan.destination.address));
    }
    Ok(())
}
