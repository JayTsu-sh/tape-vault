//! FDB 只读 owner 的机械调度。只记本轮已确认的挂载；失权时丢弃状态，不做补偿移动。
use super::*;
use crate::managed_catalog::{ActiveIndexIdentity, ActiveReadSource, VolumePlacement};

#[path = "executor_fdb_automatic_media.rs"]
mod automatic;
pub(super) use automatic::settle_pending as settle_automatic;
#[path = "executor_fdb_intake_load.rs"]
mod intake_load;
pub(super) use intake_load::settle_cancelled;

pub(super) struct Mount {
    pub barcode: String,
    pub volume: uuid::Uuid,
    pub pool: uuid::Uuid,
    pub last_used: Instant,
}

fn lost(error: impl std::fmt::Display) -> ReadError {
    ReadError::Lost(format!("FDB 只读装卸未能确认: {error}"))
}

pub(super) async fn authority_guard(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
) -> std::result::Result<(), ReadError> {
    if !(permit.allows(owner.round, super::super::permission::Phase::Serving)
        || permit.allows(owner.round, super::super::permission::Phase::Execution))
    {
        return Err(lost("多数派许可已失效"));
    }
    if control
        .catalog
        .active_library_owner(&control.serial)
        .await
        .map_err(lost)?
        != Some((control.route, owner.round))
    {
        return Err(lost("FDB route/owner epoch 已改变"));
    }
    for device in &owner.devices {
        reservation::verify_holder(device.dev.as_ref(), owner.key).map_err(lost)?;
    }
    Ok(())
}

pub(super) async fn guard(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
) -> std::result::Result<(), ReadError> {
    authority_guard(owner, permit, control).await?;
    automatic::settle_pending(owner, permit, control).await?;
    control
        .catalog
        .require_active_library_readable(&control.serial, control.route, owner.round)
        .await
        .map_err(|error| {
            if matches!(
                error.domain(),
                crate::managed_catalog::CatalogError::PoolBusy
            ) {
                ReadError::Busy("带库正在执行机械维护，等待原任务核实结果".into())
            } else {
                lost(error)
            }
        })?;
    Ok(())
}
/// Only a sealed original child can use the parent's reserved data lane.
pub(super) async fn upload_guard(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    parent: Option<&crate::managed_catalog::ReclaimReservation>,
    request: &crate::managed_catalog::ActiveFileRequest,
) -> std::result::Result<(), ReadError> {
    if let Some(parent) = parent {
        authority_guard(owner, permit, control).await?;
        control
            .catalog
            .require_reclaim_upload_lane(parent, owner.round, request)
            .await
            .map_err(lost)
    } else {
        guard(owner, permit, control).await
    }
}

/// Read-only selection of the already loaded fixed destination. Loading and
/// movement belong to the parent's separately persisted mechanical commands.
pub(super) async fn reclaim_write_binding(
    owner: &Active,
    control: &FdbOwnerControl,
    original: (
        &crate::managed_catalog::ReclaimReservation,
        &crate::managed_catalog::ActiveFileRequest,
    ),
    volume: uuid::Uuid,
    barcode: &str,
    drive: usize,
) -> std::result::Result<crate::managed_catalog::ReclaimLayout, ReadError> {
    let (parent, request) = original;
    control
        .catalog
        .require_reclaim_upload_lane(parent, owner.round, request)
        .await
        .map_err(lost)?;
    let layout = control
        .catalog
        .reclaim_layout(parent, owner.round)
        .await
        .map_err(lost)?
        .ok_or_else(|| lost("原回收固定布局缺失"))?;
    let dest = &layout.destination;
    if dest.volume != volume
        || dest.barcode != barcode
        || dest.drive_serial != owner.devices[drive].serial
    {
        return Err(lost("回收正文目标改变原固定驱动和介质"));
    }
    let current = policy(owner, control, &[parent.spec().pool()], Some(barcode)).await?;
    if !tape_allowed(&current, barcode)
        || !super::super::management::drive_allowed(&current, &dest.drive_serial, 'm')
    {
        return Err(lost("原回收目的策略已禁止访问"));
    }
    Ok(layout)
}
pub(super) async fn select_reclaim_write(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    placement: &VolumePlacement,
    index: ActiveIndexIdentity,
    original: (
        &crate::managed_catalog::ReclaimReservation,
        &crate::managed_catalog::ActiveFileRequest,
    ),
) -> std::result::Result<usize, ReadError> {
    select_fixed_reclaim(
        owner,
        permit,
        control,
        placement,
        index,
        original,
        ReclaimAccess::NewData,
    )
    .await
}
pub(super) async fn select_reclaim_recovery(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    placement: &VolumePlacement,
    index: ActiveIndexIdentity,
    original: (
        &crate::managed_catalog::ReclaimReservation,
        &crate::managed_catalog::ActiveFileRequest,
    ),
) -> std::result::Result<usize, ReadError> {
    select_fixed_reclaim(
        owner,
        permit,
        control,
        placement,
        index,
        original,
        ReclaimAccess::RecoverOriginal,
    )
    .await
}
enum ReclaimAccess {
    NewData,
    RecoverOriginal,
}
async fn select_fixed_reclaim(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    placement: &VolumePlacement,
    index: ActiveIndexIdentity,
    original: (
        &crate::managed_catalog::ReclaimReservation,
        &crate::managed_catalog::ActiveFileRequest,
    ),
    access: ReclaimAccess,
) -> std::result::Result<usize, ReadError> {
    upload_guard(owner, permit, control, Some(original.0), original.1).await?;
    let layout = control
        .catalog
        .reclaim_layout(original.0, owner.round)
        .await
        .map_err(lost)?
        .ok_or_else(|| lost("回收固定布局缺失"))?;
    let drive = owner
        .devices
        .iter()
        .position(|d| d.kind == DeviceKind::Drive && d.serial == layout.destination.drive_serial)
        .ok_or_else(|| lost("原回收目的驱动器缺失"))?;
    let changer = owner
        .devices
        .iter()
        .find(|d| d.kind == DeviceKind::Changer)
        .ok_or_else(|| lost("回收换带器缺失"))?;
    let check = || {
        futures_executor::block_on(async {
            reclaim_write_binding(
                owner,
                control,
                original,
                placement.volume_id,
                &placement.barcode,
                drive,
            )
            .await?;
            let head = control
                .catalog
                .active_loaded_volume_head(
                    &control.serial,
                    &placement.barcode,
                    control.route,
                    owner.round,
                )
                .await
                .map_err(lost)?
                .ok_or_else(|| lost("回收写入卷头缺失"))?;
            if head.index != index || head.pool_id != placement.pool_id {
                return Err(lost("回收写入原卷头改变"));
            }
            Ok(())
        })
        .map_err(|e: ReadError| TapeError::Catalog(e.to_string()))
    };
    let checked = operation_guard(owner, permit, changer.dev.as_ref(), &check);
    let mut robot = MediumChanger::new(&checked);
    if robot.load_address_map().map_err(lost)? != &layout.map {
        return Err(lost("回收原 address map 改变"));
    }
    let rows = robot.read_all_status().map_err(lost)?;
    let dest = &layout.destination;
    if rows
        .iter()
        .filter(|r| r.full && r.volume_tag.as_deref() == Some(dest.barcode.as_str()))
        .count()
        != 1
        || !rows.iter().any(|r| {
            r.address == dest.address
                && r.full
                && r.volume_tag.as_deref() == Some(dest.barcode.as_str())
                && r.source_address == Some(dest.home)
                && r.drive_serial() == Some(dest.drive_serial.as_str())
        })
    {
        return Err(lost("原回收目的尚未装入固定驱动器"));
    }
    checked.verify_proof().map_err(lost)?;
    let device = operation_guard(owner, permit, owner.devices[drive].dev.as_ref(), &check);
    if crate::scsi::inquiry::read_unit_serial(&device).as_deref()
        != Some(dest.drive_serial.as_str())
    {
        return Err(lost("实际回收目的驱动序列号不同"));
    }
    let label = crate::ltfs::volume::read_label_only(&device).map_err(lost)?;
    let raw = crate::scsi::transport::retry_unit_attention("回收目的密度查询", || {
        TapeDrive::new(&device).report_density_support(false)
    })
    .map_err(lost)?;
    if label.volume_uuid != dest.volume
        || !super::super::scheduling::densities(&raw)
            .is_some_and(|d| super::super::scheduling::compatible(&d, &dest.barcode, true))
    {
        return Err(lost("原回收目的标签或密度不同"));
    }
    device.verify_proof().map_err(lost)?;
    fdb_monitor::sample_for_reclaim(
        owner,
        permit,
        control,
        drive,
        &dest.barcode,
        dest.volume,
        original,
    )
    .await?;
    match access {
        ReclaimAccess::NewData => {
            fdb_monitor::write_allowed(owner, control, &dest.barcode, true).await?
        }
        ReclaimAccess::RecoverOriginal => {
            if control
                .catalog
                .active_tape_monitor(&control.serial, control.route, &dest.barcode)
                .await
                .map_err(lost)?
                .is_some_and(|r| !r.recovery_write_allowed())
            {
                return Err(ReadError::Busy(
                    "原复制恢复等待介质写保护或永久故障解除".into(),
                ));
            }
        }
    }
    Ok(drive)
}
async fn intake_guard(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    intake: Option<&crate::managed_catalog::NativeMediaImport>,
) -> std::result::Result<(), ReadError> {
    if let Some(intake) = intake {
        authority_guard(owner, permit, control).await?;
        let state = control
            .catalog
            .native_media_status(intake, owner.round)
            .await
            .map_err(lost)?;
        if state["abort"] == true {
            return Err(ReadError::Busy("原介质导入已请求回滚".into()));
        }
        Ok(())
    } else {
        guard(owner, permit, control).await
    }
}
async fn unload_guard(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    maintenance: Option<(&crate::managed_catalog::NativeDeviceTask, u16)>,
    intake: Option<&crate::managed_catalog::NativeMediaImport>,
    drive: usize,
) -> std::result::Result<(), ReadError> {
    if let Some((task, destination)) = maintenance {
        authority_guard(owner, permit, control).await?;
        maintenance_unload_guard(owner, control, task, drive, destination).await
    } else {
        intake_guard(owner, permit, control, intake).await?;
        if let Some(intake) = intake {
            let progress = control
                .catalog
                .native_media_load_progress(intake, owner.round)
                .await
                .map_err(lost)?
                .ok_or_else(|| lost("原导入退带计划缺失"))?;
            let eviction = progress
                .plan
                .eviction
                .as_ref()
                .ok_or_else(|| lost("原导入退带身份缺失"))?;
            if progress.phase != crate::managed_catalog::NativeMediaLoadPhase::EvictionIssued
                || eviction.drive_serial != owner.devices[drive].serial
                || !owner.fdb_reads.get(&drive).is_some_and(|mount| {
                    mount.barcode == eviction.barcode
                        && mount.volume == eviction.volume
                        && mount.pool == eviction.pool
                })
            {
                return Err(lost("原导入退带命令阶段或驱动器、卷身份改变"));
            }
        }
        Ok(())
    }
}

/// Each physical command checks the same original authority. A failed check
/// latches the transport closed, including when an LTFS probe tries a fallback.
pub(super) fn operation_guard<'a, F: Fn() -> Result<()> + 'a>(
    owner: &Active,
    permit: &'a Permission,
    inner: &'a dyn TapeTransport,
    original: F,
) -> fdb_operation_guard::Guard<'a, impl Fn() -> Result<()> + 'a> {
    let round = owner.round;
    let key = owner.key;
    fdb_operation_guard::Guard::new(inner, move || {
        if !(permit.allows(round, super::super::permission::Phase::Serving)
            || permit.allows(round, super::super::permission::Phase::Execution))
        {
            return Err(TapeError::OwnershipLost {
                device: inner.identity().into(),
                detail: "原设备操作多数派许可已失效".into(),
            });
        }
        reservation::verify_holder(inner, key)?;
        original()
    })
}

#[derive(Clone, Copy)]
enum IoScope<'a> {
    Automatic {
        command: &'a crate::managed_catalog::AutomaticMediaCommand,
        original: Option<&'a IoScope<'a>>,
    },
    LibraryObservation,
    IntakeObservation(&'a crate::managed_catalog::NativeMediaImport),
    Target(Target<'a>),
    Unload {
        mount: &'a Mount,
        drive: usize,
        roles: &'a [char],
        maintenance: Option<(&'a crate::managed_catalog::NativeDeviceTask, u16)>,
        intake: Option<&'a crate::managed_catalog::NativeMediaImport>,
    },
}

fn checked_device<'a>(
    owner: &'a Active,
    permit: &'a Permission,
    control: &'a FdbOwnerControl,
    device: usize,
    scope: IoScope<'a>,
) -> fdb_operation_guard::Guard<'a, impl Fn() -> Result<()> + 'a> {
    operation_guard(
        owner,
        permit,
        owner.devices[device].dev.as_ref(),
        move || {
            futures_executor::block_on(async {
                let (scope, automatic) = if let IoScope::Automatic { command, original } = scope {
                    authority_guard(owner, permit, control).await?;
                    control
                        .catalog
                        .require_automatic_media(
                            &control.serial,
                            control.route,
                            owner.round,
                            command,
                        )
                        .await
                        .map_err(lost)?;
                    let Some(original) = original else {
                        return Ok(());
                    };
                    (*original, true)
                } else {
                    (scope, false)
                };
                let (pool, barcode, drive, roles, allow_offline) = match scope {
                    IoScope::Automatic { .. } => return Err(lost("自动机械守卫不能嵌套")),
                    IoScope::LibraryObservation => {
                        guard(owner, permit, control).await?;
                        return Ok(());
                    }
                    IoScope::IntakeObservation(intake) => {
                        authority_guard(owner, permit, control).await?;
                        control
                            .catalog
                            .native_media_status(intake, owner.round)
                            .await
                            .map_err(lost)?;
                        return Ok(());
                    }
                    IoScope::Target(target) => {
                        if !automatic {
                            intake_guard(owner, permit, control, target.intake).await?;
                        }
                        if let Some((file, source)) = target.read {
                            if file
                                .resolve(control, owner.round)
                                .await
                                .map_err(lost)?
                                .as_ref()
                                != Some(source)
                            {
                                return Err(lost("装载原文件副本已改变"));
                            }
                        } else if target.intake.is_none() {
                            let head = control
                                .catalog
                                .active_loaded_volume_head(
                                    &control.serial,
                                    &target.placement.barcode,
                                    control.route,
                                    owner.round,
                                )
                                .await
                                .map_err(lost)?
                                .ok_or_else(|| lost("装载原卷归属已失效"))?;
                            if head.index != target.index
                                || head.pool_id != target.placement.pool_id
                            {
                                return Err(lost("装载原卷索引或池身份已改变"));
                            }
                        }
                        (
                            target.placement.pool_id,
                            target.placement.barcode.as_str(),
                            (owner.devices[device].kind == DeviceKind::Drive).then_some(device),
                            if target.writable {
                                &['m'][..]
                            } else {
                                &['r'][..]
                            },
                            false,
                        )
                    }
                    IoScope::Unload {
                        mount,
                        drive,
                        roles,
                        maintenance,
                        intake,
                    } => {
                        if !automatic {
                            unload_guard(owner, permit, control, maintenance, intake, drive)
                                .await?;
                        }
                        binding(owner, control, mount).await?;
                        (
                            mount.pool,
                            mount.barcode.as_str(),
                            Some(drive),
                            roles,
                            maintenance.is_some(),
                        )
                    }
                };
                let current = policy(owner, control, &[pool], Some(barcode)).await?;
                if !allow_offline && !tape_allowed(&current, barcode) {
                    return Err(lost("原机械操作的磁带策略已禁止访问"));
                }
                if let Some(drive) = drive
                    && (!roles.iter().any(|role| {
                        super::super::management::drive_allowed(
                            &current,
                            &owner.devices[drive].serial,
                            *role,
                        )
                    }) || pool_resources(owner, control, pool).await?.is_some_and(
                        |resources| !resources.drives.contains(&owner.devices[drive].serial),
                    ))
                {
                    return Err(lost("原机械操作的驱动器角色已改变"));
                }
                Ok(())
            })
            .map_err(|error: ReadError| TapeError::Catalog(error.to_string()))
        },
    )
}

pub(super) async fn pool_resources(
    owner: &Active,
    control: &FdbOwnerControl,
    pool: uuid::Uuid,
) -> std::result::Result<Option<crate::logical_library::LogicalLibraryResources>, ReadError> {
    control
        .catalog
        .active_logical_pool_resources(&control.serial, control.route, owner.round, pool)
        .await
        .map_err(|error| match error.domain() {
            crate::managed_catalog::CatalogError::LogicalInventoryBlocked(detail) => {
                ReadError::Busy(detail.clone())
            }
            _ => lost(error),
        })
}

fn changer_index(owner: &Active) -> std::result::Result<usize, ReadError> {
    owner
        .devices
        .iter()
        .position(|device| device.kind == DeviceKind::Changer)
        .ok_or_else(|| lost("逻辑库没有配置换带器"))
}

fn checked_inventory(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    scope: IoScope<'_>,
) -> std::result::Result<Inventory, ReadError> {
    let checked = checked_device(owner, permit, control, changer_index(owner)?, scope);
    let result = (|| {
        let mut changer = MediumChanger::new(&checked);
        changer.load_address_map()?;
        inventory_elements(&owner.devices, &changer.read_all_status()?, true)
    })();
    checked.verify_proof().map_err(lost)?;
    result.map_err(lost)
}

fn checked_move(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    scope: IoScope<'_>,
    from: u16,
    to: u16,
) -> std::result::Result<(), ReadError> {
    let checked = checked_device(owner, permit, control, changer_index(owner)?, scope);
    let result = (|| {
        let mut changer = MediumChanger::new(&checked);
        changer.load_address_map()?;
        changer.move_medium(from, to)
    })();
    checked.verify_proof().map_err(lost)?;
    result.map_err(lost)
}

fn drive_io<T>(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    scope: IoScope<'_>,
    drive: usize,
    operation: impl FnOnce(&dyn TapeTransport) -> Result<T>,
) -> std::result::Result<T, ReadError> {
    let checked = checked_device(owner, permit, control, drive, scope);
    let result = operation(&checked);
    checked.verify_proof().map_err(lost)?;
    result.map_err(lost)
}
pub(super) fn node_operation_guard<'a>(
    owner: &Active,
    permit: &'a Permission,
    control: &'a FdbOwnerControl,
    inner: &'a dyn TapeTransport,
    task: &'a crate::managed_catalog::NodeMutationTask,
) -> fdb_operation_guard::Guard<'a, impl Fn() -> Result<()> + 'a> {
    let round = owner.round;
    operation_guard(owner, permit, inner, move || {
        futures_executor::block_on(async {
            if control
                .catalog
                .active_library_owner(&control.serial)
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))?
                != Some((control.route, round))
            {
                return Err(TapeError::Catalog("节点原操作route/owner已改变".into()));
            }
            control
                .catalog
                .require_active_library_readable(&control.serial, control.route, round)
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))?;
            let current = control
                .catalog
                .node_mutation_task(
                    &control.serial,
                    control.route,
                    task.request_epoch,
                    task.operation,
                )
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))?
                .ok_or_else(|| TapeError::Catalog("节点原任务缺失".into()))?;
            if current.fingerprint != task.fingerprint
                || current.object != task.object
                || current.pool != task.pool
                || current.namespace != task.namespace
                || !matches!(
                    current.state,
                    crate::managed_catalog::NodeMutationTaskState::Queued
                        | crate::managed_catalog::NodeMutationTaskState::Prepared
                        | crate::managed_catalog::NodeMutationTaskState::Writing
                )
            {
                return Err(TapeError::Catalog("节点原任务身份或执行阶段已改变".into()));
            }
            Ok(())
        })
    })
}

async fn binding(
    owner: &Active,
    control: &FdbOwnerControl,
    mount: &Mount,
) -> std::result::Result<(), ReadError> {
    let head = control
        .catalog
        .active_loaded_volume_head(&control.serial, &mount.barcode, control.route, owner.round)
        .await
        .map_err(lost)?
        .ok_or_else(|| lost("磁带已无当前带库归属"))?;
    if head.volume_id != mount.volume || head.pool_id != mount.pool {
        return Err(lost("卷或池身份已变化"));
    }
    Ok(())
}

pub(super) async fn policy(
    owner: &Active,
    control: &FdbOwnerControl,
    pools: &[uuid::Uuid],
    target: Option<&str>,
) -> std::result::Result<serde_json::Value, ReadError> {
    let drives = owner
        .devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Drive)
        .map(|d| d.serial.clone())
        .collect::<Vec<_>>();
    let mut all = owner
        .fdb_reads
        .values()
        .map(|m| m.pool)
        .collect::<std::collections::BTreeSet<_>>();
    all.extend(pools.iter().copied());
    let mut barcodes = owner
        .fdb_reads
        .values()
        .map(|mount| mount.barcode.clone())
        .collect::<std::collections::BTreeSet<_>>();
    if let Some(barcode) = target {
        barcodes.insert(barcode.into());
    }
    control
        .catalog
        .active_management_policy(
            &control.serial,
            control.route,
            owner.round,
            &drives,
            &all.into_iter().collect::<Vec<_>>(),
            &barcodes.into_iter().collect::<Vec<_>>(),
        )
        .await
        .map_err(lost)
}

pub(super) fn tape_allowed(policy: &serde_json::Value, barcode: &str) -> bool {
    policy["tapes"][barcode]["online"] == true && policy["tapes"][barcode]["blacklisted"] == false
}

pub(super) async fn unload(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    drive: usize,
    roles: &[char],
) -> std::result::Result<(), ReadError> {
    unload_inner(owner, permit, control, drive, roles, None, None).await
}

/// 显式维护只凭当前持久任务放行 offline 退带；固定 home，仍执行原 normal UNLOAD 流程。
pub(super) async fn unload_for_maintenance(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    task: &crate::managed_catalog::NativeDeviceTask,
    drive: usize,
    destination: u16,
) -> std::result::Result<(), ReadError> {
    if !owner.fdb_reads.contains_key(&drive) {
        authority_guard(owner, permit, control).await?;
        let state = control
            .catalog
            .native_device_status(task, owner.round)
            .await
            .map_err(lost)?;
        if state["phase"] != "move-issued"
            || state["cancel_requested"] == true
            || state["plan"]["home"] != destination
            || state["plan"]["drive_serial"] != owner.devices[drive].serial
        {
            return Err(lost("维护原任务不足以恢复退带身份"));
        }
        let barcode = task.barcode().ok_or_else(|| lost("维护原条码缺失"))?;
        let head = control
            .catalog
            .active_loaded_volume_head(&control.serial, barcode, control.route, owner.round)
            .await
            .map_err(lost)?
            .ok_or_else(|| lost("维护原卷当前归属缺失"))?;
        if state["plan"]["volume"] != head.volume_id.to_string() {
            return Err(lost("维护原卷身份已改变"));
        }
        let checked = operation_guard(owner, permit, owner.devices[drive].dev.as_ref(), || {
            let state =
                futures_executor::block_on(control.catalog.native_device_status(task, owner.round))
                    .map_err(|e| TapeError::Catalog(e.to_string()))?;
            if state["phase"] != "move-issued" || state["cancel_requested"] == true {
                return Err(TapeError::Catalog("原退带阶段或取消状态改变".into()));
            }
            Ok(())
        });
        if !TapeDrive::new(&checked).test_unit_ready().map_err(lost)? {
            return Err(lost("原卷未就绪，禁止重放LOAD恢复退带"));
        }
        let label = crate::ltfs::volume::read_label_only(&checked).map_err(lost)?;
        if label.volume_uuid != head.volume_id {
            return Err(lost("退带前实际卷UUID与原计划不符"));
        }
        checked.verify_proof().map_err(lost)?;
        drop(checked);
        owner.fdb_reads.insert(
            drive,
            Mount {
                barcode: barcode.into(),
                volume: head.volume_id,
                pool: head.pool_id,
                last_used: Instant::now(),
            },
        );
    }
    unload_inner(
        owner,
        permit,
        control,
        drive,
        &['g'],
        Some((task, destination)),
        None,
    )
    .await
}

async fn maintenance_unload_guard(
    owner: &Active,
    control: &FdbOwnerControl,
    task: &crate::managed_catalog::NativeDeviceTask,
    drive: usize,
    destination: u16,
) -> std::result::Result<(), ReadError> {
    let state = control
        .catalog
        .native_device_status(task, owner.round)
        .await
        .map_err(lost)?;
    if task.route() != control.route
        || task.request().value()["library"] != control.serial
        || !matches!(
            task.request().value()["change"]["kind"].as_str(),
            Some("media-move" | "media-unassign")
        )
        || state["phase"] != "move-issued"
        || state["cancel_requested"] == true
        || state["plan"]["home"] != destination
        || state["plan"]["drive_serial"] != owner.devices[drive].serial
        || !owner.fdb_reads.get(&drive).is_some_and(|mount| {
            task.barcode() == Some(mount.barcode.as_str())
                && state["plan"]["volume"] == mount.volume.to_string()
        })
    {
        return Err(lost("维护退带任务、原 home、介质或阶段不符"));
    }
    Ok(())
}

async fn unload_inner(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    drive: usize,
    roles: &[char],
    maintenance: Option<(&crate::managed_catalog::NativeDeviceTask, u16)>,
    intake: Option<&crate::managed_catalog::NativeMediaImport>,
) -> std::result::Result<(), ReadError> {
    owner.write_session = None;
    if let Some((task, destination)) = maintenance {
        maintenance_unload_guard(owner, control, task, drive, destination).await?;
    }
    let mount = owner
        .fdb_reads
        .get(&drive)
        .ok_or_else(|| lost("没有本轮挂载身份"))?;
    let management = policy(owner, control, &[mount.pool], Some(&mount.barcode)).await?;
    if (maintenance.is_none() && !tape_allowed(&management, &mount.barcode))
        || !roles.iter().any(|role| {
            super::super::management::drive_allowed(
                &management,
                &owner.devices[drive].serial,
                *role,
            )
        })
    {
        return Err(ReadError::Busy("只读卸带被磁带或驱动策略禁止".into()));
    }
    let _activity = permit.begin_device_activity(owner.round).map_err(lost)?;
    unload_guard(owner, permit, control, maintenance, intake, drive).await?;
    binding(owner, control, mount).await?;
    let scope = IoScope::Unload {
        mount,
        drive,
        roles,
        maintenance,
        intake,
    };
    let inventory = checked_inventory(owner, permit, control, scope)?;
    let slot = inventory
        .drives
        .iter()
        .find(|slot| slot.dev == drive)
        .ok_or_else(|| lost("挂载驱动器不在库存中"))?;
    let (barcode, home) = slot
        .loaded
        .as_ref()
        .filter(|(barcode, _)| barcode == &mount.barcode)
        .ok_or_else(|| lost("卸带前库存与本轮挂载身份不一致"))?;
    let logical = pool_resources(owner, control, mount.pool).await?;
    if let Some((task, destination)) = maintenance {
        let state = control
            .catalog
            .native_device_status(task, owner.round)
            .await
            .map_err(lost)?;
        let confirmed_home = if home.is_some() {
            *home
        } else {
            control
                .catalog
                .native_device_home(
                    &control.serial,
                    control.route,
                    owner.round,
                    barcode,
                    Some(mount.volume),
                )
                .await
                .map_err(lost)?
        };
        if state["plan"]["source"] != slot.addr || confirmed_home != Some(destination) {
            return Err(lost("维护退带的源地址或原 home 已改变"));
        }
    }
    if inventory.cleaning.contains(barcode) {
        return Err(lost("禁止卸载清洗带"));
    }
    let intake_destination = if let Some(intake) = intake {
        let progress = control
            .catalog
            .native_media_load_progress(intake, owner.round)
            .await
            .map_err(lost)?
            .ok_or_else(|| lost("原导入退带计划缺失"))?;
        let eviction = progress
            .plan
            .eviction
            .as_ref()
            .ok_or_else(|| lost("原导入退带身份缺失"))?;
        if eviction.source != slot.addr {
            return Err(lost("原退带源驱动器地址改变"));
        }
        Some(eviction.home)
    } else {
        None
    };
    let automatic_home = if maintenance.is_none() && intake.is_none() {
        let persisted = control
            .catalog
            .native_device_home(
                &control.serial,
                control.route,
                owner.round,
                barcode,
                Some(mount.volume),
            )
            .await
            .map_err(lost)?;
        automatic_home(*home, persisted)?
    } else {
        None
    };
    let destination = maintenance
        .map(|(_, home)| home)
        .or(intake_destination)
        .filter(|home| inventory.empty_slots.contains(home))
        .or_else(|| {
            (maintenance.is_none() && intake.is_none())
                .then(|| {
                    automatic_home
                        .filter(|home| inventory.empty_slots.contains(home))
                        .or_else(|| {
                            logical
                                .is_none()
                                .then(|| inventory.empty_slots.first().copied())
                                .flatten()
                        })
                })
                .flatten()
        })
        .ok_or_else(|| ReadError::Busy("没有空存储槽位可卸带".into()))?;
    if logical.as_ref().is_some_and(|resources| {
        !resources.drives.contains(&owner.devices[drive].serial)
            || !resources.storage_slots.contains(&destination)
    }) {
        return Err(ReadError::Busy(
            "原驱动器或 home 不属于池所在逻辑带库".into(),
        ));
    }
    let label = drive_io(
        owner,
        permit,
        control,
        scope,
        drive,
        crate::ltfs::volume::read_label_only,
    )?;
    if label.volume_uuid != mount.volume {
        return Err(lost("卸带前介质 UUID 不匹配"));
    }
    unload_guard(owner, permit, control, maintenance, intake, drive).await?;
    binding(owner, control, mount).await?;
    if let Some((task, destination)) = maintenance {
        maintenance_unload_guard(owner, control, task, drive, destination).await?;
    }
    if maintenance.is_none() && intake.is_none() {
        let role = roles
            .iter()
            .copied()
            .find(|role| {
                super::super::management::drive_allowed(
                    &management,
                    &owner.devices[drive].serial,
                    *role,
                )
            })
            .ok_or_else(|| lost("自动退带缺少当前可用角色"))?;
        automatic::unload_move(owner, permit, control, scope, slot, destination, role).await?;
        owner.fdb_reads.remove(&drive);
        return Ok(());
    }
    drive_io(owner, permit, control, scope, drive, |device| {
        TapeDrive::new(device).unload()
    })?;
    // UNLOAD 与 MOVE 分开核对；UNLOAD 成功后失权时绝不继续移动。
    unload_guard(owner, permit, control, maintenance, intake, drive).await?;
    binding(owner, control, mount).await?;
    if let Some((task, destination)) = maintenance {
        maintenance_unload_guard(owner, control, task, drive, destination).await?;
    }
    let before_move = checked_inventory(owner, permit, control, scope)?;
    if !before_move.empty_slots.contains(&destination)
        || !before_move.drives.iter().any(|current| {
            current.dev == drive
                && current.addr == slot.addr
                && current
                    .loaded
                    .as_ref()
                    .is_some_and(|(loaded, _)| loaded == barcode)
        })
    {
        return Err(lost("退带后库存改变，停止 MOVE"));
    }
    info!("FDB 只读卸带: {} -> 槽位 {destination:#06x}", barcode);
    checked_move(owner, permit, control, scope, slot.addr, destination)?;
    unload_guard(owner, permit, control, maintenance, intake, drive).await?;
    binding(owner, control, mount).await?;
    let after_move = checked_inventory(owner, permit, control, scope)?;
    if after_move.slots.get(barcode) != Some(&destination)
        || !after_move
            .drives
            .iter()
            .any(|current| current.dev == drive && current.loaded.is_none())
    {
        return Err(lost("卸带后的库存未确认移动结果"));
    }
    owner.fdb_reads.remove(&drive);
    Ok(())
}

fn automatic_home(
    reported: Option<u16>,
    persisted: Option<u16>,
) -> std::result::Result<Option<u16>, ReadError> {
    if matches!((reported, persisted), (Some(reported), Some(saved)) if reported != saved) {
        return Err(lost("驱动器报告的原槽位与持久 home 冲突"));
    }
    Ok(reported.or(persisted))
}

pub(super) struct SelectedDrive {
    pub drive: usize,
    pub mounted_label: Option<super::super::fdb_read::MountedReadLabel>,
}

pub(super) async fn select(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    path: &str,
    source: &ActiveReadSource,
) -> std::result::Result<SelectedDrive, ReadError> {
    select_target(
        owner,
        permit,
        control,
        status,
        Target {
            placement: source.placement(),
            index: source.source,
            read: Some((ReadSelection::Path(path), source)),
            writable: false,
            intake: None,
        },
    )
    .await
}

#[derive(Clone, Copy)]
pub(super) enum ReadSelection<'a> {
    Path(&'a str),
    Replica(&'a crate::managed_catalog::ReplicaRead),
}

impl ReadSelection<'_> {
    pub(super) async fn resolve(
        self,
        control: &FdbOwnerControl,
        round: u64,
    ) -> crate::managed_catalog::Result<Option<ActiveReadSource>> {
        match self {
            Self::Path(path) => {
                control
                    .catalog
                    .resolve_active_read_source_for_owner(
                        &control.serial,
                        path.as_bytes(),
                        control.route,
                        round,
                    )
                    .await
            }
            Self::Replica(selection) => {
                if selection.serial != control.serial {
                    return Err(crate::managed_catalog::CatalogError::Invalid(
                        "副本不属于当前库",
                    ));
                }
                control
                    .catalog
                    .resolve_replica_read(selection, control.route, round)
                    .await
                    .map(Some)
            }
        }
    }
}

pub(super) async fn select_replica(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    selection: &crate::managed_catalog::ReplicaRead,
    source: &ActiveReadSource,
) -> std::result::Result<usize, ReadError> {
    select_target(
        owner,
        permit,
        control,
        status,
        Target {
            placement: source.placement(),
            index: source.source,
            read: Some((ReadSelection::Replica(selection), source)),
            writable: false,
            intake: None,
        },
    )
    .await
    .map(|selected| selected.drive)
}

pub(super) async fn select_write(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    placement: &VolumePlacement,
    index: ActiveIndexIdentity,
) -> std::result::Result<usize, ReadError> {
    select_target(
        owner,
        permit,
        control,
        status,
        Target {
            placement,
            index,
            read: None,
            writable: true,
            intake: None,
        },
    )
    .await
    .map(|selected| selected.drive)
}

#[derive(Clone, Copy)]
struct Target<'a> {
    placement: &'a VolumePlacement,
    index: ActiveIndexIdentity,
    read: Option<(ReadSelection<'a>, &'a ActiveReadSource)>,
    writable: bool,
    intake: Option<&'a crate::managed_catalog::NativeMediaImport>,
}

pub(super) async fn select_intake(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    intake: &crate::managed_catalog::NativeMediaImport,
) -> std::result::Result<usize, ReadError> {
    let state = control
        .catalog
        .native_media_status(intake, owner.round)
        .await
        .map_err(lost)?;
    if state["abort"] == true {
        return Err(ReadError::Busy("介质接入已请求回滚".into()));
    }
    let volume = intake
        .assigned_volume()
        .map_err(lost)?
        .unwrap_or(uuid::Uuid::nil());
    let placement = VolumePlacement {
        volume_id: volume,
        namespace: control.route.route.namespace,
        pool_id: intake.pool(),
        library_serial: control.serial.clone(),
        barcode: intake.barcode().into(),
    };
    let index = ActiveIndexIdentity {
        volume_uuid: volume,
        generation: 0,
        location: crate::ltfs::index::IndexLocation {
            partition: 'b',
            start_block: 0,
        },
        sha256: [0; 32],
        incremental: false,
    };
    intake_load::select(
        owner,
        permit,
        control,
        status,
        Target {
            placement: &placement,
            index,
            read: None,
            writable: false,
            intake: Some(intake),
        },
    )
    .await
}

async fn select_target(
    owner: &mut Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    status: &SharedStatus,
    target: Target<'_>,
) -> std::result::Result<SelectedDrive, ReadError> {
    let placement = target.placement;
    let barcode = &placement.barcode;
    if target.intake.is_none() && owner.fdb_pending_import.contains(barcode) {
        return Err(ReadError::Busy(format!(
            "磁带 {barcode} 的索引尚未导入，请执行 tape import"
        )));
    }
    let pool = placement.pool_id.to_string();
    let logical = pool_resources(owner, control, placement.pool_id).await?;
    let management = policy(owner, control, &[placement.pool_id], Some(barcode)).await?;
    if target.writable {
        fdb_monitor::write_allowed(owner, control, barcode, false).await?;
        let restriction = management["pools"][&pool]["mediarestriction"]
            .as_str()
            .ok_or_else(|| lost("FDB 池介质限制缺失"))?;
        if restriction != "none" && !barcode.ends_with(restriction) {
            return Err(ReadError::Busy("池介质限制禁止写入目标磁带".into()));
        }
    }
    if !tape_allowed(&management, barcode) {
        return Err(ReadError::Busy("磁带离线或在黑名单中".into()));
    }
    intake_guard(owner, permit, control, target.intake).await?;
    let scope = IoScope::Target(target);
    let inventory = checked_inventory(owner, permit, control, scope)?;
    if inventory.cleaning.contains(barcode) {
        return Err(ReadError::Failed("清洗带不能执行 LTFS 读取".into()));
    }
    let allowed = |drive: usize| {
        logical
            .as_ref()
            .is_none_or(|resources| resources.drives.contains(&owner.devices[drive].serial))
            && super::super::management::drive_allowed(
                &management,
                &owner.devices[drive].serial,
                if target.writable { 'm' } else { 'r' },
            )
    };
    if let Some(slot) = inventory.drives.iter().find(|slot| {
        slot.loaded
            .as_ref()
            .is_some_and(|(loaded, _)| loaded == barcode)
    }) {
        if !allowed(slot.dev) {
            return Err(ReadError::Busy("目标驱动器没有读取资格".into()));
        }
        if let Some(logical) = &logical {
            let Some((_, home)) = &slot.loaded else {
                return Err(lost("目标驱动器库存已改变"));
            };
            let home = match *home {
                Some(home) => Some(home),
                None => control
                    .catalog
                    .native_device_home(
                        &control.serial,
                        control.route,
                        owner.round,
                        barcode,
                        Some(target.index.volume_uuid),
                    )
                    .await
                    .map_err(lost)?,
            };
            if home.is_none_or(|home| !logical.storage_slots.contains(&home)) {
                return Err(ReadError::Busy(
                    "已装载磁带的 home 未归属当前逻辑带库".into(),
                ));
            }
        }
        if target.writable {
            let checked = checked_device(owner, permit, control, slot.dev, scope);
            let raw = crate::scsi::transport::retry_unit_attention(
                "FDB 写入密度能力查询",
                || TapeDrive::new(&checked).report_density_support(false),
            );
            checked.verify_proof().map_err(lost)?;
            let raw = raw.map_err(lost)?;
            if !super::super::scheduling::densities(&raw).is_some_and(|densities| {
                super::super::scheduling::compatible(&densities, barcode, true)
            }) {
                return Err(ReadError::Busy("已装载驱动器不支持目标密度写入".into()));
            }
        }
        // 恢复阶段已验证并登记已有受管介质；没有挂载身份时不可自动把它当作可淘汰读带。
        if let Some(mount) = owner.fdb_reads.get_mut(&slot.dev) {
            if mount.barcode != *barcode
                || mount.volume != target.index.volume_uuid
                || mount.pool != placement.pool_id
            {
                return Err(lost("已装载介质与本轮挂载记录不一致"));
            }
            mount.last_used = Instant::now();
        } else if target.intake.is_none() {
            // Recovery deliberately skipped LOAD while a mechanical gate was
            // unresolved. An explicit read may now thread only its exact bound
            // volume; ActiveMediaReader verifies label/index before publishing.
            let head = control
                .catalog
                .active_loaded_volume_head(&control.serial, barcode, control.route, owner.round)
                .await
                .map_err(lost)?
                .ok_or_else(|| lost("读取目标没有当前归属"))?;
            if head.volume_id != target.index.volume_uuid || head.pool_id != placement.pool_id {
                return Err(lost("按需装载的当前卷或池身份不符"));
            }
            intake_guard(owner, permit, control, target.intake).await?;
            automatic::load(owner, permit, control, target, slot.dev, slot.addr).await?;
            intake_guard(owner, permit, control, target.intake).await?;
        }
        if target.writable && target.intake.is_none() && owner.fdb_reads.contains_key(&slot.dev) {
            fdb_monitor::sample(
                owner,
                permit,
                control,
                slot.dev,
                barcode,
                target.index.volume_uuid,
            )
            .await?;
            fdb_monitor::write_allowed(owner, control, barcode, false).await?;
        }
        return Ok(SelectedDrive {
            drive: slot.dev,
            mounted_label: None,
        });
    }
    let from = *inventory
        .slots
        .get(barcode)
        .ok_or_else(|| ReadError::Busy("目标磁带不在可调度存储槽位中".into()))?;
    if logical
        .as_ref()
        .is_some_and(|resources| !resources.storage_slots.contains(&from))
    {
        return Err(ReadError::Busy(
            "目标磁带不在所属逻辑带库的存储槽位内".into(),
        ));
    }
    let mut compatible = Vec::new();
    for slot in inventory.drives.iter().filter(|slot| allowed(slot.dev)) {
        let checked = checked_device(owner, permit, control, slot.dev, scope);
        let raw =
            crate::scsi::transport::retry_unit_attention("FDB 读取密度能力查询", || {
                TapeDrive::new(&checked).report_density_support(false)
            });
        checked.verify_proof().map_err(lost)?;
        match raw {
            Ok(raw)
                if super::super::scheduling::densities(&raw).is_some_and(|densities| {
                    super::super::scheduling::compatible(&densities, barcode, target.writable)
                }) =>
            {
                compatible.push(slot.dev)
            }
            Err(error) if ownership_lost(&error) => return Err(lost(error)),
            Err(error) => warn!("FDB 只读调度跳过未知密度能力驱动器: {error}"),
            _ => {}
        }
    }
    let limit = management["pools"][&pool]["mountlimit"]
        .as_str()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or_else(|| lost("FDB 池挂载上限缺失"))?;
    // Physical occupancy consumes quota even when policy forbids reading or
    // retiring that mount. The eviction registry is not an occupancy census.
    let mut occupied = 0;
    if limit != 0 {
        for slot in &inventory.drives {
            if let Some((loaded, _)) = &slot.loaded
                && let Some(assignment) = control
                    .catalog
                    .tape_assignment(&control.serial, loaded)
                    .await
                    .map_err(lost)?
            {
                if assignment.namespace != control.route.route.namespace {
                    return Err(lost("已装载磁带属于另一个命名空间"));
                }
                occupied += usize::from(assignment.pool_id == placement.pool_id);
            }
        }
    }
    let at_limit = limit != 0 && occupied >= limit;
    let empty = inventory
        .drives
        .iter()
        .find(|slot| slot.loaded.is_none() && compatible.contains(&slot.dev))
        .map(|slot| slot.dev);
    let drive = if let Some(empty) = empty.filter(|_| !at_limit) {
        empty
    } else {
        let victim = owner
            .fdb_reads
            .iter()
            .filter(|(drive, mount)| {
                // An empty compatible drive can receive the target after we
                // retire a same-pool mount on a different-generation drive.
                (empty.is_some() && at_limit || compatible.contains(drive))
                    && (!at_limit || mount.pool == placement.pool_id)
                    && allowed(**drive)
                    && tape_allowed(&management, &mount.barcode)
            })
            .min_by_key(|(_, mount)| mount.last_used)
            .map(|(drive, _)| *drive)
            .ok_or_else(|| ReadError::Busy("没有兼容空驱动器或可卸下的本轮受管读带".into()))?;
        // The old mount may have served a different operation before a policy
        // change. Retirement belongs to this request's current role.
        unload_inner(
            owner,
            permit,
            control,
            victim,
            &[if target.writable { 'm' } else { 'r' }],
            None,
            target.intake,
        )
        .await?;
        if at_limit && occupied > limit {
            return Box::pin(select_target(owner, permit, control, status, target)).await;
        }
        empty.unwrap_or(victim)
    };
    intake_guard(owner, permit, control, target.intake).await?;
    if let Some((file, source)) = target.read {
        if file
            .resolve(control, owner.round)
            .await
            .map_err(lost)?
            .as_ref()
            != Some(source)
        {
            return Err(ReadError::Busy("文件副本在装载前改变，请重试".into()));
        }
    } else if let Some(intake) = target.intake {
        let state = control
            .catalog
            .native_media_status(intake, owner.round)
            .await
            .map_err(lost)?;
        if state["abort"] == true {
            return Err(ReadError::Busy("介质接入已请求回滚".into()));
        }
    } else {
        let head = control
            .catalog
            .active_loaded_volume_head(&control.serial, barcode, control.route, owner.round)
            .await
            .map_err(lost)?
            .ok_or_else(|| lost("写入卷归属已失效"))?;
        if head.index != target.index || head.pool_id != placement.pool_id {
            return Err(lost("写入卷在装载前改变"));
        }
    }
    let before = checked_inventory(owner, permit, control, scope)?;
    let destination = before
        .drives
        .iter()
        .find(|slot| slot.dev == drive && slot.loaded.is_none())
        .ok_or_else(|| lost("装载前目标驱动器已非空"))?
        .addr;
    if before.slots.get(barcode) != Some(&from) || before.cleaning.contains(barcode) {
        return Err(lost("装载前目标条码或槽位改变"));
    }
    info!("FDB 只读装载: {barcode} -> {}", owner.devices[drive].serial);
    automatic::move_in(owner, permit, control, target, drive, from, destination).await?;
    // A read can use the original MOVE confirmation. LOAD admission checks
    // authority again, observes TUR, and rechecks inventory before issuing LOAD.
    if target.read.is_none() {
        intake_guard(owner, permit, control, target.intake).await?;
        let after = checked_inventory(owner, permit, control, scope)?;
        if !after.empty_slots.contains(&from)
            || !after.drives.iter().any(|slot| {
                slot.dev == drive
                    && slot.addr == destination
                    && slot
                        .loaded
                        .as_ref()
                        .is_some_and(|(loaded, _)| loaded == barcode)
            })
        {
            return Err(lost("装载后的库存未确认移动结果"));
        }
    }
    automatic::load(owner, permit, control, target, drive, destination).await?;
    intake_guard(owner, permit, control, target.intake).await?;
    if target.intake.is_some() {
        // Intake owns label/format validation and its durable failure/undo.
        // A blank or foreign cartridge is a rejected source, not evidence
        // that the already verified owner or MOVE result was lost.
        return Ok(SelectedDrive {
            drive,
            mounted_label: None,
        });
    }
    // This observation belongs to the just-completed guarded LOAD and this
    // request only. The reader checks the drive epoch again before using it.
    let (volume, mounted_label) = drive_io(owner, permit, control, scope, drive, |device| {
        let label = crate::ltfs::volume::read_label_only(device)?;
        let volume = label.volume_uuid;
        let observed = match target.read {
            Some((ReadSelection::Path(_), _)) => {
                super::super::fdb_read::MountedReadLabel::witnessed(label, device)
            }
            _ => None,
        };
        Ok((volume, observed))
    })?;
    if volume != target.index.volume_uuid {
        return Err(lost("装载后磁带 UUID 不匹配"));
    }
    let mount = Mount {
        barcode: barcode.clone(),
        volume,
        pool: placement.pool_id,
        last_used: Instant::now(),
    };
    binding(owner, control, &mount).await?;
    owner.fdb_reads.insert(drive, mount);
    if target.writable {
        fdb_monitor::sample(owner, permit, control, drive, barcode, volume).await?;
        fdb_monitor::write_allowed(owner, control, barcode, false).await?;
    }
    Ok(SelectedDrive {
        drive,
        mounted_label,
    })
}

/// Recovery obeys the same durable automatic command and per-CDB authority as requests.
pub(super) fn recovery_inventory(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
) -> std::result::Result<Inventory, ReadError> {
    checked_inventory(owner, permit, control, IoScope::LibraryObservation)
}
pub(super) async fn recovery_load(
    owner: &Active,
    permit: &Permission,
    control: &FdbOwnerControl,
    placement: &VolumePlacement,
    index: ActiveIndexIdentity,
    writable: bool,
    slot: &DriveSlot,
) -> std::result::Result<(), ReadError> {
    if let Some(logical) = pool_resources(owner, control, placement.pool_id).await? {
        let home = slot
            .loaded
            .as_ref()
            .filter(|(barcode, _)| barcode == &placement.barcode)
            .ok_or_else(|| lost("恢复装载的原介质不在驱动器"))?
            .1;
        let home = match home {
            Some(home) => Some(home),
            None => control
                .catalog
                .native_device_home(
                    &control.serial,
                    control.route,
                    owner.round,
                    &placement.barcode,
                    Some(index.volume_uuid),
                )
                .await
                .map_err(lost)?,
        };
        if !logical.drives.contains(&owner.devices[slot.dev].serial)
            || home.is_none_or(|home| !logical.storage_slots.contains(&home))
        {
            return Err(ReadError::Busy(
                "恢复装载的原驱动器或 home 不属于目标逻辑带库".into(),
            ));
        }
    }
    automatic::load(
        owner,
        permit,
        control,
        Target {
            placement,
            index,
            read: None,
            writable,
            intake: None,
        },
        slot.dev,
        slot.addr,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_home_reconciles_reported_and_persisted_evidence() {
        for (reported, persisted, expected) in [
            (None, None, None),
            (Some(100), None, Some(100)),
            (None, Some(100), Some(100)),
            (Some(100), Some(100), Some(100)),
        ] {
            assert_eq!(automatic_home(reported, persisted).unwrap(), expected);
        }
        assert!(matches!(
            automatic_home(Some(100), Some(101)),
            Err(ReadError::Lost(_))
        ));
    }

    #[test]
    fn tape_policy_requires_explicit_native_flags_and_ignores_legacy_markers() {
        assert!(!tape_allowed(&serde_json::json!({}), "TAPE0"));
        assert!(!tape_allowed(
            &serde_json::json!({"tapes":{"TAPE0":{"offline":null,"blacklist":null}}}),
            "TAPE0"
        ));
        assert!(!tape_allowed(
            &serde_json::json!({"tapes":{"TAPE0":{"online":true}}}),
            "TAPE0"
        ));
        assert!(!tape_allowed(
            &serde_json::json!({"tapes":{"TAPE0":{"online":"true","blacklisted":false}}}),
            "TAPE0"
        ));
        for (online, blacklisted) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(
                tape_allowed(
                    &serde_json::json!({"tapes":{"TAPE0":{"online":online,"blacklisted":blacklisted,"offline":"poison","blacklist":"poison","cleaning":true}}}),
                    "TAPE0"
                ),
                online && !blacklisted
            );
        }
    }
    use crate::changer::element::ElementStatus;

    fn devices() -> Vec<ManagedDevice> {
        vec![ManagedDevice {
            name: "drive".into(),
            serial: "D001".into(),
            kind: DeviceKind::Drive,
            dev: Box::new(ClosedTransport),
        }]
    }
    fn drive() -> ElementStatus {
        ElementStatus {
            address: 20,
            element_type: ElementType::DataTransfer,
            full: false,
            accessible: Some(true),
            exception: false,
            asc: 0,
            ascq: 0,
            disabled: false,
            medium_type: None,
            volume_tag: None,
            source_address: None,
            drive_id: Some("D001".into()),
        }
    }
    fn cartridge() -> ElementStatus {
        ElementStatus {
            address: 1000,
            element_type: ElementType::Storage,
            full: true,
            accessible: Some(true),
            exception: false,
            asc: 0,
            ascq: 0,
            disabled: false,
            medium_type: Some(1),
            volume_tag: Some("TEST01L8".into()),
            source_address: None,
            drive_id: None,
        }
    }
    #[test]
    fn strict_inventory_distinguishes_empty_from_unknown_and_rejects_duplicates() {
        let devices = devices();
        let good = inventory_elements(&devices, &[drive(), cartridge()], true).unwrap();
        assert_eq!(good.slots["TEST01L8"], 1000);
        assert!(good.drives[0].loaded.is_none());
        let mut unknown = drive();
        unknown.full = true;
        assert!(inventory_elements(&devices, &[unknown, cartridge()], true).is_err());
        let mut duplicate = drive();
        duplicate.full = true;
        duplicate.volume_tag = Some("TEST01L8".into());
        assert!(inventory_elements(&devices, &[duplicate, cartridge()], true).is_err());
        let mut duplicate_address = cartridge();
        duplicate_address.address = 20;
        assert!(inventory_elements(&devices, &[drive(), duplicate_address], true).is_err());
    }
    #[test]
    fn strict_inventory_requires_unique_configured_drive_mapping_and_tracks_cleaning() {
        let mut devices = devices();
        let mut cleaning = cartridge();
        cleaning.medium_type = Some(2);
        assert!(
            inventory_elements(&devices, &[drive(), cleaning], true)
                .unwrap()
                .cleaning
                .contains("TEST01L8")
        );
        let mut missing = drive();
        missing.drive_id = None;
        assert!(inventory_elements(&devices, &[missing], true).is_err());
        let mut second = drive();
        second.address = 21;
        assert!(inventory_elements(&devices, &[drive(), second], true).is_err());
        devices.push(ManagedDevice {
            name: "other".into(),
            serial: "D001-extra".into(),
            kind: DeviceKind::Drive,
            dev: Box::new(ClosedTransport),
        });
        assert!(inventory_elements(&devices, &[drive()], true).is_err());
    }
}
