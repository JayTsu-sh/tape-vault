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
    let mut robot = MediumChanger::new(changer);
    let map = robot.load_address_map()?.clone();
    require_inventory_resource_limit(&map)?;
    let rows = robot.read_all_status()?;
    let descriptor = crate::scsi::inquiry::standard_inquiry(changer)?;
    let mut remaining: std::collections::BTreeSet<_> = drives.iter().map(String::as_str).collect();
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
    let drives: Vec<_> = drives.iter().map(String::as_str).collect();
    let observation = managed_changer_inventory(
        serial,
        &drives,
        crate::managed_catalog::DeviceClaim { node, round },
        &map,
        &rows,
        &descriptor,
    )?;
    Ok(changer_snapshot::Snapshot {
        map,
        rows,
        observation,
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

#[cfg(test)]
mod inventory_tests {
    use super::*;
    use crate::scsi::{
        cdb::opcode,
        device::ScsiResult,
        sim::{Fault, FaultAction, SimCartridge, SimLibrary, SimTransport},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(feature = "fdb")]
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

    struct Changer {
        inner: SimTransport,
        library: SimLibrary,
        reads: Arc<AtomicUsize>,
        move_after_read: bool,
    }

    impl ScsiTransport for Changer {
        fn identity(&self) -> &str {
            self.inner.identity()
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("库存观测不能移动或改变设备")
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("库存观测不能写入")
        }
        fn execute_read(&self, cdb: &[u8], out: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            let first = cdb[0] == opcode::READ_ELEMENT_STATUS
                && self.reads.fetch_add(1, Ordering::SeqCst) == 0;
            let result = self.inner.execute_read(cdb, out, timeout)?;
            if first && self.move_after_read {
                // Model an external position change immediately after the reply.
                self.library.load_into_drive("TEST01L8", 0)?;
            }
            Ok(result)
        }
    }

    fn devices(
        library: &SimLibrary,
        reads: &Arc<AtomicUsize>,
        changer: SimTransport,
        move_after_read: bool,
    ) -> Vec<ManagedDevice> {
        vec![
            ManagedDevice {
                name: "changer".into(),
                serial: "SIMLIB0000000001".into(),
                kind: DeviceKind::Changer,
                dev: Box::new(Changer {
                    inner: changer,
                    library: library.clone(),
                    reads: reads.clone(),
                    move_after_read,
                }),
            },
            ManagedDevice {
                name: "drive".into(),
                serial: "SIMDRV0000".into(),
                kind: DeviceKind::Drive,
                dev: Box::new(library.drive(0)),
            },
        ]
    }

    #[test]
    fn observation_does_not_mix_positions_from_different_reads() {
        let library = SimLibrary::new(1, 2, 0);
        library
            .insert_cartridge(SimCartridge::blank("TEST01L8", 1 << 20), 0)
            .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let devices = devices(&library, &reads, library.changer(), true);
        let first = observe_devices(&devices, 2, 100).unwrap();
        assert_eq!(library.loaded_barcode(0).as_deref(), Some("TEST01L8"));
        assert_eq!(first["volumes"][0]["element_type"], 2);
        assert!(first["drives"][0]["barcode"].is_null());
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(first["owner"], 2);
        assert_eq!(first["round"], 100);

        let next = observe_devices(&devices, 2, 100).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(next["volumes"][0]["element_type"], 4);
        assert_eq!(next["volumes"][0]["barcode"], "TEST01L8");
        assert_eq!(next["drives"][0]["barcode"], "TEST01L8");
        assert_eq!(next["volumes"][0]["address"], next["drives"][0]["address"]);
    }

    #[test]
    fn failed_inventory_read_does_not_publish_an_empty_observation() {
        let library = SimLibrary::new(1, 2, 0);
        let changer = library.changer();
        changer.inject(Fault {
            opcode: opcode::READ_ELEMENT_STATUS,
            action: FaultAction::HostError(7),
            after: 0,
            remaining: 1,
        });
        let reads = Arc::new(AtomicUsize::new(0));
        let devices = devices(&library, &reads, changer, false);
        assert!(matches!(
            observe_devices(&devices, 2, 100),
            Err(TapeError::ScsiHost { .. })
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn observation_rejects_full_element_without_readable_barcode() {
        let library = SimLibrary::new(1, 2, 0);
        library
            .insert_cartridge(SimCartridge::blank("", 1 << 20), 0)
            .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let devices = devices(&library, &reads, library.changer(), false);
        assert!(
            observe_devices(&devices, 2, 100).is_err(),
            "full但没有条码不能发布成空库存"
        );
    }
    #[test]
    fn observation_rejects_missing_configured_drive() {
        let library = SimLibrary::new(1, 2, 0);
        let reads = Arc::new(AtomicUsize::new(0));
        let mut devices = devices(&library, &reads, library.changer(), false);
        devices.push(ManagedDevice {
            name: "missing".into(),
            serial: "NOT-PRESENT".into(),
            kind: DeviceKind::Drive,
            dev: Box::new(library.drive(0)),
        });
        assert!(
            observe_devices(&devices, 2, 100).is_err(),
            "不能把未映射的配置驱动静默省略"
        );
    }
}
