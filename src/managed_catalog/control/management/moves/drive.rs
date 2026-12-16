//! Independently fenced source drive for an explicit move.
use super::{plan::DriveUnload, *};
use crate::managed_catalog::drive_ownership::{
    DriveReadOwner, Phase, Record, current, owner_key, store,
};
use crate::scsi::transport::DriveMountGeneration;

#[derive(Clone, Copy)]
pub(crate) enum UnloadAdmission {
    Nominate,
    Checked(Option<ActiveIndexIdentity>),
    RequestDispatch,
    Dispatch,
    AcknowledgePreflightExit,
}

impl MoveExecution {
    pub(super) fn waiting_for_home(&self) -> bool {
        self.error.as_deref().is_some_and(home_hold)
            && self.unload_check.is_none()
            && self.unissued_unload_command().is_some()
    }

    // A nominated preflight must exit before its refusal can release the gate.
    // Once drained, discard only the grant, never the unsent command itself.
    fn block_unload(&mut self, reason: &'static str, detail: &str) {
        if self.phase == MovePhase::Prepared {
            self.stop_preflight(Some(detail));
        } else {
            self.unload_check = None;
        }
        self.error = Some(reason.into());
    }
}

impl UnloadAdmission {
    fn matches_unissued(self, execution: &MoveExecution, command: Uuid) -> bool {
        match (execution.phase, self) {
            // A retry can propose a fresh UUID after local authorization
            // failed. A policy refusal stops the original FDB nomination.
            (MovePhase::Prepared, Self::Nominate | Self::Checked(_)) => true,
            (MovePhase::Unloading, Self::RequestDispatch | Self::Dispatch) => {
                execution.unissued_unload_command() == Some(command)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum UnloadHold {
    IdentityUnverified,
    DispatchExpired,
}

impl UnloadHold {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::IdentityUnverified => "identity_unverified",
            Self::DispatchExpired => "unload_not_issued",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RejectedUnload<'a> {
    DeviceResponse(&'a [u8]),
    OriginalMountVerified(DriveMountGeneration),
}

pub(crate) struct DriveUnloadWork {
    pub(crate) request: ManagementRequest,
    pub(crate) drive_return: Option<shared_ie::DriveReturnBinding>,
    pub(crate) volume: Option<Uuid>,
    pub(crate) writer_epoch: Option<u64>,
    pub(crate) phase: MovePhase,
    pub(crate) settled: bool,
    pub(crate) recheck_required: bool,
    pub(crate) unissued: Option<Uuid>,
    pub(crate) rejected: Option<Uuid>,
    pub(crate) nominated: Option<Uuid>,
    pub(crate) verified: bool,
    pub(crate) stop_preflight: bool,
    pub(crate) waiting_for_home: bool,
    pub(crate) refused: bool,
}

fn volume_for(request: &ManagementRequest) -> Option<Uuid> {
    request.value()["change"]["volume"]
        .as_str()
        .map(|value| Uuid::parse_str(value).expect("validated volume"))
}

fn loaded_phase(volume: Option<Uuid>) -> Phase {
    volume.map_or(Phase::Idle, |volume| Phase::Reading { volume })
}

fn drained_phase(volume: Option<Uuid>) -> Phase {
    volume.map_or(Phase::Idle, |volume| Phase::Draining { volume })
}

async fn drive_job(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<Option<(ManagementRequest, Value, MoveExecution)>> {
    let Some(task) = pending_at(tr, ns, serial).await? else {
        return Ok(None);
    };
    if task["request"]["change"]["kind"] != "media-move" {
        return Ok(None);
    }
    let request = ManagementRequest::parse(task["request"].clone())?;
    let execution = MoveExecution::parse(task["execution"].clone(), &request)?;
    Ok(
        (execution.plan.source.drive_serial.as_deref() == Some(drive))
            .then_some((request, task, execution)),
    )
}

pub(in crate::managed_catalog) async fn require_move_drive_record(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
    record: Record,
) -> Result<bool> {
    let Some((_, _, execution)) = drive_job(tr, ns, serial, drive).await? else {
        return Ok(false);
    };
    Ok(execution.unload.is_some_and(|step| {
        step.claim == record.claim && record.phase == drained_phase(step.volume)
    }))
}

async fn namespace(tr: &Transaction, serial: &str, route: ActiveLibraryRoute) -> Result<Uuid> {
    let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
    if !handoff::drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    handoff::drive::require_unsealed(tr, ns, serial).await?;
    Ok(ns)
}

async fn writer_epoch(
    tr: &Transaction,
    ns: Uuid,
    drive: &str,
    claim: DeviceClaim,
    volume: Option<Uuid>,
) -> Result<Option<u64>> {
    match volume {
        Some(volume) => {
            let owner = DriveReadOwner {
                drive: drive.into(),
                claim,
                volume,
            };
            volume_write_binding::eviction_epoch_at(tr, ns, &owner).await
        }
        None => Ok(None),
    }
}

pub(in crate::managed_catalog::control::management) async fn require_prepare_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    plan: &MovePlan,
) -> Result<()> {
    let Some(drive) = plan.source.drive_serial.as_deref() else {
        return Ok(());
    };
    let volume = volume_for(request);
    let binding = shared_ie::drive_return_binding_at(tr, serial, request).await?;
    if let Some(binding) = &binding {
        if binding.queue_expired() {
            // Leave the original index for expire_ie_waiters, including
            // authorization that returned after the deadline.
            return Err(CatalogError::PoolBusy);
        }
        // Leave both missing and obsolete sources to the queue sweep.
        // Only positive evidence of a change ends the original mount.
        if binding.deferred()
            || binding.source_evidence(tr, serial).await?
                != library_observations::SourceEvidence::Current
            || binding.waiting_for_home(tr, serial).await?
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    let record = current(tr, &owner_key(ns, serial, drive))
        .await?
        .filter(|record| record.phase == loaded_phase(volume))
        .ok_or(CatalogError::PoolBusy)?;
    if let Some(binding) = binding {
        let mount =
            library_observations::current_drive_mount_at(tr, ns, serial, &plan.barcode).await?;
        if binding.plan() != plan || !mount.is_some_and(|(mount, _)| binding.matches_mount(&mount))
        {
            return Err(CatalogError::Invalid("原驱动器装载已结束"));
        }
        binding.require_drive(record.claim)?;
    }
    if let Some(volume) = volume
        && writer_epoch(tr, ns, drive, record.claim, Some(volume))
            .await?
            .is_some()
    {
        let (_, index) = active_volume::observed_at(tr, serial, volume).await?;
        volume_write_binding::require_settled_eviction(tr, serial, volume, index)
            .await
            .map_err(|err| match err {
                CatalogError::Incomplete => CatalogError::PoolBusy,
                other => other,
            })?;
    }
    Ok(())
}

pub(super) async fn require_unloaded_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    execution: &MoveExecution,
) -> Result<Record> {
    if execution.unload.is_some_and(|step| step.recheck_required) {
        return Err(CatalogError::PoolBusy);
    }
    settled_owner_at(tr, ns, serial, execution).await
}

// Closing a proven arrival or recording non-submission is safe even
// when the successor cannot attest a cartridge at the old source.
pub(super) async fn settled_owner_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    execution: &MoveExecution,
) -> Result<Record> {
    let step = execution
        .unload
        .filter(|step| step.settled)
        .ok_or(CatalogError::PoolBusy)?;
    let drive = execution
        .plan
        .source
        .drive_serial
        .as_deref()
        .expect("source drive");
    current(tr, &owner_key(ns, serial, drive))
        .await?
        .filter(|record| record.claim == step.claim && record.phase == drained_phase(step.volume))
        .ok_or(CatalogError::PoolBusy)
}

pub(super) async fn settle_source_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    execution: &MoveExecution,
) -> Result<()> {
    let record = settled_owner_at(tr, ns, serial, execution).await?;
    let step = execution.unload.expect("confirmed unload");
    let drive = execution
        .plan
        .source
        .drive_serial
        .as_deref()
        .expect("source drive");
    if let (Some(volume), Some(_)) = (step.volume, step.writer_epoch) {
        volume_write_binding::retire_evicted_writer(tr, ns, volume);
    }
    store(
        tr,
        &owner_key(ns, serial, drive),
        Record {
            phase: Phase::Idle,
            ..record
        },
    )
}

impl ManagedCatalog {
    pub(crate) async fn pending_drive_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<DriveUnloadWork>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let Some((request, _, execution)) = drive_job(&tr, ns, serial, drive).await? else {
            return Ok(None);
        };
        namespace(&tr, serial, route).await?;
        let volume = volume_for(&request);
        let record = current(&tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|record| record.claim == claim)
            .ok_or(CatalogError::OwnerFenced)?;
        let writer_epoch = match execution.unload {
            // A fenced successor can acknowledge that preflight has stopped
            // even when the original volume is no longer loaded.
            None if execution.stopping_preflight() => None,
            Some(step)
                if execution.unload_rejection.is_some()
                    && step.claim == claim
                    && record.phase == loaded_phase(volume)
                    && volume.is_some() =>
            {
                writer_epoch(&tr, ns, drive, claim, volume).await?
            }
            Some(step) if step.claim == claim && record.phase == drained_phase(volume) => {
                step.writer_epoch
            }
            None if execution.phase == MovePhase::Prepared
                && record.phase == loaded_phase(volume) =>
            {
                writer_epoch(&tr, ns, drive, claim, volume).await?
            }
            _ => return Err(CatalogError::OwnerFenced),
        };
        let drive_return = shared_ie::drive_return_binding_at(&tr, serial, &request).await?;
        // While the same worker still owns the unsent command, poll only the
        // persisted prerequisites. A successor must still reconcile the intent.
        let waiting_for_home = if execution.waiting_for_home() {
            // A concurrent identity dispute must not mask a missing home.
            let plan = &execution.plan;
            let assignment = Self::verified_assignment(&tr, serial, &plan.barcode).await?;
            use shared_ie::history::HomeLocation;
            let address = plan.destination.address;
            let location = if drive_return.is_some() {
                HomeLocation::Drive {
                    map: &plan.map,
                    expected: Some(address),
                }
            } else {
                HomeLocation::DriveSource {
                    map: &plan.map,
                    address,
                }
            };
            drive_home_rejection(&tr, serial, &request, plan, assignment.as_ref(), location)
                .await?
                .is_some()
        } else {
            false
        };
        let version = tr.get_read_version().await?;
        Ok(Some(DriveUnloadWork {
            request,
            drive_return,
            volume,
            writer_epoch,
            phase: execution.phase,
            nominated: execution.unload_check_command(),
            verified: execution
                .unload_check
                .and_then(|check| check.current_owner(version))
                .is_some(),
            stop_preflight: execution.stopping_preflight(),
            waiting_for_home,
            refused: execution.unload_refused(),
            unissued: execution.unissued_unload_command(),
            rejected: execution
                .unload_rejection
                .as_ref()
                .map(|proof| proof.command),
            settled: execution.unload.is_some_and(|step| step.settled),
            recheck_required: execution.unload.is_some_and(|step| step.recheck_required),
        }))
    }

    pub(crate) async fn start_drive_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: (&str, DeviceClaim),
        identity: (Uuid, Uuid),
        admission: UnloadAdmission,
        generation: Option<DriveMountGeneration>,
    ) -> Result<bool> {
        let (drive, claim) = owner;
        let (operation, command) = identity;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = namespace(&tr, serial, route).await?;
                        let Some((request, mut task, mut execution)) =
                            drive_job(&tr, ns, serial, drive)
                                .await?
                                .filter(|(request, _, _)| request.operation() == operation)
                        else {
                            return Ok(false);
                        };
                        if execution.unload_rejection.is_some()
                            || execution.plan.is_direct_drive_export()
                        {
                            return Ok(false);
                        }
                        let version = tr.get_read_version().await?;
                        if matches!(admission, UnloadAdmission::AcknowledgePreflightExit) {
                            if execution.stopping_preflight()
                                && execution.unload_check_command() == Some(command)
                            {
                                current(&tr, &owner_key(ns, serial, drive))
                                    .await?
                                    .filter(|record| record.claim == claim)
                                    .ok_or(CatalogError::OwnerFenced)?;
                                execution.unload_check = None;
                                save(&tr, &request, &mut task, &execution).await?;
                            }
                            return Ok(false);
                        }
                        let binding =
                            shared_ie::drive_return_binding_at(&tr, serial, &request).await?;
                        if let Some(binding) = &binding {
                            binding.require_drive(claim)?;
                            if generation != Some(binding.generation()) {
                                return Ok(false);
                            }
                        }
                        let policy =
                            move_policy_at(&tr, serial, &request, Some(&execution.plan)).await?;
                        if let Some((reason, detail)) = policy.unload_block(execution.phase) {
                            // A refusal never replaces the original nomination or
                            // an existing stop. Dispatch still requires its exact UUID.
                            if !execution.stopping_preflight()
                                && !execution.unload_refused()
                                && admission.matches_unissued(&execution, command)
                                && execution.error.as_deref() != Some(reason)
                            {
                                current(&tr, &owner_key(ns, serial, drive))
                                    .await?
                                    .filter(|record| record.claim == claim)
                                    .ok_or(CatalogError::OwnerFenced)?;
                                execution.block_unload(reason, detail);
                                save(&tr, &request, &mut task, &execution).await?;
                            }
                            return Ok(false);
                        }
                        policy.require_command(ns, &request)?;
                        require_move_scope(&tr, ns, serial, &request, &execution.plan).await?;
                        // Retrying nomination after an unknown commit must never consume
                        // a confirmation without the separate label and writer checks.
                        if matches!(admission, UnloadAdmission::Nominate)
                            && execution.phase != MovePhase::Prepared
                        {
                            return Ok(false);
                        }
                        if execution.phase == MovePhase::Unloading {
                            let same = execution.unload.is_some_and(|step| {
                                step.claim == claim && step.command == command && !step.settled
                            });
                            let allowed = same
                                && current(&tr, &owner_key(ns, serial, drive))
                                    .await?
                                    .is_some_and(|record| {
                                        record.claim == claim
                                            && record.phase == drained_phase(volume_for(&request))
                                    });
                            if !allowed || binding.is_none() {
                                return Ok(
                                    allowed && matches!(admission, UnloadAdmission::Checked(_))
                                );
                            }
                            if execution.unload_refused() {
                                return Ok(false);
                            }
                            match admission {
                                UnloadAdmission::RequestDispatch => {
                                    // The drive finished its external authorization. Ask
                                    // for a new snapshot before this exact command.
                                    if execution.unload_check.is_none() {
                                        execution.unload.as_mut().unwrap().unissued = true;
                                        execution.error = None;
                                        execution.unload_check =
                                            Some(plan::UnloadCheck::pending(command));
                                        save(&tr, &request, &mut task, &execution).await?;
                                    }
                                    return Ok(false);
                                }
                                UnloadAdmission::Dispatch => {
                                    let Some(changer) = execution
                                        .unload_check
                                        .and_then(|check| check.current_owner(version))
                                    else {
                                        return Ok(false);
                                    };
                                    rescan::require_changer_inflight_at(&tr, ns, serial, changer)
                                        .await?;
                                    execution.unload_check = None;
                                    execution.unload.as_mut().unwrap().unissued = false;
                                    execution.error = None;
                                    save(&tr, &request, &mut task, &execution).await?;
                                    return Ok(true);
                                }
                                // A retry of the intent can only observe that it committed.
                                UnloadAdmission::Checked(_) => return Ok(true),
                                _ => return Ok(false),
                            }
                        }
                        if execution.phase != MovePhase::Prepared || execution.stopping_preflight()
                        {
                            return Ok(false);
                        }
                        let volume = volume_for(&request);
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key)
                            .await?
                            .filter(|record| {
                                record.claim == claim && record.phase == loaded_phase(volume)
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if let Some(binding) = &binding {
                            if binding.queue_expired() {
                                return Ok(false);
                            }
                            if matches!(admission, UnloadAdmission::Nominate) {
                                if execution.unload_check_command() != Some(command) {
                                    execution.unload_check =
                                        Some(plan::UnloadCheck::pending(command));
                                    save(&tr, &request, &mut task, &execution).await?;
                                }
                                return Ok(false);
                            }
                            let Some(changer) = execution
                                .unload_check
                                .filter(|check| check.command == command)
                                .and_then(|check| check.current_owner(version))
                            else {
                                return Ok(false);
                            };
                            rescan::require_changer_inflight_at(&tr, ns, serial, changer).await?;
                            execution.unload_check = None;
                        }
                        let UnloadAdmission::Checked(index) = admission else {
                            return Ok(false);
                        };
                        let writer_epoch = writer_epoch(&tr, ns, drive, claim, volume).await?;
                        if let Some(volume) = volume.filter(|_| writer_epoch.is_some()) {
                            volume_write_binding::require_settled_eviction(
                                &tr,
                                serial,
                                volume,
                                index.ok_or(CatalogError::Incomplete)?,
                            )
                            .await?;
                        }
                        execution.phase = MovePhase::Unloading;
                        execution.unload = Some(DriveUnload {
                            claim,
                            command,
                            volume,
                            writer_epoch,
                            // Shared returns still need a post-authorization
                            // dispatch transaction before any device call.
                            unissued: binding.is_some(),
                            settled: false,
                            recheck_required: false,
                            generation: None,
                        });
                        execution.error = None;
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: drained_phase(volume),
                                ..record
                            },
                        )?;
                        logical_libraries::note_mechanical_observation_stale(&tr, ns, serial);
                        save(&tr, &request, &mut task, &execution).await?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    // Only the drive worker that still holds the unsent command can unwind
    // the drain. A successor must instead observe the original unload.
    pub(crate) async fn reject_unissued_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: (&str, DeviceClaim),
        identity: (Uuid, Uuid),
        generation: DriveMountGeneration,
        hold: Option<UnloadHold>,
    ) -> Result<()> {
        let (drive, claim) = owner;
        let (operation, command) = identity;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = namespace(&tr, serial, route).await?;
                        let Some((request, mut task, mut execution)) =
                            drive_job(&tr, ns, serial, drive)
                                .await?
                                .filter(|(request, _, _)| request.operation() == operation)
                        else {
                            return Ok(());
                        };
                        let binding = shared_ie::drive_return_binding_at(&tr, serial, &request)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let step = execution
                            .unload
                            .filter(|step| {
                                !step.settled && step.claim == claim && step.command == command
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if execution.phase != MovePhase::Unloading
                            || execution.unload_rejection.is_some()
                            || binding.plan() != &execution.plan
                            || binding.generation() != generation
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key)
                            .await?
                            .filter(|r| r.claim == claim && r.phase == drained_phase(step.volume))
                            .ok_or(CatalogError::OwnerFenced)?;
                        if let Some(hold) = hold {
                            binding.require_drive(claim)?;
                            let reason = hold.reason();
                            // A temporary hold must never replace a final refusal.
                            if execution.unload_refused() {
                                return Ok(());
                            }
                            if !step.unissued
                                || execution.unload_check.is_some()
                                || execution.error.as_deref() != Some(reason)
                            {
                                execution.unload_check = None;
                                execution.unload.as_mut().unwrap().unissued = true;
                                execution.error = Some(reason.into());
                                save(&tr, &request, &mut task, &execution).await?;
                            }
                            return Ok(());
                        }
                        if step.unissued {
                            // A successor may close the proven non-command, never send it.
                            binding.require_identity(&tr).await?;
                        } else {
                            binding.require_drive(claim)?;
                        }
                        if execution.unload_check.take().is_some() {
                            task["execution"] = execution.value();
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: loaded_phase(step.volume),
                                ..record
                            },
                        )?;
                        fail_unissued_at(
                            &tr,
                            serial,
                            &request,
                            &mut task,
                            if step.unissued {
                                "已核实原介质和原命令未发令的证明，结束归槽任务"
                            } else {
                                "原 MOVE 授权已拒绝，未发出卸载命令"
                            },
                            Some(command),
                        )
                        .await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    // Save the device response before attempting any further observation.
    // Only a later check of the still-threaded mount can release the gate.
    pub(crate) async fn rejected_drive_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: (&str, DeviceClaim),
        identity: (Uuid, Uuid),
        evidence: RejectedUnload<'_>,
    ) -> Result<()> {
        let (drive, claim) = owner;
        let (operation, command) = identity;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = namespace(&tr, serial, route).await?;
                        let Some((request, mut task, mut execution)) =
                            drive_job(&tr, ns, serial, drive)
                                .await?
                                .filter(|(request, _, _)| request.operation() == operation)
                        else {
                            return Ok(());
                        };
                        let binding = shared_ie::drive_return_binding_at(&tr, serial, &request)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let step = execution
                            .unload
                            .filter(|step| {
                                step.claim == claim
                                    && step.command == command
                                    && !step.settled
                                    && !step.unissued
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key)
                            .await?
                            .filter(|r| r.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if execution.phase != MovePhase::Unloading
                            || binding.plan() != &execution.plan
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let generation = match evidence {
                            RejectedUnload::DeviceResponse(sense) => {
                                binding.require_drive(claim)?;
                                if record.phase != drained_phase(step.volume) {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                let proof = plan::UnloadRejection {
                                    issuer: claim,
                                    command,
                                    status: 2,
                                    sense: sense.to_vec(),
                                };
                                if let Some(saved) = &execution.unload_rejection {
                                    return if *saved == proof {
                                        Ok(())
                                    } else {
                                        Err(CatalogError::OwnerFenced)
                                    };
                                }
                                execution.unload_rejection = Some(proof);
                                execution.error = Some("device_rejected".into());
                                return save(&tr, &request, &mut task, &execution).await;
                            }
                            RejectedUnload::OriginalMountVerified(generation) => generation,
                        };
                        let proof = execution
                            .unload_rejection
                            .as_ref()
                            .ok_or(CatalogError::OwnerFenced)?;
                        binding.require_drive(proof.issuer)?;
                        if generation != binding.generation()
                            || (record.phase != drained_phase(step.volume)
                                && record.phase != loaded_phase(step.volume))
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        binding.require_identity(&tr).await?;
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: loaded_phase(step.volume),
                                ..record
                            },
                        )?;
                        task["result"] = json!({
                            "error":"驱动器拒绝卸载，已核实原装载",
                            "effects":"device_rejected","unload_device_rejected":command
                        });
                        finish_failed_move_at(&tr, serial, &request, &mut task).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn record_drive_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        operation: Uuid,
        observation: std::result::Result<Option<DriveMountGeneration>, &str>,
    ) -> Result<()> {
        if observation
            .as_ref()
            .err()
            .is_some_and(|detail| detail.is_empty() || detail.len() > 2048)
        {
            return Err(CatalogError::Invalid("卸载诊断长度无效"));
        }
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = namespace(&tr, serial, route).await?;
                        let (request, mut task, mut execution) = drive_job(&tr, ns, serial, drive)
                            .await?
                            .filter(|(request, _, _)| request.operation() == operation)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let step = execution
                            .unload
                            .as_mut()
                            .filter(|step| step.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if !current(&tr, &owner_key(ns, serial, drive))
                            .await?
                            .is_some_and(|record| {
                                record.claim == claim && record.phase == drained_phase(step.volume)
                            })
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if step.unissued || execution.unload_rejection.is_some() {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if step.settled {
                            if step.recheck_required && observation == Ok(step.generation) {
                                step.recheck_required = false;
                                save(&tr, &request, &mut task, &execution).await?;
                            }
                            return Ok(());
                        }
                        if let Err(detail) = observation {
                            if execution.error.as_deref() == Some(detail) {
                                return Ok(());
                            }
                            execution.error = Some(detail.into());
                        } else {
                            let generation = observation.expect("successful unload observation");
                            if let Some(binding) =
                                shared_ie::drive_return_binding_at(&tr, serial, &request).await?
                                && generation
                                    .is_none_or(|token| !token.after_unload(binding.generation()))
                            {
                                return Err(CatalogError::Invalid("卸载结果缺少原装载连续性"));
                            }
                            step.generation = generation;
                            step.settled = true;
                            execution.error = None;
                        }
                        save(&tr, &request, &mut task, &execution).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn drive_return_recovery_address(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<Option<u16>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        let Some((request, _, _)) = drive_job(&tr, ns, serial, drive).await? else {
            return Ok(None);
        };
        Ok(shared_ie::drive_return_binding_at(&tr, serial, &request)
            .await?
            .map(|binding| binding.address()))
    }

    // Serialize missing changer evidence against the drive's UNLOAD
    // intent. Never change a checkpoint that has already advanced.
    pub(crate) async fn record_unload_check(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        observed_command: Option<(MovePhase, Uuid)>,
        reason: Option<&'static str>,
    ) -> Result<bool> {
        let sampled_at = std::time::Instant::now();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = MoveAuthority::Changer(claim)
                            .require(&tr, serial, route)
                            .await?;
                        let mut task = require_gate(&tr, ns, serial, request).await?;
                        if task["owner_epoch"] != claim.round
                            || shared_ie::drive_return_binding_at(&tr, serial, request)
                                .await?
                                .is_none()
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        let before = execution.unload_check;
                        if reason == Some("authorization_revoked") {
                            // A temporary drive hold may already have withdrawn the
                            // grant. The proof belongs to the command, not the grant.
                            let Some((MovePhase::Unloading, command)) = observed_command else {
                                return Err(CatalogError::Invalid("归槽撤权缺少原卸载命令"));
                            };
                            if execution.unissued_unload_command() != Some(command) {
                                return Ok(false);
                            }
                            execution.unload_check = None;
                        } else if execution.stopping_preflight()
                            || (execution.phase != MovePhase::Prepared && before.is_none())
                        {
                            return Ok(false);
                        }
                        if reason.is_none()
                            && let Some((phase, command)) = observed_command
                            && phase == execution.phase
                            && execution.unload_check_command() == Some(command)
                            && let Some((reason, detail)) =
                                move_policy_at(&tr, serial, request, Some(&execution.plan))
                                    .await?
                                    .unload_block(phase)
                        {
                            execution.block_unload(reason, detail);
                            save(&tr, request, &mut task, &execution).await?;
                            return Ok(true);
                        }
                        if let Some(check) = &mut execution.unload_check {
                            check.verified_by = (reason.is_none()
                                && Some((execution.phase, check.command)) == observed_command
                                && sampled_at.elapsed() < std::time::Duration::from_secs(1))
                            .then_some(claim);
                            check.verified_version = if check.verified_by.is_some() {
                                Some(tr.get_read_version().await?)
                            } else {
                                None
                            };
                        }
                        if before != execution.unload_check || execution.error.as_deref() != reason
                        {
                            execution.error = reason.map(str::to_owned);
                            save(&tr, request, &mut task, &execution).await?;
                        }
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn bound_drive_can_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
        plan: &MovePlan,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let binding = shared_ie::drive_return_binding_at(&tr, serial, request)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        let drive = plan
            .source
            .drive_serial
            .as_deref()
            .ok_or(CatalogError::Incomplete)?;
        Ok(current(&tr, &owner_key(ns, serial, drive))
            .await?
            .is_some_and(|record| {
                record.phase == loaded_phase(volume_for(request))
                    && binding.require_drive(record.claim).is_ok()
            }))
    }

    pub(crate) async fn recover_drive_move(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: (&str, DeviceClaim),
        no_medium: bool,
        densities: (u16, u16),
        recovered: Option<(u16, DriveMountGeneration, Uuid)>,
    ) -> Result<DriveMoveRecovery> {
        let (drive, claim) = owner;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Ok(DriveMoveRecovery::Normal);
                        }
                        let Some((request, mut task, mut execution)) =
                            drive_job(&tr, ns, serial, drive).await?
                        else {
                            return Ok(DriveMoveRecovery::Normal);
                        };
                        let binding =
                            shared_ie::drive_return_binding_at(&tr, serial, &request).await?;
                        let volume = volume_for(&request);
                        if execution.phase == MovePhase::Prepared
                            && (volume.is_some() || binding.is_some())
                        {
                            // The successor has fenced the old device owner and
                            // verified its own PR. A stopped nomination cannot
                            // outlive that fence, even if the reader is offline.
                            if execution.stopping_preflight() && execution.unload_check.is_some() {
                                namespace(&tr, serial, route).await?;
                                current(&tr, &owner_key(ns, serial, drive))
                                    .await?
                                    .filter(|record| {
                                        record.claim == claim
                                            && matches!(record.phase, Phase::Fencing { .. })
                                    })
                                    .ok_or(CatalogError::OwnerFenced)?;
                                execution.unload_check = None;
                                save(&tr, &request, &mut task, &execution).await?;
                            }
                            return Ok(DriveMoveRecovery::Normal);
                        }
                        namespace(&tr, serial, route).await?;
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key)
                            .await?
                            .filter(|record| record.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if record.phase == drained_phase(volume)
                            && execution.unload.is_none_or(|step| step.claim == claim)
                        {
                            return Ok(DriveMoveRecovery::Pending);
                        }
                        if !matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        // Both a proven non-command and a rejection leave the tape
                        // loaded. Fence a substitute before restoring any sessions.
                        let rejected = execution.unload_rejection.is_some();
                        if let Some(step) = execution
                            .unload
                            .filter(|step| rejected || (step.unissued && step.volume.is_some()))
                        {
                            let binding = binding.as_ref().ok_or(CatalogError::OwnerFenced)?;
                            require_original_mount(&tr, binding, no_medium, recovered).await?;
                            if let Some(proof) = &execution.unload_rejection {
                                binding.require_drive(proof.issuer)?;
                                // Keep the issuer in the rejection proof. The successor
                                // must complete normal reader/writer recovery first.
                                execution
                                    .unload
                                    .as_mut()
                                    .expect("validated rejection")
                                    .claim = claim;
                                save(&tr, &request, &mut task, &execution).await?;
                                if let Some(volume) = volume {
                                    return Ok(DriveMoveRecovery::RejectedUnload(volume));
                                }
                            } else {
                                execution.unload_check = None;
                                task["execution"] = execution.value();
                                fail_unissued_at(
                                    &tr,
                                    serial,
                                    &request,
                                    &mut task,
                                    "已证实原卸载未发令，接管时重新核验已装卷",
                                    Some(step.command),
                                )
                                .await?;
                                return Ok(DriveMoveRecovery::Normal);
                            }
                        }
                        if execution.unload.is_some() && !rejected {
                            recover_unload(
                                &mut execution,
                                binding.as_ref(),
                                claim,
                                no_medium,
                                recovered,
                            );
                            save(&tr, &request, &mut task, &execution).await?;
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: drained_phase(volume),
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        Ok(DriveMoveRecovery::Pending)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DriveMoveRecovery {
    Normal,
    Pending,
    RejectedUnload(Uuid),
}

async fn require_original_mount(
    tr: &Transaction,
    binding: &shared_ie::DriveReturnBinding,
    no_medium: bool,
    recovered: Option<(u16, DriveMountGeneration, Uuid)>,
) -> Result<()> {
    if no_medium
        || recovered
            != Some((
                binding.address(),
                binding.generation(),
                binding.media_identity(),
            ))
    {
        return Err(CatalogError::OwnerFenced);
    }
    binding.require_identity(tr).await
}

fn recover_unload(
    execution: &mut MoveExecution,
    binding: Option<&shared_ie::DriveReturnBinding>,
    claim: DeviceClaim,
    no_medium: bool,
    recovered: Option<(u16, DriveMountGeneration, Uuid)>,
) {
    let step = execution.unload.as_mut().expect("pending unload");
    let taken_over = step.claim != claim;
    step.claim = claim;
    if step.unissued {
        if taken_over {
            execution.unload_check = None;
        }
        return;
    }
    if let Some(binding) = binding {
        if let Some((address, token, identity)) = recovered
            && identity == binding.media_identity()
            && no_medium
            && address == binding.address()
            && token.after_unload(binding.generation())
            && step.generation.is_none_or(|settled| settled == token)
        {
            step.generation = Some(token);
            if !step.settled {
                execution.error = None;
            }
            step.settled = true;
            step.recheck_required = false;
        } else if step.settled {
            step.recheck_required = true;
        } else if taken_over && execution.error.is_none() {
            execution.error = Some("接管后无法确认原 UNLOAD 结果，禁止重发".into());
        }
    } else {
        step.settled |= no_medium;
    }
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn assert_unload_recovery_identity(&self, ns: Uuid, serial: &str) {
        let tr = self.db.create_trx().unwrap();
        let task = pending_at(&tr, ns, serial).await.unwrap().unwrap();
        let request = ManagementRequest::parse(task["request"].clone()).unwrap();
        let mut execution = MoveExecution::parse(task["execution"].clone(), &request).unwrap();
        let binding = shared_ie::drive_return_binding_at(&tr, serial, &request)
            .await
            .unwrap()
            .unwrap();
        // A durable UNLOAD receipt survives takeover but does not by
        // itself prove identity to the new owner. Exercise the actual FDB
        // precondition with a successor record in this uncommitted transaction.
        let step = execution.unload.unwrap();
        let next = DeviceClaim {
            round: step.claim.round + 1,
            ..step.claim
        };
        let key = owner_key(
            ns,
            serial,
            execution.plan.source.drive_serial.as_deref().unwrap(),
        );
        let mut owner = current(&tr, &key).await.unwrap().unwrap();
        owner.claim = next;
        store(&tr, &key, owner).unwrap();
        let generation = step.generation.unwrap();
        let valid = (binding.address(), generation, binding.media_identity());
        let original = (
            binding.address(),
            binding.generation(),
            binding.media_identity(),
        );
        require_original_mount(&tr, &binding, false, Some(original))
            .await
            .unwrap();
        for (empty, observed) in [
            (true, Some(original)),
            (false, None),
            (false, Some(valid)),
            (false, Some((original.0, original.1, Uuid::new_v4()))),
        ] {
            assert!(
                require_original_mount(&tr, &binding, empty, observed)
                    .await
                    .is_err()
            );
        }
        let mut wrong_generation = generation;
        wrong_generation.0[0] ^= 1;
        for (empty, sample) in [
            (true, None),
            (true, Some((valid.0, valid.1, Uuid::new_v4()))),
            (true, Some((valid.0, wrong_generation, valid.2))),
            (false, Some(valid)),
        ] {
            let mut adopted = execution.clone();
            recover_unload(&mut adopted, Some(&binding), next, empty, sample);
            assert!(adopted.unload_settled());
            assert_eq!(adopted.unloaded_generation(), Some(generation));
            assert_eq!(adopted.unissued_move, execution.unissued_move);
            assert!(
                require_unloaded_at(&tr, ns, serial, &adopted)
                    .await
                    .is_err()
            );
            recover_unload(&mut adopted, Some(&binding), next, true, Some(valid));
            require_unloaded_at(&tr, ns, serial, &adopted)
                .await
                .unwrap();
        }
        // An in-flight command can still settle on a proven arrival.
        let mut issued = execution.clone();
        issued.phase = MovePhase::Moving;
        issued.command = Some(Uuid::new_v4());
        issued.unissued_move = None;
        recover_unload(&mut issued, Some(&binding), next, true, None);
        assert!(require_unloaded_at(&tr, ns, serial, &issued).await.is_err());
        settle_source_at(&tr, ns, serial, &issued).await.unwrap();
        assert_eq!(
            current(&tr, &key).await.unwrap().unwrap().phase,
            Phase::Idle
        );

        // Replay the observed post-UNLOAD generation against a lost receipt.
        let step = execution.unload.as_mut().unwrap();
        let generation = step.generation.take().unwrap();
        let next = DeviceClaim {
            round: step.claim.round + 1,
            ..step.claim
        };
        assert!(step.settled && !step.unissued);
        step.settled = false;
        execution.unissued_move = None;
        execution.error = None;
        for identity in [Uuid::new_v4(), binding.media_identity()] {
            recover_unload(
                &mut execution,
                Some(&binding),
                next,
                true,
                Some((binding.address(), generation, identity)),
            );
            assert_eq!(
                execution.unload_settled(),
                identity == binding.media_identity()
            );
        }
    }

    // Commit only the recheck marker so the live worker can resume under
    // its actual permit and prove it does not issue another UNLOAD.
    pub(crate) async fn require_unload_recheck_fixture(&self, ns: Uuid, serial: &str) {
        let tr = self.db.create_trx().unwrap();
        let mut task = pending_at(&tr, ns, serial).await.unwrap().unwrap();
        let request = ManagementRequest::parse(task["request"].clone()).unwrap();
        let mut execution = MoveExecution::parse(task["execution"].clone(), &request).unwrap();
        let binding = shared_ie::drive_return_binding_at(&tr, serial, &request)
            .await
            .unwrap()
            .unwrap();
        let claim = execution.unload.unwrap().claim;
        recover_unload(&mut execution, Some(&binding), claim, true, None);
        save(&tr, &request, &mut task, &execution).await.unwrap();
        tr.commit().await.unwrap();
    }

    // Reproduce the drive saving a temporary hold while the changer
    // is waiting on the final external authorization.
    pub(crate) async fn hold_pending_unload_fixture(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) {
        let tr = self.db.create_trx().unwrap();
        let task = pending_at(&tr, route.route.namespace, serial)
            .await
            .unwrap()
            .unwrap();
        let request = ManagementRequest::parse(task["request"].clone()).unwrap();
        let execution = MoveExecution::parse(task["execution"].clone(), &request).unwrap();
        let step = execution.unload.unwrap();
        let binding = shared_ie::drive_return_binding_at(&tr, serial, &request)
            .await
            .unwrap()
            .unwrap();
        self.reject_unissued_unload(
            serial,
            route,
            (
                execution.plan.source.drive_serial.as_deref().unwrap(),
                step.claim,
            ),
            (request.operation(), step.command),
            binding.generation(),
            Some(UnloadHold::IdentityUnverified),
        )
        .await
        .unwrap();
    }

    pub(crate) async fn interrupted_unload_fixture(
        &self,
        ns: Uuid,
        serial: &str,
        after_dispatch: bool,
    ) -> Value {
        let tr = self.db.create_trx().unwrap();
        let mut task = pending_at(&tr, ns, serial).await.unwrap().unwrap();
        let request = ManagementRequest::parse(task["request"].clone()).unwrap();
        let mut execution = MoveExecution::parse(task["execution"].clone(), &request).unwrap();
        let binding = shared_ie::drive_return_binding_at(&tr, serial, &request)
            .await
            .unwrap()
            .unwrap();
        assert!(execution.unload.unwrap().unissued);
        if after_dispatch {
            execution.unload.as_mut().unwrap().unissued = false;
            execution.unload_check = None;
        }
        // The changer may disappear before persisting its final answer.
        // Only a proven non-command can be closed on this takeover.
        let mut adopted = execution.clone();
        if !after_dispatch {
            let mut refused = execution.clone();
            refused.unload_check = None;
            refused.error = Some("authorization_revoked".into());
            refused.interrupt_unissued_unload();
            assert_eq!(refused.error.as_deref(), Some("authorization_revoked"));
            adopted.unload_check =
                Some(plan::UnloadCheck::pending(adopted.unload.unwrap().command));
        }
        adopted.interrupt_unissued_unload();
        assert_eq!(adopted.unload_refused(), !after_dispatch);
        assert_eq!(adopted.unload, execution.unload);
        if after_dispatch {
            assert_eq!(adopted, execution);
        } else {
            assert!(adopted.unload_check.is_none());
            assert_eq!(adopted.error.as_deref(), Some("authorization_interrupted"));
            adopted.interrupt_unissued_unload();
            assert!(adopted.unload_refused());
            save(&tr, &request, &mut task, &adopted).await.unwrap();
            let held = pending_at(&tr, ns, serial).await.unwrap().unwrap();
            assert_eq!(held["execution"], adopted.value());
        }
        let original = execution.unload.unwrap();
        let next = DeviceClaim {
            round: original.claim.round + 1,
            ..original.claim
        };
        recover_unload(
            &mut execution,
            Some(&binding),
            next,
            false,
            Some((
                binding.address(),
                binding.generation(),
                binding.media_identity(),
            )),
        );
        let step = execution.unload.unwrap();
        assert_eq!(step.command, original.command);
        assert_eq!(step.claim, next);
        assert!(!step.settled);
        // Leave the real owner intact so the live actor can finish the refusal.
        save(&tr, &request, &mut task, &execution).await.unwrap();
        pending_at(&tr, ns, serial).await.unwrap().unwrap()
    }
}
