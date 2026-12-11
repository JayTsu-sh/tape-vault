//! Return a deposited, previously recorded cartridge to its verified storage home.
use super::*;
use crate::scsi::transport::IeLockState;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntakeRequest {
    pub(crate) request_id: Uuid,
    pub(crate) logical_library: Uuid,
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
    Unlocking { lock: [u8; 24], arrived: bool },
    Succeeded,
    Refused,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntakeTask {
    version: u8,
    pub(crate) request: IntakeRequest,
    pub(crate) scope: MoveBatchScope,
    pub(crate) principal: Uuid,
    pub(crate) plan: MovePlan,
    pub(crate) placement: [u8; 24],
    pub(crate) phase: IntakePhase,
    claim: DeviceClaim,
    pub(super) domain: Uuid,
    namespace: Uuid,
    layout: Uuid,
    deposit: Uuid,
    pub(super) assignment: Option<Value>,
    first_intake: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    media_identity: Option<Uuid>,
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

    pub(crate) fn receipt(&self) -> Value {
        let serial = &self.scope.library_serial;
        let id = self.request.request_id;
        json!({"operation":id,"deposit_generation":self.deposit,
            "source":self.plan.source.address,"target":self.plan.destination.address,
            "barcode":self.plan.barcode,"logical_library":self.request.logical_library,
            "execution":self.phase,"status_url":format!("/libraries/{serial}/admin/ie-intakes/{id}")})
    }
}

fn task_key(serial: &str, operation: Uuid) -> Vec<u8> {
    physical_key(serial, b'I', operation.as_bytes())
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

async fn pending_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<IntakeTask>> {
    let key = native_device::library_gate(ns, serial);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    if raw.len() > MAX_RECORD_BYTES {
        return Err(CatalogError::Corrupt("intake 机械 gate 过大"));
    }
    let raw: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("机械 gate 编码无效"))?;
    if raw["version"] != 4 {
        return Ok(None);
    }
    let task = read::<IntakeTask>(tr, &key)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if !matches!(
        task.phase,
        IntakePhase::Locking | IntakePhase::Moving { .. } | IntakePhase::Unlocking { .. }
    ) || task_at(tr, ns, serial, task.request.request_id)
        .await?
        .as_ref()
        != Some(&task)
    {
        return Err(CatalogError::Corrupt("intake 机械 gate 与原操作不符"));
    }
    Ok(Some(task))
}

pub(in crate::managed_catalog::control) async fn intake_gate_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<Value>> {
    Ok(pending_at(tr, ns, serial).await?.map(|task|
        json!({"status":"running","operation":task.request.request_id,"request":{"change":{
            "kind":"shared-ie-intake","logical_library":task.request.logical_library,
            "barcode":task.plan.barcode,"pool":task.assignment.map(|value| value["pool"].clone())}}})))
}

pub(super) async fn plan(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    principal: Uuid,
    barcode: &str,
    request: &IntakeRequest,
) -> Result<IntakeTask> {
    handoff::drive::require_admitting(tr, ns, serial).await?;
    let inventory = library_observations::current_ie_inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let source = inventory
        .slots
        .iter()
        .find_map(|(&address, value)| (value.as_deref() == Some(barcode)).then_some(address))
        .ok_or(CatalogError::Invalid("条码没有当前放入记录"))?;
    let layout = layout_at(tr, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if !layout
        .slots
        .get(&source)
        .is_some_and(|slot| slot.libraries.contains(&request.logical_library))
    {
        return Err(CatalogError::Invalid("I/E 槽与目标逻辑库授权不符"));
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
    let identity = identity
        .filter(|id| !id.is_nil())
        .ok_or(CatalogError::Incomplete)?;
    if !inventory.data_slots.contains(&source) {
        return Err(CatalogError::Invalid("入库介质类型待核对"));
    }
    history::check_identity(tr, serial, barcode, identity, false).await?;
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    let known = history::verified_home(tr, ns, serial, barcode, request.logical_library).await?;
    let first_intake = known.is_none();
    if first_intake && request.handoff_generation.is_some() {
        return Err(CatalogError::Corrupt("共享收回缺少原 home 证明"));
    }
    let (home, map) =
        match known {
            Some(known) => known,
            None if assignment.is_some() => {
                return Err(CatalogError::Invalid("已登记磁带缺少已核对的历史 home"));
            }
            None => {
                let map = history::coverage_geometry(tr, ns, serial).await?.ok_or(
                    CatalogError::Invalid("介质历史覆盖未验证，需要先核对原归属"),
                )?;
                let address = select_unclaimed_home(
                    tr,
                    ns,
                    serial,
                    request.logical_library,
                    &map,
                    &inventory.occupied_storage,
                )
                .await?;
                (address, map)
            }
        };
    if inventory.occupied_storage.contains(&home) {
        return Err(CatalogError::PoolBusy);
    }
    if logical_libraries::storage_library_at(tr, ns, serial, home)
        .await?
        .is_none_or(|(logical, _)| logical != request.logical_library)
    {
        return Err(CatalogError::Invalid("原 home 已不属于目标逻辑带库"));
    }
    if let Some(assigned) = &assignment {
        if assigned.namespace != ns || assigned.online {
            return Err(CatalogError::Invalid("归库带的原归属或离线状态不符"));
        }
        logical_libraries::require_pool_scope_at(
            tr,
            ns,
            serial,
            assigned.pool_id,
            Some(request.logical_library),
        )
        .await?;
    }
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
    Ok(IntakeTask {
        version: 4,
        request: request.clone(),
        scope: MoveBatchScope {
            library_serial: serial.to_owned(),
            logical_library: Some(request.logical_library),
        },
        principal,
        plan: move_plan,
        placement,
        phase: IntakePhase::Locking,
        claim: inventory.claim,
        domain,
        namespace: ns,
        layout: layout.generation,
        deposit: generation,
        assignment: assignment.as_ref().map(TapeAssignment::to_json),
        first_intake,
        media_identity: Some(identity),
        cancel_requested: false,
        batch: None,
    })
}

async fn select_unclaimed_home(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Uuid,
    map: &ElementAddressMap,
    occupied: &BTreeSet<u16>,
) -> Result<u16> {
    let mut candidates = Vec::new();
    for offset in 0..map.storage_count {
        let address = map
            .storage_start
            .checked_add(offset)
            .ok_or(CatalogError::Corrupt("原存储槽布局越界"))?;
        if !occupied.contains(&address)
            && logical_libraries::storage_library_at(tr, ns, serial, address)
                .await?
                .is_some_and(|(owner, _)| owner == logical)
            && !history::uses_storage_at(tr, serial, &[address]).await?
        {
            candidates.push(address);
        }
    }
    let claims: BTreeSet<_> = native_device::home_claims_in(tr, ns, serial, &candidates)
        .await?
        .into_iter()
        .chain(moves::home_claims_in(tr, ns, serial, &candidates).await?)
        .map(|(address, _)| address)
        .collect();
    candidates
        .into_iter()
        .find(|address| !claims.contains(address))
        .ok_or(CatalogError::PoolBusy)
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
    ) -> Result<IntakeTask> {
        validate_barcode(barcode)?;
        if request.request_id.is_nil()
            || request.logical_library.is_nil()
            || request
                .handoff_generation
                .is_some_and(|id| id.is_nil() || id == request.request_id)
        {
            return Err(CatalogError::Invalid("intake 原操作或逻辑库无效"));
        }
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(task) = task_at(&tr, ns, serial, request.request_id).await? {
            if task.principal != principal
                || task.domain != domain
                || task.request != *request
                || task.plan.barcode != barcode
            {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(task);
        }
        plan(&tr, ns, serial, domain, principal, barcode, request).await
    }

    pub(crate) async fn request_ie_intake(
        &self,
        route: ActiveLibraryRoute,
        task: &IntakeTask,
    ) -> Result<Value> {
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
                            if saved.principal != task.principal
                                || saved.domain != task.domain
                                || saved.request != task.request
                                || saved.plan.barcode != task.plan.barcode
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(saved.receipt());
                        }
                        if plan(
                            &tr,
                            ns,
                            serial,
                            task.domain,
                            task.principal,
                            &task.plan.barcode,
                            &task.request,
                        )
                        .await?
                            != *task
                        {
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
    ) -> Result<Option<IntakeTask>> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        Ok(task_at(&tr, ns, serial, operation)
            .await?
            .filter(|task| task.principal == principal))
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
            drop(tr);
            return self.try_arm_queued_return(route, serial, claim).await;
        };
        require_management_domain(&tr, task.domain).await?;
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        Ok(Some(task))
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
                        if command.is_nil()
                            || !observation.confirms_intake(&task.plan, false, !task.is_return())
                            || observation.target_placement != Some(task.placement)
                            || observation.target_identity != task.media_identity
                            || task.media_identity.is_none()
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        let current = plan(
                            &tr,
                            ns,
                            serial,
                            task.domain,
                            task.principal,
                            &task.plan.barcode,
                            &task.request,
                        )
                        .await?;
                        if !task.same_bound_path(&current) {
                            return Err(CatalogError::Incomplete);
                        }
                        let mut next = task.clone();
                        next.phase = IntakePhase::Moving {
                            command,
                            lock: observation.continuity,
                        };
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

    pub(crate) async fn require_ie_intake_move(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        serial: &str,
        operation: Uuid,
        command: Uuid,
    ) -> Result<()> {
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
                Ok(())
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
                            (
                                IntakePhase::Locking,
                                IntakeProof::Abandon(IeLockState::Available),
                            ) => IntakePhase::Refused,
                            (
                                IntakePhase::Locking,
                                IntakeProof::Abandon(IeLockState::Locked(lock)),
                            ) => IntakePhase::Unlocking {
                                lock,
                                arrived: false,
                            },
                            (
                                IntakePhase::Moving { lock, .. },
                                IntakeProof::Arrived {
                                    observed,
                                    inventory,
                                    storage,
                                },
                            ) => {
                                if lock != observed.continuity
                                    || task.media_identity.is_none()
                                    || observed.source_identity != task.media_identity
                                    || !observed.confirms_intake(
                                        &task.plan,
                                        true,
                                        !task.is_return(),
                                    )
                                {
                                    return Err(CatalogError::Incomplete);
                                }
                                if task.first_intake {
                                    history::record_first_intake(
                                        &tr,
                                        ns,
                                        serial,
                                        task.request.logical_library,
                                        task.request.request_id,
                                        &task.plan,
                                    )
                                    .await?;
                                }
                                if let Some(export) = task.request.handoff_generation {
                                    let mut record = read_export(&tr, serial, export)
                                        .await?
                                        .ok_or(CatalogError::Incomplete)?;
                                    if !matches!(
                                        record.phase,
                                        SharedExportPhase::AwaitingPickup { .. }
                                    ) || record.binding.plan.barcode != task.plan.barcode
                                        || record.binding.plan.destination.address
                                            != task.plan.source.address
                                    {
                                        return Err(CatalogError::OwnerFenced);
                                    }
                                    require_reservation(&tr, serial, &record.binding).await?;
                                    for key in reservation_keys(serial, &record.binding) {
                                        tr.clear(&key);
                                    }
                                    record.phase = SharedExportPhase::Returned {
                                        operation: task.request.request_id,
                                    };
                                    save_export(&tr, serial, &record)?;
                                } else {
                                    door::consume_deposit(
                                        &tr,
                                        serial,
                                        task.plan.source.address,
                                        task.deposit,
                                        &task.plan.barcode,
                                    )
                                    .await?;
                                }
                                library_observations::commit_changer_inventory_at(
                                    &tr, ns, serial, claim, inventory,
                                )
                                .await?;
                                library_observations::validate_element_placements(
                                    serial, claim, inventory, storage,
                                )?;
                                library_observations::write_element_placements_at(
                                    &tr, ns, serial, inventory, storage,
                                );
                                IntakePhase::Unlocking {
                                    lock,
                                    arrived: true,
                                }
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
    Abandon(IeLockState),
    Arrived {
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
    if matches!(task.phase, IntakePhase::Succeeded | IntakePhase::Refused) {
        tr.clear(&gate);
    } else {
        write(tr, &gate, task)?;
    }
    write(tr, &task_key(serial, task.request.request_id), task)
}
