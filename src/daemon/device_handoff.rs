use super::drive::catalog;
use super::executor::{DeviceCatalog, require_handoff_released};
use crate::error::{Result, TapeError};
use crate::managed_catalog::{
    DeviceClaim, DeviceFencePlan, DeviceReleaseWork, InitialPrMutation, InitialRegistrationUpdate,
};
use crate::scsi::{
    reservation::{self, FcPrNexus},
    transport::{ScsiTransport, ScsiWriteDispatch},
};
use std::cell::Cell;

// Journal cleanup can fail independently. Never replace a confirmed
// ownership loss with an ordinary catalog or transport failure.
fn settle<T>(result: Result<T>, cleanup: Result<()>) -> Result<T> {
    if result.as_ref().is_err_and(reservation::ownership_lost) {
        return result;
    }
    cleanup?;
    result
}

pub(super) async fn require_onboarding_progress(
    control: &DeviceCatalog,
    device: &str,
) -> Result<()> {
    let allowed = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        control
            .catalog
            .may_advance_onboard_device(&control.serial, device),
    )
    .await
    .map_err(|_| TapeError::NotReady("读取带库纳管续跑策略超时".into()))?
    .map_err(catalog)?;
    if !allowed {
        return Err(TapeError::OnboardPaused);
    }
    Ok(())
}

pub(super) async fn require_onboarding_probe(control: &DeviceCatalog, device: &str) -> Result<()> {
    match require_onboarding_progress(control, device).await {
        Err(TapeError::OnboardPaused)
            if control
                .catalog
                .initial_pr_needs_reconciliation(&control.serial, control.route, device)
                .await
                .map_err(catalog)? =>
        {
            Ok(())
        }
        result => result,
    }
}

pub(super) async fn reconcile_onboarding_pr(
    control: &DeviceCatalog,
    device_serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
) -> Result<Option<FcPrNexus>> {
    match control
        .catalog
        .initial_pr_journal_state(&control.serial, control.route, device_serial)
        .await
        .map_err(catalog)?
    {
        None => Ok(None),
        Some(false) => {
            let path = FcPrNexus::try_read(device)?;
            if path.is_none() && (device.has_fc_path() || !device.verified_non_fc()) {
                return Err(TapeError::NotReady(
                    "首次隔离恢复缺少已核验的设备路径".into(),
                ));
            }
            Ok(path)
        }
        Some(true) => {
            let observed = reservation::read_fc_registration_evidence(device)?;
            control
                .catalog
                .reconcile_initial_pr(
                    &control.serial,
                    control.route,
                    device_serial,
                    claim,
                    &observed,
                )
                .await
                .map_err(catalog)?;
            Ok(observed.scope)
        }
    }
}

struct FenceTransport<'a> {
    io: &'a dyn ScsiTransport,
    control: &'a DeviceCatalog,
    serial: &'a str,
    claim: DeviceClaim,
    issue: uuid::Uuid,
    issued: Cell<bool>,
    retrying_register: Cell<bool>,
    initial_nexus: Cell<Option<FcPrNexus>>,
    dispatch_nexus: Option<FcPrNexus>,
    registrations: Vec<(u64, Option<FcPrNexus>, bool)>,
    local_registration: Option<(reservation::ReservationKey, FcPrNexus)>,
    required_scope: Option<FcPrNexus>,
    mode: FenceMode,
}

#[derive(Clone, Copy)]
enum FenceMode {
    Initial,
    Ordinary,
    Quiesced(DeviceClaim),
}

fn verify_fc_registrations(
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
    path: Option<FcPrNexus>,
    registrations: &[(u64, Option<FcPrNexus>, bool)],
    registered: bool,
    require_holder: bool,
) -> Result<()> {
    let proof = reservation::read_fc_registration_evidence(device)?;
    let next = claim.reservation().0;
    if proof.status.keys.len() != registrations.len() + usize::from(registered)
        || !registrations.iter().all(|&(key, path, previous)| {
            if previous {
                proof.observes_registration(key, path)
            } else {
                proof.confirms(key, path)
            }
        })
        || registered && !proof.confirms(next, path)
        || require_holder
            && proof.status.holder
                != registrations
                    .first()
                    .map(|(key, _, _)| (*key, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
    {
        return Err(TapeError::NotReady(
            "发令前无法确认全部原注册的 FC 路径".into(),
        ));
    }
    Ok(())
}

impl FenceTransport<'_> {
    fn update(&self, update: InitialRegistrationUpdate) -> Result<()> {
        let dispatch = matches!(
            update,
            InitialRegistrationUpdate::Issue | InitialRegistrationUpdate::IssueFrom(_)
        );
        let catalog_ref = &self.control.catalog;
        let serial = &self.control.serial;
        let route = self.control.route;
        match self.mode {
            FenceMode::Initial => {
                futures_executor::block_on(catalog_ref.update_initial_registration(
                    serial,
                    route,
                    self.serial,
                    self.claim,
                    self.issue,
                    update,
                ))
            }
            FenceMode::Ordinary => {
                futures_executor::block_on(catalog_ref.update_ordinary_device_fence(
                    serial,
                    route,
                    self.serial,
                    self.claim,
                    self.issue,
                    dispatch,
                    self.dispatch_nexus,
                ))
            }
            FenceMode::Quiesced(prior) => {
                futures_executor::block_on(catalog_ref.update_quiesced_rekey_target(
                    serial,
                    route,
                    self.serial,
                    prior,
                    self.claim,
                    self.issue,
                    dispatch,
                    self.dispatch_nexus,
                ))
            }
        }
        .map_err(catalog)
    }

    fn ordinary_registered(&self, registered: bool) -> Result<()> {
        futures_executor::block_on(self.control.catalog.update_ordinary_stage(
            &self.control.serial,
            self.control.route,
            self.serial,
            self.claim,
            self.issue,
            !registered,
            self.dispatch_nexus,
            Some(registered),
        ))
        .map_err(catalog)
    }

    fn require_dispatch_path(&self) -> Result<()> {
        match self.dispatch_nexus {
            Some(path) if path.is_bound_to(self.io)? => Ok(()),
            None if !self.io.has_fc_path()
                && (!matches!(self.mode, FenceMode::Initial) || self.io.verified_non_fc()) =>
            {
                Ok(())
            }
            _ => Err(TapeError::NotReady("接管期间 FC 发令路径已变化".into())),
        }
    }

    fn verify_registration_paths(&self, registered: bool) -> Result<()> {
        if self.registrations.is_empty() && !registered && self.dispatch_nexus.is_none() {
            return Ok(());
        }
        if matches!(self.mode, FenceMode::Initial) && self.dispatch_nexus.is_none() {
            self.require_dispatch_path()?;
            let before = reservation::read_handoff_status(self.io)?;
            if before.keys.len() != self.registrations.len()
                || !self.registrations.iter().all(|(key, path, previous)| {
                    path.is_none() && !previous && before.keys.contains(key)
                })
                || before.holder.is_some_and(|(key, kind)| {
                    kind != reservation::PR_TYPE_EXCLUSIVE_ACCESS || !before.keys.contains(&key)
                })
            {
                return Err(TapeError::NotReady("首次非 FC 隔离的原注册已变化".into()));
            }
            return Ok(());
        }
        let mut expected = self.registrations.clone();
        if !registered
            && matches!(self.mode, FenceMode::Ordinary)
            && let Some((key, path)) = self.local_registration
        {
            expected.push((key.0, Some(path), false));
        }
        verify_fc_registrations(
            self.io,
            self.claim,
            self.dispatch_nexus,
            &expected,
            registered,
            !matches!(self.mode, FenceMode::Initial),
        )
    }

    fn execute_initial_mutation(
        &self,
        action: u8,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        let before = reservation::read_handoff_status(self.io)?;
        let own = self.claim.reservation().0;
        let mutation = match action {
            reservation::SA_OUT_RESERVE
                if before.holder.is_none() && before.keys.as_slice() == [own] =>
            {
                InitialPrMutation::Reserve
            }
            reservation::SA_OUT_PREEMPT_ABORT => {
                let victim = data
                    .get(8..16)
                    .map(|bytes| u64::from_be_bytes(bytes.try_into().expect("PR key length")))
                    .filter(|victim| *victim != own && before.keys.contains(victim))
                    .ok_or_else(|| TapeError::NotReady("首次隔离的原抢占目标已变化".into()))?;
                if !before.keys.contains(&own)
                    || before
                        .holder
                        .is_some_and(|(_, kind)| kind != reservation::PR_TYPE_EXCLUSIVE_ACCESS)
                {
                    return Err(TapeError::NotReady(
                        "首次隔离的注册表或预留类型已变化".into(),
                    ));
                }
                let expected_holder = before
                    .holder
                    .map(|(key, kind)| (if key == victim { own } else { key }, kind));
                InitialPrMutation::Preempt {
                    victim,
                    generation: before.generation,
                    expected_holder,
                }
            }
            _ => return Err(TapeError::NotReady("首次隔离的原预留状态已变化".into())),
        };
        if matches!(mutation, InitialPrMutation::Reserve)
            && let Some(path) = self.initial_nexus.get()
        {
            let proof = reservation::complete_fc_registration_evidence(self.io, before.clone())?;
            if !proof.confirms(own, Some(path)) {
                return Err(TapeError::NotReady(
                    "首次 RESERVE 前无法确认本机注册".into(),
                ));
            }
        }
        let evidence = if self.dispatch_nexus.is_some()
            && matches!(mutation, InitialPrMutation::Preempt { .. })
        {
            let proof = reservation::read_fc_registration_evidence(self.io)?;
            let mut compared = before.clone();
            compared.keys.sort_unstable();
            if proof.status != compared {
                return Err(TapeError::NotReady(
                    "首次隔离的原注册表在发令前已变化".into(),
                ));
            }
            Some(proof)
        } else {
            None
        };
        let issue = uuid::Uuid::new_v4();
        let update = |mutation, observed| {
            futures_executor::block_on(self.control.catalog.update_initial_pr_mutation(
                &self.control.serial,
                self.control.route,
                self.serial,
                self.claim,
                issue,
                mutation,
                observed,
            ))
            .map_err(catalog)
        };
        if let Err(error) = update(Some((mutation, evidence.as_ref())), Some(&before)) {
            // The marker may have committed before a transaction retry.
            // This call has not reached the transport. Clear only our issue.
            return settle(Err(error), update(None, None));
        }
        if let Err(error) = self.require_dispatch_path() {
            return settle(Err(error), update(None, None));
        }
        let result = match self.io.execute_write_with_dispatch(cdb, data, timeout) {
            ScsiWriteDispatch::NotDispatched(error) => {
                return settle(Err(error), update(None, None));
            }
            ScsiWriteDispatch::Dispatched(result) => result,
        };
        if result.as_ref().is_ok_and(|r| {
            r.status == crate::scsi::sg_io::SCSI_STATUS_GOOD && r.transferred == data.len()
        }) {
            let after = reservation::read_handoff_status(self.io)?;
            update(None, Some(&after))?;
        } else if matches!(result, Err(TapeError::ReservationConflict { .. }))
            || result
                .as_ref()
                .is_err_and(reservation::current_unit_attention)
        {
            return settle(result, update(None, None));
        }
        result
    }

    fn finish<T>(&self, result: Result<T>) -> Result<T> {
        // Retry admission may fail before another CDB reaches the transport.
        // The flag only survives while every dispatched REGISTER returned UA.
        if self.retrying_register.get() {
            return settle(result, self.update(InitialRegistrationUpdate::Reject));
        }
        result
    }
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
        let pr_out = cdb.first() == Some(&crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT);
        if pr_out {
            self.require_dispatch_path()?;
        }

        if pr_out
            && matches!(self.mode, FenceMode::Initial)
            && let Some(action) = cdb.get(1).map(|byte| byte & 0x1f)
            && matches!(
                action,
                reservation::SA_OUT_RESERVE | reservation::SA_OUT_PREEMPT_ABORT
            )
        {
            return self.execute_initial_mutation(action, cdb, data, timeout);
        }
        let registering = pr_out
            && cdb
                .get(1)
                .is_some_and(|action| action & 0x1f == reservation::SA_OUT_REGISTER)
            && data.get(8..16) == Some(self.claim.reservation().0.to_be_bytes().as_slice());
        let track = match self.mode {
            FenceMode::Ordinary => {
                pr_out && (!self.issued.get() || registering && self.retrying_register.get())
            }
            FenceMode::Initial | FenceMode::Quiesced(_) => registering,
        };
        if !track {
            // The preceding REGISTER may already have taken effect. Recheck
            // its issue before every follow-up, without rejecting that issue
            // if the next CDB is denied.
            if pr_out && !matches!(self.mode, FenceMode::Initial) {
                if self.dispatch_nexus.is_some() {
                    self.verify_registration_paths(true)?;
                }
                if matches!(self.mode, FenceMode::Ordinary) {
                    // Persist the mutation boundary before dispatch. A failed
                    // admission cannot have reached the transport.
                    if let Err(e) = self
                        .ordinary_registered(false)
                        .and_then(|_| self.require_dispatch_path())
                    {
                        return settle(Err(e), self.ordinary_registered(true));
                    }
                    return match self.io.execute_write_with_dispatch(cdb, data, timeout) {
                        ScsiWriteDispatch::NotDispatched(e) => {
                            settle(Err(e), self.ordinary_registered(true))
                        }
                        ScsiWriteDispatch::Dispatched(result)
                            if result.as_ref().is_err_and(|e| {
                                matches!(e, TapeError::ReservationConflict { .. })
                                    || reservation::current_unit_attention(e)
                            }) =>
                        {
                            settle(result, self.ordinary_registered(true))
                        }
                        ScsiWriteDispatch::Dispatched(result) => result,
                    };
                }
                self.update(InitialRegistrationUpdate::Issue)?;
                self.require_dispatch_path()?;
            }
            return self.io.execute_write(cdb, data, timeout);
        }
        // Read before durable authorization. Pause, nexus and claim checks
        // below must still run after the last FULL STATUS, even on UA retries.
        if registering {
            self.verify_registration_paths(false)?;
        }
        if !self.issued.get() {
            // UNIT ATTENTION retries belong to this same logical dispatch.
            let nexus =
                if matches!(self.mode, FenceMode::Initial) || self.local_registration.is_some() {
                    self.dispatch_nexus
                } else {
                    None
                };
            if matches!(self.mode, FenceMode::Initial) && nexus.is_none() && self.io.has_fc_path() {
                return Err(TapeError::NotReady(
                    "首次 REGISTER 缺少完整 FC 发令路径".into(),
                ));
            }
            if self.required_scope.is_some_and(|required| {
                !nexus.is_some_and(|observed| observed.same_target(required))
            }) {
                return Err(TapeError::NotReady(
                    "首次 REGISTER 的目标端口已离开原 PR 范围".into(),
                ));
            }
            if let Some((_, prior)) = self.local_registration
                && nexus != Some(prior)
            {
                return Err(TapeError::NotReady(
                    "首次 REGISTER 无法确认原 FC 发令路径和注册".into(),
                ));
            }
            let update = nexus.map_or(
                InitialRegistrationUpdate::Issue,
                InitialRegistrationUpdate::IssueFrom,
            );
            self.initial_nexus.set(nexus);
            if let Err(error) = self.update(update) {
                // The transaction may have committed before a retry found
                // the pause. No CDB has left this call. Reject only this UUID.
                let _ = self.update(InitialRegistrationUpdate::Reject);
                return Err(error);
            }
            self.issued.set(true);
        } else {
            // A retry must still be admitted after a durable onboarding freeze.
            let update = self.initial_nexus.get().map_or(
                InitialRegistrationUpdate::Issue,
                InitialRegistrationUpdate::IssueFrom,
            );
            self.update(update)?;
        }
        // From here each exit settles its own rejection or preserves an
        // ambiguous dispatch. Never reject a new attempt based on an old UA.
        self.retrying_register.set(false);
        if let Err(error) = self.require_dispatch_path() {
            return settle(Err(error), self.update(InitialRegistrationUpdate::Reject));
        }
        let result = match self.io.execute_write_with_dispatch(cdb, data, timeout) {
            ScsiWriteDispatch::NotDispatched(error) => {
                return settle(Err(error), self.update(InitialRegistrationUpdate::Reject));
            }
            ScsiWriteDispatch::Dispatched(result) => result,
        };
        self.retrying_register.set(
            registering
                && result
                    .as_ref()
                    .is_err_and(reservation::current_unit_attention),
        );
        match (&result, self.mode) {
            (Ok(reply), FenceMode::Ordinary)
                if registering && reply.status == 0 && reply.transferred == data.len() =>
            {
                self.ordinary_registered(true)?
            }
            (Ok(reply), FenceMode::Initial)
                if reply.status == crate::scsi::sg_io::SCSI_STATUS_GOOD
                    && reply.transferred == data.len() =>
            {
                self.update(InitialRegistrationUpdate::Confirm)?
            }
            (Err(TapeError::ReservationConflict { .. }), _) if registering => {
                return settle(result, self.update(InitialRegistrationUpdate::Reject));
            }
            _ => {}
        }
        result
    }
}

#[cfg(test)]
pub(super) fn fence_after_intent(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
    plan: DeviceFencePlan,
    observed: &reservation::PrStatus,
) -> Result<reservation::FenceOutcome> {
    fence_with_dispatch_nexus(control, serial, device, claim, plan, observed)
        .map(|(outcome, _)| outcome)
}
pub(super) fn fence_with_dispatch_nexus(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
    plan: DeviceFencePlan,
    observed: &reservation::PrStatus,
) -> Result<(reservation::FenceOutcome, Option<FcPrNexus>)> {
    let next = claim.reservation();
    let mode = match plan {
        DeviceFencePlan::Initial { .. } => FenceMode::Initial,
        DeviceFencePlan::Existing(Some(prior)) if prior.node == claim.node => {
            FenceMode::Quiesced(prior)
        }
        DeviceFencePlan::Existing(_) | DeviceFencePlan::ResumeRegistration { .. } => {
            FenceMode::Ordinary
        }
    };
    let onboard_changer_nexus = if serial == control.serial {
        let record =
            futures_executor::block_on(control.catalog.get_library_onboard_by_serial(serial))
                .map_err(catalog)?;
        let port = record
            .filter(|record| record.phase != crate::managed_catalog::LibraryOnboardPhase::Online)
            .and_then(|record| record.changer_target_port);
        port.map(|port| {
            FcPrNexus::try_read(device)?
                .filter(|nexus| port == format!("0x{:016x}", nexus.target))
                .ok_or_else(|| TapeError::NotReady("无法在发令前核验纳管机械手的 FC 路径".into()))
        })
        .transpose()?
    } else {
        None
    };
    let dispatch_nexus = match onboard_changer_nexus {
        Some(n) => Some(n),
        None => FcPrNexus::try_read(device)?,
    };
    if dispatch_nexus.is_none() && device.has_fc_path() {
        return Err(TapeError::NotReady("接管缺少完整 FC 发令路径".into()));
    }
    let registrations = match &plan {
        DeviceFencePlan::Initial { registrations, .. } => registrations.clone(),
        DeviceFencePlan::Existing(Some(prior))
        | DeviceFencePlan::ResumeRegistration { prior, .. } => {
            let previous = futures_executor::block_on(control.catalog.predecessor_nexus(
                &control.serial,
                control.route,
                serial,
                *prior,
            ))
            .map_err(catalog)?;
            match (dispatch_nexus, previous) {
                (None, None) => Vec::new(),
                (Some(current), Some(path))
                    if !matches!(mode, FenceMode::Quiesced(_)) || current == path =>
                {
                    vec![(prior.reservation().0, Some(path), true)]
                }
                _ => return Err(TapeError::NotReady("接管无法确认前驱 FC 路径".into())),
            }
        }
        _ => Vec::new(),
    };
    if let DeviceFencePlan::ResumeRegistration { path, .. } = &plan
        && *path != dispatch_nexus
    {
        return Err(TapeError::NotReady("接续注册必须使用原发令路径".into()));
    }
    let transport = FenceTransport {
        io: device,
        control,
        serial,
        claim,
        issue: uuid::Uuid::new_v4(),
        issued: Cell::new(false),
        retrying_register: Cell::new(false),
        initial_nexus: Cell::new(None),
        dispatch_nexus,
        registrations,
        local_registration: match &plan {
            DeviceFencePlan::Initial { local, .. } => {
                local.and_then(|(key, path)| path.map(|p| (key, p)))
            }
            DeviceFencePlan::ResumeRegistration {
                local,
                path: Some(path),
                ..
            } => Some((local.reservation(), *path)),
            _ => None,
        },
        required_scope: match &plan {
            DeviceFencePlan::Initial { required_scope, .. } => *required_scope,
            _ => None,
        },
        mode,
    };
    let result = match (plan, mode) {
        (DeviceFencePlan::Initial { local, .. }, _) => reservation::fence_initial_registrations(
            &transport,
            &observed.keys,
            local.map(|(key, _)| key),
            next,
        ),
        (_, FenceMode::Quiesced(prior)) => {
            reservation::rekey_quiesced(&transport, prior.reservation(), next)
        }
        (DeviceFencePlan::ResumeRegistration { prior, local, .. }, _) => {
            reservation::resume_registered(
                &transport,
                next,
                prior.reservation(),
                local.reservation(),
            )
        }
        (DeviceFencePlan::Existing(prior), _) => {
            reservation::fence_expected(&transport, next, prior.map(DeviceClaim::reservation))
        }
    };

    let result = transport.finish(result)?;
    if let Some(nexus) = onboard_changer_nexus
        && !matches!(mode, FenceMode::Initial)
        && matches!(result, reservation::FenceOutcome::Fenced { .. })
    {
        let proof = reservation::read_fc_registration_evidence(device)?;
        if !nexus.is_bound_to(device)? || !proof.confirms(next.0, Some(nexus)) {
            return Err(TapeError::NotReady(
                "无法确认纳管机械手原 FC 发令路径的 PR 回执".into(),
            ));
        }
        futures_executor::block_on(control.catalog.remember_onboard_changer_pr(
            serial,
            control.route,
            claim,
            nexus,
        ))
        .map_err(catalog)?;
    }
    Ok((result, dispatch_nexus))
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手"]
async fn pending_fc_changer_never_dispatches_through_a_different_target() {
    use crate::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome, ManagedCatalog};
    use crate::scsi::{cdb::opcode, onboarding_test_fixture::SimLibrary};
    use std::sync::Arc;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = uuid::Uuid::new_v4();
    let serial = format!("FC-WRONG-{namespace}");
    let drive = format!("D-{namespace}");
    let LibraryOnboardOutcome::Admitted { route, .. } = catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace,
            name: None,
            changer_target_port: Some("0x5000a00000000001".into()),
            requested_changer_target_port: Some("0x5000a00000000001".into()),
            auto_resume: Some(false),
            drive_serials: vec![drive.clone()],
        })
        .await
        .unwrap()
    else {
        panic!("首次纳管未受理")
    };
    let library = SimLibrary::with_serials(serial.clone(), vec![drive], 1, 1);
    library.enable_changer_pr();
    library.set_changer_pr_nexus(2, 0x5000000000000001, 2);
    let wrong = library.changer_as(2);
    let claim = DeviceClaim { node: 1, round: 10 };
    let observed = reservation::read_handoff_status(&wrong).unwrap();
    let plan = catalog
        .begin_recall_changer_on_target(&serial, route, claim, &observed, FcPrNexus::read(&wrong))
        .await
        .unwrap();
    let control = DeviceCatalog {
        serial: serial.clone(),
        route,
        catalog,
        storage: Default::default(),
    };
    assert!(fence_after_intent(&control, &serial, &wrong, claim, plan, &observed).is_err());
    assert!(
        !wrong
            .command_log()
            .iter()
            .any(|&cdb| cdb == opcode::PERSISTENT_RESERVE_OUT)
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_fence_admits_round_65_after_64_failures_before_register() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::{
        cdb::opcode,
        onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
    };
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = Uuid::new_v4();
    let serial = format!("EMPTY-FENCE-{namespace}");
    let drive = format!("DRV-{namespace}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[&drive])
        .await
        .unwrap();
    let control = DeviceCatalog {
        catalog,
        serial,
        route,
        storage: Default::default(),
    };
    let library = SimLibrary::new(1, 1, 1);
    let device = library.drive_as(0, 1);
    for round in 1..=65 {
        let claim = DeviceClaim { node: 1, round };
        let before = reservation::read_handoff_status(&device).unwrap();
        assert!(before.keys.is_empty() && before.holder.is_none());
        let plan = control
            .catalog
            .begin_drive_read_fence(&control.serial, control.route, &drive, claim, &before)
            .await
            .unwrap();
        if round <= 64 {
            device.inject(Fault {
                opcode: opcode::PERSISTENT_RESERVE_IN,
                action: FaultAction::HostError(3),
                after: 0,
                remaining: 1,
            });
            assert!(matches!(
                fence_after_intent(&control, &drive, &device, claim, plan, &before),
                Err(TapeError::ScsiHost(3))
            ));
        } else {
            assert!(
                !device
                    .command_log()
                    .contains(&opcode::PERSISTENT_RESERVE_OUT)
            );
            assert!(matches!(
                fence_after_intent(&control, &drive, &device, claim, plan, &before).unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
        }
    }
    let last = DeviceClaim { node: 1, round: 65 };
    control
        .catalog
        .begin_drive_read_recovery(&control.serial, control.route, &drive, last)
        .await
        .unwrap();
    let held = reservation::read_handoff_status(&device).unwrap();
    assert!(
        control
            .catalog
            .begin_drive_read_fence(
                &control.serial,
                control.route,
                &drive,
                DeviceClaim { node: 1, round: 66 },
                &held,
            )
            .await
            .is_err(),
        "可能已发出恢复命令时，同节点接管不得复用首次隔离证明"
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn existing_fence_does_not_consult_an_initial_registration_journal() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::onboarding_test_fixture::SimLibrary;
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let namespace = Uuid::new_v4();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let serial = format!("EXISTING-FENCE-{namespace}");
    let drive = &format!("DRV-{namespace}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[drive])
        .await
        .unwrap();
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial,
        route,
        storage: Default::default(),
    };
    let prior = DeviceClaim { node: 1, round: 10 };
    let claim = DeviceClaim { node: 2, round: 20 };
    let library = SimLibrary::new(1, 1, 1);
    let old_device = library.drive_as(0, 1);
    let empty = reservation::read_handoff_status(&old_device).unwrap();
    let initial = catalog
        .begin_drive_read_fence(&control.serial, route, drive, prior, &empty)
        .await
        .unwrap();
    assert!(matches!(
        fence_after_intent(&control, drive, &old_device, prior, initial, &empty).unwrap(),
        reservation::FenceOutcome::Fenced { .. }
    ));
    catalog
        .begin_drive_read_recovery(&control.serial, route, drive, prior)
        .await
        .unwrap();
    catalog
        .confirm_idle_read_drive(&control.serial, route, drive, prior, (0, 0))
        .await
        .unwrap();
    let successor = library.drive_as(0, 2);
    let before = reservation::read_handoff_status(&successor).unwrap();
    let plan = catalog
        .begin_drive_read_fence(&control.serial, route, drive, claim, &before)
        .await
        .unwrap();
    assert!(matches!(plan, DeviceFencePlan::Existing(Some(saved)) if saved == prior));
    let outcome = fence_after_intent(&control, drive, &successor, claim, plan, &before).unwrap();
    assert!(matches!(
        outcome,
        reservation::FenceOutcome::Fenced { after, .. }
            if after.keys == [claim.reservation().0]
    ));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手和驱动器"]
async fn ordinary_takeover_rejects_a_registration_without_original_holder() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::{
        cdb::{opcode, persistent_reserve_out},
        onboarding_test_fixture::SimLibrary,
    };
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = Uuid::new_v4();
    let serial = format!("RELEASED-HOLDER-{namespace}");
    let drive = format!("DRV-{namespace}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[&drive])
        .await
        .unwrap();
    let control = DeviceCatalog {
        catalog,
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let catalog = &control.catalog;
    let library = SimLibrary::new(1, 1, 1);
    library.enable_changer_pr();
    let prior = DeviceClaim { node: 1, round: 10 };
    let next = DeviceClaim { node: 2, round: 20 };

    for (device, original, successor) in [
        (&drive, library.drive_as(0, 1), library.drive_as(0, 2)),
        (&serial, library.changer_as(1), library.changer_as(2)),
    ] {
        let begin = async |claim, observed: reservation::PrStatus| {
            if device == &serial {
                catalog
                    .begin_recall_changer(&serial, route, claim, &observed)
                    .await
            } else {
                catalog
                    .begin_drive_read_fence(&serial, route, device, claim, &observed)
                    .await
            }
        };
        let empty = reservation::read_handoff_status(&original).unwrap();
        let plan = begin(prior, empty.clone()).await.unwrap();
        assert!(matches!(plan, DeviceFencePlan::Initial { .. }));
        assert!(matches!(
            fence_after_intent(&control, device, &original, prior, plan, &empty).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
        if device == &serial {
            catalog
                .confirm_recall_changer(&serial, route, prior)
                .await
                .unwrap();
        } else {
            catalog
                .begin_drive_read_recovery(&serial, route, &drive, prior)
                .await
                .unwrap();
            catalog
                .confirm_idle_read_drive(&serial, route, &drive, prior, (0, 0))
                .await
                .unwrap();
        }

        // Simulate RELEASE without the subsequent unregister on the old nexus.
        let mut params = [0u8; 24];
        params[..8].copy_from_slice(&prior.reservation().0.to_be_bytes());
        let release = persistent_reserve_out(2, reservation::PR_TYPE_EXCLUSIVE_ACCESS, 24);
        original.execute_write(&release, &params, 1_000).unwrap();
        let released = reservation::read_handoff_status(&successor).unwrap();
        assert_eq!(released.keys, [prior.reservation().0]);
        assert_eq!(released.holder, None);

        let plan = begin(next, released.clone()).await.unwrap();
        assert!(matches!(plan, DeviceFencePlan::Existing(Some(saved)) if saved == prior));
        assert!(matches!(
            fence_after_intent(&control, device, &successor, next, plan, &released).unwrap(),
            reservation::FenceOutcome::Unconfirmed { .. }
        ));
        assert!(
            !successor
                .command_log()
                .contains(&opcode::PERSISTENT_RESERVE_OUT)
        );
        assert_eq!(
            reservation::read_handoff_status(&successor).unwrap(),
            released
        );
    }
}

/// Run from the device actor, between commands. Recovery of an issued
/// release only probes PR and publishes evidence; it never resends PR OUT.
pub(super) async fn poll_release(
    control: &DeviceCatalog,
    serial: &str,
    active: Option<(DeviceClaim, &dyn ScsiTransport)>,
    spool_dir: Option<&std::path::Path>,
    open: &(dyn Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync),
) -> Result<bool> {
    // Let the catalog's bounded transaction finish resolving its own grant.
    let Some((operation, work)) = control
        .catalog
        .drive_release_work(
            &control.serial,
            control.route,
            serial,
            active.map(|(claim, _)| claim),
        )
        .await
        .map_err(|error| {
            if matches!(
                error.domain(),
                crate::managed_catalog::CatalogError::ReleaseProofAttemptUnresolved(_)
            ) {
                release_round_uncertain(serial, error.to_string())
            } else {
                catalog(error)
            }
        })?
    else {
        return Ok(false);
    };
    match work {
        DeviceReleaseWork::InspectInventory { drives, attempt } => {
            let (claim, device) = active.expect("必须保留原机械手执行权");
            let pr_unconfirmed = Cell::new(false);
            let checked = release_media_guard(
                control,
                serial,
                operation,
                claim,
                None,
                device,
                &pr_unconfirmed,
            );
            let result: Result<()> = async {
                let inventory = inspect_release_inventory(&checked, serial, claim, &drives)?;
                checked.verify_proof()?;
                control
                    .catalog
                    .seal_release_inventory(
                        &control.serial,
                        control.route,
                        operation,
                        claim,
                        &inventory,
                    )
                    .await
                    .map_err(catalog)
            }
            .await;
            let resolved = checked.commands_resolved() && !pr_unconfirmed.get();
            if resolved {
                control
                    .catalog
                    .finish_release_proof_attempt(
                        &control.serial,
                        control.route,
                        operation,
                        serial,
                        claim,
                        attempt,
                    )
                    .await
                    .map_err(|error| {
                        release_round_uncertain(
                            serial,
                            format!("交还库存核验记录结清未确认：{error}"),
                        )
                    })?;
            }
            if let Err(error) = result {
                record_release_proof_error(
                    control,
                    operation,
                    format!("机械手 {serial} 等待核验交还库存：{error}"),
                )
                .await;
                return Err(proof_error(serial, error, resolved));
            }
            return Ok(false);
        }
        DeviceReleaseWork::VerifyMedia {
            index: expected,
            changer,
            attempt,
        } => {
            let (claim, device) = active.expect("必须保留原驱动器执行权");
            let pr_unconfirmed = Cell::new(false);
            let checked = release_media_guard(
                control,
                serial,
                operation,
                claim,
                Some(changer),
                device,
                &pr_unconfirmed,
            );
            let proof: Result<()> = (|| {
                let Some(expected) = expected else {
                    if !super::drive::no_medium(&checked)? {
                        return Err(TapeError::NotReady("驱动器未证实为空".into()));
                    }
                    return checked.verify_proof();
                };
                let label = crate::ltfs::volume::read_label_pair(&checked)?;
                let drive = crate::tape::commands::TapeDrive::new(&checked);
                let construct = crate::ltfs::volume::CommittedIndexConstruct {
                    volume_uuid: expected.volume_uuid,
                    generation: expected.generation,
                    location: expected.location,
                    sha256: expected.sha256,
                    incremental: expected.incremental,
                };
                let mut budget = crate::ltfs::recovery::RecoveryBudget::default();
                budget.max_index_bytes = budget
                    .max_index_bytes
                    .min(usize::try_from(control.storage.index_bytes).unwrap_or(usize::MAX));
                budget.index_scratch.directory = spool_dir
                    .ok_or_else(|| TapeError::NotReady("交还核验缺少驱动器索引工作目录".into()))?
                    .to_path_buf();
                budget.index_scratch.max_bytes = control.storage.index_bytes;
                budget.index_scratch.headroom_bytes = control.storage.headroom_bytes;
                let proof = crate::ltfs::recovery::verify_dp_ip_head_with_evidence(
                    &drive, &label, construct, &budget,
                )?;
                if proof.full_dp_eod != Some(proof.dp_eod)
                    || proof.ip_generation != Some(expected.generation)
                {
                    return Err(TapeError::NotReady(
                        "交还等待与 FDB 已确认目录一致的 DP/IP Full".into(),
                    ));
                }
                checked.verify_proof()?;
                Ok(())
            })();
            let resolved = checked.commands_resolved() && !pr_unconfirmed.get();
            if resolved {
                control
                    .catalog
                    .finish_release_proof_attempt(
                        &control.serial,
                        control.route,
                        operation,
                        serial,
                        claim,
                        attempt,
                    )
                    .await
                    .map_err(|error| {
                        release_round_uncertain(
                            serial,
                            format!("交还介质核验记录结清未确认：{error}"),
                        )
                    })?;
            }
            if let Err(error) = proof {
                record_release_proof_error(
                    control,
                    operation,
                    format!("驱动器 {serial} 等待核验交还索引：{error}"),
                )
                .await;
                return Err(proof_error(serial, error, resolved));
            }
            control
                .catalog
                .confirm_release_media(
                    &control.serial,
                    control.route,
                    operation,
                    serial,
                    claim,
                    changer,
                    expected,
                )
                .await
                .map_err(catalog)?;
            return Ok(false);
        }
        DeviceReleaseWork::Release(key) => {
            let (_, device) = active.expect("只有原执行器可释放原 PR");
            if let Err(error) = reservation::clear_reload_registration(device, key)
                .and_then(|()| require_handoff_released(device))
            {
                record_release_proof_error(
                    control,
                    operation,
                    format!("设备 {serial} 等待确认预留释放：{error}"),
                )
                .await;
                return Err(release_round_uncertain(
                    serial,
                    format!("原预留释放未确认，等待受控离线核验：{error}"),
                ));
            }
        }
        DeviceReleaseWork::Observe => {
            // Use an independent discovery handle for PR IN only.
            if let Err(error) = open().and_then(|device| require_handoff_released(device.as_ref()))
            {
                record_release_proof_error(
                    control,
                    operation,
                    format!("设备 {serial} 等待核验预留释放：{error}"),
                )
                .await;
                return Err(error);
            }
        }
    }
    control
        .catalog
        .confirm_drive_release_device(&control.serial, control.route, serial, operation)
        .await
        .map_err(catalog)?;
    Ok(true)
}

fn proof_error(serial: &str, error: TapeError, resolved: bool) -> TapeError {
    if resolved {
        return error;
    }
    release_round_uncertain(serial, format!("交还核验存在结果未明的设备命令：{error}"))
}

fn release_round_uncertain(serial: &str, detail: String) -> TapeError {
    TapeError::OwnershipLost {
        device: serial.to_owned(),
        detail,
    }
}

async fn record_release_proof_error(
    control: &DeviceCatalog,
    operation: uuid::Uuid,
    detail: String,
) {
    let detail: String = detail.chars().take(512).collect();
    if let Err(error) = control
        .catalog
        .record_release_blocker(&control.serial, control.route, operation, &detail)
        .await
    {
        log::debug!("未能保存原交还核验阻塞项：{error}");
    }
}

fn release_media_guard<'a>(
    control: &'a DeviceCatalog,
    serial: &'a str,
    operation: uuid::Uuid,
    claim: DeviceClaim,
    inventory_claim: Option<DeviceClaim>,
    device: &'a dyn ScsiTransport,
    pr_unconfirmed: &'a Cell<bool>,
) -> super::executor::operation_guard::Guard<'a, impl Fn() -> Result<()> + 'a> {
    super::executor::operation_guard::Guard::new_bracketed_read(device, move || {
        futures_executor::block_on(control.catalog.require_release_media_authority(
            &control.serial,
            control.route,
            operation,
            serial,
            claim,
            inventory_claim,
        ))
        .map_err(catalog)?;
        let result = reservation::verify_holder_without_ua_retry(device, claim.reservation());
        if result.is_err() {
            pr_unconfirmed.set(true);
        }
        result
    })
}

fn inspect_release_inventory(
    device: &dyn ScsiTransport,
    serial: &str,
    claim: DeviceClaim,
    drives: &[String],
) -> Result<std::collections::BTreeMap<String, Option<String>>> {
    use crate::changer::element::ElementType;
    let snapshot = super::executor::management::capture_changer(
        device,
        serial,
        drives,
        claim.node,
        claim.round,
    )?;
    snapshot.robot()?;
    if snapshot.observation["slot_layout"].is_null()
        || snapshot
            .rows
            .iter()
            .filter(|row| row.element_type == ElementType::Transport)
            .count()
            != usize::from(snapshot.map.transport_count)
    {
        return Err(TapeError::NotReady("交还要求完整的机械手库存观测".into()));
    }
    let mut observed = std::collections::BTreeMap::new();
    let mut barcodes = std::collections::BTreeSet::new();
    for row in snapshot
        .rows
        .iter()
        .filter(|row| row.element_type == ElementType::DataTransfer)
    {
        let id = row
            .drive_serial()
            .ok_or_else(|| TapeError::NotReady("交还库存缺少驱动器身份".into()))?;
        let barcode = if row.full {
            Some(
                row.volume_tag
                    .clone()
                    .filter(|tag| !tag.is_empty())
                    .ok_or_else(|| TapeError::NotReady("交还库存缺少已装载磁带条码".into()))?,
            )
        } else {
            None
        };
        if row.exception
            || row.disabled
            || barcode
                .as_ref()
                .is_some_and(|tag| !barcodes.insert(tag.clone()))
            || observed.insert(id.to_owned(), barcode).is_some()
        {
            return Err(TapeError::NotReady("交还库存存在异常或重复驱动器".into()));
        }
    }
    Ok(observed)
}

/// Acquire only this device and only from an empty PR domain. A durable issue
/// can be observed with its original key after a lost reply.
#[cfg(test)]
pub(super) async fn fence_acquire(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
) -> Result<Option<uuid::Uuid>> {
    Ok(acquire_with_nexus(control, serial, device, claim)
        .await?
        .map(|(operation, _)| operation))
}
pub(super) async fn acquire_with_nexus(
    control: &DeviceCatalog,
    serial: &str,
    device: &dyn ScsiTransport,
    claim: DeviceClaim,
) -> Result<Option<(uuid::Uuid, Option<FcPrNexus>)>> {
    use crate::managed_catalog::DeviceAcquireWork;
    let catalog = &control.catalog;
    let Some((work, ticket)) = catalog
        .device_acquire_work(&control.serial, control.route, serial)
        .await
        .map_err(self::catalog)?
    else {
        return Ok(None);
    };
    let path = FcPrNexus::try_read(device)?;
    let incomplete = path.is_none() && device.has_fc_path();
    if incomplete && matches!(work, DeviceAcquireWork::Waiting(_)) {
        return Err(TapeError::NotReady("加载缺少完整 FC 发令路径".into()));
    }
    let mut registrations = Vec::new();
    if let DeviceAcquireWork::Issued(operation, original) = &work {
        let saved = catalog
            .predecessor_nexus(&control.serial, control.route, serial, *original)
            .await
            .map_err(self::catalog)?;
        let mut verify = || {
            if incomplete
                || saved.is_some() != path.is_some()
                || *original == claim && saved != path
            {
                return Err(TapeError::NotReady("无法核验原加载发令路径".into()));
            }
            if let Some(nexus) = saved {
                registrations.push((original.reservation().0, Some(nexus), true));
                verify_fc_registrations(device, claim, path, &registrations, false, true)?;
            }
            Ok(())
        };
        if let Err(error) = verify() {
            catalog
                .block_device_acquire(
                    &control.serial,
                    control.route,
                    serial,
                    *operation,
                    Some(*original),
                    &error.to_string(),
                )
                .await
                .map_err(self::catalog)?;
            return Err(error);
        }
    }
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
    if fresh {
        let issued = catalog
            .issue_device_acquire(
                &control.serial,
                control.route,
                serial,
                operation,
                claim,
                prior,
                path,
                &ticket,
            )
            .await
            .map_err(self::catalog);
        match issued {
            Ok(true) => {}
            Ok(false) => return Err(TapeError::NotReady("设备加载原发令已变化".into())),
            Err(error) => {
                catalog
                    .cancel_unissued_acquire(
                        &control.serial,
                        control.route,
                        serial,
                        operation,
                        &ticket,
                    )
                    .await
                    .map_err(self::catalog)?;
                return Err(error);
            }
        }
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
    let preflight = |cdb: &[u8]| {
        if path.is_none() && device.has_fc_path() {
            return Err(TapeError::NotReady("加载期间 FC 路径已变化".into()));
        }
        if let Some(nexus) = path
            && cdb.first() == Some(&crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT)
        {
            verify_fc_registrations(
                device,
                claim,
                path,
                &registrations,
                cdb[1] & 0x1f != reservation::SA_OUT_REGISTER,
                true,
            )?;
            require()?;
            if !nexus.is_bound_to(device)? {
                return Err(TapeError::NotReady("加载期间 FC 路径已变化".into()));
            }
        }
        Ok(())
    };
    let writes = std::sync::atomic::AtomicBool::new(false);
    let checked = super::executor::operation_guard::Guard::new(device, require)
        .with_preflight(&preflight)
        .track_dispatch(&writes);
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
    if fresh && !writes.load(std::sync::atomic::Ordering::Relaxed) {
        let cleanup = catalog
            .cancel_unissued_acquire(&control.serial, control.route, serial, operation, &ticket)
            .await
            .map_err(self::catalog);
        return settle(
            Err(attempt
                .err()
                .unwrap_or_else(|| TapeError::NotReady("加载未发令".into()))),
            cleanup,
        );
    }
    // A later positive observation cannot revive an explicitly lost round.
    // Keep Issued for the successor to reconcile, without another CDB.
    let attempt_error = match attempt {
        Err(error) if reservation::ownership_lost(&error) => return Err(error),
        other => other.err(),
    };
    // The result of a completed PR command can be observed even if its
    // original authority guard latched the missing reply.
    require()?;
    let verified = reservation::read_handoff_status(device).and_then(|status| {
        if own_key(&status, key) {
            if let Some(nexus) = path
                && !reservation::complete_fc_registration_evidence(device, status)?
                    .confirms(key.0, Some(nexus))
            {
                return Err(TapeError::NotReady("加载注册与原发令路径不一致".into()));
            }
            Ok(())
        } else {
            Err(TapeError::NotReady(
                "原设备加载未取得可核验的独占预留".into(),
            ))
        }
    });
    if let Err(error) = verified {
        if reservation::ownership_lost(&error) {
            return Err(error);
        }
        let reason = attempt_error.unwrap_or(error);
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
    if let Some(nexus) = path
        && !nexus.is_bound_to(device)?
    {
        return Err(TapeError::NotReady("加载回读后 FC 路径已变化".into()));
    }
    Ok(Some((operation, path)))
}

#[cfg(test)]
pub(super) mod permit_fixture {
    use super::*;
    use crate::daemon::permission::Permission;
    use crate::scsi::{cdb::opcode, device::ScsiResult};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    pub(crate) struct CutPermit<T> {
        pub(crate) io: T,
        pub(crate) permit: Arc<Permission>,
        pub(crate) round: u64,
        pub(crate) before_dispatch: bool,
        pub(crate) close_after_dispatch: bool,
        pub(crate) after_unit_attention: bool,
        pub(crate) writes: Arc<AtomicUsize>,
    }

    impl<T: ScsiTransport> ScsiTransport for CutPermit<T> {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.io.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            self.io.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.io.identity()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.io.execute_no_data(cdb, timeout)
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            self.io.execute_read(cdb, data, timeout)
        }

        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            let result = self.io.execute_write(cdb, data, timeout);
            assert!(!self.before_dispatch);
            assert_eq!(cdb[0], opcode::PERSISTENT_RESERVE_OUT);
            self.writes.fetch_add(1, Ordering::Relaxed);
            if self.close_after_dispatch {
                self.permit.close(self.round);
            }
            result
        }

        fn execute_write_with_dispatch(
            &self,
            cdb: &[u8],
            data: &[u8],
            timeout: u32,
        ) -> ScsiWriteDispatch {
            assert!(self.before_dispatch);
            if !self.after_unit_attention || self.writes.load(Ordering::Relaxed) != 0 {
                self.permit.close(self.round);
            }
            self.io.execute_write_with_dispatch(cdb, data, timeout)
        }
    }
}
#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_register_distinguishes_pre_dispatch_and_post_dispatch_permission_loss() {
    use crate::daemon::permission::{GuardedTransport, Permission, Phase};
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::{cdb::opcode, onboarding_test_fixture::SimLibrary};
    use permit_fixture::CutPermit;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for (denied_before_dispatch, ordinary_takeover, after_unit_attention) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (true, true, true),
    ] {
        let ns = Uuid::new_v4();
        let serial = format!("PR-PERMIT-{ns}");
        let drive = format!("DRV-{ns}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let control = DeviceCatalog {
            catalog: catalog.clone(),
            serial,
            route,
            storage: Default::default(),
        };
        let lib = SimLibrary::new(1, 1, 1);
        let claim = DeviceClaim { node: 1, round: 10 };
        let successor = DeviceClaim {
            node: if ordinary_takeover { 1 } else { 2 },
            round: 20,
        };
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(
            claim.round,
            Phase::Fencing,
            Instant::now() + Duration::from_secs(15)
        ));
        let examiner = lib.drive_as(0, 2);
        if ordinary_takeover {
            let prior = DeviceClaim { node: 2, round: 5 };
            let before = reservation::read_handoff_status(&examiner).unwrap();
            let plan = catalog
                .begin_drive_read_fence(&control.serial, route, &drive, prior, &before)
                .await
                .unwrap();
            assert!(matches!(
                fence_after_intent(&control, &drive, &examiner, prior, plan, &before).unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            catalog
                .begin_drive_read_recovery(&control.serial, route, &drive, prior)
                .await
                .unwrap();
            catalog
                .confirm_idle_read_drive(&control.serial, route, &drive, prior, (0, 0))
                .await
                .unwrap();
        }
        let before = reservation::read_handoff_status(&examiner).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&control.serial, route, &drive, claim, &before)
            .await
            .unwrap();
        let writes = Arc::new(AtomicUsize::new(0));
        let simulated_drive = lib.drive_as(0, 1);
        if after_unit_attention {
            use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
            simulated_drive.inject(Fault {
                opcode: opcode::PERSISTENT_RESERVE_OUT,
                action: FaultAction::CheckCondition {
                    sense_key: 0x06,
                    asc: 0x29,
                    ascq: 0x00,
                },
                after: 0,
                remaining: 1,
            });
        }
        let guarded = GuardedTransport::new(
            Box::new(CutPermit {
                io: simulated_drive,
                permit: permit.clone(),
                round: claim.round,
                before_dispatch: false,
                close_after_dispatch: !denied_before_dispatch,
                after_unit_attention,
                writes: writes.clone(),
            }),
            permit.clone(),
            claim.round,
        );
        let transport: Box<dyn ScsiTransport> = if denied_before_dispatch {
            Box::new(CutPermit {
                io: guarded,
                permit,
                round: claim.round,
                before_dispatch: true,
                close_after_dispatch: false,
                after_unit_attention,
                writes: writes.clone(),
            })
        } else {
            Box::new(guarded)
        };
        assert!(matches!(
            fence_after_intent(&control, &drive, transport.as_ref(), claim, plan, &before),
            Err(TapeError::OwnershipLost { .. })
        ));
        assert_eq!(
            writes.load(Ordering::Relaxed),
            usize::from(!denied_before_dispatch || after_unit_attention)
        );
        let observed = reservation::read_handoff_status(&examiner).unwrap();
        let scope = reconcile_onboarding_pr(&control, &drive, &examiner, successor)
            .await
            .unwrap();
        let resumed = catalog
            .begin_drive_read_fence_on_target(
                &control.serial,
                route,
                &drive,
                successor,
                &observed,
                scope,
            )
            .await;
        if denied_before_dispatch {
            assert_eq!(observed, before);
            let next = lib.drive_as(0, u32::from(successor.node));
            assert!(matches!(
                fence_after_intent(
                    &control,
                    &drive,
                    &next,
                    successor,
                    resumed.unwrap(),
                    &observed
                )
                .unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
        } else {
            assert_eq!(observed.keys, [claim.reservation().0]);
            assert!(
                catalog
                    .begin_drive_read_recovery(&control.serial, route, &drive, claim)
                    .await
                    .is_err(),
                "旧轮次不能接续"
            );
            assert!(matches!(
                fence_after_intent(
                    &control,
                    &drive,
                    &examiner,
                    successor,
                    resumed.unwrap(),
                    &observed
                )
                .unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            let settled = reservation::read_handoff_status(&examiner).unwrap();
            assert_eq!(settled.keys, [successor.reservation().0]);
        }
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn ordinary_fence_failure_before_register_allows_either_visible_node_to_resume() {
    use crate::managed_catalog::{CatalogError, ManagedCatalog};
    use crate::scsi::{
        cdb::{opcode, persistent_reserve_out},
        onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
    };
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for (next_node, fault_op, additional_key) in [
        (1, opcode::PERSISTENT_RESERVE_IN, false),
        (2, opcode::PERSISTENT_RESERVE_IN, false),
        (1, opcode::PERSISTENT_RESERVE_OUT, false),
        (2, opcode::PERSISTENT_RESERVE_OUT, false),
        (2, opcode::PERSISTENT_RESERVE_IN, true),
    ] {
        let ns = Uuid::new_v4();
        let serial = format!("PR-BEFORE-{ns}");
        let drive = format!("DRV-{ns}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let control = DeviceCatalog {
            catalog: catalog.clone(),
            serial,
            route,
            storage: Default::default(),
        };
        let lib = SimLibrary::new(1, 1, 1);
        let old_device = lib.drive_as(0, 1);
        let next_device = lib.drive_as(0, 2);
        let old = DeviceClaim { node: 1, round: 10 };
        let b = DeviceClaim { node: 2, round: 20 };
        let successor = DeviceClaim {
            node: next_node,
            round: 30,
        };
        let before = reservation::read_handoff_status(&old_device).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&control.serial, route, &drive, old, &before)
            .await
            .unwrap();
        assert!(matches!(
            fence_after_intent(&control, &drive, &old_device, old, plan, &before).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
        catalog
            .begin_drive_read_recovery(&control.serial, route, &drive, old)
            .await
            .unwrap();
        catalog
            .confirm_idle_read_drive(&control.serial, route, &drive, old, (0, 0))
            .await
            .unwrap();
        catalog
            .record_quiesced_device(&control.serial, route, &drive, old)
            .await
            .unwrap();

        let before = reservation::read_handoff_status(&next_device).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&control.serial, route, &drive, b, &before)
            .await
            .unwrap();
        next_device.inject(Fault {
            opcode: fault_op,
            action: FaultAction::HostError(3),
            after: 0,
            remaining: 1,
        });
        assert!(matches!(
            fence_after_intent(&control, &drive, &next_device, b, plan, &before),
            Err(TapeError::ScsiHost(3))
        ));
        assert_eq!(
            next_device
                .command_log()
                .contains(&opcode::PERSISTENT_RESERVE_OUT),
            fault_op == opcode::PERSISTENT_RESERVE_OUT
        );
        assert_eq!(
            reservation::read_handoff_status(&next_device).unwrap(),
            before
        );
        if additional_key {
            let mut params = [0u8; 24];
            params[8..16].copy_from_slice(&42u64.to_be_bytes());
            next_device
                .execute_write(&persistent_reserve_out(0, 0, 24), &params, 1_000)
                .unwrap();
        }
        let resumed_device = lib.drive_as(0, u32::from(next_node));
        let observed = reservation::read_handoff_status(&resumed_device).unwrap();
        let resumed = catalog
            .begin_drive_read_fence(&control.serial, route, &drive, successor, &observed)
            .await;
        if fault_op == opcode::PERSISTENT_RESERVE_OUT || additional_key {
            assert!(matches!(
                resumed.err().unwrap().domain(),
                CatalogError::OwnerFenced
            ));
            assert!(
                !resumed_device
                    .command_log()
                    .contains(&opcode::PERSISTENT_RESERVE_OUT)
            );
        } else {
            let plan = resumed.unwrap();
            assert!(matches!(plan, DeviceFencePlan::Existing(Some(saved)) if saved == old));
            assert!(matches!(
                fence_after_intent(
                    &control,
                    &drive,
                    &resumed_device,
                    successor,
                    plan,
                    &observed
                )
                .unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
        }
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn rejected_register_and_lost_rekey_receipt_allow_takeover_recovery() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::onboarding_test_fixture::SimLibrary;
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for (lost_rekey_receipt, rekey_delayed, next_node) in [
        (false, false, 2),
        (true, false, 1),
        (true, true, 1),
        (true, true, 2),
    ] {
        let ns = Uuid::new_v4();
        let serial = format!("TAKEOVER-{ns}");
        let drive = format!("DRV-{ns}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let control = DeviceCatalog {
            serial,
            route,
            catalog: catalog.clone(),
            storage: Default::default(),
        };
        let lib = SimLibrary::new(1, 1, 1);
        let first = DeviceClaim { node: 1, round: 1 };
        let rekey = DeviceClaim { node: 1, round: 2 };
        let cross = DeviceClaim { node: 2, round: 3 };
        let a_nexus = lib.drive_as(0, 7);
        let b_nexus = lib.drive_as(0, 8);
        let begin = async |claim, observed: &reservation::PrStatus| {
            catalog
                .begin_drive_read_fence(&control.serial, route, &drive, claim, observed)
                .await
                .unwrap()
        };
        let before = reservation::read_handoff_status(&a_nexus).unwrap();
        let plan = begin(first, &before).await;
        assert!(matches!(
            fence_after_intent(&control, &drive, &a_nexus, first, plan, &before).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
        catalog
            .begin_drive_read_recovery(&control.serial, route, &drive, first)
            .await
            .unwrap();
        catalog
            .confirm_idle_read_drive(&control.serial, route, &drive, first, (0, 0))
            .await
            .unwrap();
        catalog
            .record_quiesced_device(&control.serial, route, &drive, first)
            .await
            .unwrap();

        if lost_rekey_receipt {
            let before = reservation::read_handoff_status(&a_nexus).unwrap();
            let plan = begin(rekey, &before).await;
            if rekey_delayed {
                assert!(matches!(plan, DeviceFencePlan::Existing(Some(saved)) if saved == first));
                catalog
                    .update_quiesced_rekey_target(
                        &control.serial,
                        route,
                        &drive,
                        first,
                        rekey,
                        Uuid::new_v4(),
                        true,
                        FcPrNexus::read(&a_nexus),
                    )
                    .await
                    .unwrap();
            } else {
                assert!(matches!(
                    fence_after_intent(&control, &drive, &a_nexus, rekey, plan, &before).unwrap(),
                    reservation::FenceOutcome::Fenced { .. }
                ));
            }
        }
        let cross_prior = if lost_rekey_receipt && !rekey_delayed {
            rekey
        } else {
            first
        };
        let before = reservation::read_handoff_status(&b_nexus).unwrap();
        let plan = begin(cross, &before).await;
        assert!(matches!(plan, DeviceFencePlan::Existing(Some(saved)) if saved == cross_prior));
        if !lost_rekey_receipt {
            // B uses A's I_T nexus. The conditional REGISTER must be rejected.
            assert!(matches!(
                fence_after_intent(&control, &drive, &a_nexus, cross, plan, &before),
                Err(TapeError::ReservationConflict { .. })
            ));
        }
        assert_eq!(reservation::read_handoff_status(&b_nexus).unwrap(), before);

        if rekey_delayed {
            // Complete the already journaled REGISTER after B admits its
            // intent and stops before issuing any device command.
            let cdb = crate::scsi::cdb::persistent_reserve_out(0, 0, 24);
            let mut params = [0; 24];
            params[..8].copy_from_slice(&first.reservation().0.to_be_bytes());
            params[8..16].copy_from_slice(&rekey.reservation().0.to_be_bytes());
            a_nexus.execute_write(&cdb, &params, 1_000).unwrap();
        }
        let prior = if lost_rekey_receipt { rekey } else { first };
        let before = reservation::read_handoff_status(&b_nexus).unwrap();
        let next = DeviceClaim {
            round: 4,
            node: next_node,
        };
        let nexus = if next_node == 1 { &a_nexus } else { &b_nexus };
        let plan = begin(next, &before).await;
        assert!(matches!(plan, DeviceFencePlan::Existing(Some(saved)) if saved == prior));
        let reservation::FenceOutcome::Fenced { after, .. } =
            fence_after_intent(&control, &drive, nexus, next, plan, &before).unwrap()
        else {
            panic!("验证原尝试后应能继续隔离");
        };
        assert_eq!(after.keys, [next.reservation().0]);
        assert_eq!(
            after.holder,
            Some((next.reservation().0, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
        );
        catalog
            .begin_drive_read_recovery(&control.serial, route, &drive, next)
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_fence_does_not_reserve_after_inconsistent_pr_readback() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::{cdb::opcode, device::ScsiResult, onboarding_test_fixture::SimLibrary};
    use std::sync::Arc;
    use uuid::Uuid;

    struct BadRegistrationRead<T> {
        io: T,
        truncate: bool,
        short_out: bool,
        register_seen: Cell<bool>,
    }

    impl<T: ScsiTransport> ScsiTransport for BadRegistrationRead<T> {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.io.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            self.io.pr_target_port()
        }

        fn identity(&self) -> &str {
            self.io.identity()
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.io.execute_no_data(cdb, timeout)
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            let mut result = self.io.execute_read(cdb, data, timeout)?;
            if !self.short_out
                && self.register_seen.get()
                && cdb[0] == opcode::PERSISTENT_RESERVE_IN
            {
                if self.truncate && cdb[1] & 0x1f == 0 {
                    // Report a second key but transfer only the real first key.
                    data[4..8].copy_from_slice(&16u32.to_be_bytes());
                    result.transferred = 16;
                } else if !self.truncate && cdb[1] & 0x1f == 1 {
                    let generation = u32::from_be_bytes(data[..4].try_into().unwrap());
                    data[..4].copy_from_slice(&generation.wrapping_add(1).to_be_bytes());
                }
            }
            Ok(result)
        }

        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], opcode::PERSISTENT_RESERVE_OUT);
            assert_eq!(cdb[1] & 0x1f, 0, "只允许发送条件 REGISTER");
            assert!(!self.register_seen.replace(true));
            let mut reply = self.io.execute_write(cdb, data, timeout)?;
            if self.short_out {
                reply.transferred = data.len() - 1;
            }
            Ok(reply)
        }
    }

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for (truncate, short_out) in [(false, false), (true, false), (false, true)] {
        let namespace = Uuid::new_v4();
        let serial = format!("PR-READBACK-{namespace}");
        let drive = format!("DRV-{namespace}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, namespace, &[&drive])
            .await
            .unwrap();
        let control = DeviceCatalog {
            catalog: catalog.clone(),
            serial,
            route,
            storage: Default::default(),
        };
        let lib = SimLibrary::new(1, 1, 1);
        let examine = lib.drive_as(0, 2);
        let device = BadRegistrationRead {
            io: lib.drive_as(0, 1),
            truncate,
            short_out,
            register_seen: Cell::new(false),
        };
        let claim = DeviceClaim { node: 1, round: 10 };
        let empty = reservation::read_handoff_status(&examine).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&control.serial, route, &drive, claim, &empty)
            .await
            .unwrap();
        let failure = fence_after_intent(&control, &drive, &device, claim, plan, &empty);
        if truncate || short_out {
            assert!(matches!(failure, Err(TapeError::InvalidResponse { .. })));
        } else {
            assert!(matches!(failure, Err(TapeError::NotReady(_))));
        }
        let saved = reservation::read_handoff_status(&examine).unwrap();
        assert_eq!(saved.keys, [claim.reservation().0]);
        assert_eq!(saved.holder, None);

        if short_out {
            assert_eq!(
                catalog
                    .initial_pr_journal_state(&control.serial, route, &drive)
                    .await
                    .unwrap(),
                Some(true)
            );
            continue;
        }
        let next = DeviceClaim { node: 2, round: 20 };
        let retry = catalog
            .begin_drive_read_fence_on_target(
                &control.serial,
                route,
                &drive,
                next,
                &saved,
                FcPrNexus::read(&examine),
            )
            .await
            .unwrap();
        assert!(matches!(
            fence_after_intent(&control, &drive, &examine, next, retry, &saved).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn unit_attention_exhaustion_and_unissued_quiesced_fences_can_resume() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::{
        cdb::opcode,
        onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
    };
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for (served, same_node) in [(false, false), (true, false), (true, true)] {
        let ns = Uuid::new_v4();
        let serial = format!("REG-RETRY-{ns}");
        let drive = format!("DRV-{ns}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, ns, &[&drive])
            .await
            .unwrap();
        let control = DeviceCatalog {
            serial,
            route,
            catalog: catalog.clone(),
            storage: Default::default(),
        };
        let lib = SimLibrary::new(1, 1, 1);
        if served {
            let claim = DeviceClaim { node: 1, round: 1 };
            let device = lib.drive_as(0, 1);
            let before = reservation::read_handoff_status(&device).unwrap();
            let plan = catalog
                .begin_drive_read_fence(&control.serial, route, &drive, claim, &before)
                .await
                .unwrap();
            assert!(matches!(
                fence_after_intent(&control, &drive, &device, claim, plan, &before).unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            catalog
                .begin_drive_read_recovery(&control.serial, route, &drive, claim)
                .await
                .unwrap();
            catalog
                .confirm_idle_read_drive(&control.serial, route, &drive, claim, (0, 0))
                .await
                .unwrap();
            catalog
                .record_quiesced_device(&control.serial, route, &drive, claim)
                .await
                .unwrap();
        }
        let node = if same_node { 1 } else { 2 };
        let rounds = if same_node { 64 } else { 1 };
        for round in 2..2 + rounds {
            let claim = DeviceClaim { node, round };
            let device = lib.drive_as(0, u32::from(node));
            let before = reservation::read_handoff_status(&device).unwrap();
            let plan = catalog
                .begin_drive_read_fence(&control.serial, route, &drive, claim, &before)
                .await
                .unwrap();
            let (fault_op, action, remaining, writes) = if same_node {
                (
                    opcode::PERSISTENT_RESERVE_IN,
                    FaultAction::HostError(3),
                    1,
                    0,
                )
            } else {
                (
                    opcode::PERSISTENT_RESERVE_OUT,
                    FaultAction::CheckCondition {
                        sense_key: 6,
                        asc: 0x29,
                        ascq: 0,
                    },
                    9,
                    9,
                )
            };
            device.inject(Fault {
                opcode: fault_op,
                action,
                after: 0,
                remaining,
            });
            let error =
                fence_after_intent(&control, &drive, &device, claim, plan, &before).unwrap_err();
            assert!(if same_node {
                matches!(error, TapeError::ScsiHost(3))
            } else {
                matches!(error, TapeError::ScsiCommand { sense_key: 6, .. })
            });
            assert_eq!(
                device
                    .command_log()
                    .iter()
                    .filter(|&&op| op == opcode::PERSISTENT_RESERVE_OUT)
                    .count(),
                writes
            );
            assert_eq!(reservation::read_handoff_status(&device).unwrap(), before);
        }

        let claim = DeviceClaim {
            node,
            round: 2 + rounds,
        };
        let device = lib.drive_as(0, u32::from(node));
        let before = reservation::read_handoff_status(&device).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&control.serial, route, &drive, claim, &before)
            .await
            .unwrap();
        assert!(matches!(
            fence_after_intent(&control, &drive, &device, claim, plan, &before).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
    }
}

#[cfg(test)]
mod actor_regressions;

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_pr_mutations_without_ack_require_affirmative_readback_before_successor() {
    use crate::managed_catalog::{CatalogError, ManagedCatalog};
    use crate::scsi::{cdb::opcode, device::ScsiResult, onboarding_test_fixture::SimLibrary};
    use std::sync::Arc;

    struct LoseMutation<T> {
        device: T,
        applied: bool,
        action: u8,
    }

    impl<T: ScsiTransport> ScsiTransport for LoseMutation<T> {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.device.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            self.device.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.device.identity()
        }
        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.device.execute_no_data(cdb, timeout)
        }
        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            self.device.execute_read(cdb, data, timeout)
        }
        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            if cdb[0] == opcode::PERSISTENT_RESERVE_OUT && cdb[1] & 0x1f == self.action {
                if self.applied {
                    self.device.execute_write(cdb, data, timeout)?;
                }
                return Err(TapeError::ScsiHost(3));
            }
            self.device.execute_write(cdb, data, timeout)
        }
    }

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for action in [
        reservation::SA_OUT_RESERVE,
        reservation::SA_OUT_PREEMPT_ABORT,
    ] {
        for applied in [false, true] {
            let ns = uuid::Uuid::new_v4();
            let serial = format!("LOST-RESERVE-{ns}");
            let drive = format!("DRV-{ns}");
            let outcome = catalog
                .admit_library_onboard(crate::managed_catalog::LibraryOnboardInput {
                    changer_serial: serial.clone(),
                    namespace: ns,
                    name: None,
                    changer_target_port: None,
                    auto_resume: None,
                    requested_changer_target_port: None,
                    drive_serials: vec![drive.clone()],
                })
                .await
                .unwrap();
            let crate::managed_catalog::LibraryOnboardOutcome::Admitted { route, .. } = outcome
            else {
                panic!("初始纳管应成功登记");
            };
            let control = DeviceCatalog {
                catalog: catalog.clone(),
                serial,
                route,
                storage: Default::default(),
            };
            let simulator = SimLibrary::new(1, 1, 1);
            let original = DeviceClaim { node: 1, round: 10 };
            let successor = DeviceClaim { node: 2, round: 20 };
            if action == reservation::SA_OUT_PREEMPT_ABORT {
                let prior = DeviceClaim { node: 3, round: 5 };
                let prior_io = simulator.drive_as(0, 3);
                let empty = reservation::read_handoff_status(&prior_io).unwrap();
                catalog
                    .begin_drive_read_fence(&control.serial, route, &drive, prior, &empty)
                    .await
                    .unwrap();
                let issue = uuid::Uuid::new_v4();
                catalog
                    .update_initial_registration(
                        &control.serial,
                        route,
                        &drive,
                        prior,
                        issue,
                        InitialRegistrationUpdate::IssueFrom(FcPrNexus::read(&prior_io).unwrap()),
                    )
                    .await
                    .unwrap();
                let mut param = [0u8; 24];
                param[8..16].copy_from_slice(&prior.reservation().0.to_be_bytes());
                prior_io
                    .execute_write(
                        &crate::scsi::cdb::persistent_reserve_out(
                            reservation::SA_OUT_REGISTER,
                            0,
                            24,
                        ),
                        &param,
                        1_000,
                    )
                    .unwrap();
                catalog
                    .update_initial_registration(
                        &control.serial,
                        route,
                        &drive,
                        prior,
                        issue,
                        InitialRegistrationUpdate::Confirm,
                    )
                    .await
                    .unwrap();
            }
            let io = LoseMutation {
                device: simulator.drive_as(0, 1),
                applied,
                action,
            };
            let examiner = simulator.drive_as(0, 2);
            let empty = reservation::read_handoff_status(&io).unwrap();
            let plan = catalog
                .begin_drive_read_fence_on_target(
                    &control.serial,
                    route,
                    &drive,
                    original,
                    &empty,
                    FcPrNexus::read(&io),
                )
                .await
                .unwrap();
            assert!(matches!(
                fence_after_intent(&control, &drive, &io, original, plan, &empty),
                Err(TapeError::ScsiHost(3))
            ));

            let observed = reservation::read_handoff_status(&examiner).unwrap();
            assert!(observed.keys.contains(&original.reservation().0));
            let scope = reconcile_onboarding_pr(&control, &drive, &examiner, successor)
                .await
                .unwrap();
            let plan = catalog
                .begin_drive_read_fence_on_target(
                    &control.serial,
                    route,
                    &drive,
                    successor,
                    &observed,
                    scope,
                )
                .await;
            if !applied {
                assert!(matches!(
                    plan.err().unwrap().domain(),
                    CatalogError::OnboardFenceUnconfirmed
                ));
                assert!(
                    catalog
                        .begin_drive_read_recovery(&control.serial, route, &drive, original)
                        .await
                        .is_err()
                );
                assert_eq!(
                    reservation::read_handoff_status(&examiner).unwrap(),
                    observed
                );
                continue;
            }
            let plan = plan.unwrap();
            assert!(
                catalog
                    .mark_device_onboard_blocked(
                        &control.serial,
                        route,
                        &drive,
                        original,
                        "late failure from original claim",
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(matches!(
                fence_after_intent(&control, &drive, &examiner, successor, plan, &observed)
                    .unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            assert!(
                catalog
                    .begin_drive_read_recovery(&control.serial, route, &drive, original)
                    .await
                    .is_err()
            );
            assert_eq!(
                reservation::read_handoff_status(&examiner).unwrap().keys,
                [successor.reservation().0]
            );
            assert!(
                catalog
                    .mark_device_onboard_blocked(
                        &control.serial,
                        route,
                        &drive,
                        successor,
                        "failure from the current claim",
                    )
                    .await
                    .unwrap()
                    .is_some()
            );
        }
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn colliding_registration_on_another_initiator_does_not_settle_original_dispatch() {
    check_colliding_registration(false, false).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn colliding_registration_on_another_target_does_not_settle_original_dispatch() {
    check_colliding_registration(true, false).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_preempt_preserves_same_key_from_another_target() {
    check_colliding_registration(true, true).await;
}

#[cfg(test)]
async fn check_colliding_registration(same_initiator: bool, acknowledged: bool) {
    use crate::managed_catalog::{CatalogError, ManagedCatalog};
    use crate::scsi::onboarding_test_fixture::SimLibrary;
    use std::sync::Arc;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let ns = uuid::Uuid::new_v4();
    let serial = format!("COLLISION-{ns}");
    let drive = format!("DRV-{ns}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, ns, &[&drive])
        .await
        .unwrap();
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial,
        route,
        storage: Default::default(),
    };
    let lib = SimLibrary::new(1, 1, 1);
    let original = DeviceClaim { node: 1, round: 10 };
    let successor = DeviceClaim { node: 2, round: 20 };
    let original_io = lib.drive_as(0, 1);
    let foreign_io = lib.drive_as(0, 99);
    if same_initiator {
        lib.set_drive_pr_nexus(0, 99, original_io.pr_initiator_port().unwrap(), 2);
    }
    let examiner = lib.drive_as(0, 2);
    let empty = reservation::read_handoff_status(&original_io).unwrap();
    catalog
        .begin_drive_read_fence(&control.serial, route, &drive, original, &empty)
        .await
        .unwrap();
    let issue = uuid::Uuid::new_v4();
    catalog
        .update_initial_registration(
            &control.serial,
            route,
            &drive,
            original,
            issue,
            InitialRegistrationUpdate::IssueFrom(FcPrNexus::read(&original_io).unwrap()),
        )
        .await
        .unwrap();
    if acknowledged {
        catalog
            .update_initial_registration(
                &control.serial,
                route,
                &drive,
                original,
                issue,
                InitialRegistrationUpdate::Confirm,
            )
            .await
            .unwrap();
    }
    reservation::fence(&foreign_io, original.reservation()).unwrap();

    let scope = reconcile_onboarding_pr(&control, &drive, &examiner, successor)
        .await
        .unwrap();
    let before = reservation::read_handoff_status(&examiner).unwrap();
    let result = catalog
        .begin_drive_read_fence_on_target(&control.serial, route, &drive, successor, &before, scope)
        .await;
    let after = if acknowledged {
        let failure = fence_after_intent(
            &control,
            &drive,
            &examiner,
            successor,
            result.unwrap(),
            &before,
        );
        assert!(failure.is_err());
        let after = reservation::read_handoff_status(&examiner).unwrap();
        assert!(after.keys.contains(&original.reservation().0));
        after
    } else {
        assert!(matches!(
            result.err().unwrap().domain(),
            CatalogError::OnboardFenceUnconfirmed
        ));
        let after = reservation::read_handoff_status(&examiner).unwrap();
        assert_eq!(after, before);
        after
    };
    assert_eq!(after, before);
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn alternate_target_neither_settles_a_dispatch_nor_discards_a_known_registration() {
    use crate::managed_catalog::{CatalogError, ManagedCatalog};
    use crate::scsi::onboarding_test_fixture::SimLibrary;
    use std::sync::Arc;
    use uuid::Uuid;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = Uuid::new_v4();
    let serial = format!("NEXUS-{namespace}");
    let drive = format!("DRV-{namespace}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[&drive])
        .await
        .unwrap();
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial,
        route,
        storage: Default::default(),
    };
    let original = DeviceClaim { node: 1, round: 10 };
    let successor = DeviceClaim { node: 2, round: 20 };
    let original_library = SimLibrary::new(1, 1, 1);
    let original_io = original_library.drive_as(0, 1);
    let alternate_shared = original_library.drive_as(0, 2);
    original_library.set_drive_pr_nexus(0, 2, alternate_shared.pr_initiator_port().unwrap(), 2);
    let alternate_library = SimLibrary::new(1, 1, 1);
    let alternate_empty = alternate_library.drive_as(0, 2);
    alternate_library.set_drive_pr_nexus(0, 2, alternate_empty.pr_initiator_port().unwrap(), 2);

    let empty = reservation::read_handoff_status(&original_io).unwrap();
    catalog
        .begin_drive_read_fence(&control.serial, route, &drive, original, &empty)
        .await
        .unwrap();
    catalog
        .update_initial_registration(
            &control.serial,
            route,
            &drive,
            original,
            Uuid::new_v4(),
            InitialRegistrationUpdate::IssueFrom(FcPrNexus::read(&original_io).unwrap()),
        )
        .await
        .unwrap();
    reservation::fence(&original_io, original.reservation()).unwrap();

    // Even an alternate port that sees the right key cannot settle the original dispatch.
    let alternate = reconcile_onboarding_pr(&control, &drive, &alternate_shared, successor)
        .await
        .unwrap();
    assert!(
        catalog
            .initial_pr_needs_reconciliation(&control.serial, route, &drive)
            .await
            .unwrap()
    );
    assert!(alternate.is_some());

    let original_scope = reconcile_onboarding_pr(&control, &drive, &original_io, successor)
        .await
        .unwrap();
    assert!(
        !catalog
            .initial_pr_needs_reconciliation(&control.serial, route, &drive)
            .await
            .unwrap()
    );
    let empty = reservation::read_handoff_status(&alternate_empty).unwrap();
    let alternate = FcPrNexus::read(&alternate_empty).unwrap();
    let denied = catalog
        .begin_drive_read_fence_on_target(
            &control.serial,
            route,
            &drive,
            successor,
            &empty,
            Some(alternate),
        )
        .await;
    assert!(matches!(
        denied.err().unwrap().domain(),
        CatalogError::OnboardFenceUnconfirmed
    ));

    let before = reservation::read_handoff_status(&original_io).unwrap();
    assert_eq!(
        before.holder,
        Some((
            original.reservation().0,
            reservation::PR_TYPE_EXCLUSIVE_ACCESS
        ))
    );
    assert!(
        catalog
            .begin_drive_read_fence_on_target(
                &control.serial,
                route,
                &drive,
                successor,
                &before,
                original_scope
            )
            .await
            .is_ok()
    );
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_preempt_preserves_a_registration_without_a_verified_initiator() {
    use crate::managed_catalog::ManagedCatalog;
    use crate::scsi::onboarding_test_fixture::SimLibrary;
    use std::sync::Arc;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = uuid::Uuid::new_v4();
    let serial = format!("UNKNOWN-INITIATOR-{namespace}");
    let drive = format!("DRV-{namespace}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[&drive])
        .await
        .unwrap();
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial,
        route,
        storage: Default::default(),
    };
    let library = SimLibrary::new(1, 1, 1);
    let previous = DeviceClaim { node: 1, round: 10 };
    let successor = DeviceClaim { node: 2, round: 20 };
    let foreign = library.drive_as(0, 99);
    let device = library.drive_as(0, 2);
    let empty = reservation::read_handoff_status(&foreign).unwrap();
    catalog
        .begin_drive_read_fence(&control.serial, route, &drive, previous, &empty)
        .await
        .unwrap();
    let issue = uuid::Uuid::new_v4();
    catalog
        .update_initial_registration(
            &control.serial,
            route,
            &drive,
            previous,
            issue,
            InitialRegistrationUpdate::Issue,
        )
        .await
        .unwrap();
    catalog
        .update_initial_registration(
            &control.serial,
            route,
            &drive,
            previous,
            issue,
            InitialRegistrationUpdate::Confirm,
        )
        .await
        .unwrap();
    reservation::fence(&foreign, previous.reservation()).unwrap();
    let observed = reservation::read_handoff_status(&device).unwrap();
    assert!(matches!(
        catalog
            .begin_drive_read_fence_on_target(
                &control.serial,
                route,
                &drive,
                successor,
                &observed,
                FcPrNexus::read(&device)
            )
            .await
            .err()
            .unwrap()
            .domain(),
        crate::managed_catalog::CatalogError::OnboardFenceUnconfirmed
    ));
    let after = reservation::read_handoff_status(&foreign).unwrap();
    assert_eq!(after.holder, observed.holder);
    assert!(after.keys.contains(&previous.reservation().0));
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟驱动器"]
async fn initial_register_ua_then_retry_pause_only_rejects_known_dispatches() {
    check_initial_response(None).await;
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn initial_register_truncated_sense_keeps_dispatch_pending() {
    check_initial_response(Some(0x70)).await;
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟设备"]
async fn initial_register_deferred_ua_is_not_retried() {
    check_initial_response(Some(0x71)).await;
}

#[cfg(test)]
#[tokio::test]
#[ignore = "隔离 FDB 与模拟 FC"]
async fn initial_register_waits_for_drive_vpd() {
    check_initial_response(Some(0)).await;
}
#[cfg(test)]
#[tokio::test]
#[ignore]
async fn initial_register_waits_for_fc_target() {
    check_initial_response(Some(1)).await;
}

#[cfg(test)]
#[tokio::test]
#[ignore = "隔离 FDB 与模拟 FC"]
async fn initial_register_blocks_after_fc_metadata_loss() {
    check_initial_response(Some(2)).await;
}

#[cfg(test)]
async fn check_initial_response(response: Option<u8>) {
    use crate::managed_catalog::{
        CatalogError, LibraryOnboardInput, LibraryOnboardOutcome, ManagedCatalog,
    };
    use crate::scsi::{
        cdb::opcode,
        device::ScsiResult,
        onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
    };
    use std::sync::{Arc, atomic::Ordering};
    struct RetryGate<'a, T> {
        device: T,
        response: Option<u8>,
        pause: Option<&'a DeviceCatalog>,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl<T: ScsiTransport> ScsiTransport for RetryGate<'_, T> {
        fn opened_fc_target(&self) -> Option<u64> {
            self.device.pr_target_port().map(|p| p.wwpn)
        }
        fn pr_initiator_port(&self) -> Option<u64> {
            if self.response == Some(2) {
                return None;
            }
            self.device.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            if matches!(self.response, Some(1 | 2)) {
                return None;
            }
            let mut port = self.device.pr_target_port()?;
            if self.response == Some(0) {
                port.relative_id = None;
            }
            Some(port)
        }
        fn identity(&self) -> &str {
            self.device.identity()
        }
        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.device.execute_no_data(cdb, timeout)
        }
        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            if self.response == Some(0) && cdb[0] == opcode::INQUIRY {
                return Err(TapeError::ScsiHost(3));
            }
            self.device.execute_read(cdb, data, timeout)
        }
        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], opcode::PERSISTENT_RESERVE_OUT);
            if self.writes.fetch_add(1, Ordering::Relaxed) > 0 {
                return Err(TapeError::ScsiHost(3));
            }
            if let Some(code) = self.response {
                let mut bytes = [0u8; 18];
                bytes[0] = code;
                bytes[7] = 10;
                bytes[2] = if code == 0x71 { 6 } else { 0 };
                let sense = crate::scsi::sense::SenseInfo::from_bytes(if code == 0x71 {
                    &bytes[..]
                } else {
                    &bytes[..3]
                });
                return crate::scsi::device::finish_command(2, sense, 0, 0, self.identity());
            }
            let result = self.device.execute_write(cdb, data, timeout);
            assert!(matches!(
                result,
                Err(TapeError::ScsiCommand { sense_key: 6, .. })
            ));
            if let Some(control) = self.pause {
                futures_executor::block_on(
                    control.catalog.mark_library_onboard_blocked_by_serial(
                        &control.serial,
                        "drive_unavailable",
                    ),
                )
                .unwrap()
                .unwrap();
            }
            result
        }
    }
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    for pause in [false, true] {
        let namespace = uuid::Uuid::new_v4();
        let serial = format!("UA-{namespace}");
        let drive = format!("D-{namespace}");
        let input = LibraryOnboardInput {
            namespace,
            changer_serial: serial.clone(),
            drive_serials: vec![drive.clone()],
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            auto_resume: Some(false),
        };
        let LibraryOnboardOutcome::Admitted { route, .. } =
            catalog.admit_library_onboard(input.clone()).await.unwrap()
        else {
            panic!()
        };
        let control = DeviceCatalog {
            catalog: catalog.clone(),
            serial: serial.clone(),
            route,
            storage: Default::default(),
        };
        let sim = SimLibrary::new(1, 1, 1);
        let device = sim.drive_as(0, 1);
        if !matches!(response, Some(0 | 1 | 2)) {
            device.inject(Fault {
                opcode: opcode::PERSISTENT_RESERVE_OUT,
                action: FaultAction::CheckCondition {
                    sense_key: 6,
                    asc: 0x29,
                    ascq: 0,
                },
                after: 0,
                remaining: 1,
            });
        }
        let io = RetryGate {
            device,
            response,
            pause: pause.then_some(&control),
            writes: Default::default(),
        };
        let a = DeviceClaim { node: 1, round: 10 };
        let b = DeviceClaim { node: 2, round: 20 };
        let empty = reservation::read_handoff_status(&io).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&serial, route, &drive, a, &empty)
            .await
            .unwrap();
        let result = fence_after_intent(&control, &drive, &io, a, plan, &empty);
        if matches!(response, Some(0 | 1 | 2)) {
            assert_eq!(io.writes.load(Ordering::Relaxed), 0);
            assert!(result.is_err());
            let restored = sim.drive_as(0, 1);
            let plan = catalog
                .begin_drive_read_fence_on_target(
                    &serial,
                    route,
                    &drive,
                    b,
                    &empty,
                    FcPrNexus::read(&restored),
                )
                .await
                .unwrap();
            assert!(matches!(
                fence_after_intent(&control, &drive, &restored, b, plan, &empty).unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            break;
        }
        if response.is_some() {
            assert_eq!(io.writes.load(Ordering::Relaxed), 1);
            assert_eq!(
                catalog
                    .initial_pr_journal_state(&serial, route, &drive)
                    .await
                    .unwrap(),
                Some(true)
            );
            assert!(result.is_err());
            assert!(matches!(
                catalog
                    .begin_drive_read_fence(&serial, route, &drive, b, &empty)
                    .await,
                Err(CatalogError::OnboardFenceUnconfirmed)
            ));
            break;
        }
        assert!(result.is_err());
        assert_eq!(io.writes.load(Ordering::Relaxed), if pause { 1 } else { 2 });
        assert_eq!(
            catalog
                .initial_pr_journal_state(&serial, route, &drive)
                .await
                .unwrap(),
            Some(!pause)
        );
        if pause {
            assert!(matches!(
                catalog.admit_library_onboard(input).await.unwrap(),
                LibraryOnboardOutcome::Resumed { .. }
            ));
        }
        let next = sim.drive_as(0, 2);
        let observed = reservation::read_handoff_status(&next).unwrap();
        assert!(observed.keys.is_empty());
        let plan = catalog
            .begin_drive_read_fence(&serial, route, &drive, b, &observed)
            .await;
        if !pause {
            assert!(matches!(plan, Err(CatalogError::OnboardFenceUnconfirmed)));
            continue;
        }
        assert!(matches!(
            fence_after_intent(&control, &drive, &next, b, plan.unwrap(), &observed).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum PausePoint {
    OrdinaryUa,
    OrdinaryRegister,
    ReserveReplay,
    RegisterReplay,
}

#[cfg(test)]
async fn paused_fence_case(case: PausePoint) {
    use crate::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome, ManagedCatalog};
    use crate::scsi::{
        cdb::opcode,
        device::ScsiResult,
        onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
    };
    use uuid::Uuid;
    let _net = unsafe { foundationdb::boot() };
    let catalog = std::sync::Arc::new(
        ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap(),
    );
    let namespace = Uuid::new_v4();
    let serial = format!("PAUSE-{namespace}");
    let drive = format!("D-{namespace}");
    let d = drive.as_str();
    let LibraryOnboardOutcome::Admitted { route, .. } = catalog
        .admit_library_onboard(LibraryOnboardInput {
            namespace,
            changer_serial: serial.clone(),
            drive_serials: vec![d.into()],
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            auto_resume: Some(false),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let control = DeviceCatalog {
        catalog: catalog.clone(),
        serial: serial.clone(),
        route,
        storage: Default::default(),
    };
    let sim = SimLibrary::with_serials(serial.clone(), vec![d.into()], 1, 1);
    let a = DeviceClaim { node: 2, round: 10 };
    let old = sim.drive_as(0, 2);
    let empty = reservation::read_handoff_status(&old).unwrap();
    let plan = catalog
        .begin_drive_read_fence(&serial, route, d, a, &empty)
        .await
        .unwrap();
    let pause = || catalog.mark_library_onboard_blocked_by_serial(&serial, "paused");
    if matches!(case, PausePoint::ReserveReplay | PausePoint::RegisterReplay) {
        let issue = Uuid::new_v4();
        let nexus = FcPrNexus::read(&old).unwrap();
        catalog
            .update_initial_registration(
                &serial,
                route,
                d,
                a,
                issue,
                InitialRegistrationUpdate::IssueFrom(nexus),
            )
            .await
            .unwrap();
        if case == PausePoint::RegisterReplay {
            pause().await.unwrap();
            let transport = FenceTransport {
                io: &old,
                control: &control,
                serial: d,
                claim: a,
                issue,
                issued: Cell::new(false),
                retrying_register: Cell::new(false),
                initial_nexus: Cell::new(None),
                dispatch_nexus: Some(nexus),
                registrations: Vec::new(),
                local_registration: None,
                required_scope: None,
                mode: FenceMode::Initial,
            };
            let outcome =
                reservation::fence_initial_registrations(&transport, &[], None, a.reservation());
            assert!(transport.finish(outcome).is_err());
            assert_eq!(
                catalog
                    .initial_pr_journal_state(&serial, route, d)
                    .await
                    .unwrap(),
                Some(false)
            );
            return;
        }
        let mut params = [0; 24];
        params[8..16].copy_from_slice(&a.reservation().0.to_be_bytes());
        old.execute_write(
            &crate::scsi::cdb::persistent_reserve_out(0, 0, 24),
            &params,
            1000,
        )
        .unwrap();
        catalog
            .update_initial_registration(
                &serial,
                route,
                d,
                a,
                issue,
                InitialRegistrationUpdate::Confirm,
            )
            .await
            .unwrap();
        let observed = reservation::read_handoff_status(&old).unwrap();
        let id = Uuid::new_v4();
        let mark = || {
            catalog.update_initial_pr_mutation(
                &serial,
                route,
                d,
                a,
                id,
                Some((InitialPrMutation::Reserve, None)),
                Some(&observed),
            )
        };
        mark().await.unwrap();
        pause().await.unwrap();
        assert!(matches!(
            mark().await,
            Err(crate::managed_catalog::CatalogError::OnboardPaused)
        ));
        return;
    }
    fence_after_intent(&control, d, &old, a, plan, &empty).unwrap();
    catalog
        .begin_drive_read_recovery(&serial, route, d, a)
        .await
        .unwrap();

    catalog
        .confirm_idle_read_drive(&serial, route, d, a, (0, 0))
        .await
        .unwrap();
    let b = DeviceClaim { node: 1, round: 20 };
    let next = sim.drive_as(0, 1);
    let before = reservation::read_handoff_status(&next).unwrap();
    let plan = catalog
        .begin_drive_read_fence(&serial, route, d, b, &before)
        .await
        .unwrap();
    if case == PausePoint::OrdinaryUa {
        next.inject(Fault {
            opcode: opcode::PERSISTENT_RESERVE_OUT,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x29,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
    }
    struct Guard<'a>(
        &'a dyn ScsiTransport,
        &'a DeviceCatalog,
        std::sync::atomic::AtomicUsize,
    );
    impl ScsiTransport for Guard<'_> {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.0.pr_initiator_port()
        }
        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            self.0.pr_target_port()
        }
        fn identity(&self) -> &str {
            self.0.identity()
        }
        fn execute_no_data(&self, c: &[u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_no_data(c, t)
        }
        fn execute_read(&self, c: &[u8], buf: &mut [u8], t: u32) -> Result<ScsiResult> {
            self.0.execute_read(c, buf, t)
        }
        fn execute_write(&self, c: &[u8], buf: &[u8], t: u32) -> Result<ScsiResult> {
            let r = self.0.execute_write(c, buf, t);
            if self.2.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                futures_executor::block_on(
                    self.1
                        .catalog
                        .mark_library_onboard_blocked_by_serial(&self.1.serial, "paused"),
                )
                .unwrap();
            }
            r
        }
    }
    let io = Guard(&next, &control, Default::default());
    let outcome = fence_after_intent(&control, d, &io, b, plan, &before);
    assert_eq!(
        io.2.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "{outcome:?}"
    );
    assert!(outcome.is_err());
    assert_eq!(
        reservation::read_handoff_status(&old).unwrap().holder,
        before.holder
    );
    if case == PausePoint::OrdinaryRegister {
        let replay = catalog
            .admit_library_onboard(LibraryOnboardInput {
                namespace,
                changer_serial: serial.clone(),
                drive_serials: vec![d.into()],
                name: None,
                changer_target_port: None,
                requested_changer_target_port: None,
                auto_resume: Some(false),
            })
            .await
            .unwrap();
        assert!(matches!(replay, LibraryOnboardOutcome::Resumed { .. }));
        let observed = reservation::read_handoff_status(&old).unwrap();
        assert_eq!(observed.keys.len(), 2);
        for node in [2, 3] {
            let other = DeviceClaim { node, round: 30 };
            assert!(
                catalog
                    .begin_drive_read_fence(&serial, route, d, other, &observed)
                    .await
                    .is_err()
            );
        }
        let successor = DeviceClaim { node: 1, round: 30 };
        let mut conflict = observed.clone();
        conflict.keys.push(123);
        assert!(
            catalog
                .begin_drive_read_fence(&serial, route, d, successor, &conflict)
                .await
                .is_err()
        );
        let plan = catalog
            .begin_drive_read_fence(&serial, route, d, successor, &observed)
            .await
            .unwrap();
        assert!(fence_after_intent(&control, d, &old, successor, plan, &observed).is_err());
        let plan = catalog
            .begin_drive_read_fence(&serial, route, d, successor, &observed)
            .await
            .unwrap();
        assert!(matches!(
            fence_after_intent(&control, d, &next, successor, plan, &observed).unwrap(),
            reservation::FenceOutcome::Fenced { .. }
        ));
        let after = reservation::read_handoff_status(&old).unwrap();
        assert_eq!(after.keys, [successor.reservation().0]);
        assert_eq!(
            after.holder,
            Some((
                successor.reservation().0,
                reservation::PR_TYPE_EXCLUSIVE_ACCESS
            ))
        );
    }
}
#[tokio::test]
#[ignore = "隔离 FDB"]
async fn pause_after_ordinary_ua() {
    paused_fence_case(PausePoint::OrdinaryUa).await;
}
#[tokio::test]
#[ignore = "隔离 FDB"]
async fn pause_after_ordinary_register() {
    paused_fence_case(PausePoint::OrdinaryRegister).await;
}
#[tokio::test]
#[ignore = "隔离 FDB"]
async fn pause_before_reserve_replay() {
    paused_fence_case(PausePoint::ReserveReplay).await;
}
#[tokio::test]
#[ignore = "隔离 FDB"]
async fn pause_before_register_replay() {
    paused_fence_case(PausePoint::RegisterReplay).await;
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手"]
async fn ordinary_fc_takeover_preserves_external_same_key() {
    use crate::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome, ManagedCatalog};
    use crate::scsi::onboarding_test_fixture::SimLibrary;
    use std::sync::Arc;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
    let namespace = uuid::Uuid::new_v4();
    let serial = format!("FC-WRONG-{namespace}");
    let drive = format!("D-{namespace}");
    let LibraryOnboardOutcome::Admitted { route, .. } = catalog
        .admit_library_onboard(LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace,
            name: None,
            changer_target_port: Some("0x5000a00000000001".into()),
            requested_changer_target_port: Some("0x5000a00000000001".into()),
            auto_resume: Some(false),
            drive_serials: vec![drive.clone()],
        })
        .await
        .unwrap()
    else {
        panic!("首次纳管未受理")
    };
    let library = SimLibrary::with_serials(serial.clone(), vec![drive], 1, 1);
    library.enable_changer_pr();

    let original = library.changer_as(1);
    let a = DeviceClaim { node: 1, round: 10 };
    let control = DeviceCatalog {
        serial: serial.clone(),
        route,
        catalog: catalog.clone(),
        storage: Default::default(),
    };
    let before = reservation::read_handoff_status(&original).unwrap();
    let plan = catalog
        .begin_recall_changer_on_target(&serial, route, a, &before, FcPrNexus::read(&original))
        .await
        .unwrap();
    fence_after_intent(&control, &serial, &original, a, plan, &before).unwrap();
    catalog
        .confirm_recall_changer(&serial, route, a)
        .await
        .unwrap();
    reservation::release_and_unregister(&original, a.reservation()).unwrap();
    let foreign = library.changer_as(99);
    reservation::fence(&foreign, a.reservation()).unwrap();
    let next = library.changer_as(2);
    let observed = reservation::read_handoff_status(&next).unwrap();
    let b = DeviceClaim { node: 2, round: 20 };
    let plan = catalog
        .begin_recall_changer_on_target(&serial, route, b, &observed, FcPrNexus::read(&next))
        .await
        .unwrap();
    let outcome = fence_after_intent(&control, &serial, &next, b, plan, &observed);
    assert_eq!(reservation::read_handoff_status(&next).unwrap(), observed);
    assert!(outcome.is_err());
}

#[cfg(test)]
mod sas_tests;
