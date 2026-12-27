//! Assignment owns the same mechanical exclusion as moves; formatting is never replayed here.
use super::super::tape_import::MediaActor;
use super::*;
mod drive;
mod plan;
pub use plan::{AssignExecution, AssignPhase, AssignPlan};

// Global exclusion precedes formatting on any library. Successful claims are
// retained: retiring placement does not make a historical UUID reusable.
fn volume_claim_key(request: &ManagementRequest) -> Vec<u8> {
    let volume = Uuid::parse_str(
        request.value()["change"]["volume"]
            .as_str()
            .expect("volume"),
    )
    .expect("validated volume");
    let mut out = key(b'5');
    out.extend_from_slice(volume.as_bytes());
    out
}
fn volume_claim(request: &ManagementRequest) -> Vec<u8> {
    encode(
        &json!({"namespace":request.namespace().to_string(),"library":request.value()["library"],"epoch":request.epoch(),"operation":request.operation().to_string(),"fingerprint":request.fingerprint()}),
    )
}

pub(super) fn validate_execution(task: &Value, request: &ManagementRequest) -> Result<()> {
    if request.value()["change"]["kind"] != "media-assign" {
        return Ok(());
    }
    if matches!(task["status"].as_str(), Some("queued" | "cancelled")) {
        return if task["execution"].is_null() {
            Ok(())
        } else {
            Err(CatalogError::Corrupt("未开始分配任务包含执行计划"))
        };
    }
    if task["status"] == "failed" && task["execution"].is_null() {
        return Ok(());
    }
    let execution = AssignExecution::parse(task["execution"].clone(), request)?;
    if (task["status"] == "succeeded") != (execution.phase == AssignPhase::Confirmed)
        || (task["status"] == "failed" && execution.phase != AssignPhase::Inspecting)
    {
        return Err(CatalogError::Corrupt("分配任务状态与执行阶段不符"));
    }
    Ok(())
}
fn require_request(
    serial: &str,
    route: ActiveLibraryRoute,
    request: &ManagementRequest,
) -> Result<()> {
    if request.value()["library"] != serial
        || request.namespace() != route.route.namespace
        || request.value()["change"]["kind"] != "media-assign"
    {
        return Err(CatalogError::Invalid("分配请求与带库、命名空间或类型不符"));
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
    .ok_or(CatalogError::Corrupt("分配原任务缺失"))?;
    if task["fingerprint"] != request.fingerprint() {
        return Err(CatalogError::Corrupt("分配原请求指纹不符"));
    }
    Ok(task)
}
async fn eligible(
    tr: &Transaction,
    serial: &str,
    request: &ManagementRequest,
    plan: &AssignPlan,
) -> Result<()> {
    let change = &request.value()["change"];
    moves::onboard_homes::require_returned_at(tr, request.namespace(), serial, &plan.barcode)
        .await?;
    let pool_id = Uuid::parse_str(change["pool"].as_str().expect("pool")).expect("validated pool");
    let raw = tr
        .get(&pool_key(request.namespace(), pool_id), false)
        .await?
        .ok_or(CatalogError::Invalid("原分配池不存在"))?;
    let pool = decode_pool(pool_id, &raw)?;
    require_pool_library(tr, request.namespace(), pool_id, serial).await?;
    active_pools::require_indexes(tr, request.namespace(), &pool).await?;
    logical_libraries::recheck_mechanical_locations(
        tr,
        request.namespace(),
        serial,
        request,
        &[&plan.source, &plan.drive],
        Some(plan.home_address),
    )
    .await?;
    if pool.revision != plan.pool_revision {
        return Err(CatalogError::Invalid("原池策略修订号已改变"));
    }
    if pool.policy.media_restriction != "none"
        && !plan.barcode.ends_with(&pool.policy.media_restriction)
    {
        return Err(CatalogError::Invalid("条码与原池介质类型限制不符"));
    }
    if ManagedCatalog::verified_assignment(tr, serial, &plan.barcode)
        .await?
        .is_some()
    {
        return Err(CatalogError::Invalid("分配仅支持未分配磁带，请核对原归属"));
    }
    let volume =
        Uuid::parse_str(change["volume"].as_str().expect("volume")).expect("validated volume");
    if tr
        .get(&volume_claim_key(request), false)
        .await?
        .is_some_and(|raw| raw.as_ref() != volume_claim(request))
    {
        return Err(CatalogError::Invalid(
            "原计划的新卷UUID已由其他分配请求保留",
        ));
    }
    let mut scans = key(b'G');
    scans.extend_from_slice(volume.as_bytes());
    if !read_page(tr, &scans, None, 1, false)
        .await?
        .items
        .is_empty()
    {
        return Err(CatalogError::Invalid(
            "新卷UUID包含历史扫描，不能复用格式化身份",
        ));
    }
    for key in [
        placement_key(volume),
        ready_volume_key(volume),
        reconcile_volume_key(volume),
    ] {
        if tr.get(&key, false).await?.is_some() {
            return Err(CatalogError::Invalid("原计划的新卷UUID已被使用"));
        }
    }
    Ok(())
}
async fn owned(
    tr: &Transaction,
    serial: &str,
    ns: Uuid,
    owner: u64,
    request: &ManagementRequest,
) -> Result<(Value, AssignExecution)> {
    let task = moves::require_gate(tr, ns, serial, request).await?;
    if task["owner_epoch"] != owner {
        return Err(CatalogError::OwnerFenced);
    }
    if tr.get(&volume_claim_key(request), false).await?.as_deref()
        != Some(volume_claim(request).as_slice())
    {
        return Err(CatalogError::Corrupt("分配原卷UUID保留记录缺失或身份不符"));
    }
    let execution = AssignExecution::parse(task["execution"].clone(), request)?;
    Ok((task, execution))
}
fn finish(tr: &Transaction, serial: &str, request: &ManagementRequest) {
    tr.clear(&identity_key(
        request.namespace(),
        serial,
        b'q',
        request.epoch(),
        request.operation(),
    ));
    tr.clear(&native_device::library_gate(request.namespace(), serial));
}
struct AssignScope<'a> {
    serial: &'a str,
    route: ActiveLibraryRoute,
    owner: u64,
    actor: MediaActor,
}

#[derive(Clone, Copy)]
enum AssignInventory<'a> {
    Published(&'a str),
    Changer(DeviceClaim, &'a Value),
}

impl ManagedCatalog {
    /// Acknowledge an immutable plan before loading or formatting. Taking over
    /// adopts it for diagnosis as well as recovery; it grants no replay permission.
    pub async fn prepare_media_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        plan: &AssignPlan,
    ) -> Result<Value> {
        self.prepare_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Library,
            },
            request,
            plan,
        )
        .await
    }

    async fn prepare_assign(
        &self,
        scope: AssignScope<'_>,
        request: &ManagementRequest,
        plan: &AssignPlan,
    ) -> Result<Value> {
        let AssignScope {
            serial,
            route,
            owner,
            actor,
        } = scope;
        let actor = &actor;
        require_request(serial, route, request)?;
        plan.matches(request)?;
        self.db.run(|tr, _| async move {
            requests::retry_result(async {
                let ns = actor.require(&tr, serial, route, owner).await?;
                let mut task = original(&tr, serial, request).await?;
                if !matches!(task["status"].as_str(), Some("queued" | "running")) { return Ok(task); }
                if task["status"] == "running" {
                    moves::require_gate(&tr, ns, serial, request).await?;
                    let saved = AssignExecution::parse(task["execution"].clone(), request)?;
                    if saved.plan != *plan || task["owner_epoch"].as_u64().is_none_or(|e| e > owner) {
                        return Err(CatalogError::Corrupt("分配原计划或owner轮次被替换"));
                    }
                    task["owner_epoch"] = json!(owner);
                } else {
                    if !matches!(actor, MediaActor::Library)
                        && exclusion::current_at(&tr, ns, serial).await?.is_some() {
                        return Err(CatalogError::PoolBusy);
                    }
                    eligible(&tr, serial, request, plan).await?;
                    logical_libraries::require_plan_capacity(&tr, serial, request, &[&plan.source, &plan.drive], Some(plan.home_address)).await?;
                    native_device::require_library_available(&tr, ns, serial).await?;
                    tr.set(&volume_claim_key(request),&volume_claim(request));
                    task["status"] = json!("running");
                    task["owner_epoch"] = json!(owner);
                    task["execution"] = AssignExecution { version:1, plan:plan.clone(), phase:AssignPhase::Prepared, error:None, command:None }.value();
                    tr.set(&native_device::library_gate(ns, serial), &encode(&json!({"version":1,"epoch":request.epoch(),"operation":request.operation().to_string(),"fingerprint":request.fingerprint()})));
                }
                write_task(&tr, request, &task).await?;
                Ok(task)
            }.await.map_err(notifications::atomic_error))
        }).await?
    }
    /// Persist command intent and recheck pinned pool/assignment before every stage.
    pub async fn stage_media_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        next: AssignPhase,
    ) -> Result<Value> {
        self.stage_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Library,
            },
            request,
            next,
            None,
        )
        .await
        .map(|(task, _)| task)
    }

    async fn stage_assign(
        &self,
        scope: AssignScope<'_>,
        request: &ManagementRequest,
        next: AssignPhase,
        command: Option<Uuid>,
    ) -> Result<(Value, bool)> {
        let AssignScope {
            serial,
            route,
            owner,
            actor,
        } = scope;
        let actor = &actor;
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = actor.require(&tr, serial, route, owner).await?;
                        let (mut task, mut execution) =
                            owned(&tr, serial, ns, owner, request).await?;
                        drive::require_actor_stage(&tr, ns, serial, actor, &execution, next)
                            .await?;
                        eligible(&tr, serial, request, &execution.plan).await?;
                        let valid = next == execution.phase
                            || matches!(
                                (execution.phase, next),
                                (
                                    AssignPhase::Prepared,
                                    AssignPhase::Moving | AssignPhase::Threading
                                ) | (AssignPhase::Moving, AssignPhase::Threading)
                                    | (AssignPhase::Threading, AssignPhase::Inspecting)
                                    | (AssignPhase::Inspecting, AssignPhase::Formatting)
                            );
                        if !valid
                            || matches!(next, AssignPhase::Prepared | AssignPhase::Confirmed)
                            || next == AssignPhase::Moving
                                && execution.plan.source == execution.plan.drive
                            || execution.phase == AssignPhase::Prepared
                                && next == AssignPhase::Threading
                                && execution.plan.source.kind != MoveLocationKind::Drive
                        {
                            return Err(CatalogError::Invalid("分配阶段不能回退或跳过检查点"));
                        }
                        let new_stage = next != execution.phase;
                        if !matches!(actor, MediaActor::Library)
                            && !new_stage
                            && (next != AssignPhase::Threading
                                || execution.command.is_some()
                                || command.is_none())
                        {
                            return Ok((task, command.is_some() && execution.command == command));
                        }
                        logical_libraries::note_mechanical_observation_stale(&tr, ns, serial);
                        execution.phase = next;
                        execution.command = command;
                        execution.error = None;
                        task["execution"] = execution.value();
                        write_task(&tr, request, &task).await?;
                        Ok((task, true))
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
    pub async fn defer_media_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        self.defer_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Library,
            },
            request,
            detail,
        )
        .await
    }

    async fn defer_assign(
        &self,
        scope: AssignScope<'_>,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        let AssignScope {
            serial,
            route,
            owner,
            actor,
        } = scope;
        let actor = &actor;
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("分配诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = actor.require(&tr, serial, route, owner).await?;
                        let (mut task, mut execution) =
                            owned(&tr, serial, ns, owner, request).await?;
                        execution.error = Some(detail.into());
                        task["execution"] = execution.value();
                        write_task(&tr, request, &task).await?;
                        Ok(task)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
    /// Reject only before formatting, after the device actor has confirmed there
    /// is no command in flight. A formatting result can never use this cleanup.
    pub async fn reject_media_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        self.reject_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Library,
            },
            request,
            detail,
        )
        .await
    }

    async fn reject_assign(
        &self,
        scope: AssignScope<'_>,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        let AssignScope {
            serial,
            route,
            owner,
            actor,
        } = scope;
        let actor = &actor;
        require_request(serial, route, request)?;
        if detail.is_empty() || detail.len() > 2048 {
            return Err(CatalogError::Invalid("分配拒绝诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = actor.require(&tr, serial, route, owner).await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            return Ok(task);
                        }
                        let effects = if task["status"] == "running" {
                            let (_, execution) = owned(&tr, serial, ns, owner, request).await?;
                            if execution.phase != AssignPhase::Inspecting {
                                return Err(CatalogError::Invalid(
                                    "设备副作用尚未确认，不能清理分配任务",
                                ));
                            }
                            finish(&tr, serial, request);
                            tr.clear(&volume_claim_key(request));
                            "loaded_not_formatted"
                        } else {
                            if moves::pending_at(&tr, ns, serial).await?.is_some_and(|t| {
                                t["epoch"] == request.epoch()
                                    && t["operation"] == request.operation().to_string()
                            }) {
                                return Err(CatalogError::Corrupt("未开始分配任务意外持有gate"));
                            }
                            tr.clear(&identity_key(
                                ns,
                                serial,
                                b'q',
                                request.epoch(),
                                request.operation(),
                            ));
                            "not_started"
                        };
                        task["status"] = json!("failed");
                        task["owner_epoch"] = json!(owner);
                        task["result"] = json!({"error":detail,"effects":effects});
                        task["completed_at_millis"] =
                            json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                        write_task(&tr, request, &task).await?;
                        Ok(task)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
    /// Publish the exact captured empty baseline with assignment and the original
    /// terminal receipt. Nothing is writable before this transaction commits.
    pub async fn complete_media_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
        request: &ManagementRequest,
        source: &TapeImportSource,
        captured_at: &str,
    ) -> Result<Value> {
        self.complete_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Library,
            },
            request,
            source,
            AssignInventory::Published(captured_at),
        )
        .await
    }

    async fn complete_assign(
        &self,
        scope: AssignScope<'_>,
        request: &ManagementRequest,
        source: &TapeImportSource,
        observation: AssignInventory<'_>,
    ) -> Result<Value> {
        let AssignScope {
            serial,
            route,
            owner,
            actor,
        } = scope;
        let actor = &actor;
        require_request(serial, route, request)?;
        let volume = Uuid::parse_str(
            request.value()["change"]["volume"]
                .as_str()
                .expect("volume"),
        )
        .expect("validated volume");
        let head = source.identity.head();
        let index: ActiveIndexIdentity = head.into();
        if source.files != 0 || source.paths != 0 || !source.identity.predecessors().is_empty() {
            return Err(CatalogError::Invalid(
                "分配基线必须是完整且无文件的真实索引来源",
            ));
        }
        if index.volume_uuid != volume
            || index.generation != 1
            || index.incremental
            || index.location.partition != crate::ltfs::label::PART_DATA
            || index.location.start_block != crate::ltfs::volume::FIRST_INDEX_BLOCK
        {
            return Err(CatalogError::Invalid("分配完成卷身份或初代索引位置不符"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = actor.require(&tr, serial, route, owner).await?;
                        let mut task = original(&tr, serial, request).await?;
                        if !matches!(task["status"].as_str(), Some("queued" | "running")) {
                            if task["status"] == "succeeded"
                                && task["result"]["source"] != tape_import::source_value(source)
                            {
                                return Err(CatalogError::Invalid("分配成功回执与原索引来源不符"));
                            }
                            return Ok(task);
                        }
                        let (_, mut execution) = owned(&tr, serial, ns, owner, request).await?;
                        if execution.phase != AssignPhase::Formatting {
                            return Err(CatalogError::Invalid("分配尚未到达格式化确认阶段"));
                        }
                        eligible(&tr, serial, request, &execution.plan).await?;
                        let (mut result, inventory) = match observation {
                            AssignInventory::Published(captured_at) => {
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
                                (
                                    result,
                                    inventory
                                        .ok_or(CatalogError::Corrupt("分配完成缺少库存确认"))?,
                                )
                            }
                            AssignInventory::Changer(claim, value) => {
                                let result = library_observations::commit_changer_inventory_at(
                                    &tr, ns, serial, claim, value,
                                )
                                .await?;
                                (result, value.clone())
                            }
                        };
                        let drive = &execution.plan.drive;
                        if !inventory["drives"].as_array().is_some_and(|rows| {
                            rows.iter().any(|d| {
                                d["address"] == drive.address
                                    && d["serial"].as_str() == drive.drive_serial.as_deref()
                                    && d["barcode"] == execution.plan.barcode
                            })
                        }) {
                            return Err(CatalogError::Invalid("格式化完成未由原驱动器库存确认"));
                        }
                        let pool_id = Uuid::parse_str(
                            request.value()["change"]["pool"].as_str().expect("pool"),
                        )
                        .expect("pool");
                        let placement = VolumePlacement {
                            volume_id: volume,
                            namespace: ns,
                            pool_id,
                            library_serial: serial.into(),
                            barcode: execution.plan.barcode.clone(),
                        };
                        let scan = VolumeScan {
                            generation: index.generation,
                            id: request.operation(),
                        };
                        for key in [
                            scan_key(volume, scan.id),
                            source_key(volume, scan.id),
                            tape_import::assigned_base_key(ns, volume),
                        ] {
                            if tr.get(&key, false).await?.is_some() {
                                return Err(CatalogError::Corrupt("分配基线目标已存在"));
                            }
                        }
                        let revision = source_revision(&tr, ns)
                            .await?
                            .checked_add(1)
                            .ok_or(CatalogError::Corrupt("分配来源修订号溢出"))?;
                        tr.set(&placement_key(volume), &encode_placement(&placement));
                        tr.set(&barcode_key(serial, &placement.barcode), volume.as_bytes());
                        tr.set(
                            &assignment_key(serial, &placement.barcode),
                            &encode_assignment(ns, pool_id, Some(volume)),
                        );
                        tr.set(
                            &namespace_assignment_key(ns, pool_id, serial, &placement.barcode),
                            &encode_namespace_assignment(serial, &placement.barcode),
                        );
                        tr.set(
                            &ready_volume_key(volume),
                            &encode_ready_volume(scan, serial),
                        );
                        tr.set(
                            &scan_key(volume, scan.id),
                            &encode_scan_manifest(scan, serial, ScanState::Ready),
                        );
                        tr.set(
                            &source_key(volume, scan.id),
                            &index_evidence::encode_source(&source.identity, source.files),
                        );
                        tr.set(&source_revision_key(ns), &revision.to_be_bytes());
                        tr.set(&tape_import::assigned_base_key(ns, volume), b"/");
                        tr.clear(&unavailable_volume_key(ns, volume));
                        result["barcode"] = json!(placement.barcode);
                        result["pool"] = json!(pool_id.to_string());
                        result["volume"] = json!(volume.to_string());
                        result["index_imported"] = json!(true);
                        result["source"] = tape_import::source_value(source);
                        result["index_sha256"] = json!(
                            index
                                .sha256
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<String>()
                        );
                        task["status"] = json!("succeeded");
                        task["result"] = result;
                        task["completed_at_millis"] =
                            json!(now().max(task["created_at_millis"].as_u64().expect("time")));
                        execution.phase = AssignPhase::Confirmed;
                        execution.error = None;
                        execution.command = None;
                        task["execution"] = execution.value();
                        write_task(&tr, request, &task).await?;
                        native_device::record_native_assign_home_at(
                            &tr,
                            request,
                            volume,
                            execution.plan.home_address,
                        );
                        if matches!(observation, AssignInventory::Changer(_, _)) {
                            drive::publish_assigned_drive_at(
                                &tr,
                                ns,
                                serial,
                                request,
                                &execution.plan,
                                source,
                            )
                            .await?;
                        }
                        finish(&tr, serial, request);
                        namespace_visibility::publish(&tr, ns);
                        notifications::tape_changed_at(
                            &tr,
                            ns,
                            serial,
                            &execution.plan.barcode,
                            "assign_completed",
                        )
                        .await?;
                        Ok(task)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[cfg(test)]
mod tests;
