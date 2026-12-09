//! Persistent plans for explicit mechanical moves; no blind replay on takeover.
use super::*;
#[path = "management_move_plan.rs"]
mod plan;
pub(crate) use plan::MoveRejection;
pub use plan::{
    MoveExecution, MoveLocation, MoveLocationKind, MoveNonExecution, MovePhase, MovePlan,
};

const MOVE_REQUIRES_OFFLINE: &str = "移入 I/E 前必须先离线磁带";

/// Evidence supplied only by the guarded executor, never by an HTTP request.
#[derive(Clone)]
pub(crate) enum MoveFailure {
    Prepared(String),
    UnloadedOnline(String),
    Rejected {
        rejection: MoveRejection,
        detail: String,
    },
}
impl MoveFailure {
    pub(crate) fn is_offline_denial(error: &CatalogError) -> bool {
        matches!(error.domain(), CatalogError::Invalid(MOVE_REQUIRES_OFFLINE))
    }

    fn checkpoint(&self) -> (MovePhase, &'static str, &str) {
        match self {
            Self::Prepared(detail) => (MovePhase::Prepared, "prepared", detail),
            Self::UnloadedOnline(detail) => (MovePhase::Unloading, "unload_confirmed", detail),
            Self::Rejected { rejection, detail } => {
                (MovePhase::Moving, rejection.receipt_kind(), detail)
            }
        }
    }
}

fn failure_effects(execution: &MoveExecution) -> &'static str {
    if execution.phase != MovePhase::Prepared
        && execution.plan.source.kind == MoveLocationKind::Drive
    {
        "move_not_started"
    } else {
        "not_started"
    }
}

pub(super) fn validate_execution(task: &Value, request: &ManagementRequest) -> Result<()> {
    if request.value()["change"]["kind"] != "media-move" {
        return Ok(());
    }
    match task["status"].as_str() {
        Some("queued" | "cancelled" | "failed") if task["execution"].is_null() => Ok(()),
        Some("failed") if !task["execution"].is_null() => {
            let execution = MoveExecution::parse(task["execution"].clone(), request)?;
            let proof = &task["result"]["non_execution"];
            let result = &task["result"];
            let valid = match execution.phase {
                MovePhase::Prepared => proof == "prepared",
                MovePhase::Unloading => proof == "unload_confirmed",
                MovePhase::Moving => execution.non_execution.as_ref().is_some_and(|p| {
                    p.rejection().is_some_and(|r| proof == r.receipt_kind())
                        && result["scsi_status"] == p.scsi_status
                        && result["scsi_sense"] == json!(p.scsi_sense)
                        && p.error == result["error"]
                        && p.owner_epoch <= task["owner_epoch"].as_u64().unwrap_or(0)
                }),
                MovePhase::Confirmed => false,
            };
            if !valid
                || result["effects"] != failure_effects(&execution)
                || execution.error.as_deref() != task["result"]["error"].as_str()
                || execution.error.is_none()
            {
                return Err(CatalogError::Corrupt("搬带失败缺少未执行证明"));
            }
            Ok(())
        }
        Some("running" | "succeeded") => {
            let execution = MoveExecution::parse(task["execution"].clone(), request)?;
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
pub(in crate::managed_catalog::control) async fn pending_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<Value>> {
    let Some(raw) = tr
        .get(&native_device::library_gate(ns, serial), false)
        .await?
    else {
        return Ok(None);
    };
    if raw.len() > 1024 {
        return Err(CatalogError::Corrupt("机械任务gate过大"));
    }
    let gate: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("机械任务gate JSON损坏"))?;
    if encode(&gate) != raw.as_ref()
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
        native_media::task_progress(tr, &task).await?;
    }
    Ok(Some(task))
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
    let mut claims = Vec::new();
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
            Some("running" | "succeeded" | "failed")
        )
    {
        return Err(CatalogError::Corrupt("home与原条码、检查点或任务状态不符"));
    }
    Ok(Some(execution.plan))
}
async fn assignment_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    require_offline: bool,
) -> Result<()> {
    let change = &request.value()["change"];
    let barcode = change["barcode"].as_str().expect("validated barcode");
    let assignment = ManagedCatalog::verified_assignment(tr, serial, barcode).await?;
    match assignment {
        None if change["pool"].is_null() => Ok(()),
        Some(a)
            if a.namespace == ns
                && change["pool"] == a.pool_id.to_string()
                && change["volume"]
                    == a.volume_id
                        .map(|id| json!(id.to_string()))
                        .unwrap_or(Value::Null)
                && change["revision"] == a.revision =>
        {
            if require_offline && change["destination"] == "ieslot" && a.online {
                return Err(CatalogError::Invalid(MOVE_REQUIRES_OFFLINE));
            }
            Ok(())
        }
        _ => Err(CatalogError::Invalid(
            "磁带归属、卷或修订号已改变，保留原搬带请求核对",
        )),
    }
}
async fn require_move_scope(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    plan: &MovePlan,
) -> Result<()> {
    logical_libraries::require_mechanical_locations(
        tr,
        ns,
        serial,
        request,
        &[&plan.source, &plan.destination],
        plan.home_address,
    )
    .await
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
    reclaim::require_media_idle_at(tr, ns, serial).await?;
    reclaim::require_layout_idle_at(tr, ns, serial).await?;
    if pending_at(tr, ns, serial).await?.is_some()
        || super::automatic_media::pending_at(tr, ns, serial)
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

impl ManagedCatalog {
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
        require_request(serial, route, request)?;
        plan.matches(request)?;
        self.db.run(|tr, _| async move {
            let outcome: Result<Value> = async {
                let ns = routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
                let mut task = original(&tr, serial, request).await?;
                if !matches!(task["status"].as_str(), Some("queued" | "running")) { return Ok(task); }
                if task["status"] == "running" {
                    let current = require_gate(&tr, ns, serial, request).await?;
                    let execution = MoveExecution::parse(current["execution"].clone(), request)?;
                    if execution.plan != *plan { return Err(CatalogError::Corrupt("禁止替换已准备的原搬带计划")); }
                    if task["owner_epoch"].as_u64().is_none_or(|old| old > owner) { return Err(CatalogError::Corrupt("搬带原owner轮次无效")); }
                    // Adopt recovery even if an assignment changed. Every command
                    // stage and final receipt still check the pinned assignment;
                    // the new owner can then persist the unresolved diagnostic.
                    task["owner_epoch"] = json!(owner);
                    write_task(&tr, request, &task).await?;
                    return Ok(task);
                }
                assignment_at(&tr, ns, serial, request, true).await?;
                require_move_scope(&tr, ns, serial, request, plan).await?;
                native_device::require_library_available(&tr, ns, serial).await?;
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
                save(&tr, request, &mut task, &MoveExecution { version:1, plan:plan.clone(), phase:MovePhase::Prepared, error:None, non_execution:None }).await?;
                tr.set(&native_device::library_gate(ns, serial), &encode(&json!({"version":1,"epoch":request.epoch(),"operation":request.operation().to_string(),"fingerprint":request.fingerprint()})));
                Ok(task)
            }.await;
            requests::retry_result(outcome)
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
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok(task);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        assignment_at(&tr, ns, serial, request, true).await?;
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        if execution.non_execution.is_some() {
                            return Err(CatalogError::Invalid("原 MOVE 已确认未执行，禁止重发"));
                        }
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
                        logical_libraries::note_mechanical_observation_stale(&tr, ns, serial);
                        execution.phase = next;
                        execution.error = None;
                        save(&tr, request, &mut task, &execution).await?;
                        Ok(task)
                    }
                    .await,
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
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("搬带诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        let mut task = original(&tr, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        // Keep the first unknown MOVE response across later inventory errors.
                        if execution.phase == MovePhase::Moving
                            && execution.non_execution.is_none()
                            && execution.error.is_some()
                        {
                            return Ok(task);
                        }
                        execution.error = Some(detail.into());
                        save(&tr, request, &mut task, &execution).await?;
                        Ok(task)
                    }
                    .await,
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
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("搬带准备诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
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
                        task["result"] = json!({"error":detail,"effects":"not_started"});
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
                    .await,
                )
            })
            .await?
    }
    /// Save the device rejection before any later inventory can settle the task.
    /// Repeating this write after an unknown commit preserves the original proof.
    pub(crate) async fn record_media_move_rejection(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        rejection: MoveRejection,
        detail: &str,
    ) -> Result<Value> {
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("MOVE 拒绝状态或诊断无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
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
                        if execution.phase != MovePhase::Moving {
                            return Err(CatalogError::Invalid("拒绝回包缺少原 MOVE 意图"));
                        }
                        if let Some(proof) = &execution.non_execution {
                            if proof.rejection() != Some(rejection)
                                || proof.error != detail
                                || proof.owner_epoch > owner
                            {
                                return Err(CatalogError::Corrupt("拒绝证明与原回包不符"));
                            }
                            return Ok(task);
                        }
                        execution.non_execution = Some(MoveNonExecution {
                            scsi_status: rejection.status(),
                            scsi_sense: rejection.sense(),
                            owner_epoch: owner,
                            error: detail.into(),
                        });
                        execution.error = Some(detail.into());
                        save(&tr, request, &mut task, &execution).await?;
                        Ok(task)
                    }
                    .await,
                )
            })
            .await?
    }
    /// Atomically retain confirmed non-execution and release this task's gate.
    /// A rejected MOVE does not roll back an earlier UNLOAD.
    pub(crate) async fn fail_rejected_media_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        captured_at: &str,
        failure: &MoveFailure,
    ) -> Result<Value> {
        require_request(serial, route, request)?;
        let (phase, proof, detail) = failure.checkpoint();
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("搬带失败诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok(task);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        assignment_at(&tr, ns, serial, request, false).await?;
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        if execution.phase != phase {
                            return Err(CatalogError::Invalid("持久阶段与原未执行证明不符"));
                        }
                        match failure {
                            MoveFailure::Rejected { rejection, .. } => {
                                if !execution.non_execution.as_ref().is_some_and(|p| {
                                    p.rejection() == Some(*rejection)
                                        && p.error == detail
                                        && p.owner_epoch <= owner
                                }) {
                                    return Err(CatalogError::Invalid(
                                        "失败结清缺少匹配的持久未执行证明",
                                    ));
                                }
                            }
                            MoveFailure::UnloadedOnline(_) => {
                                match assignment_at(&tr, ns, serial, request, true).await {
                                    Err(error) if MoveFailure::is_offline_denial(&error) => {}
                                    Err(error) => return Err(error),
                                    Ok(()) => {
                                        return Err(CatalogError::Invalid(
                                            "原请求已不再受离线准入限制",
                                        ));
                                    }
                                }
                            }
                            MoveFailure::Prepared(_) => {}
                        }
                        require_move_scope(&tr, ns, serial, request, &execution.plan).await?;
                        let mut result = library_observations::rescan_result_at(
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
                        let inventory =
                            inventory.ok_or(CatalogError::Corrupt("搬带失败缺少完整库存"))?;
                        let volumes = inventory["volumes"]
                            .as_array()
                            .ok_or(CatalogError::Corrupt("搬带失败库存格式无效"))?;
                        let plan = &execution.plan;
                        let source_kind = match plan.source.kind {
                            MoveLocationKind::Storage => 2,
                            MoveLocationKind::ImportExport => 3,
                            MoveLocationKind::Drive => 4,
                        };
                        if plan.source.address == plan.destination.address
                            || !volumes.iter().any(|v| {
                                v["barcode"] == plan.barcode
                                    && v["address"] == plan.source.address
                                    && v["element_type"] == source_kind
                            })
                            || volumes
                                .iter()
                                .any(|v| v["address"] == plan.destination.address)
                            || plan.source.drive_serial.as_ref().is_some_and(|serial| {
                                !inventory["drives"].as_array().is_some_and(|drives| {
                                    drives.iter().any(|d| {
                                        d["serial"] == *serial
                                            && d["address"] == plan.source.address
                                            && d["barcode"] == plan.barcode
                                    })
                                })
                            })
                        {
                            return Err(CatalogError::Invalid(
                                "原源条码或空目标尚未由完整库存确认",
                            ));
                        }
                        result["error"] = json!(detail);
                        result["effects"] = json!(failure_effects(&execution));
                        result["non_execution"] = json!(proof);
                        if let Some(rejection) = &execution.non_execution {
                            result["scsi_status"] = json!(rejection.scsi_status);
                            if let Some(sense) = rejection.scsi_sense {
                                result["scsi_sense"] = json!(sense);
                            }
                        }
                        task["status"] = json!("failed");
                        task["result"] = result;
                        task["completed_at_millis"] =
                            json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                        execution.error = Some(detail.into());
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
                    .await,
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
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok(task);
                        }
                        require_gate(&tr, ns, serial, request).await?;
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        // Settling an existing effect must not impose a new
                        // offline policy on a pre-upgrade request. Keep its
                        // pinned identity and the inventory proof below.
                        assignment_at(&tr, ns, serial, request, false).await?;
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        if execution.non_execution.is_some() {
                            return Err(CatalogError::Invalid(
                                "原 MOVE 已确认未执行，不能记录成功",
                            ));
                        }
                        let mut result = library_observations::rescan_result_at(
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
                        let inventory =
                            inventory.ok_or(CatalogError::Corrupt("搬带完成缺少确认库存"))?;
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
                        result["barcode"] = json!(plan.barcode);
                        result["from"] = json!(plan.source.address);
                        result["to"] = json!(plan.destination.address);
                        result["home_address"] = json!(plan.home_address);
                        task["status"] = json!("succeeded");
                        task["result"] = result;
                        task["completed_at_millis"] =
                            json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                        execution.phase = MovePhase::Confirmed;
                        execution.error = None;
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
                    .await,
                )
            })
            .await?
    }
}

#[cfg(test)]
#[path = "management_move_tests.rs"]
mod tests;
