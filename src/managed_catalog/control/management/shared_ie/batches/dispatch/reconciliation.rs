//! An independent controller attestation can settle an export whose arrival was never published.
use super::*;
use library_observations::{ExportPickupInventory, export_pickup_inventory_at};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    PickedUp,
    PickedUpAndDeposited,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportPickupReconciliation {
    request_id: Uuid,
    address: u16,
    original_generation: Uuid,
    command: Uuid,
    evidence_id: Uuid,
    outcome: Outcome,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportPickupEvidence {
    library_serial: String,
    namespace: Uuid,
    logical_library: Option<Uuid>,
    layout: Uuid,
    request: ExportPickupReconciliation,
    original_owner: DeviceClaim,
    plan: MovePlan,
    original_media_identity: Uuid,
    inventory: ExportPickupInventory,
}

pub(crate) enum ExportPickupPreview {
    Pending(Box<ExportPickupEvidence>),
    Settled(Value),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    domain: Uuid,
    principal: Uuid,
    evidence: ExportPickupEvidence,
    response: Value,
}

async fn original_receipt(
    tr: &Transaction,
    domain: Uuid,
    principal: Uuid,
    ns: Uuid,
    serial: &str,
    input: &ExportPickupReconciliation,
) -> Result<Option<Value>> {
    let Some(receipt) =
        read::<Receipt>(tr, &physical_key(serial, b'W', input.request_id.as_bytes())).await?
    else {
        return Ok(None);
    };
    if receipt.domain != domain
        || receipt.principal != principal
        || receipt.evidence.namespace != ns
        || receipt.evidence.request != *input
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    Ok(Some(receipt.response))
}

async fn evidence_at(
    tr: &Transaction,
    domain: Uuid,
    ns: Uuid,
    serial: &str,
    input: &ExportPickupReconciliation,
) -> Result<(ExportDispatch, ExportRecord, ExportPickupEvidence)> {
    let gate = dispatch_at(tr, ns, serial)
        .await?
        .filter(|gate| {
            !gate.robot_only
                && gate.domain() == domain
                && gate.name() == input.original_generation
                && gate.phase
                    == (DispatchPhase::Moving {
                        command: input.command,
                    })
                && gate.binding.plan.destination.address == input.address
        })
        .ok_or(CatalogError::OwnerFenced)?;
    let binding = &gate.binding;
    let record = require_reservation(tr, serial, binding).await?;
    if record.phase
        != (SharedExportPhase::Moving {
            command: input.command,
        })
    {
        return Err(CatalogError::OwnerFenced);
    }
    require_layout_slot(tr, serial, binding).await?;
    if door::deposit_at(tr, serial, input.address).await?.is_some()
        || door::quarantine_case_at(tr, serial, input.address)
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    let original_media_identity = record
        .media_identity
        .ok_or(CatalogError::Invalid("原出库缺少独立的实物身份"))?;
    let inventory = export_pickup_inventory_at(tr, ns, serial, &binding.plan).await?;
    if inventory
        .medium
        .as_ref()
        .is_some_and(|medium| medium.identity == original_media_identity)
        || inventory.medium.is_some() != (input.outcome == Outcome::PickedUpAndDeposited)
    {
        return Err(CatalogError::Invalid("当前槽库存与所申请的取放结论不符"));
    }
    let evidence = ExportPickupEvidence {
        library_serial: serial.to_owned(),
        namespace: ns,
        logical_library: binding.logical_library,
        layout: binding.layout,
        original_owner: gate.claim,
        plan: binding.plan.clone(),
        original_media_identity,
        request: input.clone(),
        inventory,
    };
    Ok((gate, record, evidence))
}

impl ManagedCatalog {
    pub(crate) async fn preview_export_pickup_reconciliation(
        &self,
        domain: Uuid,
        principal: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        input: &ExportPickupReconciliation,
    ) -> Result<ExportPickupPreview> {
        if [
            input.request_id,
            input.command,
            input.original_generation,
            input.evidence_id,
        ]
        .iter()
        .any(Uuid::is_nil)
        {
            return Err(CatalogError::Invalid("原出库取放核对标识无效"));
        }
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(saved) = original_receipt(&tr, domain, principal, ns, serial, input).await? {
            return Ok(ExportPickupPreview::Settled(saved));
        }
        let (_, _, evidence) = evidence_at(&tr, domain, ns, serial, input).await?;
        Ok(ExportPickupPreview::Pending(Box::new(evidence)))
    }

    pub(crate) async fn settle_export_pickup_reconciliation(
        &self,
        domain: Uuid,
        principal: Uuid,
        route: ActiveLibraryRoute,
        attested: &ExportPickupEvidence,
    ) -> Result<Value> {
        let serial = &attested.library_serial;
        let input = &attested.request;
        let new_deposit = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(saved) =
                            original_receipt(&tr, domain, principal, ns, serial, input).await?
                        {
                            return Ok(saved);
                        }
                        let consumed = physical_key(serial, b'E', input.evidence_id.as_bytes());
                        if tr.get(&consumed, false).await?.is_some() {
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        let (gate, mut record, fresh) =
                            evidence_at(&tr, domain, ns, serial, input).await?;
                        if &fresh != attested {
                            return Err(CatalogError::OwnerFenced);
                        }
                        rescan::require_changer_inflight_at(
                            &tr, ns, serial, fresh.inventory.changer,
                        ).await?;
                        let (batch_key, mut batch, pos) = indexed(&tr, &gate.index).await?;
                        if batch.items[pos].state != BatchItemState::OutcomeUnconfirmed {
                            return Err(CatalogError::OwnerFenced);
                        }
                        history::record(&tr, serial, &gate.binding).await?;
                        let mut response = json!({
                            "reconciliation_id":input.request_id,"original_generation":input.original_generation,
                            "address":input.address,"evidence_id":input.evidence_id,"status":input.outcome,
                        });
                        if let Some(medium) = &fresh.inventory.medium {
                            let deposit = door::Deposit {
                                generation: new_deposit,
                                layout: gate.binding.layout,
                                barcode: medium.barcode.clone(),
                                placement: fresh.inventory.placement,
                                quarantined: medium.barcode == gate.binding.plan.barcode,
                                media_identity: Some(medium.identity),
                            };
                            if deposit.quarantined {
                                response["case_id"] = json!(
                                    door::isolate(&tr, serial, input.address, deposit.layout)
                                        .await?
                                );
                            }
                            write(&tr, &door::deposit_key(serial, input.address), &deposit)?;
                            response["deposit_generation"] = json!(new_deposit);
                            response["barcode"] = json!(deposit.barcode);
                        }
                        record.phase = SharedExportPhase::PickedUp { door: input.evidence_id };
                        save_export(&tr, serial, &record)?;
                        for key in reservation_keys(serial, &gate.binding) {
                            tr.clear(&key);
                        }
                        batch.items[pos].state = BatchItemState::Succeeded;
                        write(&tr, &batch_key, &batch)?;
                        tr.clear(&native_device::library_gate(ns, serial));
                        tr.set(&consumed, input.request_id.as_bytes());
                        write(
                            &tr,
                            &physical_key(serial, b'W', input.request_id.as_bytes()),
                            &Receipt { domain, principal, evidence: fresh, response: response.clone() },
                        )?;
                        Ok(response)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}
