//! Cache reviewed physical acceptance on guarded writer ownership boundaries.
use super::*;
use crate::managed_catalog::PhysicalWriteScope;
use crate::scsi::{cdb::opcode, device::ScsiResult};

/// INQUIRY and LOCATE require GOOD. The cold variable-record label READ may
/// return current ILI, with a positively established short-record length.
fn require_qualification_completion(cdb: &[u8], result: &ScsiResult) -> Result<()> {
    let (capacity, label_read) = match cdb {
        [opcode::INQUIRY, _, _, high, low, _] => {
            (usize::from(u16::from_be_bytes([*high, *low])), false)
        }
        [opcode::LOCATE_16, ..] => (0, false),
        [opcode::READ_6, 0, high, mid, low, 0] => {
            (u32::from_be_bytes([0, *high, *mid, *low]) as usize, true)
        }
        _ => return Err(TapeError::ReadIntegrity("物理写入资格核验命令不允许")),
    };
    let sense = &result.sense;
    if label_read
        && result.status == crate::scsi::sg_io::SCSI_STATUS_CHECK_CONDITION
        && sense.ili
        && !sense.filemark
        && !sense.eom
        && sense.current_condition() == Some((0, 0, 0))
        && let Some(info) = sense
            .information
            .and_then(|info| usize::try_from(info).ok())
        && (1..capacity).contains(&info)
        && result.transferred == capacity - info
        && result.valid_transfer_count()
    {
        return Ok(());
    }
    crate::tape::commands::require_strict_deferred_response(result, result.transferred)?;
    if result.transferred > capacity {
        return Err(TapeError::InvalidResponse {
            expected: capacity,
            actual: result.transferred,
        });
    }
    Ok(())
}

pub(super) struct WriteQualificationScope {
    owner: DriveReadOwner,
    epoch: u64,
    handle: Option<uuid::Uuid>,
    session_epoch: Option<u64>,
    pub(super) record: Option<PhysicalWriteScope>,
}

impl WriteQualificationScope {
    fn current(&self, owner: &DriveReadOwner, epoch: u64, device: &GuardedTransport) -> bool {
        &self.owner == owner
            && self.epoch == epoch
            && self.handle == device.guarded_handle_id()
            && (self.record.is_none() || self.session_epoch == device.session_epoch())
    }

    pub(super) fn advance_known_group(&mut self, device: &GuardedTransport) {
        if self.handle == device.guarded_handle_id() {
            self.session_epoch = device.session_epoch();
        }
    }
}

impl ActiveDrive {
    pub(super) fn clear_write_qualification(&mut self) {
        self.write_qualification = None;
        self.paged_continuation_qualified = false;
        self.shared_records_qualified = false;
    }

    /// A cached group validation does not issue a device query or FDB transaction.
    pub(super) fn validate_write_qualification(&mut self) -> bool {
        if let Some(scope) = &self.write_qualification
            && !self
                .owner
                .as_ref()
                .zip(self.writer)
                .is_some_and(|(owner, epoch)| scope.current(owner, epoch, &self.device))
        {
            self.clear_write_qualification();
            return false;
        }
        true
    }
}

impl Worker {
    pub(super) async fn refresh_write_qualification(
        &self,
        active: &mut ActiveDrive,
        owner: &DriveReadOwner,
        epoch: u64,
        recovered_label: Option<(&crate::ltfs::label::LtfsLabel, Option<RecallMount>)>,
    ) -> Result<()> {
        if active
            .write_qualification
            .as_ref()
            .is_some_and(|scope| scope.current(owner, epoch, &active.device))
        {
            return Ok(());
        }
        active.clear_write_qualification();
        let control = &self.control;
        let accepted = match control
            .catalog
            .drive_write_qualification(&control.serial, &owner.drive, owner.volume)
            .await
        {
            Ok(value) => value,
            Err(error)
                if matches!(
                    error.domain(),
                    crate::managed_catalog::CatalogError::Invalid(_)
                        | crate::managed_catalog::CatalogError::Corrupt(_)
                ) =>
            {
                log::warn!(
                    "驱动器 {} 卷 {} 的物理写入资格记录无效：{error}",
                    owner.drive,
                    owner.volume
                );
                None
            }
            Err(error) => return Err(catalog(error)),
        };
        let paged = accepted.as_ref().is_some_and(|r| r.paged_fixed.is_some());
        let shared = accepted
            .as_ref()
            .is_some_and(|r| r.shared_records.is_some());
        let record = accepted.map(|r| r.scope);
        #[cfg(feature = "hardware-fault-tests")]
        let (paged, shared, record) = if record.is_none() {
            match lab_validation_scope(control, owner)? {
                Some(candidate) => (
                    candidate.paged_fixed,
                    candidate.shared_records,
                    Some(candidate.scope),
                ),
                None => (paged, shared, record),
            }
        } else {
            (paged, shared, record)
        };
        let mut record = record;
        if let Some(qualification) = &mut record {
            let mount = control
                .catalog
                .current_recall_mount(&control.serial, control.route, owner)
                .await
                .map_err(catalog)?;
            if recovered_label.is_some_and(|(_, expected)| mount != expected) {
                return Err(TapeError::OwnershipLost {
                    device: active.device.identity().into(),
                    detail: "原恢复装载约束已改变".into(),
                });
            }
            // The qualification is one bracketed observation. Revalidate
            // the original writer, loaded mount and PR before and after
            // every identity/label CDB, invalidating the observation on UA.
            let checked = crate::daemon::executor::operation_guard::Guard::new_bracketed_read(
                &active.device,
                || {
                    futures_executor::block_on(control.catalog.require_volume_writer(
                        &control.serial,
                        control.route,
                        epoch,
                        owner.volume,
                    ))
                    .map_err(catalog)?;
                    let current = futures_executor::block_on(control.catalog.current_recall_mount(
                        &control.serial,
                        control.route,
                        owner,
                    ))
                    .map_err(catalog)?;
                    if current != mount {
                        return Err(unavailable("物理写入资格核验期间原装载约束已改变"));
                    }
                    verify_identity(&active.device, mount)?;
                    reservation::verify_holder_without_ua_retry(
                        &active.device,
                        active.claim.reservation(),
                    )
                },
            )
            .with_completion_check(&require_qualification_completion);
            let observation = (|| {
                let standard = crate::scsi::inquiry::standard_inquiry(&checked)?;
                if standard.peripheral_type != 1
                    || standard.vendor != qualification.vendor
                    || standard.product != qualification.product
                    || standard.revision != qualification.firmware
                    || crate::scsi::inquiry::read_unit_serial_checked(&checked, 1)?
                        != qualification.drive_serial
                {
                    return Ok(None);
                }
                // Reuse existing recall/recovery or append label witnesses.
                // Only a cold qualified owner without a witness reads a label.
                let label = recovered_label
                    .map(|(label, _)| label.clone())
                    .or_else(|| {
                        active
                            .recalled_label
                            .as_ref()
                            .and_then(|label| label.witnessed_label(&active.device, owner.volume))
                            .cloned()
                    })
                    .or_else(|| {
                        active
                            .session
                            .as_ref()
                            .and_then(|session| {
                                session.witnessed_label(&active.device, active.claim.reservation())
                            })
                            .cloned()
                    });
                // Never reposition a retained unindexed append lane.
                if label.is_some() || active.pending_deferred_volume.is_some() {
                    Ok(label)
                } else {
                    read_label_only(&checked).map(Some)
                }
            })();
            // A clean descriptor/label mismatch may disable qualification.
            // Lost or unknown commands retain their error and stop dispatch.
            let label = match observation {
                Ok(label) => label,
                Err(error)
                    if !checked.commands_resolved() || reservation::ownership_lost(&error) =>
                {
                    return Err(error);
                }
                Err(_) => None,
            };
            checked.verify_proof()?;
            #[cfg(feature = "hardware-fault-tests")]
            if qualification.format_time.is_empty()
                && let Some(label) = &label
            {
                // Only the explicit lab candidate can omit formatTime. The
                // durable production record validator rejects an empty time.
                qualification.format_time = label.format_time.clone();
                qualification.validate().map_err(catalog)?;
            }
            if !label
                .as_ref()
                .is_some_and(|label| qualification.matches_label(label))
                || active.device.guarded_handle_id().is_none()
                || active.device.session_epoch().is_none()
                || crate::scsi::transport::shared_medium_evidence(&active.device).is_err()
            {
                log::warn!(
                    "驱动器 {} 卷 {} 的物理写入资格与当前执行通道不匹配",
                    owner.drive,
                    owner.volume
                );
                record = None;
            }
        }
        if let Some(qualification) = &record {
            log::info!(
                "物理写入资格匹配 library={} drive={} volume={} firmware={} format_time={} paged={} shared={}",
                qualification.library_serial,
                qualification.drive_serial,
                qualification.volume_uuid,
                qualification.firmware,
                qualification.format_time,
                paged,
                paged && shared
            );
        }
        active.paged_continuation_qualified = record.is_some() && paged;
        active.shared_records_qualified = record.is_some() && paged && shared;
        active.write_qualification = Some(WriteQualificationScope {
            owner: owner.clone(),
            epoch,
            handle: active.device.guarded_handle_id(),
            session_epoch: active.device.session_epoch(),
            record,
        });
        Ok(())
    }
}

// The candidate permits only this exact lab scope to exercise the *same*
// guarded runtime path before acceptance exists. It is absent from normal
// builds, never writes qualification evidence, and never bypasses PR/FDB.
#[cfg(feature = "hardware-fault-tests")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LabValidationScope {
    scope: PhysicalWriteScope,
    paged_fixed: bool,
    shared_records: bool,
}

#[cfg(feature = "hardware-fault-tests")]
fn lab_validation_scope(
    control: &DeviceCatalog,
    owner: &DriveReadOwner,
) -> Result<Option<LabValidationScope>> {
    let Some(value) = std::env::var_os("TAPE_RS_PHYSICAL_WRITE_VALIDATION_SCOPE") else {
        return Ok(None);
    };
    let candidate: LabValidationScope = serde_json::from_slice(value.as_encoded_bytes())
        .map_err(|_| unavailable("实带验证范围 JSON 无效"))?;
    candidate.scope.validate_identity().map_err(catalog)?;
    if candidate.shared_records && !candidate.paged_fixed {
        return Err(unavailable("共享实带验收必须同时启用分页连续原组"));
    }
    if candidate.scope.library_serial == control.serial
        && candidate.scope.drive_serial == owner.drive
        && candidate.scope.volume_uuid == owner.volume
        && (candidate.paged_fixed || candidate.shared_records)
    {
        log::warn!(
            "正在验证尚未资格化的实带范围 drive={} volume={}",
            owner.drive,
            owner.volume
        );
        Ok(Some(candidate))
    } else {
        Ok(None)
    }
}
