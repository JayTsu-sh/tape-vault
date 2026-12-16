//! Retain the logical ownership and storage home of media that can leave the library.

use super::*;
mod review;
pub(crate) use review::HistoryReview;
pub(super) use review::{confirmed_label_identity, revision};

fn identity_key(identity: Uuid) -> Vec<u8> {
    [PREFIX, b"shared-ie/identity/1/", identity.as_bytes()].concat()
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn mounted_home_fixture(
        &self,
        ns: Uuid,
        serial: &str,
        barcode: &str,
        volume: Uuid,
        bind: bool,
    ) -> ElementAddressMap {
        use crate::managed_catalog::drive_ownership::{self, Phase};
        let tr = self.db.create_trx().unwrap();
        let sim = crate::scsi::sim::SimLibrary::new(1, 4, 1);
        let device = sim.changer();
        let map = crate::changer::commands::MediumChanger::new(&device)
            .load_address_map()
            .unwrap()
            .clone();
        if bind {
            save(
                &tr,
                serial,
                MediaHistory {
                    namespace: ns,
                    logical_library: None,
                    barcode: barcode.into(),
                    home: map.storage_start,
                    map: map.clone(),
                    first_export: Uuid::new_v4(),
                    outside: false,
                },
            )
            .await
            .unwrap();
        }
        drive_ownership::store(
            &tr,
            &drive_ownership::owner_key(ns, serial, "SIMDRV0000"),
            drive_ownership::Record {
                claim: DeviceClaim {
                    node: 1,
                    round: 100,
                },
                phase: Phase::Reading { volume },
                densities: 0,
                write_densities: 0,
                write_after_unix_ms: None,
                identity_wait: false,
                recall_mount: None,
            },
        )
        .unwrap();
        tr.commit().await.unwrap();
        map
    }

    pub(crate) async fn drive_home_fault_fixture(&self, serial: &str, fault: Option<&str>) {
        let tr = self.db.create_trx().unwrap();
        let barcode = "T001L8";
        let saved = read::<MediaHistory>(&tr, &barcode_key(serial, barcode))
            .await
            .unwrap()
            .unwrap();
        let key = home_key(serial, saved.home);
        if fault == Some("home_unverified") {
            tr.clear(&key);
        } else {
            write(&tr, &key, &barcode).unwrap();
        }
        let native = native_device::home_key(saved.namespace, serial, barcode);
        if fault == Some("home_conflict") {
            let home = json!({"version":1,"namespace":saved.namespace,"library":serial,"barcode":barcode,
                "pool":Uuid::new_v4(),"volume":Uuid::new_v4(),"home":saved.home,
                "epoch":1,"operation":Uuid::new_v4(),"fingerprint":"0".repeat(64)});
            write(&tr, &native, &home).unwrap();
        } else {
            tr.clear(&native);
        }
        tr.commit().await.unwrap();
    }

    pub(crate) async fn drive_identity_fault_fixture(&self, serial: &str, identity: Uuid) {
        let tr = self.db.create_trx().unwrap();
        write(&tr, &physical_key(serial, 0x01, b"T001L8"), &identity).unwrap();
        tr.commit().await.unwrap();
    }

    pub(crate) async fn unbound_mount_fixture(&self, serial: &str, label: &str, id: Uuid) {
        let tr = self.db.create_trx().unwrap();
        check_identity(&tr, serial, label, id, false).await.unwrap();
        tr.clear(&identity_key(id));
        tr.clear(&physical_key(serial, 0x01, label.as_bytes()));
        tr.commit().await.unwrap();
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct MediaHistory {
    namespace: Uuid,
    logical_library: Option<Uuid>,
    barcode: String,
    home: u16,
    map: ElementAddressMap,
    first_export: Uuid,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    outside: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryEntry {
    barcode: String,
    logical_library: Option<Uuid>,
    home: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Coverage {
    namespace: Uuid,
    operation: Uuid,
    map: ElementAddressMap,
}

// Identity is unique across the management domain. Barcode issuance is scoped
// to a physical library, so unrelated libraries can still use the same label.
pub(super) async fn check_identity(
    tr: &Transaction,
    serial: &str,
    barcode: &str,
    identity: Uuid,
    bind: bool,
) -> Result<Option<Uuid>> {
    let revision = revision(tr, serial, barcode, identity).await?;
    let by_identity = identity_key(identity);
    let by_label = physical_key(serial, 0x01, barcode.as_bytes());
    let label = (serial.to_owned(), barcode.to_owned());
    match (
        read::<(String, String)>(tr, &by_identity).await?,
        read::<Uuid>(tr, &by_label).await?,
    ) {
        (None, None) if bind => {
            write(tr, &by_identity, &label)?;
            write(tr, &by_label, &identity)
        }
        (None, None) => Ok(()),
        (Some(saved), Some(id)) if saved == label && id == identity => Ok(()),
        _ => Err(CatalogError::Invalid(
            "介质实物身份与历史条码或物理库不符，须核对换标记录",
        )),
    }?;
    Ok(revision)
}

pub(in crate::managed_catalog) async fn check_robot_identity(
    tr: &Transaction,
    serial: &str,
    barcode: &str,
    identity: Option<Uuid>,
    bind: bool,
) -> Result<Option<Uuid>> {
    if let Some(id) = identity.filter(|id| !id.is_nil()) {
        return check_identity(tr, serial, barcode, id, bind).await;
    } else if identity.is_some()
        || tr
            .get(&physical_key(serial, 0x01, barcode.as_bytes()), false)
            .await?
            .is_some()
        || review::has_revision(tr, serial, barcode).await?
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(None)
}

fn coverage_key(serial: &str) -> Vec<u8> {
    physical_key(serial, b'F', &[])
}

pub(in crate::managed_catalog) async fn require_no_direct_history(
    tr: &Transaction,
    serial: &str,
) -> Result<()> {
    if requests::prefix_has_rows(tr, &physical_key(serial, b'H', &[])).await? {
        return Err(CatalogError::Invalid(
            "物理库仍有直接归属的共享 I/E 历史，须先核对归属再启用逻辑库",
        ));
    }
    Ok(())
}

fn barcode_key(serial: &str, barcode: &str) -> Vec<u8> {
    physical_key(serial, b'H', barcode.as_bytes())
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn stored_conflict_fixture(&self, serial: &str, native: bool) {
        let tr = self.db.create_trx().unwrap();
        let mut history = read::<MediaHistory>(&tr, &barcode_key(serial, "TAKE01L8"))
            .await
            .unwrap()
            .unwrap();
        history.barcode = "NEXT01L8".into();
        if !native {
            history.logical_library = Some(Uuid::new_v4());
        }
        history.outside = false;
        history.home += 1;
        write(&tr, &home_key(serial, history.home), &history.barcode).unwrap();
        write(&tr, &barcode_key(serial, &history.barcode), &history).unwrap();
        tr.commit().await.unwrap();
    }

    pub(crate) async fn stored_evidence_fixture(
        &self,
        serial: &str,
        reverse: Option<&str>,
        foreign: bool,
        forward: bool,
    ) {
        let tr = self.db.create_trx().unwrap();
        let barcode = "NEXT01L8";
        let history = read::<MediaHistory>(&tr, &barcode_key(serial, barcode))
            .await
            .unwrap()
            .unwrap();
        if !forward {
            tr.clear(&barcode_key(serial, barcode));
        }
        let key = home_key(serial, history.home);
        if let Some(label) = reverse {
            write(&tr, &key, &label).unwrap();
        } else {
            tr.clear(&key);
        }
        let ns = history.namespace;
        let assignment = foreign.then(|| (Uuid::new_v4(), Uuid::new_v4()));
        let home = json!({"version":1,"namespace":ns,"library":serial,"barcode":barcode,
            "pool":assignment.map(|a|a.0),"volume":assignment.map(|a|a.1),"home":history.home,
            "epoch":1,"operation":Uuid::new_v4(),"fingerprint":"0".repeat(64)});
        write(&tr, &native_device::home_key(ns, serial, barcode), &home).unwrap();
        tr.commit().await.unwrap();
    }

    pub(crate) async fn conflict_return_owner_fixture(
        &self,
        serial: &str,
        barcode: &str,
        inside: bool,
    ) {
        let tr = self.db.create_trx().unwrap();
        let key = barcode_key(serial, barcode);
        let mut history = read::<MediaHistory>(&tr, &key).await.unwrap().unwrap();
        if inside {
            history.outside = false;
        } else {
            history.logical_library = Some(Uuid::new_v4());
        }
        write(&tr, &key, &history).unwrap();
        tr.commit().await.unwrap();
    }
}

#[cfg(test)]
pub(in crate::managed_catalog::control) fn remove_home_reservation_fixture(
    tr: &Transaction,
    serial: &str,
    address: u16,
) {
    tr.clear(&home_key(serial, address));
}

fn home_key(serial: &str, address: u16) -> Vec<u8> {
    physical_key(serial, b'K', &address.to_be_bytes())
}

fn library_key(serial: &str, logical: Uuid) -> Vec<u8> {
    physical_key(serial, b'G', logical.as_bytes())
}

async fn existing(
    tr: &Transaction,
    serial: &str,
    export: &SharedExport,
) -> Result<Option<MediaHistory>> {
    let found = read::<MediaHistory>(tr, &barcode_key(serial, &export.plan.barcode)).await?;
    if let Some(saved) = &found
        && (saved.outside
            || saved.namespace != export.namespace
            || saved.logical_library != export.logical_library
            || saved.barcode != export.plan.barcode
            || Some(saved.home) != export.plan.home_address
            || saved.map != export.plan.map)
    {
        return Err(CatalogError::Invalid(
            "共享出库原历史归属、home 或地址布局不符",
        ));
    }
    let address = export
        .plan
        .home_address
        .ok_or(CatalogError::Corrupt("共享出库无 home"))?;
    let home = read::<String>(tr, &home_key(serial, address)).await?;
    if home.as_deref() != found.as_ref().map(|history| history.barcode.as_str()) {
        return Err(CatalogError::Invalid(
            "共享出库 home 已属于其他介质或缺少历史绑定",
        ));
    }
    Ok(found)
}

// The native lookup returns only usable addresses. Shared moves must
// distinguish an absent home from a record owned by a different volume/pool.
async fn checked_native_home(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    assignment: Option<&crate::managed_catalog::control::TapeAssignment>,
) -> Result<Option<u16>> {
    if tr
        .get(&native_device::home_key(ns, serial, barcode), false)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let address =
        ManagedCatalog::native_device_home_at(tr, ns, serial, barcode, assignment).await?;
    address.map(Some).ok_or(CatalogError::HomeConflict)
}

async fn matching_claims(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    home: u16,
    map: &ElementAddressMap,
) -> Result<bool> {
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    if moves::home_at(tr, ns, serial, barcode)
        .await?
        .is_some_and(|p| p.home_address != Some(home) || &p.map != map)
    {
        return Ok(false);
    }
    match checked_native_home(tr, ns, serial, barcode, assignment.as_ref()).await {
        Ok(native) => Ok(native.is_none_or(|address| address == home)),
        Err(CatalogError::HomeConflict) => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) async fn require_home(
    tr: &Transaction,
    serial: &str,
    export: &SharedExport,
) -> Result<()> {
    existing(tr, serial, export).await?;
    if !matching_claims(
        tr,
        export.namespace,
        serial,
        &export.plan.barcode,
        export.plan.home_address.ok_or(CatalogError::Incomplete)?,
        &export.plan.map,
    )
    .await?
    {
        return Err(CatalogError::Invalid("共享出库原 home 归属冲突"));
    }
    Ok(())
}

pub(super) async fn record(tr: &Transaction, serial: &str, export: &SharedExport) -> Result<()> {
    let previous = existing(tr, serial, export).await?;
    let home = export
        .plan
        .home_address
        .ok_or(CatalogError::Corrupt("共享出库无 home"))?;
    if previous.is_none() {
        save(
            tr,
            serial,
            MediaHistory {
                namespace: export.namespace,
                logical_library: export.logical_library,
                barcode: export.plan.barcode.clone(),
                home,
                map: export.plan.map.clone(),
                first_export: export.operation,
                outside: false,
            },
        )
        .await?;
    }
    let mut history = read::<MediaHistory>(tr, &barcode_key(serial, &export.plan.barcode))
        .await?
        .ok_or(CatalogError::Incomplete)?;
    release_home(tr, serial, &mut history).await
}

// A verified departure retires only this barcode's active storage references.
async fn release_home(tr: &Transaction, serial: &str, history: &mut MediaHistory) -> Result<()> {
    let ns = history.namespace;
    let barcode = &history.barcode;
    if !matching_claims(tr, ns, serial, barcode, history.home, &history.map).await? {
        return Err(CatalogError::OwnerFenced);
    }
    if read::<String>(tr, &home_key(serial, history.home))
        .await?
        .as_deref()
        != Some(barcode.as_str())
    {
        return Err(CatalogError::OwnerFenced);
    }
    moves::clear_home_at(tr, ns, serial, barcode);
    native_device::clear_home_at(tr, ns, serial, barcode);
    tr.clear(&home_key(serial, history.home));
    history.outside = true;
    write(tr, &barcode_key(serial, barcode), history)
}

pub(super) async fn arrive(
    tr: &Transaction,
    serial: &str,
    ns: Uuid,
    logical: Option<Uuid>,
    barcode: &str,
    address: u16,
    map: &ElementAddressMap,
) -> Result<()> {
    let mut history = read::<MediaHistory>(tr, &barcode_key(serial, barcode))
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if history.namespace != ns
        || history.logical_library != logical
        || history.barcode != barcode
        || !history.outside
        || tr.get(&home_key(serial, address), false).await?.is_some()
        || logical_libraries::storage_library_at(tr, ns, serial, address)
            .await?
            .map(|v| v.0)
            != logical
    {
        return Err(CatalogError::OwnerFenced);
    }
    history.home = address;
    history.map = map.clone();
    history.outside = false;
    write(tr, &barcode_key(serial, barcode), &history)?;
    write(tr, &home_key(serial, address), &history.barcode)
}

async fn save(tr: &Transaction, serial: &str, saved: MediaHistory) -> Result<()> {
    if let Some(assignment) =
        ManagedCatalog::verified_assignment(tr, serial, &saved.barcode).await?
        && (assignment.namespace != saved.namespace
            || logical_libraries::pool_library_at(tr, saved.namespace, serial, assignment.pool_id)
                .await?
                != saved.logical_library)
    {
        return Err(CatalogError::Invalid(
            "历史介质的已登记池归属与原逻辑库不符",
        ));
    }
    let current = read::<MediaHistory>(tr, &barcode_key(serial, &saved.barcode)).await?;
    let occupied = read::<String>(tr, &home_key(serial, saved.home)).await?;
    if let Some(current) = current {
        if current.outside != saved.outside
            || (!current.outside && occupied.as_deref() != Some(saved.barcode.as_str()))
            || current.home != saved.home
            || current.namespace != saved.namespace
            || current.logical_library != saved.logical_library
            || current.map != saved.map
        {
            return Err(CatalogError::Invalid("介质历史清单与已登记归属冲突"));
        }
        return Ok(());
    }
    if !saved.outside && occupied.is_some() {
        return Err(CatalogError::Invalid("历史清单的 home 已有介质绑定"));
    }
    write(tr, &barcode_key(serial, &saved.barcode), &saved)?;
    if !saved.outside {
        write(tr, &home_key(serial, saved.home), &saved.barcode)?;
    }
    if let Some(id) = saved.logical_library {
        tr.set(&library_key(serial, id), b"1");
    }
    Ok(())
}

pub(super) fn normalize_manifest(entries: &mut [HistoryEntry]) -> Result<()> {
    if entries.len() > 128 {
        return Err(CatalogError::Invalid("历史清单条目超过上限"));
    }
    entries.sort_unstable_by(|a, b| a.barcode.cmp(&b.barcode));

    for entry in entries.iter() {
        validate_barcode(&entry.barcode)?;
        if entry.logical_library.is_some_and(|id| id.is_nil()) {
            return Err(CatalogError::Invalid("历史清单的归属或 home 无效"));
        }
    }
    if entries
        .windows(2)
        .any(|pair| pair[0].barcode == pair[1].barcode)
    {
        return Err(CatalogError::Invalid("历史清单条码重复"));
    }
    Ok(())
}

pub(super) async fn publish_coverage(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    operation: Uuid,
    proof: &crate::daemon::executor::OfflineSharedIeInventory,
    entries: &[HistoryEntry],
) -> Result<()> {
    let partitioned = logical_libraries::logical_business_enabled_at(tr, serial).await?;
    let map = proof.map();
    let mut expected = BTreeSet::new();
    for (kind, start, count) in [
        (
            ElementType::Transport,
            map.transport_start,
            map.transport_count,
        ),
        (ElementType::Storage, map.storage_start, map.storage_count),
        (ElementType::ImportExport, map.ie_start, map.ie_count),
        (ElementType::DataTransfer, map.dt_start, map.dt_count),
    ] {
        for offset in 0..count {
            let address = start
                .checked_add(offset)
                .ok_or(CatalogError::Corrupt("历史覆盖元素地址越界"))?;
            expected.insert((kind as u8, address));
        }
    }
    let actual = proof
        .elements()
        .iter()
        .map(|row| (row.element_type as u8, row.address))
        .collect::<BTreeSet<_>>();
    if actual != expected || actual.len() != proof.elements().len() {
        return Err(CatalogError::Incomplete);
    }
    if proof.elements().iter().any(|element| {
        element.full
            && (element.element_type != ElementType::Storage
                || !element.is_data_medium()
                || element.volume_tag.is_none())
    }) {
        return Err(CatalogError::Invalid(
            "发布历史覆盖前须结清驱动器及 I/E 介质，并核实所有库内条码",
        ));
    }
    for entry in entries {
        if entry.home.wrapping_sub(map.storage_start) >= map.storage_count
            || entry.logical_library.is_some() != partitioned
        {
            return Err(CatalogError::Invalid("历史清单的地址或原逻辑带库无效"));
        }
        if let Some(id) = entry.logical_library {
            logical_libraries::require_library_at(tr, ns, serial, id).await?;
        }
        save(
            tr,
            serial,
            MediaHistory {
                namespace: ns,
                logical_library: entry.logical_library,
                barcode: entry.barcode.clone(),
                home: entry.home,
                map: map.clone(),
                first_export: operation,
                outside: true,
            },
        )
        .await?;
    }
    for element in proof.elements().iter().filter(|element| element.full) {
        let barcode = element
            .volume_tag
            .as_ref()
            .ok_or(CatalogError::Incomplete)?;
        let logical = logical_libraries::storage_library_at(tr, ns, serial, element.address)
            .await?
            .map(|(id, _)| id);
        if logical.is_some() != partitioned {
            return Err(CatalogError::Invalid("库内介质与布局归属冲突"));
        }
        save(
            tr,
            serial,
            MediaHistory {
                namespace: ns,
                logical_library: logical,
                barcode: barcode.clone(),
                home: element.address,
                map: map.clone(),
                first_export: operation,
                outside: false,
            },
        )
        .await?;
    }
    write(
        tr,
        &coverage_key(serial),
        &Coverage {
            namespace: ns,
            operation,
            map: map.clone(),
        },
    )
}

pub(super) async fn coverage_geometry(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<ElementAddressMap>> {
    Ok(read::<Coverage>(tr, &coverage_key(serial))
        .await?
        .filter(|saved| saved.namespace == ns)
        .map(|saved| saved.map))
}

pub(super) async fn record_first_intake(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    operation: Uuid,
    plan: &MovePlan,
) -> Result<()> {
    save(
        tr,
        serial,
        MediaHistory {
            namespace: ns,
            logical_library: logical,
            barcode: plan.barcode.clone(),
            home: plan.destination.address,
            map: plan.map.clone(),
            first_export: operation,
            outside: false,
        },
    )
    .await
}

pub(in crate::managed_catalog) async fn uses_storage_at(
    tr: &Transaction,
    serial: &str,
    slots: &[u16],
) -> Result<bool> {
    for &address in slots {
        if tr.get(&home_key(serial, address), false).await?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(in crate::managed_catalog) async fn uses_library_at(
    tr: &Transaction,
    serial: &str,
    logical: Uuid,
) -> Result<bool> {
    Ok(tr
        .get(&library_key(serial, logical), false)
        .await?
        .is_some())
}

// All available FDB records must describe the same mounted cartridge,
// reserved home and geometry. A drive's source hint is not a reservation.
pub(in crate::managed_catalog::control) async fn mounted_home(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    logical: Option<Uuid>,
    map: &ElementAddressMap,
    assignment: Option<&crate::managed_catalog::control::TapeAssignment>,
) -> Result<Option<u16>> {
    match checked_home_address(
        tr,
        ns,
        serial,
        barcode,
        logical,
        HomeLocation::Drive {
            map,
            expected: None,
        },
        assignment,
    )
    .await
    {
        Err(error) if matches!(error.domain(), CatalogError::HomeConflict) => Ok(None),
        other => other,
    }
}

pub(in crate::managed_catalog) enum HomeLocation<'a> {
    // A plain MOVE or automatic recall may have a verified SVALID source
    // even before the library has recorded any home for this barcode.
    DriveSource {
        map: &'a ElementAddressMap,
        address: u16,
    },
    Drive {
        map: &'a ElementAddressMap,
        expected: Option<u16>,
    },
    Storage {
        map: Option<&'a ElementAddressMap>,
        address: u16,
        robot_only: bool,
    },
}

pub(in crate::managed_catalog) async fn checked_home_address(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
    logical: Option<Uuid>,
    location: HomeLocation<'_>,
    assignment: Option<&crate::managed_catalog::control::TapeAssignment>,
) -> Result<Option<u16>> {
    let shared = stored_home_record(tr, ns, serial, barcode, logical).await?;
    let original = moves::home_at(tr, ns, serial, barcode).await?;
    let (observed_map, observed, require_shared, source) = match location {
        HomeLocation::Drive { map, expected } => (Some(map), expected, false, None),
        HomeLocation::Storage {
            map,
            address,
            robot_only,
        } => (map, Some(address), robot_only, None),
        HomeLocation::DriveSource { map, address } => {
            (Some(map), Some(address), false, Some(address))
        }
    };
    let map = observed_map
        .or_else(|| shared.as_ref().map(|(_, map)| map))
        .or_else(|| original.as_ref().map(|plan| &plan.map));
    let native = checked_native_home(tr, ns, serial, barcode, assignment).await?;
    let Some(home) = shared
        .as_ref()
        .map(|(address, _)| *address)
        .or_else(|| original.as_ref().and_then(|p| p.home_address))
        .or(native)
        // The observed source cannot override a recorded claim.
        .or(source)
    else {
        if let Some(address) = observed {
            reverse_home_matches(tr, serial, address, barcode).await?;
        }
        return Ok(None);
    };
    if observed.is_some_and(|address| address != home)
        || shared.as_ref().is_some_and(|(_, saved)| Some(saved) != map)
        || original
            .as_ref()
            .is_some_and(|p| p.home_address != Some(home) || Some(&p.map) != map)
        || native.is_some_and(|address| address != home)
        || map.is_some_and(|map| {
            home.checked_sub(map.storage_start)
                .is_none_or(|slot| slot >= map.storage_count)
        })
    {
        return Err(CatalogError::HomeConflict);
    }
    // Only classify missing evidence after checking every recorded claim.
    // Another source cannot replace a missing reverse reservation.
    let reserved = reverse_home_matches(tr, serial, home, barcode).await?;
    if observed_map.is_none()
        || (shared.is_some() && !reserved)
        || (require_shared && shared.is_none())
    {
        return Ok(None);
    }
    Ok(Some(home))
}

pub(super) async fn stored_home_record(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    barcode: &str,
    logical: Option<Uuid>,
) -> Result<Option<(u16, ElementAddressMap)>> {
    checked_home(tr, namespace, serial, barcode, logical, false).await
}

pub(super) async fn intake_home(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    barcode: &str,
    logical: Option<Uuid>,
) -> Result<Option<(u16, ElementAddressMap)>> {
    checked_home(tr, namespace, serial, barcode, logical, true).await
}

async fn checked_home(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    barcode: &str,
    logical: Option<Uuid>,
    outside: bool,
) -> Result<Option<(u16, ElementAddressMap)>> {
    let Some(saved) = read::<MediaHistory>(tr, &barcode_key(serial, barcode)).await? else {
        return Ok(None);
    };
    if saved.namespace != namespace || saved.barcode != barcode {
        return Err(CatalogError::Corrupt("介质历史与命名空间或条码不符"));
    }
    if outside {
        if !saved.outside {
            return Err(CatalogError::HomeConflict);
        }
        if saved.logical_library != logical {
            return Err(CatalogError::IntakeLibraryMismatch);
        }
    }
    if saved.outside != outside || saved.logical_library != logical {
        return Err(CatalogError::HomeConflict);
    }
    Ok(Some((saved.home, saved.map)))
}

async fn reverse_home_matches(
    tr: &Transaction,
    serial: &str,
    home: u16,
    barcode: &str,
) -> Result<bool> {
    match read::<String>(tr, &home_key(serial, home))
        .await?
        .as_deref()
    {
        None => Ok(false),
        Some(owner) if owner != barcode => Err(CatalogError::HomeConflict),
        Some(_) => Ok(true),
    }
}

pub(in crate::managed_catalog) async fn require_home_for_barcode(
    tr: &Transaction,
    serial: &str,
    address: u16,
    barcode: Option<&str>,
) -> Result<()> {
    if let Some(saved) = read::<String>(tr, &home_key(serial, address)).await?
        && Some(saved.as_str()) != barcode
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}
