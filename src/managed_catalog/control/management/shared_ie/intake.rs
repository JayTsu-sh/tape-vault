//! Return a deposited, previously recorded cartridge to its verified storage home.
use super::*;
use crate::scsi::transport::IeLockState;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntakeRequest {
    #[serde(alias = "operation")]
    pub(crate) request_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) management_domain: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_proofs: Option<BTreeMap<String, Uuid>>,
    pub(crate) logical_library: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) physical_library: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) handoff_generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deposit_generation: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(crate) enum IntakePhase {
    Locking,
    Moving { command: Uuid, lock: [u8; 24] },
    DeviceRejected { command: Uuid, lock: [u8; 24] },
    NotIssued { command: Uuid, lock: [u8; 24] },
    Unlocking { lock: [u8; 24], arrived: bool },
    Succeeded,
    Refused,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntakeTask {
    // In a prepared batch the old address is a preference, never a reservation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) select_on_dispatch: bool,
    version: u8,
    pub(crate) request: IntakeRequest,
    pub(crate) scope: MoveBatchScope,
    pub(crate) principal: Uuid,
    pub(crate) plan: MovePlan,
    pub(crate) placement: [u8; 24],
    pub(crate) phase: IntakePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) refusal: Option<CleanupReason>,
    claim: DeviceClaim,
    pub(super) domain: Uuid,
    pub(super) namespace: Uuid,
    layout: Uuid,
    pub(super) deposit: Uuid,
    pub(super) assignment: Option<Value>,
    first_intake: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_identity: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_revision: Option<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) cancel_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) batch: Option<Uuid>,
}

impl IntakeTask {
    pub(super) fn same_bound_path(&self, fresh: &Self) -> bool {
        let mut fresh = fresh.clone();
        fresh.plan.captured_at.clone_from(&self.plan.captured_at);
        fresh.batch = self.batch;
        &fresh == self
    }

    pub(super) async fn batch_execution(
        &self,
        tr: &Transaction,
        batch: Uuid,
        item: Uuid,
    ) -> Result<Option<Value>> {
        let Some(task) = task_at(tr, self.namespace, &self.scope.library_serial, item).await?
        else {
            return Ok(None);
        };
        if task.batch != Some(batch)
            || task.domain != self.domain
            || task.principal != self.principal
            || task.scope != self.scope
            || task.request.handoff_generation != self.request.handoff_generation
            || task.plan.barcode != self.plan.barcode
            || task.plan.source != self.plan.source
        {
            return Err(CatalogError::Corrupt("批次收回执行记录与原批次不符"));
        }
        let mut execution = json!(task.phase);
        execution
            .as_object_mut()
            .expect("tagged intake phase")
            .remove("lock");
        Ok(Some(execution))
    }

    pub(crate) fn is_return(&self) -> bool {
        self.request.handoff_generation.is_some()
    }

    pub(crate) fn issuance_scope(&self) -> Option<Value> {
        (self.first_intake && self.phase == IntakePhase::Locking).then(|| json!({
            "library_serial": self.scope.library_serial, "logical_library": self.request.logical_library,
            "request_id": self.request.request_id, "barcode": self.plan.barcode,
            "deposit_generation": self.deposit, "media_identity": self.media_identity,
        }))
    }

    pub(crate) fn action(&self) -> &'static str {
        if self.is_return() { "move" } else { "intake" }
    }

    pub(crate) fn started_by(&self, claim: DeviceClaim) -> bool {
        self.claim == claim
    }

    pub(super) fn reason_code(&self) -> Option<&'static str> {
        match self.phase {
            IntakePhase::Locking | IntakePhase::Unlocking { arrived: false, .. }
                if self.cancel_requested =>
            {
                Some("cancel_requested")
            }
            IntakePhase::NotIssued { .. } => Some(CleanupReason::NotIssued.code()),
            IntakePhase::DeviceRejected { .. } => Some(CleanupReason::DeviceRejected.code()),
            _ => self.refusal.map(CleanupReason::code),
        }
    }

    pub(crate) fn receipt(&self) -> Value {
        let serial = &self.scope.library_serial;
        let id = self.request.request_id;
        let mut receipt = json!({"operation":id,"deposit_generation":self.deposit,
            "source":self.plan.source.address,"target":self.plan.destination.address,
            "barcode":self.plan.barcode,"physical_library":serial,"logical_library":self.request.logical_library,
            "execution":self.phase,"status_url":format!("/libraries/{serial}/admin/ie-intakes/{id}")});
        if let Some(reason) = self.reason_code() {
            receipt["reason"] = json!(reason);
        }
        receipt
    }
}

fn task_key(serial: &str, operation: Uuid) -> Vec<u8> {
    physical_key(serial, b'I', operation.as_bytes())
}

// Both single-tape receipts and waiting claims reserve their operation ID.
pub(super) async fn operation_exists(tr: &Transaction, serial: &str, id: Uuid) -> Result<bool> {
    Ok(tr.get(&task_key(serial, id), false).await?.is_some()
        || tr.get(&waiting::key(serial, id), false).await?.is_some())
}

// Only new direct requests compete with batch operation IDs. A batch
// already holding the gate also uses a pinned destination at issuance.
async fn require_direct_id(tr: &Transaction, serial: &str, id: Uuid) -> Result<()> {
    if tr
        .get(&batches::batch_operation_key(serial, id), false)
        .await?
        .is_some()
        || read_export(tr, serial, id).await?.is_some()
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    Ok(())
}

async fn task_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    operation: Uuid,
) -> Result<Option<IntakeTask>> {
    let saved = read::<IntakeTask>(tr, &task_key(serial, operation)).await?;
    if saved.as_ref().is_some_and(|task| {
        task.version != 4
            || task.namespace != ns
            || task.scope.library_serial != serial
            || task.request.request_id != operation
    }) {
        return Err(CatalogError::Corrupt("原 intake 工作与操作不符"));
    }
    Ok(saved)
}

pub(super) async fn pending_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<IntakeTask>> {
    let Some(gate) = mechanical_gate_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if gate.version != 4 {
        return Ok(None);
    }
    pending_from(tr, ns, serial, &gate.raw).await.map(Some)
}

async fn pending_from(tr: &Transaction, ns: Uuid, serial: &str, raw: &[u8]) -> Result<IntakeTask> {
    let task: IntakeTask = decode_record(raw)?;
    if !matches!(
        task.phase,
        IntakePhase::Locking
            | IntakePhase::Moving { .. }
            | IntakePhase::DeviceRejected { .. }
            | IntakePhase::NotIssued { .. }
            | IntakePhase::Unlocking { .. }
    ) || task_at(tr, ns, serial, task.request.request_id)
        .await?
        .as_ref()
        != Some(&task)
    {
        return Err(CatalogError::Corrupt("intake 机械 gate 与原操作不符"));
    }
    Ok(task)
}

pub(super) async fn intake_gate_from(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    raw: &[u8],
) -> Result<Option<Value>> {
    let task = pending_from(tr, ns, serial, raw).await?;
    Ok(Some(
        json!({"status":"running","operation":task.request.request_id,"request":{"change":{
            "kind":"shared-ie-intake","logical_library":task.request.logical_library,
            "barcode":task.plan.barcode,"pool":task.assignment.map(|value| value["pool"].clone())}}}),
    ))
}

pub(super) mod waiting;
use waiting::{Admission, ClaimPhase, Waiting};

pub(super) enum SourceRequest<'a> {
    Direct(&'a IntakeRequest),
    Batch(&'a IntakeRequest, history::CheckMode),
}

pub(super) fn keep_waiting(error: &CatalogError) -> bool {
    matches!(
        error.domain(),
        CatalogError::PoolBusy
            | CatalogError::Incomplete
            | CatalogError::OwnerFenced
            | CatalogError::LogicalInventoryBlocked(_)
    )
}

#[test]
fn logical_inventory_blocks_one_claim_without_hiding_catalog_damage() {
    assert!(keep_waiting(&CatalogError::LogicalInventoryBlocked(
        "other".into()
    )));
    assert!(keep_waiting(&CatalogError::Incomplete));
    assert!(!keep_waiting(&CatalogError::Corrupt("broken record")));
    assert!(!keep_waiting(&CatalogError::HomeConflict));
}

pub(super) async fn plan(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    principal: Uuid,
    barcode: &str,
    request: SourceRequest<'_>,
) -> Result<IntakeTask> {
    match candidate(
        &library_observations::MoveInventory::new(tr, ns, serial),
        domain,
        principal,
        barcode,
        request,
    )
    .await?
    {
        Admission::Task(task) => Ok(*task),
        Admission::Claim(_) => Err(CatalogError::PoolBusy),
    }
}

async fn candidate(
    view: &library_observations::MoveInventory<'_>,
    domain: Uuid,
    principal: Uuid,
    barcode: &str,
    source_request: SourceRequest<'_>,
) -> Result<Admission> {
    let (tr, ns, serial) = view.scope();
    let (request, select_on_dispatch, history_check) = match source_request {
        SourceRequest::Direct(request) => (request, false, history::CheckMode::Execution),
        SourceRequest::Batch(request, history_check) => (request, true, history_check),
    };
    handoff::drive::require_admitting(tr, ns, serial).await?;
    logical_libraries::require_business_scope_at(tr, ns, serial, request.logical_library).await?;
    let inventory = view.ie_inventory().await?.ok_or(CatalogError::Incomplete)?;
    let source = inventory
        .slots
        .iter()
        .find_map(|(&address, value)| (value.as_deref() == Some(barcode)).then_some(address))
        .ok_or(CatalogError::Invalid("条码没有当前放入记录"))?;
    let layout = layout_at(tr, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if layout.robot_only {
        return Err(CatalogError::Invalid("纯机械共享 I/E 仅允许原交接归槽"));
    }
    if !layout.slots.contains(&source) {
        return Err(CatalogError::Invalid("放入位置不属于当前共享 I/E 区"));
    }
    let (generation, placement, identity) = if let Some(export) = request.handoff_generation {
        let record = export_at_address(tr, serial, source)
            .await?
            .filter(|record| {
                record.binding.operation == export
                    && record.binding.plan.barcode == barcode
                    && record.binding.layout == layout.generation
                    && record.binding.logical_library == request.logical_library
                    && record.binding.namespace == ns
                    && matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
            })
            .ok_or(CatalogError::Invalid(
                "共享 I/E 原交接已经结束或不属于目标逻辑库",
            ))?;
        require_reservation(tr, serial, &record.binding).await?;
        (
            record.binding.operation,
            record.target_placement.ok_or(CatalogError::Incomplete)?,
            record.media_identity,
        )
    } else {
        let deposit = door::deposit_at(tr, serial, source)
            .await?
            .filter(|deposit| {
                deposit.barcode == barcode
                    && request.deposit_generation == Some(deposit.generation)
                    && !deposit.quarantined
                    && deposit.layout == layout.generation
            })
            .ok_or(CatalogError::Invalid("条码没有可认领的原放入代次"))?;
        (
            deposit.generation,
            deposit.placement,
            deposit.media_identity,
        )
    };
    let current = library_observations::placement_generation_at(
        tr,
        ns,
        serial,
        source,
        &inventory.observed_at,
    )
    .await?
    .ok_or(CatalogError::Incomplete)?;
    if current != placement {
        return Err(CatalogError::Invalid("原 I/E 在位代次已变化"));
    }
    let observed = inventory
        .ie_media
        .get(&source)
        .copied()
        .filter(|id| !id.is_nil())
        .ok_or(CatalogError::Incomplete)?;
    if identity != Some(observed) {
        return Err(CatalogError::Invalid("原 I/E 实物身份已变化"));
    }
    let identity = observed;
    if !inventory.data_slots.contains(&source) {
        return Err(CatalogError::Invalid("入库介质类型待核对"));
    }
    let history_revision = history::check_identity(tr, serial, barcode, identity, false)
        .await
        .map_err(|error| history_check.classify(error))?;
    if request.version == Some(2) {
        prepare::require_original(tr, domain, principal, serial, barcode, request, source).await?;
    }
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    let known = history::intake_home(tr, ns, serial, barcode, request.logical_library)
        .await
        .map_err(|error| history_check.classify(error))?;
    let first_intake = known.is_none();
    if first_intake && request.handoff_generation.is_some() {
        return Err(CatalogError::Corrupt("共享收回缺少原 home 证明"));
    }
    let scope = MoveBatchScope {
        library_serial: serial.to_owned(),
        logical_library: request.logical_library,
    };
    if let Some(assigned) = &assignment {
        if assigned.namespace != ns || assigned.online {
            return Err(CatalogError::Invalid("归库带的原归属或离线状态不符"));
        }
        logical_libraries::require_pool_scope_at(
            tr,
            ns,
            serial,
            assigned.pool_id,
            request.logical_library,
        )
        .await?;
    }
    let saved = task_at(tr, ns, serial, request.request_id).await?;
    let (preferred, map) =
        match known {
            Some((last, old_map)) => {
                let map = inventory.map.clone().ok_or(CatalogError::Incomplete)?;
                ((map == old_map).then_some(last), map)
            }
            None if assignment.is_some() => {
                return Err(CatalogError::Invalid("已登记磁带缺少已核对的历史归属"));
            }
            None => {
                let map = history::coverage_geometry(tr, ns, serial).await?.ok_or(
                    CatalogError::Invalid("介质历史覆盖未验证，需要先核对原归属"),
                )?;
                if inventory.map.as_ref() != Some(&map) {
                    return Err(CatalogError::Incomplete);
                }
                (None, map)
            }
        };
    let home = if select_on_dispatch {
        preferred.ok_or(CatalogError::Incomplete)?
    } else {
        let pinned = saved.as_ref().map(|t| t.plan.destination.address);
        let in_progress = saved.is_none() && pending_at(tr, ns, serial).await?.is_some();
        let queued = in_progress
            || saved.is_none()
                && waiting::current(tr, ns, serial, request.request_id)
                    .await?
                    .is_none()
                && waiting::ordered(tr, ns, serial)
                    .await?
                    .iter()
                    .any(|w| w.scope == scope);
        let selected = if let Some(address) = pinned {
            // The original task cannot be moved to an alternative home.
            // Prove only its fixed destination, including exclusive claims.
            let homes = eligible_homes(
                tr,
                ns,
                serial,
                request.logical_library,
                &map,
                &inventory,
                HomeSearch::Exact(address),
            )
            .await?;
            if homes.first().copied() != Some(address) {
                return Err(CatalogError::Incomplete);
            }
            Some(address)
        } else if queued {
            // No destination is admitted before this request's turn.
            None
        } else {
            select_home(
                tr,
                ns,
                serial,
                request.logical_library,
                &map,
                &inventory,
                preferred,
            )
            .await?
        };
        let Some(address) = selected else {
            return Ok(Admission::Claim(Box::new(Waiting {
                assignment: Some(waiting::OriginalAssignment {
                    value: assignment.as_ref().map(TapeAssignment::to_json),
                }),
                known: !first_intake,
                request: request.clone(),
                principal,
                domain,
                namespace: ns,
                scope,
                layout: layout.generation,
                source,
                generation,
                placement,
                identity,
                barcode: barcode.to_owned(),
                history_revision,
                order: 0,
                deadline: 0,
                phase: ClaimPhase::WaitingResource,
            })));
        };
        address
    };
    let move_plan = MovePlan {
        version: 1,
        barcode: barcode.to_owned(),
        captured_at: inventory.observed_at,
        map,
        source: MoveLocation {
            address: source,
            kind: MoveLocationKind::ImportExport,
            drive_serial: None,
        },
        destination: MoveLocation {
            address: home,
            kind: MoveLocationKind::Storage,
            drive_serial: None,
        },
        home_address: Some(home),
    };
    move_plan.validate()?;
    Ok(Admission::Task(Box::new(IntakeTask {
        select_on_dispatch,
        version: 4,
        request: request.clone(),
        scope,
        principal,
        plan: move_plan,
        placement,
        phase: IntakePhase::Locking,
        refusal: None,
        claim: inventory.claim,
        domain,
        namespace: ns,
        layout: layout.generation,
        deposit: generation,
        assignment: assignment.as_ref().map(TapeAssignment::to_json),
        first_intake,
        media_identity: Some(identity),
        history_revision,
        cancel_requested: false,
        batch: None,
    })))
}

pub(super) async fn select_home(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    map: &ElementAddressMap,
    inventory: &library_observations::IeInventory,
    preferred: Option<u16>,
) -> Result<Option<u16>> {
    Ok(eligible_homes(
        tr,
        ns,
        serial,
        logical,
        map,
        inventory,
        HomeSearch::First(preferred),
    )
    .await?
    .into_iter()
    .next())
}

pub(super) enum HomeSearch {
    First(Option<u16>),
    Exact(u16),
    All,
}

pub(super) async fn eligible_homes(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    map: &ElementAddressMap,
    inventory: &library_observations::IeInventory,
    search: HomeSearch,
) -> Result<Vec<u16>> {
    let mut candidates = Vec::new();
    for offset in 0..map.storage_count {
        let address = map
            .storage_start
            .checked_add(offset)
            .ok_or(CatalogError::Corrupt("原存储槽布局越界"))?;
        if !inventory.storage_blocked(address)
            && !matches!(search, HomeSearch::Exact(pinned) if address != pinned)
        {
            candidates.push(address);
        }
    }
    if let HomeSearch::First(Some(preferred)) = search
        && let Ok(index) = candidates.binary_search(&preferred)
    {
        candidates[..=index].rotate_right(1);
    }
    let limit = if matches!(search, HomeSearch::First(_)) {
        1
    } else {
        candidates.len()
    };
    available_storage_homes(tr, ns, serial, logical, &candidates, limit).await
}

pub(in crate::managed_catalog::control) async fn available_storage_homes(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    candidates: &[u16],
    limit: usize,
) -> Result<Vec<u16>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    // Both claim indexes are keyed by barcode. Scan each once for this transaction.
    let (native, managed) = tokio::try_join!(
        native_device::home_claims_in(tr, ns, serial, candidates),
        moves::home_claims_in(tr, ns, serial, candidates),
    )?;
    let claims: BTreeSet<_> = native
        .into_iter()
        .chain(managed)
        .map(|(addr, _)| addr)
        .collect();
    let mut homes = Vec::new();
    for &address in candidates {
        if !claims.contains(&address)
            && tr
                .get(&physical_key(serial, b'h', &address.to_be_bytes()), false)
                .await?
                .is_none()
            && logical_libraries::storage_library_at(tr, ns, serial, address)
                .await?
                .map(|(owner, _)| owner)
                == logical
            && !history::uses_storage_at(tr, serial, &[address]).await?
        {
            match selected_pool::require_home_available(tr, ns, serial, address, None).await {
                Ok(()) => {
                    homes.push(address);
                    if homes.len() == limit {
                        break;
                    }
                }
                Err(e) if matches!(e.domain(), CatalogError::PoolBusy) => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(homes)
}

impl ManagedCatalog {
    pub(crate) async fn ie_intake_preview(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        principal: Uuid,
        barcode: &str,
        request: &IntakeRequest,
    ) -> Result<Admission> {
        validate_barcode(barcode)?;
        if request.request_id.is_nil()
            || request.logical_library.is_some_and(|id| id.is_nil())
            || match request.logical_library {
                Some(_) => request.physical_library.is_some(),
                None => request.physical_library.as_deref() != Some(serial),
            }
            || request
                .handoff_generation
                .is_some_and(|id| id.is_nil() || id == request.request_id)
        {
            return Err(CatalogError::Invalid("intake 原操作或逻辑库无效"));
        }
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        // A direct return names the physical station. Bind its logical scope
        // from the original export before authorizing or comparing replays.
        let mut resolved;
        let request = if let Some(export) = request.handoff_generation
            && request.logical_library.is_none()
        {
            let original = read_export(&tr, serial, export)
                .await?
                .filter(|record| record.binding.plan.barcode == barcode)
                .ok_or(CatalogError::Invalid("共享收回的原交接不存在或条码不符"))?;
            if original.binding.namespace != ns {
                return Err(CatalogError::OwnerFenced);
            }
            resolved = request.clone();
            if let Some(logical) = original.binding.logical_library {
                resolved.logical_library = Some(logical);
                resolved.physical_library = None;
            }
            &resolved
        } else {
            request
        };
        if let Some(task) = task_at(&tr, ns, serial, request.request_id).await? {
            if task.batch.is_some()
                || task.principal != principal
                || task.domain != domain
                || task.request != *request
                || task.plan.barcode != barcode
            {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(Admission::Task(Box::new(task)));
        }
        if let Some(saved) = waiting::current(&tr, ns, serial, request.request_id).await? {
            if saved.principal != principal
                || saved.domain != domain
                || saved.request != *request
                || saved.barcode != barcode
            {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(Admission::Claim(Box::new(saved)));
        }
        require_direct_id(&tr, serial, request.request_id).await?;
        if request.deposit_generation.is_some() && request.version != Some(2) {
            return Err(CatalogError::Invalid("旧入库请求未受理，须重新核对并准备"));
        }
        candidate(
            &library_observations::MoveInventory::new(&tr, ns, serial),
            domain,
            principal,
            barcode,
            SourceRequest::Direct(request),
        )
        .await
    }

    pub(crate) async fn request_ie_intake(
        &self,
        route: ActiveLibraryRoute,
        admission: &Admission,
    ) -> Result<Value> {
        let task = match admission {
            Admission::Claim(wait) => return self.request_claim(route, wait).await,
            Admission::Task(task) => task.as_ref(),
        };
        let deadline = chrono::Utc::now().timestamp() + 900;
        let serial = &task.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, task.domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(saved) =
                            task_at(&tr, ns, serial, task.request.request_id).await?
                        {
                            if saved.batch.is_some()
                                || saved.principal != task.principal
                                || saved.domain != task.domain
                                || saved.request != task.request
                                || saved.plan.barcode != task.plan.barcode
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(saved.receipt());
                        }
                        if let Some(wait) =
                            waiting::current(&tr, ns, serial, task.request.request_id).await?
                        {
                            if !wait.matches_task(task) {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(Admission::Claim(Box::new(wait)).receipt());
                        }
                        require_direct_id(&tr, serial, task.request.request_id).await?;
                        waiting::require_free(&tr, serial, task.plan.source.address).await?;
                        batches::require_batch_return_source_free(
                            &tr,
                            ns,
                            serial,
                            task.domain,
                            task.plan.source.address,
                        )
                        .await?;
                        let current = match candidate(
                            &library_observations::MoveInventory::new(&tr, ns, serial),
                            task.domain,
                            task.principal,
                            &task.plan.barcode,
                            SourceRequest::Direct(&task.request),
                        )
                        .await?
                        {
                            Admission::Task(current) => current,
                            Admission::Claim(wait) if wait.matches_task(task) => {
                                return waiting::enqueue(&tr, wait, deadline).await;
                            }
                            _ => return Err(CatalogError::OwnerFenced),
                        };
                        if !task.same_bound_path(&current) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        exclusion::require_available_at(&tr, ns, serial).await?;
                        native_device::require_library_available(&tr, ns, serial).await?;
                        if !task.is_return() {
                            require_unreserved_storage_at(
                                &tr,
                                serial,
                                task.plan.destination.address,
                            )
                            .await?;
                            require_unreserved_barcode_at(&tr, serial, &task.plan.barcode).await?;
                        }
                        history::check_identity(
                            &tr,
                            serial,
                            &task.plan.barcode,
                            task.media_identity.ok_or(CatalogError::Incomplete)?,
                            true,
                        )
                        .await?;
                        save(&tr, task)?;
                        Ok(task.receipt())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn ie_intake_status(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        principal: Uuid,
        operation: Uuid,
    ) -> Result<Option<Admission>> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(task) = task_at(&tr, ns, serial, operation).await? {
            return Ok((task.batch.is_none()
                && task.principal == principal
                && task.domain == domain)
                .then(|| Admission::Task(Box::new(task))));
        }
        Ok(waiting::current(&tr, ns, serial, operation)
            .await?
            .filter(|wait| wait.principal == principal && wait.domain == domain)
            .map(Box::new)
            .map(Admission::Claim))
    }

    pub(crate) async fn ie_intake_work(
        &self,
        route: ActiveLibraryRoute,
        serial: &str,
        claim: DeviceClaim,
    ) -> Result<Option<IntakeTask>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(task) = pending_at(&tr, ns, serial).await? else {
            let waiting = read_page(&tr, &physical_key(serial, 0x04, &[]), None, 1, false).await?;
            drop(tr);
            if !waiting.items.is_empty()
                && let Some(task) = self.arm_claim(route, serial, claim).await?
            {
                return Ok(Some(task));
            }
            return Ok(None);
        };
        require_management_domain(&tr, task.domain).await?;
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        Ok(Some(task))
    }

    pub(crate) async fn intake_deadline_passed(&self, task: &IntakeTask) -> Result<bool> {
        if task.batch.is_none() {
            return Ok(false);
        }
        batches::inbound_expired(&self.db.create_trx()?, task).await
    }

    pub(crate) async fn begin_ie_intake_move(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: &IntakeTask,
        observation: &SharedIeObservation<'_>,
        command: Uuid,
    ) -> Result<bool> {
        let serial = &task.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        if task.phase != IntakePhase::Locking
                            || task.cancel_requested
                            || !task.started_by(claim)
                            || pending_at(&tr, ns, serial).await?.as_ref() != Some(task)
                        {
                            return Ok(false);
                        }
                        let lock = observation.continuity.ok_or(CatalogError::Incomplete)?;
                        let expire = || async {
                            let mut next = task.clone();
                            next.refusal = Some(CleanupReason::QueueDeadlineExceeded);
                            next.phase = IntakePhase::Unlocking {
                                lock,
                                arrived: false,
                            };
                            save(&tr, &next)?;
                            batches::project_inbound_phase(&tr, &next).await?;
                            Ok(false)
                        };
                        if batches::inbound_expired(&tr, task).await? {
                            return expire().await;
                        }
                        if task.batch.is_some()
                            && library_observations::source_evidence_missing(
                                Some(task.placement),
                                task.media_identity,
                                observation.target_placement,
                                observation.target_identity,
                            )
                        {
                            return Ok(false);
                        }
                        if command.is_nil()
                            || !observation.confirms_intake(&task.plan, false, !task.is_return())
                            || observation.target_placement != Some(task.placement)
                            || observation.target_identity != task.media_identity
                            || task.media_identity.is_none()
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        if task.batch.is_some()
                            && library_observations::waiting_for_source_sample(
                                &tr,
                                ns,
                                serial,
                                &task.plan.barcode,
                                task.plan.source.address,
                                Some(task.placement),
                                task.media_identity,
                            )
                            .await?
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        let current = plan(
                            &tr,
                            ns,
                            serial,
                            task.domain,
                            task.principal,
                            &task.plan.barcode,
                            SourceRequest::Direct(&task.request),
                        )
                        .await?;
                        if !task.same_bound_path(&current) {
                            return Err(CatalogError::Incomplete);
                        }
                        if batches::inbound_expired(&tr, task).await? {
                            return expire().await;
                        }
                        let mut next = task.clone();
                        next.phase = IntakePhase::Moving { command, lock };
                        library_observations::invalidate_element_placements(&tr, ns, serial);
                        save(&tr, &next)?;
                        batches::project_inbound_phase(&tr, &next).await?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn ie_intake_move_allowed(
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
        match pending_at(&tr, ns, serial).await? {
            Some(task)
                if task.request.request_id == operation
                    && task.started_by(claim)
                    && matches!(task.phase, IntakePhase::Moving { command: saved, .. } if saved == command) =>
            {
                if ManagedCatalog::verified_assignment(&tr, serial, &task.plan.barcode)
                    .await?
                    .as_ref()
                    .map(TapeAssignment::to_json)
                    != task.assignment
                {
                    return Ok(false);
                }
                let identity = task.media_identity.ok_or(CatalogError::Incomplete)?;
                match history::check_identity(&tr, serial, &task.plan.barcode, identity, false)
                    .await
                {
                    Ok(revision) => Ok(revision == task.history_revision),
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
            _ => Err(CatalogError::OwnerFenced),
        }
    }

    pub(crate) async fn update_ie_intake(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: &IntakeTask,
        proof: IntakeProof<'_>,
    ) -> Result<()> {
        let serial = &task.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if pending_at(&tr, ns, serial).await?.as_ref() != Some(task) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut next = task.clone();
                        next.phase = match (task.phase, proof) {
                            (IntakePhase::Locking, IntakeProof::Abandon(state, reason)) => {
                                next.refusal = if !task.cancel_requested
                                    && batches::inbound_expired(&tr, task).await?
                                {
                                    Some(CleanupReason::QueueDeadlineExceeded)
                                } else if !task.cancel_requested && !task.started_by(claim) {
                                    Some(CleanupReason::OriginalOwnerChanged)
                                } else {
                                    reason
                                };
                                match state {
                                    IeLockState::Available => {
                                        station::require_no_acquisition(
                                            &tr,
                                            serial,
                                            task.request.request_id,
                                        )
                                        .await?;
                                        IntakePhase::Refused
                                    }
                                    IeLockState::Locked(lock) => IntakePhase::Unlocking {
                                        lock,
                                        arrived: false,
                                    },
                                    _ => return Err(CatalogError::Incomplete),
                                }
                            }
                            (
                                IntakePhase::Moving { command, lock },
                                IntakeProof::DeviceRejected(raw),
                            ) if task.started_by(claim) => {
                                record_move_rejection(
                                    &tr,
                                    serial,
                                    task.request.request_id,
                                    command,
                                    claim,
                                    raw,
                                )?;
                                next.refusal = Some(CleanupReason::DeviceRejected);
                                IntakePhase::DeviceRejected { command, lock }
                            }
                            (IntakePhase::Moving { command, lock }, IntakeProof::NotIssued)
                                if task.started_by(claim) =>
                            {
                                next.refusal = Some(CleanupReason::NotIssued);
                                IntakePhase::NotIssued { command, lock }
                            }
                            (
                                IntakePhase::Moving { lock, .. }
                                | IntakePhase::DeviceRejected { lock, .. }
                                | IntakePhase::NotIssued { lock, .. },
                                IntakeProof::Position {
                                    observed,
                                    inventory,
                                    storage,
                                },
                            ) => {
                                let arrived = matches!(task.phase, IntakePhase::Moving { .. });
                                let identity =
                                    task.media_identity.ok_or(CatalogError::Incomplete)?;
                                if history::check_identity(
                                    &tr,
                                    serial,
                                    &task.plan.barcode,
                                    identity,
                                    false,
                                )
                                .await?
                                    != task.history_revision
                                    || Some(lock) != observed.continuity
                                    || !observed.confirms_intake(
                                        &task.plan,
                                        arrived,
                                        !task.is_return(),
                                    )
                                {
                                    return Err(CatalogError::Incomplete);
                                }
                                if arrived {
                                    if observed.source_identity != Some(identity) {
                                        return Err(CatalogError::Incomplete);
                                    }
                                    commit_arrival(&tr, ns, serial, task).await?;
                                } else {
                                    if observed.target_identity != Some(identity)
                                        || observed.target_placement != Some(task.placement)
                                        || layout_at(&tr, serial).await?.map(|l| l.generation)
                                            != Some(task.layout)
                                    {
                                        return Err(CatalogError::Incomplete);
                                    }
                                    require_intake_source(&tr, serial, task, identity).await?;
                                }
                                library_observations::commit_changer_inventory_with_elements_at(
                                    &tr, ns, serial, claim, inventory, storage,
                                )
                                .await?;
                                IntakePhase::Unlocking { lock, arrived }
                            }
                            (
                                IntakePhase::Unlocking { lock, arrived },
                                IntakeProof::Released(IeLockState::Released(released)),
                            ) if lock == released => {
                                if arrived {
                                    IntakePhase::Succeeded
                                } else {
                                    IntakePhase::Refused
                                }
                            }
                            _ => return Err(CatalogError::Incomplete),
                        };
                        save(&tr, &next)?;
                        batches::project_inbound_phase(&tr, &next).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[derive(Clone, Copy)]
pub(crate) enum IntakeProof<'a> {
    Abandon(IeLockState, Option<CleanupReason>),
    DeviceRejected(&'a [u8]),
    NotIssued,
    Position {
        observed: &'a SharedIeObservation<'a>,
        inventory: &'a Value,
        storage: Option<&'a BTreeMap<u16, [u8; 24]>>,
    },
    Released(IeLockState),
}

pub(super) async fn cancel_locking(
    tr: &Transaction,
    original: &IntakeTask,
    item: Uuid,
    batch: Uuid,
) -> Result<()> {
    let mut task = pending_at(tr, original.namespace, &original.scope.library_serial)
        .await?
        .filter(|t| {
            t.request.request_id == item
                && t.batch == Some(batch)
                && t.phase == IntakePhase::Locking
        })
        .ok_or(CatalogError::OwnerFenced)?;
    task.cancel_requested = true;
    save(tr, &task)
}

pub(super) fn save(tr: &Transaction, task: &IntakeTask) -> Result<()> {
    let serial = &task.scope.library_serial;
    let gate = native_device::library_gate(task.namespace, serial);
    if task.select_on_dispatch {
        return Err(CatalogError::Incomplete);
    }
    if matches!(task.phase, IntakePhase::Succeeded | IntakePhase::Refused) {
        tr.clear(&gate);
    } else {
        write(tr, &gate, task)?;
    }
    write(tr, &task_key(serial, task.request.request_id), task)
}

mod prepare;
pub(crate) use prepare::PrepareIntake;
mod reconciliation;
pub(crate) use reconciliation::{InboundPreview, InboundReconciliation};

async fn require_intake_source(
    tr: &Transaction,
    serial: &str,
    task: &IntakeTask,
    identity: Uuid,
) -> Result<()> {
    let plan = &task.plan;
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
    Ok(())
}

async fn commit_arrival(tr: &Transaction, ns: Uuid, serial: &str, task: &IntakeTask) -> Result<()> {
    history::check_identity(
        tr,
        serial,
        &task.plan.barcode,
        task.media_identity.ok_or(CatalogError::Incomplete)?,
        false,
    )
    .await?;
    let home = task.plan.destination.address;
    let logical = task.request.logical_library;
    let known = history::intake_home(tr, ns, serial, &task.plan.barcode, logical).await?;
    let assignment = ManagedCatalog::verified_assignment(tr, serial, &task.plan.barcode).await?;
    if logical_libraries::storage_library_at(tr, ns, serial, home)
        .await?
        .map(|(id, _)| id)
        != logical
        || assignment.as_ref().map(TapeAssignment::to_json) != task.assignment
        || known.is_none() != task.first_intake
    {
        return Err(CatalogError::OwnerFenced);
    }
    if !task.first_intake {
        history::arrive(
            tr,
            serial,
            ns,
            logical,
            &task.plan.barcode,
            home,
            &task.plan.map,
        )
        .await?;
    } else {
        history::record_first_intake(
            tr,
            ns,
            serial,
            task.request.logical_library,
            task.request.request_id,
            &task.plan,
        )
        .await?;
    }
    if let Some(export) = task.request.handoff_generation {
        let mut record = read_export(tr, serial, export)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if !matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
            || record.binding.plan.barcode != task.plan.barcode
            || record.binding.plan.destination.address != task.plan.source.address
        {
            return Err(CatalogError::OwnerFenced);
        }
        require_reservation(tr, serial, &record.binding).await?;
        for key in record.held_keys(serial) {
            tr.clear(&key);
        }
        record.phase = SharedExportPhase::Returned {
            operation: task.request.request_id,
        };
        save_export(tr, serial, &record)?;
    } else {
        if let Some(volume) = assignment.and_then(|a| a.volume_id) {
            unload::forget_custody(tr, volume);
        }
        door::consume_deposit(
            tr,
            serial,
            task.plan.source.address,
            task.deposit,
            &task.plan.barcode,
        )
        .await?;
    }

    Ok(())
}
