use super::drive_read::catalog;
use super::executor::{DeviceCatalog, require_handoff_released};
use crate::error::Result;
use crate::managed_catalog::{DriveReadClaim, ReleaseWork};
use crate::scsi::{reservation, transport::TapeTransport};

/// Run from the device actor, between commands. Recovery of an issued
/// release only probes PR and publishes evidence; it never resends PR OUT.
pub(super) async fn poll(
    control: &DeviceCatalog,
    serial: &str,
    active: Option<(DriveReadClaim, &dyn TapeTransport)>,
    open: &(dyn Fn() -> Result<Box<dyn TapeTransport + Send>> + Send + Sync),
) -> Result<bool> {
    let Some((operation, work)) = control
        .catalog
        .drive_release_work(
            &control.serial,
            control.route,
            serial,
            active.map(|(claim, _)| claim),
        )
        .await
        .map_err(catalog)?
    else {
        return Ok(false);
    };
    match work {
        ReleaseWork::Release(key) => {
            let (_, device) = active.expect("只有原执行器可释放原 PR");
            reservation::clear_reload_registration(device, key)?;
            require_handoff_released(device)?;
        }
        ReleaseWork::Observe => {
            // Use an independent discovery handle for PR IN only.
            let device = open()?;
            require_handoff_released(device.as_ref())?;
        }
    }
    control
        .catalog
        .confirm_drive_release_device(&control.serial, control.route, serial, operation)
        .await
        .map_err(catalog)?;
    Ok(true)
}

/// Acquire only this device and only from an empty PR domain. A durable issue
/// can be observed with its original key after a lost reply.
pub(super) async fn fence_reload(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn TapeTransport,
    claim: DriveReadClaim,
) -> Result<Option<uuid::Uuid>> {
    use crate::error::TapeError;
    use crate::managed_catalog::DeviceReload;
    let catalog = &control.catalog;
    let Some(work) = catalog
        .drive_reload_work(&control.serial, control.route, serial)
        .await
        .map_err(self::catalog)?
    else {
        return Ok(None);
    };
    let key = claim.reservation();
    let own_key = |status: &reservation::PrStatus, holder: reservation::ReservationKey| {
        status.keys == [holder.0]
            && status.holder == Some((holder.0, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
    };
    let (operation, fresh, prior) = match work {
        DeviceReload::Waiting(operation) => {
            let before = reservation::read_handoff_status(device)?;
            if before.holder.is_some() || !before.keys.is_empty() {
                let reason = "设备仍有外部预留或注册，等待注销";
                catalog
                    .block_drive_reload(
                        &control.serial,
                        control.route,
                        serial,
                        operation,
                        None,
                        reason,
                    )
                    .await
                    .map_err(self::catalog)?;
                return Err(TapeError::NotReady(reason.into()));
            }
            (operation, true, None)
        }
        DeviceReload::Issued {
            operation,
            claim: original,
            ..
        } if original == claim => (operation, false, None),
        DeviceReload::Issued {
            operation,
            claim: original,
            predecessor,
        } => {
            let observed = reservation::read_handoff_status(device)?;
            let known_holder = [Some(original), predecessor]
                .into_iter()
                .flatten()
                .find(|holder| own_key(&observed, holder.reservation()));
            let takeover = known_holder.filter(|holder| {
                original.round < claim.round
                    && original.node != claim.node
                    && holder.node != claim.node
            });
            if let Some(holder) = takeover {
                (operation, true, Some((original, holder)))
            } else {
                let reason = "原设备加载未结清，须核对原 PR 或执行离线加载恢复";
                catalog
                    .block_drive_reload(
                        &control.serial,
                        control.route,
                        serial,
                        operation,
                        Some(original),
                        reason,
                    )
                    .await
                    .map_err(self::catalog)?;
                return Err(TapeError::NotReady(reason.into()));
            }
        }
    };
    if fresh
        && !catalog
            .issue_drive_reload(
                &control.serial,
                control.route,
                serial,
                operation,
                claim,
                prior,
            )
            .await
            .map_err(self::catalog)?
    {
        return Err(TapeError::NotReady("设备加载原发令已变化".into()));
    }
    let require = || {
        futures_executor::block_on(catalog.require_drive_reload_issue(
            &control.serial,
            control.route,
            serial,
            operation,
            claim,
        ))
        .map_err(self::catalog)
    };
    let checked = super::executor::fdb_operation_guard::Guard::new(device, require);
    let attempt = match (fresh, prior) {
        (true, None) => reservation::reserve_for_reload(&checked, key),
        (true, Some((_, holder))) => {
            reservation::fence_expected(&checked, key, Some(holder.reservation())).and_then(
                |outcome| match outcome {
                    reservation::FenceOutcome::Fenced { .. } => Ok(()),
                    _ => Err(TapeError::NotReady("设备原加载预留未完成接续".into())),
                },
            )
        }
        (false, _) => checked.verify_proof(),
    };
    // The result of a completed PR command can be observed even if its
    // original authority guard latched the missing reply.
    require()?;
    let verified = reservation::read_handoff_status(device).and_then(|status| {
        if own_key(&status, key) {
            Ok(())
        } else {
            Err(TapeError::NotReady(
                "原设备加载未取得可核验的独占预留".into(),
            ))
        }
    });
    if let Err(error) = verified {
        let reason = attempt.err().unwrap_or(error);
        catalog
            .block_drive_reload(
                &control.serial,
                control.route,
                serial,
                operation,
                Some(claim),
                &reason.to_string(),
            )
            .await
            .map_err(self::catalog)?;
        return Err(reason);
    }
    require()?;
    Ok(Some(operation))
}
