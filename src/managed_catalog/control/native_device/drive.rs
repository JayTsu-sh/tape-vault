use super::super::drive_ownership::{self, Phase};
use super::management::{handoff::drive, rescan};
use super::*;

pub(super) async fn require_task_authority(
    tr: &Transaction,
    task: &NativeDeviceTask,
    owner: u64,
) -> Result<Uuid> {
    let serial = task.serial();
    let route = task.route;
    let MediaActor::Drive {
        serial: drive_serial,
        claim,
    } = &task.actor
    else {
        return task.actor.require(tr, serial, route, owner).await;
    };
    let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
    if !drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    drive::require_unsealed(tr, ns, serial).await?;
    let volume = task.request.value()["change"]["volume"]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok());
    if !drive_ownership::current(tr, &drive_ownership::owner_key(ns, serial, drive_serial))
        .await?
        .is_some_and(|record| {
            record.claim == *claim
                && match record.phase {
                    Phase::Idle => true,
                    Phase::Reading { volume: loaded }
                    | Phase::Inspecting { volume: loaded }
                    | Phase::Draining { volume: loaded } => Some(loaded) == volume,
                    Phase::Fencing { .. } | Phase::UnassignedLoaded => false,
                }
        })
    {
        return Err(CatalogError::OwnerFenced);
    }
    let policy = management::extensions::settings(tr, ns, drive_serial).await?;
    if policy["enabled"] != true
        || !policy["role"]
            .as_str()
            .is_some_and(|role| role.contains('r'))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(ns)
}

impl ManagedCatalog {
    pub(crate) async fn admit_drive_device_management(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
    ) -> Result<Value> {
        let kind = request.value()["change"]["kind"].as_str();
        if request.value()["library"] != serial
            || request.namespace() != route.route.namespace
            || !matches!(
                kind,
                Some("media-unassign" | "media-online" | "media-validate")
            )
        {
            return Err(CatalogError::Invalid("设备维护请求与带库或命名空间不符"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(saved) = management::read_task_at(
                            &tr,
                            ns,
                            serial,
                            request.epoch(),
                            request.operation(),
                        )
                        .await?
                        {
                            if saved["fingerprint"] != request.fingerprint() {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(saved);
                        }
                        drive::require_admitting(&tr, ns, serial).await?;
                        if drive_ownership::recall::ready_changer_at(&tr, ns, serial)
                            .await?
                            .is_none()
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if request.epoch() != management::window(&tr, ns).await?.accepting {
                            return Err(CatalogError::Invalid("管理请求代次已关闭"));
                        }
                        let barcode = request.value()["change"]["barcode"]
                            .as_str()
                            .expect("barcode");
                        selected_pool::require_tape_available(&tr, ns, serial, barcode).await?;
                        logical_libraries::require_business_scope_at(
                            &tr,
                            ns,
                            serial,
                            request.logical_library(),
                        )
                        .await?;
                        logical_libraries::mechanical_resources_at(&tr, ns, serial, request)
                            .await?;
                        management::enqueue_at(&tr, serial, request).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn next_changer_device_task(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        drives: &[String],
    ) -> Result<Option<NativeDeviceTask>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let request = if let Some(task) = management::moves::pending_at(&tr, ns, serial).await? {
            let current = matches!(
                task["request"]["change"]["kind"].as_str(),
                Some("media-unassign" | "media-online" | "media-validate")
            );
            if registered_loaded_task_at(&tr, route, &task).await?
                && management::exclusion::current_at(&tr, ns, serial)
                    .await?
                    .is_none()
                && drive_ownership::recall::pending(&tr, ns, serial)
                    .await?
                    .is_none()
            {
                let mut ready = None;
                for drive in drives {
                    let Some(receipt) = loaded_device_task_at(&tr, route, serial, drive).await?
                    else {
                        continue;
                    };
                    if !matches!(
                        receipt["request"]["change"]["kind"].as_str(),
                        Some("media-online" | "media-validate")
                    ) {
                        continue;
                    }
                    let candidate = NativeDeviceTask {
                        request: ManagementRequest::parse(receipt["request"].clone())?,
                        route,
                        actor: MediaActor::Changer(claim),
                    };
                    let state = task_progress(&tr, &receipt).await?;
                    let current_proof = if let Some(proof) = proof_at(&tr, &candidate).await? {
                        drive_ownership::current(
                            &tr,
                            &drive_ownership::owner_key(ns, serial, drive),
                        )
                        .await?
                        .is_some_and(|record| record.claim == proof.claim)
                    } else {
                        false
                    };
                    if state["phase"] == "verified"
                        || state["cancel_requested"] == true
                        || current_proof
                    {
                        ready = Some(candidate.request);
                        break;
                    }
                }
                if let Some(request) = ready {
                    request
                } else if let Some(request) = tape_import::next_parallel_task_at(
                    &tr,
                    ns,
                    serial,
                    route,
                    drives,
                    &["media-validate", "media-online"],
                )
                .await?
                {
                    request
                } else if current {
                    ManagementRequest::parse(task["request"].clone())?
                } else {
                    return Ok(None);
                }
            } else if current {
                ManagementRequest::parse(task["request"].clone())?
            } else {
                return Ok(None);
            }
        } else {
            match management::exclusion::require_available_at(&tr, ns, serial).await {
                Err(CatalogError::PoolBusy) => return Ok(None),
                other => other?,
            }
            if drive_ownership::recall::pending(&tr, ns, serial)
                .await?
                .is_some()
            {
                return Ok(None);
            }
            let mut next = None;
            for kind in ["media-unassign", "media-validate", "media-online"] {
                if let Some((request, _)) =
                    rescan::queued_changer_task_at(&tr, ns, serial, kind).await?
                {
                    next = Some(request);
                    break;
                }
            }
            let Some(request) = next else {
                return Ok(None);
            };
            request
        };
        self.start_device_task_in(
            serial,
            route,
            claim.round,
            request.epoch(),
            request.operation(),
            MediaActor::Changer(claim),
        )
        .await
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceProof {
    claim: DeviceClaim,
    validation: Value,
    error: Option<String>,
}

fn task_step(task: &NativeDeviceTask, step: u8) -> Vec<u8> {
    let mut key = task.journal();
    key.push(step);
    key
}

pub(super) fn request_volume(task: &NativeDeviceTask) -> Uuid {
    Uuid::parse_str(
        task.request.value()["change"]["volume"]
            .as_str()
            .expect("volume"),
    )
    .expect("validated UUID")
}

pub(super) fn clear_task_steps_at(tr: &Transaction, task: &NativeDeviceTask) {
    for step in [b'm', b'l', b'p', b'r', b'u'] {
        tr.clear(&task_step(task, step));
    }
}

async fn proof_at(tr: &Transaction, task: &NativeDeviceTask) -> Result<Option<DeviceProof>> {
    tr.get(&task_step(task, b'p'), false)
        .await?
        .map(|raw| {
            serde_json::from_slice(&raw)
                .map_err(|_| CatalogError::Corrupt("驱动器原卷验证证明损坏"))
        })
        .transpose()
}

pub(super) async fn publish_device_result_at(
    tr: &Transaction,
    task: &NativeDeviceTask,
    state: &Value,
) -> Result<()> {
    if task.kind() == "media-unassign" {
        return settle_unassign_drive(tr, task, state).await;
    }
    let proof = proof_at(tr, task).await?.ok_or(CatalogError::Incomplete)?;
    if proof.error.is_some() || state["observation"]["validation"] != proof.validation {
        return Err(CatalogError::Corrupt("当前验证与原驱动器有效回执不符"));
    }
    let drive = state["plan"]["drive_serial"]
        .as_str()
        .ok_or(CatalogError::Incomplete)?;
    let volume = request_volume(task);
    let key = drive_ownership::owner_key(task.request.namespace(), task.serial(), drive);
    let record = drive_ownership::current(tr, &key)
        .await?
        .filter(|record| {
            record.claim == proof.claim
                && matches!(
                    record.phase,
                    Phase::Idle | Phase::Reading { .. } | Phase::Inspecting { .. }
                )
        })
        .ok_or(CatalogError::OwnerFenced)?;
    if record
        .loaded_volume()
        .is_some_and(|loaded| loaded != volume)
        || record
            .recall_mount
            .is_some_and(|m| state["plan"]["destination"] != m.address)
    {
        return Err(CatalogError::OwnerFenced);
    }
    drive_ownership::store(
        tr,
        &key,
        drive_ownership::Record {
            phase: Phase::Reading { volume },
            identity_wait: false,
            ..record
        },
    )
}

impl ManagedCatalog {
    pub(crate) async fn device_task_drive_scope(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        density: u16,
        drives: &[String],
    ) -> Result<(
        Option<u16>,
        Vec<String>,
        Option<crate::logical_library::LogicalLibraryResources>,
    )> {
        let tr = self.db.create_trx()?;
        read_state(&tr, task, owner).await?;
        let serial = task.serial();
        let ns = task.request.namespace();
        let barcode = task.barcode().expect("device task barcode");
        let assignment = require_assignment(&tr, task).await?;
        let home =
            Self::native_device_home_at(&tr, ns, serial, barcode, assignment.as_ref()).await?;
        let resources =
            logical_libraries::mechanical_resources_at(&tr, ns, serial, &task.request).await?;
        let volume = request_volume(task);
        let mut candidates = Vec::new();
        for drive in drives {
            if loaded_device_task_at(&tr, task.route, serial, drive)
                .await?
                .is_some()
            {
                continue;
            }
            if resources
                .as_ref()
                .is_some_and(|resources| !resources.drives.contains(drive))
            {
                continue;
            }
            let policy = management::extensions::settings(&tr, ns, drive).await?;
            if policy["enabled"] != true
                || !policy["role"]
                    .as_str()
                    .is_some_and(|role| role.contains('r'))
            {
                continue;
            }
            if drive_ownership::current(&tr, &drive_ownership::owner_key(ns, serial, drive))
                .await?
                .is_some_and(|record| {
                    !record.identity_wait
                        && match record.phase {
                            Phase::Idle => record.densities & density != 0,
                            Phase::Reading { volume: loaded } => loaded == volume,
                            _ => false,
                        }
                })
            {
                candidates.push(drive.clone());
            }
        }
        Ok((home, candidates, resources))
    }

    pub(crate) async fn issue_device_validation_move(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        nonce: Uuid,
    ) -> Result<bool> {
        if !matches!(task.actor, MediaActor::Changer(_)) {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let mut state = read_state(&tr, task, owner).await?;
                        let command_key = task_step(task, b'm');
                        if state["cancel_requested"] == true {
                            return Ok(false);
                        }
                        if state["phase"] == "load-issued" {
                            return Ok(tr.get(&command_key, false).await?.as_deref()
                                == Some(nonce.as_bytes()));
                        }
                        if state["phase"] != "planned"
                            || state["plan"]["source"] == state["plan"]["destination"]
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        require_plan_scope(&tr, task, &state["plan"]).await?;
                        let drive = state["plan"]["drive_serial"]
                            .as_str()
                            .ok_or(CatalogError::Incomplete)?;
                        if loaded_device_task_at(&tr, task.route, task.serial(), drive)
                            .await?
                            .is_some()
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        let key = drive_ownership::owner_key(
                            task.request.namespace(),
                            task.serial(),
                            drive,
                        );
                        if !drive_ownership::current(&tr, &key)
                            .await?
                            .is_some_and(|record| record.phase == Phase::Idle)
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        logical_libraries::note_mechanical_observation_stale(
                            &tr,
                            task.request.namespace(),
                            task.serial(),
                        );
                        state["phase"] = json!("load-issued");
                        tr.set(&command_key, nonce.as_bytes());
                        tr.set(&task.journal(), &encoded(&state));
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn drive_device_validation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        driver: &str,
        claim: DeviceClaim,
    ) -> Result<Option<(NativeDeviceTask, u64, ActiveIndexIdentity)>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let receipt = match loaded_device_task_at(&tr, route, serial, driver).await? {
            Some(task) => Some(task),
            None => management::moves::pending_at(&tr, ns, serial).await?,
        };
        let Some(receipt) = receipt else {
            return Ok(None);
        };
        if !matches!(
            receipt["request"]["change"]["kind"].as_str(),
            Some("media-validate" | "media-online")
        ) {
            return Ok(None);
        }
        let owner = receipt["owner_epoch"]
            .as_u64()
            .ok_or(CatalogError::Incomplete)?;
        let request = ManagementRequest::parse(receipt["request"].clone())?;
        let task = NativeDeviceTask {
            request,
            route,
            actor: MediaActor::Drive {
                serial: driver.into(),
                claim,
            },
        };
        // Read the original position before checking this actor against it.
        let raw = tr
            .get(&task.journal(), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let state: Value =
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("设备检查点 JSON"))?;
        validate_state(&state, &task)?;
        if state["phase"] != "loaded"
            || state["plan"]["drive_serial"].as_str() != Some(driver)
            || proof_at(&tr, &task)
                .await?
                .is_some_and(|proof| proof.claim == claim)
        {
            return Ok(None);
        }
        read_state(&tr, &task, owner).await?;
        let (_, head) = active_volume::observed_at(&tr, serial, request_volume(&task)).await?;
        Ok(Some((task, owner, head)))
    }

    pub(crate) async fn issue_device_validation_load(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        nonce: Uuid,
    ) -> Result<bool> {
        if !matches!(task.actor, MediaActor::Drive { .. }) {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let state = read_state(&tr, task, owner).await?;
                        if state["phase"] != "loaded" || state["cancel_requested"] == true {
                            return Ok(false);
                        }
                        let key = task_step(task, b'l');
                        if let Some(saved) = tr.get(&key, false).await? {
                            return Ok(saved.as_ref() == nonce.as_bytes());
                        }
                        tr.set(&key, nonce.as_bytes());
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn save_device_validation(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        validation: &Value,
        head: ActiveIndexIdentity,
        sample: Option<&TapeMonitorSample>,
    ) -> Result<()> {
        let MediaActor::Drive {
            claim,
            serial: ref drive,
        } = task.actor
        else {
            return Err(CatalogError::OwnerFenced);
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let state = read_state(&tr, task, owner).await?;
                        if state["phase"] != "loaded" || state["cancel_requested"] == true {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let observation =
                            json!({"inventory":null,"diagnostic":null,"validation":validation});
                        validate_observation(task, &observation, "verified")?;
                        verify_validation_at(&tr, task, &observation).await?;
                        if sample.is_some_and(|sample| &sample.drive_serial != drive) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        tape_monitor::merge_at(
                            &tr,
                            task.request.namespace(),
                            task.serial(),
                            claim.round,
                            task.barcode().ok_or(CatalogError::Incomplete)?,
                            request_volume(task),
                            sample,
                            None,
                            Some((head, false)),
                        )
                        .await?;
                        let raw = serde_json::to_vec(&DeviceProof {
                            claim,
                            validation: validation.clone(),
                            error: None,
                        })
                        .map_err(|_| CatalogError::Corrupt("原驱动器验证无法编码"))?;
                        tr.set(&task_step(task, b'p'), &raw);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn pending_device_validation_proof(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
    ) -> Result<Option<(Value, Option<String>)>> {
        let tr = self.db.create_trx()?;
        let state = read_state(&tr, task, owner).await?;
        let Some(proof) = proof_at(&tr, task).await? else {
            return Ok(None);
        };
        let drive = state["plan"]["drive_serial"]
            .as_str()
            .ok_or(CatalogError::Incomplete)?;
        if !drive_ownership::current(
            &tr,
            &drive_ownership::owner_key(task.request.namespace(), task.serial(), drive),
        )
        .await?
        .is_some_and(|record| record.claim == proof.claim)
        {
            return Ok(None);
        }
        Ok(Some((proof.validation, proof.error)))
    }
}

impl ManagedCatalog {
    pub(crate) async fn record_device_validation_ready(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
    ) -> Result<()> {
        if !matches!(task.actor, MediaActor::Drive { .. }) {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let state = read_state(&tr, task, owner).await?;
                        if state["phase"] != "loaded" {
                            return Err(CatalogError::Incomplete);
                        }
                        if let Some(raw) = tr.get(&task_step(task, b'l'), false).await? {
                            tr.set(&task_step(task, b'r'), &raw);
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn can_finish_cancelled_device_validation(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let state = read_state(&tr, task, owner).await?;
        if state["cancel_requested"] != true {
            return Ok(false);
        }
        let original = tr.get(&task_step(task, b'l'), false).await?;
        Ok(original.is_none()
            || original.as_deref() == tr.get(&task_step(task, b'r'), false).await?.as_deref())
    }

    pub(crate) async fn recover_device_validation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive_serial: &str,
        claim: DeviceClaim,
        densities: (u16, u16),
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Ok(false);
                        }
                        let pending =
                            match loaded_device_task_at(&tr, route, serial, drive_serial).await? {
                                Some(task) => Some(task),
                                None => management::moves::pending_at(&tr, ns, serial).await?,
                            };
                        let Some(task) = pending else {
                            return Ok(false);
                        };
                        if !matches!(
                            task["request"]["change"]["kind"].as_str(),
                            Some("media-validate" | "media-online")
                        ) {
                            return Ok(false);
                        }
                        let task = NativeDeviceTask {
                            request: ManagementRequest::parse(task["request"].clone())?,
                            route,
                            actor: MediaActor::Drive {
                                serial: drive_serial.into(),
                                claim,
                            },
                        };
                        let raw = tr
                            .get(&task.journal(), false)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let value: Value = serde_json::from_slice(&raw)
                            .map_err(|_| CatalogError::Corrupt("设备检查点 JSON"))?;
                        validate_state(&value, &task)?;
                        if value["plan"]["drive_serial"].as_str() != Some(drive_serial) {
                            return Ok(false);
                        }
                        if !drive::allow_inflight(&tr, ns, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
                        drive::require_unsealed(&tr, ns, serial).await?;
                        let key = drive_ownership::owner_key(ns, serial, drive_serial);
                        let record = drive_ownership::current(&tr, &key)
                            .await?
                            .filter(|record| record.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if record.recall_mount.is_some_and(|m| {
                            value["plan"]["destination"] != m.address
                                || m.volume != request_volume(&task)
                        }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        match record.phase {
                            Phase::Idle | Phase::Inspecting { .. } => return Ok(true),
                            Phase::Fencing { .. } => {}
                            _ => return Err(CatalogError::OwnerFenced),
                        }
                        drive_ownership::store(
                            &tr,
                            &key,
                            drive_ownership::Record {
                                phase: match record.loaded_volume() {
                                    Some(volume) if volume == request_volume(&task) => {
                                        Phase::Inspecting { volume }
                                    }
                                    Some(_) => return Err(CatalogError::OwnerFenced),
                                    None => Phase::Idle,
                                },
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }
}

impl ManagedCatalog {
    pub(crate) async fn record_failed_device_validation(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        detail: &str,
        error: &TapeMonitorError,
    ) -> Result<()> {
        let MediaActor::Drive { claim, .. } = task.actor else {
            return Err(CatalogError::OwnerFenced);
        };
        let detail: String = detail.chars().take(500).collect();
        self.db
            .run(|tr, _| {
                let detail = &detail;
                async move {
                    requests::retry_result(
                        async {
                            let state = read_state(&tr, task, owner).await?;
                            if state["phase"] != "loaded" || state["cancel_requested"] == true {
                                return Err(CatalogError::OwnerFenced);
                            }
                            tape_monitor::merge_at(
                                &tr,
                                task.request.namespace(),
                                task.serial(),
                                claim.round,
                                task.barcode().ok_or(CatalogError::Incomplete)?,
                                request_volume(task),
                                None,
                                Some(error),
                                None,
                            )
                            .await?;
                            let raw = serde_json::to_vec(&DeviceProof {
                                claim,
                                validation: Value::Null,
                                error: Some(detail.clone()),
                            })
                            .map_err(|_| CatalogError::Corrupt("原驱动器诊断无法编码"))?;
                            tr.set(&task_step(task, b'p'), &raw);
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await?
    }
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UnassignUnload {
    claim: DeviceClaim,
    command: Uuid,
    writer: Option<u64>,
    settled: bool,
}

async fn unload_at(tr: &Transaction, task: &NativeDeviceTask) -> Result<Option<UnassignUnload>> {
    tr.get(&task_step(task, b'u'), false)
        .await?
        .map(|raw| {
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("解绑原卸带检查点损坏"))
        })
        .transpose()
}

pub(super) async fn settle_unassign_drive(
    tr: &Transaction,
    task: &NativeDeviceTask,
    state: &Value,
) -> Result<()> {
    let Some(drive) = state["plan"]["drive_serial"].as_str() else {
        return Ok(());
    };
    let Some(unload) = unload_at(tr, task).await? else {
        if state["cancel_requested"] == true {
            return Ok(());
        }
        return Err(CatalogError::Incomplete);
    };
    if !unload.settled {
        return Err(CatalogError::Incomplete);
    }
    let volume = request_volume(task);
    let ns = task.request.namespace();
    let key = drive_ownership::owner_key(ns, task.serial(), drive);
    let record = drive_ownership::current(tr, &key)
        .await?
        .filter(|record| {
            record.claim == unload.claim && record.phase == (Phase::Draining { volume })
        })
        .ok_or(CatalogError::OwnerFenced)?;
    if unload.writer.is_some() {
        volume_write_binding::retire_evicted_writer(tr, ns, volume);
    }
    drive_ownership::store(
        tr,
        &key,
        drive_ownership::Record {
            phase: Phase::Idle,
            ..record
        },
    )
}

pub(crate) struct UnassignDriveWork {
    pub(crate) task: NativeDeviceTask,
    pub(crate) owner: u64,
    pub(crate) volume: Uuid,
    pub(crate) writer: Option<u64>,
    pub(crate) command: Option<Uuid>,
}

impl ManagedCatalog {
    pub(crate) async fn drive_unassign_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        driver: &str,
        claim: DeviceClaim,
    ) -> Result<Option<UnassignDriveWork>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let Some(receipt) = management::moves::pending_at(&tr, ns, serial).await? else {
            return Ok(None);
        };
        if receipt["request"]["change"]["kind"] != "media-unassign" {
            return Ok(None);
        }
        let owner = receipt["owner_epoch"]
            .as_u64()
            .ok_or(CatalogError::Incomplete)?;
        let task = NativeDeviceTask {
            request: ManagementRequest::parse(receipt["request"].clone())?,
            route,
            actor: MediaActor::Drive {
                serial: driver.into(),
                claim,
            },
        };
        let raw = tr
            .get(&task.journal(), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let state: Value =
            serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("设备检查点 JSON"))?;
        validate_state(&state, &task)?;
        if state["phase"] != "planned" || state["plan"]["drive_serial"].as_str() != Some(driver) {
            return Ok(None);
        }
        read_state(&tr, &task, owner).await?;
        let volume = request_volume(&task);
        let (writer, command) = if let Some(unload) = unload_at(&tr, &task).await? {
            if unload.settled || unload.claim != claim {
                return Ok(None);
            }
            (unload.writer, Some(unload.command))
        } else {
            if state["cancel_requested"] == true {
                return Ok(None);
            }
            let loaded = drive_ownership::DriveReadOwner {
                drive: driver.into(),
                claim,
                volume,
            };
            (
                volume_write_binding::eviction_epoch_at(&tr, ns, &loaded).await?,
                None,
            )
        };
        Ok(Some(UnassignDriveWork {
            task,
            owner,
            volume,
            writer,
            command,
        }))
    }

    pub(crate) async fn start_device_unassign_unload(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        command: Uuid,
        index: Option<ActiveIndexIdentity>,
    ) -> Result<bool> {
        let MediaActor::Drive {
            serial: drive,
            claim,
        } = &task.actor
        else {
            return Err(CatalogError::OwnerFenced);
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let state = read_state(&tr, task, owner).await?;
                        if state["phase"] != "planned" || state["cancel_requested"] == true {
                            return Ok(false);
                        }
                        if let Some(old) = unload_at(&tr, task).await? {
                            return Ok(old.claim == *claim
                                && old.command == command
                                && !old.settled);
                        }
                        require_assignment(&tr, task).await?;
                        require_plan_scope(&tr, task, &state["plan"]).await?;
                        let ns = task.request.namespace();
                        let volume = request_volume(task);
                        let key = drive_ownership::owner_key(ns, task.serial(), drive);
                        let record = drive_ownership::current(&tr, &key)
                            .await?
                            .filter(|record| {
                                record.claim == *claim
                                    && record.phase == (Phase::Reading { volume })
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        let loaded = drive_ownership::DriveReadOwner {
                            drive: drive.clone(),
                            claim: *claim,
                            volume,
                        };
                        let writer =
                            volume_write_binding::eviction_epoch_at(&tr, ns, &loaded).await?;
                        if writer.is_none() {
                            volume_write_binding::require_deferred_release_at(&tr, ns, volume)
                                .await?;
                        } else {
                            volume_write_binding::require_settled_eviction(
                                &tr,
                                task.serial(),
                                volume,
                                index.ok_or(CatalogError::Incomplete)?,
                            )
                            .await?;
                        }
                        unload::prepare_at(
                            &tr,
                            task.serial(),
                            volume,
                            task.request().operation(),
                            index,
                        )
                        .await?;
                        let raw = serde_json::to_vec(&UnassignUnload {
                            claim: *claim,
                            command,
                            writer,
                            settled: false,
                        })
                        .map_err(|_| CatalogError::Corrupt("原解绑卸带检查点无法编码"))?;
                        tr.set(&task_step(task, b'u'), &raw);
                        drive_ownership::store(
                            &tr,
                            &key,
                            drive_ownership::Record {
                                phase: Phase::Draining { volume },
                                ..record
                            },
                        )?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn confirm_device_unassign_unload(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        evidence: UnloadEvidence,
    ) -> Result<()> {
        let MediaActor::Drive { claim, .. } = task.actor else {
            return Err(CatalogError::OwnerFenced);
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let state = read_state(&tr, task, owner).await?;
                        let mut unload = unload_at(&tr, task)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        if state["phase"] != "planned" || unload.claim != claim {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if !unload.settled {
                            unload::confirm_at(
                                &tr,
                                request_volume(task),
                                task.request().operation(),
                                evidence,
                            )
                            .await?;
                        }
                        unload.settled = true;
                        let proof = serde_json::to_vec(&unload)
                            .map_err(|_| CatalogError::Corrupt("原解绑卸带证明无法编码"))?;
                        tr.set(&task_step(task, b'u'), &proof);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn device_unassign_unloaded(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
    ) -> Result<Option<bool>> {
        let tr = self.db.create_trx()?;
        read_state(&tr, task, owner).await?;
        Ok(unload_at(&tr, task).await?.map(|unload| unload.settled))
    }

    pub(crate) async fn issue_device_unassign_move(
        &self,
        task: &NativeDeviceTask,
        owner: u64,
        nonce: Uuid,
    ) -> Result<bool> {
        if !matches!(task.actor, MediaActor::Changer(_)) {
            return Err(CatalogError::OwnerFenced);
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let mut state = read_state(&tr, task, owner).await?;
                        let command_key = task_step(task, b'm');
                        if state["cancel_requested"] == true {
                            return Ok(false);
                        }
                        if state["phase"] == "move-issued" {
                            return Ok(tr.get(&command_key, false).await?.as_deref()
                                == Some(nonce.as_bytes()));
                        }
                        if state["phase"] != "planned" {
                            return Err(CatalogError::Incomplete);
                        }
                        let unload = unload_at(&tr, task)
                            .await?
                            .filter(|unload| unload.settled)
                            .ok_or(CatalogError::Incomplete)?;
                        let plan = &state["plan"];
                        let drive = plan["drive_serial"]
                            .as_str()
                            .ok_or(CatalogError::Incomplete)?;
                        require_plan_scope(&tr, task, plan).await?;
                        let key = drive_ownership::owner_key(
                            task.request.namespace(),
                            task.serial(),
                            drive,
                        );
                        let volume = request_volume(task);
                        if !drive_ownership::current(&tr, &key)
                            .await?
                            .is_some_and(|record| {
                                record.claim == unload.claim
                                    && record.phase == (Phase::Draining { volume })
                            })
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        logical_libraries::note_mechanical_observation_stale(
                            &tr,
                            task.request.namespace(),
                            task.serial(),
                        );
                        state["phase"] = json!("move-issued");
                        state["media_may_have_changed"] = json!(true);
                        tr.set(&command_key, nonce.as_bytes());
                        tr.set(&task.journal(), &encoded(&state));
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

async fn unassign_for_drive(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
) -> Result<Option<NativeDeviceTask>> {
    let Some(receipt) = management::moves::pending_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if receipt["request"]["change"]["kind"] != "media-unassign" {
        return Ok(None);
    }
    let task = NativeDeviceTask {
        request: ManagementRequest::parse(receipt["request"].clone())?,
        route,
        actor: MediaActor::Library,
    };
    let raw = tr
        .get(&task.journal(), false)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let state: Value =
        serde_json::from_slice(&raw).map_err(|_| CatalogError::Corrupt("解绑检查点 JSON"))?;
    validate_state(&state, &task)?;
    Ok((state["plan"]["drive_serial"].as_str() == Some(drive)).then_some(task))
}

pub(in crate::managed_catalog) async fn recoverable_unassign_record(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
    record: drive_ownership::Record,
) -> Result<bool> {
    let Some(task) = unassign_for_drive(tr, ns, serial, route, drive).await? else {
        return Ok(false);
    };
    let Some(unload) = unload_at(tr, &task).await? else {
        return Ok(false);
    };
    Ok(record.claim == unload.claim
        && record.phase
            == (Phase::Draining {
                volume: request_volume(&task),
            }))
}

impl ManagedCatalog {
    pub(crate) async fn recover_device_unassign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        driver: &str,
        claim: DeviceClaim,
        observed_unthreaded: bool,
        densities: (u16, u16),
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Ok(false);
                        }
                        let Some(task) = unassign_for_drive(&tr, ns, serial, route, driver).await?
                        else {
                            return Ok(false);
                        };
                        let Some(mut unload) = unload_at(&tr, &task).await? else {
                            return Ok(false);
                        };
                        if !drive::allow_inflight(&tr, ns, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
                        drive::require_unsealed(&tr, ns, serial).await?;
                        let key = drive_ownership::owner_key(ns, serial, driver);
                        let volume = request_volume(&task);
                        let record = drive_ownership::current(&tr, &key)
                            .await?
                            .filter(|record| record.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if record.phase == (Phase::Draining { volume }) && unload.claim == claim {
                            return Ok(true);
                        }
                        if !matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        unload.claim = claim;
                        if !unload.settled && observed_unthreaded {
                            unload::confirm_at(
                                &tr,
                                volume,
                                task.request().operation(),
                                UnloadEvidence::Observed,
                            )
                            .await?;
                        }
                        unload.settled |= observed_unthreaded;
                        let raw = serde_json::to_vec(&unload)
                            .map_err(|_| CatalogError::Corrupt("原绑带卸载证明无法编码"))?;
                        tr.set(&task_step(&task, b'u'), &raw);
                        drive_ownership::store(
                            &tr,
                            &key,
                            drive_ownership::Record {
                                phase: Phase::Draining { volume },
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}
