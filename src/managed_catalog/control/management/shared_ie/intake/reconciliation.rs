//! Settle the original inbound MOVE without submitting another device command.
use super::*;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    InboundArrived,
    InboundNotExecuted,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboundReconciliation {
    request_id: Uuid,
    operation: Uuid,
    original_generation: Uuid,
    command: Uuid,
    evidence_id: Uuid,
    outcome: Outcome,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboundEvidence {
    request: InboundReconciliation,
    library_serial: String,
    namespace: Uuid,
    layout: Uuid,
    logical_library: Option<Uuid>,
    original_owner: DeviceClaim,
    changer: DeviceClaim,
    observed_at: String,
    media_identity: Uuid,
    placement: [u8; 24],
    plan: MovePlan,
    lock: [u8; 24],
}

pub(crate) enum InboundPreview {
    Settled(Value),
    Pending(Box<InboundEvidence>),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    domain: Uuid,
    principal: Uuid,
    evidence: InboundEvidence,
    response: Value,
}

async fn replay(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    principal: Uuid,
    input: &InboundReconciliation,
) -> Result<Option<Value>> {
    let key = physical_key(serial, 0x02, input.request_id.as_bytes());
    let Some(saved) = read::<Receipt>(tr, &key).await? else {
        return Ok(None);
    };
    if saved.domain != domain
        || saved.principal != principal
        || saved.evidence.namespace != ns
        || saved.evidence.library_serial != serial
        || saved.evidence.request != *input
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    Ok(Some(saved.response))
}

async fn evidence_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    input: &InboundReconciliation,
) -> Result<(IntakeTask, InboundEvidence)> {
    let task = pending_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let IntakePhase::Moving { command, lock } = task.phase else {
        return Err(CatalogError::Incomplete);
    };
    if task.domain != domain
        || task.request.request_id != input.operation
        || task.deposit != input.original_generation
        || command != input.command
        || layout_at(tr, serial).await?.map(|l| l.generation) != Some(task.layout)
    {
        return Err(CatalogError::OwnerFenced);
    }
    let plan = &task.plan;
    let identity = task.media_identity.ok_or(CatalogError::Incomplete)?;
    let arrived = input.outcome == Outcome::InboundArrived;
    let (changer, observed_at, placement) =
        library_observations::inbound_inventory_at(tr, ns, serial, plan, identity, arrived).await?;
    if !arrived && placement != task.placement {
        return Err(CatalogError::Invalid("未执行证明与原在位代次不符"));
    }
    rescan::require_changer_inflight_at(tr, ns, serial, changer).await?;
    history::check_identity(tr, serial, &plan.barcode, identity, false).await?;
    if let Some(export) = task.request.handoff_generation {
        let saved = export_at_address(tr, serial, plan.source.address)
            .await?
            .filter(|r| {
                r.binding.operation == export
                    && r.media_identity == Some(identity)
                    && matches!(r.phase, SharedExportPhase::AwaitingPickup { .. })
            })
            .ok_or(CatalogError::OwnerFenced)?;
        require_reservation(tr, serial, &saved.binding).await?;
    } else {
        door::deposit_at(tr, serial, plan.source.address)
            .await?
            .filter(|d| {
                d.generation == task.deposit
                    && d.layout == task.layout
                    && d.media_identity == Some(identity)
                    && d.placement == task.placement
                    && !d.quarantined
                    && d.barcode == plan.barcode
            })
            .ok_or(CatalogError::OwnerFenced)?;
    }
    let evidence = InboundEvidence {
        request: input.clone(),
        library_serial: serial.into(),
        namespace: ns,
        layout: task.layout,
        logical_library: task.request.logical_library,
        original_owner: task.claim,
        changer,
        observed_at,
        media_identity: identity,
        placement,
        plan: plan.clone(),
        lock,
    };
    Ok((task, evidence))
}

impl ManagedCatalog {
    pub(crate) async fn preview_inbound_reconciliation(
        &self,
        domain: Uuid,
        principal: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        input: &InboundReconciliation,
    ) -> Result<InboundPreview> {
        if [
            input.request_id,
            input.operation,
            input.original_generation,
            input.command,
            input.evidence_id,
        ]
        .iter()
        .any(Uuid::is_nil)
        {
            return Err(CatalogError::Invalid("入向核对身份无效"));
        }
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(receipt) = replay(&tr, ns, serial, domain, principal, input).await? {
            return Ok(InboundPreview::Settled(receipt));
        }
        Ok(InboundPreview::Pending(Box::new(
            evidence_at(&tr, ns, serial, domain, input).await?.1,
        )))
    }

    pub(crate) async fn settle_inbound_reconciliation(
        &self,
        domain: Uuid,
        principal: Uuid,
        route: ActiveLibraryRoute,
        proof: &InboundEvidence,
    ) -> Result<Value> {
        let serial = &proof.library_serial;
        let input = &proof.request;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(receipt) =
                            replay(&tr, ns, serial, domain, principal, input).await?
                        {
                            return Ok(receipt);
                        }
                        let (mut task, current) =
                            evidence_at(&tr, ns, serial, domain, input).await?;
                        if current != *proof {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let consumed = physical_key(serial, b'E', input.evidence_id.as_bytes());
                        if tr.get(&consumed, false).await?.is_some() {
                            return Err(CatalogError::IdempotencyMismatch);
                        }
                        task.phase = match input.outcome {
                            Outcome::InboundArrived => {
                                commit_arrival(&tr, ns, serial, &task).await?;
                                IntakePhase::Succeeded
                            }
                            Outcome::InboundNotExecuted => IntakePhase::Refused,
                        };
                        save(&tr, &task)?;
                        batches::project_inbound_phase(&tr, &task).await?;
                        let response = task.receipt();
                        tr.set(&consumed, input.request_id.as_bytes());
                        write(
                            &tr,
                            &physical_key(serial, 0x02, input.request_id.as_bytes()),
                            &Receipt {
                                domain,
                                principal,
                                evidence: current,
                                response: response.clone(),
                            },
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
