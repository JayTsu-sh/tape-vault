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
}

fn manifest_key(serial: &str, release: Uuid) -> Vec<u8> {
    physical_key(serial, b'M', release.as_bytes())
}

async fn assets(tr: &Transaction, serial: &str) -> Result<Option<(Uuid, BTreeMap<u16, Uuid>)>> {
    let Some(layout) = layout_at(tr, serial).await? else {
        return Ok(None);
    };
    let mut held = BTreeMap::new();
    for &address in layout.slots.keys() {
        if let Some(record) = export_at_address(tr, serial, address).await? {
            if matches!(
                record.phase,
                SharedExportPhase::Reserved | SharedExportPhase::Moving { .. }
            ) {
                return Err(CatalogError::PoolBusy);
            }
            held.insert(address, record.binding.operation);
        } else if let Some(deposit) = door::deposit_at(tr, serial, address).await? {
            held.insert(address, deposit.generation);
        } else if let Some(case) = door::quarantine_case_at(tr, serial, address).await? {
            held.insert(address, case);
        }
    }
    Ok(Some((layout.generation, held)))
}

pub(in crate::managed_catalog::control) async fn require_handoff_manifest_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    release: Uuid,
) -> Result<()> {
    let Some((layout, current)) = assets(tr, serial).await? else {
        return Ok(());
    };
    let saved = read::<HandoffManifest>(tr, &manifest_key(serial, release)).await?;
    if current.is_empty() && saved.is_none() {
        return Ok(());
    }
    if let Some(saved) = saved
        && saved.namespace == ns
        && saved.request.release == release
        && saved.request.layout_generation == layout
        && saved.request.slots == current
        && !saved.principal.is_nil()
    {
        require_management_domain(tr, saved.domain).await?;
        return Ok(());
    }
    Err(CatalogError::LibraryHandoffBusy(
        current.into_values().collect(),
    ))
}

pub(in crate::managed_catalog::control) async fn reconcile_handoff_manifest_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    release: Uuid,
    _acquisition: Uuid,
) -> Result<()> {
    let Some(saved) = read::<HandoffManifest>(tr, &manifest_key(serial, release)).await? else {
        return Ok(());
    };
    require_handoff_manifest_at(tr, ns, serial, release).await?;
    for (&address, &generation) in &saved.request.slots {
        if let Some(mut record) = export_at_address(tr, serial, address).await? {
            if record.binding.operation != generation || record.binding.namespace != ns {
                return Err(CatalogError::OwnerFenced);
            }
            let case = door::isolate(tr, serial, address, saved.request.layout_generation).await?;
            record.phase = SharedExportPhase::NeedsReconciliation { door: case };
            save_export(tr, serial, &record)?;
        } else if door::deposit_at(tr, serial, address).await?.is_some() {
            door::quarantine_deposit_at(tr, serial, address, generation).await?;
            door::isolate(tr, serial, address, saved.request.layout_generation).await?;
        }
    }
    Ok(())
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
                } else {
                    handoff::drive::require_admitting(&tr, ns, serial).await?;
                    if moves::pending_at(&tr, ns, serial).await?.is_some() {
                        return Err(CatalogError::PoolBusy);
                    }
                    let Some((layout, items)) = assets(&tr, serial).await? else {
                        return Err(CatalogError::Incomplete);
                    };
                    if layout != request.layout_generation || items != request.slots {
                        return Err(CatalogError::OwnerFenced);
                    }
                    write(&tr, &key, &HandoffManifest {principal,domain,namespace:ns,request:request.clone()})?;
                }
                Ok(json!({"release":request.release,"layout_generation":request.layout_generation,
                    "slots":request.slots,"state":"prepared"}))
            }.await.map_err(notifications::atomic_error))
        }).await?
    }
}
