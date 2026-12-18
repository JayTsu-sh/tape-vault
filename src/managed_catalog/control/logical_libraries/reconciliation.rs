use super::*;
use std::collections::BTreeMap;

// The numeric address alone is not an identity: a changed start address can
// leave old addresses in range while changing their logical slot numbers.
fn layout(observation: &Value) -> Value {
    let mut drives: Vec<_> = observation["drives"]
        .as_array()
        .expect("validated drives")
        .iter()
        .map(|d| {
            (
                d["address"].as_u64().expect("validated address"),
                d["serial"].as_str().expect("validated serial").to_owned(),
            )
        })
        .collect();
    drives.sort();
    json!({"version":1,"slot_layout":observation["slot_layout"],
        "num_of_slots":observation["num_of_slots"],"num_of_ieslots":observation["num_of_ieslots"],"drives":drives})
}

fn scoped_layout_changed(
    original: &Value,
    current: &Value,
    resources: &LogicalLibraryResources,
) -> bool {
    let drive_row = |layout: &Value, serial: &str| {
        layout["drives"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|drive| drive[1] == serial)
            .and_then(|drive| drive[0].as_u64())
    };
    (!resources.storage_slots.is_empty()
        && (original["slot_layout"]["storage_start"] != current["slot_layout"]["storage_start"]
            || original["num_of_slots"] != current["num_of_slots"]))
        || (!resources.ie_slots.is_empty()
            && (original["slot_layout"]["ie_start"] != current["slot_layout"]["ie_start"]
                || original["num_of_ieslots"] != current["num_of_ieslots"]))
        || resources
            .drives
            .iter()
            .any(|id| drive_row(original, id) != drive_row(current, id))
}

pub(super) async fn establish_layout(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    observation: &Value,
) -> Result<()> {
    let key = at(ns, serial, b'B');
    let current = layout(observation);
    if let Some(raw) = tr.get(&key, false).await? {
        let original: Value =
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("原始元素布局损坏"))?;
        if original != current {
            return Err(CatalogError::Invalid("当前元素布局与原始布局不符"));
        }
    } else {
        // Never infer a baseline for an already configured legacy library.
        if !read_page(tr, &at(ns, serial, b'l'), None, 1, false)
            .await?
            .items
            .is_empty()
        {
            return Err(CatalogError::Invalid(
                "缺少可信的原始元素布局，须先受控核验",
            ));
        }
        tr.set(&key, current.to_string().as_bytes());
    }
    Ok(())
}

async fn definitions_at(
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

pub(super) async fn conflict_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Uuid,
) -> Result<Option<Value>> {
    let key = by_id(at(ns, serial, b'R'), logical);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    let row: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("逻辑带库对账记录损坏"))?;
    if row["detail"].as_str().is_none_or(str::is_empty) || row["operation"].is_null() {
        return Err(CatalogError::Corrupt("逻辑带库对账记录缺少原因或原操作"));
    }
    Ok(Some(row))
}

pub(super) async fn require_ready(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Uuid,
) -> Result<()> {
    if let Some(row) = conflict_at(tr, ns, serial, logical).await? {
        return Err(CatalogError::LogicalInventoryBlocked(
            row["detail"].as_str().expect("已校验对账原因").to_owned(),
        ));
    }
    Ok(())
}

fn proof_key(handoff: &LibraryHandoff) -> Vec<u8> {
    by_id(
        at(handoff.namespace, &handoff.library_serial, b'A'),
        handoff.operation,
    )
}

pub(in crate::managed_catalog) async fn require_acquire_reconciliation(
    tr: &Transaction,
    handoff: &LibraryHandoff,
) -> Result<()> {
    let ns = handoff.namespace;
    let serial = &handoff.library_serial;
    let prefix = at(ns, serial, b'l');
    if read_page(tr, &prefix, None, 1, false)
        .await?
        .items
        .is_empty()
    {
        return Ok(());
    }
    if tr.get(&proof_key(handoff), false).await?.as_deref()
        != Some(handoff.owner_epoch.to_be_bytes().as_slice())
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn reconcile_after_acquire(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: u64,
    observation: &Value,
) -> Result<()> {
    let handoff = management::handoff::read_at(tr, ns, serial, None).await?;
    let Some(handoff) = handoff else {
        return Ok(());
    };
    let blocked = at(ns, serial, b'R');
    match handoff.phase {
        LibraryHandoffPhase::Acquiring if handoff.owner_epoch == owner => {}
        LibraryHandoffPhase::Online => {}
        _ => return Ok(()),
    }
    if observation["slot_layout"].is_null() {
        if !requests::prefix_has_rows(tr, &at(ns, serial, b'l')).await? {
            return Ok(());
        }
        return Err(CatalogError::Incomplete);
    }
    let current = layout(observation);
    let layout_key = at(ns, serial, b'B');
    let mut original: Option<Value> = tr
        .get(&layout_key, false)
        .await?
        .map(|raw| serde_json::from_slice(&raw))
        .transpose()
        .map_err(|_| CatalogError::Corrupt("原始元素布局损坏"))?;
    if handoff.phase == LibraryHandoffPhase::Online
        && original.as_ref() == Some(&current)
        && !requests::prefix_has_rows(tr, &blocked).await?
    {
        return Ok(());
    }
    let definitions = definitions_at(tr, ns, serial).await?;
    if definitions.is_empty() {
        tr.clear_range(&blocked, &prefix_end(&blocked));
        return Ok(());
    }
    let actual = observed_resources(observation);
    // Qualify the previous owner's inventory against the activation receipt.
    // Pin that map before comparing the first acquire, where drives may have
    // moved while the library was released.
    if original.is_none()
        && handoff.phase == LibraryHandoffPhase::Acquiring
        && let Some(release) = handoff.release
        && let Some(release) = management::handoff::read_at(tr, ns, serial, Some(release)).await?
        && release.phase == LibraryHandoffPhase::Released
        && let (Some(previous), _) = library_observations::observations_at(tr, ns, serial).await?
        && previous["round"].as_u64() == Some(release.owner_epoch)
        && !previous["slot_layout"].is_null()
        && let Some(resources) = activation::original_activation_resources(tr, ns, serial).await?
    {
        let mut original_resources = observed_resources(&previous);
        original_resources.drives.sort_unstable();
        if original_resources == resources {
            let prior_layout = layout(&previous);
            tr.set(&layout_key, prior_layout.to_string().as_bytes());
            original = Some(prior_layout);
        }
    }
    let prefix = at(ns, serial, b'r');
    let mut claims = BTreeMap::new();
    let mut conflicts = BTreeMap::new();
    for record in &definitions {
        let layout_conflict = match &original {
            Some(layout) => scoped_layout_changed(layout, &current, &record.resources)
                .then_some("当前元素布局或驱动器身份与原始布局不符"),
            None => Some("缺少可信的原始元素布局，须先受控核验"),
        };
        if let Some(detail) = layout_conflict {
            conflicts.insert(record.id, detail.to_owned());
        }
        if ensure_subset(&record.resources, &actual).is_err() {
            conflicts.insert(record.id, "当前库存缺少已分配的驱动器或槽位".to_owned());
        }
        for key in resource_keys(&prefix, &record.resources) {
            if claims.insert(key, record.id).is_some() {
                return Err(CatalogError::Corrupt("逻辑带库对账发现重复资源归属"));
            }
        }
    }
    let drives: BTreeMap<_, _> = observation["drives"]
        .as_array()
        .expect("validated drives")
        .iter()
        .map(|row| {
            (
                row["address"].as_u64().expect("validated address") as u16,
                row["serial"].as_str().expect("validated serial"),
            )
        })
        .collect();
    for volume in observation["volumes"]
        .as_array()
        .expect("validated volumes")
    {
        let barcode = volume["barcode"].as_str().expect("validated barcode");
        let Some(assignment) = ManagedCatalog::verified_assignment(tr, serial, barcode).await?
        else {
            continue;
        };
        if assignment.namespace != ns {
            return Err(CatalogError::Corrupt("物理库库存中的磁带归属其他命名空间"));
        }
        let Some(expected) = pool_library_at(tr, ns, serial, assignment.pool_id).await? else {
            continue;
        };
        let address = volume["address"].as_u64().expect("validated address") as u16;
        let kind = volume["element_type"]
            .as_u64()
            .expect("validated element type");
        let key = match kind {
            2 => Some(slot_key(&prefix, b's', address)),
            3 => Some(slot_key(&prefix, b'i', address)),
            4 => drives
                .get(&address)
                .map(|serial| drive_key(&prefix, serial)),
            _ => None,
        };
        let mut actual = key.and_then(|key| claims.get(&key).copied());
        if actual.is_none() && kind == 3 {
            actual =
                management::shared_ie::observed_export_library_at(tr, ns, serial, address, barcode)
                    .await?;
        }
        if actual != Some(expected) {
            let detail = format!("磁带 {barcode} 位于池所属逻辑带库之外的元素 {address:#06x}");
            conflicts.entry(expected).or_insert_with(|| detail.clone());
            if let Some(actual) = actual {
                conflicts.entry(actual).or_insert(detail);
            }
        }

        let planned =
            ManagedCatalog::native_device_home_at(tr, ns, serial, barcode, Some(&assignment))
                .await?;
        let reported = if kind == 4 {
            volume["source_address"].as_u64().map(|value| value as u16)
        } else {
            None
        };
        if reported
            .zip(planned)
            .is_some_and(|(left, right)| left != right)
        {
            conflicts
                .entry(expected)
                .or_insert_with(|| format!("磁带 {barcode} 的驱动器来源与已登记 home 不符"));
        }
        for home in [planned, reported].into_iter().flatten() {
            let home_library = claims.get(&slot_key(&prefix, b's', home)).copied();
            if home_library != Some(expected) {
                let detail = format!("磁带 {barcode} 的 home {home:#06x} 不属于池的逻辑带库");
                conflicts.entry(expected).or_insert_with(|| detail.clone());
                if let Some(other) = home_library {
                    conflicts.entry(other).or_insert(detail);
                }
            }
        }
    }

    tr.clear_range(&blocked, &prefix_end(&blocked));
    let proof = proof_key(&handoff);
    for (logical, detail) in conflicts {
        let row = json!({"operation":handoff.operation,"observed_at":observation["observed_at"],"detail":detail}).to_string();
        tr.set(&by_id(blocked.clone(), logical), row.as_bytes());
        if handoff.phase == LibraryHandoffPhase::Acquiring {
            let original = by_id(proof.clone(), logical);
            if tr.get(&original, false).await?.is_none() {
                tr.set(&original, row.as_bytes());
            }
        }
    }
    if handoff.phase == LibraryHandoffPhase::Acquiring {
        tr.set(&proof, &owner.to_be_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_tracks_slot_indices_and_drive_identity() {
        let original = json!({"slot_layout":{"storage_start":1000,"ie_start":100},
            "num_of_slots":4,"num_of_ieslots":1,
            "drives":[{"address":1,"serial":"A"},{"address":2,"serial":"B"}]});
        let mut shifted = original.clone();
        shifted["slot_layout"]["storage_start"] = json!(999);
        shifted["num_of_slots"] = json!(5);
        assert_ne!(layout(&original), layout(&shifted));
        let mut swapped = original.clone();
        swapped["drives"][0]["serial"] = json!("B");
        swapped["drives"][1]["serial"] = json!("A");
        assert_ne!(layout(&original), layout(&swapped));
        let mut reordered = original.clone();
        reordered["drives"].as_array_mut().unwrap().reverse();
        assert_eq!(layout(&original), layout(&reordered));
    }
}
