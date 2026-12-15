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
#[ignore = "需要隔离 FDB_TEST_CLUSTER；源带观测使用 SimLibrary"]
async fn published_storage_placement_changes_after_same_barcode_leaves_and_returns() {
    use crate::managed_catalog::{DeviceClaim, ManagedCatalog, verify_native_barriers};
    use crate::scsi::sim::{STORAGE_START, SimCartridge, SimLibrary};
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
    let sim = SimLibrary::new(1, 3, 1);
    sim.enable_changer_pr();
    sim.insert_cartridge(SimCartridge::blank("T00001L8", 1 << 20), 0)
        .unwrap();
    sim.insert_cartridge(SimCartridge::blank("T00002L8", 1 << 20), 1)
        .unwrap();
    let changer = sim.changer_as(1);
    let claim = DeviceClaim {
        node: 1,
        round: 101,
    };
    let observed = crate::scsi::reservation::read_handoff_status(&changer).unwrap();
    catalog
        .begin_recall_changer(&serial, route, claim, &observed)
        .await
        .unwrap();
    crate::scsi::reservation::fence(&changer, claim.reservation()).unwrap();
    catalog
        .confirm_recall_changer(&serial, route, claim)
        .await
        .unwrap();

    let drives = ["SIMDRV0000".into()];
    let capture = || capture_changer(&changer, &serial, &drives, claim.node, claim.round).unwrap();
    let source = |barcode: &'static str| catalog.current_storage_placement(&serial, route, barcode);
    let first = capture();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &first.observation,
            first.element_placements.as_ref().map(|proof| &proof.slots),
        )
        .await
        .unwrap();
    let original = source("T00001L8").await.unwrap().unwrap();
    let neighbor = source("T00002L8").await.unwrap().unwrap();

    let mut robot = MediumChanger::new(&changer);
    robot.load_address_map().unwrap();
    robot
        .move_medium_once(STORAGE_START, STORAGE_START + 2)
        .unwrap();
    robot
        .move_medium_once(STORAGE_START + 2, STORAGE_START)
        .unwrap();
    let returned = capture();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &returned.observation,
            returned
                .element_placements
                .as_ref()
                .map(|proof| &proof.slots),
        )
        .await
        .unwrap();
    assert_ne!(source("T00001L8").await.unwrap(), Some(original));
    assert_eq!(source("T00002L8").await.unwrap(), Some(neighbor));

    // A normal inventory writer cannot carry forward evidence it never observed.
    catalog
        .record_changer_inventory(&serial, route, claim, &returned.observation)
        .await
        .unwrap();
    assert_eq!(source("T00001L8").await.unwrap(), None);

    let fresh = capture();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &fresh.observation,
            fresh.element_placements.as_ref().map(|proof| &proof.slots),
        )
        .await
        .unwrap();
    assert!(source("T00001L8").await.unwrap().is_some());
    catalog
        .begin_drive_ha_release(&serial, route, Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(source("T00001L8").await.unwrap(), None);
}

#[cfg(test)]
mod inventory_tests {
    use super::*;
    use crate::scsi::{
        cdb::opcode,
        device::ScsiResult,
        sim::{Fault, FaultAction, SimCartridge, SimLibrary, SimTransport},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    #[cfg(feature = "fdb")]
    #[test]
    fn versioned_arrival_reads_inventory_once() {
        use crate::managed_catalog::SharedIeObservation;
        use crate::scsi::sim::{IE_START, STORAGE_START};
        let sim = SimLibrary::new(1, 2, 2);
        let device = sim.changer_as(1);
        let _lock = sim.lock_ie_station().unwrap();
        let observed = SharedIeObservation::capture(&device, IE_START, STORAGE_START).unwrap();
        let snapshot = capture_arrival(&observed, "SIM", &["SIMDRV0000".into()], 1, 1).unwrap();
        assert!(observed.matches_inventory(&snapshot.map, &snapshot.rows));
        assert_eq!(
            device
                .command_log()
                .into_iter()
                .filter(|&op| op == opcode::READ_ELEMENT_STATUS)
                .count(),
            1
        );
        sim.insert_cartridge(SimCartridge::blank("T00001L8", 1 << 20), 1)
            .unwrap();
        assert!(capture_arrival(&observed, "SIM", &["SIMDRV0000".into()], 1, 1).is_err());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn unversioned_arrival_checks_an_independent_sample() {
        use crate::managed_catalog::SharedIeObservation;
        use crate::scsi::sim::{IE_START, STORAGE_START};
        let sim = SimLibrary::new(1, 2, 2);
        sim.insert_cartridge(SimCartridge::blank("TEST01L8", 1 << 20), 0)
            .unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let devices = devices(&sim, &reads, sim.changer(), true);
        let observed = SharedIeObservation::capture_move(
            devices[0].dev.as_ref(),
            IE_START,
            STORAGE_START,
            true,
        )
        .unwrap();
        let snapshot = capture_arrival(&observed, "SIM", &["SIMDRV0000".into()], 1, 1).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert!(!observed.matches_inventory(&snapshot.map, &snapshot.rows));
    }
}
