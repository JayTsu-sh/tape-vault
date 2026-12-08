use super::drive_read::catalog;
use super::executor::{FdbOwnerControl, require_handoff_released};
use crate::error::Result;
use crate::managed_catalog::{DriveReadClaim, ReleaseWork};
use crate::scsi::{reservation, transport::TapeTransport};

/// Run from the device actor, between commands. Recovery of an issued
/// release only probes PR and publishes evidence; it never resends PR OUT.
pub(super) async fn poll(
    control: &FdbOwnerControl,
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
