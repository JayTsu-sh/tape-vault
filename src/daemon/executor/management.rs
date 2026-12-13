//! 从同一份设备状态回复生成带库库存观测。
use super::*;
use serde_json::{Value, json};

#[cfg(feature = "fdb")]
pub(in crate::daemon) mod changer_snapshot;

fn error(reason: impl Into<String>) -> TapeError {
    TapeError::Refused {
        reason: reason.into(),
    }
}

pub(super) fn elements(
    devices: &[ManagedDevice],
) -> Result<(
    crate::changer::element::ElementAddressMap,
    Vec<crate::changer::element::ElementStatus>,
)> {
    let changer = devices
        .iter()
        .find(|d| d.kind == DeviceKind::Changer)
        .ok_or_else(|| error("没有换带器"))?;
    let mut mc = MediumChanger::new(changer.dev.as_ref());
    let map = mc.load_address_map()?.clone();
    let rows = mc.read_all_status()?;
    Ok((map, rows))
}
pub(super) fn observe_devices(devices: &[ManagedDevice], node: u8, round: u64) -> Result<Value> {
    let (map, rows) = elements(devices)?;
    let changer = devices
        .iter()
        .find(|d| d.kind == DeviceKind::Changer)
        .ok_or_else(|| error("没有换带器"))?;
    let descriptor = crate::scsi::inquiry::standard_inquiry(changer.dev.as_ref())?;
    observation_from_elements(devices, node, round, &map, &rows, &descriptor)
}

pub(super) fn observation_from_elements(
    devices: &[ManagedDevice],
    node: u8,
    round: u64,
    map: &crate::changer::element::ElementAddressMap,
    rows: &[crate::changer::element::ElementStatus],
    descriptor: &crate::scsi::inquiry::InquiryStandard,
) -> Result<Value> {
    let changer = devices
        .iter()
        .find(|d| d.kind == DeviceKind::Changer)
        .ok_or_else(|| error("没有换带器"))?;
    let drives: Vec<_> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Drive)
        .map(|drive| drive.serial.as_str())
        .collect();
    observation_for_drives(&changer.serial, &drives, node, round, map, rows, descriptor)
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) fn capture_changer(
    changer: &dyn ScsiTransport,
    serial: &str,
    drives: &[String],
    node: u8,
    round: u64,
) -> Result<changer_snapshot::Snapshot> {
    let inventory_revision = changer.changer_inventory_revision();
    let mut robot = MediumChanger::new(changer);
    let map = robot.load_address_map()?.clone();
    let rows = robot.read_all_status()?;
    let descriptor = crate::scsi::inquiry::standard_inquiry(changer)?;
    let drives: Vec<_> = drives.iter().map(String::as_str).collect();
    let mut observation =
        observation_for_drives(serial, &drives, node, round, &map, &rows, &descriptor)?;
    if observation["slot_layout"].is_null() {
        return Err(error("机械手库存缺少完整的槽位或驱动器证据"));
    }
    observation["move_map"] = json!(map);
    // Empty elements have no volume row. Keep their accessibility with this sample.
    let unavailable: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.element_type == ElementType::Storage
                && (row.disabled || row.exception || row.accessible != Some(true))
        })
        .map(|row| row.address)
        .collect();
    if !unavailable.is_empty() {
        observation["unavailable_storage"] = json!(unavailable);
    }
    let deposit_slots: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.element_type == ElementType::ImportExport
                && !row.full
                && row.import_enabled == Some(true)
                && changer_snapshot::Snapshot::enabled(row, true).is_ok()
        })
        .map(|row| row.address)
        .collect();
    observation["deposit_slots"] = json!(deposit_slots);
    let element_placements = inventory_revision.and_then(|inventory_revision| {
        let media = rows
            .iter()
            .filter(|row| {
                matches!(
                    row.element_type,
                    ElementType::Storage | ElementType::DataTransfer | ElementType::ImportExport
                ) && row.is_data_medium()
                    && row.volume_tag.is_some()
            })
            .filter_map(|row| {
                changer
                    .element_media_identity(row.address)
                    .map(|identity| (row.address, identity))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        let slots = rows
            .iter()
            .filter(|row| {
                !row.exception
                    && !row.disabled
                    && (row.accessible == Some(true)
                        || row.element_type == ElementType::DataTransfer)
            })
            .filter_map(|row| {
                let generation = match row.element_type {
                    ElementType::Storage if row.is_data_medium() && row.volume_tag.is_some() => {
                        changer.storage_placement(row.address)
                    }
                    ElementType::ImportExport => changer.ie_slot_generation(row.address),
                    ElementType::DataTransfer
                        if row.is_data_medium() && row.volume_tag.is_some() =>
                    {
                        changer
                            .drive_mount_generation(row.address)
                            .map(|mount| mount.0)
                    }
                    _ => None,
                };
                generation.map(|proof| (row.address, proof))
            })
            .collect();
        (changer.changer_inventory_revision() == Some(inventory_revision)).then(|| {
            if let Some(volumes) = observation["volumes"].as_array_mut() {
                for volume in volumes {
                    if let Some(identity) = volume["address"]
                        .as_u64()
                        .and_then(|address| u16::try_from(address).ok())
                        .and_then(|address| media.get(&address))
                    {
                        volume["media_identity"] = json!(identity);
                    }
                }
            }
            changer_snapshot::ElementPlacementSample {
                inventory_revision,
                slots,
            }
        })
    });
    Ok(changer_snapshot::Snapshot {
        map,
        rows,
        observation,
        element_placements,
    })
}

fn observation_for_drives(
    serial: &str,
    drives: &[&str],
    node: u8,
    round: u64,
    map: &crate::changer::element::ElementAddressMap,
    rows: &[crate::changer::element::ElementStatus],
    descriptor: &crate::scsi::inquiry::InquiryStandard,
) -> Result<Value> {
    if descriptor.peripheral_type != 8
        || descriptor.vendor.is_empty()
        || descriptor.product.is_empty()
    {
        return Err(error("库观测必须来自有效换带器 INQUIRY"));
    }
    let volumes:Vec<Value>=rows.iter().filter(|e|e.full && e.volume_tag.is_some()).map(|e|json!({"barcode":e.volume_tag,"address":e.address,"element_type":e.element_type as u8,"medium_type":e.medium_type,"source_address":e.source_address,"home_slot":e.address.checked_sub(map.storage_start).filter(|s|*s<map.storage_count).map(|s|u32::from(s)+1)})).collect();
    // Keep both projections tied to the same READ ELEMENT STATUS reply.
    let inv = inventory_for_drives(drives.iter().copied().enumerate(), rows, true)?;
    let observed_drives:Vec<Value>=inv.drives.iter().map(|d|json!({"serial":drives[d.dev],"address":d.addr,"barcode":d.loaded.as_ref().map(|l|&l.0)})).collect();
    let mut observation = json!({"library_serial":serial,"owner":node,"round":round,"observed_at":crate::ltfs::label::ltfs_time_now(),"volumes":volumes,"drives":observed_drives,
            "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
            "scsi_vendor_id":descriptor.vendor,"scsi_product_id":descriptor.product,"scsi_firmware_revision":descriptor.revision});
    // An allocation may name an empty slot. Counts alone do not prove that
    // the corresponding descriptors were present in this observation.
    let complete_range = |kind, start: u16, count: u16| {
        let range = u32::from(start)..u32::from(start) + u32::from(count);
        let elems = rows.iter().filter(|row| row.element_type == kind);
        range.end <= u32::from(u16::MAX) + 1
            && elems.clone().count() == usize::from(count)
            && elems
                .clone()
                .all(|row| range.contains(&u32::from(row.address)))
    };
    if complete_range(ElementType::Storage, map.storage_start, map.storage_count)
        && complete_range(ElementType::ImportExport, map.ie_start, map.ie_count)
        && complete_range(ElementType::DataTransfer, map.dt_start, map.dt_count)
        && rows.iter().all(|row| !row.full || row.volume_tag.is_some())
        && inv.drives.iter().all(|d| {
            rows.iter()
                .find(|row| row.address == d.addr)
                .and_then(|row| row.drive_serial())
                == Some(drives[d.dev])
        })
        && usize::from(map.storage_count) + usize::from(map.ie_count) + inv.drives.len()
            <= crate::logical_library::MAX_RESOURCES
    {
        observation["slot_layout"] =
            json!({"storage_start":map.storage_start,"ie_start":map.ie_start});
    }
    Ok(observation)
}

#[cfg(test)]
mod physical_inventory_tests;

#[cfg(all(test, feature = "fdb"))]
#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，使用固定库存和在位凭证"]
async fn published_storage_placement_changes_after_same_barcode_leaves_and_returns() {
    use crate::changer::test_data::*;
    use crate::managed_catalog::{DeviceClaim, ManagedCatalog, verify_native_barriers};
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let serial = format!("PLACEMENT-{}", Uuid::new_v4());
    let challenge = Uuid::new_v4();
    let barriers: Vec<_> = (1..=3).map(|node| json!({"version":1,"library_serial":serial,
        "challenge":challenge,"node_id":node,"term":7,"leader":2,"role":if node==2 {"Leader"} else {"Follower"},
        "members":{"1":"a:1","2":"b:2","3":"c:3"},"quiesce_index":89,"frozen_index":90,
        "applied_index":92,"executor_absent":true,"catalog_pending":false,"shutting_down":false,
        "catalog_empty":true,"devices":[serial,"SIMDRV0000"]})).collect();
    let verified = verify_native_barriers(&serial, challenge, &barriers).unwrap();
    let route = catalog
        .initialize_native_drive_library(Uuid::new_v4(), &verified)
        .await
        .unwrap();
    let claim = DeviceClaim {
        node: 1,
        round: 101,
    };
    let observed = crate::scsi::reservation::PrStatus {
        generation: 0,
        keys: vec![],
        holder: None,
    };
    catalog
        .begin_recall_changer(&serial, route, claim, &observed)
        .await
        .unwrap();

    catalog
        .confirm_recall_changer(&serial, route, claim)
        .await
        .unwrap();

    let map = address_map(3, 1);
    let capture = || {
        json!({"num_of_slots":3,"num_of_ieslots":1,"scsi_vendor_id":"TEST","scsi_product_id":"CHANGER","scsi_firmware_revision":"0001","library_serial":serial,
        "owner":claim.node,"round":claim.round,"observed_at":crate::ltfs::label::ltfs_time_now(),
        "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
        "volumes":(["T00001L8","T00002L8"].iter().enumerate().map(|(i,barcode)| json!({"barcode":barcode,"address":STORAGE_START+i as u16,"element_type":2,"medium_type":1,"source_address":null,"home_slot":i+1})).collect::<Vec<_>>()),
        "drives":[{"serial":"SIMDRV0000","address":map.dt_start,"barcode":null}]})
    };
    let mut placements =
        std::collections::BTreeMap::from([(STORAGE_START, [1; 24]), (STORAGE_START + 1, [2; 24])]);
    let source = |barcode: &'static str| catalog.current_storage_placement(&serial, route, barcode);
    let first = capture();
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &first, Some(&placements))
        .await
        .unwrap();
    let original = source("T00001L8").await.unwrap().unwrap();
    let neighbor = source("T00002L8").await.unwrap().unwrap();

    placements.insert(STORAGE_START, [3; 24]);
    let returned = capture();
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &returned, Some(&placements))
        .await
        .unwrap();
    assert_ne!(source("T00001L8").await.unwrap(), Some(original));
    assert_eq!(source("T00002L8").await.unwrap(), Some(neighbor));

    // A normal inventory writer cannot carry forward evidence it never observed.
    catalog
        .record_changer_inventory(&serial, route, claim, &returned)
        .await
        .unwrap();
    assert_eq!(source("T00001L8").await.unwrap(), None);

    let fresh = capture();
    catalog
        .record_changer_inventory_sample(&serial, route, claim, &fresh, Some(&placements))
        .await
        .unwrap();
    assert!(source("T00001L8").await.unwrap().is_some());
    catalog
        .begin_drive_ha_release(&serial, route, Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(source("T00001L8").await.unwrap(), None);
}
