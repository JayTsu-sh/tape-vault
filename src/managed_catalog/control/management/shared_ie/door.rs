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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) inspect_anomaly: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pickup_identity: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pickup_revision: Option<Uuid>,
    pub(crate) target_generation: Option<[u8; 24]>,
    pub(crate) phase: DoorPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) issue_revision: Option<[u8; 24]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflicting_removal_identity: Option<Uuid>,
    // Preserve superseded evidence with the request that replaced it.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_inspection: Option<Box<Quarantine>>,
    result: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DoorDecision {
    Approved,
    PreconditionsChanged,
    Revoked,
    Unavailable,
}

impl DoorTask {
    async fn pickup_current(&self, tr: &Transaction) -> Result<bool> {
        if self.request.export.is_none() {
            return Ok(true);
        }
        let Some((identity, barcode)) = self.pickup_identity.zip(self.barcode.as_deref()) else {
            return Ok(false);
        };
        match history::check_identity(tr, &self.scope.library_serial, barcode, identity, false)
            .await
        {
            Ok(revision) => Ok(revision == self.pickup_revision),
            Err(error) if matches!(error.domain(), CatalogError::Invalid(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn permits_inspection(&self, generation: Option<[u8; 24]>) -> bool {
        self.previous_inspection
            .as_ref()
            .is_none_or(|old| generation.is_some_and(|now| old.empty_generation() != Some(now)))
    }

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
    let Some(gate) = mechanical_gate_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if gate.version != 3 {
        return Ok(None);
    }
    pending_from(tr, ns, serial, &gate.raw).await.map(Some)
}

async fn pending_from(tr: &Transaction, ns: Uuid, serial: &str, raw: &[u8]) -> Result<DoorTask> {
    let saved: DoorTask = decode_record(raw)?;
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
    Ok(saved)
}

pub(super) async fn door_gate_from(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    raw: &[u8],
) -> Result<Option<Value>> {
    let task = pending_from(tr, ns, serial, raw).await?;
    Ok(Some(
        json!({"operation":task.request.request_id,"status":"running",
            "request":{"change":{"kind":"shared-ie-door"}}}),
    ))
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Deposit {
    pub(super) generation: Uuid,
    pub(super) layout: Uuid,
    pub(super) barcode: String,
    pub(super) placement: [u8; 24],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) quarantined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) media_identity: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
enum PickupRestore {
    Neighbor,
    Revoked { release: Uuid },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Quarantine {
    pub(super) case: Uuid,
    layout: Uuid,
    address: u16,
    removal: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    removal_proof: Option<RemovalProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pickup_command: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pickup_restore: Option<PickupRestore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pickup_identity_conflict: Option<Uuid>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    anomalous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inspected_empty: Option<[u8; 24]>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct RemovalProof {
    media_identity: Uuid,
    placement: Option<[u8; 24]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    replacement: Option<Deposit>,
}

impl Quarantine {
    fn empty_generation(&self) -> Option<[u8; 24]> {
        self.removal_proof
            .as_ref()
            .and_then(|p| p.placement)
            .or(self.inspected_empty)
    }
}

fn quarantine_key(serial: &str, address: u16) -> Vec<u8> {
    physical_key(serial, b'Z', &address.to_be_bytes())
}

fn case_key(serial: &str, case: Uuid) -> Vec<u8> {
    physical_key(serial, b'Y', case.as_bytes())
}

pub(super) async fn quarantine_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<Option<Quarantine>> {
    read(tr, &quarantine_key(serial, address)).await
}

pub(super) async fn isolate_after_handoff(
    tr: &Transaction,
    serial: &str,
    address: u16,
    layout: Uuid,
    release: Uuid,
) -> Result<Uuid> {
    let Some(mut record) = quarantine_at(tr, serial, address).await? else {
        return isolate(tr, serial, address, layout).await;
    };
    if record.layout != layout || record.address != address {
        return Err(CatalogError::OwnerFenced);
    }
    // Retain the original command and first release that broke continuity.
    if record.pickup_command.is_some()
        && !matches!(record.pickup_restore, Some(PickupRestore::Revoked { .. }))
    {
        record.pickup_restore = Some(PickupRestore::Revoked { release });
        write(tr, &quarantine_key(serial, address), &record)?;
    }
    Ok(record.case)
}

pub(super) async fn quarantine_case_at(
    tr: &Transaction,
    serial: &str,
    address: u16,
) -> Result<Option<Uuid>> {
    Ok(quarantine_at(tr, serial, address)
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
            removal_proof: None,
            pickup_command: None,
            pickup_restore: None,
            pickup_identity_conflict: None,
            anomalous: false,
            inspected_empty: None,
        },
    )?;
    write(tr, &case_key(serial, case), &address)?;
    Ok(case)
}

// A newer inventory must not erase an observed contradiction. Read only
// current shared slots, keep the original command and reservations, and
// persist the first different identity with the inventory publication.
pub(in crate::managed_catalog::control) async fn record_pickup_conflicts_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    media: &BTreeMap<u16, Uuid>,
) -> Result<()> {
    if media.is_empty() {
        return Ok(());
    }
    let Some(layout) = layout_at(tr, serial).await? else {
        return Ok(());
    };
    // A frozen handoff manifest must remain byte-identical. Acquisition
    // explicitly revokes the pre-release restoration permission.
    if let Err(error) = handoff::drive::require_admitting(tr, ns, serial).await {
        return if matches!(error.domain(), CatalogError::OwnerFenced) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let conflicts = futures_util::future::try_join_all(
        layout
            .slots
            .iter()
            .filter_map(|&address| media.get(&address).map(|&identity| (address, identity)))
            .map(|(address, identity)| {
                let layout = &layout;
                async move {
                    let Some(mut quarantine) = quarantine_at(tr, serial, address).await? else {
                        return Ok::<_, CatalogError>(None);
                    };
                    if quarantine.pickup_command.is_none()
                        || !matches!(quarantine.pickup_restore, Some(PickupRestore::Neighbor))
                        || quarantine.pickup_identity_conflict.is_some()
                        || quarantine.layout != layout.generation
                        || quarantine.address != address
                    {
                        return Ok(None);
                    }
                    let Some(export) = export_at_address(tr, serial, address).await? else {
                        return Ok(None);
                    };
                    if export.binding.namespace != ns
                        || export.binding.layout != layout.generation
                        || export.phase
                            != (SharedExportPhase::NeedsReconciliation {
                                door: quarantine.case,
                            })
                        || !export
                            .media_identity
                            .is_some_and(|original| !original.is_nil() && original != identity)
                    {
                        return Ok(None);
                    }
                    quarantine.pickup_identity_conflict = Some(identity);
                    quarantine.pickup_restore = None;
                    Ok(Some((address, quarantine)))
                }
            }),
    )
    .await?;
    for (address, quarantine) in conflicts.into_iter().flatten() {
        write(tr, &quarantine_key(serial, address), &quarantine)?;
    }
    Ok(())
}

pub(super) async fn isolate_door_export(
    tr: &Transaction,
    serial: &str,
    address: u16,
    case: Uuid,
    neighbor: bool,
    mut export: ExportRecord,
) -> Result<()> {
    if neighbor && let SharedExportPhase::AwaitingPickup { command } = export.phase {
        let key = quarantine_key(serial, address);
        let mut quarantine = read::<Quarantine>(tr, &key)
            .await?
            .filter(|quarantine| quarantine.case == case)
            .ok_or(CatalogError::Incomplete)?;
        if quarantine.pickup_command.is_none()
            && quarantine.pickup_restore.is_none()
            && quarantine.pickup_identity_conflict.is_none()
        {
            quarantine.pickup_command = Some(command);
            quarantine.pickup_restore = Some(PickupRestore::Neighbor);
            write(tr, &key, &quarantine)?;
        }
    }
    export.phase = SharedExportPhase::NeedsReconciliation { door: case };
    save_export(tr, serial, &export)
}

pub(super) fn deposit_key(serial: &str, address: u16) -> Vec<u8> {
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

async fn require_unclaimed_source(tr: &Transaction, serial: &str, address: u16) -> Result<()> {
    intake::waiting::require_free(tr, serial, address).await?;
    if batches::queued_returns(tr, serial)
        .await?
        .keys()
        .any(|(slot, _)| *slot == address)
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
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
    if layout.robot_only {
        return Err(CatalogError::Invalid("纯机械共享 I/E 禁止人工取放"));
    }
    let mut previous_inspection = None;
    let inspection = if let Some(case) = request.case {
        let address = read::<u16>(tr, &case_key(serial, case))
            .await?
            .ok_or(CatalogError::Invalid("共享 I/E 原核对记录不存在"))?;
        let known = quarantine_at(tr, serial, address)
            .await?
            .filter(|q| {
                q.case == case
                    && q.address == address
                    && q.layout == layout.generation
                    && layout.slots.contains(&address)
            })
            .ok_or(CatalogError::Invalid("共享 I/E 原核对记录已改变"))?;
        require_unclaimed_source(tr, serial, address).await?;
        if known.removal.is_some() {
            if known.pickup_command.is_some()
                || export_at_address(tr, serial, address).await?.is_some()
                || deposit_at(tr, serial, address).await?.is_some()
            {
                return Err(CatalogError::Invalid("原取空证明尚未失效或仍有交接占用"));
            }
            // Missing current evidence cannot invalidate an existing proof.
            let current =
                library_observations::current_ie_generation_at(tr, ns, serial, address, None)
                    .await?;
            if let Some(previous) = known.empty_generation()
                && current.is_none_or(|now| now == previous)
            {
                return Err(CatalogError::Invalid("未确认原空槽证明失效"));
            }
            previous_inspection = Some(Box::new(known.clone()));
        }
        // A malformed door sample cannot become a normal inventory. Authorize
        // inspection from the durable case and the entire original lock domain.
        if known.anomalous || previous_inspection.is_some() {
            let claim = crate::managed_catalog::drive_ownership::recall::inventory_changer_at(
                tr, ns, serial,
            )
            .await?
            .ok_or(CatalogError::Incomplete)?;
            return Ok(DoorTask {
                version: 3,
                request: request.clone(),
                domain,
                namespace: ns,
                principal,
                scope: DoorScope {
                    library_serial: serial.to_owned(),
                    lock_domain: "physical_station".into(),
                    ie_slots: layout.slots.iter().copied().collect(),
                },
                claim,
                target: address,
                layout: layout.generation,
                barcode: None,
                inspect_anomaly: true,
                previous_inspection,
                pickup_identity: None,
                pickup_revision: None,
                target_generation: None,
                phase: DoorPhase::Pending,
                issue_revision: None,
                conflicting_removal_identity: None,
                result: None,
            });
        }
        Some(address)
    } else {
        None
    };
    let inventory = library_observations::current_ie_inventory_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let (target, barcode, target_generation, pickup_identity) = if let Some(address) = inspection {
        let barcode = inventory
            .slots
            .get(&address)
            .cloned()
            .ok_or(CatalogError::Incomplete)?;
        if barcode.is_none()
            && (export_at_address(tr, serial, address).await?.is_some()
                || deposit_at(tr, serial, address).await?.is_some())
        {
            return Err(CatalogError::Invalid("已有交接或放入的空槽缺少原取走证明"));
        }
        (address, barcode, None, None)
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
        require_unclaimed_source(tr, serial, address).await?;
        let placement = record.target_placement.ok_or(CatalogError::Incomplete)?;
        require_reservation(tr, serial, &record.binding).await?;
        if inventory.slots.get(&address).and_then(Option::as_deref)
            != Some(record.binding.plan.barcode.as_str())
        {
            return Err(CatalogError::Incomplete);
        }
        let identity = record
            .media_identity
            .filter(|id| !id.is_nil())
            .ok_or(CatalogError::Incomplete)?;
        if inventory
            .ie_media
            .get(&address)
            .is_some_and(|id| *id != identity)
        {
            return Err(CatalogError::Incomplete);
        }
        (
            address,
            Some(record.binding.plan.barcode),
            Some(placement),
            Some(identity),
        )
    } else {
        let mut selected = None;
        for &address in &layout.slots {
            if inventory.deposit_slots.contains(&address)
                && inventory.slots.get(&address) == Some(&None)
                && export_at_address(tr, serial, address).await?.is_none()
                && deposit_at(tr, serial, address).await?.is_none()
                && quarantine_case_at(tr, serial, address).await?.is_none()
            {
                selected = Some(address);
                break;
            }
        }
        (selected.ok_or(CatalogError::PoolBusy)?, None, None, None)
    };
    let pickup_revision = match pickup_identity.zip(barcode.as_deref()) {
        Some((identity, label)) => {
            history::check_identity(tr, serial, label, identity, false).await?
        }
        None => None,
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
        inspect_anomaly: false,
        previous_inspection,
        target_generation,
        pickup_identity,
        pickup_revision,
        phase: DoorPhase::Pending,
        issue_revision: None,
        conflicting_removal_identity: None,
        result: None,
    })
}

// Only a confirmed cycle consumes the neighbor restoration proof. A
// revoked, unused permit never reaches either closed-cycle settlement.
async fn retire_inspected_pickup(tr: &Transaction, task: &DoorTask) -> Result<()> {
    if let Some(case) = task.request.case {
        let serial = &task.scope.library_serial;
        let mut record = quarantine_at(tr, serial, task.target)
            .await?
            .filter(|q| q.case == case && q.layout == task.layout)
            .ok_or(CatalogError::OwnerFenced)?;
        if record.pickup_command.take().is_some() {
            record.pickup_restore = None;
            write(tr, &quarantine_key(serial, task.target), &record)?;
        }
    }
    Ok(())
}

// Another slot's events can require isolation without invalidating a
// complete, unambiguous removal at the authorized target.
pub(super) async fn isolate_cycle(
    tr: &Transaction,
    task: &mut DoorTask,
    cycle: &IeDoorCycle,
    conflicts: &[u16],
    target: Option<([u8; 24], Option<&str>, Option<Uuid>)>,
) -> Result<&'static str> {
    let serial = &task.scope.library_serial;
    let mut result = if conflicts.is_empty() {
        "door_inventory_changed"
    } else {
        "door_inventory_conflict"
    };
    for &address in &task.scope.ie_slots {
        let mut changes = cycle.changes.iter().filter(|c| c.address == address);
        let first = changes.next();
        if address != task.target
            && !conflicts.contains(&address)
            && cycle.evidence_complete
            && first.is_none()
        {
            continue;
        }
        let case = isolate(tr, serial, address, task.layout).await?;
        let mut record = quarantine_at(tr, serial, address)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let export = export_at_address(tr, serial, address).await?;
        let deposit = deposit_at(tr, serial, address).await?;
        if export.is_some() && deposit.is_some() {
            return Err(CatalogError::OwnerFenced);
        }
        let pickup = task.request.export.is_some_and(|id| {
            export.as_ref().is_some_and(|e| {
                e.binding.operation == id
                    && task.request.handoff_generation == Some(id)
                    && e.target_placement == task.target_generation
                    && matches!(e.phase, SharedExportPhase::AwaitingPickup { .. })
            })
        });
        if address == task.target
            && cycle.evidence_complete
            && record.removal.is_none()
            && (task.request.case == Some(case) || pickup)
            && let Some(change) = first
            && !change.inserted
        {
            let expected = export
                .as_ref()
                .and_then(|e| e.media_identity)
                .or_else(|| deposit.as_ref().and_then(|d| d.media_identity));
            if pickup
                && let Some((wanted, actual)) = expected.zip(change.media_identity)
                && wanted != actual
            {
                task.conflicting_removal_identity = Some(actual);
                result = "pickup_identity_mismatch";
            } else if task.inspect_anomaly
                || task.barcode.as_deref() == Some(change.barcode.as_str())
            {
                // A complete event retains its identity even without a generation.
                // Later inventory must match the original close or event token.
                let (placement, current, observed) =
                    match (cycle.empty_generations.get(&address), target) {
                        (Some(token), _) => (Some(*token), None, None),
                        (None, Some((token, Some(label), id))) => (Some(token), Some(label), id),
                        (None, Some((_, None, id))) => (None, None, id),
                        (None, None) => (None, None, None),
                    };
                match (changes.next(), current) {
                    (None, None)
                        if observed.is_none()
                            && (export.is_none() && deposit.is_none()
                                || expected.is_some_and(|id| {
                                    !id.is_nil() && change.media_identity == Some(id)
                                })) =>
                    {
                        record.removal = Some(task.request.request_id);
                        record.inspected_empty = placement;
                        record.removal_proof =
                            change.media_identity.map(|media_identity| RemovalProof {
                                media_identity,
                                placement,
                                replacement: None,
                            });
                        result = "removed_pending_verification";
                    }
                    (Some(insert), Some(label))
                        if insert.inserted
                            && let Some(placement) = placement
                            && changes.next().is_none()
                            && insert.barcode == label
                            && !conflicts.contains(&address)
                            && let Some(removed) = change
                                .media_identity
                                .filter(|id| !id.is_nil() && Some(*id) == expected)
                            && let Some(inserted) = insert.media_identity.filter(|id| {
                                !id.is_nil() && *id != removed && observed == Some(*id)
                            }) =>
                    {
                        record.removal = Some(task.request.request_id);
                        record.removal_proof = Some(RemovalProof {
                            media_identity: removed,
                            placement: Some(placement),
                            replacement: Some(Deposit {
                                generation: task.request.request_id,
                                layout: task.layout,
                                placement,
                                barcode: insert.barcode.clone(),
                                media_identity: Some(inserted),
                                quarantined: change.barcode == insert.barcode
                                    || export
                                        .as_ref()
                                        .is_some_and(|e| e.binding.plan.barcode == insert.barcode)
                                    || deposit
                                        .as_ref()
                                        .is_some_and(|d| d.barcode == insert.barcode),
                            }),
                        });
                        result = "replacement_pending_verification";
                    }
                    _ => {}
                }
            }
        }
        if !conflicts.is_empty() {
            record.anomalous = true;
            record.pickup_command = None;
            record.pickup_restore = None;
        }
        write(tr, &quarantine_key(serial, address), &record)?;
        if let Some(deposit) = deposit {
            quarantine_deposit_at(tr, serial, address, deposit.generation).await?;
        }
        if let Some(export) = export {
            isolate_door_export(
                tr,
                serial,
                address,
                case,
                conflicts.is_empty() && address != task.target,
                export,
            )
            .await?;
        }
    }
    Ok(result)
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
        decision: DoorDecision,
        revision: Option<[u8; 24]>,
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
                        let approved =
                            decision == DoorDecision::Approved && task.pickup_current(&tr).await?;
                        if approved {
                            handoff::drive::require_admitting(&tr, ns, serial).await?;
                            if !task.started_by(claim) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            if let Some(previous) = &task.previous_inspection {
                                let address = task.target;
                                if quarantine_at(&tr, serial, address).await?.as_ref()
                                    != Some(previous.as_ref())
                                    || export_at_address(&tr, serial, address).await?.is_some()
                                    || deposit_at(&tr, serial, address).await?.is_some()
                                {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                let mut reopened = previous.as_ref().clone();
                                reopened.removal = None;
                                reopened.inspected_empty = None;
                                reopened.removal_proof = None;
                                write(&tr, &quarantine_key(serial, address), &reopened)?;
                            }
                            next.phase = DoorPhase::Issued;
                            next.issue_revision = Some(revision.ok_or(CatalogError::Incomplete)?);
                            library_observations::invalidate_element_placements(&tr, ns, serial);
                            write(&tr, &native_device::library_gate(ns, serial), &next)?;
                        } else {
                            next.phase = DoorPhase::Refused;
                            next.result = Some(
                                match decision {
                                    DoorDecision::Revoked => "authorization_revoked",
                                    DoorDecision::Unavailable => "authorization_unavailable",
                                    _ => "door_preconditions_not_met",
                                }
                                .into(),
                            );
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

    pub(crate) async fn settle_unused_ie_door(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: &DoorTask,
    ) -> Result<()> {
        let serial = &task.scope.library_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        require_management_domain(&tr, task.domain).await?;
                        if task.phase != DoorPhase::Issued
                            || task.issue_revision.is_none()
                            || pending_at(&tr, ns, serial).await?.as_ref() != Some(task)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut next = task.clone();
                        next.phase = DoorPhase::Refused;
                        next.result = Some("door_not_opened".into());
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

    pub(crate) async fn isolate_closed_door(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: &DoorTask,
        cycle: &IeDoorCycle,
        conflicts: &[u16],
        target: Option<([u8; 24], Option<&str>, Option<Uuid>)>,
    ) -> Result<()> {
        let serial = &task.scope.library_serial;
        if cycle.open
            || cycle.operation != task.request.request_id
            || conflicts.is_empty()
            || conflicts
                .iter()
                .any(|address| !task.scope.ie_slots.contains(address))
        {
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
                            || layout_at(&tr, serial).await?.map(|l| l.generation)
                                != Some(task.layout)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut next = task.clone();
                        retire_inspected_pickup(&tr, task).await?;
                        next.phase = DoorPhase::NeedsReconciliation;
                        next.result = Some(
                            isolate_cycle(&tr, &mut next, cycle, conflicts, target)
                                .await?
                                .into(),
                        );
                        logical_libraries::note_mechanical_observation_stale(&tr, ns, serial);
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
        library_observations::validate_element_placements(serial, claim, inventory, storage)?;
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
                        retire_inspected_pickup(&tr, task).await?;
                        next.phase = DoorPhase::Closed;
                        let volumes = inventory["volumes"]
                            .as_array()
                            .ok_or(CatalogError::Incomplete)?;
                        let current = volumes
                            .iter()
                            .find(|volume| volume["address"] == task.target);
                        let identity = current
                            .and_then(|row| row["media_identity"].as_str()?.parse::<Uuid>().ok())
                            .filter(|id| !id.is_nil());
                        let placement = placement.filter(|token| match current {
                            Some(_) => !cycle.empty_generations.contains_key(&task.target),
                            None => cycle.empty_generations.get(&task.target) == Some(token),
                        });
                        let target = placement.map(|p| {
                            (p, current.and_then(|row| row["barcode"].as_str()), identity)
                        });
                        let pickup_current = task.pickup_current(&tr).await?;
                        next.result = Some(
                            match cycle.changes.as_slice() {
                                [] if cycle.evidence_complete
                                    && pickup_current
                                    && (task.request.export.is_none()
                                        || task.pickup_identity.is_some_and(|expected| {
                                            identity == Some(expected)
                                                && placement.is_some()
                                                && placement == task.target_generation
                                        }))
                                    && current.and_then(|row| row["barcode"].as_str())
                                        == task.barcode.as_deref() =>
                                {
                                    if let Some(case) =
                                        task.request.case.filter(|_| current.is_none())
                                    {
                                        let key = quarantine_key(serial, task.target);
                                        let mut record = read::<Quarantine>(&tr, &key)
                                            .await?
                                            .filter(|record| {
                                                record.case == case && record.removal.is_none()
                                            })
                                            .ok_or(CatalogError::OwnerFenced)?;
                                        record.inspected_empty =
                                            Some(placement.ok_or(CatalogError::Incomplete)?);
                                        record.removal = Some(task.request.request_id);
                                        write(&tr, &key, &record)?;
                                        next.phase = DoorPhase::NeedsReconciliation;
                                        "removed_pending_verification"
                                    } else {
                                        "unchanged"
                                    }
                                }
                                [change]
                                    if cycle.evidence_complete
                                        && change.address == task.target
                                        && !change.inserted
                                        && current.is_none()
                                        && (task.inspect_anomaly
                                            || task.barcode.as_deref()
                                                == Some(change.barcode.as_str())) =>
                                {
                                    let mut pickup = None;
                                    if let Some(export) = task.request.export {
                                        let record = read_export(&tr, serial, export)
                                            .await?
                                            .ok_or(CatalogError::Incomplete)?;
                                        if !matches!(
                                            record.phase,
                                            SharedExportPhase::AwaitingPickup { .. }
                                        ) {
                                            return Err(CatalogError::OwnerFenced);
                                        }
                                        require_reservation(&tr, serial, &record.binding).await?;
                                        if placement.is_some()
                                            && pickup_current
                                            && record.media_identity.is_some_and(|id| {
                                                !id.is_nil() && change.media_identity == Some(id)
                                            })
                                        {
                                            pickup = Some(record);
                                        }
                                    }
                                    if let Some(mut record) = pickup {
                                        for key in record.held_keys(serial) {
                                            tr.clear(&key);
                                        }
                                        record.phase = SharedExportPhase::PickedUp {
                                            door: task.request.request_id,
                                        };
                                        save_export(&tr, serial, &record)?;
                                        "picked_up"
                                    } else {
                                        next.phase = DoorPhase::NeedsReconciliation;
                                        isolate_cycle(&tr, &mut next, cycle, &[], target).await?
                                    }
                                }
                                [change]
                                    if cycle.evidence_complete
                                        && change.address == task.target
                                        && change.inserted
                                        && identity.is_some()
                                        && identity == change.media_identity
                                        && placement.is_some()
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
                                            media_identity: change.media_identity,
                                        },
                                    )?;
                                    "pending_claim"
                                }
                                _ => {
                                    next.phase = DoorPhase::NeedsReconciliation;
                                    isolate_cycle(&tr, &mut next, cycle, &[], target).await?
                                }
                            }
                            .into(),
                        );
                        library_observations::commit_changer_inventory_with_elements_at(
                            &tr, ns, serial, claim, inventory, storage,
                        )
                        .await?;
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemovalReconciliation {
    pub(crate) request_id: Uuid,
    pub(crate) case_id: Uuid,
    pub(crate) address: u16,
    pub(crate) original_generation: Uuid,
    pub(crate) removal_id: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RemovalReceipt {
    domain: Uuid,
    namespace: Uuid,
    principal: Uuid,
    request: RemovalReconciliation,
    status: String,
    replacement: Option<Deposit>,
    new_case: Option<Uuid>,
}

impl RemovalReceipt {
    fn response(&self) -> Value {
        let mut response = json!({"reconciliation_id":self.request.request_id,"case_id":self.request.case_id,
            "original_generation":self.request.original_generation,"removal_id":self.request.removal_id,
            "address":self.request.address,"status":self.status});
        if let Some(deposit) = &self.replacement {
            response["deposit_generation"] = json!(deposit.generation);
            response["barcode"] = json!(deposit.barcode);
            response["deposit_case_id"] = json!(self.new_case);
        }
        response
    }
}

impl ManagedCatalog {
    /// Settle an operator removal only when the immutable identity in the
    /// controller's door log agrees with the original reservation.
    pub(crate) async fn reconcile_ie_removal(
        &self,
        domain: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        principal: Uuid,
        request: &RemovalReconciliation,
    ) -> Result<Value> {
        if principal.is_nil()
            || [
                request.request_id,
                request.case_id,
                request.original_generation,
                request.removal_id,
            ]
            .iter()
            .any(Uuid::is_nil)
        {
            return Err(CatalogError::Invalid("人工结清请求身份无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let receipt_key = physical_key(serial, b'J', request.request_id.as_bytes());
                        if let Some(saved) = read::<RemovalReceipt>(&tr, &receipt_key).await? {
                            if saved.domain != domain
                                || saved.namespace != ns
                                || saved.principal != principal
                                || saved.request != *request
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(saved.response());
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        native_device::require_library_available(&tr, ns, serial).await?;
                        let address = request.address;
                        let key = quarantine_key(serial, address);
                        let quarantine = read::<Quarantine>(&tr, &key)
                            .await?
                            .filter(|record| {
                                record.case == request.case_id
                                    && record.address == address
                                    && record.removal == Some(request.removal_id)
                            })
                            .ok_or(CatalogError::Invalid("原隔离、槽位或取空周期已改变"))?;
                        let removal = original(&tr, domain, ns, serial, request.removal_id)
                            .await?
                            .filter(|task| {
                                (task.request.case == Some(request.case_id)
                                    || (task.request.export == Some(request.original_generation)
                                        && task.request.handoff_generation
                                            == Some(request.original_generation)))
                                    && task.target == address
                                    && task.layout == quarantine.layout
                                    && task.phase == DoorPhase::NeedsReconciliation
                                    && matches!(
                                        task.result.as_deref(),
                                        Some(
                                            "removed_pending_verification"
                                                | "replacement_pending_verification"
                                        )
                                    )
                            })
                            .ok_or(CatalogError::Invalid("原门周期缺少受控取空回执"))?;
                        if layout_at(&tr, serial)
                            .await?
                            .map(|layout| layout.generation)
                            != Some(removal.layout)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let proof = quarantine.removal_proof;
                        let replacement = proof.as_ref().and_then(|p| p.replacement.as_ref());
                        if replacement.is_some()
                            != (removal.result.as_deref()
                                == Some("replacement_pending_verification"))
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let generation = proof
                            .as_ref()
                            .and_then(|p| p.placement)
                            .or(quarantine.inspected_empty)
                            .ok_or(CatalogError::Invalid("原门周期没有空槽代次证明"))?;
                        if library_observations::current_ie_generation_at(
                            &tr,
                            ns,
                            serial,
                            address,
                            replacement.map(|r| r.barcode.as_str()),
                        )
                        .await?
                            != Some(generation)
                        {
                            return Err(CatalogError::Invalid(
                                "原门周期后的在位代次未由当前机械手确认",
                            ));
                        }
                        if let Some(deposit) = replacement {
                            let current =
                                library_observations::current_ie_inventory_at(&tr, ns, serial)
                                    .await?
                                    .ok_or(CatalogError::Incomplete)?;
                            if !deposit.media_identity.is_some_and(|id| {
                                !id.is_nil() && current.ie_media.get(&address) == Some(&id)
                            }) {
                                return Err(CatalogError::Invalid("新放入介质实物与门周期不符"));
                            }
                        }
                        let export = export_at_address(&tr, serial, address).await?;
                        if removal.request.export.is_some() && export.is_none() {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let status = if let Some(mut export) = export {
                            let proof = proof.as_ref().ok_or(CatalogError::Incomplete)?;
                            if export.binding.namespace != ns
                                || export.binding.operation != request.original_generation
                                || export.binding.layout != quarantine.layout
                                || export.phase
                                    != (SharedExportPhase::NeedsReconciliation {
                                        door: request.case_id,
                                    })
                                || export.media_identity != Some(proof.media_identity)
                            {
                                return Err(CatalogError::Invalid("取空的实物与原出库交接不符"));
                            }
                            history::check_identity(
                                &tr,
                                serial,
                                &export.binding.plan.barcode,
                                proof.media_identity,
                                false,
                            )
                            .await?;
                            require_reservation(&tr, serial, &export.binding).await?;
                            for key in export.held_keys(serial) {
                                tr.clear(&key);
                            }
                            export.phase = SharedExportPhase::PickedUp {
                                door: request.removal_id,
                            };
                            save_export(&tr, serial, &export)?;
                            if replacement.is_some() {
                                "picked_up_and_deposited"
                            } else {
                                "picked_up"
                            }
                        } else if let Some(deposit) = deposit_at(&tr, serial, address).await? {
                            let proof = proof.as_ref().ok_or(CatalogError::Incomplete)?;
                            let deposit = Some(deposit)
                                .filter(|deposit| {
                                    deposit.quarantined
                                        && deposit.generation == request.original_generation
                                        && deposit.layout == quarantine.layout
                                        && deposit.media_identity == Some(proof.media_identity)
                                })
                                .ok_or(CatalogError::Invalid("取空的实物与原放入代次不符"))?;
                            consume_deposit(
                                &tr,
                                serial,
                                address,
                                deposit.generation,
                                &deposit.barcode,
                            )
                            .await?;
                            if replacement.is_some() {
                                "picked_up_and_deposited"
                            } else {
                                "deposit_removed"
                            }
                        } else if request.original_generation == request.case_id
                            && quarantine.pickup_command.is_none()
                        {
                            "unclaimed_slot_empty"
                        } else {
                            return Err(CatalogError::Invalid("无原交接的隔离槽须提供原核对 ID"));
                        };
                        tr.clear(&key);
                        tr.clear(&case_key(serial, request.case_id));
                        let mut new_case = None;
                        if let Some(deposit) = replacement {
                            if deposit_at(&tr, serial, address).await?.is_some()
                                || deposit.generation != request.removal_id
                                || deposit.layout != removal.layout
                                || deposit.placement != generation
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                            require_unreserved_barcode_at(&tr, serial, &deposit.barcode).await?;
                            if deposit.quarantined {
                                new_case =
                                    Some(isolate(&tr, serial, address, removal.layout).await?);
                            }
                            write(&tr, &deposit_key(serial, address), deposit)?;
                        }
                        let saved = RemovalReceipt {
                            replacement: replacement.cloned(),
                            new_case,
                            domain,
                            namespace: ns,
                            principal,
                            request: request.clone(),
                            status: status.into(),
                        };
                        write(&tr, &receipt_key, &saved)?;
                        Ok(saved.response())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestorePickupReconciliation {
    pub(crate) request_id: Uuid,
    pub(crate) original_generation: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RestorePickupReceipt {
    request: RestorePickupReconciliation,
    case: Uuid,
    principal: Uuid,
    namespace: Uuid,
    domain: Uuid,
    address: u16,
    claim: DeviceClaim,
    observed_at: String,
}

impl RestorePickupReceipt {
    fn response(&self) -> Value {
        json!({"reconciliation_id":self.request.request_id,"case_id":self.case,
            "original_generation":self.request.original_generation,"address":self.address,
            "status":"awaiting_pickup"})
    }
}

impl ManagedCatalog {
    pub(crate) async fn restore_ie_pickup(
        &self,
        domain: Uuid,
        serial: &str,
        route: ActiveLibraryRoute,
        principal: Uuid,
        case: Uuid,
        request: &RestorePickupReconciliation,
    ) -> Result<Value> {
        if [
            case,
            principal,
            request.request_id,
            request.original_generation,
        ]
        .iter()
        .any(Uuid::is_nil)
        {
            return Err(CatalogError::Invalid("待取恢复请求身份无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        require_management_domain(&tr, domain).await?;
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let receipt_key = physical_key(serial, b'U', request.request_id.as_bytes());
                        if let Some(saved) = read::<RestorePickupReceipt>(&tr, &receipt_key).await?
                        {
                            if saved.domain != domain
                                || saved.namespace != ns
                                || saved.principal != principal
                                || saved.case != case
                                || saved.request != *request
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(saved.response());
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        native_device::require_library_available(&tr, ns, serial).await?;
                        let address = read::<u16>(&tr, &case_key(serial, case))
                            .await?
                            .ok_or(CatalogError::Invalid("原共享槽核对不存在"))?;
                        let key = quarantine_key(serial, address);
                        let quarantine = read::<Quarantine>(&tr, &key)
                            .await?
                            .filter(|quarantine| {
                                quarantine.case == case
                                    && quarantine.address == address
                                    && quarantine.removal.is_none()
                            })
                            .ok_or(CatalogError::Invalid("原隔离槽已开始受控取空"))?;
                        if quarantine.pickup_identity_conflict.is_some() {
                            return Err(CatalogError::Invalid(
                                "相邻槽曾观测到原待取介质身份冲突，须受控核对",
                            ));
                        }
                        if !matches!(quarantine.pickup_restore, Some(PickupRestore::Neighbor)) {
                            return Err(CatalogError::Invalid("原隔离记录缺少有效的待取恢复许可"));
                        }
                        let command = quarantine
                            .pickup_command
                            .ok_or(CatalogError::Invalid("原核对缺少相邻槽开门前的待取凭证"))?;
                        let mut export = export_at_address(&tr, serial, address)
                            .await?
                            .filter(|export| {
                                export.binding.operation == request.original_generation
                                    && export.binding.namespace == ns
                                    && export.binding.layout == quarantine.layout
                                    && export.phase
                                        == (SharedExportPhase::NeedsReconciliation { door: case })
                            })
                            .ok_or(CatalogError::Invalid("原共享出库交接已改变"))?;
                        require_reservation(&tr, serial, &export.binding).await?;
                        require_layout_slot(&tr, serial, &export.binding).await?;
                        let placement = library_observations::current_ie_generation_at(
                            &tr,
                            ns,
                            serial,
                            address,
                            Some(&export.binding.plan.barcode),
                        )
                        .await?;
                        if placement.is_none() || placement != export.target_placement {
                            return Err(CatalogError::Invalid(
                                "当前盘点不能证明相邻槽的原介质始终在位",
                            ));
                        }
                        let inventory =
                            library_observations::current_ie_inventory_at(&tr, ns, serial)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                        if !export.media_identity.is_some_and(|id| {
                            !id.is_nil() && inventory.ie_media.get(&address) == Some(&id)
                        }) {
                            return Err(CatalogError::Invalid("当前盘点未证明原交接实物"));
                        }
                        history::check_identity(
                            &tr,
                            serial,
                            &export.binding.plan.barcode,
                            export.media_identity.ok_or(CatalogError::Incomplete)?,
                            false,
                        )
                        .await?;
                        export.phase = SharedExportPhase::AwaitingPickup { command };
                        save_export(&tr, serial, &export)?;
                        tr.clear(&key);
                        tr.clear(&case_key(serial, case));
                        let receipt = RestorePickupReceipt {
                            request: request.clone(),
                            case,
                            principal,
                            namespace: ns,
                            domain,
                            address,
                            claim: inventory.claim,
                            observed_at: inventory.observed_at,
                        };
                        write(&tr, &receipt_key, &receipt)?;
                        Ok(receipt.response())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn repeated_empty_inspection_requires_changed_generation_when_prior_proof_exists() {
    use super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let layout = Uuid::new_v4();
    let case = Uuid::new_v4();
    let address = 101;
    let old = [7; 24];
    let mut quarantine = Quarantine {
        case,
        layout,
        address,
        removal: Some(Uuid::new_v4()),
        removal_proof: None,
        pickup_command: None,
        pickup_restore: None,
        pickup_identity_conflict: None,
        anomalous: true,
        inspected_empty: Some(old),
    };
    let tr = catalog.db.create_trx().unwrap();
    write(
        &tr,
        &physical_key(&serial, b'l', &[]),
        &SharedIeLayout {
            robot_only: false,
            generation: layout,
            slots: BTreeSet::from([address]),
        },
    )
    .unwrap();
    write(&tr, &case_key(&serial, case), &address).unwrap();
    write(&tr, &quarantine_key(&serial, address), &quarantine).unwrap();
    tr.commit().await.unwrap();
    let request = DoorRequest {
        request_id: Uuid::new_v4(),
        export: None,
        handoff_generation: None,
        case: Some(case),
    };
    let mut sample = json!({"library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":5,"num_of_ieslots":1,"slot_layout":{"storage_start":1001,"ie_start":101},
        "move_map":{"transport_start":0,"transport_count":1,"storage_start":1001,"storage_count":5,"ie_start":101,"ie_count":1,"dt_start":1,"dt_count":1},
        "volumes":[],"drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]});
    // Missing and unchanged evidence must both reject. A changed, current
    // empty generation permits reinspection, but is rechecked at admission.
    for generation in [None, Some(old), Some([8; 24])] {
        sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        let placements = generation.map(|token| BTreeMap::from([(address, token)]));
        catalog
            .record_changer_inventory_sample(&serial, route, claim, &sample, placements.as_ref())
            .await
            .unwrap();
        let result = catalog
            .door_request_preview(domain, &serial, route, principal, &request)
            .await;
        if generation == Some([8; 24]) {
            let preview = result.unwrap();
            assert!(preview.previous_inspection.is_some());
            sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
            catalog
                .record_changer_inventory_sample(&serial, route, claim, &sample, None)
                .await
                .unwrap();
            let error = catalog.request_ie_door(route, &preview).await.unwrap_err();
            assert!(
                matches!(error.domain(), CatalogError::Invalid(_)),
                "{error:?}"
            );
        } else {
            assert!(
                matches!(result, Err(CatalogError::Invalid(_))),
                "generation {generation:?}, error {:?}",
                result.as_ref().err()
            );
        }
    }
    // If the old case never obtained an empty generation, it may be
    // reinspected under the original case without manufacturing evidence.
    quarantine.inspected_empty = None;
    let tr = catalog.db.create_trx().unwrap();
    write(&tr, &quarantine_key(&serial, address), &quarantine).unwrap();
    tr.commit().await.unwrap();
    assert!(
        catalog
            .door_request_preview(domain, &serial, route, principal, &request)
            .await
            .unwrap()
            .previous_inspection
            .is_some()
    );
    let tr = catalog.db.create_trx().unwrap();
    assert!(
        original(&tr, domain, ns, &serial, request.request_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn neighbor_pickup_cannot_resume_after_observed_identity_conflict() {
    use super::tests::physical_library_in;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let domain = Uuid::new_v4();
    for scenario in ["current", "conflict", "legacy", "handoff"] {
        let conflict = scenario == "conflict";
        let (serial, _, ns, route, claim) = physical_library_in(&catalog, domain).await;
        let principal = Uuid::new_v4();
        let original_identity = Uuid::new_v4();
        let first_conflict = Uuid::new_v4();
        let layout = Uuid::new_v4();
        let command = Uuid::new_v4();
        let operation = Uuid::new_v4();
        let barcode = "T001L8";
        let address = 101u16;
        let placement = [7; 24];
        let map = ElementAddressMap {
            transport_start: 0,
            transport_count: 1,
            storage_start: 1001,
            storage_count: 4,
            ie_start: address,
            ie_count: 1,
            dt_start: 1,
            dt_count: 1,
        };
        let binding = SharedExport {
            namespace: ns,
            operation,
            principal,
            logical_library: None,
            layout,
            plan: MovePlan {
                version: 1,
                barcode: barcode.into(),
                captured_at: chrono::Utc::now().to_rfc3339(),
                map: map.clone(),
                source: MoveLocation {
                    address: 1001,
                    kind: MoveLocationKind::Storage,
                    drive_serial: None,
                },
                destination: MoveLocation {
                    address,
                    kind: MoveLocationKind::ImportExport,
                    drive_serial: None,
                },
                home_address: Some(1001),
            },
        };
        let record = ExportRecord {
            binding: binding.clone(),
            station_continuity: Some([2; 24]),
            source_placement: Some([3; 24]),
            phase: SharedExportPhase::AwaitingPickup { command },
            awaiting_pickup_since_millis: Some(chrono::Utc::now().timestamp_millis()),
            target_placement: Some(placement),
            media_identity: Some(original_identity),
        };
        let tr = catalog.db.create_trx().unwrap();
        write(
            &tr,
            &physical_key(&serial, b'l', &[]),
            &SharedIeLayout {
                robot_only: false,
                generation: layout,
                slots: BTreeSet::from([address]),
            },
        )
        .unwrap();
        history::check_identity(&tr, &serial, barcode, original_identity, true)
            .await
            .unwrap();
        for key in record.held_keys(&serial) {
            tr.set(&key, operation.as_bytes());
        }
        save_export(&tr, &serial, &record).unwrap();
        let case = isolate(&tr, &serial, address, layout).await.unwrap();
        isolate_door_export(&tr, &serial, address, case, true, record)
            .await
            .unwrap();
        let release = Uuid::new_v4();
        if scenario == "legacy" {
            let mut quarantine = quarantine_at(&tr, &serial, address).await.unwrap().unwrap();
            quarantine.pickup_restore = None;
            write(&tr, &quarantine_key(&serial, address), &quarantine).unwrap();
        } else if scenario == "handoff" {
            assert_eq!(
                isolate_after_handoff(&tr, &serial, address, layout, release)
                    .await
                    .unwrap(),
                case
            );
            assert_eq!(
                isolate_after_handoff(&tr, &serial, address, layout, Uuid::new_v4())
                    .await
                    .unwrap(),
                case
            );
        }
        tr.commit().await.unwrap();
        let mut sample = json!({
            "library_serial":serial,"owner":claim.node,"round":claim.round,
            "observed_at":chrono::Utc::now().to_rfc3339(),
            "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
            "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
            "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},"move_map":map,
            "volumes":[{"barcode":barcode,"address":address,"element_type":3,"medium_type":1,
                "source_address":null,"home_slot":null,"media_identity":original_identity}],
            "drives":[{"serial":format!("DRV-{serial}"),"address":map.dt_start,"barcode":null}]
        });
        let placements = BTreeMap::from([(address, placement)]);
        catalog
            .record_changer_inventory_sample(&serial, route, claim, &sample, Some(&placements))
            .await
            .unwrap();
        if scenario == "current" {
            let inspection = DoorRequest {
                request_id: Uuid::new_v4(),
                export: None,
                handoff_generation: None,
                case: Some(case),
            };
            let preview = catalog
                .door_request_preview(domain, &serial, route, principal, &inspection)
                .await
                .unwrap();
            let queue = physical_key(&serial, b'q', &1u64.to_be_bytes());
            let tr = catalog.db.create_trx().unwrap();
            tr.set(&queue, &serde_json::to_vec(&json!({
                "domain":domain,"principal":principal,"batch":Uuid::new_v4(),"item":Uuid::new_v4(),
                "handoff":[address,operation]
            })).unwrap());
            tr.commit().await.unwrap();
            let error = catalog
                .door_request_preview(domain, &serial, route, principal, &inspection)
                .await
                .err()
                .expect("queued batch must block inspection");
            assert!(matches!(error.domain(), CatalogError::PoolBusy));
            let error = catalog.request_ie_door(route, &preview).await.unwrap_err();
            assert!(matches!(error.domain(), CatalogError::PoolBusy));
            let tr = catalog.db.create_trx().unwrap();
            tr.clear(&queue);
            tr.commit().await.unwrap();
        }
        let mut stale = sample.clone();
        let captured =
            chrono::DateTime::parse_from_rfc3339(sample["observed_at"].as_str().unwrap()).unwrap();
        stale["observed_at"] = json!((captured - chrono::Duration::seconds(1)).to_rfc3339());
        stale["volumes"][0]["media_identity"] = json!(Uuid::new_v4());
        assert!(
            catalog
                .record_changer_inventory_sample(&serial, route, claim, &stale, Some(&placements))
                .await
                .is_err()
        );
        if conflict {
            for identity in [first_conflict, Uuid::new_v4()] {
                sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
                sample["volumes"][0]["media_identity"] = json!(identity);
                catalog
                    .record_changer_inventory_sample(
                        &serial,
                        route,
                        claim,
                        &sample,
                        Some(&placements),
                    )
                    .await
                    .unwrap();
            }
        }
        let request = RestorePickupReconciliation {
            request_id: Uuid::new_v4(),
            original_generation: operation,
        };
        sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        sample["volumes"][0]
            .as_object_mut()
            .unwrap()
            .remove("media_identity");
        catalog
            .record_changer_inventory_sample(&serial, route, claim, &sample, Some(&placements))
            .await
            .unwrap();
        assert!(
            catalog
                .restore_ie_pickup(domain, &serial, route, principal, case, &request)
                .await
                .is_err()
        );
        sample["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        sample["volumes"][0]["media_identity"] = json!(original_identity);
        catalog
            .record_changer_inventory_sample(&serial, route, claim, &sample, Some(&placements))
            .await
            .unwrap();
        let restored = catalog
            .restore_ie_pickup(domain, &serial, route, principal, case, &request)
            .await;
        if conflict {
            let error = restored.unwrap_err();
            assert!(error.to_string().contains("身份冲突"), "{error}");
            let tr = catalog.db.create_trx().unwrap();
            let export = read_export(&tr, &serial, operation).await.unwrap().unwrap();
            assert_eq!(
                export.phase,
                SharedExportPhase::NeedsReconciliation { door: case }
            );
            for key in export.held_keys(&serial) {
                assert_eq!(
                    tr.get(&key, false).await.unwrap().as_deref(),
                    Some(operation.as_bytes().as_slice())
                );
            }
            let quarantine = quarantine_at(&tr, &serial, address).await.unwrap().unwrap();
            assert_eq!(quarantine.pickup_command, Some(command));
            assert_eq!(quarantine.pickup_identity_conflict, Some(first_conflict));
            assert_eq!(
                isolate_after_handoff(&tr, &serial, address, layout, release)
                    .await
                    .unwrap(),
                case
            );
            tr.commit().await.unwrap();
            let tr = catalog.db.create_trx().unwrap();
            let quarantine = quarantine_at(&tr, &serial, address).await.unwrap().unwrap();
            assert_eq!(quarantine.pickup_identity_conflict, Some(first_conflict));
            assert_eq!(quarantine.pickup_command, Some(command));
            assert_eq!(
                quarantine.pickup_restore,
                Some(PickupRestore::Revoked { release })
            );
        } else if scenario == "legacy" || scenario == "handoff" {
            let error = restored.unwrap_err();
            assert!(error.to_string().contains("待取恢复许可"), "{error}");
            let tr = catalog.db.create_trx().unwrap();
            let quarantine = quarantine_at(&tr, &serial, address).await.unwrap().unwrap();
            assert_eq!(quarantine.pickup_command, Some(command));
            assert_eq!(
                quarantine.pickup_restore,
                if scenario == "legacy" {
                    None
                } else {
                    Some(PickupRestore::Revoked { release })
                }
            );
            assert_eq!(
                read_export(&tr, &serial, operation)
                    .await
                    .unwrap()
                    .unwrap()
                    .phase,
                SharedExportPhase::NeedsReconciliation { door: case }
            );
        } else {
            restored.unwrap();
            let tr = catalog.db.create_trx().unwrap();
            let export = read_export(&tr, &serial, operation).await.unwrap().unwrap();
            assert_eq!(export.phase, SharedExportPhase::AwaitingPickup { command });
            assert!(
                quarantine_at(&tr, &serial, address)
                    .await
                    .unwrap()
                    .is_none()
            );
            drop(tr);
            let pickup = DoorRequest {
                request_id: Uuid::new_v4(),
                export: Some(operation),
                handoff_generation: Some(operation),
                case: None,
            };
            let preview = catalog
                .door_request_preview(domain, &serial, route, principal, &pickup)
                .await
                .unwrap();
            let queue = physical_key(&serial, b'q', &1u64.to_be_bytes());
            let tr = catalog.db.create_trx().unwrap();
            tr.set(&queue,&serde_json::to_vec(&json!({
                "domain":domain,"principal":principal,"batch":Uuid::new_v4(),"item":Uuid::new_v4(),
                "handoff":[address,operation]
            })).unwrap());
            tr.commit().await.unwrap();
            let error = catalog
                .door_request_preview(domain, &serial, route, principal, &pickup)
                .await
                .err()
                .expect("queued batch must block pickup");
            assert!(matches!(error.domain(), CatalogError::PoolBusy));
            let error = catalog.request_ie_door(route, &preview).await.unwrap_err();
            assert!(matches!(error.domain(), CatalogError::PoolBusy));
        }
    }
}
