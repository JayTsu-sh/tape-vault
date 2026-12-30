//! Durable authenticated MOVE manifests and opaque source receipts.

use super::*;
use crate::managed_catalog::control::library_observations::{MoveInventory, StoragePlacementProof};
use std::sync::Arc;

pub(crate) use crate::client::fdb::MoveBatchRequest as PrepareMoveBatch;
pub(super) mod dispatch;
pub(super) mod drive_return;

const PROOF_LIFETIME_SECONDS: i64 = 300;

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveBatchScope {
    pub(crate) library_serial: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) logical_library: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ExportSource {
    namespace: Uuid,
    layout: Uuid,
    logical_revision: Option<u64>,
    placement: StoragePlacementProof,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    returning: Option<(Uuid, u16)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_return: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home_identity: Option<(Uuid, Option<Uuid>)>,
    assignment: Option<Value>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ResolvedSource {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected_pool: Option<VerifiedPool>,
    scope: Option<MoveBatchScope>,
    source: Option<ExportSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inbound: Option<intake::IntakeTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drive: Option<drive_return::DriveReturn>,
    reason: Option<String>,
}

// Missing evidence and a verified unassigned tape have distinct wire receipts.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
struct VerifiedPool {
    pool: Option<Uuid>,
}

impl ResolvedSource {
    fn rejected_with_pool(scope: Option<MoveBatchScope>, reason: &str, pool: Option<Uuid>) -> Self {
        Self {
            rejected_pool: Some(VerifiedPool { pool }),
            ..Self::rejection(scope, reason)
        }
    }

    fn add_pool_to(&self, item: &mut Value) {
        if let Some(verified) = &self.rejected_pool {
            item["pool"] = json!(verified.pool);
            return;
        }
        let assignment = if let Some(source) = &self.source {
            &source.assignment
        } else if let Some(task) = &self.inbound {
            &task.assignment
        } else if let Some(path) = &self.drive {
            &path.assignment
        } else {
            return;
        };
        item["pool"] = assignment
            .as_ref()
            .map_or(Value::Null, |a| a["pool"].clone());
    }

    fn rejection(scope: Option<MoveBatchScope>, reason: &str) -> Self {
        Self {
            rejected_pool: None,
            scope,
            source: None,
            inbound: None,
            drive: None,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreparedItem {
    item_id: Uuid,
    proof: Uuid,
    resolution: ResolvedSource,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreparedBatch {
    batch_id: Uuid,
    principal: Uuid,
    request: PrepareMoveBatch,
    expires_at: i64,
    items: Vec<PreparedItem>,
}

impl PreparedBatch {
    fn matches_resolution(expected: &[ResolvedSource], fresh: &[ResolvedSource]) -> bool {
        expected.len() == fresh.len()
            && expected.iter().zip(fresh).all(|(old, new)| {
                if let (Some(old_task), Some(new_task)) = (&old.inbound, &new.inbound) {
                    old.scope == new.scope && old_task.same_bound_path(new_task)
                } else if let (Some(old_path), Some(new_path)) = (&old.drive, &new.drive) {
                    old.scope == new.scope && old_path.same_path(new_path)
                } else {
                    old == new
                }
            })
    }

    fn resolutions(&self) -> Vec<ResolvedSource> {
        self.items
            .iter()
            .map(|item| item.resolution.clone())
            .collect()
    }

    fn receipt(&self) -> Value {
        let mut proofs = BTreeMap::new();
        let items = self
            .request
            .barcodes
            .iter()
            .zip(&self.items)
            .map(|(barcode, item)| {
                proofs.insert(barcode, item.proof);
                let mut result = json!({"barcode":barcode,"item_id":item.item_id});
                item.resolution.add_pool_to(&mut result);
                if let Some(source) = &item.resolution.source {
                    result["state"] = json!("prepared");
                    result["scope"] = json!(item.resolution.scope);
                    result["source"] = json!(source.placement.address);
                    if let Some((id, _)) = source.returning {
                        result["handoff_generation"] = json!(id);
                        if self.request.location == "ieslot" {
                            result["target"] = json!(source.placement.address);
                        }
                    }
                } else if let Some(task) = &item.resolution.inbound {
                    result["state"] = json!("prepared");
                    result["scope"] = json!(item.resolution.scope);
                    result["source"] = json!(task.plan.source.address);
                    if !task.select_on_dispatch {
                        result["target"] = json!(task.plan.destination.address);
                    }
                    result["handoff_generation"] = json!(task.request.handoff_generation);
                } else if let Some(path) = &item.resolution.drive {
                    result["state"] = json!("prepared");
                    result["scope"] = json!(item.resolution.scope);
                    result["source"] = json!(path.plan.source.address);
                    result["target"] = json!(path.plan.destination.address);
                } else {
                    result["state"] = json!("rejected");
                    result["reason"] = json!(item.resolution.reason);
                }
                result
            })
            .collect::<Vec<_>>();
        json!({"batch_id":batch_name(self.batch_id),"request_id":self.request.request_id,
            "expires_at":self.expires_at,"items":items,"source_proofs":proofs})
    }
}

fn batch_name(id: Uuid) -> String {
    format!("batch-{id}")
}

fn prepare_key(domain: Uuid, principal: Uuid, request_id: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"shared-ie/prepare/1/",
        domain.as_bytes(),
        principal.as_bytes(),
        request_id.as_bytes(),
    ]
    .concat()
}

struct SourceCandidates {
    matches: Vec<ResolvedSource>,
    unknown: Vec<Arc<[MoveBatchScope]>>,
}

impl SourceCandidates {
    fn authorized(&self, denied: &BTreeSet<MoveBatchScope>) -> ResolvedSource {
        let mut visible = self.matches.iter().filter(|item| {
            item.scope
                .as_ref()
                .is_none_or(|scope| !denied.contains(scope))
        });
        match (visible.next(), visible.next()) {
            (_, Some(_)) => ResolvedSource::rejection(None, "source_ambiguous"),
            (None, None)
                if self
                    .unknown
                    .iter()
                    .flat_map(|scopes| scopes.iter())
                    .any(|scope| !denied.contains(scope)) =>
            {
                ResolvedSource::rejection(None, "source_unverified")
            }
            (None, None) => ResolvedSource::rejection(None, "shared_ie_forbidden"),
            // An unavailable inventory still blocks a positive source decision,
            // even when its scopes were denied. Authorization is not evidence of absence.
            (Some(_), None) if !self.unknown.is_empty() => {
                ResolvedSource::rejection(None, "source_unverified")
            }
            (Some(one), None) => one.clone(),
        }
    }
}

pub(crate) struct MoveBatchPreview {
    candidates: Vec<SourceCandidates>,
    pub(crate) replay: bool,
}

impl MoveBatchPreview {
    fn saved(batch: &PreparedBatch) -> Self {
        Self {
            candidates: batch
                .resolutions()
                .into_iter()
                .map(|one| SourceCandidates {
                    matches: vec![one],
                    unknown: Vec::new(),
                })
                .collect(),
            replay: true,
        }
    }

    fn resolutions(&self, denied: &BTreeSet<MoveBatchScope>) -> Vec<ResolvedSource> {
        self.candidates
            .iter()
            .map(|group| group.authorized(denied))
            .collect()
    }

    pub(crate) fn scopes(&self) -> BTreeSet<MoveBatchScope> {
        self.candidates
            .iter()
            .flat_map(|group| {
                group
                    .matches
                    .iter()
                    .filter_map(|item| item.scope.clone())
                    .chain(
                        group
                            .unknown
                            .iter()
                            .flat_map(|scopes| scopes.iter().cloned()),
                    )
            })
            .collect()
    }
}

// A new roundtrip invalidates any old preparation for this same barcode and home.
fn last_return_key(serial: &str, barcode: &str) -> Vec<u8> {
    physical_key(serial, 0x19, barcode.as_bytes())
}

// Only a pool verified against the location's logical library may appear
// in a rejection, including early policy and home-location failures.
async fn pool_scope_rejection(
    tr: &Transaction,
    ns: Uuid,
    scope: &MoveBatchScope,
    assignment: Option<&crate::managed_catalog::control::TapeAssignment>,
) -> Result<Option<ResolvedSource>> {
    let Some(assignment) = assignment else {
        return Ok(None);
    };
    if assignment.namespace != ns {
        return Err(CatalogError::Corrupt("搬带介质归属与活动 namespace 不符"));
    }
    match logical_libraries::require_pool_scope_at(
        tr,
        ns,
        &scope.library_serial,
        assignment.pool_id,
        scope.logical_library,
    )
    .await
    {
        Ok(()) => Ok(None),
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::Invalid(_) | CatalogError::LogicalInventoryBlocked(_)
            ) =>
        {
            Ok(Some(ResolvedSource::rejection(
                Some(scope.clone()),
                "logical_inventory_blocked",
            )))
        }
        Err(error) => Err(error),
    }
}

fn source_change_reason(
    fresh: Option<&ResolvedSource>,
    expected: &ExportSource,
) -> Option<CleanupReason> {
    if fresh.and_then(|item| item.source.as_ref()) == Some(expected) {
        None
    } else if fresh.and_then(|item| item.reason.as_deref()) == Some("home_conflict") {
        Some(CleanupReason::HomeConflict)
    } else {
        Some(CleanupReason::OriginalSourceChanged)
    }
}

async fn export_checkpoint_ready(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Uuid,
) -> Result<bool> {
    match unload::require_export_at(tr, ns, serial, volume).await {
        Ok(()) => Ok(true),
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::PoolBusy | CatalogError::Incomplete
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

async fn resolve_move_source(
    inventory: &MoveInventory<'_>,
    barcode: &str,
    requested: &PrepareMoveBatch,
    logical_filter: Option<Uuid>,
    history_check: history::CheckMode,
) -> Result<Option<ResolvedSource>> {
    let (tr, ns, serial) = inventory.scope();
    let layout = layout_at(tr, serial).await?;
    let robot_only = layout.as_ref().is_some_and(|l| l.robot_only);
    let original = if robot_only
        && let Some(raw) = tr
            .get(&physical_key(serial, b'b', barcode.as_bytes()), false)
            .await?
    {
        let record = read_export(tr, serial, uuid_from(&raw)?)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if record.binding.namespace != ns
            || record.binding.plan.barcode != barcode
            || !matches!(record.phase, SharedExportPhase::AwaitingPickup { .. })
        {
            return Ok(None);
        }
        require_reservation(tr, serial, &record.binding).await?;
        require_layout_slot(tr, serial, &record.binding).await?;
        Some(record)
    } else {
        None
    };
    let observation = inventory
        .move_source(barcode, robot_only, original.is_some())
        .await?;
    let (placement, location) = match observation {
        Some(observed) => (observed.placement, Some(observed.storage_address)),
        None => (None, None),
    };
    let returning = original
        .as_ref()
        .map(|r| (r.binding.operation, r.binding.plan.source.address));
    // Authorization and duplicate checks use the observed owner even if
    // this cartridge lacks the stronger evidence required for motion.
    let home = if let Some((_, home)) = returning {
        home
    } else if let Some((proof, _)) = &placement {
        proof.address
    } else {
        let location = match location {
            Some(address) => address,
            // Preserve the original fallback when the first sample was unavailable.
            None => match inventory.barcode_location(barcode).await? {
                Some(Some((2, address))) => Some(address),
                _ => None,
            },
        };
        let Some(address) = location else {
            return Ok(None);
        };
        address
    };
    let owner = if let Some(record) = &original {
        if let Some(logical) = record.binding.logical_library {
            Some((
                logical,
                logical_libraries::revision_at(tr, ns, serial, logical).await?,
            ))
        } else {
            None
        }
    } else {
        logical_libraries::storage_library_at(tr, ns, serial, home).await?
    };
    let (logical, logical_revision) = owner.unzip();
    if owner.is_none() && logical_libraries::logical_business_enabled_at(tr, serial).await? {
        if logical_filter.is_some() {
            return Ok(None);
        }
        return Ok(Some(ResolvedSource::rejection(
            Some(MoveBatchScope {
                library_serial: serial.to_owned(),
                logical_library: None,
            }),
            "source_scope_unknown",
        )));
    };
    if logical_filter.is_some_and(|filter| Some(filter) != logical) {
        return Ok(None);
    }
    let scope = MoveBatchScope {
        library_serial: serial.to_owned(),
        logical_library: logical,
    };
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    if let Some(rejection) = pool_scope_rejection(tr, ns, &scope, assignment.as_ref()).await? {
        return Ok(Some(rejection));
    }
    let scope = Some(scope);
    let reject = |reason: &str| {
        ResolvedSource::rejected_with_pool(
            scope.clone(),
            reason,
            assignment.as_ref().map(|a| a.pool_id),
        )
    };
    let Some((placement, current_map)) = placement else {
        return Ok(Some(reject("source_unverified")));
    };
    if requested
        .pool
        .is_some_and(|pool| assignment.as_ref().map(|a| a.pool_id) != Some(pool))
    {
        return Ok(Some(reject("pool_scope_mismatch")));
    }
    if assignment.as_ref().is_some_and(|a| a.online) {
        return Ok(Some(reject("tape_online")));
    }
    let Some(layout) = layout else {
        return Ok(Some(reject("no_authorized_shared_slot")));
    };
    if original.is_none() && requested.location == "ieslot" {
        // Reject this cartridge only. A pending original plan cannot be
        // repaired by the robot or by marking the cartridge offline.
        if let Some(volume) = assignment.as_ref().and_then(|a| a.volume_id)
            && !export_checkpoint_ready(tr, ns, serial, volume).await?
        {
            return Ok(Some(reject("ip_checkpoint_required")));
        }
        match history::export_source_matches(tr, ns, serial, barcode, logical, placement.address)
            .await
            .map_err(|error| history_check.classify(error))
        {
            Ok(true) => {}
            Ok(false) => return Ok(Some(reject("home_conflict"))),
            Err(error) if matches!(error.domain(), CatalogError::DamagedHistory(_)) => {
                return Ok(Some(reject("damaged_history")));
            }
            Err(error) => return Err(error),
        }
    }
    let identity_revision = if robot_only || placement.identity.is_some() {
        match history::check_robot_identity(tr, serial, barcode, placement.identity, false)
            .await
            .map_err(|error| history_check.classify(error))
        {
            Ok(revision) => revision,
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::Incomplete | CatalogError::Invalid(_)
                ) =>
            {
                return Ok(Some(reject("identity_unverified")));
            }
            Err(error) if matches!(error.domain(), CatalogError::DamagedHistory(_)) => {
                return Ok(Some(reject("damaged_history")));
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let mut home_identity = None;
    if let Some(record) = &original {
        let plan = &record.binding.plan;
        if record.binding.logical_library != logical
            || plan.destination.address != placement.address
            || placement.robot_map.as_ref() != Some(&plan.map)
            || record.media_identity != placement.identity
            || record.target_placement != placement.generation
        {
            return Ok(Some(reject("original_handoff_unavailable")));
        }
        match history::intake_home(tr, ns, serial, barcode, logical)
            .await
            .map_err(|error| history_check.classify(error))
        {
            Ok(Some((address, map))) if address == home && map == plan.map => {}
            Ok(_) => return Ok(Some(reject("original_handoff_unavailable"))),
            Err(err)
                if matches!(
                    err.domain(),
                    CatalogError::IntakeLibraryMismatch | CatalogError::HomeConflict
                ) =>
            {
                return Ok(Some(reject("home_conflict")));
            }
            Err(err) if matches!(err.domain(), CatalogError::DamagedHistory(_)) => {
                return Ok(Some(reject("damaged_history")));
            }
            Err(err) => return Err(err),
        }
    } else if requested.location == "homeslot" {
        match history::checked_home_address(
            tr,
            ns,
            serial,
            barcode,
            logical,
            history::HomeLocation::Storage {
                map: current_map.as_ref(),
                address: placement.address,
                robot_only,
            },
            assignment.as_ref(),
        )
        .await
        .map_err(|error| history_check.classify(error))
        {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(Some(reject("home_unverified"))),
            Err(error) if matches!(error.domain(), CatalogError::HomeConflict) => {
                return Ok(Some(reject("home_conflict")));
            }
            Err(error) if matches!(error.domain(), CatalogError::DamagedHistory(_)) => {
                return Ok(Some(reject("damaged_history")));
            }
            Err(error) => return Err(error),
        }
        if !robot_only {
            let Some(identity) = placement.identity.filter(|id| !id.is_nil()) else {
                return Ok(Some(reject("home_unverified")));
            };
            home_identity = Some((identity, identity_revision));
        }
    }
    Ok(Some(ResolvedSource {
        rejected_pool: None,
        scope,
        inbound: None,
        drive: None,
        source: Some(ExportSource {
            namespace: ns,
            layout: layout.generation,
            logical_revision,
            placement,
            returning,
            last_return: if robot_only {
                read(tr, &last_return_key(serial, barcode)).await?
            } else {
                None
            },
            home_identity,
            assignment: assignment.as_ref().map(TapeAssignment::to_json),
        }),
        reason: None,
    }))
}

async fn resolve_return(
    inventory: &MoveInventory<'_>,
    barcode: &str,
    principal: Uuid,
    request: &PrepareMoveBatch,
    logical_filter: Option<Uuid>,
) -> Result<Option<ResolvedSource>> {
    let (tr, ns, serial) = inventory.scope();
    let Some(raw) = tr
        .get(&physical_key(serial, b'b', barcode.as_bytes()), false)
        .await?
    else {
        return Ok(None);
    };
    let operation = uuid_from(&raw)?;
    let record = read_export(tr, serial, operation)
        .await?
        .filter(|record| record.binding.namespace == ns && record.binding.plan.barcode == barcode)
        .ok_or(CatalogError::Corrupt("原共享出库条码索引与归槽路径不符"))?;
    let logical = record.binding.logical_library;
    if logical_filter.is_some_and(|filter| Some(filter) != logical) {
        return Ok(None);
    }
    let scope = MoveBatchScope {
        library_serial: serial.to_owned(),
        logical_library: logical,
    };
    if !matches!(record.phase, SharedExportPhase::AwaitingPickup { .. }) {
        return Ok(Some(ResolvedSource::rejection(
            Some(scope),
            "original_handoff_unavailable",
        )));
    }
    if layout_at(tr, serial).await?.is_some_and(|l| l.robot_only) {
        return resolve_move_source(
            inventory,
            barcode,
            request,
            logical_filter,
            history::CheckMode::Admission,
        )
        .await;
    }
    if let Err(error) =
        intake::waiting::require_free(tr, serial, record.binding.plan.destination.address).await
    {
        return match error.domain() {
            CatalogError::PoolBusy => {
                Ok(Some(ResolvedSource::rejection(Some(scope), "source_busy")))
            }
            _ => Err(error),
        };
    }
    let original = intake::IntakeRequest {
        version: None,
        management_domain: None,
        source_proofs: None,
        request_id: request.request_id,
        logical_library: logical,
        physical_library: logical.is_none().then(|| serial.to_owned()),
        handoff_generation: Some(operation),
        deposit_generation: None,
    };
    let task = match intake::plan(
        tr,
        ns,
        serial,
        request.management_domain,
        principal,
        barcode,
        intake::SourceRequest::Batch(&original, history::CheckMode::Admission),
    )
    .await
    {
        Ok(task) => task,
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::IntakeLibraryMismatch
                    | CatalogError::HomeConflict
                    | CatalogError::DamagedHistory(_)
            ) =>
        {
            let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
            if let Some(rejection) =
                pool_scope_rejection(tr, ns, &scope, assignment.as_ref()).await?
            {
                return Ok(Some(rejection));
            }
            let reason = if matches!(error.domain(), CatalogError::DamagedHistory(_)) {
                "damaged_history"
            } else {
                "home_conflict"
            };
            return Ok(Some(ResolvedSource::rejected_with_pool(
                Some(scope),
                reason,
                assignment.map(|a| a.pool_id),
            )));
        }
        Err(error) if matches!(error.domain(), CatalogError::LogicalInventoryBlocked(_)) => {
            return Ok(Some(ResolvedSource::rejection(
                Some(scope),
                "logical_inventory_blocked",
            )));
        }
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::Invalid(_)
                    | CatalogError::Incomplete
                    | CatalogError::OwnerFenced
                    | CatalogError::PoolBusy
            ) =>
        {
            return Ok(Some(ResolvedSource::rejection(
                Some(scope),
                "original_handoff_unavailable",
            )));
        }
        Err(error) => return Err(error),
    };
    if request.pool.is_some_and(|pool| {
        task.assignment
            .as_ref()
            .is_none_or(|assignment| assignment["pool"] != json!(pool))
    }) {
        let pool = task
            .assignment
            .as_ref()
            .map(|a| {
                serde_json::from_value(a["pool"].clone())
                    .map_err(|_| CatalogError::Corrupt("收回介质的池身份无效"))
            })
            .transpose()?;
        return Ok(Some(ResolvedSource::rejected_with_pool(
            Some(scope),
            "pool_scope_mismatch",
            pool,
        )));
    }
    Ok(Some(ResolvedSource {
        rejected_pool: None,
        scope: Some(scope),
        source: None,
        inbound: Some(task),
        drive: None,
        reason: None,
    }))
}

async fn resolve(
    tr: &Transaction,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
    request: &PrepareMoveBatch,
    principal: Uuid,
) -> Result<MoveBatchPreview> {
    let explicit_serial = request
        .library
        .as_deref()
        .filter(|serial| routes.contains_key(*serial));
    let uuid = request.library.as_deref().and_then(|scope| {
        Uuid::parse_str(scope)
            .ok()
            .filter(|id| !id.is_nil() && id.to_string() == scope)
    });
    let logical_filter = uuid.filter(|_| explicit_serial.is_none());
    if request.library.is_some() && explicit_serial.is_none() && logical_filter.is_none() {
        return Err(CatalogError::Invalid("带库范围无效"));
    }
    if explicit_serial.is_none() || uuid.is_some() {
        ManagedCatalog::require_complete_managed_routes_at(tr, routes).await?;
    }
    let mut candidates = Vec::new();
    for (serial, &route) in routes {
        if uuid.is_none() && explicit_serial.is_some_and(|target| target != serial) {
            continue;
        }
        let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
        if let Some(id) = uuid {
            let registered = logical_libraries::library_exists_at(tr, ns, serial, id).await?;
            if registered && (explicit_serial.is_some() || !candidates.is_empty()) {
                return Err(CatalogError::Invalid("带库标识不唯一"));
            }
            if !registered && explicit_serial != Some(serial.as_str()) {
                continue;
            }
        }
        candidates.push((serial, ns));
    }
    // Retain at most one full inventory across items. Multi-library batches
    // keep their original traversal order and reuse only within a decision.
    let single = match candidates.as_slice() {
        [(serial, ns)] => Some(MoveInventory::new(tr, *ns, serial)),
        _ => None,
    };
    let mut result = Vec::new();
    let mut unknown_scopes = BTreeMap::<&str, Arc<[MoveBatchScope]>>::new();
    for barcode in &request.barcodes {
        let mut matches = Vec::new();
        let mut unknown = Vec::new();
        for (serial, ns) in &candidates {
            let per_item = MoveInventory::new(tr, *ns, serial);
            let inventory = single.as_ref().unwrap_or(&per_item);
            let mut found =
                resolve_return(inventory, barcode, principal, request, logical_filter).await?;
            if found.is_none() {
                found = drive_return::resolve(
                    inventory,
                    barcode,
                    request,
                    logical_filter,
                    None,
                    history::CheckMode::Admission,
                )
                .await?;
            }
            if found.is_none() {
                found = resolve_move_source(
                    inventory,
                    barcode,
                    request,
                    logical_filter,
                    history::CheckMode::Admission,
                )
                .await?;
            }
            if let Some(item) = found {
                matches.push(item);
                continue;
            }
            if logical_filter.is_some() {
                continue;
            }
            match inventory.barcode_location(barcode).await? {
                Some(Some(_)) => matches.push(ResolvedSource::rejection(
                    Some(MoveBatchScope {
                        library_serial: (*serial).clone(),
                        logical_library: None,
                    }),
                    "source_unverified",
                )),
                Some(None) => {}
                None if explicit_serial.is_none() => {
                    // Missing inventory has no verified logical owner. Ask the
                    // gateway about the parent and existing logical scopes.
                    // Share the bounded definition lookup across batch items.
                    let scopes = match unknown_scopes.entry(serial.as_str()) {
                        std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            let parent = MoveBatchScope {
                                library_serial: (*serial).clone(),
                                logical_library: None,
                            };
                            let mut scopes = vec![parent.clone()];
                            scopes.extend(
                                logical_libraries::definitions_at(tr, *ns, serial)
                                    .await?
                                    .into_iter()
                                    .map(|library| MoveBatchScope {
                                        logical_library: Some(library.id),
                                        ..parent.clone()
                                    }),
                            );
                            entry.insert(scopes.into()).clone()
                        }
                    };
                    unknown.push(scopes);
                }
                None => {}
            }
        }
        if matches.is_empty() {
            matches.push(ResolvedSource::rejection(
                explicit_serial
                    .map(|serial| MoveBatchScope {
                        library_serial: serial.to_owned(),
                        logical_library: None,
                    })
                    .or_else(|| {
                        logical_filter
                            .zip(candidates.first())
                            .map(|(id, (serial, _))| MoveBatchScope {
                                library_serial: (*serial).clone(),
                                logical_library: Some(id),
                            })
                    }),
                "source_unverified",
            ));
        }
        result.push(SourceCandidates { matches, unknown });
    }
    Ok(MoveBatchPreview {
        candidates: result,
        replay: false,
    })
}

impl ManagedCatalog {
    pub(crate) async fn preview_move_batch(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        principal: Uuid,
        request: &PrepareMoveBatch,
    ) -> Result<MoveBatchPreview> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, request.management_domain).await?;
        let key = prepare_key(request.management_domain, principal, request.request_id);
        if let Some(original) = read::<PreparedBatch>(&tr, &key).await? {
            return Ok(MoveBatchPreview::saved(&original));
        }
        resolve(&tr, routes, request, principal).await
    }

    pub(crate) async fn preview_prepared_move_batch(
        &self,
        principal: Uuid,
        request: &PrepareMoveBatch,
    ) -> Result<MoveBatchPreview> {
        let tr = self.db.create_trx()?;
        let domain = request.management_domain;
        require_management_domain(&tr, domain).await?;
        let saved = read::<PreparedBatch>(&tr, &prepare_key(domain, principal, request.request_id))
            .await?
            .ok_or(CatalogError::Invalid("缺少 MOVE 原准备回执"))?;
        Ok(MoveBatchPreview::saved(&saved))
    }

    pub(crate) async fn prepare_move_batch(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        principal: Uuid,
        request: &PrepareMoveBatch,
        preview: &MoveBatchPreview,
        denied: &BTreeSet<MoveBatchScope>,
    ) -> Result<Value> {
        if principal.is_nil() {
            return Err(CatalogError::Invalid("MOVE 操作者无效"));
        }
        let key = prepare_key(request.management_domain, principal, request.request_id);
        let proposed = PreparedBatch {
            batch_id: Uuid::new_v4(),
            principal,
            request: request.clone(),
            expires_at: chrono::Utc::now().timestamp() + PROOF_LIFETIME_SECONDS,
            items: preview
                .resolutions(denied)
                .into_iter()
                .map(|resolution| PreparedItem {
                    item_id: Uuid::new_v4(),
                    proof: Uuid::new_v4(),
                    resolution,
                })
                .collect(),
        };
        self.db
            .run(|tr, _| {
                let key = &key;
                let proposed = &proposed;
                async move {
                    requests::retry_result(
                        async {
                            require_management_domain(&tr, request.management_domain).await?;
                            if let Some(original) = read::<PreparedBatch>(&tr, key).await? {
                                if original.request != *request || original.principal != principal {
                                    return Err(CatalogError::IdempotencyMismatch);
                                }
                                if !denied.is_empty()
                                    || original.resolutions() != proposed.resolutions()
                                {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                return Ok(original.receipt());
                            }
                            let fresh = resolve(&tr, routes, request, principal).await?;
                            if fresh.scopes() != preview.scopes()
                                || !PreparedBatch::matches_resolution(
                                    &proposed.resolutions(),
                                    &fresh.resolutions(denied),
                                )
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                            write(&tr, key, proposed)?;
                            Ok(proposed.receipt())
                        }
                        .await
                        .map_err(notifications::atomic_error),
                    )
                }
            })
            .await?
    }
}

const MAX_WAITING_ITEMS: usize = 100;
const QUEUE_LIFETIME_SECONDS: i64 = 900;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum BatchItemState {
    Rejected,
    WaitingResource,
    Dispatching,
    OutcomeUnconfirmed,
    Unlocking,
    Succeeded,
    Cancelled,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BatchItemResult {
    state: BatchItemState,
    reason: Option<String>,
    queue_order: Option<u64>,
    target: Option<u16>,
}

impl BatchItemResult {
    fn reject(reason: impl Into<String>) -> Self {
        Self {
            state: BatchItemState::Rejected,
            reason: Some(reason.into()),
            queue_order: None,
            target: None,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AcceptedBatch {
    prepared: PreparedBatch,
    supplied_proofs: BTreeMap<String, Uuid>,
    queue_deadline: i64,
    items: Vec<BatchItemResult>,
}

#[test]
fn queued_drive_failure_preserves_rejection_reason() {
    for reason in [
        "identity_unverified",
        "identity_revision_changed",
        "queue_deadline_exceeded",
        "home_unverified",
        "home_conflict",
        "tape_blacklisted",
    ] {
        let task = json!({"status":"failed","result":{"effects":"not_started","reason":reason}});
        let mut row = json!({});
        project_drive_return(&mut row, &task);
        assert_eq!(row["state"], "rejected");
        assert_eq!(row["reason"], reason);
    }
}

fn project_drive_return(item: &mut Value, task: &Value) {
    let execution = &task["execution"];
    if execution.is_object() {
        // Whitelist operator-visible checkpoints. No raw sense, claims or mount tokens.
        let mut visible = json!({"phase":execution["phase"]});
        for field in ["command", "unissued_move"] {
            if execution[field].is_string() {
                visible[field] = execution[field].clone();
            }
        }
        let unload = &execution["unload"];
        if unload.is_object() {
            visible["unload"] = json!({"command":unload["command"],"settled":unload["settled"]});
            for field in ["unissued", "recheck_required"] {
                if unload[field] == true {
                    visible["unload"][field] = json!(true);
                }
            }
        }
        if task["status"] == "succeeded" {
            visible["command"] = task["result"]["move_command"].clone();
            visible["unload"] = json!({"command":task["result"]["unload_command"],"settled":true});
        }
        item["execution"] = visible;
    }
    if execution["unload_rejection"].is_object() {
        item["reason"] = json!("device_rejected");
    }
    item["state"] = json!(match task["status"].as_str() {
        Some("failed") if execution["unload_rejection"].is_object() => BatchItemState::Rejected,
        Some("running") if execution["unload_rejection"].is_object() => BatchItemState::Dispatching,
        Some("succeeded") => BatchItemState::Succeeded,
        Some("failed") => {
            item["reason"] = if task["execution"]["cancel_requested"] == true {
                json!("original_drive_mount_ended")
            } else if let Some(reason) = task["result"]["reason"].as_str().filter(|reason| {
                matches!(
                    *reason,
                    "identity_unverified" | "identity_revision_changed" | "queue_deadline_exceeded"
                ) || moves::home_hold(reason)
            }) {
                json!(reason)
            } else {
                json!("drive_return_refused")
            };
            BatchItemState::Rejected
        }
        Some("cancelled") => BatchItemState::Cancelled,
        Some("running")
            if task["execution"]["phase"] == "moving"
                || (task["execution"]["phase"] == "unloading"
                    && task["execution"]["unload"]["settled"] != true
                    && task["execution"]["unload"]["unissued"] != true) =>
            BatchItemState::OutcomeUnconfirmed,
        Some("running") if task["execution"]["preflight_rejection"].is_string() => {
            item["reason"] = json!("preflight_stopping");
            BatchItemState::Dispatching
        }
        Some("running") if task["execution"]["cancel_requested"] == true => {
            item["reason"] = json!("cancel_requested");
            BatchItemState::Dispatching
        }
        Some("running") if task["execution"]["unload"]["recheck_required"] == true => {
            item["reason"] = json!("identity_unverified");
            BatchItemState::Dispatching
        }
        Some("running")
            if (task["execution"]["phase"] == "prepared"
                || task["execution"]["unload"]["unissued"] == true)
                && task["execution"]["error"]
                    .as_str()
                    .is_some_and(|reason| moves::home_hold(reason)
                        || matches!(
                            reason,
                            "source_unavailable"
                                | "storage_unavailable"
                                | "authorization_unavailable"
                        )) =>
        {
            item["reason"] = task["execution"]["error"].clone();
            BatchItemState::Dispatching
        }
        Some("running")
            if matches!(
                task["execution"]["error"].as_str(),
                Some("authorization_revoked" | "move_not_issued")
            ) || (task["execution"]["unload"]["unissued"] == true
                && matches!(
                    task["execution"]["error"].as_str(),
                    Some("unload_not_issued" | "authorization_interrupted")
                ))
                || ((task["execution"]["unload"]["settled"] == true
                    || task["execution"]["unload"]["unissued"] == true)
                    && task["execution"]["error"] == "identity_unverified") =>
        {
            item["reason"] = task["execution"]["error"].clone();
            BatchItemState::Dispatching
        }
        // A generic inventory diagnostic cannot turn a proven non-command
        // into an unknown device outcome. Prefer the specific reasons above.
        Some("running")
            if task["execution"]["unissued_move"].is_string()
                || (task["execution"]["phase"] == "unloading"
                    && task["execution"]["unload"]["settled"] == true
                    && task["execution"]["error"].is_string()) =>
        {
            item["reason"] = json!("move_not_issued");
            BatchItemState::Dispatching
        }
        Some("running") if task["execution"]["error"].is_string() =>
            BatchItemState::OutcomeUnconfirmed,
        _ => BatchItemState::Dispatching,
    });
}

#[test]
fn drive_receipt_keeps_unissued_move_distinct_from_unknown_submission() {
    let dispatched = json!({"status":"running","execution":{"phase":"unloading",
        "unload":{"settled":false,"command":Uuid::new_v4(),"claim":"private"},"error":null}});
    let mut pending = json!({});
    project_drive_return(&mut pending, &dispatched);
    assert_eq!(
        pending,
        json!({"state":"outcome_unconfirmed","execution":{"phase":"unloading","unload":{"settled":false,"command":dispatched["execution"]["unload"]["command"]}}})
    );
    let interrupted = json!({"status":"running","execution":{"phase":"unloading",
        "unload":{"unissued":true},"error":"authorization_interrupted"}});
    let mut refusal = json!({});
    project_drive_return(&mut refusal, &interrupted);
    assert_eq!(refusal["execution"]["unload"]["unissued"], json!(true));
    assert_eq!(refusal["state"], "dispatching");
    assert_eq!(refusal["reason"], "authorization_interrupted");
    let mut task = json!({"status":"running","execution":{
        "phase":"unloading","unissued_move":Uuid::new_v4(),
        "unload":{"settled":true},"error":"模拟盘点失败"
    }});
    let mut held = json!({});
    project_drive_return(&mut held, &task);
    assert_eq!(
        held["execution"]["unissued_move"],
        task["execution"]["unissued_move"]
    );
    assert_eq!(held["state"], "dispatching");
    assert_eq!(held["reason"], "move_not_issued");
    assert_eq!(held["execution"]["unload"]["settled"], true);
    task["execution"]["phase"] = json!("moving");
    task["execution"]["command"] = json!(Uuid::new_v4());
    task["execution"]
        .as_object_mut()
        .unwrap()
        .remove("unissued_move");
    let mut unknown = json!({});
    project_drive_return(&mut unknown, &task);
    assert_eq!(unknown["state"], "outcome_unconfirmed");
    assert_eq!(unknown["execution"]["phase"], "moving");
    assert_eq!(
        unknown["execution"]["command"],
        task["execution"]["command"]
    );
    assert_eq!(unknown["execution"]["unload"]["settled"], true);
}

impl AcceptedBatch {
    fn wait_reason(
        &mut self,
        tr: &Transaction,
        key: &[u8],
        pos: usize,
        reason: &str,
    ) -> Result<()> {
        if self.items[pos].reason.as_deref() != Some(reason) {
            self.items[pos].reason = Some(reason.into());
            write(tr, key, self)?;
        }
        Ok(())
    }

    async fn receipt(&self, tr: &Transaction, selected: Option<Uuid>) -> Result<Value> {
        let prepared = &self.prepared;
        let batch = batch_name(prepared.batch_id);
        let status_url = format!("/admin/move-batches/{batch}");
        let mut items = Vec::new();
        let now = chrono::Utc::now().timestamp_millis();
        let mut timeouts = BTreeMap::new();
        let mut stations = BTreeMap::new();
        for ((barcode, original), result) in prepared
            .request
            .barcodes
            .iter()
            .zip(&prepared.items)
            .zip(&self.items)
        {
            if selected.is_some_and(|id| id != original.item_id) {
                continue;
            }
            let mut item =
                json!({"item_id":original.item_id,"barcode":barcode,"state":result.state});
            original.resolution.add_pool_to(&mut item);
            if original.resolution.source.is_some()
                || original.resolution.inbound.is_some()
                || original.resolution.drive.is_some()
            {
                item["queue_deadline"] = json!(self.queue_deadline);
            }
            if result.state == BatchItemState::WaitingResource
                && let Some(path) = &original.resolution.drive
                && let Some(scope) = &original.resolution.scope
            {
                if let Some(reason) = path
                    .waiting_reason(tr, &scope.library_serial, original.item_id)
                    .await?
                {
                    item["reason"] = json!(reason);
                }
            } else if let Some(reason) = &result.reason {
                item["reason"] = json!(reason);
            }
            if let Some(source) = &original.resolution.source {
                item["scope"] = json!(original.resolution.scope);
                item["source"] = json!(source.placement.address);
                if result.state == BatchItemState::OutcomeUnconfirmed {
                    let scope = original
                        .resolution
                        .scope
                        .as_ref()
                        .ok_or(CatalogError::Incomplete)?;
                    let gate = dispatch::dispatch_at(tr, source.namespace, &scope.library_serial)
                        .await?
                        .filter(|g| {
                            g.matches_item(prepared, original.item_id)
                                && g.scope == *scope
                                && g.binding.plan.barcode == *barcode
                                && g.returning == source.returning.map(|v| v.0)
                        })
                        .ok_or(CatalogError::Corrupt("共享搬带核对命令与原批次项不符"))?;
                    gate.show_pending_command(&mut item);
                }
                if let Some((id, _)) = source.returning {
                    item["handoff_generation"] = json!(id);
                }
            }
            if let Some(task) = &original.resolution.inbound {
                item["scope"] = json!(original.resolution.scope);
                item["source"] = json!(task.plan.source.address);
                item["handoff_generation"] = json!(task.request.handoff_generation);
                if matches!(
                    result.state,
                    BatchItemState::Dispatching
                        | BatchItemState::OutcomeUnconfirmed
                        | BatchItemState::Unlocking
                ) {
                    item["operation"] = json!(original.item_id);
                    item["execution"] = task
                        .batch_execution(tr, prepared.batch_id, original.item_id)
                        .await?
                        .ok_or(CatalogError::Corrupt("批次收回缺少原执行记录"))?;
                }
            }
            if let Some(path) = &original.resolution.drive {
                let scope = original
                    .resolution
                    .scope
                    .as_ref()
                    .ok_or(CatalogError::Corrupt("驱动器归槽缺少原授权范围"))?;
                item["scope"] = json!(scope);
                item["source"] = json!(path.plan.source.address);
                if result.state == BatchItemState::Dispatching
                    && let Some((task, binding)) =
                        drive_return::receipt(tr, &scope.library_serial, path, original.item_id)
                            .await?
                {
                    if task["status"] == "queued"
                        && let Some(reason) = binding
                            .wait_reason(
                                tr,
                                &scope.library_serial,
                                original.item_id,
                                now,
                                &mut timeouts,
                            )
                            .await?
                    {
                        item["reason"] = json!(reason);
                        item["state"] = json!(BatchItemState::WaitingResource);
                    } else {
                        project_drive_return(&mut item, &task);
                    }
                }
            }
            if let Some(target) = result.target {
                item["target"] = json!(target);
            }
            if result.state == BatchItemState::Succeeded
                && prepared.request.location == "ieslot"
                && original
                    .resolution
                    .source
                    .as_ref()
                    .is_some_and(|s| s.returning.is_none())
            {
                let scope = original
                    .resolution
                    .scope
                    .as_ref()
                    .ok_or(CatalogError::Corrupt("成功的共享出库缺少原物理库"))?;
                let saved = read_export(tr, &scope.library_serial, original.item_id)
                    .await?
                    .ok_or(CatalogError::Corrupt("成功的共享出库缺少原交接记录"))?;
                item["handoff_generation"] = json!(saved.binding.operation);
                item["handoff"] = json!(match saved.phase {
                    SharedExportPhase::AwaitingPickup { .. }
                        if original
                            .resolution
                            .source
                            .as_ref()
                            .is_some_and(|s| s.placement.robot_map.is_some()) =>
                        "at_ie",
                    SharedExportPhase::AwaitingPickup { .. } => "awaiting_pickup",
                    SharedExportPhase::PickedUp { .. } => "picked_up",
                    SharedExportPhase::Returning { .. } => "outcome_unconfirmed",
                    SharedExportPhase::Returned { .. } => "returned",
                    SharedExportPhase::NeedsReconciliation { .. } => "needs_reconciliation",
                    _ => return Err(CatalogError::Corrupt("成功的共享出库与原交接阶段不符")),
                });
                if matches!(
                    saved.phase,
                    SharedExportPhase::AwaitingPickup { .. } | SharedExportPhase::Returned { .. }
                ) {
                    let ns = saved.binding.namespace;
                    let serial = &scope.library_serial;
                    let address = saved.binding.plan.destination.address;
                    let activity = match stations.entry((ns, serial)) {
                        std::collections::btree_map::Entry::Vacant(e) => {
                            e.insert(StationActivity::load(tr, ns, serial).await?)
                        }
                        std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    };
                    let inbound = &activity.inbound;
                    if matches!(saved.phase, SharedExportPhase::AwaitingPickup { .. })
                        || inbound.as_ref().is_some_and(|task| {
                            task.deposit == saved.binding.operation
                                && task.plan.source.address == address
                        })
                    {
                        let mut row = json!({"handoff_generation":saved.binding.operation,"state":item["handoff"]});
                        project_station_activity(
                            tr,
                            ns,
                            serial,
                            address,
                            activity,
                            door::quarantine_case_at(tr, serial, address).await?,
                            &mut row,
                        )
                        .await?;
                        item["handoff"] = row["state"].take();
                    }
                }
            }
            items.push(item);
        }
        if selected.is_some() {
            return items
                .pop()
                .ok_or(CatalogError::Invalid("MOVE 批次项不存在"));
        }
        if items.iter().any(|item| {
            !matches!(
                item["state"].as_str(),
                Some(
                    "waiting_resource"
                        | "dispatching"
                        | "outcome_unconfirmed"
                        | "unlocking"
                        | "succeeded"
                        | "cancelled"
                        | "rejected"
                )
            )
        }) {
            return Err(CatalogError::Corrupt("MOVE 批次项状态无效"));
        }
        let status = crate::client::fdb::MoveBatchRequest::aggregate_status(&items);
        Ok(
            json!({"batch_id":batch,"request_id":prepared.request.request_id,
            "status_url":status_url,"status":status,"items":items}),
        )
    }
}

fn accepted_key(domain: Uuid, principal: Uuid, batch: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"shared-ie/batch/1/",
        domain.as_bytes(),
        principal.as_bytes(),
        batch.as_bytes(),
    ]
    .concat()
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct QueuedItem {
    domain: Uuid,
    principal: Uuid,
    batch: Uuid,
    item: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    handoff: Option<(u16, Uuid)>,
}

pub(super) async fn queued_returns(
    tr: &Transaction,
    serial: &str,
) -> Result<BTreeMap<(u16, Uuid), Uuid>> {
    let mut returns = BTreeMap::new();
    let prefix = physical_key(serial, b'q', &[]);
    let page = read_page(tr, &prefix, None, MAX_WAITING_ITEMS, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("共享 MOVE 等待队列超过上限"));
    }
    for (_, raw) in page.items {
        let queued: QueuedItem =
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("MOVE 等待索引无效"))?;
        if let Some(key) = queued.handoff {
            returns.entry(key).or_insert(queued.item);
        }
    }
    Ok(returns)
}

// Admission needs complete, validated conflict evidence. Unlike the
// scheduler, it cannot skip an unprovable record in the same physical library.
async fn strict_return_sources(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
) -> Result<BTreeSet<u16>> {
    let page = read_page(
        tr,
        &physical_key(serial, b'q', &[]),
        None,
        MAX_WAITING_ITEMS,
        false,
    )
    .await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("共享 MOVE 等待队列超过上限"));
    }
    prove_return_sources(tr, ns, serial, domain, &page.items).await
}

async fn prove_return_sources(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    rows: &[(Vec<u8>, Vec<u8>)],
) -> Result<BTreeSet<u16>> {
    let checks = futures_util::future::join_all(rows.iter().map(|(key, raw)| async {
        let (item, _, _) = dispatch::validated_waiter(tr, ns, serial, domain, key, raw).await?;
        Ok::<_, CatalogError>(item.handoff.map(|(address, _)| address))
    }))
    .await;
    let mut sources = BTreeSet::new();
    let mut unprovable = None;
    for check in checks {
        match check {
            Ok(Some(address)) => {
                sources.insert(address);
            }
            Ok(None) => {}
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::Corrupt(_) | CatalogError::Incomplete
                ) =>
            {
                unprovable.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    match unprovable {
        Some(error) => Err(error),
        None => Ok(sources),
    }
}

pub(super) async fn require_batch_return_source_free(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    address: u16,
) -> Result<()> {
    match strict_return_sources(tr, ns, serial, domain).await {
        Ok(sources) if !sources.contains(&address) => Ok(()),
        Ok(_) => Err(CatalogError::PoolBusy),
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::Corrupt(_) | CatalogError::Incomplete
            ) =>
        {
            Err(CatalogError::PoolBusy)
        }
        Err(error) => Err(error),
    }
}

fn queue_key(serial: &str, order: u64) -> Vec<u8> {
    physical_key(serial, b'q', &order.to_be_bytes())
}

async fn queued_return_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    order: u64,
    operation: Uuid,
) -> Result<Option<(Vec<u8>, QueuedItem)>> {
    let key = queue_key(serial, order);
    let Some(idx) = read::<QueuedItem>(tr, &key).await? else {
        return Ok(None);
    };
    if idx.item != operation {
        return Err(CatalogError::OwnerFenced);
    }
    require_management_domain(tr, idx.domain).await?;
    rescan::require_changer_inflight_at(tr, ns, serial, claim).await?;
    if drive_return::queued_child_at(tr, ns, serial)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    Ok(Some((key, idx)))
}

// The station remembers a released operation across slots. Keep the
// batch ID reserved even if cancellation precedes the first MOVE record.
pub(super) fn batch_operation_key(serial: &str, operation: Uuid) -> Vec<u8> {
    physical_key(serial, 0x1b, operation.as_bytes())
}

struct Submission<'a> {
    return_libraries: BTreeSet<&'a str>,
    // None means that this library cannot prove its waiting source claims.
    claimed: BTreeMap<&'a str, Option<BTreeSet<u16>>>,
}

impl<'a> Submission<'a> {
    fn new(prepared: &'a PreparedBatch) -> Self {
        let return_libraries = prepared
            .items
            .iter()
            .filter(|item| {
                let resolution = &item.resolution;
                resolution.inbound.is_some()
                    || resolution
                        .source
                        .as_ref()
                        .is_some_and(|source| source.returning.is_some())
            })
            .filter_map(|item| {
                item.resolution
                    .scope
                    .as_ref()
                    .map(|scope| scope.library_serial.as_str())
            })
            .collect();
        Self {
            return_libraries,
            claimed: BTreeMap::new(),
        }
    }

    // Initialize before the first queue mutation for this library, so that
    // every row being validated has a durable parent from an earlier batch.
    async fn initialize(
        &mut self,
        tr: &Transaction,
        ns: Uuid,
        serial: &'a str,
        domain: Uuid,
        rows: &[(Vec<u8>, Vec<u8>)],
    ) -> Result<()> {
        if self.return_libraries.contains(serial) && !self.claimed.contains_key(serial) {
            let sources = match prove_return_sources(tr, ns, serial, domain, rows).await {
                Ok(sources) => Some(sources),
                Err(error)
                    if matches!(
                        error.domain(),
                        CatalogError::Corrupt(_) | CatalogError::Incomplete
                    ) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            self.claimed.insert(serial, sources);
        }
        Ok(())
    }
}

async fn queue_item<'a>(
    tr: &Transaction,
    ns: Uuid,
    serial: &'a str,
    item: &QueuedItem,
    target: Option<u16>,
    submission: &mut Submission<'a>,
) -> Result<BatchItemResult> {
    let prefix = physical_key(serial, b'q', &[]);
    let current = read_page(tr, &prefix, None, MAX_WAITING_ITEMS, false).await?;
    if current.items.len() >= MAX_WAITING_ITEMS {
        return Ok(BatchItemResult::reject("waiting_queue_full"));
    }
    submission
        .initialize(tr, ns, serial, item.domain, &current.items)
        .await?;
    if let Some((address, _)) = item.handoff {
        if submission
            .claimed
            .get(serial)
            .and_then(Option::as_ref)
            .is_none_or(|sources| sources.contains(&address))
        {
            return Ok(BatchItemResult::reject("source_busy"));
        }
        if let Err(error) = intake::waiting::require_free(tr, serial, address).await {
            if matches!(error.domain(), CatalogError::PoolBusy) {
                return Ok(BatchItemResult::reject("source_busy"));
            }
            return Err(error);
        }
        if intake::pending_at(tr, ns, serial)
            .await?
            .is_some_and(|task| task.plan.source.address == address)
            || dispatch::dispatch_at(tr, ns, serial)
                .await?
                .is_some_and(|gate| {
                    gate.returning.is_some() && gate.binding.plan.destination.address == address
                })
        {
            return Ok(BatchItemResult::reject("source_busy"));
        }
    }
    let operation = batch_operation_key(serial, item.item);
    if tr.get(&operation, false).await?.is_some()
        || intake::operation_exists(tr, serial, item.item).await?
        || read_export(tr, serial, item.item).await?.is_some()
    {
        return Ok(BatchItemResult::reject("operation_id_conflict"));
    }
    tr.set(&operation, item.batch.as_bytes());
    let sequence = physical_key(serial, b'n', &[]);
    let previous = match tr.get(&sequence, false).await? {
        None => 0,
        Some(raw) if raw.len() == 8 => read_u64(&raw),
        Some(_) => return Err(CatalogError::Corrupt("共享出库等槽顺序无效")),
    };
    let order = previous
        .checked_add(1)
        .ok_or(CatalogError::Corrupt("共享出库等槽顺序超限"))?;
    tr.set(&sequence, &order.to_be_bytes());
    write(tr, &queue_key(serial, order), item)?;
    if let Some((address, _)) = item.handoff {
        submission
            .claimed
            .get_mut(serial)
            .and_then(Option::as_mut)
            .ok_or(CatalogError::Corrupt("共享收回来源证明缺失"))?
            .insert(address);
    }
    Ok(BatchItemResult {
        state: BatchItemState::WaitingResource,
        reason: None,
        queue_order: Some(order),
        target,
    })
}

async fn already_there(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    address: u16,
    reason: &str,
) -> Result<BatchItemResult> {
    handoff::drive::require_admitting(tr, ns, serial).await?;
    if tr
        .get(&native_device::library_gate(ns, serial), false)
        .await?
        .is_some()
        || moves::pending_at(tr, ns, serial).await?.is_some()
        || exclusion::current_at(tr, ns, serial).await?.is_some()
    {
        return Ok(BatchItemResult::reject("source_busy"));
    }
    Ok(BatchItemResult {
        state: BatchItemState::Succeeded,
        reason: Some(reason.to_owned()),
        queue_order: None,
        target: Some(address),
    })
}

async fn accept_item<'a>(
    tr: &Transaction,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
    prepared: &'a PreparedBatch,
    index: usize,
    proofs: &BTreeMap<String, Uuid>,
    now: i64,
    submission: &mut Submission<'a>,
) -> Result<BatchItemResult> {
    let original = &prepared.items[index];
    let barcode = &prepared.request.barcodes[index];
    match proofs.get(barcode) {
        None => return Ok(BatchItemResult::reject("source_proof_missing")),
        Some(&proof) if proof != original.proof => {
            return Ok(BatchItemResult::reject("source_proof_mismatch"));
        }
        _ => {}
    }
    if let Some(task) = &original.resolution.inbound {
        if prepared.expires_at <= now {
            return Ok(BatchItemResult::reject("source_proof_expired"));
        }
        let serial = &task.scope.library_serial;
        let route = routes
            .get(serial)
            .copied()
            .ok_or(CatalogError::Incomplete)?;
        let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
        if library_observations::waiting_for_source_sample(
            tr,
            ns,
            serial,
            &task.plan.barcode,
            task.plan.source.address,
            Some(task.placement),
            task.media_identity,
        )
        .await?
        {
            return Ok(BatchItemResult::reject("original_handoff_unavailable"));
        }
        let reason = match inbound_change_reason(tr, ns, task, history::CheckMode::Admission).await
        {
            Err(error) if matches!(error.domain(), CatalogError::LogicalInventoryBlocked(_)) => {
                Some("logical_inventory_blocked")
            }
            result => result?,
        };
        if let Some(reason) = reason {
            return Ok(BatchItemResult::reject(reason));
        }
        if prepared.request.location == "ieslot" {
            return already_there(tr, ns, serial, task.plan.source.address, "already_at_ie").await;
        }
        let queued = QueuedItem {
            handoff: Some((task.plan.source.address, task.deposit)),
            domain: prepared.request.management_domain,
            principal: prepared.principal,
            batch: prepared.batch_id,
            item: original.item_id,
        };
        return queue_item(
            tr,
            ns,
            serial,
            &queued,
            (!task.select_on_dispatch).then_some(task.plan.destination.address),
            submission,
        )
        .await;
    }
    if let Some(path) = &original.resolution.drive {
        if prepared.expires_at <= now {
            return Ok(BatchItemResult::reject("source_proof_expired"));
        }
        let scope = original
            .resolution
            .scope
            .as_ref()
            .ok_or(CatalogError::Corrupt("驱动器归槽缺少原授权范围"))?;
        let serial = &scope.library_serial;
        let route = routes
            .get(serial)
            .copied()
            .ok_or(CatalogError::Incomplete)?;
        let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
        match drive_return::check_binding(
            tr,
            ns,
            serial,
            &prepared.request,
            path,
            history::CheckMode::Admission,
        )
        .await?
        {
            drive_return::BindingCheck::Current => {}
            drive_return::BindingCheck::Missing => {
                return Ok(BatchItemResult::reject("source_unverified"));
            }
            drive_return::BindingCheck::Rejected(reason) => {
                return Ok(BatchItemResult::reject(reason));
            }
        }
        let queued = QueuedItem {
            handoff: None,
            domain: prepared.request.management_domain,
            principal: prepared.principal,
            batch: prepared.batch_id,
            item: original.item_id,
        };
        let result = queue_item(
            tr,
            ns,
            serial,
            &queued,
            Some(path.plan.destination.address),
            submission,
        )
        .await?;
        if result.state == BatchItemState::WaitingResource {
            path.bind_mount(tr, serial).await?;
        }
        return Ok(result);
    }
    let Some(source) = &original.resolution.source else {
        return Ok(BatchItemResult::reject(
            original
                .resolution
                .reason
                .as_deref()
                .ok_or(CatalogError::Corrupt("MOVE 拒绝记录缺少原因"))?,
        ));
    };
    if prepared.expires_at <= now {
        return Ok(BatchItemResult::reject("source_proof_expired"));
    }
    let scope = original
        .resolution
        .scope
        .as_ref()
        .ok_or(CatalogError::Corrupt("MOVE 源缺少授权范围"))?;
    let serial = &scope.library_serial;
    let Some(&route) = routes.get(serial) else {
        return Err(CatalogError::Incomplete);
    };
    let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
    let fresh = resolve_move_source(
        &MoveInventory::new(tr, ns, serial),
        barcode,
        &prepared.request,
        scope.logical_library,
        history::CheckMode::Admission,
    )
    .await?;
    if let Some(reason @ ("home_unverified" | "damaged_history" | "ip_checkpoint_required")) =
        fresh.as_ref().and_then(|item| item.reason.as_deref())
    {
        return Ok(BatchItemResult::reject(reason));
    }
    if let Some(reason) = source_change_reason(fresh.as_ref(), source) {
        return Ok(BatchItemResult::reject(reason.code()));
    }
    if source.returning.is_some() && prepared.request.location == "ieslot" {
        return already_there(tr, ns, serial, source.placement.address, "already_at_ie").await;
    }
    if source.returning.is_none() && prepared.request.location == "homeslot" {
        return already_there(tr, ns, serial, source.placement.address, "already_home").await;
    }
    let queued = QueuedItem {
        handoff: source
            .returning
            .map(|(id, _)| (source.placement.address, id)),
        domain: prepared.request.management_domain,
        principal: prepared.principal,
        batch: prepared.batch_id,
        item: original.item_id,
    };
    queue_item(tr, ns, serial, &queued, None, submission).await
}

impl ManagedCatalog {
    pub(crate) async fn submit_move_batch(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        principal: Uuid,
        request: &PrepareMoveBatch,
        preview: &MoveBatchPreview,
        proofs: &BTreeMap<String, Uuid>,
    ) -> Result<(Value, bool)> {
        if proofs
            .keys()
            .any(|barcode| !request.barcodes.contains(barcode))
        {
            return Err(CatalogError::Invalid("MOVE 源凭证包含原请求范围外的条码"));
        }
        let domain = request.management_domain;
        let key = prepare_key(domain, principal, request.request_id);
        self.db
            .run(|tr, _| {
                let key = &key;
                async move {
                    requests::retry_result(
                        async {
                            require_management_domain(&tr, domain).await?;
                            let prepared = read::<PreparedBatch>(&tr, key)
                                .await?
                                .ok_or(CatalogError::Invalid("缺少 MOVE 原准备回执"))?;
                            if prepared.request != *request || prepared.principal != principal {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            if prepared.resolutions() != preview.resolutions(&BTreeSet::new()) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            let index = accepted_key(domain, principal, prepared.batch_id);
                            if let Some(batch) = read::<AcceptedBatch>(&tr, &index).await? {
                                if batch.supplied_proofs != *proofs {
                                    return Err(CatalogError::IdempotencyMismatch);
                                }
                                return Ok((batch.receipt(&tr, None).await?, true));
                            }
                            let now = chrono::Utc::now().timestamp();
                            let mut items = Vec::with_capacity(prepared.items.len());
                            let mut submission = Submission::new(&prepared);
                            for index in 0..prepared.items.len() {
                                items.push(
                                    accept_item(
                                        &tr,
                                        routes,
                                        &prepared,
                                        index,
                                        proofs,
                                        now,
                                        &mut submission,
                                    )
                                    .await?,
                                );
                            }
                            let batch = AcceptedBatch {
                                prepared,
                                supplied_proofs: proofs.clone(),
                                queue_deadline: now + QUEUE_LIFETIME_SECONDS,
                                items,
                            };
                            write(&tr, &index, &batch)?;
                            Ok((batch.receipt(&tr, None).await?, false))
                        }
                        .await
                        .map_err(notifications::atomic_error),
                    )
                }
            })
            .await?
    }

    pub(crate) async fn move_batch_scopes(
        &self,
        domain: Uuid,
        principal: Uuid,
        batch: Uuid,
        item: Option<Uuid>,
    ) -> Result<Option<BTreeSet<MoveBatchScope>>> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let Some(saved) =
            read::<AcceptedBatch>(&tr, &accepted_key(domain, principal, batch)).await?
        else {
            return Ok(None);
        };
        if item.is_some_and(|id| {
            !saved
                .prepared
                .items
                .iter()
                .any(|record| record.item_id == id)
        }) {
            return Ok(None);
        }
        Ok(Some(
            saved
                .prepared
                .items
                .iter()
                .filter(|record| item.is_none_or(|id| record.item_id == id))
                .filter_map(|record| record.resolution.scope.clone())
                .collect(),
        ))
    }

    pub(crate) async fn get_move_batch(
        &self,
        domain: Uuid,
        principal: Uuid,
        batch: Uuid,
        item: Option<Uuid>,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        require_management_domain(&tr, domain).await?;
        let Some(saved) =
            read::<AcceptedBatch>(&tr, &accepted_key(domain, principal, batch)).await?
        else {
            return Ok(None);
        };
        Ok(Some(saved.receipt(&tr, item).await?))
    }

    pub(crate) async fn cancel_move_batch(
        &self,
        domain: Uuid,
        principal: Uuid,
        batch: Uuid,
        item: Option<Uuid>,
    ) -> Result<Option<Value>> {
        let key = accepted_key(domain, principal, batch);
        self.db
            .run(|tr, _| {
                let key = &key;
                async move {
                    requests::retry_result(
                        async {
                            require_management_domain(&tr, domain).await?;
                            let Some(mut saved) = read::<AcceptedBatch>(&tr, key).await? else {
                                return Ok(None);
                            };
                            let expired = chrono::Utc::now().timestamp() >= saved.queue_deadline;
                            for (original, result) in
                                saved.prepared.items.iter().zip(&mut saved.items)
                            {
                                if item.is_some_and(|id| id != original.item_id) {
                                    continue;
                                }
                                if result.state == BatchItemState::Dispatching {
                                    // The original lock owner must finish cleanup. A late
                                    // cancellation cannot supersede the deadline or an earlier cancel.
                                    if expired && original.resolution.drive.is_none() {
                                        continue;
                                    }
                                    if let Some(source) = &original.resolution.source {
                                        let serial = &original
                                            .resolution
                                            .scope
                                            .as_ref()
                                            .ok_or(CatalogError::Incomplete)?
                                            .library_serial;
                                        dispatch::cancel_locking(
                                            &tr,
                                            source.namespace,
                                            serial,
                                            original.item_id,
                                            batch,
                                        )
                                        .await?;
                                        result.reason = Some("cancel_requested".into());
                                    } else if let Some(task) = &original.resolution.inbound {
                                        intake::cancel_locking(&tr, task, original.item_id, batch)
                                            .await?;
                                        result.reason = Some("cancel_requested".into());
                                    } else if let (Some(path), Some(scope)) =
                                        (&original.resolution.drive, &original.resolution.scope)
                                        && let Some(settled) = drive_return::cancel(
                                            &tr,
                                            &scope.library_serial,
                                            path,
                                            original.item_id,
                                        )
                                        .await?
                                        && settled["status"] == "cancelled"
                                    {
                                        result.state = BatchItemState::Cancelled;
                                    }
                                    continue;
                                }
                                if result.state != BatchItemState::WaitingResource {
                                    continue;
                                }
                                let scope = original
                                    .resolution
                                    .scope
                                    .as_ref()
                                    .ok_or(CatalogError::Corrupt("排队项缺少原授权范围"))?;
                                let order = result
                                    .queue_order
                                    .ok_or(CatalogError::Corrupt("排队项缺少原排队顺序"))?;
                                let queue = queue_key(&scope.library_serial, order);
                                let entry = read::<QueuedItem>(&tr, &queue)
                                    .await?
                                    .ok_or(CatalogError::Corrupt("排队项缺少原排队索引"))?;
                                if entry.domain != domain
                                    || entry.principal != principal
                                    || entry.batch != batch
                                    || entry.item != original.item_id
                                {
                                    return Err(CatalogError::Corrupt("MOVE 排队索引与原任务不符"));
                                }
                                tr.clear(&queue);
                                if expired {
                                    *result = BatchItemResult::reject("queue_deadline_exceeded");
                                    continue;
                                }
                                result.state = BatchItemState::Cancelled;
                                result.reason = None;
                                result.queue_order = None;
                            }
                            let receipt = saved.receipt(&tr, item).await?;
                            write(&tr, key, &saved)?;
                            Ok(Some(receipt))
                        }
                        .await
                        .map_err(notifications::atomic_error),
                    )
                }
            })
            .await?
    }
}

async fn inbound_change_reason(
    tr: &Transaction,
    ns: Uuid,
    task: &intake::IntakeTask,
    history_check: history::CheckMode,
) -> Result<Option<&'static str>> {
    if intake::waiting::snapshot(tr, ns, &task.scope.library_serial, task.plan.source.address)
        .await?
        .is_some()
    {
        return Ok(Some("original_handoff_ended"));
    }
    match intake::plan(
        tr,
        ns,
        &task.scope.library_serial,
        task.domain,
        task.principal,
        &task.plan.barcode,
        intake::SourceRequest::Batch(&task.request, history_check),
    )
    .await
    {
        Ok(fresh) => Ok((!task.same_bound_path(&fresh)).then_some("original_handoff_ended")),
        Err(error)
            if matches!(
                error.domain(),
                CatalogError::IntakeLibraryMismatch | CatalogError::HomeConflict
            ) =>
        {
            Ok(Some("home_conflict"))
        }
        Err(error) if matches!(error.domain(), CatalogError::DamagedHistory(_)) => {
            Ok(Some("damaged_history"))
        }
        Err(error) if matches!(error.domain(), CatalogError::Invalid(_)) => {
            Ok(Some("original_handoff_ended"))
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn inbound_expired(tr: &Transaction, task: &intake::IntakeTask) -> Result<bool> {
    let Some(batch) = task.batch else {
        return Ok(false);
    };
    let saved = read::<AcceptedBatch>(tr, &accepted_key(task.domain, task.principal, batch))
        .await?
        .ok_or(CatalogError::Incomplete)?;
    Ok(chrono::Utc::now().timestamp() >= saved.queue_deadline)
}

pub(super) async fn project_inbound_phase(
    tr: &Transaction,
    task: &intake::IntakeTask,
) -> Result<()> {
    let Some(batch) = task.batch else {
        return Ok(());
    };
    let key = accepted_key(task.domain, task.principal, batch);
    let mut saved = read::<AcceptedBatch>(tr, &key)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let pos = saved
        .prepared
        .items
        .iter()
        .position(|item| item.item_id == task.request.request_id)
        .ok_or(CatalogError::Corrupt("共享归槽任务缺少原批次项"))?;
    let result = &mut saved.items[pos];
    if let Some(reason) = task.reason_code() {
        result.reason = Some(reason.into());
    }
    result.state = match task.phase {
        intake::IntakePhase::Locking => BatchItemState::Dispatching,
        intake::IntakePhase::DeviceRejected { .. }
        | intake::IntakePhase::Moving { .. }
        | intake::IntakePhase::NotIssued { .. } => BatchItemState::OutcomeUnconfirmed,
        intake::IntakePhase::Unlocking { .. } => BatchItemState::Unlocking,
        intake::IntakePhase::Succeeded => BatchItemState::Succeeded,
        intake::IntakePhase::Refused if task.cancel_requested => {
            result.reason = None;
            BatchItemState::Cancelled
        }
        intake::IntakePhase::Refused => {
            result
                .reason
                .get_or_insert_with(|| "original_handoff_ended_or_refused".into());
            BatchItemState::Rejected
        }
    };
    write(tr, &key, &saved)
}

enum WaiterCheck {
    Inventory,
    MountEnded,
}

// Live and published source conflicts settle the same original queued
// child, both indexes and the parent. A running child has no queue index.
fn validate_waiter_binding(
    ns: Uuid,
    serial: &str,
    queue: &[u8],
    idx: &QueuedItem,
    batch: &AcceptedBatch,
    pos: usize,
) -> Result<()> {
    let item = &batch.items[pos];
    let resolution = &batch.prepared.items[pos].resolution;
    let bound = match (&resolution.source, &resolution.inbound, &resolution.drive) {
        (Some(source), None, None) => {
            source.namespace == ns
                && idx.handoff
                    == source
                        .returning
                        .map(|(id, _)| (source.placement.address, id))
        }
        (None, Some(task), None) => {
            task.namespace == ns && idx.handoff == Some((task.plan.source.address, task.deposit))
        }
        (None, None, Some(path)) => path.namespace == ns && idx.handoff.is_none(),
        _ => false,
    };
    if !bound
        || batch.prepared.request.barcodes.len() != batch.prepared.items.len()
        || batch.items.len() != batch.prepared.items.len()
        || item
            .queue_order
            .is_none_or(|n| queue_key(serial, n) != queue)
        || resolution
            .scope
            .as_ref()
            .is_none_or(|s| s.library_serial != serial)
        || !(item.state == BatchItemState::WaitingResource
            || (item.state == BatchItemState::Dispatching && resolution.drive.is_some()))
    {
        return Err(CatalogError::Corrupt("等待队列与原任务不符"));
    }
    Ok(())
}

async fn reconcile_waiter(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    queue: Vec<u8>,
    idx: &QueuedItem,
    now: i64,
    check: WaiterCheck,
) -> Result<()> {
    let (key, mut batch, pos) = dispatch::indexed(tr, idx).await?;
    validate_waiter_binding(ns, serial, &queue, idx, &batch, pos)?;
    let item = &mut batch.items[pos];
    // A second return may have finished this mount while
    // the first child was backing off. The physical index
    // exists only until the child acquires the gate.
    let mut reason = if now >= batch.queue_deadline {
        "queue_deadline_exceeded"
    } else if item.state == BatchItemState::Dispatching
        && let Some(path) = &batch.prepared.items[pos].resolution.drive
        && path.namespace == ns
        && (matches!(check, WaiterCheck::MountEnded)
            || path.source_evidence(tr, serial).await?
                == library_observations::SourceEvidence::Changed)
    {
        "original_drive_mount_ended"
    } else {
        return Ok(());
    };
    require_management_domain(tr, idx.domain).await?;
    if item.state == BatchItemState::Dispatching {
        let path = batch.prepared.items[pos]
            .resolution
            .drive
            .as_ref()
            .ok_or(CatalogError::Corrupt("排队归槽缺少原驱动器路径"))?;
        let settled = drive_return::cancel(tr, serial, path, idx.item)
            .await?
            .ok_or(CatalogError::Corrupt("排队归槽子任务不在等待队列"))?;
        if settled["result"]["reason"] == "queue_deadline_exceeded" {
            reason = "queue_deadline_exceeded";
        }
    }
    *item = BatchItemResult::reject(reason);
    write(tr, &key, &batch)?;
    tr.clear(&queue);
    Ok(())
}

async fn require_expiry_admission(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
    domain: Uuid,
) -> Result<bool> {
    require_management_domain(tr, domain).await?;
    if let Err(error) = handoff::drive::require_admitting(tr, ns, serial).await {
        return if matches!(error.domain(), CatalogError::OwnerFenced) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    rescan::require_changer_inflight_at(tr, ns, serial, claim).await?;
    Ok(true)
}

async fn expire_waiter_row(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    domain: Uuid,
    intake: bool,
    now: i64,
    (key, raw): (Vec<u8>, &[u8]),
) -> Result<()> {
    if intake {
        return intake::waiting::expire_row(tr, ns, serial, domain, now, &key, raw).await;
    }
    let idx: QueuedItem =
        serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("归槽队列索引无效"))?;
    if idx.domain != domain {
        return Err(CatalogError::Corrupt("批次等待项的管理域不符"));
    }
    reconcile_waiter(tr, ns, serial, key, &idx, now, WaiterCheck::Inventory).await
}

// Only row-level errors are wrapped for rollback. A failed owner/domain check
// or a transient database error must stop the sweep, not advance its cursor.
fn corrupt_expiry_row(error: &CatalogError) -> bool {
    matches!(error, CatalogError::Fdb(FdbBindingError::CustomError(_)))
        && matches!(
            error.domain(),
            CatalogError::Corrupt(_) | CatalogError::Incomplete
        )
}

impl ManagedCatalog {
    // Separate transactions and cursors per waiting index. In the normal case
    // commit the bounded page together. If a corrupt row aborts that page,
    // retry each current row in its own transaction, never commit partial
    // mutations from a failed row, and leave its original bytes untouched.
    pub(crate) async fn expire_ie_waiters(
        &self,
        route: ActiveLibraryRoute,
        serial: &str,
        claim: DeviceClaim,
        domain: Uuid,
        intake: bool,
        after: Option<&[u8]>,
    ) -> Result<(Option<Vec<u8>>, usize)> {
        const LIMIT: usize = 16;
        let now = chrono::Utc::now().timestamp();
        let prefix = physical_key(serial, if intake { 0x04 } else { b'q' }, &[]);
        let page_result = self
            .db
            .run(|tr, _| {
                let prefix = &prefix;
                async move {
                    requests::retry_result(
                        async {
                            let ns =
                                routing::require_drive_ha_namespace(&tr, serial, route).await?;
                            let page = read_page(&tr, prefix, after, LIMIT, false).await?;
                            if page.items.is_empty()
                                || !require_expiry_admission(&tr, ns, serial, claim, domain).await?
                            {
                                return Ok(None);
                            }
                            for (key, raw) in page.items {
                                expire_waiter_row(
                                    &tr,
                                    ns,
                                    serial,
                                    domain,
                                    intake,
                                    now,
                                    (key, &raw),
                                )
                                .await
                                .map_err(notifications::atomic_error)?;
                            }
                            Ok(page.next)
                        }
                        .await,
                    )
                }
            })
            .await
            .map_err(CatalogError::from)
            .and_then(|result| result);
        match page_result {
            Ok(next) => return Ok((next, 0)),
            Err(error) if corrupt_expiry_row(&error) => (),
            Err(error) => return Err(error),
        }

        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let page = read_page(&tr, &prefix, after, LIMIT, false).await?;
        if page.items.is_empty()
            || !require_expiry_admission(&tr, ns, serial, claim, domain).await?
        {
            return Ok((None, 0));
        }
        drop(tr);
        let mut skipped = 0;
        for (key, _) in page.items {
            let row_result = self
                .db
                .run(|tr, _| {
                    let key = &key;
                    async move {
                        requests::retry_result(
                            async {
                                let ns =
                                    routing::require_drive_ha_namespace(&tr, serial, route).await?;
                                if !require_expiry_admission(&tr, ns, serial, claim, domain).await?
                                {
                                    return Ok(false);
                                }
                                if let Some(raw) = tr.get(key, false).await? {
                                    expire_waiter_row(
                                        &tr,
                                        ns,
                                        serial,
                                        domain,
                                        intake,
                                        now,
                                        (key.clone(), &raw),
                                    )
                                    .await
                                    .map_err(notifications::atomic_error)?;
                                }
                                Ok(true)
                            }
                            .await,
                        )
                    }
                })
                .await
                .map_err(CatalogError::from)
                .and_then(|result| result);
            match row_result {
                Ok(true) => (),
                Ok(false) => return Ok((None, skipped)),
                Err(error) if corrupt_expiry_row(&error) => {
                    skipped += 1;
                    log::warn!("带库 {serial} 保留异常共享 I/E 等待记录：{error}");
                }
                Err(error) => return Err(error),
            }
        }
        Ok((page.next, skipped))
    }

    pub(crate) async fn try_arm_queued_return(
        &self,
        route: ActiveLibraryRoute,
        serial: &str,
        claim: DeviceClaim,
        order: u64,
        operation: Uuid,
    ) -> Result<Option<intake::IntakeTask>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let gate = native_device::library_gate(ns, serial);
                        let Some((queue, idx)) =
                            queued_return_at(&tr, ns, serial, claim, order, operation).await?
                        else {
                            return Ok(None);
                        };
                        if tr.get(&gate, false).await?.is_some()
                            || layout_at(&tr, serial).await?.is_none()
                        {
                            return Ok(None);
                        }
                        if let Err(error) = handoff::drive::require_admitting(&tr, ns, serial).await
                        {
                            return if matches!(error.domain(), CatalogError::OwnerFenced) {
                                Ok(None)
                            } else {
                                Err(error)
                            };
                        }
                        let (key, mut saved, pos) = dispatch::indexed(&tr, &idx).await?;
                        let Some(task) = saved.prepared.items[pos].resolution.inbound.as_ref()
                        else {
                            return Ok(None);
                        };
                        if task.scope.library_serial != serial
                            || idx.domain != task.domain
                            || idx.principal != task.principal
                            || saved.items[pos].state != BatchItemState::WaitingResource
                            || saved.items[pos]
                                .queue_order
                                .is_none_or(|order| queue_key(serial, order) != queue)
                        {
                            return Err(CatalogError::Corrupt("归槽队列与原范围不符"));
                        }
                        let expired = chrono::Utc::now().timestamp() >= saved.queue_deadline;
                        if !expired {
                            if library_observations::waiting_for_source_sample(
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
                                saved.wait_reason(&tr, &key, pos, "source_unavailable")?;
                                return Ok(None);
                            }
                            match inbound_change_reason(
                                &tr,
                                ns,
                                task,
                                history::CheckMode::Execution,
                            )
                            .await
                            {
                                Err(e) if intake::keep_waiting(&e) => {
                                    if matches!(
                                        e.domain(),
                                        CatalogError::LogicalInventoryBlocked(_)
                                    ) {
                                        saved.wait_reason(
                                            &tr,
                                            &key,
                                            pos,
                                            "logical_inventory_blocked",
                                        )?;
                                    }
                                    return Ok(None);
                                }
                                Ok(None) => (),
                                Ok(Some(reason)) => {
                                    saved.items[pos] = BatchItemResult::reject(reason);
                                    write(&tr, &key, &saved)?;
                                    tr.clear(&queue);
                                    return Ok(None);
                                }
                                Err(e) => return Err(e),
                            }
                        } else {
                            saved.items[pos] = BatchItemResult::reject("queue_deadline_exceeded");
                            write(&tr, &key, &saved)?;
                            tr.clear(&queue);
                            return Ok(None);
                        }
                        if intake::operation_exists(&tr, serial, idx.item).await? {
                            saved.items[pos] = BatchItemResult::reject("operation_id_conflict");
                            write(&tr, &key, &saved)?;
                            tr.clear(&queue);
                            return Ok(None);
                        }
                        let available =
                            native_device::require_library_available(&tr, ns, serial).await;
                        if available
                            .as_ref()
                            .is_err_and(|error| matches!(error.domain(), CatalogError::PoolBusy))
                            || exclusion::current_at(&tr, ns, serial).await?.is_some()
                        {
                            return Ok(None);
                        }
                        available?;
                        let mut task = task.clone();
                        if task.select_on_dispatch {
                            let inv =
                                library_observations::current_ie_inventory_at(&tr, ns, serial)
                                    .await?
                                    .ok_or(CatalogError::Incomplete)?;
                            let Some(target) = intake::select_home(
                                &tr,
                                ns,
                                serial,
                                task.scope.logical_library,
                                &task.plan.map,
                                &inv,
                                task.plan.home_address,
                            )
                            .await?
                            else {
                                saved.wait_reason(&tr, &key, pos, "storage_unavailable")?;
                                return Ok(None);
                            };
                            task.plan.destination.address = target;
                            task.plan.home_address = Some(target);
                            task.plan.validate()?;
                            task.select_on_dispatch = false;
                            saved.items[pos].target = Some(target);
                        }
                        task.request.request_id = idx.item;
                        task.batch = Some(idx.batch);
                        saved.items[pos].reason = None;
                        saved.items[pos].state = BatchItemState::Dispatching;
                        saved.items[pos].queue_order = None;
                        write(&tr, &key, &saved)?;
                        tr.clear(&queue);
                        intake::save(&tr, &task)?;
                        Ok(Some(task))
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
async fn move_resolution_keeps_scope_without_motion_proof() {
    use super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let barcode = "T001L8";
    let inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":4,"num_of_ieslots":1,
        "slot_layout":{"storage_start":1001,"ie_start":101},
        "volumes":[{"barcode":barcode,"address":1001,"element_type":2,
            "medium_type":1,"source_address":null,"home_slot":1}],
        "drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]
    });
    catalog
        .record_changer_inventory(&serial, route, claim, &inventory)
        .await
        .unwrap();
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: vec![barcode.into()],
        location: "ieslot".into(),
        library: Some(serial.clone()),
        pool: None,
    };
    let tr = catalog.db.create_trx().unwrap();
    let rejected = resolve_move_source(
        &MoveInventory::new(&tr, ns, &serial),
        barcode,
        &request,
        None,
        history::CheckMode::Admission,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(rejected.scope.unwrap().library_serial, serial);
    assert_eq!(rejected.reason.as_deref(), Some("source_unverified"));
    assert!(rejected.source.is_none());
    assert!(
        resolve_move_source(
            &MoveInventory::new(&tr, ns, &serial),
            barcode,
            &request,
            Some(Uuid::new_v4()),
            history::CheckMode::Admission,
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn batch_preview_reuses_inventory_but_refreshes_each_attempt() {
    use super::tests::new_physical_library;
    use library_observations::INVENTORY_POINT_READS;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, _, route, claim) = new_physical_library(&catalog).await;
    let mut inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":4,"num_of_ieslots":1,
        "slot_layout":{"storage_start":1001,"ie_start":101},
        "volumes":[
            {"barcode":"T001L8","address":1001,"element_type":2,"medium_type":1,
             "source_address":null,"home_slot":1},
            {"barcode":"T002L8","address":1002,"element_type":2,"medium_type":1,
             "source_address":null,"home_slot":2}
        ],
        "drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]
    });
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &inventory,
            Some(&BTreeMap::from([(1001, [1; 24]), (1002, [2; 24])])),
        )
        .await
        .unwrap();
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: vec!["T001L8".into(), "MISSINGL8".into(), "T002L8".into()],
        location: "ieslot".into(),
        library: Some(serial.clone()),
        pool: None,
    };
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let principal = Uuid::new_v4();
    INVENTORY_POINT_READS.set(0);
    let preview = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap();
    let reasons = preview
        .resolutions(&BTreeSet::new())
        .into_iter()
        .map(|item| item.reason.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        reasons,
        vec![
            "no_authorized_shared_slot",
            "source_unverified",
            "no_authorized_shared_slot"
        ]
    );
    assert_eq!(INVENTORY_POINT_READS.get(), 1);

    // Publishing a new observation with no placement proof must be visible
    // in the next preview (including a retry with the same request ID).
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    catalog
        .record_changer_inventory(&serial, route, claim, &inventory)
        .await
        .unwrap();
    INVENTORY_POINT_READS.set(0);
    let preview = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap();
    assert!(
        preview
            .resolutions(&BTreeSet::new())
            .iter()
            .all(|item| item.reason.as_deref() == Some("source_unverified"))
    );
    assert_eq!(INVENTORY_POINT_READS.get(), 1);
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn export_preview_rejects_conflicting_history_per_cartridge() {
    use super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let layout = Uuid::new_v4();
    let map = ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        storage_start: 1001,
        storage_count: 7,
        ie_start: 101,
        ie_count: 256,
        dt_start: 1,
        dt_count: 1,
    };
    let at = chrono::Utc::now().to_rfc3339();
    let tr = catalog.db.create_trx().unwrap();
    write(
        &tr,
        &physical_key(&serial, b'l', &[]),
        &SharedIeLayout {
            robot_only: false,
            generation: layout,
            slots: map.shared_ie_addresses().unwrap(),
        },
    )
    .unwrap();
    let location = |address, kind| MoveLocation {
        address,
        kind,
        drive_serial: None,
    };
    let plan = |barcode: &str, home| MovePlan {
        version: 1,
        barcode: barcode.into(),
        captured_at: at.clone(),
        map: map.clone(),
        source: location(home, MoveLocationKind::Storage),
        destination: location(101, MoveLocationKind::ImportExport),
        home_address: Some(home),
    };
    history::record(
        &tr,
        &serial,
        &SharedExport {
            namespace: ns,
            operation: Uuid::new_v4(),
            principal,
            logical_library: None,
            layout,
            plan: plan("OUTL8", 1001),
        },
    )
    .await
    .unwrap();
    for (barcode, home) in [("WRONGL8", 1005), ("MATCHL8", 1003)] {
        let mut incoming = plan(barcode, home);
        std::mem::swap(&mut incoming.source, &mut incoming.destination);
        history::record_first_intake(&tr, ns, &serial, None, Uuid::new_v4(), &incoming)
            .await
            .unwrap();
    }
    let bad_history = physical_key(&serial, b'H', b"BADL8");
    tr.set(&bad_history, b"invalid history");
    tr.commit().await.unwrap();
    let barcodes = ["OUTL8", "WRONGL8", "MATCHL8", "NEWL8", "BADL8", "LATEL8"];
    let volumes = barcodes
        .iter()
        .enumerate()
        .map(|(i, barcode)| {
            json!({
                "barcode":barcode,"address":1001+i,"element_type":2,"medium_type":1,
                "source_address":null,"home_slot":i+1,"media_identity":Uuid::new_v4()
            })
        })
        .collect::<Vec<_>>();
    let inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,"observed_at":at,
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":7,"num_of_ieslots":256,"slot_layout":{"storage_start":1001,"ie_start":101},
        "move_map":map,"volumes":volumes,"drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]
    });
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &inventory,
            Some(&BTreeMap::from([
                (1001, [1; 24]),
                (1002, [2; 24]),
                (1003, [3; 24]),
                (1004, [4; 24]),
                (1005, [5; 24]),
                (1006, [6; 24]),
            ])),
        )
        .await
        .unwrap();
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        barcodes: barcodes.iter().map(|barcode| (*barcode).into()).collect(),
        location: "ieslot".into(),
        library: Some(serial.clone()),
        pool: None,
    };
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let volume = Uuid::new_v4();
    let tr = catalog.db.create_trx().unwrap();
    catalog
        .offline_export_fixture(&tr, &serial, ns, Uuid::new_v4(), volume, "NEWL8")
        .await;
    let pending = active_volume::deferred_maintenance_key(volume);
    tr.set(&pending, b"unconfirmed maintenance");
    tr.commit().await.unwrap();
    let withheld = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap()
        .resolutions(&BTreeSet::new());
    assert_eq!(
        withheld[3].reason.as_deref(),
        Some("ip_checkpoint_required")
    );
    assert!(withheld[3].source.is_none() && withheld[2].source.is_some());
    let tr = catalog.db.create_trx().unwrap();
    tr.clear(&pending);
    tr.commit().await.unwrap();
    let preview = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap();
    let items = preview.resolutions(&BTreeSet::new());
    assert_eq!(items.len(), 6);
    for item in &items[..2] {
        assert_eq!(item.reason.as_deref(), Some("home_conflict"));
        assert!(item.source.is_none());
        assert_eq!(item.scope.as_ref().unwrap().library_serial, serial);
    }
    for item in [&items[2], &items[3], &items[5]] {
        assert!(item.reason.is_none(), "{:?}", item.reason);
        assert!(item.source.is_some());
    }
    assert_eq!(items[4].reason.as_deref(), Some("damaged_history"));
    assert!(items[4].source.is_none());
    assert_eq!(items[4].scope.as_ref().unwrap().library_serial, serial);
    let prepared = catalog
        .prepare_move_batch(&routes, principal, &request, &preview, &BTreeSet::new())
        .await
        .unwrap();
    let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
    // A previously matching history changes after prepare. Submit must
    // revalidate it, while an independent cartridge can still queue.
    let tr = catalog.db.create_trx().unwrap();
    history::record(
        &tr,
        &serial,
        &SharedExport {
            namespace: ns,
            operation: Uuid::new_v4(),
            principal,
            logical_library: None,
            layout,
            plan: plan("MATCHL8", 1003),
        },
    )
    .await
    .unwrap();
    let late_history = physical_key(&serial, b'H', b"LATEL8");
    tr.set(&late_history, b"invalid later history");
    tr.commit().await.unwrap();
    let preview = catalog
        .preview_prepared_move_batch(principal, &request)
        .await
        .unwrap();
    let (accepted, replay) = catalog
        .submit_move_batch(&routes, principal, &request, &preview, &proofs)
        .await
        .unwrap();
    assert!(!replay);
    for item in &accepted["items"].as_array().unwrap()[..3] {
        assert_eq!(item["state"], "rejected", "{accepted}");
        assert_eq!(item["reason"], "home_conflict", "{accepted}");
    }
    assert_eq!(
        accepted["items"][3]["state"], "waiting_resource",
        "{accepted}"
    );
    for item in &accepted["items"].as_array().unwrap()[4..] {
        assert_eq!(item["state"], "rejected", "{accepted}");
        assert_eq!(item["reason"], "damaged_history", "{accepted}");
    }
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        tr.get(&bad_history, false).await.unwrap().as_deref(),
        Some(b"invalid history".as_slice())
    );
    assert_eq!(
        tr.get(&late_history, false).await.unwrap().as_deref(),
        Some(b"invalid later history".as_slice())
    );
    let bad = queue_key(&serial, 0);
    tr.set(&bad, b"invalid waiting index");
    let foreign = queue_key(&serial, 2);
    write(
        &tr,
        &foreign,
        &QueuedItem {
            domain: Uuid::new_v4(),
            principal,
            batch: Uuid::new_v4(),
            item: Uuid::new_v4(),
            handoff: None,
        },
    )
    .unwrap();
    let missing = queue_key(&serial, 3);
    write(
        &tr,
        &missing,
        &QueuedItem {
            domain,
            principal,
            batch: Uuid::new_v4(),
            item: Uuid::new_v4(),
            handoff: None,
        },
    )
    .unwrap();
    // Test the full supported I/E layout, including blocked slots at opposite
    // ends and across the polling page boundary.
    let reserved = physical_key(&serial, b's', &101u16.to_be_bytes());
    let reservation = Uuid::new_v4();
    tr.set(&reserved, reservation.as_bytes());
    let deposit_key = door::deposit_key(&serial, 132);
    write(
        &tr,
        &deposit_key,
        &door::Deposit {
            generation: Uuid::new_v4(),
            layout,
            barcode: "DEPOSITL8".into(),
            placement: [9; 24],
            quarantined: false,
            media_identity: Some(Uuid::new_v4()),
        },
    )
    .unwrap();
    let quarantine = door::isolate(&tr, &serial, 133, layout).await.unwrap();
    let last = physical_key(&serial, b's', &356u16.to_be_bytes());
    tr.set(&last, reservation.as_bytes());
    tr.commit().await.unwrap();
    let started = std::time::Instant::now();
    let work = catalog
        .shared_export_work(&serial, route, claim, domain)
        .await;
    eprintln!("full I/E layout poll elapsed={:?}", started.elapsed());
    let jobs = match work.unwrap() {
        dispatch::ExportWork::Waiting(jobs) => jobs,
        _ => panic!("waiting export must not acquire a mechanical gate"),
    };
    assert_eq!(jobs.len(), 1);
    let dispatch::QueuedMove::Export(job) = &jobs[0] else {
        panic!("expected export")
    };
    assert_eq!(job.barcode, "NEWL8");
    assert_eq!(
        job.targets,
        (101..=356)
            .filter(|address| ![101, 132, 133, 356].contains(address))
            .collect::<Vec<_>>()
    );
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        tr.get(&reserved, false).await.unwrap().as_deref(),
        Some(reservation.as_bytes().as_slice())
    );
    assert!(door::deposit_at(&tr, &serial, 132).await.unwrap().is_some());
    assert_eq!(
        door::quarantine_case_at(&tr, &serial, 133).await.unwrap(),
        Some(quarantine)
    );
    assert_eq!(
        tr.get(&last, false).await.unwrap().as_deref(),
        Some(reservation.as_bytes().as_slice())
    );
    assert_eq!(
        tr.get(&bad, false).await.unwrap().as_deref(),
        Some(b"invalid waiting index".as_slice())
    );
    assert!(tr.get(&foreign, false).await.unwrap().is_some());
    assert!(tr.get(&missing, false).await.unwrap().is_some());
    assert!(
        tr.get(&native_device::library_gate(ns, &serial), false)
            .await
            .unwrap()
            .is_none()
    );
    drop(tr);
    let tr = catalog.db.create_trx().unwrap();
    let corrupt_deposit = door::deposit_key(&serial, 354);
    tr.set(&corrupt_deposit, b"invalid deposit");
    tr.commit().await.unwrap();
    assert!(
        matches!(catalog.shared_export_work(&serial, route, claim, domain).await, Err(error) if matches!(error.domain(), CatalogError::Corrupt(_)))
    );
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        tr.get(&corrupt_deposit, false).await.unwrap().as_deref(),
        Some(b"invalid deposit".as_slice())
    );
    let batch_id = Uuid::parse_str(
        prepared["batch_id"]
            .as_str()
            .unwrap()
            .strip_prefix("batch-")
            .unwrap(),
    )
    .unwrap();
    let key = accepted_key(domain, principal, batch_id);
    let mut saved: AcceptedBatch = read(&tr, &key).await.unwrap().unwrap();
    let deadline = saved.queue_deadline;
    saved.queue_deadline = chrono::Utc::now().timestamp() - 1;
    write(&tr, &key, &saved).unwrap();
    tr.commit().await.unwrap();
    // An expired task must remain visible for settlement even if an
    // unrelated target proof cannot be decoded.
    let work = catalog
        .shared_export_work(&serial, route, claim, domain)
        .await
        .unwrap();
    assert!(matches!(work, dispatch::ExportWork::Waiting(jobs)
        if matches!(jobs.as_slice(), [dispatch::QueuedMove::Export(job)] if job.targets.is_empty() && job.return_home.is_none())));
    let tr = catalog.db.create_trx().unwrap();
    saved.queue_deadline = deadline;
    write(&tr, &key, &saved).unwrap();
    tr.clear(&corrupt_deposit);
    for order in 4..=200 {
        tr.set(&queue_key(&serial, order), b"invalid");
    }
    tr.commit().await.unwrap();
    assert!(
        matches!(catalog.shared_export_work(&serial,route,claim,domain).await.unwrap(),
        dispatch::ExportWork::Waiting(jobs) if jobs.is_empty())
    );
    let tr = catalog.db.create_trx().unwrap();
    assert_eq!(
        read_page(&tr, &physical_key(&serial, b'q', &[]), None, 202, false)
            .await
            .unwrap()
            .items
            .len(),
        201
    );
    assert!(queued_returns(&tr, &serial).await.is_err());
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn unknown_inventory_is_authorized_before_reporting_rejection() {
    use super::tests::{new_physical_library, physical_library_in};
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, _, route, claim) = new_physical_library(&catalog).await;
    let (other, _, other_ns, other_route, other_claim) =
        physical_library_in(&catalog, domain).await;
    let barcode = "T001L8";
    let mut inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":4,"num_of_ieslots":1,"slot_layout":{"storage_start":1001,"ie_start":101},
        "volumes":[{"barcode":barcode,"address":1001,"element_type":2,"medium_type":1,
            "source_address":null,"home_slot":1}],
        "drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]
    });
    let tr = catalog.db.create_trx().unwrap();
    write(
        &tr,
        &physical_key(&serial, b'l', &[]),
        &SharedIeLayout {
            robot_only: false,
            generation: Uuid::new_v4(),
            slots: BTreeSet::from([101]),
        },
    )
    .unwrap();
    tr.commit().await.unwrap();
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &inventory,
            Some(&BTreeMap::from([(1001, [1; 24])])),
        )
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial.clone(), route), (other.clone(), other_route)]);
    let principal = Uuid::new_v4();
    let known = MoveBatchScope {
        library_serial: serial.clone(),
        logical_library: None,
    };
    let unknown = MoveBatchScope {
        library_serial: other.clone(),
        logical_library: None,
    };
    let request = PrepareMoveBatch {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        library: None,
        barcodes: vec![barcode.into()],
        location: "ieslot".into(),
        pool: None,
    };
    for (denied, reason) in [
        (BTreeSet::new(), "source_unverified"),
        (BTreeSet::from([known.clone()]), "source_unverified"),
        (BTreeSet::from([unknown.clone()]), "source_unverified"),
        (
            BTreeSet::from([known.clone(), unknown.clone()]),
            "shared_ie_forbidden",
        ),
    ] {
        let request = PrepareMoveBatch {
            request_id: Uuid::new_v4(),
            ..request.clone()
        };
        let preview = catalog
            .preview_move_batch(&routes, principal, &request)
            .await
            .unwrap();
        assert_eq!(
            preview.scopes(),
            BTreeSet::from([known.clone(), unknown.clone()])
        );
        let prepared = catalog
            .prepare_move_batch(&routes, principal, &request, &preview, &denied)
            .await
            .unwrap();
        assert_eq!(prepared["items"][0]["reason"], reason);
        assert_eq!(prepared["items"][0]["state"], "rejected");
        assert!(prepared["items"][0].get("scope").is_none());
        let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
        let replay = catalog
            .preview_prepared_move_batch(principal, &request)
            .await
            .unwrap();
        let (accepted, _) = catalog
            .submit_move_batch(&routes, principal, &request, &replay, &proofs)
            .await
            .unwrap();
        assert_eq!(accepted["items"][0]["state"], "rejected");
        assert_eq!(accepted["items"][0]["reason"], reason);
    }
    let explicit = PrepareMoveBatch {
        library: Some(serial.clone()),
        request_id: Uuid::new_v4(),
        ..request.clone()
    };
    let explicit_preview = catalog
        .preview_move_batch(&routes, principal, &explicit)
        .await
        .unwrap();
    assert_eq!(explicit_preview.scopes(), BTreeSet::from([known.clone()]));
    assert!(
        explicit_preview.resolutions(&BTreeSet::new())[0]
            .source
            .is_some()
    );

    // The authorized scope was uncertain during preview but changes before
    // preparation. The earlier decision must not be persisted on the new facts.
    let preview = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap();
    inventory["library_serial"] = json!(other);
    inventory["owner"] = json!(other_claim.node);
    inventory["round"] = json!(other_claim.round);
    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["volumes"] = json!([]);
    catalog
        .record_changer_inventory(&other, other_route, other_claim, &inventory)
        .await
        .unwrap();
    let error = catalog
        .prepare_move_batch(
            &routes,
            principal,
            &request,
            &preview,
            &BTreeSet::from([known.clone()]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error.domain(), CatalogError::OwnerFenced));

    // Simulate a new changer round without a current inventory sample.
    let new_claim = DeviceClaim {
        node: 2,
        round: other_claim.round + 1,
    };
    catalog
        .begin_recall_changer(
            &other,
            other_route,
            new_claim,
            &crate::scsi::reservation::PrStatus {
                generation: 0,
                keys: vec![],
                holder: None,
            },
        )
        .await
        .unwrap();
    catalog
        .confirm_recall_changer(&other, other_route, new_claim)
        .await
        .unwrap();
    // A stored child definition appears after preview. Scope discovery must
    // read the definition in the same transaction as the fresh resolution.
    let request = PrepareMoveBatch {
        request_id: Uuid::new_v4(),
        ..request
    };
    let before_child = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap();
    let logical = Uuid::new_v4();
    let tr = catalog.db.create_trx().unwrap();
    logical_libraries::seed_logical_definition_fixture(
        &tr,
        other_ns,
        &other,
        crate::logical_library::CreateLogicalLibrary {
            version: 1,
            id: logical,
            name: "unknown-child".into(),
            resources: crate::logical_library::LogicalLibraryResources {
                storage_slots: vec![1001],
                ..Default::default()
            },
        },
    );
    tr.commit().await.unwrap();
    let error = catalog
        .prepare_move_batch(
            &routes,
            principal,
            &request,
            &before_child,
            &BTreeSet::from([known.clone(), unknown.clone()]),
        )
        .await
        .unwrap_err();
    assert!(matches!(error.domain(), CatalogError::OwnerFenced));
    let child = MoveBatchScope {
        library_serial: other,
        logical_library: Some(logical),
    };
    let preview = catalog
        .preview_move_batch(&routes, principal, &request)
        .await
        .unwrap();
    assert_eq!(
        preview.scopes(),
        BTreeSet::from([known.clone(), unknown.clone(), child.clone()])
    );
    let prepared = catalog
        .prepare_move_batch(
            &routes,
            principal,
            &request,
            &preview,
            &BTreeSet::from([known, unknown]),
        )
        .await
        .unwrap();
    assert_eq!(prepared["items"][0]["reason"], "source_unverified");
    assert_eq!(prepared["items"][0]["state"], "rejected");
    assert!(prepared["items"][0].get("scope").is_none());
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn expiry_pages_advance_past_live_waits_while_mechanical_gate_is_busy() {
    use super::tests::new_physical_library;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let map = ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        storage_start: 1001,
        storage_count: 100,
        ie_start: 101,
        ie_count: 1,
        dt_start: 1,
        dt_count: 1,
    };
    let layout = SharedIeLayout {
        robot_only: false,
        generation: Uuid::new_v4(),
        slots: BTreeSet::from([101]),
    };
    let tr = catalog.db.create_trx().unwrap();
    write(&tr, &physical_key(&serial, b'l', &[]), &layout).unwrap();
    tr.commit().await.unwrap();
    let volumes: Vec<_> = (0..100)
        .map(|i| {
            json!({
                "barcode":format!("T{i:03}L8"),"address":1001+i,"element_type":2,"medium_type":1,
                "source_address":null,"home_slot":i+1,"media_identity":Uuid::new_v4()
            })
        })
        .collect();
    let inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":100,"num_of_ieslots":1,"slot_layout":{"storage_start":1001,"ie_start":101},
        "move_map":map,"volumes":volumes,"drives":[{"serial":format!("DRV-{serial}"),"address":1,"barcode":null}]
    });
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &inventory,
            Some(&(0..100).map(|i| (1001 + i, [i as u8 + 1; 24])).collect()),
        )
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let mut keys = Vec::new();
    for start in (0..100).step_by(16) {
        let request = PrepareMoveBatch {
            management_domain: domain,
            request_id: Uuid::new_v4(),
            barcodes: (start..100.min(start + 16))
                .map(|i| format!("T{i:03}L8"))
                .collect(),
            location: "ieslot".into(),
            library: Some(serial.clone()),
            pool: None,
        };
        let preview = catalog
            .preview_move_batch(&routes, principal, &request)
            .await
            .unwrap();
        let prepared = catalog
            .prepare_move_batch(&routes, principal, &request, &preview, &BTreeSet::new())
            .await
            .unwrap();
        let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
        let preview = catalog
            .preview_prepared_move_batch(principal, &request)
            .await
            .unwrap();
        let (accepted, _) = catalog
            .submit_move_batch(&routes, principal, &request, &preview, &proofs)
            .await
            .unwrap();
        assert!(
            accepted["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["state"] == "waiting_resource"),
            "{accepted}"
        );
        let batch = Uuid::parse_str(
            accepted["batch_id"]
                .as_str()
                .unwrap()
                .strip_prefix("batch-")
                .unwrap(),
        )
        .unwrap();
        keys.push(accepted_key(domain, principal, batch));
    }
    let started = std::time::Instant::now();
    let work = catalog
        .shared_export_work(&serial, route, claim, domain)
        .await
        .unwrap();
    eprintln!(
        "full 100-item scheduling poll elapsed={:?}",
        started.elapsed()
    );
    let dispatch::ExportWork::Waiting(jobs) = work else {
        panic!("unexpected mechanical gate")
    };
    assert_eq!(jobs.len(), 100);
    for (index, job) in jobs.iter().enumerate() {
        assert!(
            matches!(job, dispatch::QueuedMove::Export(job) if job.barcode == format!("T{index:03}L8") && job.targets == [101])
        );
    }
    let tr = catalog.db.create_trx().unwrap();
    let started = std::time::Instant::now();
    assert!(
        strict_return_sources(&tr, ns, &serial, domain)
            .await
            .unwrap()
            .is_empty()
    );
    eprintln!(
        "full 100-item strict source proof elapsed={:?}",
        started.elapsed()
    );
    drop(tr);
    let gate = native_device::library_gate(ns, &serial);
    let mechanical =
        json!({"version":1,"epoch":1,"operation":Uuid::new_v4(),"fingerprint":"a".repeat(64)})
            .to_string();
    let tr = catalog.db.create_trx().unwrap();
    tr.set(&gate, mechanical.as_bytes());
    let mut expired: AcceptedBatch = read(&tr, keys.last().unwrap()).await.unwrap().unwrap();
    expired.queue_deadline = chrono::Utc::now().timestamp() - 1;
    write(&tr, keys.last().unwrap(), &expired).unwrap();
    let bad_batch = queue_key(&serial, 101);
    let bad_claim = physical_key(&serial, 0x04, &101u16.to_be_bytes());
    tr.set(&bad_batch, b"invalid batch index");
    tr.set(&bad_claim, b"invalid claim index");
    tr.commit().await.unwrap();

    assert!(matches!(
        catalog.shared_export_work(&serial, route, claim, domain).await.unwrap(),
        dispatch::ExportWork::Waiting(jobs) if jobs.is_empty()
    ));
    assert!(
        catalog
            .expire_ie_waiters(route, &serial, claim, Uuid::new_v4(), false, None)
            .await
            .is_err()
    );
    let (batch, intake) = tokio::join!(
        catalog.expire_ie_waiters(route, &serial, claim, domain, false, None),
        catalog.expire_ie_waiters(route, &serial, claim, domain, true, None),
    );
    let (next, skipped) = batch.unwrap();
    assert!(next.is_some());
    assert_eq!(skipped, 0);
    let mut cursor = next;
    assert_eq!(intake.unwrap(), (None, 1));
    for _ in 1..6 {
        let (next, skipped) = catalog
            .expire_ie_waiters(route, &serial, claim, domain, false, cursor.as_deref())
            .await
            .unwrap();
        assert!(next.is_some());
        assert_eq!(skipped, 0);
        cursor = next;
    }
    let tr = catalog.db.create_trx().unwrap();
    let page = read_page(&tr, &physical_key(&serial, b'q', &[]), None, 102, false)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 101);
    assert_eq!(
        tr.get(&gate, false).await.unwrap().as_deref(),
        Some(mechanical.as_bytes())
    );
    drop(tr);
    let (next, skipped) = catalog
        .expire_ie_waiters(route, &serial, claim, domain, false, cursor.as_deref())
        .await
        .unwrap();
    assert_eq!((next, skipped), (None, 1));
    let tr = catalog.db.create_trx().unwrap();
    let page = read_page(&tr, &physical_key(&serial, b'q', &[]), None, 102, false)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 97);
    let saved: AcceptedBatch = read(&tr, keys.last().unwrap()).await.unwrap().unwrap();
    assert!(
        saved
            .items
            .iter()
            .all(|item| item.state == BatchItemState::Rejected
                && item.reason.as_deref() == Some("queue_deadline_exceeded"))
    );
    for key in &keys[..6] {
        let mut live: AcceptedBatch = read(&tr, key).await.unwrap().unwrap();
        live.queue_deadline = chrono::Utc::now().timestamp() - 1;
        write(&tr, key, &live).unwrap();
    }
    tr.commit().await.unwrap();
    cursor = None;
    for _ in 0..6 {
        let (next, skipped) = catalog
            .expire_ie_waiters(route, &serial, claim, domain, false, cursor.as_deref())
            .await
            .unwrap();
        assert!(next.is_some());
        assert_eq!(skipped, 0);
        cursor = next;
    }
    assert_eq!(
        catalog
            .expire_ie_waiters(route, &serial, claim, domain, false, cursor.as_deref())
            .await
            .unwrap(),
        (None, 1)
    );
    let tr = catalog.db.create_trx().unwrap();
    let page = read_page(&tr, &physical_key(&serial, b'q', &[]), None, 2, false)
        .await
        .unwrap();
    assert_eq!(
        page.items,
        vec![(bad_batch, b"invalid batch index".to_vec())]
    );
    assert_eq!(
        tr.get(&bad_claim, false).await.unwrap().as_deref(),
        Some(b"invalid claim index".as_slice())
    );
    assert_eq!(
        tr.get(&gate, false).await.unwrap().as_deref(),
        Some(mechanical.as_bytes())
    );
    for key in keys {
        let saved: AcceptedBatch = read(&tr, &key).await.unwrap().unwrap();
        assert!(
            saved
                .items
                .iter()
                .all(|item| item.state == BatchItemState::Rejected
                    && item.reason.as_deref() == Some("queue_deadline_exceeded"))
        );
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn mixed_home_batch_isolates_damaged_drive_and_inbound_history() {
    use super::tests::physical_library_in;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let domain = Uuid::new_v4();
    for damage_before_prepare in [true, false] {
        let (serial, _, ns, route, claim) = physical_library_in(&catalog, domain).await;
        let principal = Uuid::new_v4();
        let drive = format!("DRV-{serial}");
        let drive_barcode = "DRIVEL8";
        let inbound_barcode = "INBOUNDL8";
        let healthy_barcode = "HEALTHYL8";
        let drive_identity = Uuid::new_v4();
        let inbound_identity = Uuid::new_v4();
        let layout = Uuid::new_v4();
        let map = catalog
            .mounted_home_fixture(ns, &serial, &drive, drive_barcode, Uuid::new_v4(), true)
            .await;
        let tr = catalog.db.create_trx().unwrap();
        write(
            &tr,
            &physical_key(&serial, b'l', &[]),
            &SharedIeLayout {
                robot_only: false,
                generation: layout,
                slots: BTreeSet::from([map.ie_start]),
            },
        )
        .unwrap();
        let plan = |barcode: &str, home| MovePlan {
            version: 1,
            barcode: barcode.into(),
            captured_at: chrono::Utc::now().to_rfc3339(),
            map: map.clone(),
            source: MoveLocation {
                address: home,
                kind: MoveLocationKind::Storage,
                drive_serial: None,
            },
            destination: MoveLocation {
                address: map.ie_start,
                kind: MoveLocationKind::ImportExport,
                drive_serial: None,
            },
            home_address: Some(home),
        };
        let binding = SharedExport {
            namespace: ns,
            operation: Uuid::new_v4(),
            principal,
            logical_library: None,
            layout,
            plan: plan(inbound_barcode, map.storage_start + 1),
        };
        history::record(&tr, &serial, &binding).await.unwrap();
        for key in reservation_keys(&serial, &binding) {
            tr.set(&key, binding.operation.as_bytes());
        }
        save_export(
            &tr,
            &serial,
            &ExportRecord {
                binding,
                station_continuity: Some([8; 24]),
                source_placement: Some([9; 24]),
                phase: SharedExportPhase::AwaitingPickup {
                    command: Uuid::new_v4(),
                },
                awaiting_pickup_since_millis: Some(chrono::Utc::now().timestamp_millis()),
                target_placement: Some([2; 24]),
                media_identity: Some(inbound_identity),
            },
        )
        .unwrap();
        let mut healthy = plan(healthy_barcode, map.storage_start + 2);
        std::mem::swap(&mut healthy.source, &mut healthy.destination);
        history::record_first_intake(&tr, ns, &serial, None, Uuid::new_v4(), &healthy)
            .await
            .unwrap();
        tr.commit().await.unwrap();
        let inventory = json!({
            "library_serial":serial,"owner":claim.node,"round":claim.round,
            "observed_at":chrono::Utc::now().to_rfc3339(),
            "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
            "num_of_slots":map.storage_count,"num_of_ieslots":map.ie_count,
            "slot_layout":{"storage_start":map.storage_start,"ie_start":map.ie_start},
            "move_map":map,
            "volumes":[
                {"barcode":drive_barcode,"address":map.dt_start,"element_type":4,"medium_type":1,
                 "source_address":null,"home_slot":null,"media_identity":drive_identity},
                {"barcode":inbound_barcode,"address":map.ie_start,"element_type":3,"medium_type":1,
                 "source_address":null,"home_slot":null,"media_identity":inbound_identity},
                {"barcode":healthy_barcode,"address":map.storage_start+2,"element_type":2,"medium_type":1,
                 "source_address":null,"home_slot":3,"media_identity":Uuid::new_v4()}
            ],
            "drives":[{"serial":drive,"address":map.dt_start,"barcode":drive_barcode}]
        });
        catalog
            .record_changer_inventory_sample(
                &serial,
                route,
                claim,
                &inventory,
                Some(&BTreeMap::from([
                    (map.dt_start, [1; 24]),
                    (map.ie_start, [2; 24]),
                    (map.storage_start + 2, [3; 24]),
                ])),
            )
            .await
            .unwrap();
        let request = PrepareMoveBatch {
            management_domain: domain,
            request_id: Uuid::new_v4(),
            library: Some(serial.clone()),
            barcodes: [drive_barcode, inbound_barcode, healthy_barcode]
                .map(str::to_owned)
                .to_vec(),
            location: "homeslot".into(),
            pool: None,
        };
        let routes = BTreeMap::from([(serial.clone(), route)]);
        let drive_history = physical_key(&serial, 0x01, drive_barcode.as_bytes());
        let inbound_history = physical_key(&serial, b'H', inbound_barcode.as_bytes());
        let damage = |tr: &Transaction| {
            tr.set(&drive_history, b"invalid identity");
            tr.set(&inbound_history, b"invalid history");
        };
        if damage_before_prepare {
            let tr = catalog.db.create_trx().unwrap();
            damage(&tr);
            tr.commit().await.unwrap();
        }
        let preview = catalog
            .preview_move_batch(&routes, principal, &request)
            .await
            .unwrap();
        let items = preview.resolutions(&BTreeSet::new());
        for item in &items[..2] {
            assert_eq!(item.scope.as_ref().unwrap().library_serial, serial);
            if damage_before_prepare {
                assert_eq!(item.reason.as_deref(), Some("damaged_history"));
                assert!(item.drive.is_none() && item.inbound.is_none());
            } else {
                assert!(item.reason.is_none(), "{:?}", item.reason);
            }
        }
        assert!(items[2].source.is_some(), "{:?}", items[2].reason);
        if !damage_before_prepare {
            let mut first_batch = None;
            for attempt in 0..2 {
                let mut returning = request.clone();
                returning.request_id = Uuid::new_v4();
                returning.barcodes = vec![inbound_barcode.into()];
                let preview = catalog
                    .preview_move_batch(&routes, principal, &returning)
                    .await
                    .unwrap();
                let prepared = catalog
                    .prepare_move_batch(&routes, principal, &returning, &preview, &BTreeSet::new())
                    .await
                    .unwrap();
                let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
                let preview = catalog
                    .preview_prepared_move_batch(principal, &returning)
                    .await
                    .unwrap();
                let (result, _) = catalog
                    .submit_move_batch(&routes, principal, &returning, &preview, &proofs)
                    .await
                    .unwrap();
                if attempt == 0 {
                    assert_eq!(result["items"][0]["state"], "waiting_resource", "{result}");
                    first_batch = Some(
                        Uuid::parse_str(
                            result["batch_id"]
                                .as_str()
                                .unwrap()
                                .strip_prefix("batch-")
                                .unwrap(),
                        )
                        .unwrap(),
                    );
                } else {
                    assert_eq!(result["items"][0]["state"], "rejected", "{result}");
                    assert_eq!(result["items"][0]["reason"], "source_busy", "{result}");
                }
            }
            let mut direct = items[1].inbound.as_ref().unwrap().request.clone();
            direct.request_id = Uuid::new_v4();
            let admission = catalog
                .ie_intake_preview(&serial, route, domain, principal, inbound_barcode, &direct)
                .await
                .unwrap();
            assert!(matches!(catalog.request_ie_intake(route, &admission).await,
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy)));
            catalog
                .cancel_move_batch(domain, principal, first_batch.unwrap(), None)
                .await
                .unwrap()
                .unwrap();
            let bad_queue = queue_key(&serial, 0);
            let tr = catalog.db.create_trx().unwrap();
            tr.set(&bad_queue, b"invalid waiting row");
            tr.commit().await.unwrap();
            let mut mixed = request.clone();
            mixed.request_id = Uuid::new_v4();
            mixed.barcodes = vec![inbound_barcode.into(), healthy_barcode.into()];
            let preview = catalog
                .preview_move_batch(&routes, principal, &mixed)
                .await
                .unwrap();
            let prepared = catalog
                .prepare_move_batch(&routes, principal, &mixed, &preview, &BTreeSet::new())
                .await
                .unwrap();
            let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
            let preview = catalog
                .preview_prepared_move_batch(principal, &mixed)
                .await
                .unwrap();
            let (accepted, _) = catalog
                .submit_move_batch(&routes, principal, &mixed, &preview, &proofs)
                .await
                .unwrap();
            assert_eq!(accepted["items"][0]["state"], "rejected", "{accepted}");
            assert_eq!(accepted["items"][0]["reason"], "source_busy", "{accepted}");
            assert_eq!(accepted["items"][1]["state"], "succeeded", "{accepted}");
            let tr = catalog.db.create_trx().unwrap();
            assert_eq!(
                tr.get(&bad_queue, false).await.unwrap().as_deref(),
                Some(b"invalid waiting row".as_slice())
            );
            tr.clear(&bad_queue);
            tr.commit().await.unwrap();
        }
        let prepared = catalog
            .prepare_move_batch(&routes, principal, &request, &preview, &BTreeSet::new())
            .await
            .unwrap();
        let proofs = serde_json::from_value(prepared["source_proofs"].clone()).unwrap();
        if !damage_before_prepare {
            let tr = catalog.db.create_trx().unwrap();
            damage(&tr);
            tr.commit().await.unwrap();
            let tr = catalog.db.create_trx().unwrap();
            assert!(matches!(
                drive_return::check_binding(&tr, ns, &serial, &request, items[0].drive.as_ref().unwrap(), history::CheckMode::Execution).await,
                Err(error) if matches!(error.domain(), CatalogError::Corrupt(_))
            ));
            assert!(matches!(
                inbound_change_reason(&tr, ns, items[1].inbound.as_ref().unwrap(), history::CheckMode::Execution).await,
                Err(error) if matches!(error.domain(), CatalogError::Corrupt(_))
            ));
        }
        let preview = catalog
            .preview_prepared_move_batch(principal, &request)
            .await
            .unwrap();
        let (accepted, replay) = catalog
            .submit_move_batch(&routes, principal, &request, &preview, &proofs)
            .await
            .unwrap();
        assert!(!replay);
        for item in &accepted["items"].as_array().unwrap()[..2] {
            assert_eq!(item["state"], "rejected", "{accepted}");
            assert_eq!(item["reason"], "damaged_history", "{accepted}");
        }
        assert_eq!(accepted["items"][2]["state"], "succeeded", "{accepted}");
        let tr = catalog.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&drive_history, false).await.unwrap().as_deref(),
            Some(b"invalid identity".as_slice())
        );
        assert_eq!(
            tr.get(&inbound_history, false).await.unwrap().as_deref(),
            Some(b"invalid history".as_slice())
        );
        assert!(
            read_page(&tr, &physical_key(&serial, b'q', &[]), None, 101, false)
                .await
                .unwrap()
                .items
                .is_empty()
        );
        assert!(
            tr.get(&native_device::library_gate(ns, &serial), false)
                .await
                .unwrap()
                .is_none()
        );
        drop(tr);
        let tr = catalog.db.create_trx().unwrap();
        tr.set(&physical_key(&serial, b'l', &[]), b"invalid layout");
        tr.commit().await.unwrap();
        let mut next = request.clone();
        next.request_id = Uuid::new_v4();
        assert!(
            matches!(catalog.preview_move_batch(&routes, principal, &next).await, Err(error) if matches!(error.domain(), CatalogError::Corrupt(_)))
        );
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn return_admission_isolates_unprovable_queue_by_physical_library() {
    use super::tests::physical_library_in;
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let domain = Uuid::new_v4();
    let (bad, _, bad_ns, _, _) = physical_library_in(&catalog, domain).await;
    let (good, _, good_ns, _, _) = physical_library_in(&catalog, domain).await;
    let principal = Uuid::new_v4();
    let batch = Uuid::new_v4();
    let item = |handoff| QueuedItem {
        domain,
        principal,
        batch,
        item: Uuid::new_v4(),
        handoff,
    };
    let dangling = item(None);
    let dangling_key = queue_key(&bad, 1);
    let tr = catalog.db.create_trx().unwrap();
    write(&tr, &dangling_key, &dangling).unwrap();
    tr.commit().await.unwrap();
    let tr = catalog.db.create_trx().unwrap();
    let mut submission = Submission {
        return_libraries: BTreeSet::from([bad.as_str(), good.as_str()]),
        claimed: BTreeMap::new(),
    };
    let first = queue_item(
        &tr,
        bad_ns,
        &bad,
        &item(Some((101, Uuid::new_v4()))),
        None,
        &mut submission,
    )
    .await
    .unwrap();
    assert_eq!(first.reason.as_deref(), Some("source_busy"));
    // The unaffected library can queue an ordinary export before its first return.
    let ordinary = queue_item(&tr, good_ns, &good, &item(None), None, &mut submission)
        .await
        .unwrap();
    assert!(ordinary.state == BatchItemState::WaitingResource);
    let first = queue_item(
        &tr,
        good_ns,
        &good,
        &item(Some((101, Uuid::new_v4()))),
        None,
        &mut submission,
    )
    .await
    .unwrap();
    assert!(first.state == BatchItemState::WaitingResource);
    let duplicate = queue_item(
        &tr,
        good_ns,
        &good,
        &item(Some((101, Uuid::new_v4()))),
        None,
        &mut submission,
    )
    .await
    .unwrap();
    assert_eq!(duplicate.reason.as_deref(), Some("source_busy"));
    let independent = queue_item(
        &tr,
        good_ns,
        &good,
        &item(Some((102, Uuid::new_v4()))),
        None,
        &mut submission,
    )
    .await
    .unwrap();
    assert!(independent.state == BatchItemState::WaitingResource);
    assert!(
        read::<QueuedItem>(&tr, &dangling_key)
            .await
            .unwrap()
            .as_ref()
            == Some(&dangling)
    );
    assert_eq!(
        read_page(&tr, &physical_key(&bad, b'q', &[]), None, 101, false)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        read_page(&tr, &physical_key(&good, b'q', &[]), None, 101, false)
            .await
            .unwrap()
            .items
            .len(),
        3
    );
    // The public batch submit writes the parent before commit; this test
    // leaves its internal queue-only transaction uncommitted.
}
