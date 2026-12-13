//! Retain the logical ownership and storage home of media that can leave the library.

use super::*;
mod review;
pub(crate) use review::HistoryReview;
pub(super) use review::revision;

fn identity_key(identity: Uuid) -> Vec<u8> {
    [PREFIX, b"shared-ie/identity/1/", identity.as_bytes()].concat()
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

pub(super) async fn check_robot_identity(
    tr: &Transaction,
    serial: &str,
    barcode: &str,
    identity: Option<Uuid>,
    bind: bool,
) -> Result<()> {
    if let Some(id) = identity.filter(|id| !id.is_nil()) {
        check_identity(tr, serial, barcode, id, bind).await?;
    } else if identity.is_some()
        || tr
            .get(&physical_key(serial, 0x01, barcode.as_bytes()), false)
            .await?
            .is_some()
        || review::has_revision(tr, serial, barcode).await?
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

fn coverage_key(serial: &str) -> Vec<u8> {
    physical_key(serial, b'F', &[])
}

fn barcode_key(serial: &str, barcode: &str) -> Vec<u8> {
    physical_key(serial, b'H', barcode.as_bytes())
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
        && (saved.namespace != export.namespace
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

pub(super) async fn require_home(
    tr: &Transaction,
    serial: &str,
    export: &SharedExport,
) -> Result<()> {
    existing(tr, serial, export).await?;
    Ok(())
}

pub(super) async fn record(tr: &Transaction, serial: &str, export: &SharedExport) -> Result<()> {
    if existing(tr, serial, export).await?.is_some() {
        return Ok(());
    }
    let home = export
        .plan
        .home_address
        .ok_or(CatalogError::Corrupt("共享出库无 home"))?;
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
        },
    )
    .await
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
        if occupied.as_deref() != Some(saved.barcode.as_str())
            || current.home != saved.home
            || current.namespace != saved.namespace
            || current.logical_library != saved.logical_library
            || current.map != saved.map
        {
            return Err(CatalogError::Invalid("介质历史清单与已登记归属冲突"));
        }
        return Ok(());
    }
    if occupied.is_some() {
        return Err(CatalogError::Invalid("历史清单的 home 已有介质绑定"));
    }
    write(tr, &barcode_key(serial, &saved.barcode), &saved)?;
    write(tr, &home_key(serial, saved.home), &saved.barcode)?;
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
    let mut homes = BTreeSet::new();
    for entry in entries.iter() {
        validate_barcode(&entry.barcode)?;
        if entry.logical_library.is_some_and(|id| id.is_nil()) || !homes.insert(entry.home) {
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
        if logical_libraries::storage_library_at(tr, ns, serial, entry.home)
            .await?
            .map(|(logical, _)| logical)
            != entry.logical_library
            || entry.logical_library.is_some() != partitioned
        {
            return Err(CatalogError::Invalid("历史清单的 home 不属于原逻辑带库"));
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

pub(super) async fn verified_home(
    tr: &Transaction,
    namespace: Uuid,
    serial: &str,
    barcode: &str,
    logical: Option<Uuid>,
) -> Result<Option<(u16, ElementAddressMap)>> {
    let Some(saved) = read::<MediaHistory>(tr, &barcode_key(serial, barcode)).await? else {
        return Ok(None);
    };
    if saved.barcode != barcode
        || saved.namespace != namespace
        || saved.logical_library != logical
        || read::<String>(tr, &home_key(serial, saved.home))
            .await?
            .as_deref()
            != Some(barcode)
    {
        return Err(CatalogError::Invalid(
            "入库目标与介质的原逻辑库和 home 不符",
        ));
    }
    Ok(Some((saved.home, saved.map)))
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
