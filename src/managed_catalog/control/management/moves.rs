//! Persistent plans for explicit mechanical moves; no blind replay on takeover.
use super::*;
use crate::managed_catalog::DeviceClaim;
use crate::managed_catalog::drive_ownership::recall::{pending, ready_changer_at};
mod drive;
pub(crate) use drive::{
    DriveMoveRecovery, RejectedUnload, UnloadAdmission, UnloadAdmissionOutcome, UnloadHold,
    UnloadObservation,
};
mod legacy_reconciliation;
pub(crate) use legacy_reconciliation::LegacyMoveReconciliation;
pub(in crate::managed_catalog::control) mod onboard_homes;
pub(crate) use onboard_homes::OnboardHome;
mod plan;
pub(in crate::managed_catalog) use drive::require_move_drive_record;
pub(super) use drive::require_prepare_at;
pub use plan::{MoveExecution, MoveLocation, MoveLocationKind, MovePhase, MovePlan};

// Only a still queued drive return can expire without device effects.
pub(super) async fn expired_drive_result(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Option<Value>> {
    if request.value()["change"]["kind"] == "media-move"
        && shared_ie::drive_return_binding_at(tr, serial, request)
            .await?
            .is_some_and(|binding| binding.queue_expired())
    {
        return Ok(Some(json!({
            "error":"驱动器归槽等待期限已到",
            "effects":"not_started",
            "reason":"queue_deadline_exceeded"
        })));
    }
    Ok(None)
}

pub(super) fn validate_execution(task: &Value, request: &ManagementRequest) -> Result<()> {
    if request.value()["change"]["kind"] != "media-move" {
        return Ok(());
    }
    let status = task["status"].as_str();
    if matches!(status, Some("queued" | "cancelled" | "failed")) && task["execution"].is_null() {
        return Ok(());
    }
    let execution = MoveExecution::parse(task["execution"].clone(), request)?;
    if status != Some("running") && execution.unload_check.is_some() {
        return Err(CatalogError::Corrupt("搬带终态仍保留驱动器预检提名"));
    }
    if let Some(proof) = &execution.unload_rejection {
        return match status {
            Some("running") => Ok(()),
            Some("failed")
                if task["result"]["effects"] == "device_rejected"
                    && task["result"]["unload_device_rejected"] == json!(proof.command) =>
            {
                Ok(())
            }
            _ => Err(CatalogError::Corrupt("驱动器拒绝回执与原卸载命令不符")),
        };
    }
    match status {
        Some("cancelled") if task["result"]["cancelled"] == true && execution.cancel_requested => {
            Ok(())
        }
        Some("failed") if task["result"]["effects"] == "not_started" => {
            let unissued = execution.phase == MovePhase::Unloading
                && execution.plan.destination.kind == MoveLocationKind::Storage
                && execution.unload.is_some_and(|step| {
                    !step.settled && task["result"]["unload_not_issued"] == json!(step.command)
                });
            if !unissued && execution.phase != MovePhase::Prepared {
                return Err(CatalogError::Corrupt("未发令的搬带失败回执与机械阶段不符"));
            }
            Ok(())
        }
        Some("failed") if task["result"]["outcome"] == "unloaded_not_exported" => {
            if !matches!(
                (execution.phase, execution.command),
                (MovePhase::Unloading, None) | (MovePhase::Moving, Some(_))
            ) || !execution.plan.is_direct_drive_export()
                || !execution.unload_settled()
                || task["result"]["move_command"] != json!(execution.command)
            {
                return Err(CatalogError::Corrupt("旧直出结清回执与原卸载阶段不符"));
            }
            Ok(())
        }
        Some("running" | "succeeded") => {
            if (task["status"] == "succeeded") != (execution.phase == MovePhase::Confirmed) {
                return Err(CatalogError::Corrupt("搬带任务终态与机械阶段不符"));
            }
            Ok(())
        }
        _ => Err(CatalogError::Corrupt("搬带任务执行检查点无效")),
    }
}

fn require_request(
    serial: &str,
    route: ActiveLibraryRoute,
    request: &ManagementRequest,
) -> Result<()> {
    if request.value()["library"] != serial
        || request.namespace() != route.route.namespace
        || request.value()["change"]["kind"] != "media-move"
    {
        return Err(CatalogError::Invalid("搬带请求与库、命名空间或种类不符"));
    }
    Ok(())
}

fn unscoped_home_request(request: &ManagementRequest) -> bool {
    let change = &request.value()["change"];
    change["kind"] == "media-move"
        && change["destination"] == "homeslot"
        && change["pool"].is_null()
        && change["volume"].is_null()
        && change["revision"].is_null()
        && request.logical_library().is_none()
}
async fn original(tr: &Transaction, serial: &str, request: &ManagementRequest) -> Result<Value> {
    let task = read_task_at(
        tr,
        request.namespace(),
        serial,
        request.epoch(),
        request.operation(),
    )
    .await?
    .ok_or(CatalogError::Corrupt("搬带原任务不存在"))?;
    if task["fingerprint"] != request.fingerprint() {
        return Err(CatalogError::Corrupt("搬带原请求指纹不符"));
    }
    Ok(task)
}
/// A timed-out probe is never evidence that this MOVE ran or succeeded.
pub(in crate::managed_catalog) async fn matches_interrupted_move(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    prior: DeviceClaim,
    intent: crate::managed_catalog::ChangerMoveIntent,
    command: Uuid,
) -> Result<bool> {
    let Some(task) = pending_at(tr, ns, serial).await? else {
        return Ok(false);
    };
    matching_checkpoint(&task, prior, intent, command)
}

fn matching_checkpoint(
    task: &Value,
    prior: DeviceClaim,
    intent: crate::managed_catalog::ChangerMoveIntent,
    command: Uuid,
) -> Result<bool> {
    Ok(intent.command == Some(command) && moving_intent(task, prior)? == Some(intent))
}

// This hint is weaker than a MOVE intent. The original changer still
// polls the task, checks PR, and samples both endpoints before dispatch.
fn waiting_for_drive(task: &Value, round: u64) -> Result<Option<ManagementRequest>> {
    if task["request"]["change"]["kind"] != "media-move"
        || task["request"]["change"]["destination"] != "homeslot"
        || task["owner_epoch"] != round
        || task["status"] != "running"
    {
        return Ok(None);
    }
    let request = ManagementRequest::parse(task["request"].clone())?;
    let execution = MoveExecution::parse(task["execution"].clone(), &request)?;
    Ok(execution
        .drive_preflight(false)
        .is_some_and(|check| check.nominated.is_none())
        .then_some(request))
}

impl ManagedCatalog {
    /// Observe only the original home task. A change is a polling hint,
    /// never a substitute for fresh authority, unload and inventory checks.
    /// A completion before registration is detected by the read; a concurrent
    /// commit either conflicts or triggers the watch on the same task key.
    pub(crate) async fn subscribe_home_return(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: DeviceClaim,
        original: &ManagementRequest,
    ) -> Result<Option<impl std::future::Future<Output = bool> + Send + use<>>> {
        let tr = self.db.create_trx()?;
        tr.set_option(foundationdb::options::TransactionOption::Timeout(250))?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(request) = waiting_home_at(&tr, ns, serial, owner).await? else {
            return Ok(None);
        };
        if request.value() != original.value() {
            return Ok(None);
        }
        let key = identity_key(ns, serial, b'o', request.epoch(), request.operation());
        let wake = tr.watch(&key);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(Some(async move { wake.await.is_ok() }))
    }

    /// Read only the current gate and its one task, never the move queue.
    pub(crate) async fn changer_waits_for_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: DeviceClaim,
        budget: std::time::Duration,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        tr.set_option(foundationdb::options::TransactionOption::Timeout(
            budget.as_millis().clamp(1, 250) as i32,
        ))?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        Ok(waiting_home_at(&tr, ns, serial, owner).await?.is_some())
    }
}

async fn waiting_home_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: DeviceClaim,
) -> Result<Option<ManagementRequest>> {
    let Some(task) = pending_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    let Some(request) = waiting_for_drive(&task, owner.round)? else {
        return Ok(None);
    };
    if ready_changer_at(tr, ns, serial).await? != Some(owner)
        || shared_ie::drive_return_binding_at(tr, serial, &request)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    Ok(Some(request))
}

pub(in crate::managed_catalog) async fn pending_probe_intent(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    prior: DeviceClaim,
) -> Result<Option<crate::managed_catalog::ChangerMoveIntent>> {
    match pending_at(tr, ns, serial).await? {
        Some(task) => moving_intent(&task, prior),
        None => Ok(None),
    }
}

fn moving_intent(
    task: &Value,
    prior: DeviceClaim,
) -> Result<Option<crate::managed_catalog::ChangerMoveIntent>> {
    if task["request"]["change"]["kind"] != "media-move"
        || task["owner_epoch"] != prior.round
        || task["status"] != "running"
    {
        return Ok(None);
    }
    let request = ManagementRequest::parse(task["request"].clone())?;
    let execution = MoveExecution::parse(task["execution"].clone(), &request)?;
    Ok(
        ((execution.plan.source.kind != MoveLocationKind::Drive || execution.unload_settled())
            && execution.phase == MovePhase::Moving
            && execution.command.is_some()
            && execution.unissued_move.is_none()
            && !execution.cancel_requested
            && execution.error.is_none())
        .then_some(crate::managed_catalog::ChangerMoveIntent {
            operation: request.operation(),
            command: execution.command,
            source: execution.plan.source.address,
            destination: execution.plan.destination.address,
        }),
    )
}

pub(in crate::managed_catalog::control) async fn pending_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<Value>> {
    let Some(gate) = shared_ie::mechanical_gate_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if gate.version != 1 {
        return shared_ie::shared_gate_from(tr, ns, serial, gate).await;
    }
    task_for_mechanical_token(tr, ns, serial, gate.raw.as_ref())
        .await
        .map(Some)
}

pub(in crate::managed_catalog::control) async fn task_for_mechanical_token(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    raw: &[u8],
) -> Result<Value> {
    if raw.len() > 1024 {
        return Err(CatalogError::Corrupt("机械任务gate过大"));
    }
    let gate: Value =
        serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("机械任务gate JSON损坏"))?;
    if encode(&gate) != raw
        || !gate.as_object().is_some_and(|g| {
            g.len() == 4
                && ["version", "epoch", "operation", "fingerprint"]
                    .iter()
                    .all(|k| g.contains_key(*k))
        })
        || gate["version"] != 1
    {
        return Err(CatalogError::Corrupt("机械任务gate字段或编码无效"));
    }
    let epoch = gate["epoch"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or(CatalogError::Corrupt("机械任务gate代次无效"))?;
    let operation = gate["operation"]
        .as_str()
        .and_then(|s| {
            Uuid::parse_str(s)
                .ok()
                .filter(|id| !id.is_nil() && id.to_string() == s)
        })
        .ok_or(CatalogError::Corrupt("机械任务gate UUID无效"))?;
    let task = read_task_at(tr, ns, serial, epoch, operation)
        .await?
        .ok_or(CatalogError::Corrupt("机械任务gate缺少原任务"))?;
    if task["status"] != "running"
        || !matches!(
            task["request"]["change"]["kind"].as_str(),
            Some(
                "media-move"
                    | "media-assign"
                    | "media-import"
                    | "media-unassign"
                    | "media-validate"
                    | "media-online"
            )
        )
        || task["fingerprint"] != gate["fingerprint"]
    {
        return Err(CatalogError::Corrupt("机械任务gate与原执行检查点不符"));
    }
    if !matches!(
        task["request"]["change"]["kind"].as_str(),
        Some("media-move" | "media-assign")
    ) {
        tape_import::task_progress(tr, &task).await?;
    }
    Ok(task)
}
pub(super) async fn require_gate(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Value> {
    let task = pending_at(tr, ns, serial)
        .await?
        .ok_or(CatalogError::Corrupt("机械任务检查点缺少gate"))?;
    if task["fingerprint"] != request.fingerprint()
        || task["operation"] != request.operation().to_string()
        || task["epoch"] != request.epoch()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(task)
}
fn home_prefix(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = prefix(ns, b'H');
    append_component(&mut key, serial.as_bytes());
    key
}
fn home_key(ns: Uuid, serial: &str, barcode: &str) -> Vec<u8> {
    let mut key = home_prefix(ns, serial);
    append_component(&mut key, barcode.as_bytes());
    key
}

pub(super) fn clear_home_at(tr: &Transaction, ns: Uuid, serial: &str, barcode: &str) {
    tr.clear(&home_key(ns, serial, barcode));
}

pub(in crate::managed_catalog::control) async fn home_claims_in(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    slots: &[u16],
) -> Result<Vec<(u16, Vec<u8>)>> {
    if slots.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = home_prefix(ns, serial);
    let mut claims = onboard_homes::claims_in(tr, ns, serial, slots).await?;
    let mut after = None;
    loop {
        let page = read_page(tr, &prefix, after.as_deref(), 100, false).await?;
        for (key, raw) in page.items {
            if raw.len() > 1024 {
                return Err(CatalogError::Corrupt("搬带 home 记录过大"));
            }
            let value: Value = serde_json::from_slice(&raw)
                .map_err(|_| CatalogError::Corrupt("搬带 home 记录编码无效"))?;
            let address = value["address"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|_| value["version"] == 1)
                .ok_or(CatalogError::Corrupt("搬带 home 记录版本或地址无效"))?;
            if slots.contains(&address) {
                claims.push((address, decode_name(&key[prefix.len()..])?));
            }
        }
        after = page.next;
        if after.is_none() {
            return Ok(claims);
        }
    }
}

pub(in crate::managed_catalog::control) async fn home_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<Option<MovePlan>> {
    let Some(raw) = tr.get(&home_key(ns, serial, barcode), false).await? else {
        return Ok(None);
    };
    if raw.len() > 1024 {
        return Err(CatalogError::Corrupt("home记录过大"));
    }
    let home: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("home记录 JSON损坏"))?;
    if encode(&home) != raw.as_ref()
        || !home.as_object().is_some_and(|h| {
            h.len() == 4
                && ["version", "epoch", "operation", "address"]
                    .iter()
                    .all(|k| h.contains_key(*k))
        })
        || home["version"] != 1
    {
        return Err(CatalogError::Corrupt("home记录字段或编码无效"));
    }
    let epoch = home["epoch"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or(CatalogError::Corrupt("home来源代次无效"))?;
    let operation = home["operation"]
        .as_str()
        .and_then(|s| {
            Uuid::parse_str(s)
                .ok()
                .filter(|id| !id.is_nil() && id.to_string() == s)
        })
        .ok_or(CatalogError::Corrupt("home来源任务 UUID无效"))?;
    let task = read_task_at(tr, ns, serial, epoch, operation)
        .await?
        .ok_or(CatalogError::Corrupt("home缺少原任务证明"))?;
    let request = ManagementRequest::parse(task["request"].clone())
        .map_err(|_| CatalogError::Corrupt("home原请求损坏"))?;
    let execution = MoveExecution::parse(task["execution"].clone(), &request)?;
    if execution.plan.barcode != barcode
        || execution.plan.home_address.map(u64::from) != home["address"].as_u64()
        || !matches!(
            task["status"].as_str(),
            Some("running" | "succeeded" | "failed" | "cancelled")
        )
    {
        return Err(CatalogError::Corrupt("home与原条码、检查点或任务状态不符"));
    }
    Ok(Some(execution.plan))
}

struct MovePolicy {
    home_block: Option<(&'static str, &'static str)>,
    assignment: Option<TapeAssignment>,
    rejection: Option<(&'static str, CatalogError)>,
}

pub(super) fn home_hold(reason: &str) -> bool {
    matches!(
        reason,
        "home_conflict" | "home_unverified" | "tape_blacklisted"
    )
}

impl MovePolicy {
    fn unload_block(&self, phase: MovePhase) -> Option<(&'static str, &'static str)> {
        if phase == MovePhase::Unloading {
            return self.home_block;
        }
        let (reason, error) = self.rejection.as_ref()?;
        match error.domain() {
            CatalogError::Invalid(detail) if phase == MovePhase::Prepared => {
                Some((*reason, *detail))
            }
            _ => None,
        }
    }

    fn require_command(self, ns: Uuid, request: &ManagementRequest) -> Result<()> {
        let assignment = self.require_assignment(ns, request)?;
        if request.value()["change"]["destination"] == "ieslot"
            && assignment.is_some_and(|a| a.online)
        {
            return Err(CatalogError::Invalid("已分池磁带出库前须先离线"));
        }
        Ok(())
    }

    fn require_assignment(
        self,
        ns: Uuid,
        request: &ManagementRequest,
    ) -> Result<Option<TapeAssignment>> {
        let change = &request.value()["change"];
        if let Some((_, error)) = self.rejection {
            return Err(error);
        }
        match self.assignment {
            None if change["pool"].is_null() => Ok(None),
            Some(a)
                if a.namespace == ns
                    && change["pool"] == a.pool_id.to_string()
                    && change["volume"]
                        == a.volume_id
                            .map(|id| json!(id.to_string()))
                            .unwrap_or(Value::Null)
                    && change["revision"] == a.revision =>
            {
                Ok(Some(a))
            }
            _ => Err(CatalogError::Invalid(
                "磁带归属、卷或修订号已改变，保留原搬带请求核对",
            )),
        }
    }
}

async fn drive_home_rejection(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    plan: &MovePlan,
    assignment: Option<&TapeAssignment>,
    location: shared_ie::history::HomeLocation<'_>,
) -> Result<Option<(&'static str, CatalogError)>> {
    use shared_ie::history::checked_home_address;
    if assignment.is_some_and(|a| a.blacklisted) {
        return Ok(Some((
            "tape_blacklisted",
            CatalogError::Invalid("黑名单卷不能从驱动器发起归槽"),
        )));
    }
    match checked_home_address(
        tr,
        request.namespace(),
        serial,
        &plan.barcode,
        request.logical_library(),
        location,
        assignment,
    )
    .await
    {
        Ok(Some(home)) if home == plan.destination.address => Ok(None),
        Ok(None) => Ok(Some((
            "home_unverified",
            CatalogError::Invalid("归槽缺少原 home 预约证明"),
        ))),
        Ok(Some(_)) | Err(CatalogError::HomeConflict) => Ok(Some((
            "home_conflict",
            CatalogError::Invalid("归槽原 home 与当前记录冲突"),
        ))),
        Err(error) => Err(error),
    }
}

async fn move_policy_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    plan: Option<&MovePlan>,
) -> Result<MovePolicy> {
    let change = &request.value()["change"];
    let barcode = change["barcode"].as_str().expect("validated barcode");
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    use shared_ie::history::HomeLocation;
    // Gate acquisition, command guards and arrival use the same original
    // identity and home, including disputes opened under another label.
    let mut identity = None;
    let home = if change["destination"] == "homeslot"
        && let Some(binding) = shared_ie::drive_return_binding_at(tr, serial, request).await?
    {
        // A simultaneous identity dispute cannot mask a missing reservation
        // when granting or consuming an unload confirmation.
        identity = binding.identity_rejection(tr).await?;
        drive_home_rejection(
            tr,
            serial,
            request,
            binding.plan(),
            assignment.as_ref(),
            HomeLocation::Drive {
                map: &binding.plan().map,
                expected: Some(binding.plan().destination.address),
            },
        )
        .await?
    } else if let Some(plan) = plan.filter(|p| {
        p.source.kind == MoveLocationKind::Drive && p.destination.kind == MoveLocationKind::Storage
    }) {
        drive_home_rejection(
            tr,
            serial,
            request,
            plan,
            assignment.as_ref(),
            HomeLocation::DriveSource {
                map: &plan.map,
                address: plan.destination.address,
            },
        )
        .await?
    } else {
        None
    };
    let home_block = home
        .as_ref()
        .and_then(|(reason, error)| match error.domain() {
            CatalogError::Invalid(detail) => Some((*reason, *detail)),
            _ => None,
        });
    Ok(MovePolicy {
        home_block,
        assignment,
        rejection: identity.or(home),
    })
}

async fn assignment_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Option<TapeAssignment>> {
    move_policy_at(tr, serial, request, None)
        .await?
        .require_assignment(ns, request)
}

async fn require_command_assignment_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    plan: Option<&MovePlan>,
) -> Result<()> {
    move_policy_at(tr, serial, request, plan)
        .await?
        .require_command(ns, request)?;
    // A drive-source export must first be allowed to run the writer's
    // checkpoint. A storage-source export has no such opportunity.
    if plan.is_some_and(|p| {
        p.source.kind == MoveLocationKind::Storage
            && p.destination.kind == MoveLocationKind::ImportExport
    }) && let Some(volume) = drive::volume_for(request)
    {
        unload::require_export_at(tr, ns, serial, volume).await?;
    }
    Ok(())
}

pub(super) async fn require_tape_policy_change_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    barcode: &str,
) -> Result<()> {
    shared_ie::require_unreserved_barcode_at(tr, serial, barcode).await?;
    if pending_at(tr, ns, serial).await?.is_some_and(|task| {
        let change = &task["request"]["change"];
        change["barcode"] == barcode
            && (matches!(
                change["kind"].as_str(),
                Some("shared-ie-export" | "shared-ie-intake")
            ) || change["kind"] == "media-move" && task["execution"]["phase"] != "prepared")
    }) {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

// Destination identity alone cannot attest an empty drive. Check the
// original descriptor in this same inventory before publishing any writes.
fn require_empty_drive_source(source: &MoveLocation, inventory: &Value) -> Result<()> {
    if source.kind != MoveLocationKind::Drive {
        return Ok(());
    }
    let unavailable = inventory["unavailable_drives"]
        .as_array()
        .is_some_and(|list| list.iter().any(|address| *address == source.address));
    let empty = inventory["drives"].as_array().is_some_and(|drives| {
        drives.iter().any(|drive| {
            drive["address"] == source.address
                && drive["serial"].as_str() == source.drive_serial.as_deref()
                && drive["barcode"].is_null()
        })
    });
    if unavailable || !empty {
        return Err(CatalogError::Invalid("归槽库存无法确认原驱动器为空"));
    }
    Ok(())
}

async fn require_move_scope(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    plan: &MovePlan,
) -> Result<()> {
    let physical_home = unscoped_home_request(request);
    if physical_home
        && let Some(home) = onboard_homes::home_at(tr, ns, serial, &plan.barcode).await?
        && !home.matches_plan(plan)
    {
        return Err(CatalogError::Invalid(
            "归槽计划与纳管时指派的原驱动器或槽位不符",
        ));
    }
    if physical_home && logical_libraries::logical_business_enabled_at(tr, serial).await? {
        let source = plan
            .source
            .drive_serial
            .as_deref()
            .ok_or(CatalogError::Invalid(
                "物理库归槽只适用于未划分的有带驱动器",
            ))?;
        if plan.destination.kind != MoveLocationKind::Storage {
            return Err(CatalogError::Invalid("物理库归槽必须指向可信存储槽"));
        }
        drive::require_unassigned_loaded(tr, ns, serial, source).await?;
        return logical_libraries::recheck_unclaimed_drive_return_at(tr, ns, serial, request, plan)
            .await;
    }
    logical_libraries::recheck_mechanical_locations(
        tr,
        ns,
        serial,
        request,
        &[&plan.source, &plan.destination],
        plan.home_address,
    )
    .await
}

// This write conflicts with both nomination and consumption of a grant.
// Keep the gate until its owner has observed the original mount and empty home.
pub(super) async fn request_prepared_drive_cancel(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    plan: &MovePlan,
) -> Result<()> {
    let mut task = require_gate(tr, request.namespace(), serial, request).await?;
    let mut execution = MoveExecution::parse(task["execution"].clone(), request)?;
    if execution.phase == MovePhase::Prepared && !execution.stopping_preflight() {
        if execution.plan != *plan {
            return Err(CatalogError::Corrupt("归槽取消与原计划不符"));
        }
        execution.stop_preflight(None);
        save(tr, request, &mut task, &execution).await?;
    }
    Ok(())
}

async fn fail_unissued_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    task: &mut Value,
    detail: &str,
    unload: Option<Uuid>,
) -> Result<()> {
    if !task["execution"]["unload_check"].is_null() {
        return Err(CatalogError::PoolBusy);
    }
    task["result"] = json!({"error":detail,"effects":"not_started"});
    if task["execution"]["preflight_rejection"].is_string()
        && let Some(reason) = task["execution"]["error"].as_str()
    {
        task["result"]["reason"] = json!(reason);
    }
    if let Some(command) = unload {
        task["result"]["unload_not_issued"] = json!(command);
    }
    finish_failed_move_at(tr, serial, request, task).await
}

async fn finish_failed_move_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    task: &mut Value,
) -> Result<()> {
    task["status"] = json!("failed");
    task["completed_at_millis"] =
        json!(now().max(task["created_at_millis"].as_u64().expect("time")));
    write_task(tr, request, task).await?;
    tr.clear(&identity_key(
        request.namespace(),
        serial,
        b'q',
        request.epoch(),
        request.operation(),
    ));
    tr.clear(&native_device::library_gate(request.namespace(), serial));
    Ok(())
}

async fn save(
    tr: &Transaction,
    request: &ManagementRequest,
    task: &mut Value,
    execution: &MoveExecution,
) -> Result<()> {
    task["execution"] = execution.value();
    write_task(tr, request, task).await
}
pub(in crate::managed_catalog) async fn require_readable_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<()> {
    require_readable_in(tr, ns, serial, false, false).await
}

pub(in crate::managed_catalog) async fn require_drive_readable_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<()> {
    require_readable_in(
        tr,
        ns,
        serial,
        routing::drive_mode_at(tr, serial).await?,
        false,
    )
    .await
}

// A successor must fence the old changer before it can settle a shared gate.
// This exception does not grant admission to any new media work.
pub(in crate::managed_catalog) async fn require_changer_recovery_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<()> {
    require_readable_in(
        tr,
        ns,
        serial,
        routing::drive_mode_at(tr, serial).await?,
        true,
    )
    .await
}

async fn require_readable_in(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive_scope: bool,
    recovering: bool,
) -> Result<()> {
    // Same read version and conflict ranges. Inspect errors in admission order.
    let (media, layout, explicit, automatic) = tokio::join!(
        reclaim::require_media_idle_at(tr, ns, serial),
        reclaim::require_layout_idle_at(tr, ns, serial),
        pending_at(tr, ns, serial),
        super::automatic_media::pending_at(tr, ns, serial),
    );
    media?;
    layout?;
    if explicit?.is_some_and(|task| {
        if drive_scope
            && recovering
            && matches!(
                task["request"]["change"]["kind"].as_str(),
                Some("shared-ie-export" | "shared-ie-intake" | "shared-ie-door")
            )
        {
            return false;
        }
        !drive_scope
            || !matches!(
                task["request"]["change"]["kind"].as_str(),
                Some(
                    "media-move"
                        | "media-import"
                        | "media-assign"
                        | "media-validate"
                        | "media-online"
                        | "media-unassign"
                )
            )
    }) || automatic?.is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum MoveAuthority {
    Library(u64),
    Changer(DeviceClaim),
}

impl MoveAuthority {
    fn preserve_legacy_error(self, error: CatalogError) -> CatalogError {
        match self {
            Self::Library(_) => error,
            Self::Changer(_) => notifications::atomic_error(error),
        }
    }

    fn round(self) -> u64 {
        match self {
            Self::Library(round) => round,
            Self::Changer(claim) => claim.round,
        }
    }

    async fn require(
        self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Uuid> {
        match self {
            Self::Library(round) => {
                routing::require_runtime_active_owner(tr, serial, route, round).await
            }
            Self::Changer(claim) => {
                let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
                rescan::require_changer_inflight_at(tr, ns, serial, claim).await?;
                Ok(ns)
            }
        }
    }
}

pub(crate) struct ChangerMove {
    pub(crate) recall_mount: Option<crate::managed_catalog::RecallMount>,
    pub(crate) waiting_for_home: bool,
    // A successor must sample the endpoints while adopting a plan.
    adopting: bool,
    pub(crate) request: ManagementRequest,
    pub(crate) drive_return: Option<shared_ie::DriveReturnBinding>,
    pub(crate) execution: Option<MoveExecution>,
    pub(crate) home: Option<MovePlan>,
    pub(crate) onboard_home: Option<OnboardHome>,
    pub(crate) resources: Option<crate::logical_library::LogicalLibraryResources>,
    pub(crate) shared_ie_addresses: Vec<u16>,
}

/// Original drive-to-slot plan that needs a current PR and FDB check
/// before deciding whether a physical observation can be useful.
pub(crate) struct DrivePreflight<'a> {
    pub(crate) plan: &'a MovePlan,
    pub(crate) nominated: Option<Uuid>,
}

impl ChangerMove {
    pub(crate) fn drive_preflight(&self) -> Option<DrivePreflight<'_>> {
        if self.drive_return.is_some() {
            return None; // shared I/E has its own authorization and samples
        }
        self.execution.as_ref()?.drive_preflight(self.adopting)
    }
}

impl MoveExecution {
    fn drive_preflight(&self, adopting: bool) -> Option<DrivePreflight<'_>> {
        let nominated = self.unload_check_command();
        let eligible = if nominated.is_some() {
            self.phase == MovePhase::Prepared
        } else {
            !adopting
                && self.plan.source.kind == MoveLocationKind::Drive
                && self.plan.destination.kind == MoveLocationKind::Storage
                && matches!(self.phase, MovePhase::Prepared | MovePhase::Unloading)
                && !self.unload_settled()
                && !self.stopping_preflight()
                && self.error.is_none()
                && self.unload_rejection.is_none()
        };
        eligible.then_some(DrivePreflight {
            plan: &self.plan,
            nominated,
        })
    }
}

#[derive(Clone, Copy)]
enum MoveObservation<'a> {
    Library {
        round: u64,
        captured_at: &'a str,
    },
    Changer {
        claim: DeviceClaim,
        value: &'a Value,
        placements: Option<&'a std::collections::BTreeMap<u16, [u8; 24]>>,
        arrival: Option<Uuid>,
    },
}

pub(in crate::managed_catalog) async fn queued_move_identity(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<(u64, Uuid)>> {
    Ok(rescan::queued_changer_task_at(tr, ns, serial, "media-move")
        .await?
        .map(|(request, _)| (request.epoch(), request.operation())))
}

pub(in crate::managed_catalog) async fn move_still_queued(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
) -> Result<bool> {
    Ok(tr
        .get(&identity_key(ns, serial, b'q', epoch, operation), false)
        .await?
        .is_some())
}

impl ManagedCatalog {
    pub(crate) async fn admit_changer_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
    ) -> Result<Value> {
        require_request(serial, route, request)?;
        let barcode = request.value()["change"]["barcode"]
            .as_str()
            .expect("barcode");
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        require_ordinary_task(
                            &tr,
                            ns,
                            serial,
                            request.epoch(),
                            request.operation(),
                        )
                        .await?;
                        if let Some(task) =
                            read_task_at(&tr, ns, serial, request.epoch(), request.operation())
                                .await?
                        {
                            if task["fingerprint"] != request.fingerprint() {
                                return Err(CatalogError::Invalid("管理请求身份已由不同参数使用"));
                            }
                            return Ok(task);
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        if ready_changer_at(&tr, ns, serial).await?.is_none() {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if request.epoch() != window(&tr, ns).await?.accepting {
                            return Err(CatalogError::Invalid("管理请求代次已关闭"));
                        }
                        selected_pool::require_tape_available(&tr, ns, serial, barcode).await?;
                        require_command_assignment_at(&tr, ns, serial, request, None).await?;
                        if unscoped_home_request(request)
                            && logical_libraries::logical_business_enabled_at(&tr, serial).await?
                        {
                            let drive = library_observations::current_loaded_drive_at(
                                &tr, ns, serial, barcode,
                            )
                            .await?
                            .ok_or(CatalogError::Invalid("当前库存没有确认磁带位于驱动器"))?;
                            drive::require_unassigned_loaded(&tr, ns, serial, &drive).await?;
                            if logical_libraries::drive_library_at(&tr, ns, serial, &drive)
                                .await?
                                .is_some()
                            {
                                return Err(CatalogError::Invalid("驱动器已划分，须指定逻辑带库"));
                            }
                        } else {
                            logical_libraries::require_business_scope_at(
                                &tr,
                                ns,
                                serial,
                                request.logical_library(),
                            )
                            .await?;
                            logical_libraries::mechanical_resources_at(&tr, ns, serial, request)
                                .await?;
                        }
                        enqueue_at(&tr, serial, request).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn next_changer_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<Option<ChangerMove>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        if let Some(task) = pending_at(&tr, ns, serial).await? {
            if task["request"]["change"]["kind"] != "media-move" {
                return Ok(None);
            }
            rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
            let request = ManagementRequest::parse(task["request"].clone())?;
            let execution = MoveExecution::parse(task["execution"].clone(), &request)?;
            let drive_return = shared_ie::drive_return_binding_at(&tr, serial, &request).await?;
            let onboard_home = if unscoped_home_request(&request) {
                onboard_homes::home_at(&tr, ns, serial, &execution.plan.barcode).await?
            } else {
                None
            };
            let recall_mount = if execution.unload_settled() {
                drive::settled_owner_at(&tr, ns, serial, &execution)
                    .await?
                    .recall_mount
            } else {
                None
            };
            return Ok(Some(ChangerMove {
                recall_mount,
                // The issuing drive must reauthorize and nominate the original
                // command again. A successor must first adopt the held intent.
                adopting: task["owner_epoch"] != claim.round,
                waiting_for_home: task["owner_epoch"] == claim.round
                    && execution.waiting_for_home(),
                request,
                drive_return,
                execution: Some(execution),
                home: None,
                onboard_home,
                resources: None,
                shared_ie_addresses: Vec::new(),
            }));
        }
        if exclusion::current_at(&tr, ns, serial).await?.is_some()
            || pending(&tr, ns, serial).await?.is_some()
        {
            return Ok(None);
        }
        let Some((request, _)) =
            rescan::queued_changer_task_at(&tr, ns, serial, "media-move").await?
        else {
            return Ok(None);
        };
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        let barcode = request.value()["change"]["barcode"]
            .as_str()
            .expect("barcode");
        let home = home_at(&tr, ns, serial, barcode).await?;
        let onboard_home = if unscoped_home_request(&request) {
            onboard_homes::home_at(&tr, ns, serial, barcode).await?
        } else {
            None
        };
        let resources = if unscoped_home_request(&request) {
            // First planning still captures fresh inventory. The preparation
            // transaction rechecks the exact drive and home resource claims.
            None
        } else {
            logical_libraries::mechanical_resources_at(&tr, ns, serial, &request).await?
        };
        let shared_ie_addresses = shared_ie::configured_ie_at(&tr, serial).await?;
        let drive_return = shared_ie::drive_return_binding_at(&tr, serial, &request).await?;
        Ok(Some(ChangerMove {
            recall_mount: None,
            waiting_for_home: false,
            adopting: false,
            request,
            drive_return,
            execution: None,
            home,
            onboard_home,
            resources,
            shared_ie_addresses,
        }))
    }

    pub(crate) async fn prepare_changer_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        plan: &MovePlan,
    ) -> Result<Value> {
        self.prepare_move(serial, route, MoveAuthority::Changer(claim), request, plan)
            .await
    }

    /// Retire only an unsent MOVE, preserving the completed drive unload and gate.
    pub(crate) async fn record_unissued_drive_return(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        refusal: (Option<Uuid>, &'static str),
        generation: crate::scsi::transport::DriveMountGeneration,
    ) -> Result<()> {
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = MoveAuthority::Changer(claim)
                            .require(&tr, serial, route)
                            .await?;
                        let mut task = require_gate(&tr, ns, serial, request).await?;
                        if task["owner_epoch"] != claim.round {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        let binding = shared_ie::drive_return_binding_at(&tr, serial, request)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        if binding.plan() != &execution.plan
                            || execution.unloaded_generation() != Some(generation)
                            || !generation.after_unload(binding.generation())
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        drive::settled_owner_at(&tr, ns, serial, &execution).await?;
                        let (command, reason) = refusal;
                        if let Some(command) = command {
                            if execution.unissued_move == Some(command) {
                                return Ok(());
                            }
                            if execution.phase != MovePhase::Moving
                                || execution.command != Some(command)
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                            execution.phase = MovePhase::Unloading;
                            execution.unissued_move = execution.command.take();
                        } else if execution.phase != MovePhase::Unloading {
                            return Err(CatalogError::OwnerFenced);
                        } else if execution.error.as_deref() == Some(reason) {
                            return Ok(());
                        }
                        execution.error = Some(reason.into());
                        save(&tr, request, &mut task, &execution).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn stage_changer_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        command: Uuid,
    ) -> Result<bool> {
        self.stage_move(
            serial,
            route,
            MoveAuthority::Changer(claim),
            request,
            MovePhase::Moving,
            Some(command),
        )
        .await
        .map(|(_, started)| started)
    }

    pub(crate) async fn require_changer_move_command(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        command: Uuid,
    ) -> Result<()> {
        require_request(serial, route, request)?;
        let tr = self.db.create_trx()?;
        let ns = MoveAuthority::Changer(claim)
            .require(&tr, serial, route)
            .await?;
        let task = original(&tr, serial, request).await?;
        require_gate(&tr, ns, serial, request).await?;
        if task["status"] != "running" || task["owner_epoch"] != claim.round {
            return Err(CatalogError::OwnerFenced);
        }
        let execution = MoveExecution::parse(task["execution"].clone(), request)?;
        execution.plan.require_allowed_command()?;
        if execution.phase != MovePhase::Moving || execution.command != Some(command) {
            return Err(CatalogError::OwnerFenced);
        }
        require_command_assignment_at(&tr, ns, serial, request, Some(&execution.plan)).await?;
        require_move_scope(&tr, ns, serial, request, &execution.plan).await?;
        if execution.plan.source.kind == MoveLocationKind::Drive {
            drive::require_unloaded_at(&tr, ns, serial, &execution).await?;
        }
        Ok(())
    }

    pub(crate) async fn note_changer_move_failure(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        prepared: bool,
        detail: &str,
    ) -> Result<Value> {
        let authority = MoveAuthority::Changer(claim);
        if prepared {
            self.defer_move(serial, route, authority, request, detail)
                .await
        } else {
            self.fail_unprepared_move(serial, route, authority, request, detail)
                .await
        }
    }

    pub(crate) async fn finish_prepared_drive_cancel(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        observed: &MovePlan,
        mount_ended: bool,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = MoveAuthority::Changer(claim)
                            .require(&tr, serial, route)
                            .await?;
                        let task = original(&tr, serial, request).await?;
                        if task["status"] == "cancelled"
                            || (task["status"] == "failed"
                                && task["execution"]["cancel_requested"] == true)
                        {
                            return Ok(());
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        let execution = MoveExecution::parse(task["execution"].clone(), request)?;
                        if task["owner_epoch"] != claim.round
                            || !execution.cancel_requested
                            || execution.plan != *observed
                            || shared_ie::drive_return_binding_at(&tr, serial, request)
                                .await?
                                .is_none_or(|binding| binding.plan() != observed)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if execution.unload_check.is_some() {
                            return Ok(());
                        }
                        if mount_ended {
                            let mut task = task;
                            return fail_unissued_at(
                                &tr,
                                serial,
                                request,
                                &mut task,
                                "取消核对时原驱动器装载已结束",
                                None,
                            )
                            .await;
                        }
                        cancel_queued_at(&tr, serial, claim.round, request, task).await?;
                        tr.clear(&native_device::library_gate(ns, serial));
                        Ok(())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn reject_bound_drive_before_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<bool> {
        self.reject_prepared_without_effects(serial, route, claim, request, Some(detail))
            .await
    }

    pub(crate) async fn reject_obsolete_prepared_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
    ) -> Result<bool> {
        self.reject_prepared_without_effects(serial, route, claim, request, None)
            .await
    }

    async fn reject_prepared_without_effects(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        bound_drive_detail: Option<&str>,
    ) -> Result<bool> {
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = MoveAuthority::Changer(claim)
                            .require(&tr, serial, route)
                            .await?;
                        let mut task = original(&tr, serial, request).await?;
                        if task["status"] == "failed" && task["result"]["effects"] == "not_started"
                        {
                            return Ok(true);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != claim.round {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        if execution.phase != MovePhase::Prepared || execution.cancel_requested {
                            return Ok(false);
                        }
                        if let Some(detail) = &execution.preflight_rejection {
                            if execution.unload_check.is_none() {
                                fail_unissued_at(&tr, serial, request, &mut task, detail, None)
                                    .await?;
                            }
                            return Ok(true);
                        }
                        let detail = if let Some(detail) = bound_drive_detail {
                            if execution.unload.is_some()
                                || shared_ie::drive_return_binding_at(&tr, serial, request)
                                    .await?
                                    .is_none()
                            {
                                return Ok(false);
                            }
                            detail
                        } else {
                            let eligibility = match execution.plan.require_allowed_command() {
                                Ok(()) => {
                                    require_command_assignment_at(
                                        &tr,
                                        ns,
                                        serial,
                                        request,
                                        Some(&execution.plan),
                                    )
                                    .await
                                }
                                denied => denied,
                            };
                            match eligibility {
                                Ok(()) => return Ok(false),
                                Err(CatalogError::Invalid(detail)) => detail,
                                Err(error) => return Err(error),
                            }
                        };
                        // Pin the decision in the same transaction as the stop.
                        // A later identity review must not alter it during exit.
                        let rejection = move_policy_at(&tr, serial, request, Some(&execution.plan))
                            .await?
                            .rejection;
                        if execution.unload_check.is_some() || rejection.is_some() {
                            execution.stop_preflight(Some(detail));
                            execution.error = rejection.map(|(reason, _)| reason.to_owned());
                            task["execution"] = execution.value();
                        }
                        if execution.unload_check.is_some() {
                            write_task(&tr, request, &task).await?;
                        } else {
                            fail_unissued_at(&tr, serial, request, &mut task, detail, None).await?;
                        }
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn complete_changer_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        value: &Value,
        evidence: (
            Option<&std::collections::BTreeMap<u16, [u8; 24]>>,
            Option<Uuid>,
        ),
    ) -> Result<Value> {
        let (placements, arrival) = evidence;
        self.complete_move(
            serial,
            route,
            request,
            MoveObservation::Changer {
                claim,
                value,
                placements,
                arrival,
            },
        )
        .await
    }

    /// Device readers and automatic loaders must yield to the original
    /// mechanical checkpoint. Metadata/task inspection remains available.
    pub async fn require_active_library_readable(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        require_readable_at(&tr, ns, serial).await
    }
    /// Strict persistent recovery priority. A gate never grants execution rights.
    pub async fn active_library_mechanical_task(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        let task = pending_at(&tr, ns, serial).await?;
        if task
            .as_ref()
            .is_some_and(|t| t["owner_epoch"].as_u64().is_none_or(|e| e > owner))
        {
            return Err(CatalogError::Corrupt("机械任务轮次超过当前owner"));
        }
        Ok(task)
    }
    pub async fn active_tape_home_plan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        barcode: &str,
    ) -> Result<Option<MovePlan>> {
        validate_barcode(barcode)?;
        let tr = self.db.create_trx()?;
        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        home_at(&tr, ns, serial, barcode).await
    }
    /// The original plan and shared exclusion must be acknowledged before UNLOAD
    /// or MOVE. Retry never changes a previously prepared destination or map.
    pub async fn prepare_media_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        plan: &MovePlan,
    ) -> Result<Value> {
        self.prepare_move(serial, route, MoveAuthority::Library(owner), request, plan)
            .await
    }

    async fn prepare_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: MoveAuthority,
        request: &ManagementRequest,
        plan: &MovePlan,
    ) -> Result<Value> {
        let owner = authority.round();
        require_request(serial, route, request)?;
        plan.matches(request)?;
        self.db.run(|tr, _| async move {
            let outcome: Result<Value> = async {
                let ns = authority.require(&tr, serial, route).await?;
                let mut task = original(&tr, serial, request).await?;
                if !matches!(task["status"].as_str(), Some("queued" | "running")) { return Ok(task); }
                if task["status"] == "running" {
                    let current = require_gate(&tr, ns, serial, request).await?;
                    let mut execution = MoveExecution::parse(current["execution"].clone(), request)?;
                    if execution.plan != *plan { return Err(CatalogError::Corrupt("禁止替换已准备的原搬带计划")); }
                    if task["owner_epoch"].as_u64().is_none_or(|old| old > owner) { return Err(CatalogError::Corrupt("搬带原owner轮次无效")); }
                    // Adopt recovery even if an assignment changed. Every command
                    // stage and final receipt still check the pinned assignment;
                    // the new owner can then persist the unresolved diagnostic.
                    if task["owner_epoch"] != owner {
                        task["owner_epoch"] = json!(owner);
                        if matches!(authority, MoveAuthority::Changer(_)) {
                            execution.interrupt_unissued_unload();
                        }
                        save(&tr, request, &mut task, &execution).await?;
                    }
                    return Ok(task);
                }
                if matches!(authority, MoveAuthority::Changer(_))
                    && exclusion::current_at(&tr, ns, serial).await?.is_some()
                {
                    return Err(CatalogError::PoolBusy);
                }
                plan.require_allowed_command()?;
                require_command_assignment_at(&tr, ns, serial, request,Some(plan)).await?;
                require_move_scope(&tr, ns, serial, request, plan).await?;
                logical_libraries::require_plan_capacity(&tr, serial, request, &[&plan.source, &plan.destination], plan.home_address).await?;
                native_device::require_library_available(&tr, ns, serial).await?;
                if matches!(authority, MoveAuthority::Changer(_)) {
                    drive::require_prepare_at(&tr, ns, serial, request, plan, Some(route)).await?;
                }
                let home = home_at(&tr, ns, serial, &plan.barcode).await?;
                if let Some(home) = home {
                    if home.map != plan.map || home.home_address != plan.home_address { return Err(CatalogError::Invalid("原home与当前计划map或地址不符")); }
                } else if let Some(address) = plan.home_address {
                    if plan.source.kind == MoveLocationKind::ImportExport
                        || (plan.source.kind == MoveLocationKind::Storage && address != plan.source.address) {
                        return Err(CatalogError::Invalid("不能从没有home证明的I/E介质学习home"));
                    }
                    tr.set(&home_key(ns, serial, &plan.barcode), &encode(&json!({"version":1,"epoch":request.epoch(),"operation":request.operation().to_string(),"address":address})));
                }
                task["status"] = json!("running");
                task["owner_epoch"] = json!(owner);
                save(&tr, request, &mut task, &MoveExecution { version:1, plan:plan.clone(), phase:MovePhase::Prepared, error:None, command:None, unissued_move:None, unload:None, unload_rejection:None, unload_check:None, cancel_requested:false, preflight_rejection:None }).await?;
                tr.set(&native_device::library_gate(ns, serial), &encode(&json!({"version":1,"epoch":request.epoch(),"operation":request.operation().to_string(),"fingerprint":request.fingerprint()})));
                Ok(task)
            }.await;
            requests::retry_result(outcome.map_err(|error| authority.preserve_legacy_error(error)))
        })
        .await?
    }
    /// Persist the next exact command's intent before sending it to hardware.
    pub async fn stage_media_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        next: MovePhase,
    ) -> Result<Value> {
        self.stage_move(
            serial,
            route,
            MoveAuthority::Library(owner),
            request,
            next,
            None,
        )
        .await
        .map(|(task, _)| task)
    }

    async fn stage_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: MoveAuthority,
        request: &ManagementRequest,
        next: MovePhase,
        command: Option<Uuid>,
    ) -> Result<(Value, bool)> {
        let owner = authority.round();
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = authority.require(&tr, serial, route).await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok((task, false));
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        require_command_assignment_at(
                            &tr,
                            ns,
                            serial,
                            request,
                            Some(&execution.plan),
                        )
                        .await?;
                        execution.plan.require_allowed_command()?;
                        require_move_scope(&tr, ns, serial, request, &execution.plan).await?;
                        let valid = next == execution.phase
                            || matches!(
                                (execution.phase, next),
                                (
                                    MovePhase::Prepared,
                                    MovePhase::Unloading | MovePhase::Moving
                                ) | (MovePhase::Unloading, MovePhase::Moving)
                            );
                        if !valid
                            || next == MovePhase::Confirmed
                            || (execution.phase == MovePhase::Prepared
                                && next == MovePhase::Moving
                                && execution.plan.source.kind == MoveLocationKind::Drive)
                            || (next == MovePhase::Unloading
                                && execution.plan.source.kind != MoveLocationKind::Drive)
                        {
                            return Err(CatalogError::Invalid("搬带阶段不能回退或跳过机械检查点"));
                        }
                        if matches!(authority, MoveAuthority::Changer(_))
                            && execution.plan.source.kind == MoveLocationKind::Drive
                        {
                            drive::require_unloaded_at(&tr, ns, serial, &execution).await?;
                        }
                        let fresh_command = next != execution.phase;
                        if matches!(authority, MoveAuthority::Changer(_)) && !fresh_command {
                            // A prior attempt may have submitted the same command.
                            return Ok((task, execution.command == command));
                        }
                        logical_libraries::note_mechanical_observation_stale(&tr, ns, serial);
                        execution.phase = next;
                        execution.error = None;
                        execution.unissued_move = None;
                        execution.command = command;
                        save(&tr, request, &mut task, &execution).await?;
                        Ok((task, fresh_command))
                    }
                    .await
                    .map_err(|error| authority.preserve_legacy_error(error)),
                )
            })
            .await?
    }
    /// A mechanical error can be an unknown result. Keep the gate and plan;
    /// expose the original diagnostic instead of reporting a safe cancellation.
    pub async fn defer_media_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        self.defer_move(
            serial,
            route,
            MoveAuthority::Library(owner),
            request,
            detail,
        )
        .await
    }

    async fn defer_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: MoveAuthority,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        let owner = authority.round();
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("搬带诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = authority.require(&tr, serial, route).await?;
                        let mut task = original(&tr, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        // A generic placement diagnostic must not overwrite a
                        // dispatch refusal or an unissued-command checkpoint.
                        if execution.stopping_preflight()
                            || execution.unload_rejection.is_some()
                            || execution.unload.is_some_and(|step| step.unissued)
                            || execution.unissued_move.is_some()
                            || (execution.phase == MovePhase::Unloading
                                && execution.unload_settled()
                                && matches!(
                                    execution.error.as_deref(),
                                    Some("identity_unverified" | "authorization_revoked")
                                ))
                            || execution.error.as_deref() == Some(detail)
                        {
                            return Ok(task);
                        }
                        execution.error = Some(detail.into());
                        save(&tr, request, &mut task, &execution).await?;
                        Ok(task)
                    }
                    .await
                    .map_err(|error| authority.preserve_legacy_error(error)),
                )
            })
            .await?
    }
    pub async fn fail_unprepared_media_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        self.fail_unprepared_move(
            serial,
            route,
            MoveAuthority::Library(owner),
            request,
            detail,
        )
        .await
    }

    async fn fail_unprepared_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: MoveAuthority,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        let owner = authority.round();
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("搬带准备诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = authority.require(&tr, serial, route).await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok(task);
                        }
                        if task["status"] != "queued" || !task["execution"].is_null() {
                            return Err(CatalogError::Invalid(
                                "已准备机械计划不能作为未执行失败清理",
                            ));
                        }
                        if pending_at(&tr, ns, serial).await?.is_some_and(|t| {
                            t["operation"] == request.operation().to_string()
                                && t["epoch"] == request.epoch()
                        }) {
                            return Err(CatalogError::Corrupt("未准备任务意外持有机械gate"));
                        }
                        task["status"] = json!("failed");
                        task["owner_epoch"] = json!(owner);
                        task["completed_at_millis"] =
                            json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                        if let Some(expired) = expired_drive_result(&tr, serial, request).await? {
                            task["result"] = expired;
                        } else {
                            task["result"] = json!({"error":detail,"effects":"not_started"});
                            if let Some((reason, _)) =
                                move_policy_at(&tr, serial, request, None).await?.rejection
                            {
                                task["result"]["reason"] = json!(reason);
                            }
                        }
                        write_task(&tr, request, &task).await?;
                        tr.clear(&identity_key(
                            ns,
                            serial,
                            b'q',
                            request.epoch(),
                            request.operation(),
                        ));
                        Ok(task)
                    }
                    .await
                    .map_err(|error| authority.preserve_legacy_error(error)),
                )
            })
            .await?
    }
    pub async fn complete_media_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        captured_at: &str,
    ) -> Result<Value> {
        self.complete_move(
            serial,
            route,
            request,
            MoveObservation::Library {
                round: owner,
                captured_at,
            },
        )
        .await
    }

    async fn complete_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
        sample: MoveObservation<'_>,
    ) -> Result<Value> {
        let authority = match sample {
            MoveObservation::Library { round, .. } => MoveAuthority::Library(round),
            MoveObservation::Changer { claim, .. } => MoveAuthority::Changer(claim),
        };
        let owner = authority.round();
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = authority.require(&tr, serial, route).await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok(task);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        move_policy_at(&tr,serial,request,Some(&execution.plan)).await?.require_assignment(ns,request)?;
                        if execution.plan.is_direct_drive_export() {
                            return Err(CatalogError::Invalid("旧版直出缺少原交接的连续性证明"));
                        }
                        if matches!(authority, MoveAuthority::Changer(_)) {
                            require_move_scope(&tr, ns, serial, request, &execution.plan).await?;
                        }
                        let (mut result, inventory) = match sample {
                            MoveObservation::Library { captured_at, .. } => {
                                let result = library_observations::rescan_result_at(
                                    &tr,
                                    ns,
                                    serial,
                                    owner,
                                    captured_at,
                                    None,
                                )
                                .await?;
                                let (inventory, _) =
                                    library_observations::observations_at(&tr, ns, serial).await?;
                                let inventory = inventory
                                    .ok_or(CatalogError::Corrupt("搬带完成缺少确认库存"))?;
                                (result, inventory)
                            }
                            MoveObservation::Changer {
                                claim,
                                value,
                                placements,
                                ..
                            } => {
                                library_observations::validate_element_placements(
                                    serial, claim, value, placements,
                                )?;
                                require_empty_drive_source(&execution.plan.source, value)?;
                                let result = library_observations::commit_changer_inventory_with_elements_at(&tr, ns, serial, claim, value, placements).await?;
                                (result, value.clone())
                            }
                        };
                        let volumes = inventory["volumes"]
                            .as_array()
                            .ok_or(CatalogError::Corrupt("搬带完成库存格式无效"))?;
                        let plan = &execution.plan;
                        let destination_kind = match plan.destination.kind {
                            MoveLocationKind::Storage => 2,
                            MoveLocationKind::ImportExport => 3,
                            MoveLocationKind::Drive => {
                                return Err(CatalogError::Corrupt("搬带目标不能为驱动器"));
                            }
                        };
                        if !volumes.iter().any(|v| {
                            v["barcode"] == plan.barcode
                                && v["address"] == plan.destination.address
                                && v["element_type"] == destination_kind
                        }) || (plan.source.address != plan.destination.address
                            && volumes.iter().any(|v| v["address"] == plan.source.address))
                        {
                            return Err(CatalogError::Invalid(
                                "搬带目标或原源位置尚未由完整库存确认",
                            ));
                        }
                        if let Some(binding) =
                            shared_ie::drive_return_binding_at(&tr, serial, request).await?
                        {
                            if !execution.unload_settled() || execution.command.is_none()
                                || execution.phase != MovePhase::Moving
                                || !matches!(sample, MoveObservation::Changer { placements, arrival, .. }
                                    if binding.confirms_arrival(&inventory, placements, arrival))
                            {
                                return Err(CatalogError::Invalid("归槽目标缺少原装载介质的到位证明"));
                            }
                            // Retain only command IDs after releasing the live checkpoints.
                            result["move_command"] = json!(execution.command);
                            result["unload_command"] = json!(execution.unload.expect("settled").command);
                        }
                        if plan.source.kind == MoveLocationKind::ImportExport
                            && let Some(volume) = drive::volume_for(request)
                        {
                            unload::forget_custody(&tr, volume);
                        }
                        result["barcode"] = json!(plan.barcode);
                        result["from"] = json!(plan.source.address);
                        result["to"] = json!(plan.destination.address);
                        result["home_address"] = json!(plan.home_address);
                        if matches!(authority, MoveAuthority::Changer(_))
                            && execution.plan.source.kind == MoveLocationKind::Drive
                        {
                            let record = drive::settled_owner_at(&tr, ns, serial, &execution).await?;
                            if let Some(mount) = record.recall_mount
                                && (mount.address!=plan.source.address ||
                                    mount.identity.is_some_and(|id| !matches!(sample,MoveObservation::Changer{arrival:Some(actual),..} if id==actual)))
                            {
                                return Err(CatalogError::Invalid("归槽到位实物与原召回装载不符"));
                            }
                            drive::settle_source_at(&tr, ns, serial, &execution).await?;
                            if unscoped_home_request(request)
                                && record.phase == crate::managed_catalog::drive_ownership::Phase::UnassignedLoaded
                            {
                                // Arrival in storage replaces the original drive home.
                                // Keeping the move's reservation would block allocating
                                // this unassigned tape and storage slot to a logical library.
                                clear_home_at(&tr, ns, serial, &plan.barcode);
                                onboard_homes::release_at(&tr, ns, serial, plan).await?;
                            }
                        }
                        task["status"] = json!("succeeded");
                        task["result"] = result;
                        task["completed_at_millis"] =
                            json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                        execution.phase = MovePhase::Confirmed;
                        execution.error = None;
                        execution.command = None;
                        execution.unload = None;
                        save(&tr, request, &mut task, &execution).await?;
                        tr.clear(&identity_key(
                            ns,
                            serial,
                            b'q',
                            request.epoch(),
                            request.operation(),
                        ));
                        tr.clear(&native_device::library_gate(ns, serial));
                        Ok(task)
                    }
                    .await
                    .map_err(|error| authority.preserve_legacy_error(error)),
                )
            })
            .await?
    }
}

#[cfg(test)]
mod tests;
