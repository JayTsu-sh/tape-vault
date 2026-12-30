//! Durable management intents and atomic metadata-only pool application.
//! Media work and running-task cancellation belong to their device actor.
use super::*;
use serde_json::{Value, json};

mod pools;

pub(super) mod exclusion;
pub(in crate::managed_catalog) mod handoff;
pub(super) mod rescan;

pub(in crate::managed_catalog) mod moves;
pub(in crate::managed_catalog) mod shared_ie;

pub(super) mod assigns;

pub(in crate::managed_catalog) mod extensions;

pub(super) async fn retained(
    tr: &Transaction,
    request: &ManagementRequest,
) -> Result<RequestWindow> {
    let window = window(tr, request.namespace()).await?;
    require_retained(window, request.epoch(), request.operation())?;
    Ok(window)
}
// The gateway owns shared children. Keep internal executor reads unrestricted.
async fn require_ordinary_task(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
) -> Result<()> {
    if shared_ie::is_drive_return(tr, ns, serial, epoch, operation).await? {
        return Err(CatalogError::Invalid("管理请求不存在"));
    }
    Ok(())
}

pub(super) async fn task_for_identity(
    tr: &Transaction,
    serial: &str,
    ns: Uuid,
    epoch: u64,
    operation: Uuid,
) -> Result<(ManagementRequest, Value)> {
    let value = read_task_at(tr, ns, serial, epoch, operation)
        .await?
        .ok_or(CatalogError::Invalid("管理请求不存在"))?;
    let request = ManagementRequest::parse(value["request"].clone())?;
    Ok((request, value))
}
pub(super) async fn read_task(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Value> {
    let (original, value) = task_for_identity(
        tr,
        serial,
        request.namespace(),
        request.epoch(),
        request.operation(),
    )
    .await?;
    if original.value() != request.value() {
        return Err(CatalogError::Corrupt("介质回执原请求不符"));
    }
    Ok(value)
}
pub(super) fn clear_queued(tr: &Transaction, request: &ManagementRequest) {
    let serial = request.value()["library"]
        .as_str()
        .expect("validated library");
    tr.clear(&identity_key(
        request.namespace(),
        serial,
        b'q',
        request.epoch(),
        request.operation(),
    ));
}
async fn project_progress(tr: &Transaction, value: &mut Value) -> Result<()> {
    if value["request"]["change"]["kind"] == "media-reclaim" {
        let progress = reclaim::management_progress_at(tr, value).await?;
        if let Some(progress) = progress {
            value["progress"] = progress;
        }
    }
    if matches!(
        value["request"]["change"]["kind"].as_str(),
        Some("media-import" | "media-unassign" | "media-validate" | "media-online")
    ) {
        let progress = super::tape_import::task_progress(tr, value).await?;
        if !progress.is_null() {
            value["progress"] = progress;
        }
    }
    Ok(())
}

pub(super) const MAX_QUEUED: usize = 100;
// One empty key per ordinary task. The paginated API never walks private children.
const VISIBLE_TASK: u8 = 0x90;

pub(crate) fn prefix(namespace: Uuid, kind: u8) -> Vec<u8> {
    let mut out = key(b'@');
    out.extend_from_slice(namespace.as_bytes());
    out.push(kind);
    out
}
pub(super) fn library_prefix(namespace: Uuid, serial: &str, kind: u8) -> Vec<u8> {
    let mut out = prefix(namespace, kind);
    append_component(&mut out, serial.as_bytes());
    out
}
fn identity_key(namespace: Uuid, serial: &str, kind: u8, epoch: u64, operation: Uuid) -> Vec<u8> {
    let mut out = library_prefix(namespace, serial, kind);
    out.extend_from_slice(&epoch.to_be_bytes());
    out.extend_from_slice(operation.as_bytes());
    out
}
pub(crate) fn initialize(tr: &Transaction, namespace: Uuid) {
    tr.set(
        &prefix(namespace, b'w'),
        &requests::encode_window(RequestWindow {
            first_retained: 1,
            accepting: 1,
        }),
    );
}
pub(super) async fn window(tr: &Transaction, namespace: Uuid) -> Result<RequestWindow> {
    let raw = tr
        .get(&prefix(namespace, b'w'), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    requests::decode_window(&raw)
}
fn require_retained(window: RequestWindow, epoch: u64, operation: Uuid) -> Result<()> {
    if operation.is_nil() || epoch < window.first_retained || epoch > window.accepting {
        return Err(CatalogError::Invalid("管理请求身份或代次不在保留窗口"));
    }
    Ok(())
}
pub(super) fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}
fn encode(value: &Value) -> Vec<u8> {
    value.to_string().into_bytes()
}
pub(super) fn device_kind(kind: &str) -> bool {
    matches!(
        kind,
        "library-rescan"
            | "media-move"
            | "media-unassign"
            | "media-validate"
            | "media-online"
            | "media-assign"
    )
}
fn task(bytes: &[u8], serial: &str, namespace: Uuid, epoch: u64, operation: Uuid) -> Result<Value> {
    if bytes.len() > 16384 {
        return Err(CatalogError::Corrupt("管理回执过大"));
    }
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("管理回执 JSON"))?;
    if !value.as_object().is_some_and(|v| {
        let moving = matches!(
            value["request"]["change"]["kind"].as_str(),
            Some("media-move" | "media-assign")
        );
        v.len() == if moving { 13 } else { 12 }
            && (!moving || v.contains_key("execution"))
            && [
                "version",
                "library_serial",
                "namespace",
                "operation",
                "epoch",
                "request",
                "fingerprint",
                "status",
                "created_at_millis",
                "completed_at_millis",
                "owner_epoch",
                "result",
            ]
            .iter()
            .all(|k| v.contains_key(*k))
    }) {
        return Err(CatalogError::Corrupt("管理回执字段"));
    }
    let request = ManagementRequest::parse(value["request"].clone())
        .map_err(|_| CatalogError::Corrupt("管理回执请求"))?;
    if encode(&value) != bytes
        || request.namespace() != namespace
        || request.epoch() != epoch
        || request.operation() != operation
        || request.value()["library"] != serial
        || value["library_serial"] != serial
        || value["namespace"] != namespace.to_string()
        || value["epoch"] != epoch
        || value["operation"] != operation.to_string()
        || value["version"] != 1
        || value["fingerprint"] != request.fingerprint()
        || !value["created_at_millis"].as_u64().is_some_and(|n| n > 0)
        || !matches!(
            value["status"].as_str(),
            Some("queued" | "running" | "succeeded" | "failed" | "cancelled")
        )
    {
        return Err(CatalogError::Corrupt("管理回执身份或状态不一致"));
    }
    if value["status"] == "queued" {
        if value["owner_epoch"] != 0
            || !value["result"].is_null()
            || !value["completed_at_millis"].is_null()
        {
            return Err(CatalogError::Corrupt("排队管理回执无效"));
        }
    } else if value["status"] == "running" {
        if !(matches!(
            request.value()["change"]["kind"].as_str(),
            Some("media-import" | "media-reclaim")
        ) || request.value()["change"]["kind"]
            .as_str()
            .is_some_and(device_kind))
            || !value["owner_epoch"].as_u64().is_some_and(|n| n > 0)
            || !value["result"].is_null()
            || !value["completed_at_millis"].is_null()
        {
            return Err(CatalogError::Corrupt("执行中介质回执无效"));
        }
    } else if !value["owner_epoch"].as_u64().is_some_and(|n| n > 0)
        || !value["result"].is_object()
        || !value["completed_at_millis"]
            .as_u64()
            .is_some_and(|n| Some(n) >= value["created_at_millis"].as_u64())
    {
        return Err(CatalogError::Corrupt("终态管理回执无效"));
    }
    moves::validate_execution(&value, &request)?;
    assigns::validate_execution(&value, &request)?;
    Ok(value)
}

pub(in crate::managed_catalog) fn read_archived_reclaim_task(
    rows: &std::collections::BTreeMap<&[u8], &[u8]>,
    serial: &str,
    namespace: Uuid,
    epoch: u64,
    operation: Uuid,
    owner: u64,
) -> Result<String> {
    let key = identity_key(namespace, serial, b'o', epoch, operation);
    let raw = rows.get(key.as_slice()).ok_or(CatalogError::Incomplete)?;
    let value = task(raw, serial, namespace, epoch, operation)?;
    if value["status"] != "running"
        || value["owner_epoch"].as_u64() != Some(owner)
        || value["request"]["change"]["kind"] != "media-reclaim"
    {
        return Err(CatalogError::Corrupt("归档 reclaim 回执状态或 owner 不符"));
    }
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(raw)))
}

#[cfg(test)]
pub(in crate::managed_catalog) fn encode_archived_reclaim_fixture(
    request: &ManagementRequest,
    owner: u64,
) -> (Vec<u8>, Vec<u8>) {
    let serial = request.value()["library"].as_str().unwrap();
    let raw = encode(&json!({
        "version":1, "library_serial":serial, "namespace":request.namespace().to_string(),
        "operation":request.operation().to_string(), "epoch":request.epoch(),
        "request":request.value(), "fingerprint":request.fingerprint(), "status":"running",
        "created_at_millis":1, "completed_at_millis":null,"owner_epoch":owner,"result":null
    }));
    task(
        &raw,
        serial,
        request.namespace(),
        request.epoch(),
        request.operation(),
    )
    .unwrap();
    (
        identity_key(
            request.namespace(),
            serial,
            b'o',
            request.epoch(),
            request.operation(),
        ),
        raw,
    )
}
async fn require_queue(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
    task: &Value,
) -> Result<()> {
    let queue = tr
        .get(&identity_key(ns, serial, b'q', epoch, operation), false)
        .await?;
    let valid = if matches!(task["status"].as_str(), Some("queued" | "running")) {
        queue.as_deref() == Some(&[])
    } else {
        queue.is_none()
    };
    if !valid {
        return Err(CatalogError::Corrupt("管理回执与排队索引不符"));
    }
    Ok(())
}
pub(super) async fn has_task_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
) -> Result<bool> {
    Ok(tr
        .get(&identity_key(ns, serial, b'o', epoch, operation), false)
        .await?
        .is_some())
}

pub(super) async fn read_task_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    epoch: u64,
    operation: Uuid,
) -> Result<Option<Value>> {
    require_retained(window(tr, ns).await?, epoch, operation)?;
    let raw = tr
        .get(&identity_key(ns, serial, b'o', epoch, operation), false)
        .await?;
    let Some(raw) = raw else {
        if tr
            .get(&identity_key(ns, serial, b'q', epoch, operation), false)
            .await?
            .is_some()
        {
            return Err(CatalogError::Corrupt("管理队列存在孤立请求"));
        }
        notifications::require_changed_at(
            tr,
            ns,
            serial,
            &task_entity(epoch, operation),
            "task.status.changed",
            None,
        )
        .await?;
        return Ok(None);
    };
    let value = task(&raw, serial, ns, epoch, operation)?;
    require_queue(tr, ns, serial, epoch, operation, &value).await?;
    notifications::require_changed_at(
        tr,
        ns,
        serial,
        &task_entity(epoch, operation),
        "task.status.changed",
        Some(&task_event_view(&value)),
    )
    .await?;
    Ok(Some(value))
}
fn task_entity(epoch: u64, operation: Uuid) -> String {
    format!("task:{epoch}:{operation}")
}
pub(super) async fn require_logical_resources_available(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    logical: Uuid,
    resources: &[&crate::logical_library::LogicalLibraryResources],
) -> Result<()> {
    let logical = logical.to_string();
    let overlaps = |task: &Value| {
        let change = &task["request"]["change"];
        if let Some(scope) = change["logical_library"].as_str() {
            return scope == logical;
        }
        match change["kind"].as_str() {
            Some("library-rescan") => false,
            Some("drive") => resources
                .iter()
                .any(|part| part.drives.iter().any(|drive| change["serial"] == *drive)),
            // A pre-migration business request has no verifiable resource scope.
            _ => true,
        }
    };
    if moves::pending_at(tr, ns, serial)
        .await?
        .as_ref()
        .is_some_and(&overlaps)
    {
        return Err(CatalogError::PoolBusy);
    }
    let prefix = library_prefix(ns, serial, b'q');
    let page = read_page(tr, &prefix, None, MAX_QUEUED, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("管理队列超过上限"));
    }
    for (key, value) in page.items {
        if key.len() != prefix.len() + 24 || !value.is_empty() {
            return Err(CatalogError::Corrupt("管理队列索引编码"));
        }
        let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        let task = read_task_at(tr, ns, serial, epoch, operation)
            .await?
            .ok_or(CatalogError::Corrupt("管理队列存在孤立请求"))?;
        if overlaps(&task) {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}
pub(super) async fn require_selected_tapes_idle(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    tapes: &[String],
) -> Result<()> {
    let prefix = library_prefix(ns, serial, b'q');
    let page = read_page(tr, &prefix, None, MAX_QUEUED, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("管理队列超过上限"));
    }
    for (key, value) in page.items {
        if key.len() != prefix.len() + 24 || !value.is_empty() {
            return Err(CatalogError::Corrupt("管理队列索引编码"));
        }
        let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        let task = read_task_at(tr, ns, serial, epoch, operation)
            .await?
            .ok_or(CatalogError::Corrupt("管理队列存在孤立请求"))?;
        if tapes
            .iter()
            .any(|barcode| task["request"]["change"]["barcode"] == barcode.as_str())
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    Ok(())
}

fn task_event_view(value: &Value) -> Value {
    let change = &value["request"]["change"];
    let pool = if matches!(change["kind"].as_str(), Some("pool" | "pool-delete")) {
        &change["id"]
    } else {
        &change["pool"]
    };
    let mut view = json!({"task_id":crate::management_task_id::ManagementTaskId::from_receipt(value).expect("validated task identity").to_string(),"kind":change["kind"],"pool":pool,"barcode":change["barcode"],"status":value["status"]});
    if matches!(change["kind"].as_str(), Some("media-move" | "media-assign")) {
        view["execution"] = if value["execution"].is_null() {
            Value::Null
        } else {
            json!({"phase":value["execution"]["phase"],"error":value["execution"]["error"]})
        };
    }
    view
}
pub(super) async fn write_task(
    tr: &Transaction,
    request: &ManagementRequest,
    value: &Value,
) -> Result<()> {
    let serial = request.value()["library"]
        .as_str()
        .expect("validated library");
    let raw = encode(value);
    task(
        &raw,
        serial,
        request.namespace(),
        request.epoch(),
        request.operation(),
    )?;
    let key = identity_key(
        request.namespace(),
        serial,
        b'o',
        request.epoch(),
        request.operation(),
    );
    let previous = match tr.get(&key, false).await? {
        Some(old) => {
            let old = task(
                &old,
                serial,
                request.namespace(),
                request.epoch(),
                request.operation(),
            )?;
            if old["fingerprint"] != value["fingerprint"]
                || old["created_at_millis"] != value["created_at_millis"]
                || (matches!(
                    old["status"].as_str(),
                    Some("succeeded" | "failed" | "cancelled")
                ) && old != *value)
            {
                return Err(CatalogError::Corrupt("任务原身份、创建时间或终态被改写"));
            }
            if old["status"] == "queued"
                && value["status"] != "queued"
                && request.value()["change"]["kind"] == "media-move"
            {
                shared_ie::leave_drive_queue(tr, serial, request).await?;
            }
            Some(task_event_view(&old))
        }
        None => {
            if value["status"] != "queued" {
                return Err(CatalogError::Corrupt("管理任务必须先持久排队"));
            }
            None
        }
    };
    tr.set(&key, &raw);
    notifications::changed_at(
        tr,
        request.namespace(),
        serial,
        &task_entity(request.epoch(), request.operation()),
        "task.status.changed",
        previous.as_ref(),
        task_event_view(value),
    )
    .await
}

pub(super) async fn enqueue_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Value> {
    let queued = queued_page_at(tr, request.namespace(), serial).await?;
    enqueue_visible_task_at(tr, serial, request, queued.items.len()).await
}

async fn enqueue_visible_task_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    queued_count: usize,
) -> Result<Value> {
    let value = write_queued_task_at(tr, serial, request, queued_count).await?;
    tr.set(
        &identity_key(
            request.namespace(),
            serial,
            VISIBLE_TASK,
            request.epoch(),
            request.operation(),
        ),
        b"",
    );
    Ok(value)
}

async fn enqueue_task_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Value> {
    let queued = queued_page_at(tr, request.namespace(), serial).await?;
    write_queued_task_at(tr, serial, request, queued.items.len()).await
}

async fn queued_page_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Page<(Vec<u8>, Vec<u8>)>> {
    Ok(read_page(
        tr,
        &library_prefix(ns, serial, b'q'),
        None,
        MAX_QUEUED,
        false,
    )
    .await?)
}

async fn write_queued_task_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    queued_count: usize,
) -> Result<Value> {
    if queued_count >= MAX_QUEUED {
        return Err(CatalogError::ManagementQueueFull);
    }
    let ns = request.namespace();
    let mut value = json!({"version":1,"library_serial":serial,"namespace":ns.to_string(),
        "operation":request.operation().to_string(),"epoch":request.epoch(),"request":request.value(),
        "fingerprint":request.fingerprint(),"status":"queued","created_at_millis":now(),
        "completed_at_millis":null,"owner_epoch":0,"result":null});
    if matches!(
        request.value()["change"]["kind"].as_str(),
        Some("media-move" | "media-assign")
    ) {
        value["execution"] = Value::Null;
    }
    write_task(tr, request, &value).await?;
    tr.set(
        &identity_key(ns, serial, b'q', request.epoch(), request.operation()),
        b"",
    );
    Ok(value)
}

async fn cancel_queued_at(
    tr: &Transaction,
    serial: &str,
    owner: u64,
    request: &ManagementRequest,
    mut value: Value,
) -> Result<Value> {
    let expired = if value["status"] == "queued" {
        moves::expired_drive_result(tr, serial, request).await?
    } else {
        None
    };
    if let Some(result) = expired {
        value["status"] = json!("failed");
        value["result"] = result;
    } else {
        value["status"] = json!("cancelled");
        value["result"] = json!({"cancelled":true});
    }
    value["owner_epoch"] = json!(owner);
    value["completed_at_millis"] =
        json!(now().max(value["created_at_millis"].as_u64().expect("validated time")));
    write_task(tr, request, &value).await?;
    tr.clear(&identity_key(
        request.namespace(),
        serial,
        b'q',
        request.epoch(),
        request.operation(),
    ));
    Ok(value)
}

impl ManagedCatalog {
    pub async fn active_management_window(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<RequestWindow> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        window(&tr, ns).await
    }
    /// Persist intent only. Every retry keeps the same operation identity.
    pub async fn admit_management(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
    ) -> Result<Value> {
        if request.value()["library"] != serial || request.namespace() != route.route.namespace {
            return Err(CatalogError::Invalid("管理请求与带库或命名空间不符"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
                        let ns = request.namespace();
                        let w = window(&tr, ns).await?;
                        require_ordinary_task(
                            &tr,
                            ns,
                            serial,
                            request.epoch(),
                            request.operation(),
                        )
                        .await?;
                        if let Some(saved) =
                            read_task_at(&tr, ns, serial, request.epoch(), request.operation())
                                .await?
                        {
                            if saved["fingerprint"] != request.fingerprint() {
                                return Err(CatalogError::Invalid("管理请求身份已由不同参数使用"));
                            }
                            return Ok(saved);
                        }
                        if request.epoch() != w.accepting {
                            return Err(CatalogError::Invalid("管理请求代次已关闭"));
                        }
                        let change = &request.value()["change"];
                        if let Some(barcode) = change["barcode"].as_str() {
                            selected_pool::require_tape_available(&tr, ns, serial, barcode).await?;
                        }
                        if matches!(
                            change["kind"].as_str(),
                            Some(
                                "media-assign"
                                    | "media-unassign"
                                    | "media-import"
                                    | "media-reclaim"
                            )
                        ) && let Some(pool) = change["pool"]
                            .as_str()
                            .and_then(|id| Uuid::parse_str(id).ok())
                        {
                            replicated_pools::require_independent_at(&tr, ns, pool).await?;
                        }
                        if matches!(change["kind"].as_str(), Some("pool" | "pool-delete")) {
                            pools::require_scope(&tr, ns, serial, change).await?;
                        }
                        if matches!(
                            change["kind"].as_str(),
                            Some(
                                "media-assign"
                                    | "media-move"
                                    | "media-unassign"
                                    | "media-validate"
                                    | "media-online"
                                    | "media-import"
                                    | "tape"
                                    | "media-reclaim"
                            )
                        ) {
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
                    .await,
                )
            })
            .await?
    }
    /// Cancel only work which has not started. Never release a running actor's resources.
    pub async fn cancel_management(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        epoch: u64,
        operation: Uuid,
    ) -> Result<Value> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
                        let ns = route.route.namespace;
                        require_ordinary_task(&tr, ns, serial, epoch, operation).await?;
                        let value = read_task_at(&tr, ns, serial, epoch, operation)
                            .await?
                            .ok_or(CatalogError::Invalid("管理请求不存在"))?;
                        if matches!(value["status"].as_str(), Some("queued" | "running"))
                            && value["request"]["change"]["barcode"].is_string()
                        {
                            let request = ManagementRequest::parse(value["request"].clone())?;
                            selected_pool::original_tape_at(&tr, &request).await?;
                        }
                        if value["status"] == "running"
                            && value["request"]["change"]["kind"] == "media-reclaim"
                        {
                            return reclaim::cancel_reserved_management_at(
                                &tr, serial, route, owner, &value,
                            )
                            .await
                            .map_err(notifications::atomic_error);
                        }
                        if value["status"] == "running"
                            && matches!(
                                value["request"]["change"]["kind"].as_str(),
                                Some(
                                    "media-import"
                                        | "media-unassign"
                                        | "media-validate"
                                        | "media-online"
                                )
                            )
                        {
                            return extensions::cancel_running(&tr, serial, route, &value).await;
                        }
                        if value["status"] == "running" {
                            return Err(CatalogError::Invalid(
                                "执行中任务须由对应设备执行器安全取消",
                            ));
                        }
                        if value["status"] != "queued" {
                            return Ok(value);
                        }
                        let request = ManagementRequest::parse(value["request"].clone())?;
                        cancel_queued_at(&tr, serial, owner, &request, value).await
                    }
                    .await,
                )
            })
            .await?
    }
    pub async fn management_task(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        operation: Uuid,
    ) -> Result<Option<Value>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if shared_ie::is_drive_return(&tr, ns, serial, epoch, operation).await? {
            return Ok(None);
        }
        let mut value = read_task_at(&tr, ns, serial, epoch, operation).await?;
        if let Some(value) = value.as_mut() {
            project_progress(&tr, value).await?;
        }
        Ok(value)
    }
    pub async fn list_management_tasks(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Page<Value>> {
        if !(1..=100).contains(&limit) {
            return Err(CatalogError::Invalid("管理分页须在1..=100"));
        }
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let prefix = library_prefix(ns, serial, VISIBLE_TASK);
        if after.is_some_and(|key| !key.starts_with(&prefix) || key.len() != prefix.len() + 24) {
            return Err(CatalogError::Invalid("管理分页游标无效"));
        }
        let rows = read_page(&tr, &prefix, after, limit, false).await?;
        let mut items = Vec::with_capacity(rows.items.len());
        for (key, raw) in rows.items {
            if key.len() != prefix.len() + 24 || !raw.is_empty() {
                return Err(CatalogError::Corrupt("管理任务索引编码"));
            }
            let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
            let operation = uuid_from(&key[prefix.len() + 8..])?;
            if shared_ie::is_drive_return(&tr, ns, serial, epoch, operation).await? {
                return Err(CatalogError::Corrupt("公开任务索引包含内部归槽任务"));
            }
            let mut value = read_task_at(&tr, ns, serial, epoch, operation)
                .await?
                .ok_or(CatalogError::Corrupt("管理任务索引缺少原请求"))?;
            project_progress(&tr, &mut value).await?;
            items.push(value);
        }
        Ok(Page {
            items,
            next: rows.next,
        })
    }
    pub async fn next_management(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        after: Option<(u64, Uuid)>,
    ) -> Result<Option<(u64, Uuid)>> {
        let tr = self.db.create_trx()?;
        routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
        let ns = route.route.namespace;
        let w = window(&tr, ns).await?;
        if let Some((epoch, id)) = after {
            require_retained(w, epoch, id)?;
        }
        let prefix = library_prefix(ns, serial, b'q');
        let cursor = after.map(|(epoch, id)| identity_key(ns, serial, b'q', epoch, id));
        let mut page = read_page(&tr, &prefix, cursor.as_deref(), 1, false).await?;
        if page.items.is_empty() && after.is_some() {
            page = read_page(&tr, &prefix, None, 1, false).await?;
        }
        let Some((key, value)) = page.items.first() else {
            return Ok(None);
        };
        if key.len() != prefix.len() + 24 || !value.is_empty() {
            return Err(CatalogError::Corrupt("管理队列索引编码"));
        }
        let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        read_task_at(&tr, ns, serial, epoch, operation)
            .await?
            .ok_or(CatalogError::Corrupt("管理队列存在孤立请求"))?;
        Ok(Some((epoch, operation)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(ns: Uuid, serial: &str, operation: Uuid, change: Value) -> ManagementRequest {
        ManagementRequest::parse(json!({"version":1,"library":serial,"namespace":ns.to_string(),"epoch":1,"operation":operation.to_string(),"change":change})).unwrap()
    }
    fn notify_head(ns: Uuid, serial: &str) -> Vec<u8> {
        let mut out = key(b'~');
        out.extend_from_slice(ns.as_bytes());
        append_component(&mut out, serial.as_bytes());
        out.push(b'h');
        out
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用合成机械手声明，不访问设备"]
    async fn rescan_admission_checks_capacity_and_inflight_in_a_mixed_queue() {
        use crate::managed_catalog::{DeviceClaim, InitialRegistrationUpdate, RescanAdmission};
        use crate::scsi::reservation::PrStatus;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let ns = Uuid::new_v4();
        let serial = format!("MIXED-{ns}");
        let route = catalog
            .init_test_whole_library_route(&serial, ns)
            .await
            .unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let mut active = routing::encode_active(route);
        active[0] = routing::DRIVE_ROUTE_VERSION;
        tr.set(&routing::active_key(&serial), &active);
        tr.commit().await.unwrap();
        let claim = DeviceClaim {
            node: 1,
            round: 100,
        };
        let pr = PrStatus {
            generation: 0,
            keys: Vec::new(),
            holder: None,
        };
        catalog
            .begin_recall_changer(&serial, route, claim, &pr)
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        for update in [
            InitialRegistrationUpdate::Issue,
            InitialRegistrationUpdate::Confirm,
        ] {
            catalog
                .update_initial_registration(&serial, route, &serial, claim, issue, update)
                .await
                .unwrap();
        }
        catalog
            .confirm_recall_changer(&serial, route, claim)
            .await
            .unwrap();

        let tr = catalog.db.create_trx().unwrap();
        let mut last_move = None;
        for index in 0..MAX_QUEUED {
            let intent = request(
                ns,
                &serial,
                Uuid::from_u128(index as u128 + 1),
                json!({"kind":"media-move","pool":null,"volume":null,
                    "revision":null,"barcode":"TEST01L8","destination":"ieslot"}),
            );
            let task = enqueue_visible_task_at(&tr, &serial, &intent, index)
                .await
                .unwrap();
            last_move = Some((intent, task));
        }
        tr.commit().await.unwrap();
        let first = request(
            ns,
            &serial,
            Uuid::from_u128(10_001),
            json!({"kind":"library-rescan"}),
        );
        let second = request(
            ns,
            &serial,
            Uuid::from_u128(10_002),
            json!({"kind":"library-rescan"}),
        );
        let started = std::time::Instant::now();
        match catalog.admit_changer_rescan(&serial, route, &first).await {
            Err(error) => assert!(
                matches!(error.domain(), CatalogError::ManagementQueueFull),
                "{error:?}"
            ),
            Ok(_) => panic!("满队列受理了扫描"),
        }
        eprintln!("满队列拒绝耗时 {:?}", started.elapsed());

        let (intent, task) = last_move.unwrap();
        let tr = catalog.db.create_trx().unwrap();
        cancel_queued_at(&tr, &serial, claim.round, &intent, task)
            .await
            .unwrap();
        tr.commit().await.unwrap();
        let started = std::time::Instant::now();
        let (one, two) = tokio::join!(
            catalog.admit_changer_rescan(&serial, route, &first),
            catalog.admit_changer_rescan(&serial, route, &second),
        );
        let (admitted, existing) = match (one.unwrap(), two.unwrap()) {
            (RescanAdmission::Accepted(admitted), RescanAdmission::InProgress(existing))
            | (RescanAdmission::InProgress(existing), RescanAdmission::Accepted(admitted)) => {
                (admitted, existing)
            }
            _ => panic!("同库并发扫描应只受理一次"),
        };
        assert_eq!(admitted, existing);
        eprintln!("99 条其他任务时并发受理耗时 {:?}", started.elapsed());

        let third = request(
            ns,
            &serial,
            Uuid::from_u128(10_003),
            json!({"kind":"library-rescan"}),
        );
        let started = std::time::Instant::now();
        assert!(matches!(
            catalog.admit_changer_rescan(&serial, route, &third).await.unwrap(),
            RescanAdmission::InProgress(existing) if existing == admitted
        ));
        eprintln!("队尾扫描冲突耗时 {:?}", started.elapsed());
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；验证启用前原搬带任务及新请求边界"]
    async fn unactivated_library_keeps_original_move_recovery() {
        use crate::changer::element::ElementAddressMap;
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let ns = Uuid::new_v4();
        let serial = format!("ORIGINAL-{ns}");
        let route = catalog
            .init_test_whole_library_route(&serial, ns)
            .await
            .unwrap();
        let owner = route.initial_owner_epoch;
        let operation = Uuid::new_v4();
        let intent = request(
            ns,
            &serial,
            operation,
            json!({"kind":"media-move","pool":null,
            "volume":null,"revision":null,"barcode":"TEST01L8","destination":"ieslot"}),
        );
        // ADR 0004 permits direct physical-library business before cutover.
        // A logical scope is invalid and must not consume the operation ID.
        let mut scoped = intent.value().clone();
        scoped["change"]["logical_library"] = json!(Uuid::new_v4());
        let scoped = ManagementRequest::parse(scoped).unwrap();
        let error = catalog
            .admit_management(&serial, route, owner, &scoped)
            .await
            .unwrap_err();
        assert!(matches!(error.domain(), CatalogError::Invalid(_)));

        let previous = catalog
            .admit_management(&serial, route, owner, &intent)
            .await
            .unwrap();
        assert_eq!(previous["status"], "queued");
        assert_eq!(previous["request"], *intent.value());
        assert_eq!(previous["operation"], json!(operation));
        assert_eq!(
            catalog
                .admit_management(&serial, route, owner, &intent)
                .await
                .unwrap(),
            previous
        );
        let plan = MovePlan {
            version: 1,
            barcode: "TEST01L8".into(),
            captured_at: crate::ltfs::label::ltfs_time_now(),
            map: ElementAddressMap {
                transport_start: 0,
                transport_count: 1,
                storage_start: 1001,
                storage_count: 1,
                ie_start: 101,
                ie_count: 1,
                dt_start: 1,
                dt_count: 1,
            },
            source: MoveLocation {
                address: 1001,
                kind: MoveLocationKind::Storage,
                drive_serial: None,
            },
            destination: MoveLocation {
                address: 101,
                kind: MoveLocationKind::ImportExport,
                drive_serial: None,
            },
            home_address: Some(1001),
        };
        catalog
            .prepare_media_move(&serial, route, owner, &intent, &plan)
            .await
            .unwrap();
        let checkpoint = catalog
            .stage_media_move(&serial, route, owner, &intent, MovePhase::Moving)
            .await
            .unwrap();
        assert_eq!(checkpoint["execution"]["phase"], "moving");
        assert_eq!(
            catalog
                .active_library_mechanical_task(&serial, route, owner)
                .await
                .unwrap(),
            Some(checkpoint)
        );
    }

    #[tokio::test]
    #[ignore = "需要隔离FDB_TEST_CLUSTER；验证管理排队/通知原子性、接管、背压和安全取消，不访问设备"]
    async fn management_intents_are_atomic_bounded_fenced_and_library_scoped() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let c = ManagedCatalog::open(Some(&cluster)).unwrap();
        let ns = Uuid::new_v4();
        let serial = format!("LEDGER-{ns}");
        let route = c.init_test_whole_library_route(&serial, ns).await.unwrap();
        let owner = route.initial_owner_epoch;
        let op = Uuid::new_v4();
        let first = request(ns, &serial, op, json!({"kind":"library-rescan"}));
        let mut projection_key = key(b'~');
        projection_key.extend_from_slice(ns.as_bytes());
        append_component(&mut projection_key, serial.as_bytes());
        projection_key.push(b's');
        append_component(&mut projection_key, format!("task:1:{op}").as_bytes());
        let orphan = json!({"task_id":format!("{ns}:{serial}:1:{op}"),"kind":"library-rescan","pool":null,"barcode":null,"status":"queued"});
        let tr = c.db.create_trx().unwrap();
        tr.set(&projection_key, orphan.to_string().as_bytes());
        tr.commit().await.unwrap();
        assert!(
            c.admit_management(&serial, route, owner, &first)
                .await
                .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        for kind in *b"oq" {
            assert!(
                tr.get(&identity_key(ns, &serial, kind, 1, op), false)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            tr.get(&projection_key, false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            orphan.to_string().as_bytes()
        );
        assert!(
            tr.get(&notify_head(ns, &serial), false)
                .await
                .unwrap()
                .is_none()
        );
        tr.clear(&projection_key);
        tr.commit().await.unwrap();
        let queued = c
            .admit_management(&serial, route, owner, &first)
            .await
            .unwrap();
        assert_eq!(queued["status"], "queued");
        assert_eq!(
            c.admit_management(&serial, route, owner, &first)
                .await
                .unwrap(),
            queued
        );
        let other = ManagedCatalog::open(Some(&cluster)).unwrap();
        assert_eq!(
            other.management_task(&serial, route, 1, op).await.unwrap(),
            Some(queued.clone())
        );
        let reused = request(
            ns,
            &serial,
            op,
            json!({"kind":"drive","serial":"DRV-A","revision":0,"patch":{"enabled":false}}),
        );
        assert!(matches!(
            c.admit_management(&serial, route, owner, &reused).await,
            Err(CatalogError::Invalid(_))
        ));
        assert_eq!(
            c.next_management(&serial, route, owner, None)
                .await
                .unwrap(),
            Some((1, op))
        );
        // Corrupt event state must abort task receipt AND queue mutation.
        let head = notify_head(ns, &serial);
        let tr = c.db.create_trx().unwrap();
        let saved_head = tr.get(&head, false).await.unwrap().unwrap().to_vec();
        tr.set(&head, b"bad");
        tr.commit().await.unwrap();
        let second = request(
            ns,
            &serial,
            Uuid::new_v4(),
            json!({"kind":"library-rescan"}),
        );
        assert!(
            c.admit_management(&serial, route, owner, &second)
                .await
                .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        for kind in *b"oq" {
            assert!(
                tr.get(
                    &identity_key(ns, &serial, kind, 1, second.operation()),
                    false
                )
                .await
                .unwrap()
                .is_none()
            );
        }
        tr.set(&head, &saved_head);
        tr.commit().await.unwrap();
        assert!(c.advance_owner_epoch(&serial, owner + 1).await.unwrap());
        assert!(matches!(
            c.admit_management(&serial, route, owner, &second).await,
            Err(CatalogError::OwnerFenced)
        ));
        assert!(matches!(
            c.cancel_management(&serial, route, owner, 1, op).await,
            Err(CatalogError::OwnerFenced)
        ));
        let owner = owner + 1;
        // A pre-written future projection cannot suppress cancellation events.
        let tr = c.db.create_trx().unwrap();
        let saved_projection = tr
            .get(&projection_key, false)
            .await
            .unwrap()
            .unwrap()
            .to_vec();
        let mut future_projection: Value = serde_json::from_slice(&saved_projection).unwrap();
        future_projection["current"]["status"] = json!("cancelled");
        tr.set(&projection_key, &encode(&future_projection));
        tr.commit().await.unwrap();
        assert!(
            c.cancel_management(&serial, route, owner, 1, op)
                .await
                .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&identity_key(ns, &serial, b'o', 1, op), false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            encode(&queued)
        );
        assert!(
            tr.get(&identity_key(ns, &serial, b'q', 1, op), false)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            tr.get(&projection_key, false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            encode(&future_projection)
        );
        tr.set(&projection_key, &saved_projection);
        tr.commit().await.unwrap();
        // The referenced original event must exist even when later events keep head healthy.
        c.inject_notification(
            &serial,
            route,
            Uuid::new_v4(),
            "library.monitor.changed",
            &json!({"test":"later log head"}),
        )
        .await
        .unwrap();
        let mut original_event_key = notify_head(ns, &serial);
        *original_event_key.last_mut().unwrap() = b'e';
        original_event_key.extend_from_slice(&1u64.to_be_bytes());
        let tr = c.db.create_trx().unwrap();
        let saved_event = tr
            .get(&original_event_key, false)
            .await
            .unwrap()
            .unwrap()
            .to_vec();
        tr.clear(&original_event_key);
        tr.commit().await.unwrap();
        assert!(
            c.cancel_management(&serial, route, owner, 1, op)
                .await
                .is_err()
        );
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&head, false).await.unwrap().unwrap().as_ref(),
            2u64.to_be_bytes()
        );
        assert_eq!(
            tr.get(&identity_key(ns, &serial, b'o', 1, op), false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            encode(&queued)
        );
        assert!(
            tr.get(&identity_key(ns, &serial, b'q', 1, op), false)
                .await
                .unwrap()
                .is_some()
        );
        assert!(tr.get(&original_event_key, false).await.unwrap().is_none());
        tr.set(&original_event_key, &saved_event);
        tr.commit().await.unwrap();
        let cancelled = other
            .cancel_management(&serial, route, owner, 1, op)
            .await
            .unwrap();
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(
            c.cancel_management(&serial, route, owner, 1, op)
                .await
                .unwrap(),
            cancelled
        );
        assert_eq!(
            c.admit_management(&serial, route, owner, &first)
                .await
                .unwrap(),
            cancelled
        );
        assert_eq!(
            c.next_management(&serial, route, owner, None)
                .await
                .unwrap(),
            None
        );
        let consumer = c
            .create_notify_consumer(
                &serial,
                route,
                "tasks",
                &NotifyFilter {
                    event_types: vec!["task.status.changed".into()],
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        let generation = Uuid::parse_str(consumer["generation"].as_str().unwrap()).unwrap();
        let events = c
            .notify_batch(&serial, route, "tasks", generation)
            .await
            .unwrap();
        assert_eq!(events["events"].as_array().unwrap().len(), 2);
        assert_eq!(events["events"][0]["data"]["current"]["status"], "queued");
        assert_eq!(
            events["events"][1]["data"]["current"]["status"],
            "cancelled"
        );
        assert_eq!(events["events"][0]["injected"], false);
        // Corrupt unrelated-library rows in the same namespace must be isolated.
        let foreign_op = Uuid::new_v4();
        let foreign_serial = "OTHER-LIBRARY";
        let tr = c.db.create_trx().unwrap();
        for kind in *b"oq" {
            tr.set(
                &identity_key(ns, foreign_serial, kind, 1, foreign_op),
                b"foreign-corrupt",
            );
        }
        tr.commit().await.unwrap();
        let listed = c
            .list_management_tasks(&serial, route, None, 100)
            .await
            .unwrap();
        assert_eq!(listed.items, vec![cancelled]);
        assert_eq!(
            c.next_management(&serial, route, owner, None)
                .await
                .unwrap(),
            None
        );
        assert!(
            c.list_management_tasks(
                &serial,
                route,
                Some(&identity_key(ns, foreign_serial, b'o', 1, foreign_op)),
                100
            )
            .await
            .is_err()
        );
        // Capacity is per library. A committed retry is still available at capacity.
        let mut pending = Vec::new();
        for _ in 0..MAX_QUEUED {
            let request = request(
                ns,
                &serial,
                Uuid::new_v4(),
                json!({"kind":"library-rescan"}),
            );
            let value = c
                .admit_management(&serial, route, owner, &request)
                .await
                .unwrap();
            pending.push((request, value));
        }
        assert!(matches!(
            c.admit_management(&serial, route, owner, &second).await,
            Err(CatalogError::ManagementQueueFull)
        ));
        assert_eq!(
            c.admit_management(&serial, route, owner, &pending[0].0)
                .await
                .unwrap(),
            pending[0].1
        );
        assert!(
            c.management_task(&serial, route, 1, second.operation())
                .await
                .unwrap()
                .is_none()
        );
        // A dense prefix of private task rows cannot delay a limit=1 query.
        // Deliberately omit their projections: listing must not read them.
        let tr = c.db.create_trx().unwrap();
        for i in 1..=2_000 {
            tr.set(
                &identity_key(ns, &serial, b'o', 1, Uuid::from_u128(i)),
                b"{}",
            );
        }
        tr.commit().await.unwrap();
        let first_page = c
            .list_management_tasks(&serial, route, None, 1)
            .await
            .unwrap();
        let cursor = first_page.next.unwrap();
        let first_id = Uuid::parse_str(first_page.items[0]["operation"].as_str().unwrap()).unwrap();
        assert!(cursor.ends_with(first_id.as_bytes()));
        let next = c
            .list_management_tasks(&serial, route, Some(&cursor), 1)
            .await
            .unwrap();
        assert_ne!(first_page.items, next.items);
        let mut cursor = None;
        let mut count = 0;
        loop {
            let page = c
                .list_management_tasks(&serial, route, cursor.as_deref(), 7)
                .await
                .unwrap();
            count += page.items.len();
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(count, MAX_QUEUED + 1);
        c.cancel_management(&serial, route, owner, 1, pending[0].0.operation())
            .await
            .unwrap();
        let third = request(
            ns,
            &serial,
            Uuid::new_v4(),
            json!({"kind":"library-rescan"}),
        );
        let (a, b) = tokio::join!(
            c.admit_management(&serial, route, owner, &second),
            other.admit_management(&serial, route, owner, &third)
        );
        assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
        match (a, b) {
            (Ok(value), Err(CatalogError::ManagementQueueFull))
            | (Err(CatalogError::ManagementQueueFull), Ok(value)) => {
                assert_eq!(value["status"], "queued")
            }
            other => panic!("并发队列背压结果错误: {other:?}"),
        }
        // A synthetic running receipt cannot be cancelled by deleting its queue row.
        let running_op = pending[1].0.operation();
        let record = identity_key(ns, &serial, b'o', 1, running_op);
        let queue = identity_key(ns, &serial, b'q', 1, running_op);
        let mut running = pending[1].1.clone();
        running["status"] = json!("running");
        running["owner_epoch"] = json!(owner);
        let tr = c.db.create_trx().unwrap();
        write_task(&tr, &pending[1].0, &running).await.unwrap();
        tr.commit().await.unwrap();
        assert!(matches!(
            c.cancel_management(&serial, route, owner, 1, running_op)
                .await,
            Err(CatalogError::Invalid(_))
        ));
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&record, false).await.unwrap().unwrap().as_ref(),
            encode(&running)
        );
        assert_eq!(tr.get(&queue, false).await.unwrap().unwrap().as_ref(), b"");
        // Own-library queue corruption fails closed without automatic repair.
        tr.set(&queue, b"corrupt");
        tr.commit().await.unwrap();
        assert!(matches!(
            c.management_task(&serial, route, 1, running_op).await,
            Err(CatalogError::Corrupt(_))
        ));
        assert!(matches!(
            c.list_management_tasks(&serial, route, None, 100).await,
            Err(CatalogError::Corrupt(_))
        ));
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&queue, false).await.unwrap().unwrap().as_ref(),
            b"corrupt"
        );
        assert_eq!(
            tr.get(
                &identity_key(ns, foreign_serial, b'q', 1, foreign_op),
                false
            )
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
            b"foreign-corrupt"
        );
    }
}
