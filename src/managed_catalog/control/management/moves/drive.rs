//! Independently fenced source drive for an explicit move.
use super::{
    plan::{DriveUnload, UnloadCheck},
    *,
};
use crate::managed_catalog::drive_ownership::{
    DriveReadOwner, Phase, Record, current, owner_key, store,
};
use crate::scsi::transport::DriveMountGeneration;
use std::time::{Duration, Instant};

#[cfg(all(test, feature = "fdb"))]
static ABORT_HOME_RESET: std::sync::Mutex<std::collections::BTreeSet<Uuid>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

#[cfg(all(test, feature = "fdb"))]
impl ManagedCatalog {
    pub(crate) fn fixture_abort_home_reset(&self, operation: Uuid) {
        assert!(ABORT_HOME_RESET.lock().unwrap().insert(operation));
    }
}

#[derive(Clone, Copy)]
pub(crate) enum UnloadAdmission {
    Nominate,
    Checked {
        index: Option<ActiveIndexIdentity>,
        writer: Option<u64>,
        writer_dp_eod: Option<u64>,
        needs_settled_scope: bool,
    },
    RequestDispatch,
    Dispatch,
    RecheckUnassigned,
    /// The original executor rejected its one-shot position proof before
    /// attempting UNLOAD. Never infer non-submission from a loaded drive.
    #[cfg(feature = "fdb")]
    RecheckManagedHome,
    AcknowledgePreflightExit,
}

pub(crate) enum UnloadAdmissionOutcome {
    Pending,
    /// Keep only the original executor's evidence of non-submission.
    #[cfg(feature = "fdb")]
    HomeResetBlocked,
    Accepted,
    UnassignedFreshFor(Duration),
}

#[derive(Clone, Copy)]
pub(crate) struct UnloadInventorySample {
    started: Instant,
    version: i64,
}

pub(crate) enum UnloadObservation {
    SharedIe(MovePhase, Uuid),
    UnassignedHome(Uuid, UnloadInventorySample),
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
    // Recheck the measured DP end against the writer's durable tail in the
    // same read version that authorizes UNLOAD, including commit retries.
    async fn require_writer_at(
        self,
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        owner: (&str, DeviceClaim),
        volume: Option<Uuid>,
    ) -> Result<()> {
        let Self::Checked {
            index,
            writer,
            writer_dp_eod,
            ..
        } = self
        else {
            return Err(CatalogError::Incomplete);
        };
        if writer != writer_epoch(tr, ns, owner.0, owner.1, volume).await? {
            return Err(CatalogError::OwnerFenced);
        }
        if let Some(volume) = volume.filter(|_| writer.is_some()) {
            let index = index.ok_or(CatalogError::Incomplete)?;
            let eod = writer_dp_eod.ok_or(CatalogError::Incomplete)?;
            volume_write_binding::require_settled_eviction(tr, serial, volume, index).await?;
            volume_write_binding::require_review_tail_at(tr, ns, index, eod).await?;
        }
        Ok(())
    }

    fn matches_unissued(self, execution: &MoveExecution, command: Uuid) -> bool {
        match (execution.phase, self) {
            // A retry can propose a fresh UUID after local authorization
            // failed. A policy refusal stops the original FDB nomination.
            (MovePhase::Prepared, Self::Nominate | Self::Checked { .. }) => true,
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
    pub(crate) unload_command: Option<Uuid>,
    pub(crate) recall_mount: Option<crate::managed_catalog::RecallMount>,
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
    pub(crate) requires_preflight: bool,
    pub(crate) verified: bool,
    pub(crate) stop_preflight: bool,
    pub(crate) waiting_for_home: bool,
    pub(crate) refused: bool,
}

impl DriveUnloadWork {
    pub(crate) fn ordinary_managed_home(&self) -> bool {
        // The validated move plan binds homeslot to the original storage address.
        self.phase == MovePhase::Prepared
            && !self.requires_preflight
            && self.drive_return.is_none()
            && self.volume.is_some()
            && self.request.value()["change"]["destination"] == "homeslot"
    }
}

pub(super) fn volume_for(request: &ManagementRequest) -> Option<Uuid> {
    request.value()["change"]["volume"]
        .as_str()
        .map(|value| Uuid::parse_str(value).expect("validated volume"))
}

fn loaded_phase(volume: Option<Uuid>, phase: Phase) -> Phase {
    volume.map_or(unassigned_phase(phase), |volume| Phase::Reading { volume })
}

fn drained_phase(volume: Option<Uuid>, phase: Phase) -> Phase {
    volume.map_or(unassigned_phase(phase), |volume| Phase::Draining { volume })
}

// A cartridge remains in the drive after UNLOAD. The move journal owns the
// drain until the changer confirms an empty source and commits its arrival.
fn unassigned_phase(phase: Phase) -> Phase {
    match phase {
        Phase::UnassignedLoaded
        | Phase::Fencing {
            prior_unassigned: true,
            ..
        } => Phase::UnassignedLoaded,
        _ => Phase::Idle,
    }
}

fn matches_loaded(record: Record, volume: Option<Uuid>, plan: &MovePlan) -> bool {
    record.phase == loaded_phase(volume, record.phase)
        && (record.phase != Phase::UnassignedLoaded
            || (!record.identity_wait
                && record.recall_mount.is_none()
                && plan.destination.kind == MoveLocationKind::Storage))
}

fn matches_drained(record: Record, step: DriveUnload, plan: &MovePlan) -> bool {
    record.claim == step.claim
        && record.phase == drained_phase(step.volume, record.phase)
        && (record.phase != Phase::UnassignedLoaded
            || (record.recall_mount.is_none()
                && plan.destination.kind == MoveLocationKind::Storage))
}

pub(super) async fn require_unassigned_loaded(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<()> {
    let record = current(tr, &owner_key(ns, serial, drive))
        .await?
        .ok_or(CatalogError::PoolBusy)?;
    match record.phase {
        Phase::UnassignedLoaded if record.recall_mount.is_none() => Ok(()),
        Phase::Fencing { .. } => Err(CatalogError::PoolBusy),
        _ => Err(CatalogError::Invalid("驱动器没有待归槽的未分池磁带")),
    }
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
    Ok(execution
        .unload
        .is_some_and(|step| matches_drained(record, step, &execution.plan)))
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
    _route: Option<ActiveLibraryRoute>,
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
        .filter(|record| !record.identity_wait && matches_loaded(*record, volume, plan))
        .ok_or(CatalogError::PoolBusy)?;
    if let Some(binding) = &binding {
        let mount =
            library_observations::current_drive_mount_at(tr, ns, serial, &plan.barcode).await?;
        if binding.plan() != plan || !mount.is_some_and(|(mount, _)| binding.matches_mount(&mount))
        {
            return Err(CatalogError::Invalid("原驱动器装载已结束"));
        }
        binding.require_drive(record.claim)?;
    }
    if let Some(volume) = volume
        && let Some(_epoch) = writer_epoch(tr, ns, drive, record.claim, Some(volume)).await?
    {
        let (_, index) = active_volume::observed_at(tr, serial, volume).await?;
        match volume_write_binding::require_eviction_preflight(tr, serial, volume, index).await {
            Ok(()) => {}
            #[cfg(feature = "fdb")]
            Err(CatalogError::Incomplete | CatalogError::PoolBusy)
                if binding.is_none()
                    && request.value()["change"]["destination"] == "homeslot"
                    && plan.destination.kind == MoveLocationKind::Storage =>
            {
                // Only prepare the original move. Admission of UNLOAD still
                // requires the unchanged, fully settled eviction preflight.
                ManagedCatalog::require_published_home_at(
                    tr,
                    serial,
                    _route.ok_or(CatalogError::PoolBusy)?,
                    _epoch,
                    record.claim.reservation(),
                    index,
                )
                .await?;
            }
            Err(CatalogError::Incomplete) => return Err(CatalogError::PoolBusy),
            Err(other) => return Err(other),
        }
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
        .filter(|record| matches_drained(*record, step, &execution.plan))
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
    #[cfg(feature = "fdb")]
    pub(crate) fn for_home_checkpoint(&self, owner: &DriveReadOwner, operation: Uuid) -> Self {
        Self {
            db: self.db.clone(),
            home_checkpoint: Some(std::sync::Arc::new((owner.clone(), operation))),
        }
    }

    /// A read conflict on the original gate and task orders new plans with
    /// home preparation. Never reinterpret a stored plan on a later turn.
    #[cfg(feature = "fdb")]
    pub(in crate::managed_catalog) async fn checkpoint_turn_at(
        &self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        volume: Uuid,
        epoch: u64,
        periodic: bool,
    ) -> Result<bool> {
        if let Some((owner, operation)) = self.home_checkpoint.as_deref() {
            let original =
                Self::pending_drive_unload_at(tr, serial, route, &owner.drive, owner.claim).await?;
            if owner.volume != volume
                || !original.is_some_and(|work| {
                    work.ordinary_managed_home()
                        && work.request.operation() == *operation
                        && work.volume == Some(volume)
                        && work.writer_epoch == Some(epoch)
                        && !work.waiting_for_home
                        && !work.stop_preflight
                        && !work.refused
                })
            {
                return Err(CatalogError::OwnerFenced);
            }
        } else if periodic
            && let Some(task) = pending_at(tr, route.route.namespace, serial).await?
            && task["status"] == "running"
            && task["request"]["change"]["kind"] == "media-move"
            && task["request"]["change"]["destination"] == "homeslot"
            && task["execution"]["phase"] == "prepared"
            && task["request"]["change"]["volume"] == volume.to_string()
        {
            return Ok(false);
        }
        Ok(true)
    }

    pub(crate) async fn pending_drive_unload(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<DriveUnloadWork>> {
        let tr = self.db.create_trx()?;
        Self::pending_drive_unload_at(&tr, serial, route, drive, claim).await
    }

    async fn pending_drive_unload_at(
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<DriveUnloadWork>> {
        let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(tr, serial).await? {
            return Ok(None);
        }
        let Some((request, _, execution)) = drive_job(tr, ns, serial, drive).await? else {
            return Ok(None);
        };
        namespace(tr, serial, route).await?;
        let volume = volume_for(&request);
        let record = current(tr, &owner_key(ns, serial, drive))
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
                    && matches_loaded(record, volume, &execution.plan)
                    && volume.is_some() =>
            {
                writer_epoch(tr, ns, drive, claim, volume).await?
            }
            Some(step) if matches_drained(record, step, &execution.plan) => step.writer_epoch,
            None if execution.phase == MovePhase::Prepared
                && matches_loaded(record, volume, &execution.plan) =>
            {
                writer_epoch(tr, ns, drive, claim, volume).await?
            }
            _ => return Err(CatalogError::OwnerFenced),
        };
        let drive_return = shared_ie::drive_return_binding_at(tr, serial, &request).await?;
        let unassigned = drive_return.is_none() && record.phase == Phase::UnassignedLoaded;
        let requires_preflight = drive_return.is_some() || unassigned;
        // While the same worker still owns the unsent command, poll only the
        // persisted prerequisites. A successor must still reconcile the intent.
        let waiting_for_home = execution.waiting_for_home()
            && move_policy_at(tr, serial, &request, Some(&execution.plan))
                .await?
                .home_block
                .is_some();
        let version = tr.get_read_version().await?;
        Ok(Some(DriveUnloadWork {
            unload_command: execution.unload.map(|s| s.command),
            recall_mount: record.recall_mount,
            request,
            drive_return,
            volume,
            writer_epoch,
            phase: execution.phase,
            nominated: execution.unload_check_command(),
            requires_preflight,
            verified: execution
                .unload_check
                .and_then(|check| check.fresh_owner(version, unassigned))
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
    ) -> Result<UnloadAdmissionOutcome> {
        use UnloadAdmissionOutcome::*;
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
                            return Ok(Pending);
                        };
                        if execution.unload_rejection.is_some()
                            || execution.plan.is_direct_drive_export()
                        {
                            return Ok(Pending);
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
                            return Ok(Pending);
                        }
                        let binding =
                            shared_ie::drive_return_binding_at(&tr, serial, &request).await?;
                        if let Some(binding) = &binding {
                            binding.require_drive(claim)?;
                            if generation != Some(binding.generation()) {
                                return Ok(Pending);
                            }
                        }
                        let policy =
                            move_policy_at(&tr, serial, &request, Some(&execution.plan)).await?;
                        if let Some((reason, detail)) = policy.unload_block(execution.phase) {
                            #[cfg(feature = "fdb")]
                            if matches!(admission, UnloadAdmission::RecheckManagedHome)
                                && execution.phase == MovePhase::Unloading
                                && execution.unload.is_some_and(|step| {
                                    step.claim == claim && step.command == command && !step.settled
                                })
                            {
                                return Ok(HomeResetBlocked);
                            }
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
                            return Ok(Pending);
                        }
                        policy.require_command(ns, &request)?;
                        require_move_scope(&tr, ns, serial, &request, &execution.plan).await?;
                        #[cfg(feature = "fdb")]
                        if matches!(admission, UnloadAdmission::RecheckManagedHome)
                            && execution.phase != MovePhase::Unloading
                        {
                            // Includes a lost reply to a successful reset. This
                            // call can never authorize a subsequent command.
                            return Ok(Pending);
                        }
                        if matches!(admission, UnloadAdmission::RecheckUnassigned)
                            && execution.phase == MovePhase::Prepared
                        {
                            // A commit with an unknown result may already have restored
                            // the original nomination before FoundationDB retries.
                            if binding.is_none()
                                && execution.unload_check_command() == Some(command)
                                && current(&tr, &owner_key(ns, serial, drive))
                                    .await?
                                    .is_some_and(|record| {
                                        record.claim == claim
                                            && record.phase == Phase::UnassignedLoaded
                                            && matches_loaded(record, None, &execution.plan)
                                    })
                            {
                                return Ok(Accepted);
                            }
                            return Ok(Pending);
                        }
                        // Retrying nomination after an unknown commit must never consume
                        // a confirmation without the separate label and writer checks.
                        if matches!(admission, UnloadAdmission::Nominate)
                            && execution.phase != MovePhase::Prepared
                        {
                            return Ok(Pending);
                        }
                        if execution.phase == MovePhase::Unloading {
                            let owner = if let Some(step) = execution.unload.filter(|step| {
                                step.claim == claim && step.command == command && !step.settled
                            }) {
                                current(&tr, &owner_key(ns, serial, drive)).await?.filter(
                                    |record| matches_drained(*record, step, &execution.plan),
                                )
                            } else {
                                None
                            };
                            let Some(owner) = owner else {
                                return Ok(Pending);
                            };
                            #[cfg(feature = "fdb")]
                            if matches!(admission, UnloadAdmission::RecheckManagedHome) {
                                let Some(step) = execution.unload else {
                                    return Ok(Pending);
                                };
                                if binding.is_some()
                                    || execution.unload_check.is_some()
                                    || request.value()["change"]["destination"] != "homeslot"
                                    || step.volume.is_none()
                                    || step.volume != volume_for(&request)
                                    || step.writer_epoch
                                        != writer_epoch(&tr, ns, drive, claim, step.volume).await?
                                {
                                    return Ok(Pending);
                                }
                                // Keep the same task and unconfirmed receipt. The
                                // transient checkpoint is gone, so the next turn must
                                // read both physical labels and rebuild the proof.
                                execution.phase = MovePhase::Prepared;
                                execution.unload = None;
                                execution.error = Some("unload_not_issued".into());
                                let volume = step.volume.ok_or(CatalogError::Incomplete)?;
                                unload::preserve_pending_at(&tr, serial, volume, operation, || {
                                    store(
                                        &tr,
                                        &owner_key(ns, serial, drive),
                                        Record {
                                            phase: Phase::Reading { volume },
                                            ..owner
                                        },
                                    )
                                })
                                .await?;
                                save(&tr, &request, &mut task, &execution).await?;
                                #[cfg(test)]
                                if ABORT_HOME_RESET.lock().unwrap().remove(&operation) {
                                    // Abort after all writes have been staged, before commit.
                                    return Err(CatalogError::Incomplete);
                                }
                                return Ok(Pending);
                            }
                            if matches!(admission, UnloadAdmission::RecheckUnassigned) {
                                if binding.is_some() || owner.phase != Phase::UnassignedLoaded {
                                    return Ok(Pending);
                                }
                                // Only the original drive executor can attest it never
                                // submitted this command. Require a fresh changer sample.
                                execution.phase = MovePhase::Prepared;
                                execution.unload = None;
                                execution.unload_check = Some(plan::UnloadCheck::pending(command));
                                execution.error = Some("unload_not_issued".into());
                                save(&tr, &request, &mut task, &execution).await?;
                                return Ok(Accepted);
                            }
                            if let UnloadAdmission::Checked { writer, .. } = admission
                                && let Some(step) = execution.unload
                            {
                                if step.writer_epoch != writer {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                admission
                                    .require_writer_at(&tr, ns, serial, (drive, claim), step.volume)
                                    .await?;
                            }
                            if binding.is_none() {
                                return Ok(match (admission, owner.phase) {
                                    // The original commit may have succeeded without a reply.
                                    // Only a freshly consumed grant can authorize this command.
                                    (UnloadAdmission::Checked { .. }, Phase::UnassignedLoaded) => {
                                        UnassignedFreshFor(Duration::ZERO)
                                    }
                                    (UnloadAdmission::Checked { .. }, _) => Accepted,
                                    _ => Pending,
                                });
                            }
                            if execution.unload_refused() {
                                return Ok(Pending);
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
                                    return Ok(Pending);
                                }
                                UnloadAdmission::Dispatch => {
                                    let Some(changer) = execution
                                        .unload_check
                                        .and_then(|check| check.current_owner(version))
                                    else {
                                        return Ok(Pending);
                                    };
                                    rescan::require_changer_inflight_at(&tr, ns, serial, changer)
                                        .await?;
                                    execution.unload_check = None;
                                    execution.unload.as_mut().unwrap().unissued = false;
                                    execution.error = None;
                                    save(&tr, &request, &mut task, &execution).await?;
                                    return Ok(Accepted);
                                }
                                // A retry of the intent can only observe that it committed.
                                UnloadAdmission::Checked { .. } => return Ok(Accepted),
                                _ => return Ok(Pending),
                            }
                        }
                        if execution.phase != MovePhase::Prepared || execution.stopping_preflight()
                        {
                            return Ok(Pending);
                        }
                        let volume = volume_for(&request);
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key)
                            .await?
                            .filter(|record| {
                                record.claim == claim
                                    && matches_loaded(*record, volume, &execution.plan)
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        if binding
                            .as_ref()
                            .is_some_and(|binding| binding.queue_expired())
                        {
                            return Ok(Pending);
                        }
                        let mut outcome = Accepted;
                        if binding.is_some() || record.phase == Phase::UnassignedLoaded {
                            if matches!(admission, UnloadAdmission::Nominate) {
                                if execution.unload_check_command() != Some(command) {
                                    execution.unload_check =
                                        Some(plan::UnloadCheck::pending(command));
                                    save(&tr, &request, &mut task, &execution).await?;
                                }
                                return Ok(Pending);
                            }
                            let Some((changer, remaining)) = execution
                                .unload_check
                                .filter(|check| check.command == command)
                                .and_then(|check| check.fresh_owner(version, binding.is_none()))
                            else {
                                return Ok(Pending);
                            };
                            rescan::require_changer_inflight_at(&tr, ns, serial, changer).await?;
                            execution.unload_check = None;
                            if binding.is_none() {
                                outcome = UnassignedFreshFor(remaining);
                            }
                        }
                        let UnloadAdmission::Checked {
                            index,
                            writer: writer_epoch,
                            needs_settled_scope,
                            ..
                        } = admission
                        else {
                            return Ok(Pending);
                        };
                        admission
                            .require_writer_at(&tr, ns, serial, (drive, claim), volume)
                            .await?;
                        if needs_settled_scope {
                            let volume = volume.ok_or(CatalogError::Incomplete)?;
                            let (current, verified) =
                                unload::verified_boundary_at(&tr, serial, volume).await?;
                            if !verified || Some(current) != index || writer_epoch.is_some() {
                                return Err(CatalogError::Incomplete);
                            }
                        } else if let Some(volume) = volume.filter(|_| writer_epoch.is_none()) {
                            volume_write_binding::require_deferred_release_at(&tr, ns, volume)
                                .await?;
                        }
                        if let Some(volume) = volume {
                            unload::prepare_at(&tr, serial, volume, operation, index).await?;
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
                                phase: drained_phase(volume, record.phase),
                                ..record
                            },
                        )?;
                        logical_libraries::note_mechanical_observation_stale(&tr, ns, serial);
                        save(&tr, &request, &mut task, &execution).await?;
                        Ok(outcome)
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
                            .filter(|r| matches_drained(*r, step, &execution.plan))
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
                                phase: loaded_phase(step.volume, record.phase),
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
                                if !matches_drained(record, step, &execution.plan) {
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
                            || (!matches_drained(record, step, &execution.plan)
                                && !matches_loaded(record, step.volume, &execution.plan))
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        binding.require_identity(&tr).await?;
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: loaded_phase(step.volume, record.phase),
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
        evidence: UnloadEvidence,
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
                            .is_some_and(|record| matches_drained(record, *step, &execution.plan))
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
                            if let Some(volume) = step.volume {
                                unload::confirm_at(&tr, volume, operation, evidence).await?;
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

    pub(crate) async fn begin_unassigned_unload_check(&self) -> Result<UnloadInventorySample> {
        let started = Instant::now();
        let version = self.db.create_trx()?.get_read_version().await?;
        Ok(UnloadInventorySample { started, version })
    }

    // Serialize missing changer evidence against the drive's UNLOAD
    // intent. Never change a checkpoint that has already advanced.
    pub(crate) async fn record_unload_check(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        request: &ManagementRequest,
        observed: Option<UnloadObservation>,
        reason: Option<&'static str>,
    ) -> Result<bool> {
        let (observed_command, sample) = match observed {
            Some(UnloadObservation::UnassignedHome(command, sample)) => {
                (Some((MovePhase::Prepared, command)), Some(sample))
            }
            Some(UnloadObservation::SharedIe(phase, command)) => (Some((phase, command)), None),
            None => (None, None),
        };
        let recorded_at = Instant::now();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = MoveAuthority::Changer(claim)
                            .require(&tr, serial, route)
                            .await?;
                        let mut task = require_gate(&tr, ns, serial, request).await?;
                        if task["owner_epoch"] != claim.round {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let mut execution =
                            MoveExecution::parse(task["execution"].clone(), request)?;
                        let before = execution.unload_check;
                        let unassigned = shared_ie::drive_return_binding_at(&tr, serial, request)
                            .await?
                            .is_none();
                        if unassigned {
                            if execution.phase != MovePhase::Prepared || before.is_none() {
                                return Ok(false);
                            }
                            let drive = execution
                                .plan
                                .source
                                .drive_serial
                                .as_deref()
                                .ok_or(CatalogError::OwnerFenced)?;
                            require_unassigned_loaded(&tr, ns, serial, drive).await?;
                            require_move_scope(&tr, ns, serial, request, &execution.plan).await?;
                        }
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
                            check.verified_version = if reason.is_none()
                                && Some((execution.phase, check.command)) == observed_command
                            {
                                match (&sample, unassigned) {
                                    (Some(sample), true) => {
                                        // The read version predates the hardware capture. A
                                        // retry can only increase age, never renew the grant.
                                        let version = tr.get_read_version().await?;
                                        if sample.started.elapsed() < UnloadCheck::FRESH_FOR
                                            && UnloadCheck::remaining(sample.version, version)
                                                .is_some()
                                        {
                                            UnloadCheck::encode_sample_version(sample.version)
                                        } else {
                                            None
                                        }
                                    }
                                    (None, false)
                                        if recorded_at.elapsed() < UnloadCheck::FRESH_FOR =>
                                    {
                                        Some(tr.get_read_version().await?)
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            check.verified_by = check.verified_version.map(|_| claim);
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
                matches_loaded(record, volume_for(request), plan)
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
                        if execution
                            .unload
                            .is_some_and(|step| matches_drained(record, step, &execution.plan))
                            || (execution.phase == MovePhase::Prepared
                                && matches_loaded(record, volume, &execution.plan))
                        {
                            return Ok(DriveMoveRecovery::Pending);
                        }
                        if !matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if execution.phase == MovePhase::Prepared
                            && unassigned_phase(record.phase) == Phase::UnassignedLoaded
                            && !no_medium
                        {
                            // With no original command to reconcile, prove the
                            // drive is still occupied through normal recovery.
                            return Ok(DriveMoveRecovery::Normal);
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
                            let confirmed = execution.unload.is_some_and(|step| step.settled);
                            recover_unload(
                                &mut execution,
                                binding.as_ref(),
                                claim,
                                no_medium,
                                recovered,
                            );
                            if !confirmed
                                && let Some(volume) = execution
                                    .unload
                                    .filter(|s| s.settled)
                                    .and_then(|s| s.volume)
                            {
                                unload::confirm_at(
                                    &tr,
                                    volume,
                                    request.operation(),
                                    UnloadEvidence::Observed,
                                )
                                .await?;
                            }
                            save(&tr, &request, &mut task, &execution).await?;
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: drained_phase(volume, record.phase),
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
