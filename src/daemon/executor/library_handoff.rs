use super::*;
use crate::managed_catalog::{CatalogError, LibraryHandoff, LibraryHandoffPhase as Phase};
#[cfg(test)]
use crate::scsi::cdb;

fn scope(devices: &[ManagedDevice], serial: &str) -> Result<Vec<String>> {
    let mut ids: Vec<_> = devices.iter().map(|d| d.serial.clone()).collect();
    ids.sort_unstable();
    if ids.len() < 2
        || ids.windows(2).any(|p| p[0] == p[1])
        || devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Changer)
            .count()
            != 1
        || !devices
            .iter()
            .any(|d| d.kind == DeviceKind::Changer && d.serial == serial)
    {
        return Err(TapeError::NotReady("带库机械手或驱动器身份不完整".into()));
    }
    Ok(ids)
}

fn released(devices: &[ManagedDevice], original: &LibraryHandoff) -> Result<Vec<String>> {
    let observed = scope(devices, &original.library_serial)?;
    if observed != original.devices {
        return Err(TapeError::NotReady("交还设备身份或作用范围变化".into()));
    }
    for device in devices {
        require_handoff_released(device.dev.as_ref())?;
    }
    Ok(observed)
}

pub(crate) fn require_handoff_released(device: &dyn ScsiTransport) -> Result<()> {
    let observed = reservation::read_handoff_status(device)?;
    if observed
        .keys
        .iter()
        .any(|&key| ReservationKey(key).is_ours())
        || observed
            .holder
            .is_some_and(|(key, _)| ReservationKey(key).is_ours())
    {
        return Err(TapeError::NotReady(format!(
            "{} 仍持有本系统预留或注册",
            device.identity()
        )));
    }
    Ok(())
}

/// The caller must keep all device executors stopped and all previously
/// submitted commands drained throughout this read-only observation.
pub async fn verify_library_release_offline(
    catalog: &crate::managed_catalog::ManagedCatalog,
    serial: &str,
    namespace: uuid::Uuid,
    operation: uuid::Uuid,
    provider: &dyn DeviceProvider,
) -> Result<LibraryHandoff> {
    let catalog_error = |error: CatalogError| TapeError::Catalog(error.to_string());
    let route = catalog
        .active_library_route(serial)
        .await
        .map_err(catalog_error)?
        .filter(|route| route.route.namespace == namespace)
        .ok_or_else(|| TapeError::NotReady("离线核验的带库 namespace 不符".into()))?;
    if catalog
        .drive_ha_devices(serial, route)
        .await
        .map_err(catalog_error)?
        .is_none()
    {
        return Err(TapeError::NotReady("原带库尚未启用逐设备HA".into()));
    }
    let current = catalog
        .library_handoff(serial, route, None)
        .await
        .map_err(catalog_error)?
        .filter(|row| {
            row.operation == operation && matches!(row.phase, Phase::Releasing | Phase::Released)
        })
        .ok_or_else(|| TapeError::NotReady("须指定当前交还的原操作 ID".into()))?;
    if current.phase == Phase::Released {
        return Ok(current);
    }
    catalog
        .require_offline_drive_release_drained(serial, route, operation)
        .await
        .map_err(catalog_error)?;
    let devices = provider.open_all()?;
    let observed = released(&devices, &current)?;
    catalog
        .complete_offline_drive_release(route, &current, &observed)
        .await
        .map_err(catalog_error)
}

/// The caller must keep all executors and external applications stopped and
/// all previously submitted commands drained through the catalog commit.
pub async fn verify_library_acquire_offline(
    catalog: &crate::managed_catalog::ManagedCatalog,
    serial: &str,
    namespace: uuid::Uuid,
    operation: uuid::Uuid,
    configured: &[String],
    provider: &dyn DeviceProvider,
) -> Result<LibraryHandoff> {
    let catalog_error = |error: CatalogError| TapeError::Catalog(error.to_string());
    let route = catalog
        .active_library_route(serial)
        .await
        .map_err(catalog_error)?
        .filter(|route| route.route.namespace == namespace)
        .ok_or_else(|| TapeError::NotReady("离线加载核验的带库 namespace 不符".into()))?;
    let current = catalog
        .library_handoff(serial, route, None)
        .await
        .map_err(catalog_error)?
        .filter(|row| {
            row.operation == operation && matches!(row.phase, Phase::Acquiring | Phase::Blocked)
        })
        .ok_or_else(|| TapeError::NotReady("须指定当前待恢复的原加载操作 ID".into()))?;
    let active = catalog
        .drive_ha_devices(serial, route)
        .await
        .map_err(catalog_error)?;
    if current.devices != configured || active.as_deref() != Some(configured) {
        return Err(TapeError::NotReady(
            "离线加载配置与原操作及 FDB 的设备范围不符".into(),
        ));
    }
    let devices = provider.open_all()?;
    let observed = scope(&devices, serial)?;
    if observed != current.devices {
        return Err(TapeError::NotReady("离线加载核验的设备范围变化".into()));
    }
    for device in &devices {
        let status = reservation::read_handoff_status(device.dev.as_ref())?;
        if status.holder.is_some() || !status.keys.is_empty() {
            return Err(TapeError::NotReady(format!(
                "设备 {} 仍有预留或注册，不能重新开始原加载",
                device.serial
            )));
        }
    }
    catalog
        .reset_offline_library_acquire(route, &current, &observed)
        .await
        .map_err(catalog_error)
}

pub(crate) struct OfflineLogicalLibraryInventory {
    pub(crate) release: LibraryHandoff,
    pub(crate) observation: serde_json::Value,
}

/// Resolve the FDB device scope before the offline activation CLI opens devices.
pub async fn logical_activation_device_scope(
    catalog: &crate::managed_catalog::ManagedCatalog,
    serial: &str,
) -> Result<crate::daemon::multilib::LibraryConfig> {
    let catalog_error = |error: CatalogError| TapeError::Catalog(error.to_string());
    if let Some(library) = catalog
        .get_managed_library(serial)
        .await
        .map_err(catalog_error)?
    {
        return Ok(library.to_library_config());
    }
    let reason = if catalog
        .active_library_route(serial)
        .await
        .map_err(catalog_error)?
        .is_some()
    {
        format!(
            "带库 {serial} 只有旧 FDB Active 路由，缺少权威设备清单。本版本无法离线启用逻辑带库，请使用支持该旧路由的版本完成维护"
        )
    } else {
        format!("FDB 中不存在已纳管带库 {serial}")
    };
    Err(TapeError::NotReady(reason))
}

/// 在原设备组已交还且所有执行器离线时，预览或提交一次性迁移。
pub async fn activate_logical_library_offline(
    catalog: &crate::managed_catalog::ManagedCatalog,
    serial: &str,
    namespace: uuid::Uuid,
    operation: uuid::Uuid,
    release: uuid::Uuid,
    expected_plan: Option<&str>,
    provider: &dyn DeviceProvider,
) -> Result<serde_json::Value> {
    match activate_logical_library_offline_checked(
        catalog,
        serial,
        namespace,
        operation,
        release,
        expected_plan,
        provider,
    )
    .await
    {
        Err(error)
            if expected_plan.is_none()
                && !operation.is_nil()
                && !release.is_nil()
                && operation != release =>
        {
            catalog
                .preview_blocked_logical_activation(
                    serial,
                    namespace,
                    operation,
                    release,
                    &error.to_string(),
                )
                .await
                .map_err(|e| TapeError::Catalog(e.to_string()))
        }
        result => result,
    }
}

async fn activate_logical_library_offline_checked(
    catalog: &crate::managed_catalog::ManagedCatalog,
    serial: &str,
    namespace: uuid::Uuid,
    operation: uuid::Uuid,
    release: uuid::Uuid,
    expected_plan: Option<&str>,
    provider: &dyn DeviceProvider,
) -> Result<serde_json::Value> {
    if operation.is_nil()
        || release.is_nil()
        || operation == release
        || expected_plan.is_some_and(|sha| {
            sha.len() != 64
                || !sha
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
    {
        return Err(TapeError::NotReady(
            "原启用、交还 UUID 或计划摘要无效".into(),
        ));
    }
    let catalog_error = |error: CatalogError| TapeError::Catalog(error.to_string());
    let route = catalog
        .active_library_route(serial)
        .await
        .map_err(catalog_error)?
        .filter(|route| route.route.namespace == namespace)
        .ok_or_else(|| TapeError::NotReady("启用逻辑带库的原 namespace 不符".into()))?;
    if let Some(receipt) = catalog
        .find_original_logical_activation(serial, route, operation, release, expected_plan)
        .await
        .map_err(catalog_error)?
    {
        return Ok(receipt);
    }
    let original = catalog
        .library_handoff(serial, route, None)
        .await
        .map_err(catalog_error)?
        .filter(|row| row.operation == release && row.phase == Phase::Released)
        .ok_or_else(|| TapeError::NotReady("须先确认原整库交还已完成".into()))?;
    let devices = provider.open_all()?;
    if scope(&devices, serial)? != original.devices {
        return Err(TapeError::NotReady("当前设备组与原交还设备组不符".into()));
    }
    let ensure_unreserved = || -> Result<()> {
        for device in &devices {
            let status = reservation::read_handoff_status(device.dev.as_ref())?;
            if !status.keys.is_empty() || status.holder.is_some() {
                return Err(TapeError::NotReady(format!(
                    "{} 仍有持有者或注册，暂不能启用逻辑带库",
                    device.serial
                )));
            }
        }
        Ok(())
    };
    ensure_unreserved()?;
    let node = ReservationKey(original.release_key).node();
    let observation = management::observe_devices(&devices, node, original.owner_epoch)?;
    ensure_unreserved()?;
    let proof = OfflineLogicalLibraryInventory {
        release: original,
        observation,
    };
    catalog
        .publish_logical_library_activation(route, &proof, operation, expected_plan)
        .await
        .map_err(catalog_error)
}

#[cfg(test)]
mod tests;
