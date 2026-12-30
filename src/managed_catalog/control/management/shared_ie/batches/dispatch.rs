//! Shared export uses the physical mechanical gate used by ordinary tasks.
use super::*;
use crate::scsi::transport::IeLockState;
use futures_util::{StreamExt, stream};

const POLL_READ_CONCURRENCY: usize = 32;

mod reconciliation;
pub(crate) use reconciliation::{
    ExportPickupPreview, ExportPickupReconciliation, ExportPositionReview,
};

#[derive(Clone)]
pub(crate) struct QueuedExport {
    index: QueuedItem,
    pub(crate) queue_deadline: i64,
    pub(crate) scope: MoveBatchScope,
    pub(crate) barcode: String,
    pub(crate) source_address: u16,
    pub(crate) source_identity: Option<Uuid>,
    pub(crate) source_generation: Option<[u8; 24]>,
    pub(crate) robot_only: bool,
    pub(crate) returning: bool,
    pub(crate) return_home: Option<u16>,
    pub(crate) targets: Vec<u16>,
}

impl QueuedExport {
    pub(crate) fn operation(&self) -> Uuid {
        self.index.item
    }
    pub(crate) fn principal(&self) -> Uuid {
        self.index.principal
    }
    pub(crate) fn domain(&self) -> Uuid {
        self.index.domain
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(crate) enum DispatchPhase {
    Locking,
    Moving {
        command: Uuid,
    },
    VerifiedArrival {
        command: Uuid,
    },
    DeviceRejected {
        command: Uuid,
    },
    NotIssued {
        command: Uuid,
    },
    Unlocking {
        token: [u8; 24],
    },
    Cleaning {
        token: Option<[u8; 24]>,
        reason: CleanupReason,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CleanupReason {
    AuthorizationRevoked,
    AuthorizationUnavailable,
    IssuanceRevoked,
    IssuanceUnavailable,
    OriginalSourceChanged,
    HomeConflict,
    QueueDeadlineExceeded,
    OriginalOwnerChanged,
    DeviceRejected,
    NotIssued,
}

impl CleanupReason {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::AuthorizationRevoked => "authorization_revoked",
            Self::AuthorizationUnavailable => "authorization_unavailable",
            Self::IssuanceUnavailable => "issuance_unavailable",
            Self::IssuanceRevoked => "issuance_revoked",
            Self::QueueDeadlineExceeded => "queue_deadline_exceeded",
            Self::OriginalSourceChanged => "source_proof_stale",
            Self::HomeConflict => "home_conflict",
            Self::DeviceRejected => "device_rejected",
            Self::NotIssued => "move_not_issued",
            Self::OriginalOwnerChanged => "source_owner_changed",
        }
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportDispatch {
    version: u8,
    index: QueuedItem,
    claim: DeviceClaim,
    pub(crate) binding: SharedExport,
    pub(crate) queue_deadline: i64,
    pub(crate) phase: DispatchPhase,
    pub(crate) scope: MoveBatchScope,
    pool: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cancel_requested: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) robot_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) returning: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pickup_command: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_revision: Option<Uuid>,
}

// Re-read the original reservation and identity in the same transaction as
// the final command check or automatic settlement. A cleared dispute also
// changes the revision and requires independent reconciliation.
async fn require_command_record(
    tr: &Transaction,
    serial: &str,
    gate: &ExportDispatch,
) -> Result<ExportRecord> {
    let command = match gate.phase {
        DispatchPhase::Moving { command }
        | DispatchPhase::VerifiedArrival { command }
        | DispatchPhase::DeviceRejected { command }
        | DispatchPhase::NotIssued { command } => command,
        _ => return Err(CatalogError::OwnerFenced),
    };
    let record = if let Some(original) = gate.returning {
        let record = read_export(tr, serial, original)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        require_reservation(tr, serial, &record.binding).await?
    } else {
        require_reservation(tr, serial, &gate.binding).await?
    };
    let expected = if gate.returning.is_some() {
        SharedExportPhase::Returning { command }
    } else {
        SharedExportPhase::Moving { command }
    };
    if record.phase != expected
        || record.binding.namespace != gate.binding.namespace
        || record.binding.logical_library != gate.binding.logical_library
        || record.binding.plan.barcode != gate.binding.plan.barcode
        || (!gate.robot_only && record.media_identity.is_none())
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(record)
}

async fn require_command_identity(
    tr: &Transaction,
    serial: &str,
    gate: &ExportDispatch,
) -> Result<(ExportRecord, Option<Uuid>)> {
    let record = require_command_record(tr, serial, gate).await?;
    if gate.robot_only
        && record.media_identity.is_none()
        && !matches!(gate.phase, DispatchPhase::Moving { .. })
        && let Some(expected) = gate.history_revision
    {
        let identity =
            history::confirmed_label_identity(tr, serial, &gate.binding.plan.barcode, expected)
                .await?;
        return Ok((record, Some(identity)));
    }
    if !command_history_matches(tr, serial, gate, &record).await? {
        return Err(CatalogError::Incomplete);
    }
    let identity = record.media_identity;
    Ok((record, identity))
}

// Only a verified policy rejection is distinct from loss of execution authority.
async fn command_history_matches(
    tr: &Transaction,
    serial: &str,
    gate: &ExportDispatch,
    record: &ExportRecord,
) -> Result<bool> {
    match history::check_robot_identity(
        tr,
        serial,
        &gate.binding.plan.barcode,
        record.media_identity,
        false,
    )
    .await
    {
        Ok(current) => Ok(current == gate.history_revision),
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::Invalid(_) | CatalogError::Incomplete
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

impl ExportDispatch {
    pub(in super::super) fn cleanup_reason(&self, reason: CleanupReason) -> &'static str {
        if self.cancel_requested {
            "cancel_requested"
        } else {
            reason.code()
        }
    }

    pub(in super::super) fn show_pending_command(&self, row: &mut Value) {
        let (command, reason) = match self.phase {
            DispatchPhase::Moving { command } | DispatchPhase::VerifiedArrival { command } => {
                (command, None)
            }
            DispatchPhase::DeviceRejected { command } => {
                (command, Some(CleanupReason::DeviceRejected))
            }
            DispatchPhase::NotIssued { command } => (command, Some(CleanupReason::NotIssued)),
            _ => return,
        };
        row["command"] = json!(command);
        if let Some(reason) = reason {
            row["reason"] = json!(reason.code());
        }
    }

    pub(super) fn matches_item(&self, batch: &PreparedBatch, id: Uuid) -> bool {
        self.index.batch == batch.batch_id
            && self.index.item == id
            && self.index.principal == batch.principal
            && self.index.domain == batch.request.management_domain
    }

    pub(crate) fn name(&self) -> Uuid {
        self.binding.operation
    }
    pub(crate) fn started_by(&self, claim: DeviceClaim) -> bool {
        self.claim == claim
    }
    pub(crate) fn domain(&self) -> Uuid {
        self.index.domain
    }
}

pub(super) async fn cancel_locking(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    item: Uuid,
    batch: Uuid,
) -> Result<()> {
    let mut gate = dispatch_at(tr, ns, serial)
        .await?
        .filter(|g| g.name() == item && g.index.batch == batch && g.phase == DispatchPhase::Locking)
        .ok_or(CatalogError::OwnerFenced)?;
    gate.cancel_requested = true;
    write(tr, &native_device::library_gate(ns, serial), &gate)
}

pub(crate) enum QueuedMove {
    Export(Box<QueuedExport>),
    Intake { order: u64, operation: Uuid },
    Drive { order: u64, operation: Uuid },
}

impl QueuedMove {
    pub(crate) fn operation(&self) -> Uuid {
        match self {
            Self::Export(job) => job.operation(),
            Self::Drive { operation, .. } | Self::Intake { operation, .. } => *operation,
        }
    }
}

pub(crate) enum ExportWork {
    Pending(Box<ExportDispatch>),
    Waiting(Vec<QueuedMove>),
}

pub(super) async fn indexed(
    tr: &Transaction,
    index: &QueuedItem,
) -> Result<(Vec<u8>, AcceptedBatch, usize)> {
    let key = accepted_key(index.domain, index.principal, index.batch);
    let saved = read::<AcceptedBatch>(tr, &key)
        .await?
        .filter(|saved| {
            saved.prepared.principal == index.principal
                && saved.prepared.request.management_domain == index.domain
                && saved.prepared.batch_id == index.batch
        })
        .ok_or(CatalogError::Corrupt("共享出库索引与原批次不符"))?;
    let pos = saved
        .prepared
        .items
        .iter()
        .position(|item| item.item_id == index.item)
        .filter(|&pos| pos < saved.items.len())
        .ok_or(CatalogError::Corrupt("共享出库索引缺少原项目"))?;
    Ok((key, saved, pos))
}

fn fields(batch: &AcceptedBatch, pos: usize) -> Result<(&MoveBatchScope, &ExportSource, &str)> {
    let original = &batch.prepared.items[pos];
    let (Some(scope), Some(source)) = (&original.resolution.scope, &original.resolution.source)
    else {
        return Err(CatalogError::Corrupt("共享出库项目缺少已准备的源"));
    };
    Ok((scope, source, &batch.prepared.request.barcodes[pos]))
}

pub(in super::super) async fn dispatch_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<ExportDispatch>> {
    let Some(gate) = mechanical_gate_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if gate.version != 2 {
        return Ok(None);
    }
    dispatch_from(ns, serial, &gate.raw).map(Some)
}

fn dispatch_from(ns: Uuid, serial: &str, raw: &[u8]) -> Result<ExportDispatch> {
    let gate: ExportDispatch = decode_record(raw)?;
    if gate.binding.namespace != ns
        || gate.scope.library_serial != serial
        || gate.scope.logical_library != gate.binding.logical_library
        || gate.name() != gate.index.item
        || gate.binding.principal != gate.index.principal
    {
        return Err(CatalogError::Corrupt("共享出库 gate 与任务不符"));
    }
    gate.claim.validate()?;
    gate.binding.validate()?;
    Ok(gate)
}

pub(in crate::managed_catalog::control) async fn shared_export_gate_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<Value>> {
    let Some(gate) = dispatch_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    export_task(tr, gate).await
}

pub(in super::super) async fn shared_export_gate_from(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    raw: &[u8],
) -> Result<Option<Value>> {
    export_task(tr, dispatch_from(ns, serial, raw)?).await
}

async fn export_task(tr: &Transaction, gate: ExportDispatch) -> Result<Option<Value>> {
    let (_, saved, pos) = indexed(tr, &gate.index).await?;
    let expected = match gate.phase {
        DispatchPhase::Locking => BatchItemState::Dispatching,
        DispatchPhase::Moving { .. }
        | DispatchPhase::VerifiedArrival { .. }
        | DispatchPhase::DeviceRejected { .. }
        | DispatchPhase::NotIssued { .. } => BatchItemState::OutcomeUnconfirmed,
        DispatchPhase::Unlocking { .. } | DispatchPhase::Cleaning { .. } => {
            BatchItemState::Unlocking
        }
    };
    if saved.items[pos].state != expected {
        return Err(CatalogError::Corrupt("共享出库 gate 缺少对应的批次项阶段"));
    }
    Ok(Some(
        json!({"status":"running","operation":gate.name(),"request":{"change":{
        "kind":"shared-ie-export","logical_library":gate.binding.logical_library,
        "pool":gate.pool,"barcode":gate.binding.plan.barcode}}}),
    ))
}

// All slot proof reads share the polling transaction and read version.
async fn free_export_targets(
    tr: &Transaction,
    serial: &str,
    layout: &SharedIeLayout,
) -> Result<Vec<u16>> {
    let mut checks = Box::pin(
        stream::iter(layout.slots.iter().copied())
            .map(|address| async move {
                let free = tr
                    .get(&physical_key(serial, b's', &address.to_be_bytes()), false)
                    .await?
                    .is_none()
                    && door::deposit_at(tr, serial, address).await?.is_none()
                    && door::quarantine_case_at(tr, serial, address)
                        .await?
                        .is_none();
                Ok::<_, CatalogError>(free.then_some(address))
            })
            .buffered(POLL_READ_CONCURRENCY),
    );
    let mut targets = Vec::new();
    while let Some(check) = checks.next().await {
        targets.extend(check?);
    }
    Ok(targets)
}

async fn return_target(
    tr: &Transaction,
    serial: &str,
    source: &ExportSource,
    scope: &MoveBatchScope,
    preferred: u16,
) -> Result<Option<u16>> {
    let map = source
        .placement
        .robot_map
        .as_ref()
        .ok_or(CatalogError::Incomplete)?;
    let Some(inventory) =
        library_observations::current_ie_inventory_at(tr, source.namespace, serial).await?
    else {
        return Ok(None);
    };
    if inventory.map.as_ref() != Some(map) {
        return Ok(None);
    }
    intake::select_home(
        tr,
        source.namespace,
        serial,
        scope.logical_library,
        map,
        &inventory,
        Some(preferred),
    )
    .await
}

// Distinguish a library-wide conflict from a busy tape or slot. Only the
// latter allows trying another candidate before the existing owner runs.
async fn library_available(tr: &Transaction, ns: Uuid, serial: &str) -> Result<bool> {
    if drive_return::queued_child_at(tr, ns, serial)
        .await?
        .is_some()
    {
        return Ok(false);
    }
    let result = async {
        exclusion::require_available_at(tr, ns, serial).await?;
        native_device::require_library_available(tr, ns, serial).await
    }
    .await;
    match result {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.domain(), CatalogError::PoolBusy) => Ok(false),
        Err(e) => Err(e),
    }
}

pub(super) async fn validated_waiter(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    key: &[u8],
    raw: &[u8],
) -> Result<(QueuedItem, AcceptedBatch, usize)> {
    let index: QueuedItem =
        serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("共享出库队列编码无效"))?;
    if index.domain != domain {
        return Err(CatalogError::Corrupt("共享 MOVE 等待项管理域不符"));
    }
    let (_, batch, pos) = indexed(tr, &index).await?;
    validate_waiter_binding(ns, serial, key, &index, &batch, pos)?;
    if tr
        .get(&batch_operation_key(serial, index.item), false)
        .await?
        .as_deref()
        != Some(index.batch.as_bytes().as_slice())
    {
        return Err(CatalogError::Corrupt("共享 MOVE 等待项目缺少批次绑定"));
    }
    Ok((index, batch, pos))
}

async fn recheck_source(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    batch: &AcceptedBatch,
    pos: usize,
) -> Result<Option<CleanupReason>> {
    let (scope, source, barcode) = fields(batch, pos)?;
    if scope.library_serial != serial || source.namespace != ns {
        return Err(CatalogError::OwnerFenced);
    }
    let fresh = resolve_move_source(
        &MoveInventory::new(tr, ns, serial),
        barcode,
        &batch.prepared.request,
        scope.logical_library,
        history::CheckMode::Execution,
    )
    .await?;
    Ok(source_change_reason(fresh.as_ref(), source))
}

impl ManagedCatalog {
    pub(crate) async fn shared_export_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        domain: Uuid,
    ) -> Result<ExportWork> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(gate) = mechanical_gate_at(&tr, ns, serial).await? {
            // The expiry sweep is independent of the current mechanical operation.
            if gate.version != 2 {
                return Ok(ExportWork::Waiting(Vec::new()));
            }
            let gate = dispatch_from(ns, serial, &gate.raw)?;
            rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
            if gate.domain() != domain {
                return Err(CatalogError::OwnerFenced);
            }
            return Ok(ExportWork::Pending(Box::new(gate)));
        }
        if let Err(error) = handoff::drive::require_admitting(&tr, ns, serial).await {
            return if matches!(error.domain(), CatalogError::OwnerFenced) {
                Ok(ExportWork::Waiting(Vec::new()))
            } else {
                Err(error)
            };
        }
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        let layout = layout_at(&tr, serial).await?;
        let mut export_targets = None;
        let prefix = physical_key(serial, b'q', &[]);
        let rows = scheduling_rows(&tr, &prefix, MAX_WAITING_ITEMS).await?;
        let mut jobs = Vec::new();
        let available = rows.is_empty() || library_available(&tr, ns, serial).await?;
        let now = chrono::Utc::now().timestamp();
        // Bound independent queue proof reads as well as slot reads. The
        // ordered stream retains FIFO even if later point reads finish first.
        let mut candidates = Box::pin(
            stream::iter(rows)
                .map(|(key, raw)| {
                    let tr = &tr;
                    async move { validated_waiter(tr, ns, serial, domain, &key, &raw).await }
                })
                .buffered(POLL_READ_CONCURRENCY),
        );
        while let Some(candidate) = candidates.next().await {
            // No mutations or gate acquisition occur during this scan.
            // Skip only corrupt unarmed rows; leave their durable evidence
            // and all conflict checks of the eventual admission intact.
            let (index, batch, pos) = match candidate {
                Ok(candidate) => candidate,
                Err(error)
                    if matches!(
                        error.domain(),
                        CatalogError::Corrupt(_) | CatalogError::Incomplete
                    ) =>
                {
                    log::warn!("带库 {serial} 保留异常共享 MOVE 等待项：{error}");
                    continue;
                }
                Err(error) => return Err(error),
            };
            let resolution = &batch.prepared.items[pos].resolution;
            let order = batch.items[pos].queue_order.expect("validated queue order");
            if batch.items[pos].state == BatchItemState::Dispatching {
                continue;
            }
            let expired = batch.queue_deadline <= now;
            if !available && !expired {
                continue;
            }
            let operation = index.item;
            if resolution.drive.is_some() {
                jobs.push(QueuedMove::Drive { order, operation });
                continue;
            }
            let Some(layout) = &layout else {
                continue;
            };
            if resolution.inbound.is_some() {
                jobs.push(QueuedMove::Intake { order, operation });
                continue;
            }
            let (scope, source, barcode) = fields(&batch, pos)?;
            if source.namespace != ns {
                return Err(CatalogError::OwnerFenced);
            }
            // Intake, drive jobs and returns never need a free export slot.
            // Expired work is only returned for terminal settlement.
            if !expired && source.returning.is_none() && export_targets.is_none() {
                export_targets = Some(free_export_targets(&tr, serial, layout).await?);
            }
            jobs.push(QueuedMove::Export(Box::new(QueuedExport {
                queue_deadline: batch.queue_deadline,
                index,
                scope: scope.clone(),
                barcode: barcode.to_owned(),
                source_address: source.placement.address,
                source_generation: source.placement.generation,
                source_identity: source.placement.identity,
                robot_only: source.placement.robot_map.is_some(),
                returning: source.returning.is_some(),
                return_home: match source.returning {
                    Some((_, home)) if !expired => {
                        return_target(&tr, serial, source, scope, home).await?
                    }
                    _ => None,
                },
                targets: if expired || source.returning.is_some() {
                    Vec::new()
                } else {
                    export_targets.clone().unwrap_or_default()
                },
            })));
        }
        Ok(ExportWork::Waiting(jobs))
    }

    pub(crate) async fn arm_shared_export(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        queued: &QueuedExport,
        plan: std::result::Result<&MovePlan, &'static str>,
    ) -> Result<Option<ExportDispatch>> {
        let serial = &queued.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        require_management_domain(&tr, queued.domain()).await?;
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        let (key, mut saved, pos) = indexed(&tr, &queued.index).await?;
                        if saved.items[pos].state != BatchItemState::WaitingResource {
                            return Ok(None);
                        }
                        let order = saved.items[pos]
                            .queue_order
                            .ok_or(CatalogError::Corrupt("共享出库项目缺少排队顺序"))?;
                        let queued_key = queue_key(serial, order);
                        if read::<QueuedItem>(&tr, &queued_key).await?.as_ref()
                            != Some(&queued.index)
                        {
                            return Err(CatalogError::Corrupt("共享出库项目缺少原队列记录"));
                        }
                        let reason = if chrono::Utc::now().timestamp() >= saved.queue_deadline {
                            Some("queue_deadline_exceeded")
                        } else if library_observations::waiting_for_source_sample(
                            &tr,
                            ns,
                            serial,
                            &queued.barcode,
                            queued.source_address,
                            queued.source_generation,
                            queued.source_identity,
                        )
                        .await?
                        {
                            saved.wait_reason(&tr, &key, pos, "source_unavailable")?;
                            return Ok(None);
                        } else {
                            recheck_source(&tr, ns, serial, &saved, pos)
                                .await?
                                .map(CleanupReason::code)
                        };
                        if let Some(reason) = reason {
                            tr.clear(&queued_key);
                            saved.items[pos] = BatchItemResult::reject(reason);
                            write(&tr, &key, &saved)?;
                            return Ok(None);
                        }
                        let plan = match plan {
                            Ok(plan) => plan,
                            Err(reason) => {
                                saved.wait_reason(&tr, &key, pos, reason)?;
                                return Ok(None);
                            }
                        };
                        // Another operation can acquire the gate during authorization.
                        if !library_available(&tr, ns, serial).await? {
                            return Ok(None);
                        }
                        let (scope, source, barcode) = fields(&saved, pos)?;
                        selected_pool::require_tape_available(&tr, ns, serial, barcode).await?;
                        let home_conflict = moves::home_at(&tr, ns, serial, barcode)
                            .await?
                            .is_some_and(|home| {
                                home.home_address != plan.home_address || home.map != plan.map
                            });
                        let logical = scope.logical_library;
                        let binding = SharedExport {
                            namespace: ns,
                            operation: queued.operation(),
                            principal: queued.principal(),
                            logical_library: logical,
                            layout: source.layout,
                            plan: plan.clone(),
                        };
                        binding.validate()?;
                        let history_conflict = if !home_conflict && source.returning.is_none() {
                            match history::require_home(&tr, serial, &binding).await {
                                Ok(()) => false,
                                Err(err) if matches!(err.domain(), CatalogError::Invalid(_)) => {
                                    true
                                }
                                Err(err) => return Err(err),
                            }
                        } else {
                            false
                        };
                        if home_conflict || history_conflict {
                            tr.clear(&queued_key);
                            saved.items[pos] = BatchItemResult::reject("home_conflict");
                            write(&tr, &key, &saved)?;
                            return Ok(None);
                        }
                        require_layout_slot(&tr, serial, &binding).await?;
                        if barcode != plan.barcode
                            || source
                                .placement
                                .robot_map
                                .as_ref()
                                .is_some_and(|map| map != &plan.map)
                            || match source.returning {
                                Some((_, home)) => {
                                    return_target(&tr, serial, source, scope, home).await?
                                        != Some(plan.source.address)
                                        || plan.destination.address != source.placement.address
                                }
                                None => plan.source.address != source.placement.address,
                            }
                            || source.placement.claim != claim
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if door::deposit_at(&tr, serial, binding.plan.destination.address)
                            .await?
                            .is_some()
                            || door::quarantine_case_at(
                                &tr,
                                serial,
                                binding.plan.destination.address,
                            )
                            .await?
                            .is_some()
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        if source.returning.is_some() {
                            require_unreserved_storage_at(&tr, serial, plan.source.address).await?;
                        } else {
                            for resource in reservation_keys(serial, &binding) {
                                if tr.get(&resource, false).await?.is_some() {
                                    return Err(CatalogError::PoolBusy);
                                }
                            }
                        }
                        let pool = source
                            .assignment
                            .as_ref()
                            .map(|assignment| assignment["pool"].clone());
                        let gate = ExportDispatch {
                            version: 2,
                            index: queued.index.clone(),
                            queue_deadline: saved.queue_deadline,
                            claim,
                            binding,
                            phase: DispatchPhase::Locking,
                            scope: scope.clone(),
                            pool,
                            cancel_requested: false,
                            robot_only: source.placement.robot_map.is_some(),
                            pickup_command: None,
                            history_revision: None,
                            returning: source.returning.map(|(id, _)| id),
                        };
                        tr.clear(&queued_key);
                        saved.items[pos].state = BatchItemState::Dispatching;
                        saved.items[pos].reason = None;
                        saved.items[pos].queue_order = None;
                        saved.items[pos].target = Some(if gate.returning.is_some() {
                            plan.source.address
                        } else {
                            plan.destination.address
                        });
                        write(&tr, &key, &saved)?;
                        write(&tr, &native_device::library_gate(ns, serial), &gate)?;
                        Ok(Some(gate))
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn begin_shared_export_command(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        gate: &ExportDispatch,
        command: Uuid,
        observation: &SharedIeObservation<'_>,
    ) -> Result<bool> {
        let serial = &gate.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        require_management_domain(&tr, gate.domain()).await?;
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if gate.phase != DispatchPhase::Locking
                            || gate.cancel_requested
                            || !gate.started_by(claim)
                            || dispatch_at(&tr, ns, serial).await?.as_ref() != Some(gate)
                        {
                            return Ok(false);
                        }
                        let (key, mut saved, pos) = indexed(&tr, &gate.index).await?;
                        let (_, source, _) = fields(&saved, pos)?;
                        if library_observations::waiting_for_source_sample(
                            &tr,
                            ns,
                            serial,
                            &gate.binding.plan.barcode,
                            source.placement.address,
                            source.placement.generation,
                            source.placement.identity,
                        )
                        .await?
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        if let Some(reason) = recheck_source(&tr, ns, serial, &saved, pos).await? {
                            return Err(if reason == CleanupReason::HomeConflict {
                                CatalogError::HomeConflict
                            } else {
                                CatalogError::Incomplete
                            });
                        }
                        if gate.robot_only != source.placement.robot_map.is_some()
                            || gate.returning != source.returning.map(|(op, _)| op)
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        if gate.returning.is_some()
                            && return_target(
                                &tr,
                                serial,
                                source,
                                &gate.scope,
                                gate.binding.plan.source.address,
                            )
                            .await?
                                != Some(gate.binding.plan.source.address)
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        let (generation, identity) = if gate.returning.is_some() {
                            (observation.target_placement, observation.target_identity)
                        } else {
                            (observation.source_placement, observation.source_identity)
                        };
                        // The same gate and station lock are already held. No
                        // command exists yet. Re-sample under that lock, subject
                        // to cancellation and the original queue deadline.
                        if chrono::Utc::now().timestamp() >= saved.queue_deadline
                            || library_observations::source_evidence_missing(
                                source.placement.generation,
                                source.placement.identity,
                                generation,
                                identity,
                            )
                        {
                            return Ok(false);
                        }
                        if generation != source.placement.generation
                            || (source.placement.identity.is_some()
                                && identity != source.placement.identity)
                            || !observation.confirms(&gate.binding, gate.returning.is_some())
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        let barcode = &gate.binding.plan.barcode;
                        let history_revision = if gate.robot_only {
                            if identity != source.placement.identity {
                                return Err(CatalogError::Incomplete);
                            }
                            history::check_robot_identity(&tr, serial, barcode, identity, true)
                                .await?
                        } else {
                            history::check_identity(
                                &tr,
                                serial,
                                barcode,
                                identity
                                    .filter(|id| !id.is_nil())
                                    .ok_or(CatalogError::Incomplete)?,
                                true,
                            )
                            .await?
                        };
                        let mut next = gate.clone();
                        next.history_revision = history_revision;
                        if let Some(original) = gate.returning {
                            // recheck_source checked the original reservation in this transaction.
                            let mut record = read_export(&tr, serial, original)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                            let SharedExportPhase::AwaitingPickup { command: pickup } =
                                record.phase
                            else {
                                return Err(CatalogError::OwnerFenced);
                            };
                            next.pickup_command = Some(pickup);
                            record.phase = SharedExportPhase::Returning { command };
                            save_export(&tr, serial, &record)?;
                        } else {
                            reserve_export_at(&tr, serial, &gate.binding, observation).await?;
                            if !begin_export_at(&tr, serial, &gate.binding, command, observation)
                                .await?
                            {
                                return Ok(false);
                            }
                        }
                        next.phase = DispatchPhase::Moving { command };
                        saved.items[pos].state = BatchItemState::OutcomeUnconfirmed;
                        library_observations::invalidate_element_placements(&tr, ns, serial);
                        write(&tr, &key, &saved)?;
                        write(&tr, &native_device::library_gate(ns, serial), &next)?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    // Only the original issuer can attest a failed preflight or a terminal rejection.
    // Keep the reservation until a separate inventory check, even across takeover.
    pub(crate) async fn record_stopped_export(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        gate: &ExportDispatch,
        command: Uuid,
        rejection: Option<&[u8]>,
    ) -> Result<()> {
        let serial = &gate.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        let mut current = dispatch_at(&tr, ns, serial)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let phase = if rejection.is_some() {
                            DispatchPhase::DeviceRejected { command }
                        } else {
                            DispatchPhase::NotIssued { command }
                        };
                        if !current.started_by(claim)
                            || current.index != gate.index
                            || current.binding != gate.binding
                            || (current.phase != phase
                                && current.phase != (DispatchPhase::Moving { command }))
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if let Some(raw) = rejection {
                            record_move_rejection(
                                &tr,
                                serial,
                                current.name(),
                                command,
                                claim,
                                raw,
                            )?;
                        }
                        current.phase = phase;
                        write(&tr, &native_device::library_gate(ns, serial), &current)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn shared_export_command_allowed(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        serial: &str,
        operation: Uuid,
        command: Uuid,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        handoff::drive::require_admitting(&tr, ns, serial).await?;
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        let gate = dispatch_at(&tr, ns, serial)
            .await?
            .filter(|gate| {
                gate.name() == operation
                    && gate.started_by(claim)
                    && gate.phase == (DispatchPhase::Moving { command })
            })
            .ok_or(CatalogError::OwnerFenced)?;
        let record = require_command_record(&tr, serial, &gate).await?;
        if gate.returning.is_none()
            && let Some(assignment) =
                ManagedCatalog::verified_assignment(&tr, serial, &gate.binding.plan.barcode).await?
        {
            if assignment.namespace != ns || assignment.online {
                return Ok(false);
            }
            if let Some(volume) = assignment.volume_id
                && !export_checkpoint_ready(&tr, ns, serial, volume).await?
            {
                return Ok(false);
            }
        }
        command_history_matches(&tr, serial, &gate, &record).await
    }

    pub(crate) async fn confirm_shared_export_command(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        gate: &ExportDispatch,
        observation: &SharedIeObservation<'_>,
        inventory: &Value,
        placements: Option<&BTreeMap<u16, [u8; 24]>>,
    ) -> Result<()> {
        let serial = &gate.scope.library_serial;
        library_observations::validate_element_placements(serial, claim, inventory, placements)?;
        let (DispatchPhase::Moving { command } | DispatchPhase::VerifiedArrival { command }) =
            gate.phase
        else {
            return Err(CatalogError::OwnerFenced);
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        let (key, mut saved, pos) = indexed(&tr, &gate.index).await?;
                        if saved.items[pos].state == BatchItemState::Unlocking {
                            return Ok(());
                        }
                        if dispatch_at(&tr, ns, serial).await?.as_ref() != Some(gate) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let (mut record, verified) =
                            require_command_identity(&tr, serial, gate).await?;
                        if gate.returning.is_some() {
                            let plan = &gate.binding.plan;
                            require_layout_slot(&tr, serial, &record.binding).await?;
                            if !gate.robot_only
                                || record.phase != (SharedExportPhase::Returning { command })
                                || record.binding.namespace != ns
                                || record.binding.logical_library != gate.binding.logical_library
                                || record.binding.plan.barcode != plan.barcode
                                || record.binding.plan.destination != plan.destination
                                || record.binding.plan.map != plan.map
                                || !observation.confirms(&gate.binding, false)
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            record
                                .require_observed_identity(
                                    &tr,
                                    serial,
                                    verified,
                                    observation.source_identity,
                                )
                                .await?;
                            history::arrive(
                                &tr,
                                serial,
                                ns,
                                gate.binding.logical_library,
                                &plan.barcode,
                                plan.source.address,
                                &plan.map,
                            )
                            .await?;
                            for resource in record.held_keys(serial) {
                                tr.clear(&resource);
                            }
                            record.phase = SharedExportPhase::Returned {
                                operation: gate.name(),
                            };
                            save_export(&tr, serial, &record)?;
                            write(&tr, &last_return_key(serial, &plan.barcode), &gate.name())?;
                        } else {
                            confirm_export_at(
                                &tr,
                                serial,
                                &gate.binding,
                                command,
                                verified,
                                observation,
                            )
                            .await?;
                            history::record(&tr, serial, &gate.binding).await?;
                        }
                        library_observations::commit_changer_inventory_with_elements_at(
                            &tr, ns, serial, claim, inventory, placements,
                        )
                        .await?;
                        if gate.robot_only {
                            saved.items[pos].state = BatchItemState::Succeeded;
                            tr.clear(&native_device::library_gate(ns, serial));
                            return write(&tr, &key, &saved);
                        }
                        saved.items[pos].state = BatchItemState::Unlocking;
                        let mut next = gate.clone();
                        next.phase = DispatchPhase::Unlocking {
                            token: observation.continuity.ok_or(CatalogError::Incomplete)?,
                        };
                        write(&tr, &key, &saved)?;
                        write(&tr, &native_device::library_gate(ns, serial), &next)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn begin_shared_export_cleanup(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        gate: &ExportDispatch,
        lock: Option<IeLockState>,
        reason: CleanupReason,
        evidence: Option<ExportCleanupEvidence<'_>>,
    ) -> Result<()> {
        let token = match lock {
            None if gate.robot_only => None,
            Some(IeLockState::Available) => None,
            Some(IeLockState::Locked(token)) => Some(token),
            _ => return Err(CatalogError::Incomplete),
        };
        if !matches!(
            (gate.phase, evidence, reason),
            (
                DispatchPhase::Locking,
                None,
                CleanupReason::AuthorizationRevoked
                    | CleanupReason::AuthorizationUnavailable
                    | CleanupReason::OriginalSourceChanged
                    | CleanupReason::HomeConflict
                    | CleanupReason::QueueDeadlineExceeded
                    | CleanupReason::OriginalOwnerChanged
            ) | (
                DispatchPhase::NotIssued { .. },
                Some(_),
                CleanupReason::NotIssued
            ) | (
                DispatchPhase::DeviceRejected { .. },
                Some(_),
                CleanupReason::DeviceRejected
            )
        ) {
            return Err(CatalogError::OwnerFenced);
        }
        let serial = &gate.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if dispatch_at(&tr, ns, serial).await?.as_ref() != Some(gate) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let (key, mut saved, pos) = indexed(&tr, &gate.index).await?;
                        if !gate.robot_only && token.is_none() {
                            station::require_no_acquisition(&tr, serial, gate.name()).await?;
                        }
                        if let (
                            DispatchPhase::NotIssued { command }
                            | DispatchPhase::DeviceRejected { command },
                            Some(ExportCleanupEvidence {
                                observed,
                                inventory,
                                placements,
                            }),
                        ) = (gate.phase, evidence)
                        {
                            if !gate.robot_only && (token.is_none() || token != observed.continuity)
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            let (mut record, verified) =
                                require_command_identity(&tr, serial, gate).await?;
                            let returning = gate.returning.is_some();
                            require_layout_slot(&tr, serial, &record.binding).await?;
                            if !observed.confirms(&gate.binding, returning)
                                || record.binding.namespace != ns
                                || record.binding.logical_library != gate.binding.logical_library
                                || record.binding.plan.barcode != gate.binding.plan.barcode
                                || record.binding.plan.destination != gate.binding.plan.destination
                            {
                                return Err(CatalogError::Incomplete);
                            }
                            let identity = if returning {
                                observed.target_identity
                            } else {
                                observed.source_identity
                            };
                            record
                                .require_observed_identity(&tr, serial, verified, identity)
                                .await?;
                            if returning {
                                if record.phase != (SharedExportPhase::Returning { command })
                                    || record.target_placement != observed.target_placement
                                {
                                    return Err(CatalogError::Incomplete);
                                }
                                record.phase = SharedExportPhase::AwaitingPickup {
                                    command: gate.pickup_command.ok_or(CatalogError::Incomplete)?,
                                };
                            } else {
                                if record.binding != gate.binding
                                    || record.phase != (SharedExportPhase::Moving { command })
                                    || record.source_placement != observed.source_placement
                                    || record.station_continuity != observed.continuity
                                {
                                    return Err(CatalogError::Incomplete);
                                }
                                for resource in record.held_keys(serial) {
                                    tr.clear(&resource);
                                }
                                record.phase = SharedExportPhase::Cancelled;
                            }
                            save_export(&tr, serial, &record)?;
                            library_observations::validate_element_placements(
                                serial, claim, inventory, placements,
                            )?;
                            library_observations::commit_changer_inventory_with_elements_at(
                                &tr, ns, serial, claim, inventory, placements,
                            )
                            .await?;
                        }
                        if gate.robot_only {
                            saved.items[pos].state = if gate.cancel_requested {
                                BatchItemState::Cancelled
                            } else {
                                BatchItemState::Rejected
                            };
                            saved.items[pos].reason =
                                (!gate.cancel_requested).then(|| reason.code().into());
                            tr.clear(&native_device::library_gate(ns, serial));
                            return write(&tr, &key, &saved);
                        }
                        let mut next = gate.clone();
                        next.phase = DispatchPhase::Cleaning { token, reason };
                        saved.items[pos].reason = Some(gate.cleanup_reason(reason).into());
                        saved.items[pos].state = BatchItemState::Unlocking;
                        write(&tr, &key, &saved)?;
                        write(&tr, &native_device::library_gate(ns, serial), &next)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn finish_shared_export(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        gate: &ExportDispatch,
        released: IeLockState,
    ) -> Result<()> {
        let serial = &gate.scope.library_serial;
        let (result, reason, proof) = match gate.phase {
            DispatchPhase::Unlocking { token } => (
                BatchItemState::Succeeded,
                None,
                IeLockState::Released(token),
            ),
            DispatchPhase::Cleaning { token, .. } if gate.cancel_requested => (
                BatchItemState::Cancelled,
                None,
                token.map_or(IeLockState::Available, IeLockState::Released),
            ),
            DispatchPhase::Cleaning { token, reason } => (
                BatchItemState::Rejected,
                Some(reason.code().into()),
                token.map_or(IeLockState::Available, IeLockState::Released),
            ),
            _ => return Err(CatalogError::OwnerFenced),
        };
        let since = chrono::Utc::now().timestamp_millis();
        if released != proof {
            return Err(CatalogError::Incomplete);
        }
        self.db
            .run(|tr, _| {
                let reason = &reason;
                async move {
                    requests::retry_result(
                        async {
                            let ns =
                                routing::require_drive_ha_namespace(&tr, serial, route).await?;
                            rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                            let (key, mut saved, pos) = indexed(&tr, &gate.index).await?;
                            if saved.items[pos].state == result
                                && &saved.items[pos].reason == reason
                            {
                                return Ok(());
                            }
                            if dispatch_at(&tr, ns, serial).await?.as_ref() != Some(gate) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            if result == BatchItemState::Succeeded
                                && gate.returning.is_none()
                                && !gate.robot_only
                            {
                                begin_pickup_wait(&tr, serial, &gate.binding, since).await?;
                            }
                            saved.items[pos].state = result;
                            saved.items[pos].reason = reason.clone();
                            write(&tr, &key, &saved)?;
                            tr.clear(&native_device::library_gate(ns, serial));
                            Ok(())
                        }
                        .await
                        .map_err(notifications::atomic_error),
                    )
                }
            })
            .await?
    }
}
