use super::drive::catalog;
use super::executor::{DeviceCatalog, require_handoff_released};
use crate::error::Result;
use crate::managed_catalog::{DeviceClaim, DeviceReleaseWork};
use crate::scsi::{reservation, transport::ScsiTransport};

struct FenceTransport<'a> {
    io: &'a dyn ScsiTransport,
    control: &'a DeviceCatalog,
    serial: &'a str,
    claim: DeviceClaim,
}

impl ScsiTransport for FenceTransport<'_> {
    fn identity(&self) -> &str {
        self.io.identity()
    }

    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<crate::scsi::device::ScsiResult> {
        self.io.execute_no_data(cdb, timeout)
    }

    fn execute_read(
        &self,
        cdb: &[u8],
        data: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        self.io.execute_read(cdb, data, timeout)
    }

    fn execute_write(
        &self,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        let result = self.io.execute_write(cdb, data, timeout)?;
        if cdb.first() == Some(&crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT)
            && cdb.get(1).is_some_and(|action| action & 0x1f == 0)
            && data.get(8..16) == Some(self.claim.reservation().0.to_be_bytes().as_slice())
        {
            futures_executor::block_on(self.control.catalog.confirm_initial_registration(
                &self.control.serial,
                self.control.route,
                self.serial,
                self.claim,
            ))
            .map_err(catalog)?;
        }
        Ok(result)
    }
}

pub(super) async fn fence_after_intent(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
    prior: Option<DeviceClaim>,
    observed: &reservation::PrStatus,
) -> Result<reservation::FenceOutcome> {
    let device = FenceTransport {
        io: device,
        control,
        serial,
        claim,
    };
    let next = claim.reservation();
    match prior {
        Some(_) if observed.keys.len() > 1 => {
            let local = control
                .catalog
                .initial_fence_local_registration(
                    &control.serial,
                    control.route,
                    serial,
                    claim,
                    observed,
                )
                .await
                .map_err(catalog)?;
            reservation::fence_initial_registrations(&device, &observed.keys, local, next)
        }
        Some(prior)
            if observed.holder.is_none() && observed.keys.as_slice() == [prior.reservation().0] =>
        {
            reservation::fence_initial_registrations(
                &device,
                &observed.keys,
                (prior.node == claim.node).then(|| prior.reservation()),
                next,
            )
        }
        Some(prior) if prior.node == claim.node => {
            reservation::rekey_quiesced(&device, prior.reservation(), next)
        }
        prior => reservation::fence_expected(&device, next, prior.map(DeviceClaim::reservation)),
    }
}

/// Run from the device actor, between commands. Recovery of an issued
/// release only probes PR and publishes evidence; it never resends PR OUT.
pub(super) async fn poll_release(
    control: &DeviceCatalog,
    serial: &str,
    active: Option<(DeviceClaim, &dyn ScsiTransport)>,
    open: &(dyn Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync),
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
        DeviceReleaseWork::Release(key) => {
            let (_, device) = active.expect("只有原执行器可释放原 PR");
            reservation::clear_reload_registration(device, key)?;
            require_handoff_released(device)?;
        }
        DeviceReleaseWork::Observe => {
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
pub(super) async fn fence_acquire(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
) -> Result<Option<uuid::Uuid>> {
    use crate::error::TapeError;
    use crate::managed_catalog::DeviceAcquireWork;
    let catalog = &control.catalog;
    let Some(work) = catalog
        .device_acquire_work(&control.serial, control.route, serial)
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
        DeviceAcquireWork::Waiting(operation) => {
            let before = reservation::read_handoff_status(device)?;
            if before.holder.is_some() || !before.keys.is_empty() {
                let reason = "设备仍有外部预留或注册，等待注销";
                catalog
                    .block_device_acquire(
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
        DeviceAcquireWork::Issued(operation, original) if original == claim => {
            (operation, false, None)
        }
        DeviceAcquireWork::Issued(operation, original) => {
            let observed = reservation::read_handoff_status(device)?;
            // Only the most recent issued key can fence its issuer. An older
            // holder does not prove a newer, already-dispatched PR OUT settled.
            if original.node != claim.node
                && original.round < claim.round
                && own_key(&observed, original.reservation())
            {
                (operation, true, Some(original))
            } else {
                let reason = "原设备加载未结清，须核对原 PR 或执行离线加载恢复";
                catalog
                    .block_device_acquire(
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
            .issue_device_acquire(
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
        futures_executor::block_on(catalog.require_device_acquire_issue(
            &control.serial,
            control.route,
            serial,
            operation,
            claim,
        ))
        .map_err(self::catalog)
    };
    let checked = super::executor::operation_guard::Guard::new(device, require);
    let attempt = match (fresh, prior) {
        (true, None) => reservation::reserve_for_reload(&checked, key),
        (true, Some(holder)) => {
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
            .block_device_acquire(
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
