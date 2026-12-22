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
    require_inventory_resource_limit(&map)?;
    let rows = robot.read_all_status()?;
    build_snapshot(
        changer,
        serial,
        drives,
        node,
        round,
        inventory_revision,
        (map, rows),
    )
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) fn capture_arrival(
    observed: &crate::managed_catalog::SharedIeObservation<'_>,
    serial: &str,
    drives: &[String],
    node: u8,
    round: u64,
) -> Result<changer_snapshot::Snapshot> {
    let changer = observed.device();
    let Some((revision, map, rows)) = observed.versioned_inventory() else {
        // Basic changers need an independent second sample for comparison.
        return capture_changer(changer, serial, drives, node, round);
    };
    if changer.changer_inventory_revision() != Some(revision) {
        return Err(error("共享 I/E 到位后库存代次已变化"));
    }
    let snapshot = build_snapshot(
        changer,
        serial,
        drives,
        node,
        round,
        Some(revision),
        (map.clone(), rows.to_vec()),
    )?;
    if snapshot.element_placements.is_none() {
        return Err(error("共享 I/E 到位核验期间库存代次已变化"));
    }
    Ok(snapshot)
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) fn build_snapshot(
    changer: &dyn ScsiTransport,
    serial: &str,
    drives: &[String],
    node: u8,
    round: u64,
    inventory_revision: Option<[u8; 24]>,
    (map, rows): (
        crate::changer::element::ElementAddressMap,
        Vec<crate::changer::element::ElementStatus>,
    ),
) -> Result<changer_snapshot::Snapshot> {
    let descriptor = crate::scsi::inquiry::standard_inquiry(changer)?;
    let drives: Vec<_> = drives.iter().map(String::as_str).collect();
    let mut observation = managed_changer_inventory(
        serial,
        &drives,
        crate::managed_catalog::DeviceClaim { node, round },
        &map,
        &rows,
        &descriptor,
    )?;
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
    let unavailable_drives: Vec<_> = rows
        .iter()
        .filter(|row| {
            row.element_type == ElementType::DataTransfer && (row.disabled || row.exception)
        })
        .map(|row| row.address)
        .collect();
    if !unavailable_drives.is_empty() {
        observation["unavailable_drives"] = json!(unavailable_drives);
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

fn inventory_resource_count(map: &crate::changer::element::ElementAddressMap) -> usize {
    usize::from(map.storage_count) + usize::from(map.ie_count) + usize::from(map.dt_count)
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) fn require_inventory_resource_limit(
    map: &crate::changer::element::ElementAddressMap,
) -> Result<()> {
    let resources = inventory_resource_count(map);
    let max = crate::logical_library::MAX_RESOURCES;
    if resources > max {
        return Err(error(format!(
            "机械手库存资源总数 {resources} 超过上限 {max}"
        )));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) fn managed_changer_inventory(
    serial: &str,
    drives: &[&str],
    claim: crate::managed_catalog::DeviceClaim,
    map: &crate::changer::element::ElementAddressMap,
    rows: &[crate::changer::element::ElementStatus],
    descriptor: &crate::scsi::inquiry::InquiryStandard,
) -> Result<Value> {
    let mut remaining: std::collections::BTreeSet<_> = drives.iter().copied().collect();
    let mut addresses = std::collections::BTreeSet::new();
    if remaining.len() != drives.len()
        || usize::from(map.dt_count) != drives.len()
        || rows
            .iter()
            .filter(|row| row.element_type == ElementType::DataTransfer)
            .any(|row| {
                !addresses.insert(row.address)
                    || !row
                        .drive_serial()
                        .is_some_and(|serial| remaining.remove(serial))
            })
        || !remaining.is_empty()
    {
        return Err(error("机械手实际驱动器范围与已登记范围不同"));
    }
    let observation = observation_for_drives(
        serial,
        drives,
        claim.node,
        claim.round,
        map,
        rows,
        descriptor,
    )?;
    if observation["slot_layout"].is_null() {
        return Err(error("机械手库存缺少完整的槽位或驱动器证据"));
    }
    Ok(observation)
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
    descriptor.require_changer_inventory()?;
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
        && inventory_resource_count(map) <= crate::logical_library::MAX_RESOURCES
    {
        observation["slot_layout"] =
            json!({"storage_start":map.storage_start,"ie_start":map.ie_start});
    }
    Ok(observation)
}

#[cfg(test)]
mod physical_inventory_tests;

#[cfg(all(test, feature = "fdb"))]
mod inventory_tests {
    use super::*;
    use crate::scsi::onboarding_test_fixture::SimLibrary;

    #[test]
    fn changer_capture_rejects_a_new_empty_drive_outside_registered_scope() {
        let library = SimLibrary::with_serials("CH1", vec!["D1".into(), "D2".into()], 2, 1);
        assert!(matches!(
            capture_changer(&library.changer(), "CH1", &["D1".into()], 1, 10),
            Err(TapeError::Refused { reason }) if reason.contains("实际驱动器范围")
        ));
        assert!(
            capture_changer(
                &library.changer(),
                "CH1",
                &["D1".into(), "D2".into()],
                1,
                10
            )
            .is_ok()
        );
    }
}
