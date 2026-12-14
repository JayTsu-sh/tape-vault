//! Freeze the exact shared-slot manifest during an explicitly authorized release.
use super::*;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SharedIeHandoffRequest {
    pub(crate) release: Uuid,
    pub(crate) layout_generation: Uuid,
    pub(crate) slots: BTreeMap<u16, Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct HandoffManifest {
    principal: Uuid,
    domain: Uuid,
    namespace: Uuid,
    request: SharedIeHandoffRequest,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    detailed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acquired: Option<Uuid>,
}

fn manifest_key(serial: &str, release: Uuid) -> Vec<u8> {
    physical_key(serial, b'M', release.as_bytes())
}

// Store each slot separately to keep a full 256-slot manifest below FDB value limits.
struct Assets {
    namespace: Uuid,
    layout: Uuid,
    slots: BTreeMap<u16, Uuid>,
    facts: BTreeMap<u16, Value>,
}

async fn already_released(tr: &Transaction, ns: Uuid, serial: &str, release: Uuid) -> Result<bool> {
    Ok(handoff::read_at(tr, ns, serial, None)
        .await?
        .is_some_and(|row| match row.phase {
            handoff::LibraryHandoffPhase::Releasing | handoff::LibraryHandoffPhase::Released => {
                row.operation == release
            }
            handoff::LibraryHandoffPhase::Acquiring | handoff::LibraryHandoffPhase::Blocked => {
                row.release == Some(release)
            }
            _ => false,
        }))
}

impl Assets {
    async fn snapshot(
        &self,
        tr: &Transaction,
        serial: &str,
        release: Uuid,
        create: bool,
        acquisition: Option<Uuid>,
    ) -> Result<()> {
        for (&address, fact) in &self.facts {
            let key = physical_key(
                serial,
                if acquisition.is_some() { 0x09 } else { 0x06 },
                &[
                    acquisition.unwrap_or(release).as_bytes().as_slice(),
                    &address.to_be_bytes(),
                ]
                .concat(),
            );
            if create {
                write(tr, &key, fact)?;
                continue;
            }
            let mut saved = read::<Value>(tr, &key)
                .await?
                .ok_or(CatalogError::OwnerFenced)?;
            if saved["case"].is_string() && saved["case"] == fact["case"]["case"] {
                // UUID-only snapshots are valid only inside a committed handoff.
                if !already_released(tr, self.namespace, serial, release).await? {
                    return Err(CatalogError::OwnerFenced);
                }
                saved["case"] = fact["case"].clone();
            }
            if saved != *fact {
                return Err(CatalogError::OwnerFenced);
            }
        }
        Ok(())
    }
}

async fn assets(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<Assets>> {
    let Some(layout) = layout_at(tr, serial).await? else {
        return Ok(None);
    };
    let mut slots = BTreeMap::new();
    let mut facts = BTreeMap::new();
    for &address in &layout.slots {
        let export = export_at_address(tr, serial, address).await?;
        let deposit = door::deposit_at(tr, serial, address).await?;
        let case = door::quarantine_at(tr, serial, address).await?;
        let claim = intake::waiting::snapshot(tr, ns, serial, address).await?;
        if layout.robot_only && export.is_some() {
            return Err(CatalogError::Invalid(
                "纯机械共享 I/E 须先收回全部原交接再交还整库",
            ));
        }
        if export.as_ref().is_some_and(|r| {
            matches!(
                r.phase,
                SharedExportPhase::Reserved | SharedExportPhase::Moving { .. }
            )
        }) || (export.is_some() && deposit.is_some())
            || claim.as_ref().is_some_and(|wait| {
                !wait.matches_handoff(layout.generation, export.as_ref(), deposit.as_ref())
            })
        {
            return Err(CatalogError::PoolBusy);
        }
        if let Some(id) = export
            .as_ref()
            .map(|r| r.binding.operation)
            .or_else(|| deposit.as_ref().map(|d| d.generation))
            .or_else(|| case.as_ref().map(|record| record.case))
        {
            slots.insert(address, id);
            facts.insert(
                address,
                json!({"export":export,"deposit":deposit,"case":case,"claim":claim}),
            );
        }
    }
    Ok(Some(Assets {
        namespace: ns,
        layout: layout.generation,
        slots,
        facts,
    }))
}

pub(in crate::managed_catalog::control) async fn require_handoff_manifest_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    release: Uuid,
) -> Result<()> {
    let Some(current) = assets(tr, ns, serial).await? else {
        return Ok(());
    };
    let saved = read::<HandoffManifest>(tr, &manifest_key(serial, release)).await?;
    if current.slots.is_empty() && saved.is_none() {
        return Ok(());
    }
    if let Some(saved) = saved
        && saved.namespace == ns
        && saved.request.release == release
        && saved.request.layout_generation == current.layout
        && saved.request.slots == current.slots
        && !saved.principal.is_nil()
    {
        require_management_domain(tr, saved.domain).await?;
        if saved.detailed {
            if let Some(acquisition) = saved.acquired {
                let row = handoff::read_at(tr, ns, serial, None)
                    .await?
                    .ok_or(CatalogError::OwnerFenced)?;
                if row.release != Some(release)
                    || row.operation != acquisition
                    || !matches!(
                        row.phase,
                        handoff::LibraryHandoffPhase::Acquiring
                            | handoff::LibraryHandoffPhase::Blocked
                    )
                {
                    return Err(CatalogError::OwnerFenced);
                }
            }
            current
                .snapshot(tr, serial, release, false, saved.acquired)
                .await?;
        } else {
            // An upgrade may encounter a release already committed with a compact manifest.
            // Never authorize a new release using a legacy snapshot.
            let active = already_released(tr, ns, serial, release).await?;
            if !active {
                return Err(CatalogError::OwnerFenced);
            }
        }
        return Ok(());
    }
    Err(CatalogError::LibraryHandoffBusy(
        current.slots.into_values().collect(),
    ))
}

pub(in crate::managed_catalog::control) async fn reconcile_handoff_manifest_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    release: Uuid,
    acquisition: Uuid,
) -> Result<()> {
    let Some(mut saved) = read::<HandoffManifest>(tr, &manifest_key(serial, release)).await? else {
        return Ok(());
    };
    require_handoff_manifest_at(tr, ns, serial, release).await?;
    if saved.acquired == Some(acquisition) {
        return Ok(());
    }
    for (&address, &generation) in &saved.request.slots {
        intake::waiting::end_on_handoff(tr, ns, serial, address, generation).await?;
        let case =
            door::isolate_after_handoff(tr, serial, address, saved.request.layout_generation)
                .await?;
        if let Some(mut record) = export_at_address(tr, serial, address).await? {
            if record.binding.operation != generation || record.binding.namespace != ns {
                return Err(CatalogError::OwnerFenced);
            }
            record.phase = SharedExportPhase::NeedsReconciliation { door: case };
            save_export(tr, serial, &record)?;
        } else if door::deposit_at(tr, serial, address).await?.is_some() {
            door::quarantine_deposit_at(tr, serial, address, generation).await?;
        }
    }
    // Later device acquisition steps must see the quarantined state, while the
    // original release evidence remains immutable.
    let after = assets(tr, ns, serial)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    saved.acquired = Some(acquisition);
    saved.detailed = true;
    after
        .snapshot(tr, serial, release, true, Some(acquisition))
        .await?;
    write(tr, &manifest_key(serial, release), &saved)
}

impl ManagedCatalog {
    pub(crate) async fn prepare_shared_ie_handoff(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        principal: Uuid,
        request: &SharedIeHandoffRequest,
    ) -> Result<Value> {
        if request.release.is_nil()
            || request.layout_generation.is_nil()
            || request.slots.len() > 256
            || request.slots.values().any(Uuid::is_nil)
        {
            return Err(CatalogError::Invalid("共享 I/E 交还清单身份无效"));
        }
        self.db.run(|tr, _| async move {
            requests::retry_result(async {
                require_management_domain(&tr, domain).await?;
                let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                let key = manifest_key(serial, request.release);
                if let Some(original) = read::<HandoffManifest>(&tr, &key).await? {
                    if original.namespace != ns || original.domain != domain || original.principal != principal
                        || original.request != *request {
                        return Err(CatalogError::IdempotencyMismatch);
                    }
                    require_handoff_manifest_at(&tr,ns,serial,request.release).await?;
                } else {
                    handoff::drive::require_admitting(&tr, ns, serial).await?;
                    if moves::pending_at(&tr, ns, serial).await?.is_some() {
                        return Err(CatalogError::PoolBusy);
                    }
                    let Some(items) = assets(&tr,ns, serial).await? else {
                        return Err(CatalogError::Incomplete);
                    };
                    if items.layout != request.layout_generation || items.slots != request.slots {
                        return Err(CatalogError::OwnerFenced);
                    }
                    items.snapshot(&tr,serial,request.release,true,None).await?;
                    let manifest=HandoffManifest {acquired:None,detailed:true,principal,domain,namespace:ns,request:request.clone()};
                    write(&tr, &key, &manifest)?;
                }
                Ok(json!({"release":request.release,"layout_generation":request.layout_generation,
                    "slots":request.slots,"state":"prepared"}))
            }.await.map_err(notifications::atomic_error))
        }).await?
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn verify_legacy_release_snapshot(
        &self,
        ns: Uuid,
        serial: &str,
        release: Uuid,
        active: bool,
    ) {
        // Keep the simulated downgrade transaction-local so normal acquire still tests detailed evidence.
        let tr = self.db.create_trx().unwrap();
        let key = manifest_key(serial, release);
        let mut manifest = read::<HandoffManifest>(&tr, &key).await.unwrap().unwrap();
        // A detailed snapshot from before full quarantine evidence stored
        // only the case UUID. Test it without altering the committed manifest.
        let address = *manifest.request.slots.keys().next().unwrap();
        let slot_key = physical_key(
            serial,
            0x06,
            &[release.as_bytes().as_slice(), &address.to_be_bytes()].concat(),
        );
        let mut old = read::<Value>(&tr, &slot_key).await.unwrap().unwrap();
        assert!(old["case"]["case"].is_string());
        old["case"] = old["case"]["case"].clone();
        write(&tr, &slot_key, &old).unwrap();
        assert_eq!(
            require_handoff_manifest_at(&tr, ns, serial, release)
                .await
                .is_ok(),
            active
        );
        manifest.detailed = false;
        write(&tr, &key, &manifest).unwrap();
        assert_eq!(
            require_handoff_manifest_at(&tr, ns, serial, release)
                .await
                .is_ok(),
            active
        );
    }
}
