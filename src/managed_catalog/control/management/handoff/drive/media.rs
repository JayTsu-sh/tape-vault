//! Frozen loaded-volume scope and durable LTFS proof for library handoff.
use super::*;
use std::collections::BTreeMap;

type Inventory = BTreeMap<String, Option<String>>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Loaded {
    volume: Uuid,
    barcode: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    loaded: Option<Loaded>,
    proof: Option<Proof>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    claim: DeviceClaim,
    index: Option<Vec<u8>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    changer: DeviceClaim,
    slots: BTreeMap<String, Slot>,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
struct ProofAttempt {
    claim: DeviceClaim,
    id: Uuid,
}

fn proof_attempt_key(ns: Uuid, serial: &str, operation: Uuid, device: &str) -> Vec<u8> {
    let mut key = library_prefix(ns, serial, b'E');
    key.push(b'j');
    key.extend_from_slice(operation.as_bytes());
    append_component(&mut key, device.as_bytes());
    key
}

async fn begin_proof_at(tr: &Transaction, key: &[u8], attempt: ProofAttempt) -> Result<()> {
    if let Some(original) = load::<ProofAttempt>(tr, key).await?
        && original.claim == attempt.claim
        && original.id != attempt.id
    {
        return Err(CatalogError::ReleaseProofAttemptUnresolved(original.id));
    }
    // The caller already checked the settled device claim. A newer settled
    // claim can replace the old attempt after the normal ownership fence.
    write(tr, key, &attempt)
}

fn key(ns: Uuid, serial: &str, operation: Uuid) -> Vec<u8> {
    let mut key = library_prefix(ns, serial, b'E');
    key.push(b'i');
    key.extend_from_slice(operation.as_bytes());
    key
}

async fn current_drive(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
) -> Result<Option<(DeviceClaim, Option<Uuid>)>> {
    let Some(owner) =
        drive_ownership::current(tr, &drive_ownership::owner_key(ns, serial, device)).await?
    else {
        return Ok(None);
    };
    let volume = match owner.phase {
        Phase::Idle => None,
        Phase::Reading { volume } if !owner.identity_wait => Some(volume),
        _ => return Err(CatalogError::PoolBusy),
    };
    Ok(Some((owner.claim, volume)))
}

async fn require_slot(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    slot: &Slot,
    volume: Option<Uuid>,
) -> Result<Option<ActiveIndexIdentity>> {
    match (&slot.loaded, volume) {
        (None, None) => Ok(None),
        (Some(loaded), Some(volume)) if loaded.volume == volume => {
            let placement = control::verified_placement(tr, volume)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if placement.namespace != ns
                || placement.library_serial != serial
                || placement.barcode != loaded.barcode
            {
                return Err(CatalogError::OwnerFenced);
            }
            let assignment = ManagedCatalog::verified_assignment(tr, serial, &loaded.barcode)
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if assignment.volume_id != Some(volume) {
                return Err(CatalogError::OwnerFenced);
            }
            Ok(Some(
                active_volume::observed_at(tr, serial, volume).await?.1,
            ))
        }
        _ => Err(CatalogError::OwnerFenced),
    }
}

pub(super) enum Progress {
    Pending(Option<DeviceReleaseWork>),
    Complete,
}

pub(super) async fn progress_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    row: &LibraryHandoff,
    device: &str,
    claim: Option<DeviceClaim>,
    attempt: Uuid,
) -> Result<Progress> {
    let changer = recall::settled_release_claim(tr, ns, serial).await?;
    let scope = load::<Scope>(tr, &key(ns, serial, row.operation)).await?;
    if scope.as_ref().map(|scope| scope.changer) != changer || scope.is_none() {
        if let Some(claim) = claim.filter(|claim| device == serial && Some(*claim) == changer) {
            begin_proof_at(
                tr,
                &proof_attempt_key(ns, serial, row.operation, device),
                ProofAttempt { claim, id: attempt },
            )
            .await?;
            let drives = row
                .devices
                .iter()
                .filter(|id| *id != serial)
                .cloned()
                .collect();
            return Ok(Progress::Pending(Some(
                DeviceReleaseWork::InspectInventory { drives, attempt },
            )));
        }
        return Ok(Progress::Pending(None));
    }
    let scope = scope.expect("checked range");
    if !row
        .devices
        .iter()
        .filter(|id| *id != serial)
        .eq(scope.slots.keys())
    {
        return Err(CatalogError::Corrupt("交还介质范围与原设备清单不符"));
    }
    let mut complete = true;
    let mut work = None;
    for (drive, slot) in &scope.slots {
        let Some((current, volume)) = current_drive(tr, ns, serial, drive).await? else {
            complete = false;
            continue;
        };
        let target = require_slot(tr, ns, serial, slot, volume).await?;
        if let Some(volume) = volume {
            match volume_write_binding::require_deferred_release_at(tr, ns, volume).await {
                Ok(()) => {}
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => {
                    complete = false;
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        let saved = slot.proof.as_ref().filter(|proof| proof.claim == current);
        if let Some(saved) = saved {
            let index = saved
                .index
                .as_deref()
                .map(|raw| {
                    active_volume::decode_index(volume.ok_or(CatalogError::Incomplete)?, raw)
                })
                .transpose()?;
            if index == target {
                continue;
            }
        }
        complete = false;
        if drive == device && claim == Some(current) {
            begin_proof_at(
                tr,
                &proof_attempt_key(ns, serial, row.operation, device),
                ProofAttempt {
                    claim: current,
                    id: attempt,
                },
            )
            .await?;
            work = Some(DeviceReleaseWork::VerifyMedia {
                index: target,
                changer: scope.changer,
                attempt,
            });
        }
    }
    if complete {
        Ok(Progress::Complete)
    } else {
        Ok(Progress::Pending(work))
    }
}

pub(super) async fn require_sealed_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    row: &LibraryHandoff,
) -> Result<()> {
    if !row.media_proof_required {
        return Err(CatalogError::Incomplete);
    }
    let scope = load::<Scope>(tr, &key(ns, serial, row.operation))
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if !row
        .devices
        .iter()
        .filter(|id| *id != serial)
        .eq(scope.slots.keys())
    {
        return Err(CatalogError::Incomplete);
    }
    scope.changer.validate()?;
    for slot in scope.slots.values() {
        let proof = slot.proof.as_ref().ok_or(CatalogError::Incomplete)?;
        proof.claim.validate()?;
        match (&slot.loaded, &proof.index) {
            (None, None) => {}
            (Some(loaded), Some(raw))
                if !active_volume::decode_index(loaded.volume, raw)?.incremental => {}
            _ => return Err(CatalogError::Incomplete),
        }
    }
    Ok(())
}

async fn active_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    operation: Uuid,
) -> Result<(Uuid, LibraryHandoff)> {
    let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
    require_unsealed(tr, ns, serial).await?;
    let row = read_at(tr, ns, serial, None)
        .await?
        .filter(|row| row.operation == operation && row.phase == LibraryHandoffPhase::Releasing)
        .ok_or(CatalogError::OwnerFenced)?;
    Ok((ns, row))
}

pub(in crate::managed_catalog) async fn release_checkpoint_scoped_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Uuid,
) -> Result<bool> {
    let Some(row) = read_at(tr, ns, serial, None)
        .await?
        .filter(|row| row.phase == LibraryHandoffPhase::Releasing)
    else {
        return Ok(true);
    };
    let Some(scope) = load::<Scope>(tr, &key(ns, serial, row.operation)).await? else {
        return Ok(false);
    };
    if !row.media_proof_required
        || recall::settled_release_claim(tr, ns, serial).await? != Some(scope.changer)
    {
        return Ok(false);
    }
    Ok(scope.slots.values().any(|slot| {
        slot.loaded
            .as_ref()
            .is_some_and(|loaded| loaded.volume == volume)
    }))
}

pub(in crate::managed_catalog) async fn release_loaded_index_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    row: &LibraryHandoff,
    owner: &crate::managed_catalog::DriveReadOwner,
) -> Result<Option<ActiveIndexIdentity>> {
    let Some(scope) = load::<Scope>(tr, &key(ns, serial, row.operation)).await? else {
        return Ok(None);
    };
    if !row.media_proof_required
        || recall::settled_release_claim(tr, ns, serial).await? != Some(scope.changer)
    {
        return Ok(None);
    }
    require_unsealed(tr, ns, serial).await?;
    let slot = scope
        .slots
        .get(&owner.drive)
        .ok_or(CatalogError::OwnerFenced)?;
    if current_drive(tr, ns, serial, &owner.drive).await? != Some((owner.claim, Some(owner.volume)))
    {
        return Err(CatalogError::OwnerFenced);
    }
    require_slot(tr, ns, serial, slot, Some(owner.volume)).await
}

impl ManagedCatalog {
    pub(crate) async fn finish_release_proof_attempt(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        device: &str,
        claim: DeviceClaim,
        attempt: Uuid,
    ) -> Result<()> {
        let key = proof_attempt_key(route.route.namespace, serial, operation, device);
        self.db
            .run(|tr, _| {
                let key = &key;
                async move {
                    requests::retry_result(
                        async {
                            if load::<ProofAttempt>(&tr, key).await?
                                == Some(ProofAttempt { claim, id: attempt })
                            {
                                tr.clear(key);
                            }
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await?
    }

    pub(crate) async fn release_media_needs_checkpoint(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &crate::managed_catalog::DriveReadOwner,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(row) = read_at(&tr, ns, serial, None)
            .await?
            .filter(|row| row.phase == LibraryHandoffPhase::Releasing)
        else {
            return Ok(false);
        };
        if release_loaded_index_at(&tr, ns, serial, &row, owner)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        Ok(active_volume::deferred_ip_debt_at(&tr, owner.volume)
            .await?
            .is_some())
    }

    pub(crate) async fn record_release_blocker(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        detail: &str,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let mut row = read_at(&tr, ns, serial, None)
                            .await?
                            .filter(|row| {
                                row.operation == operation
                                    && row.phase == LibraryHandoffPhase::Releasing
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if row.detail.as_deref() != Some(detail) {
                            row.detail = Some(detail.to_owned());
                            save(&tr, &row);
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn require_release_media_authority(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        device: &str,
        claim: DeviceClaim,
        inventory_claim: Option<DeviceClaim>,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let (ns, row) = active_at(&tr, serial, route, operation).await?;
        if !row.devices.iter().any(|id| id == device) {
            return Err(CatalogError::OwnerFenced);
        }
        let owner = if device == serial {
            recall::settled_release_claim(&tr, ns, serial).await?
        } else {
            let current = current_drive(&tr, ns, serial, device).await?;
            let scope = load::<Scope>(&tr, &key(ns, serial, operation))
                .await?
                .ok_or(CatalogError::Incomplete)?;
            if inventory_claim != Some(scope.changer)
                || recall::settled_release_claim(&tr, ns, serial).await? != inventory_claim
            {
                return Err(CatalogError::OwnerFenced);
            }
            let slot = scope.slots.get(device).ok_or(CatalogError::OwnerFenced)?;
            if let Some((_, volume)) = current {
                require_slot(&tr, ns, serial, slot, volume).await?;
            }
            current.map(|(claim, _)| claim)
        };
        if owner != Some(claim) {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }

    pub(crate) async fn seal_release_inventory(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        claim: DeviceClaim,
        inventory: &Inventory,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let (ns, mut row) = active_at(&tr, serial, route, operation).await?;
                        if recall::settled_release_claim(&tr, ns, serial).await? != Some(claim)
                            || !row
                                .devices
                                .iter()
                                .filter(|id| *id != serial)
                                .eq(inventory.keys())
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_idle_at(&tr, ns, serial, Some(operation)).await?;
                        let key = key(ns, serial, operation);
                        let mut scope = match load::<Scope>(&tr, &key).await? {
                            Some(scope) => scope,
                            None => {
                                let mut slots = BTreeMap::new();
                                for (drive, barcode) in inventory {
                                    // Inventory may seal during a drive takeover.
                                    // Only the proof step needs a verified current owner.
                                    let volume = drive_ownership::current(
                                        &tr,
                                        &drive_ownership::owner_key(ns, serial, drive),
                                    )
                                    .await?
                                    .and_then(|record| record.loaded_volume());
                                    let loaded = match (barcode, volume) {
                                        (None, None) => None,
                                        (Some(barcode), Some(volume)) => Some(Loaded {
                                            volume,
                                            barcode: barcode.clone(),
                                        }),
                                        _ => return Err(CatalogError::Incomplete),
                                    };
                                    let slot = Slot {
                                        loaded,
                                        proof: None,
                                    };
                                    require_slot(&tr, ns, serial, &slot, volume).await?;
                                    slots.insert(drive.clone(), slot);
                                }
                                Scope {
                                    changer: claim,
                                    slots,
                                }
                            }
                        };
                        if !scope
                            .slots
                            .iter()
                            .map(|(drive, slot)| {
                                (drive, slot.loaded.as_ref().map(|loaded| &loaded.barcode))
                            })
                            .eq(inventory
                                .iter()
                                .map(|(drive, barcode)| (drive, barcode.as_ref())))
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if scope.changer != claim {
                            scope.changer = claim;
                            for slot in scope.slots.values_mut() {
                                slot.proof = None;
                            }
                        }
                        write(&tr, &key, &scope)?;
                        row.detail = Some("已封存装载范围，等待各驱动器核验完整 LTFS 索引".into());
                        save(&tr, &row);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_release_media(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        drive: &str,
        claim: DeviceClaim,
        inventory_claim: DeviceClaim,
        proof: Option<ActiveIndexIdentity>,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let (ns, mut row) = active_at(&tr, serial, route, operation).await?;
                        let key = key(ns, serial, operation);
                        let mut scope = load::<Scope>(&tr, &key)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        if scope.changer != inventory_claim
                            || recall::settled_release_claim(&tr, ns, serial).await?
                                != Some(inventory_claim)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let slot = scope
                            .slots
                            .get_mut(drive)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let (_, volume) = current_drive(&tr, ns, serial, drive)
                            .await?
                            .filter(|(owner, _)| *owner == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if proof.is_some_and(|index| index.incremental)
                            || require_slot(&tr, ns, serial, slot, volume).await? != proof
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        if let Some(volume) = volume {
                            volume_write_binding::require_deferred_release_at(&tr, ns, volume)
                                .await?;
                        }
                        slot.proof = Some(Proof {
                            claim,
                            index: proof.map(|index| {
                                let mut bytes = Vec::new();
                                active_volume::encode_index(&mut bytes, index);
                                bytes
                            }),
                        });
                        write(&tr, &key, &scope)?;
                        let verified = scope
                            .slots
                            .values()
                            .filter(|slot| slot.proof.is_some())
                            .count();
                        row.detail = Some(format!(
                            "已取得驱动器介质证明 {verified}/{}，封存前仍需复核当前执行权",
                            scope.slots.len()
                        ));
                        save(&tr, &row);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn fixture_release_index(
        &self,
        serial: &str,
        construct: crate::ltfs::volume::CommittedIndexConstruct,
    ) {
        let scan = VolumeScan {
            generation: construct.generation,
            id: Uuid::new_v4(),
        };
        let volume = construct.volume_uuid;
        let source =
            crate::ltfs::recovery::IndexSourceIdentity::new(construct, Vec::new()).unwrap();
        let tr = self.db.create_trx().unwrap();
        tr.set(
            &ready_volume_key(volume),
            &encode_ready_volume(scan, serial),
        );
        tr.set(
            &source_key(volume, scan.id),
            &index_evidence::encode_source(&source, 1),
        );
        tr.commit().await.unwrap();
    }
}
