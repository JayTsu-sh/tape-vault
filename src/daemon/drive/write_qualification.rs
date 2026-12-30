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

/// Only a physical read in this pinned observation can replace a mount READ.
/// Older labels remain usable solely for the original qualification check.
struct ObservedLabel {
    label: crate::ltfs::label::LtfsLabel,
    fresh: Option<LabelReadEvidence>,
}

struct LabelReadEvidence {
    medium: Option<[u8; 32]>,
    epoch: Option<u64>,
}

fn observe_qualification<'a>(
    device: &'a GuardedTransport,
    qualification: &PhysicalWriteScope,
    authority: impl Fn() -> Result<()>,
    witnessed_label: impl FnOnce() -> Option<crate::ltfs::label::LtfsLabel>,
    allow_cold_label: bool,
) -> Result<(
    Option<ObservedLabel>,
    crate::scsi::transport::GuardedLaneScope<'a>,
)> {
    // Establish a fresh local lane before the independent identity/label
    // observation. A generation change must never renew an old witness.
    let previous = device.guarded_handle_id();
    let handle = device.qualify_guarded_lane()?;
    let scope = device.pin_guarded_lane(handle)?;
    let checked =
        crate::daemon::executor::operation_guard::Guard::new_bracketed_read(device, authority)
            .with_completion_check(&require_qualification_completion);
    let observation = (|| {
        let standard = crate::scsi::inquiry::standard_inquiry(&checked)?;
        if standard.peripheral_type != 1
            || standard.vendor != qualification.vendor
            || standard.product != qualification.product
            || standard.revision != qualification.firmware
        {
            log::warn!(
                "物理写入资格驱动器身份不匹配 device={} type={} vendor={}/{} product={}/{} firmware={}/{}",
                device.identity(),
                standard.peripheral_type,
                standard.vendor,
                qualification.vendor,
                standard.product,
                qualification.product,
                standard.revision,
                qualification.firmware
            );
            return Ok(None);
        }
        let serial = crate::scsi::inquiry::read_unit_serial_checked(&checked, 1)?;
        if serial != qualification.drive_serial {
            log::warn!(
                "物理写入资格驱动器序列号不匹配 device={} actual={} expected={}",
                device.identity(),
                serial,
                qualification.drive_serial
            );
            return Ok(None);
        }
        let label = if previous == handle {
            witnessed_label()
        } else {
            None
        };
        if label.is_some() || !allow_cold_label {
            Ok(label.map(|label| ObservedLabel { label, fresh: None }))
        } else {
            let medium = device.medium_change_token();
            let label = read_label_only(&checked)?;
            Ok(Some(ObservedLabel {
                label,
                fresh: Some(LabelReadEvidence {
                    medium,
                    epoch: device.session_epoch(),
                }),
            }))
        }
    })();
    let label = match observation {
        Ok(label) => label,
        Err(error) if !checked.commands_resolved() || reservation::ownership_lost(&error) => {
            return Err(error);
        }
        Err(error) => {
            log::warn!(
                "物理写入资格身份或卷标无法核实 device={} error={error}",
                device.identity()
            );
            None
        }
    };
    checked.verify_proof()?;
    if let Some(evidence) = label.as_ref().and_then(|o| o.fresh.as_ref())
        && (evidence.medium != device.medium_change_token()
            || evidence.epoch != device.session_epoch())
    {
        return Err(TapeError::ReadIntegrity("资格卷标读取期间介质或会话改变"));
    }
    if device.guarded_handle_id() != handle {
        return Err(TapeError::ReadIntegrity("物理写入资格原执行通道已改变"));
    }
    Ok((label, scope))
}

fn qualification_mismatch(
    qualification: &PhysicalWriteScope,
    label: Option<&crate::ltfs::label::LtfsLabel>,
    device: &GuardedTransport,
) -> Option<&'static str> {
    let Some(label) = label else {
        return Some("缺少原卷标证明或驱动器身份不匹配");
    };
    if !qualification.matches_label(label) {
        if label.volume_uuid != qualification.volume_uuid {
            return Some("卷 UUID 不匹配");
        }
        if label.format_time != qualification.format_time {
            return Some("LTFS 格式时间不匹配");
        }
        if label.blocksize != 512 * 1024 {
            return Some("LTFS 块大小不匹配");
        }
        return Some("LTFS 分区映射不匹配");
    }
    if device.guarded_handle_id().is_none() {
        return Some("原设备执行通道已失效");
    }
    if device.session_epoch().is_none() {
        return Some("缺少设备会话代次");
    }
    if crate::scsi::transport::shared_medium_evidence(device).is_err() {
        return Some("缺少共享记录介质执行证据");
    }
    None
}

/// Single use. Never advance this observation to a later body epoch.
struct QualifiedMountLabel {
    label: crate::ltfs::label::LtfsLabel,
    mount: Option<RecallMount>,
    medium: Option<[u8; 32]>,
    execution: (u64, usize),
}

pub(super) struct WriteQualificationScope {
    initial: Option<Box<QualifiedMountLabel>>,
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

    pub(super) fn initial_available(&self) -> bool {
        self.initial.is_some()
    }

    pub(super) fn take_mount_label(
        &mut self,
        device: &GuardedTransport,
        owner: &DriveReadOwner,
        epoch: u64,
        mount: Option<RecallMount>,
    ) -> Result<crate::ltfs::label::LtfsLabel> {
        let initial = self
            .initial
            .take()
            .ok_or(TapeError::ReadIntegrity("首次追加缺少已核验卷标"))?;
        if !self.current(owner, epoch, device)
            || initial.mount != mount
            || Some(initial.execution) != device.execution_guard()
            || initial.medium != crate::scsi::transport::shared_medium_evidence(device)?
        {
            return Err(TapeError::ReadIntegrity(
                "首次追加前原卷标的装载或设备证明已改变",
            ));
        }
        verify_identity(device, mount)?;
        Ok(initial.label)
    }

    pub(super) fn advance_known_group(&mut self, device: &GuardedTransport) {
        self.initial = None;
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
        recovered_label: Option<(
            &crate::ltfs::label::LtfsLabel,
            Option<RecallMount>,
            Option<uuid::Uuid>,
        )>,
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
        let lookup = control
            .catalog
            .lookup_drive_write_qualification(
                &control.serial,
                &owner.drive,
                owner.volume,
                cfg!(feature = "hardware-fault-tests"),
            )
            .await;
        #[cfg(feature = "hardware-fault-tests")]
        let trial_allowed = lookup.is_ok();
        let accepted = match lookup {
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
        let (paged, shared, record) = if trial_allowed && !shared {
            match lab_validation_scope(control, owner, record.as_ref())? {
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
        // Neither layout can be admitted without paged continuation. Keep
        // partial evidence in FDB, but do not probe a non-candidate mount.
        let mut record = record.filter(|_| paged);
        let mut initial = None;
        let mut pinned_scope = None;
        if let Some(qualification) = &mut record {
            let mount = control
                .catalog
                .current_recall_mount(&control.serial, control.route, owner)
                .await
                .map_err(catalog)?;
            if recovered_label.is_some_and(|(_, expected, _)| mount != expected) {
                return Err(TapeError::OwnershipLost {
                    device: active.device.identity().into(),
                    detail: "原恢复装载约束已改变".into(),
                });
            }
            // The qualification is one bracketed observation. Revalidate
            // the original writer, loaded mount and PR before and after
            // every identity/label CDB, invalidating the observation on UA.
            let (observed, scope) = observe_qualification(
                &active.device,
                qualification,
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
                || {
                    recovered_label
                        .filter(|(_, _, handle)| {
                            handle.is_some() && *handle == active.device.guarded_handle_id()
                        })
                        .map(|(label, _, _)| label.clone())
                        .or_else(|| {
                            active
                                .recalled_label
                                .as_ref()
                                .and_then(|label| {
                                    label.witnessed_label(&active.device, owner.volume)
                                })
                                .cloned()
                        })
                        .or_else(|| {
                            active
                                .session
                                .as_ref()
                                .and_then(|session| {
                                    session
                                        .witnessed_label(&active.device, active.claim.reservation())
                                })
                                .cloned()
                        })
                },
                active.pending_deferred_volume.is_none(),
            )?;
            pinned_scope = Some(scope);
            let label = observed.as_ref().map(|o| &o.label);
            #[cfg(feature = "hardware-fault-tests")]
            if qualification.format_time.is_empty()
                && let Some(label) = label
            {
                // Only the explicit lab candidate can omit formatTime. The
                // durable production record validator rejects an empty time.
                qualification.format_time = label.format_time.clone();
                qualification.validate().map_err(catalog)?;
            }
            if let Some(reason) = qualification_mismatch(qualification, label, &active.device) {
                log::warn!(
                    "驱动器 {} 卷 {} 的物理写入资格与当前执行通道不匹配：{reason}",
                    owner.drive,
                    owner.volume
                );
                record = None;
            } else if let (
                Some(ObservedLabel {
                    label,
                    fresh: Some(read),
                }),
                Some(execution),
            ) = (observed, active.device.execution_guard())
            {
                initial = Some(Box::new(QualifiedMountLabel {
                    label,
                    mount,
                    medium: read.medium,
                    execution,
                }));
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
            initial,
            owner: owner.clone(),
            epoch,
            handle: active.device.guarded_handle_id(),
            session_epoch: active.device.session_epoch(),
            record,
        });
        drop(pinned_scope);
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

// Avoid mutating the process environment from a multithreaded actor test.
#[cfg(all(test, feature = "hardware-fault-tests"))]
thread_local! {
    pub(super) static TEST_VALIDATION_SCOPE: std::cell::RefCell<Option<std::ffi::OsString>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "hardware-fault-tests")]
fn lab_validation_scope(
    control: &DeviceCatalog,
    owner: &DriveReadOwner,
    approved: Option<&PhysicalWriteScope>,
) -> Result<Option<LabValidationScope>> {
    let value = std::env::var_os("TAPE_RS_PHYSICAL_WRITE_VALIDATION_SCOPE");
    #[cfg(test)]
    let value = TEST_VALIDATION_SCOPE.with_borrow(Clone::clone).or(value);
    let Some(value) = value else {
        return Ok(None);
    };
    let Ok(candidate) = serde_json::from_slice::<LabValidationScope>(value.as_encoded_bytes())
    else {
        log::warn!("实带验证范围 JSON 无效，未启用试验资格");
        return Ok(None);
    };
    // The trial is process-wide. Only the target writer may be affected
    // by its settings, and an invalid trial cannot revoke FDB approval.
    if candidate.scope.library_serial != control.serial
        || candidate.scope.drive_serial != owner.drive
        || candidate.scope.volume_uuid != owner.volume
    {
        return Ok(None);
    }
    // With paged-only approval, trial only the missing shared layout with
    // the complete reviewed identity, including formatTime.
    if let Some(scope) = approved
        && (!candidate.shared_records || !candidate.paged_fixed || &candidate.scope != scope)
    {
        return Ok(None);
    }
    candidate.scope.validate_identity().map_err(catalog)?;
    if candidate.shared_records && !candidate.paged_fixed {
        return Err(unavailable("共享实带验收必须同时启用分页连续原组"));
    }
    if !candidate.paged_fixed {
        return Ok(None);
    }
    log::warn!(
        "正在试验尚未登记的实带写入能力 drive={} volume={} paged={} shared={}",
        owner.drive,
        owner.volume,
        candidate.paged_fixed,
        candidate.shared_records
    );
    Ok(Some(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
    use crate::scsi::{
        cdb, inquiry,
        onboarding_test_fixture::{SimCartridge, SimLibrary},
    };

    #[test]
    fn cold_write_qualification_reestablishes_lane_after_sibling_dispatch() {
        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let raw = library.drive(0);
        mkltfs(&raw, &MkltfsOptions::default()).unwrap();
        let key = reservation::ReservationKey(42);
        reservation::fence(&raw, key).unwrap();
        let label = read_label_only(&raw).unwrap();
        let identity = inquiry::standard_inquiry(&raw).unwrap();
        let scope = PhysicalWriteScope {
            library_serial: "test-library".into(),
            drive_serial: inquiry::read_unit_serial_checked(&raw, 1).unwrap(),
            vendor: identity.vendor,
            product: identity.product,
            firmware: identity.revision,
            volume_uuid: label.volume_uuid,
            format_time: label.format_time,
            profile: crate::managed_catalog::WRITE_QUALIFICATION_PROFILE.into(),
        };
        let permission = Arc::new(Permission::default());
        assert!(permission.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(30),));
        let trace = raw.fixture_command_log_handle();
        let device = GuardedTransport::new(Box::new(raw), permission, 1);
        reservation::verify_holder_without_ua_retry(&device, key).unwrap();
        let original = device.guarded_handle_id().unwrap();
        let sibling = device.for_same_device(Box::new(library.drive(0)));
        sibling
            .execute_no_data(&cdb::test_unit_ready(), 1000)
            .unwrap()
            .require_good()
            .unwrap();
        assert!(device.guarded_handle_id().is_none());

        let (label, pinned) = observe_qualification(
            &device,
            &scope,
            || reservation::verify_holder_without_ua_retry(&device, key),
            || None,
            true,
        )
        .unwrap();
        let observation = label.unwrap();
        let original_read = observation.fresh.unwrap();
        let label = observation.label;
        assert!(scope.matches_label(&label));
        assert_eq!(qualification_mismatch(&scope, Some(&label), &device), None);
        assert!(
            sibling
                .execute_no_data(&cdb::test_unit_ready(), 1000)
                .is_err()
        );
        drop(pinned);
        assert_ne!(device.guarded_handle_id(), Some(original));

        let (prior, pin) = observe_qualification(
            &device,
            &scope,
            || reservation::verify_holder_without_ua_retry(&device, key),
            || Some(label.clone()),
            true,
        )
        .unwrap();
        assert!(
            prior.unwrap().fresh.is_none(),
            "a prior label cannot replace a new mount read"
        );
        drop(pin);

        let owner = DriveReadOwner {
            drive: scope.drive_serial.clone(),
            claim: DeviceClaim { node: 1, round: 1 },
            volume: label.volume_uuid,
        };
        let fresh_scope = || WriteQualificationScope {
            initial: Some(Box::new(QualifiedMountLabel {
                label: label.clone(),
                mount: None,
                medium: original_read.medium,
                execution: device.execution_guard().unwrap(),
            })),
            owner: owner.clone(),
            epoch: 7,
            handle: device.guarded_handle_id(),
            session_epoch: device.session_epoch(),
            record: Some(scope.clone()),
        };
        let mut once = fresh_scope();
        let start = trace.lock().unwrap().len();
        once.take_mount_label(&device, &owner, 7, None).unwrap();
        assert!(once.take_mount_label(&device, &owner, 7, None).is_err());
        let changed_mount = RecallMount {
            address: 1,
            identity: None,
            volume: owner.volume,
        };
        assert!(
            fresh_scope()
                .take_mount_label(&device, &owner, 7, Some(changed_mount))
                .is_err()
        );
        assert!(
            fresh_scope()
                .take_mount_label(&device, &owner, 8, None)
                .is_err()
        );
        let mut stale = fresh_scope();
        stale.session_epoch = None;
        assert!(stale.take_mount_label(&device, &owner, 7, None).is_err());
        // Isolate a stale dispatcher from a medium change.
        let mut stale_lane = fresh_scope();
        stale_lane.handle = Some(uuid::Uuid::new_v4());
        assert_eq!(original_read.medium, device.medium_change_token());
        assert!(
            stale_lane
                .take_mount_label(&device, &owner, 7, None)
                .is_err()
        );
        let mut changed = fresh_scope();
        library.set_drive_source_address(0, None);
        assert_ne!(original_read.medium, device.medium_change_token());
        assert!(changed.take_mount_label(&device, &owner, 7, None).is_err());
        assert_eq!(trace.lock().unwrap().len(), start);
        let mut interrupted = fresh_scope();

        // An unindexed tail cannot be repositioned even to obtain a fresh
        // label. An observation after another dispatcher must discard the old
        // witness while leaving the original data alone.
        sibling
            .execute_no_data(&cdb::test_unit_ready(), 1000)
            .unwrap()
            .require_good()
            .unwrap();
        assert!(device.guarded_handle_id().is_none());
        assert!(
            interrupted
                .take_mount_label(&device, &owner, 7, None)
                .is_err()
        );
        let before = trace.lock().unwrap().len();
        let (label, pinned) = observe_qualification(
            &device,
            &scope,
            || reservation::verify_holder_without_ua_retry(&device, key),
            || panic!("旧通道卷标不得恢复原资格"),
            false,
        )
        .unwrap();
        assert!(label.is_none());
        assert!(!trace.lock().unwrap()[before..].contains(&opcode::LOCATE_16));
        assert!(!trace.lock().unwrap()[before..].contains(&opcode::READ_6));
        drop(pinned);
    }
}
