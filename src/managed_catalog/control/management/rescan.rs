//! Only the read-only library-rescan kind can be restarted from a running task.
//! No media mutation may use this resume rule.
use super::*;
use crate::managed_catalog::drive_ownership::recall::{ready_changer_at, require_changer};
use crate::managed_catalog::{ChangerRescanSample, DeviceClaim};

pub(crate) enum RescanAdmission {
    Accepted(Value),
    InProgress(Value),
}

fn rescan_request(
    serial: &str,
    route: ActiveLibraryRoute,
    request: &ManagementRequest,
) -> Result<()> {
    if request.value()["library"] != serial
        || request.namespace() != route.route.namespace
        || request.value()["change"]["kind"] != "library-rescan"
    {
        return Err(CatalogError::Invalid(
            "rescan请求与库、命名空间或操作类型不符",
        ));
    }
    Ok(())
}
async fn original_task(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
) -> Result<Value> {
    let task = read_task_at(
        tr,
        request.namespace(),
        serial,
        request.epoch(),
        request.operation(),
    )
    .await?
    .ok_or(CatalogError::Corrupt("已排队rescan原请求缺失"))?;
    if task["fingerprint"] != request.fingerprint() {
        return Err(CatalogError::Corrupt("rescan原请求身份不符"));
    }
    Ok(task)
}

async fn start_rescan_at(
    tr: &Transaction,
    serial: &str,
    owner: u64,
    request: &ManagementRequest,
    mut task: Value,
    changer_route: Option<ActiveLibraryRoute>,
) -> Result<Value> {
    if !matches!(task["status"].as_str(), Some("queued" | "running")) {
        return Ok(task);
    }
    if task["owner_epoch"].as_u64().is_some_and(|old| old > owner) {
        return Err(CatalogError::Corrupt("rescan执行轮次超过当前owner"));
    }
    let ns = request.namespace();
    let claim = exclusion::LibraryTaskClaim::for_request(request)?;
    if task["status"] == "queued" {
        exclusion::require_available_at(tr, ns, serial).await?;
    } else {
        claim.require_owned(tr).await?;
    }
    if let Some(route) = changer_route {
        require_changer_inventory_available(tr, ns, serial, route).await?;
    } else {
        native_device::require_library_available(tr, ns, serial).await?;
    }
    if task["status"] != "running" || task["owner_epoch"] != owner {
        task["status"] = json!("running");
        task["owner_epoch"] = json!(owner);
        write_task(tr, request, &task).await?;
        claim.acquire(tr);
    }
    Ok(task)
}

async fn finish_rescan_at(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    mut task: Value,
    claim: exclusion::LibraryTaskClaim,
    result: Value,
    failed: bool,
) -> Result<Value> {
    task["status"] = json!(if failed { "failed" } else { "succeeded" });
    task["result"] = result;
    task["completed_at_millis"] =
        json!(now().max(task["created_at_millis"].as_u64().expect("validated time")));
    write_task(tr, request, &task).await?;
    tr.clear(&identity_key(
        request.namespace(),
        serial,
        b'q',
        request.epoch(),
        request.operation(),
    ));
    claim.release(tr);
    Ok(task)
}

pub(in crate::managed_catalog) async fn require_changer_inflight_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DeviceClaim,
) -> Result<()> {
    // Queued requests admitted before release are part of its drain. No new
    // scan can start once the release has sealed the device scope.
    if !handoff::drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    handoff::drive::require_unsealed(tr, ns, serial).await?;
    require_changer(tr, ns, serial, claim).await
}

async fn require_changer_inventory_available(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<()> {
    match native_device::require_library_available(tr, ns, serial).await {
        Ok(()) => return Ok(()),
        Err(CatalogError::PoolBusy) => {}
        Err(error) => return Err(error),
    }
    let Some(import) = moves::pending_at(tr, ns, serial).await? else {
        return Err(CatalogError::PoolBusy);
    };
    if !tape_import::loaded_for_inventory_at(tr, route, &import).await?
        && !native_device::registered_loaded_task_at(tr, route, &import).await?
    {
        return Err(CatalogError::PoolBusy);
    }
    reclaim::require_media_idle_at(tr, ns, serial).await?;
    reclaim::require_layout_idle_at(tr, ns, serial).await?;
    if automatic_media::pending_at(tr, ns, serial).await?.is_some()
        || crate::managed_catalog::drive_ownership::recall::pending(tr, ns, serial)
            .await?
            .is_some()
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

async fn next_rescan_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Option<(ManagementRequest, Value)>> {
    if let Some(current) = exclusion::current_at(tr, ns, serial).await? {
        if current["kind"] != "library-rescan" {
            return Ok(None);
        }
        let epoch = current["epoch"].as_u64().expect("validated epoch");
        let operation =
            Uuid::parse_str(current["operation"].as_str().expect("validated operation"))
                .expect("validated UUID");
        let (request, task) = task_for_identity(tr, serial, ns, epoch, operation).await?;
        if task["status"] != "running" || task["fingerprint"] != current["fingerprint"] {
            return Err(CatalogError::Corrupt("重扫互斥与原任务不符"));
        }
        return Ok(Some((request, task)));
    }
    if let Some(task) = moves::pending_at(tr, ns, serial).await?
        && !tape_import::loaded_for_inventory_at(tr, route, &task).await?
        && !native_device::registered_loaded_task_at(tr, route, &task).await?
    {
        return Ok(None);
    }
    queued_changer_task_at(tr, ns, serial, "library-rescan").await
}

pub(in crate::managed_catalog) async fn queued_changer_task_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    kind: &str,
) -> Result<Option<(ManagementRequest, Value)>> {
    let prefix = library_prefix(ns, serial, b'q');
    let page = read_page(tr, &prefix, None, MAX_QUEUED, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("管理队列超过上限"));
    }
    let mut skipped_children = false;
    for (key, raw) in page.items {
        if key.len() != prefix.len() + 24 || !raw.is_empty() {
            return Err(CatalogError::Corrupt("管理队列索引编码"));
        }
        let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        let (request, task) = task_for_identity(tr, serial, ns, epoch, operation).await?;
        if request.value()["change"]["kind"] == kind {
            // Preserve ordinary MOVE order. At the first batch child, pick
            // the earliest eligible child, or continue to a non-batch MOVE.
            if kind == "media-move"
                && shared_ie::is_drive_return(tr, ns, serial, epoch, operation).await?
            {
                if !skipped_children {
                    if let Some(child) = shared_ie::queued_child_at(tr, ns, serial).await? {
                        return task_for_identity(tr, serial, ns, child.epoch(), child.operation())
                            .await
                            .map(Some);
                    }
                    skipped_children = true;
                }
                continue;
            }
            return Ok(Some((request, task)));
        }
    }
    Ok(None)
}

async fn queued_rescan_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    page: &Page<(Vec<u8>, Vec<u8>)>,
) -> Result<Option<Value>> {
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("管理队列超过上限"));
    }
    let prefix = library_prefix(ns, serial, b'q');
    let window = window(tr, ns).await?;
    // The non-snapshot queue range protects membership and capacity. A task's
    // request is immutable while queued or running, so unrelated status writes
    // do not need to conflict with rescan admission.
    for batch in page.items.chunks(16) {
        let mut reads = Vec::with_capacity(batch.len());
        for (key, raw) in batch {
            if key.len() != prefix.len() + 24 || !raw.is_empty() {
                return Err(CatalogError::Corrupt("管理队列索引编码"));
            }
            let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
            let operation = uuid_from(&key[prefix.len() + 8..])?;
            require_retained(window, epoch, operation)?;
            // FDB starts the point read when get() is called.
            let receipt = tr.get(&identity_key(ns, serial, b'o', epoch, operation), true);
            reads.push((epoch, operation, receipt));
        }
        for (epoch, operation, receipt) in reads {
            let raw = receipt
                .await?
                .ok_or(CatalogError::Corrupt("管理队列存在孤立请求"))?;
            let value = task(&raw, serial, ns, epoch, operation)?;
            if !matches!(value["status"].as_str(), Some("queued" | "running")) {
                return Err(CatalogError::Corrupt("管理回执与排队索引不符"));
            }
            if value["request"]["change"]["kind"] == "library-rescan" {
                let (_, verified) = task_for_identity(tr, serial, ns, epoch, operation).await?;
                return Ok(Some(verified));
            }
        }
    }
    Ok(None)
}

impl ManagedCatalog {
    pub(crate) async fn admit_changer_rescan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
    ) -> Result<RescanAdmission> {
        rescan_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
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
                            return Ok(RescanAdmission::Accepted(saved));
                        }
                        // The queue entry survives the transition to running and
                        // is cleared atomically on completion or cancellation.
                        let queued = queued_page_at(&tr, ns, serial).await?;
                        if let Some(task) = queued_rescan_at(&tr, ns, serial, &queued).await? {
                            return Ok(RescanAdmission::InProgress(task));
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        if ready_changer_at(&tr, ns, serial).await?.is_none() {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if request.epoch() != window(&tr, ns).await?.accepting {
                            return Err(CatalogError::Invalid("管理请求代次已关闭"));
                        }
                        enqueue_visible_task_at(&tr, serial, request, queued.items.len())
                            .await
                            .map(RescanAdmission::Accepted)
                            .map_err(notifications::atomic_error)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn cancel_drive_management(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        epoch: u64,
        operation: Uuid,
    ) -> Result<Value> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
                        require_ordinary_task(&tr, ns, serial, epoch, operation).await?;
                        let (request, task) =
                            task_for_identity(&tr, serial, ns, epoch, operation).await?;
                        let kind = request.value()["change"]["kind"].as_str();
                        if !matches!(
                            kind,
                            Some(
                                "library-rescan"
                                    | "media-move"
                                    | "media-reclaim"
                                    | "media-import"
                                    | "media-assign"
                                    | "media-unassign"
                                    | "media-validate"
                                    | "media-online"
                                    | "pool"
                                    | "pool-delete"
                                    | "tape"
                                    | "drive"
                            )
                        ) {
                            return Err(CatalogError::Invalid("原操作须由对应设备执行器处理"));
                        }
                        match task["status"].as_str() {
                            Some("running")
                                if matches!(
                                    kind,
                                    Some(
                                        "media-import"
                                            | "media-unassign"
                                            | "media-validate"
                                            | "media-online"
                                    )
                                ) =>
                            {
                                return extensions::cancel_running(&tr, serial, route, &task).await;
                            }
                            Some("running") if kind == Some("media-reclaim") => {
                                let claim = ready_changer_at(&tr, ns, serial)
                                    .await?
                                    .ok_or(CatalogError::OwnerFenced)?;
                                require_changer_inflight_at(&tr, ns, serial, claim).await?;
                                let owner = task["owner_epoch"]
                                    .as_u64()
                                    .ok_or(CatalogError::Corrupt("回收运行回执缺少执行代次"))?;
                                return reclaim::cancel_reserved_management_at(
                                    &tr, serial, route, owner, &task,
                                )
                                .await
                                .map_err(notifications::atomic_error);
                            }
                            Some("running") => {
                                return Err(CatalogError::Invalid(
                                    "执行中的机械手任务须等待原回执",
                                ));
                            }
                            Some("queued")
                                if matches!(
                                    kind,
                                    Some(
                                        "library-rescan"
                                            | "media-move"
                                            | "media-reclaim"
                                            | "media-import"
                                            | "media-assign"
                                    )
                                ) =>
                            {
                                ()
                            }
                            Some("queued") => {
                                return Err(CatalogError::Corrupt("元数据任务缺少原子终态"));
                            }

                            _ => return Ok(task),
                        }
                        if matches!(kind, Some("media-move" | "media-import" | "media-assign")) {
                            let _ = selected_pool::original_tape_at(&tr, &request).await?;
                        }
                        let claim = ready_changer_at(&tr, ns, serial)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        cancel_queued_at(&tr, serial, claim.round, &request, task)
                            .await
                            .map_err(notifications::atomic_error)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn begin_next_changer_rescan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<Option<ManagementRequest>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Ok(None);
                        }
                        // A sealed release has already drained the queue, so leave it to the release actor.
                        let Some((request, task)) = next_rescan_at(&tr, ns, serial, route).await?
                        else {
                            return Ok(None);
                        };
                        require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        rescan_request(serial, route, &request)?;
                        start_rescan_at(&tr, serial, claim.round, &request, task, Some(route))
                            .await?;
                        Ok(Some(request))
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn complete_changer_rescan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        sample: &ChangerRescanSample,
    ) -> Result<Value> {
        rescan_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let task = original_task(&tr, serial, request).await?;
                        if matches!(
                            task["status"].as_str(),
                            Some("succeeded" | "failed" | "cancelled")
                        ) {
                            return Ok(task);
                        }
                        require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        if task["status"] != "running" || task["owner_epoch"] != claim.round {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let task_claim = exclusion::LibraryTaskClaim::for_request(request)?;
                        task_claim.require_owned(&tr).await?;
                        let publication = async {
                            let result = library_observations::commit_changer_rescan_at(
                                &tr, ns, serial, claim, sample,
                            )
                            .await?;
                            finish_rescan_at(
                                &tr,
                                serial,
                                request,
                                task,
                                task_claim,
                                result,
                                matches!(sample, ChangerRescanSample::Failed { .. }),
                            )
                            .await
                        }
                        .await;
                        publication.map_err(notifications::atomic_error)
                    }
                    .await,
                )
            })
            .await?
    }

    /// Confirm running before a device read. A new owner may resume this exact
    /// read-only request; an existing terminal receipt is returned unchanged.
    pub async fn begin_library_rescan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
    ) -> Result<Value> {
        rescan_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        routing::require_runtime_active_owner(&tr, serial, route, owner).await?;
                        let task = original_task(&tr, serial, request).await?;
                        start_rescan_at(&tr, serial, owner, request, task, None).await
                    }
                    .await,
                )
            })
            .await?
    }
    /// Derive a final receipt only from the original, confirmed inventory and
    /// monitor. The actor pauses new samples until this acknowledgement is known.
    pub async fn complete_library_rescan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        captured_at: &str,
        error: Option<&str>,
    ) -> Result<Value> {
        rescan_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_runtime_active_owner(&tr, serial, route, owner)
                            .await?;
                        let task = original_task(&tr, serial, request).await?;
                        if matches!(
                            task["status"].as_str(),
                            Some("succeeded" | "failed" | "cancelled")
                        ) {
                            return Ok(task);
                        }
                        if task["status"] != "running" || task["owner_epoch"] != owner {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let claim = exclusion::LibraryTaskClaim::for_request(request)?;
                        claim.require_owned(&tr).await?;
                        let result = library_observations::rescan_result_at(
                            &tr,
                            ns,
                            serial,
                            owner,
                            captured_at,
                            error,
                        )
                        .await?;
                        finish_rescan_at(&tr, serial, request, task, claim, result, error.is_some())
                            .await
                    }
                    .await,
                )
            })
            .await?
    }
}
