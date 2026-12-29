use super::super::drive_ownership::{self, Phase};
use super::management::{handoff::drive, rescan};
use super::*;

impl MediaActor {
    pub(in crate::managed_catalog::control) async fn require(
        &self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: u64,
    ) -> Result<Uuid> {
        if matches!(self, Self::Library) {
            return routing::require_runtime_active_owner(tr, serial, route, owner).await;
        }
        let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
        match self {
            Self::Changer(claim) if claim.round == owner => {
                rescan::require_changer_inflight_at(tr, ns, serial, *claim).await?;
            }
            Self::Drive {
                serial: drive_serial,
                claim,
            } => {
                if !drive::allow_inflight(tr, ns, serial).await? {
                    return Err(CatalogError::OwnerFenced);
                }
                drive::require_unsealed(tr, ns, serial).await?;
                if !drive_ownership::current(
                    tr,
                    &drive_ownership::owner_key(ns, serial, drive_serial),
                )
                .await?
                .is_some_and(|record| {
                    record.claim == *claim
                        && matches!(record.phase, Phase::Idle | Phase::Inspecting { .. })
                }) {
                    return Err(CatalogError::OwnerFenced);
                }
            }
            _ => return Err(CatalogError::OwnerFenced),
        }
        Ok(ns)
    }
}

pub(super) async fn publish_drive_at(
    tr: &Transaction,
    import: &TapeImport,
    volume: Uuid,
) -> Result<()> {
    let MediaActor::Drive {
        serial: drive,
        claim,
    } = &import.actor
    else {
        return Ok(());
    };
    let key = drive_ownership::owner_key(import.request.namespace(), import.serial(), drive);
    let record = drive_ownership::current(tr, &key)
        .await?
        .filter(|record| {
            record.claim == *claim
                && (record.phase == Phase::Idle || record.phase == Phase::Inspecting { volume })
        })
        .ok_or(CatalogError::OwnerFenced)?;
    let progress = load::drive_progress(tr, import, drive)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    if record
        .recall_mount
        .is_some_and(|mount| mount.address != progress.plan.destination || mount.volume != volume)
    {
        return Err(CatalogError::OwnerFenced);
    }
    if progress.phase != TapeImportLoadPhase::Loaded {
        return Err(CatalogError::Incomplete);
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

// Another independent task can enter the mechanical queue only when a distinct idle
// drive is available within its original logical scope and its pool is free.
pub(in crate::managed_catalog::control) async fn next_parallel_task_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
    drives: &[String],
    kinds: &[&str],
) -> Result<Option<ManagementRequest>> {
    let mut free = Vec::new();
    for drive in drives {
        if native_device::loaded_device_task_at(tr, route, serial, drive)
            .await?
            .is_some()
        {
            continue;
        }
        let Some(record) =
            drive_ownership::current(tr, &drive_ownership::owner_key(ns, serial, drive)).await?
        else {
            continue;
        };
        if record.phase != Phase::Idle || record.identity_wait {
            continue;
        }
        let policy = management::extensions::settings(tr, ns, drive).await?;
        if policy["enabled"] == true
            && policy["role"]
                .as_str()
                .is_some_and(|role| role.contains('r'))
        {
            free.push((drive, record.densities));
        }
    }
    if free.is_empty() {
        return Ok(None);
    }
    let prefix = management::library_prefix(ns, serial, b'q');
    let page = read_page(tr, &prefix, None, management::MAX_QUEUED, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("管理队列超过上限"));
    }
    for (key, raw) in page.items {
        if key.len() != prefix.len() + 24 || !raw.is_empty() {
            return Err(CatalogError::Corrupt("管理队列索引编码"));
        }
        let epoch = read_u64(&key[prefix.len()..prefix.len() + 8]);
        let operation = uuid_from(&key[prefix.len() + 8..])?;
        let (request, task) =
            management::task_for_identity(tr, serial, ns, epoch, operation).await?;
        if task["status"] != "queued"
            || !request.value()["change"]["kind"]
                .as_str()
                .is_some_and(|kind| kinds.contains(&kind))
            || (request.value()["change"]["kind"] == "media-import"
                && selected_pool::original_tape_at(tr, &request)
                    .await?
                    .is_some())
        {
            continue;
        }
        let pool = Uuid::parse_str(
            request.value()["change"]["pool"]
                .as_str()
                .expect("validated pool"),
        )
        .expect("validated UUID");
        match require_pool_readable(tr, ns, pool).await {
            Ok(()) => {}
            Err(CatalogError::PoolBusy | CatalogError::PoolImporting) => continue,
            Err(error) => return Err(error),
        }
        let barcode = request.value()["change"]["barcode"]
            .as_str()
            .expect("validated barcode");
        if ManagedCatalog::verified_assignment(tr, serial, barcode)
            .await?
            .is_some_and(|assignment| assignment.namespace != ns || assignment.pool_id != pool)
        {
            continue;
        }
        let Some(density) = crate::tape::barcode_density(barcode).map(crate::tape::recall_density)
        else {
            continue;
        };
        let scope = logical_libraries::mechanical_resources_at(tr, ns, serial, &request).await?;
        if free.iter().any(|(drive, supported)| {
            supported & density != 0
                && scope
                    .as_ref()
                    .is_none_or(|scope| scope.drives.contains(drive))
        }) {
            return Ok(Some(request));
        }
    }
    Ok(None)
}

async fn drive_import_task_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
) -> Result<Option<Value>> {
    if let Some(task) = native_device::loaded_device_task_at(tr, route, serial, drive).await? {
        return Ok(Some(task));
    }
    management::moves::pending_at(tr, ns, serial).await
}

impl ManagedCatalog {
    pub(crate) async fn next_changer_media_import(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        drives: &[String],
    ) -> Result<Option<TapeImport>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let task = management::moves::pending_at(&tr, ns, serial).await?;
        let request = if let Some(task) = task {
            let current = if task["request"]["change"]["kind"] == "media-import" {
                Some(ManagementRequest::parse(task["request"].clone())?)
            } else {
                None
            };
            let next = if native_device::registered_loaded_task_at(&tr, route, &task).await?
                && management::exclusion::current_at(&tr, ns, serial)
                    .await?
                    .is_none()
                && drive_ownership::recall::pending(&tr, ns, serial)
                    .await?
                    .is_none()
            {
                next_parallel_task_at(&tr, ns, serial, route, drives, &["media-import"])
                    .await?
                    .or(current)
            } else {
                current
            };
            let Some(next) = next else {
                return Ok(None);
            };
            next
        } else {
            match management::exclusion::require_available_at(&tr, ns, serial).await {
                Ok(()) => {}
                Err(CatalogError::PoolBusy) => return Ok(None),
                Err(error) => return Err(error),
            }
            if drive_ownership::recall::pending(&tr, ns, serial)
                .await?
                .is_some()
            {
                return Ok(None);
            }
            let Some((request, _)) =
                rescan::queued_changer_task_at(&tr, ns, serial, "media-import").await?
            else {
                return Ok(None);
            };
            request
        };
        self.start_media(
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

impl ManagedCatalog {
    pub(crate) async fn admit_drive_media_import(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
    ) -> Result<Value> {
        if request.value()["library"] != serial
            || request.namespace() != route.route.namespace
            || request.value()["change"]["kind"] != "media-import"
        {
            return Err(CatalogError::Invalid("原生导入请求与带库或命名空间不符"));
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
                                return Err(CatalogError::Invalid(
                                    "原导入任务身份已由不同参数使用",
                                ));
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
                        if request.epoch() != requests::window(&tr, ns).await?.accepting {
                            return Err(CatalogError::Invalid("管理请求代次已关闭"));
                        }
                        let barcode = request.value()["change"]["barcode"]
                            .as_str()
                            .expect("barcode");
                        let pool = request.value()["change"]["pool"].as_str().expect("pool");
                        management::moves::onboard_homes::require_returned_at(
                            &tr, ns, serial, barcode,
                        )
                        .await?;
                        selected_pool::require_tape_available(&tr, ns, serial, barcode).await?;
                        replicated_pools::require_independent_at(
                            &tr,
                            ns,
                            Uuid::parse_str(pool).expect("validated pool ID"),
                        )
                        .await?;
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

    pub(crate) async fn native_intake_drive_candidates(
        &self,
        import: &TapeImport,
        owner: u64,
        drives: &[String],
        density: u16,
        allow_occupied: bool,
    ) -> Result<Vec<String>> {
        let tr = self.db.create_trx()?;
        let state = state(&tr, import, owner).await?;
        if state["abort"] == true {
            return Ok(Vec::new());
        }
        let ns = import.request.namespace();
        let serial = import.serial();
        let resources =
            logical_libraries::mechanical_resources_at(&tr, ns, serial, &import.request).await?;
        let assignment = ManagedCatalog::verified_assignment(&tr, serial, import.barcode())
            .await?
            .ok_or(CatalogError::Corrupt("原导入的磁带归属缺失"))?;
        if !assignment.allows_io() {
            return Ok(Vec::new());
        }
        let mut available = Vec::new();
        for drive in drives {
            if resources
                .as_ref()
                .is_some_and(|resources| !resources.drives.contains(drive))
                || native_device::loaded_device_task_at(&tr, import.route(), serial, drive)
                    .await?
                    .is_some()
                || !drive_ownership::current(&tr, &drive_ownership::owner_key(ns, serial, drive))
                    .await?
                    .is_some_and(|record| {
                        !record.identity_wait
                            && (record.phase == Phase::Idle
                                || allow_occupied && matches!(record.phase, Phase::Reading { .. }))
                            && record.densities & density != 0
                    })
            {
                continue;
            }
            let policy = management::extensions::settings(&tr, ns, drive).await?;
            if policy["enabled"] == true
                && policy["role"]
                    .as_str()
                    .is_some_and(|role| role.contains('r'))
            {
                available.push(drive.clone());
            }
        }
        Ok(available)
    }

    pub(crate) async fn drive_media_import(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive_serial: &str,
        claim: DeviceClaim,
    ) -> Result<Option<(TapeImport, u64, TapeImportLoadProgress)>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let Some(task) = drive_import_task_at(&tr, ns, serial, route, drive_serial).await? else {
            return Ok(None);
        };
        if task["request"]["change"]["kind"] != "media-import" {
            return Ok(None);
        }
        let owner = task["owner_epoch"]
            .as_u64()
            .ok_or(CatalogError::Corrupt("原导入任务轮次缺失"))?;
        let mut import = TapeImport {
            request: ManagementRequest::parse(task["request"].clone())?,
            route,
            refresh: None,
            actor: MediaActor::Drive {
                serial: drive_serial.into(),
                claim,
            },
        };
        import.refresh = refresh::load(&tr, &import).await?;
        let Some(progress) = load::drive_progress(&tr, &import, drive_serial).await? else {
            return Ok(None);
        };
        state(&tr, &import, owner).await?;
        let record =
            drive_ownership::current(&tr, &drive_ownership::owner_key(ns, serial, drive_serial))
                .await?
                .ok_or(CatalogError::OwnerFenced)?;
        if let Phase::Inspecting { volume } = record.phase
            && (progress.plan.source != progress.plan.destination
                || import.assigned_volume()? != Some(volume)
                || record
                    .recall_mount
                    .is_some_and(|mount| mount.address != progress.plan.destination))
        {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(Some((import, owner, progress)))
    }
}

impl ManagedCatalog {
    pub(crate) async fn recover_drive_intake(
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
                        let Some(task) =
                            drive_import_task_at(&tr, ns, serial, route, drive_serial).await?
                        else {
                            return Ok(false);
                        };
                        if task["request"]["change"]["kind"] != "media-import" {
                            return Ok(false);
                        }
                        let import = TapeImport {
                            request: ManagementRequest::parse(task["request"].clone())?,
                            route,
                            refresh: None,
                            actor: MediaActor::Drive {
                                serial: drive_serial.into(),
                                claim,
                            },
                        };
                        let draining =
                            load::eviction::draining_volume_at(&tr, serial, route, drive_serial)
                                .await?;
                        if draining.is_none()
                            && !load::planned_drive(&tr, &import, drive_serial).await?
                        {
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
                        let refreshed =
                            load::eviction::refresh_volume_at(&tr, &import, drive_serial).await?;
                        let phase = if let Some(volume) = draining {
                            Phase::Draining { volume }
                        } else if let Some(volume) = refreshed {
                            if record.loaded_volume().is_some_and(|v| v != volume) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            Phase::Inspecting { volume }
                        } else {
                            Phase::Idle
                        };
                        if record.phase == phase {
                            return Ok(true);
                        }
                        if !matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if let Some(volume) = refreshed {
                            load::eviction::require_refresh_quiet_at(&tr, serial, volume).await?;
                        }
                        drive_ownership::store(
                            &tr,
                            &key,
                            drive_ownership::Record {
                                phase,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        if let Some(volume) = refreshed {
                            volume_write_binding::retire_evicted_writer(&tr, ns, volume);
                        }
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn drive_intake_format_allowed(
        &self,
        import: &TapeImport,
        owner: u64,
    ) -> Result<bool> {
        let MediaActor::Drive { serial: drive, .. } = &import.actor else {
            return Err(CatalogError::OwnerFenced);
        };
        let tr = self.db.create_trx()?;
        let state = state(&tr, import, owner).await?;
        let ns = import.request.namespace();
        let policy = management::extensions::settings(&tr, ns, drive).await?;
        let tape =
            ManagedCatalog::verified_assignment(&tr, import.serial(), import.barcode()).await?;
        Ok(state["abort"] == false
            && policy["enabled"] == true
            && policy["role"]
                .as_str()
                .is_some_and(|role| role.contains('m'))
            && tape.is_some_and(|tape| tape.allows_io()))
    }
}
