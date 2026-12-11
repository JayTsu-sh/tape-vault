//! Reconcile the original direct export with independently attested device evidence.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LegacyMoveOutcome {
    UnloadedNotExported,
    Exported,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyMoveReconciliation {
    pub(crate) request_id: Uuid,
    pub(crate) epoch: u64,
    pub(crate) evidence_id: Uuid,
    pub(crate) outcome: LegacyMoveOutcome,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LegacyMoveEvidence {
    pub(crate) library_serial: String,
    namespace: Uuid,
    logical_library: Option<Uuid>,
    epoch: u64,
    operation: Uuid,
    fingerprint: String,
    evidence_id: Uuid,
    outcome: LegacyMoveOutcome,
    plan: MovePlan,
    changer: DeviceClaim,
    drive: DeviceClaim,
    inventory_observed_at: String,
    unload_command: Uuid,
    move_command: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    principal: Uuid,
    input: LegacyMoveReconciliation,
    evidence: LegacyMoveEvidence,
    result: Value,
}

fn key(serial: &str, kind: u8, ids: &[Uuid]) -> Vec<u8> {
    let mut suffix = Vec::with_capacity(16 * ids.len());
    for id in ids {
        suffix.extend_from_slice(id.as_bytes());
    }
    shared_ie::physical_key(serial, kind, &suffix)
}

async fn inspect_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    operation: Uuid,
    input: &LegacyMoveReconciliation,
) -> Result<(LegacyMoveEvidence, ManagementRequest, Value, MoveExecution)> {
    let (request, task) = task_for_identity(tr, serial, ns, input.epoch, operation).await?;
    let execution = MoveExecution::parse(task["execution"].clone(), &request)?;
    let checkpoint = execution
        .unload
        .filter(|step| step.settled)
        .ok_or(CatalogError::Invalid("旧直出缺少已结清的原卸载检查点"))?;
    if task["status"] != "running" || !execution.plan.is_direct_drive_export() {
        return Err(CatalogError::Invalid("请求须指向仍待核对的旧版驱动器直出"));
    }
    let plan = &execution.plan;
    let (occupied, empty, kind) = match (input.outcome, execution.phase, execution.command) {
        (LegacyMoveOutcome::UnloadedNotExported, MovePhase::Unloading, None)
        | (LegacyMoveOutcome::UnloadedNotExported, MovePhase::Moving, Some(_)) => {
            (plan.source.address, plan.destination.address, 4)
        }
        (LegacyMoveOutcome::Exported, MovePhase::Moving, Some(_)) => {
            (plan.destination.address, plan.source.address, 3)
        }
        _ => return Err(CatalogError::Invalid("旧直出原阶段与所申请的物理结论不符")),
    };
    require_gate(tr, ns, serial, &request).await?;
    assignment_at(tr, ns, serial, &request).await?;
    shared_ie::require_exclusive_ie_at(tr, serial, plan.destination.address).await?;
    let drive = drive::require_unloaded_at(tr, ns, serial, &execution).await?;
    let (changer, inventory_observed_at) = library_observations::require_legacy_move_inventory_at(
        tr,
        ns,
        serial,
        plan,
        (occupied, empty, kind),
    )
    .await?;
    Ok((
        LegacyMoveEvidence {
            library_serial: serial.to_owned(),
            namespace: ns,
            logical_library: request.logical_library(),
            epoch: input.epoch,
            operation,
            fingerprint: request.fingerprint(),
            evidence_id: input.evidence_id,
            outcome: input.outcome,
            plan: plan.clone(),
            changer,
            drive: drive.claim,
            inventory_observed_at,
            unload_command: checkpoint.command,
            move_command: execution.command,
        },
        request,
        task,
        execution,
    ))
}

impl ManagedCatalog {
    pub(crate) async fn inspect_legacy_move_reconciliation(
        &self,
        domain: Uuid,
        principal: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        operation: Uuid,
        input: &LegacyMoveReconciliation,
    ) -> Result<LegacyMoveEvidence> {
        if operation.is_nil()
            || input.epoch == 0
            || input.request_id.is_nil()
            || input.evidence_id.is_nil()
        {
            return Err(CatalogError::Invalid("旧直出结清标识无效"));
        }
        let tr = self.db.create_trx()?;
        shared_ie::require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(receipt) = shared_ie::read::<Receipt>(
            &tr,
            &key(serial, b'R', &[domain, principal, input.request_id]),
        )
        .await?
        {
            if receipt.principal != principal
                || receipt.evidence.operation != operation
                || receipt.evidence.namespace != ns
                || receipt.input != *input
            {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(receipt.evidence);
        }
        Ok(inspect_at(&tr, ns, serial, operation, input).await?.0)
    }

    pub(crate) async fn settle_attested_legacy_move(
        &self,
        domain: Uuid,
        principal: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        input: &LegacyMoveReconciliation,
        attested: &LegacyMoveEvidence,
    ) -> Result<Value> {
        self.db.run(|tr, _| async move {
            requests::retry_result(async {
                shared_ie::require_management_domain(&tr, domain).await?;
                let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                let receipt_key = key(serial, b'R', &[domain, principal, input.request_id]);
                if let Some(receipt) = shared_ie::read::<Receipt>(&tr, &receipt_key).await? {
                    if receipt.evidence != *attested || receipt.principal != principal || receipt.input != *input
                        || receipt.evidence.namespace != ns
                    {
                        return Err(CatalogError::IdempotencyMismatch);
                    }
                    return Ok(receipt.result);
                }
                let evidence_key = key(serial, b'Q', &[domain, input.evidence_id]);
                if tr.get(&evidence_key, false).await?.is_some() {
                    return Err(CatalogError::IdempotencyMismatch);
                }
                let (fresh, request, mut task, mut execution) = inspect_at(&tr, ns, serial, attested.operation, input).await?;
                if fresh != *attested {
                    return Err(CatalogError::OwnerFenced);
                }
                drive::settle_source_at(&tr, ns, serial, &execution).await?;
                let result = json!({
                    "operation":fresh.operation,"epoch":fresh.epoch,"evidence_id":fresh.evidence_id,
                    "barcode":fresh.plan.barcode,"from":fresh.plan.source.address,"to":fresh.plan.destination.address,
                    "outcome":fresh.outcome,"unloaded":true,"inventory_observed_at":fresh.inventory_observed_at,
                    "move_command":fresh.move_command
                });
                task["status"] = json!(match fresh.outcome {
                    LegacyMoveOutcome::UnloadedNotExported => "failed",
                    LegacyMoveOutcome::Exported => "succeeded",
                });
                task["result"] = result.clone();
                task["completed_at_millis"] = json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                if fresh.outcome == LegacyMoveOutcome::Exported {
                    execution.phase = MovePhase::Confirmed;
                    execution.command = None;
                    execution.unload = None;
                    execution.error = None;
                }
                save(&tr, &request, &mut task, &execution).await?;
                tr.clear(&identity_key(ns, serial, b'q', request.epoch(), request.operation()));
                tr.clear(&native_device::library_gate(ns, serial));
                tr.set(&evidence_key, input.request_id.as_bytes());
                shared_ie::write(&tr, &receipt_key, &Receipt {
                    principal, input: input.clone(), evidence: fresh, result: result.clone(),
                })?;
                Ok(result)
            }.await.map_err(notifications::atomic_error))
        }).await?
    }
}
