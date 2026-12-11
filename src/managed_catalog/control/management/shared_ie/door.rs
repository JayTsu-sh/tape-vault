//! Journal one authorized door cycle over the simulator's full physical lock domain.
use super::*;
use crate::scsi::transport::IeDoorCycle;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DoorRequest {
    pub(crate) request_id: Uuid,
    pub(crate) export: Option<Uuid>,
    pub(crate) handoff_generation: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) case: Option<Uuid>,
}

impl DoorRequest {
    pub(crate) fn valid(&self, pickup: bool) -> bool {
        !self.request_id.is_nil()
            && if let Some(case) = self.case {
                !case.is_nil() && self.export.is_none() && self.handoff_generation.is_none()
            } else if pickup {
                self.export.is_some_and(|export| {
                    !export.is_nil()
                        && export != self.request_id
                        && self.handoff_generation == Some(export)
                })
            } else {
                self.export.is_none() && self.handoff_generation.is_none()
            }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DoorScope {
    pub(crate) library_serial: String,
    lock_domain: String,
    pub(crate) ie_slots: Vec<u16>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DoorPhase {
    Pending,
    Issued,
    Closed,
    Refused,
    NeedsReconciliation,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DoorTask {
    version: u8,
    pub(crate) request: DoorRequest,
    domain: Uuid,
    namespace: Uuid,
    pub(crate) principal: Uuid,
    pub(crate) scope: DoorScope,
    claim: DeviceClaim,
    pub(crate) target: u16,
    layout: Uuid,
    pub(crate) barcode: Option<String>,
    pub(crate) target_generation: Option<[u8; 24]>,
    pub(crate) phase: DoorPhase,
    result: Option<String>,
}

impl DoorTask {
    pub(crate) fn action(&self) -> &'static str {
        if self.request.case.is_some() {
            "inspect_remove"
        } else if self.request.export.is_some() {
            "pickup"
        } else {
            "deposit"
        }
    }

    pub(crate) fn receipt(&self) -> Value {
        let serial = &self.scope.library_serial;
        let id = self.request.request_id;
        json!({"door_id":id, "status_url":format!("/libraries/{serial}/admin/ie-door-operations/{id}"),
            "action":self.action(),"export":self.request.export,"address":self.target,
            "state":self.phase,"result":self.result})
    }

    pub(crate) fn started_by(&self, claim: DeviceClaim) -> bool {
        self.claim == claim
    }
}

fn task_key(serial: &str, operation: Uuid) -> Vec<u8> {
    physical_key(serial, b'D', operation.as_bytes())
}

async fn original(
    tr: &Transaction,
    domain: Uuid,
    ns: Uuid,
    serial: &str,
    operation: Uuid,
) -> Result<Option<DoorTask>> {
    let saved = read::<DoorTask>(tr, &task_key(serial, operation)).await?;
    if saved.as_ref().is_some_and(|task| {
        task.domain != domain
            || task.namespace != ns
            || task.scope.library_serial != serial
            || task.request.request_id != operation
            || task.version != 3
    }) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(saved)
}

async fn pending_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<DoorTask>> {
    let key = native_device::library_gate(ns, serial);
    let Some(raw) = tr.get(&key, false).await? else {
        return Ok(None);
    };
    if raw.len() > MAX_RECORD_BYTES {
        return Err(CatalogError::Corrupt("站门工作记录过大"));
    }
    let gate: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("机械 gate 编码无效"))?;
    if gate["version"] != 3 {
        return Ok(None);
    }
    let saved = read::<DoorTask>(tr, &key)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if saved.scope.library_serial != serial
        || saved.namespace != ns
        || !matches!(saved.phase, DoorPhase::Pending | DoorPhase::Issued)
        || original(tr, saved.domain, ns, serial, saved.request.request_id)
            .await?
            .as_ref()
            != Some(&saved)
    {
        return Err(CatalogError::Corrupt("站门 gate 与原操作不符"));
    }
    Ok(Some(saved))
}

pub(in crate::managed_catalog::control) async fn door_gate_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<Value>> {
    Ok(pending_at(tr, ns, serial).await?.map(|task| {
        json!({"operation":task.request.request_id,"status":"running",
            "request":{"change":{"kind":"shared-ie-door"}}})
    }))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Deposit {
    pub(super) generation: Uuid,
    pub(super) layout: Uuid,
    pub(super) barcode: String,
    pub(super) placement: [u8; 24],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) quarantined: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Quarantine {
    case: Uuid,
    layout: Uuid,
    address: u16,
    removal: Option<Uuid>,
}

fn quarantine_key(serial: &str, address: u16) -> Vec<u8> {
    physical_key(serial, b'Z', &address.to_be_bytes())
}

fn case_key(serial: &str, case: Uuid) -> Vec<u8> {
    physical_key(serial, b'Y', case.as_bytes())
}

pub(super) async fn quarantine_case_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<Option<Uuid>> {
    Ok(read::<Quarantine>(tr, &quarantine_key(serial, address))
        .await?
        .map(|record| record.case))
}

pub(super) async fn isolate(
    tr: &Transaction,
    serial: &str,
    address: u16,
    layout: Uuid,
) -> Result<Uuid> {
    if let Some(case) = quarantine_case_at(tr, serial, address).await? {
        return Ok(case);
    }
    let case = Uuid::new_v4();
    write(
        tr,
        &quarantine_key(serial, address),
        &Quarantine {
            case,
            layout,
            address,
            removal: None,
        },
    )?;
    write(tr, &case_key(serial, case), &address)?;
    Ok(case)
}

fn deposit_key(serial: &str, address: u16) -> Vec<u8> {
    physical_key(serial, b'P', &address.to_be_bytes())
}

pub(super) async fn deposit_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<Option<Deposit>> {
    read(tr, &deposit_key(serial, address)).await
}

pub(in crate::managed_catalog::control) async fn blocking_deposits_at(
    tr: &Transaction,
    serial: &str,
) -> Result<Vec<Uuid>> {
    let prefix = physical_key(serial, b'P', &[]);
    let page = read_page(tr, &prefix, None, 256, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("待认领 I/E 槽过多"));
    }
    page.items
        .into_iter()
        .map(|(_, raw)| {
            serde_json::from_slice::<Deposit>(&raw)
                .map(|record| record.generation)
                .map_err(|_| CatalogError::Corrupt("待认领 I/E 记录无效"))
        })
        .collect()
}

async fn plan(
    tr: &Transaction,
    domain: Uuid,
    ns: Uuid,
    serial: &str,
    principal: Uuid,
    request: &DoorRequest,
) -> Result<DoorTask> {
    handoff::drive::require_admitting(tr, ns, serial).await?;
    let layout = layout_at(tr, serial)
        .await?
        .ok_or(CatalogError::Invalid("物理库未启用共享 I/E 布局"))?;
    let inventory = library_observations::current_ie_inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let (target, barcode, target_generation) = if let Some(case) = request.case {
        let address = read::<u16>(tr, &case_key(serial, case))
            .await?
            .ok_or(CatalogError::Invalid("共享 I/E 原核对记录不存在"))?;
        let known = read::<Quarantine>(tr, &quarantine_key(serial, address))
            .await?
            .filter(|known| {
                known.case == case && known.layout == layout.generation && known.removal.is_none()
            })
            .ok_or(CatalogError::Invalid("共享 I/E 原核对记录已改变"))?;
        let barcode = inventory
            .slots
            .get(&address)
            .and_then(|value| value.clone())
            .ok_or(CatalogError::Incomplete)?;
        (known.address, Some(barcode), None)
    } else if let Some(export) = request.export {
        let record = read_export(tr, serial, export)
            .await?
            .filter(|record| {
                record.binding.namespace == ns
                    && record.binding.layout == layout.generation
                    && matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
            })
            .ok_or(CatalogError::Invalid("原共享出库交接未确认或已结束"))?;
        let address = record.binding.plan.destination.address;
        let placement = record.target_placement.ok_or(CatalogError::Incomplete)?;
        require_reservation(tr, serial, &record.binding).await?;
        if inventory.slots.get(&address).and_then(Option::as_deref)
            != Some(record.binding.plan.barcode.as_str())
        {
            return Err(CatalogError::Incomplete);
        }
        (address, Some(record.binding.plan.barcode), Some(placement))
    } else {
        let mut selected = None;
        for &address in layout.slots.keys() {
            if inventory.slots.get(&address) == Some(&None)
                && export_at_address(tr, serial, address).await?.is_none()
                && deposit_at(tr, serial, address).await?.is_none()
                && quarantine_case_at(tr, serial, address).await?.is_none()
            {
                selected = Some(address);
                break;
            }
        }
        (selected.ok_or(CatalogError::PoolBusy)?, None, None)
    };
    let scope = DoorScope {
        library_serial: serial.to_owned(),
        lock_domain: "physical_station".into(),
        ie_slots: inventory.slots.into_keys().collect(),
    };
    Ok(DoorTask {
        version: 3,
        request: request.clone(),
        domain,
        namespace: ns,
        principal,
        scope,
        claim: inventory.claim,
        target,
        layout: layout.generation,
        barcode,
        target_generation,
        phase: DoorPhase::Pending,
        result: None,
    })
}

impl ManagedCatalog {
    pub(crate) async fn door_request_preview(
        &self,
        domain: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        principal: Uuid,
        request: &DoorRequest,
    ) -> Result<DoorTask> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        if let Some(saved) = original(&tr, domain, ns, serial, request.request_id).await? {
            return if saved.principal == principal && saved.request == *request {
                Ok(saved)
            } else {
                Err(CatalogError::IdempotencyMismatch)
            };
        }
        plan(&tr, domain, ns, serial, principal, request).await
    }

    pub(crate) async fn request_ie_door(
        &self,
        route: ActiveLibraryRoute,
        preview: &DoorTask,
    ) -> Result<Value> {
        let serial = &preview.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, preview.domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(saved) =
                            original(&tr, preview.domain, ns, serial, preview.request.request_id)
                                .await?
                        {
                            if saved.principal != preview.principal
                                || saved.request != preview.request
                                || saved.scope != preview.scope
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(saved.receipt());
                        }
                        let current = plan(
                            &tr,
                            preview.domain,
                            ns,
                            serial,
                            preview.principal,
                            &preview.request,
                        )
                        .await?;
                        if current != *preview {
                            return Err(CatalogError::OwnerFenced);
                        }
                        exclusion::require_available_at(&tr, ns, serial).await?;
                        native_device::require_library_available(&tr, ns, serial).await?;
                        write(&tr, &task_key(serial, preview.request.request_id), preview)?;
                        write(&tr, &native_device::library_gate(ns, serial), preview)?;
                        Ok(preview.receipt())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn ie_door_status(
        &self,
        domain: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        principal: Uuid,
        door: Uuid,
    ) -> Result<Option<DoorTask>> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        Ok(original(&tr, domain, ns, serial, door)
            .await?
            .filter(|task| task.principal == principal))
    }

    pub(crate) async fn ie_door_work(
        &self,
        route: ActiveLibraryRoute,
        serial: &str,
        claim: DeviceClaim,
    ) -> Result<Option<DoorTask>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(task) = pending_at(&tr, ns, serial).await? else {
            return Ok(None);
        };
        require_management_domain(&tr, task.domain).await?;
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        Ok(Some(task))
    }

    pub(crate) async fn issue_ie_door(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: &DoorTask,
        approved: bool,
    ) -> Result<bool> {
        let serial = &task.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if task.phase != DoorPhase::Pending
                            || pending_at(&tr, ns, serial).await?.as_ref() != Some(task)
                        {
                            return Ok(false);
                        }
                        let mut next = task.clone();
                        if approved {
                            handoff::drive::require_admitting(&tr, ns, serial).await?;
                            if !task.started_by(claim) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            next.phase = DoorPhase::Issued;
                            library_observations::invalidate_storage_placements(&tr, ns, serial);
                            write(&tr, &native_device::library_gate(ns, serial), &next)?;
                        } else {
                            next.phase = DoorPhase::Refused;
                            next.result = Some("door_preconditions_not_met".into());
                            tr.clear(&native_device::library_gate(ns, serial));
                        }
                        write(&tr, &task_key(serial, task.request.request_id), &next)?;
                        Ok(approved)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn settle_ie_door(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: &DoorTask,
        cycle: &IeDoorCycle,
        inventory: &Value,
        placement: Option<[u8; 24]>,
        storage: Option<&BTreeMap<u16, [u8; 24]>>,
    ) -> Result<()> {
        let serial = &task.scope.library_serial;
        library_observations::validate_storage_placements(serial, claim, inventory, storage)?;
        if cycle.operation != task.request.request_id || cycle.open {
            return Err(CatalogError::Incomplete);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if task.phase != DoorPhase::Issued
                            || pending_at(&tr, ns, serial).await?.as_ref() != Some(task)
                            || layout_at(&tr, serial)
                                .await?
                                .map(|layout| layout.generation)
                                != Some(task.layout)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut next = task.clone();
                        next.phase = DoorPhase::Closed;
                        let volumes = inventory["volumes"]
                            .as_array()
                            .ok_or(CatalogError::Incomplete)?;
                        let current = volumes
                            .iter()
                            .find(|volume| volume["address"] == task.target);
                        next.result = Some(
                            match cycle.changes.as_slice() {
                                [] if cycle.evidence_complete
                                    && current.and_then(|row| row["barcode"].as_str())
                                        == task.barcode.as_deref() =>
                                {
                                    "unchanged"
                                }
                                [change]
                                    if cycle.evidence_complete
                                        && change.address == task.target
                                        && !change.inserted
                                        && current.is_none()
                                        && task.barcode.as_deref()
                                            == Some(change.barcode.as_str()) =>
                                {
                                    if let Some(case) = task.request.case {
                                        let key = quarantine_key(serial, task.target);
                                        let mut record = read::<Quarantine>(&tr, &key)
                                            .await?
                                            .filter(|record| {
                                                record.case == case && record.removal.is_none()
                                            })
                                            .ok_or(CatalogError::OwnerFenced)?;
                                        record.removal = Some(task.request.request_id);
                                        write(&tr, &key, &record)?;
                                        next.phase = DoorPhase::NeedsReconciliation;
                                        "removed_pending_verification"
                                    } else {
                                        let export =
                                            task.request.export.ok_or(CatalogError::Incomplete)?;
                                        let mut record = read_export(&tr, serial, export)
                                            .await?
                                            .ok_or(CatalogError::Incomplete)?;
                                        if !matches!(
                                            record.phase,
                                            SharedExportPhase::AwaitingPickup { .. }
                                        ) {
                                            return Err(CatalogError::OwnerFenced);
                                        }
                                        require_reservation(&tr, serial, &record.binding).await?;
                                        for key in reservation_keys(serial, &record.binding) {
                                            tr.clear(&key);
                                        }
                                        record.phase = SharedExportPhase::PickedUp {
                                            door: task.request.request_id,
                                        };
                                        save_export(&tr, serial, &record)?;
                                        "picked_up"
                                    }
                                }
                                [change]
                                    if cycle.evidence_complete
                                        && change.address == task.target
                                        && change.inserted
                                        && task.request.export.is_none()
                                        && task.request.case.is_none()
                                        && current.and_then(|row| row["barcode"].as_str())
                                            == Some(change.barcode.as_str()) =>
                                {
                                    let placement = placement.ok_or(CatalogError::Incomplete)?;
                                    if deposit_at(&tr, serial, task.target).await?.is_some() {
                                        return Err(CatalogError::PoolBusy);
                                    }
                                    write(
                                        &tr,
                                        &deposit_key(serial, task.target),
                                        &Deposit {
                                            generation: task.request.request_id,
                                            layout: task.layout,
                                            barcode: change.barcode.clone(),
                                            placement,
                                            quarantined: false,
                                        },
                                    )?;
                                    "pending_claim"
                                }
                                _ => {
                                    next.phase = DoorPhase::NeedsReconciliation;
                                    for &address in &task.scope.ie_slots {
                                        if cycle.evidence_complete
                                            && address != task.target
                                            && !cycle
                                                .changes
                                                .iter()
                                                .any(|change| change.address == address)
                                        {
                                            continue;
                                        }
                                        let case =
                                            isolate(&tr, serial, address, task.layout).await?;
                                        if let Some(deposit) =
                                            deposit_at(&tr, serial, address).await?
                                        {
                                            quarantine_deposit_at(
                                                &tr,
                                                serial,
                                                address,
                                                deposit.generation,
                                            )
                                            .await?;
                                        }
                                        if let Some(mut record) =
                                            export_at_address(&tr, serial, address).await?
                                        {
                                            record.phase = SharedExportPhase::NeedsReconciliation {
                                                door: case,
                                            };
                                            save_export(&tr, serial, &record)?;
                                        }
                                    }
                                    "door_inventory_changed"
                                }
                            }
                            .into(),
                        );
                        library_observations::commit_changer_inventory_at(
                            &tr, ns, serial, claim, inventory,
                        )
                        .await?;
                        library_observations::write_storage_placements_at(
                            &tr, ns, serial, inventory, storage,
                        );
                        write(&tr, &task_key(serial, task.request.request_id), &next)?;
                        tr.clear(&native_device::library_gate(ns, serial));
                        Ok(())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

pub(super) async fn quarantine_deposit_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
    generation: Uuid,
) -> Result<()> {
    let mut saved = deposit_at(tr, serial, address)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if saved.generation != generation {
        return Err(CatalogError::OwnerFenced);
    }
    saved.quarantined = true;
    write(tr, &deposit_key(serial, address), &saved)
}

pub(super) async fn consume_deposit(
    tr: &Transaction,
    serial: &str,
    address: u16,
    generation: Uuid,
    barcode: &str,
) -> Result<()> {
    let saved = deposit_at(tr, serial, address)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if saved.generation != generation || saved.barcode != barcode {
        return Err(CatalogError::OwnerFenced);
    }
    tr.clear(&deposit_key(serial, address));
    Ok(())
}
