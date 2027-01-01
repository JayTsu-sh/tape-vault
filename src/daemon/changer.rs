//! The physical library's changer actor. It owns no data LUN.
use std::sync::{Arc, Mutex, atomic::Ordering, mpsc};
use std::time::{Duration, Instant};

use crate::changer::commands::MediumChanger;
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use crate::error::Result;
use crate::managed_catalog::{
    CatalogError, ChangerMoveIntent, ChangerRescanSample, DeviceClaim, DriveRecall,
    LibraryOnboardPhase, ManagementRequest, ONBOARD_CHECK_WINDOW, ONBOARD_PROOF_TIMEOUT,
    OnboardCheck, OnboardCheckStart, RecallCandidate, RecallCandidateKind, RecallPhase, RecallPlan,
};
use crate::scsi::reservation::{self, FenceOutcome};
use crate::scsi::transport::ScsiTransport;

use super::drive::{catalog, recall_density, unavailable};
use super::executor::management::changer_snapshot::Snapshot;
use super::executor::{DeviceCatalog, ExecEvent, ExecRequest};
use super::http::shared_ie_gateway::SharedIeGatewayConfig;
use super::multilib::{LibraryRuntime, scoped_sender};
use super::net::NodeInput;
use super::node::{RaftNodeStatus, SharedStatus};
use super::permission::{GuardedTransport, Permission, Phase};

mod assign;
mod device;
mod intake;
mod media_move;
mod probe;
pub(super) use probe::PortProbe;
mod reclaim;
pub(super) mod shared_ie;
mod shared_ie_door;
mod shared_ie_intake;

type OpenChanger = dyn Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync;
const INVENTORY_INTERVAL: Duration = Duration::from_secs(30);
const INVENTORY_RPC_BUDGET: Duration = Duration::from_secs(5);

fn failed_rescan(captured_at: String, mut error: String) -> ChangerRescanSample {
    error.truncate(error.floor_char_boundary(2048));
    ChangerRescanSample::Failed { captured_at, error }
}

fn is_superseded_round_error(error: &crate::error::TapeError) -> bool {
    match error {
        crate::error::TapeError::OwnershipLost { .. } => true,
        crate::error::TapeError::Catalog(msg) => {
            msg.contains("已由新的执行轮次接管") || msg.contains("OwnerFenced")
        }
        _ => false,
    }
}

/// `open` 只打开本节点经核验的目标机械手 LUN。
pub fn spawn_changer_actor(
    control: DeviceCatalog,
    drives: Vec<String>,
    node: u8,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    open: impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<LibraryRuntime> {
    spawn_changer_actor_with_shared_ie(control, drives, node, events, writable, None, open)
}

pub fn spawn_changer_actor_with_shared_ie(
    control: DeviceCatalog,
    drives: Vec<String>,
    node: u8,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    shared_ie: Option<SharedIeGatewayConfig>,
    open: impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<LibraryRuntime> {
    let (runtime, _) = spawn_changer_actor_with_placement(
        control,
        drives,
        node,
        events,
        writable,
        true,
        shared_ie,
        Vec::new(),
        move |_| open(),
    )?;
    Ok(runtime)
}

/// 同 [`spawn_changer_actor`]，额外返回执行器线程句柄，供失败回滚时先停机并 `join` 再释放设备锁。
pub fn spawn_changer_actor_with_handle(
    control: DeviceCatalog,
    drives: Vec<String>,
    node: u8,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    open: impl Fn() -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<(LibraryRuntime, std::thread::JoinHandle<()>)> {
    spawn_changer_actor_with_placement(
        control,
        drives,
        node,
        events,
        writable,
        true,
        None,
        Vec::new(),
        move |_| open(),
    )
}

pub(super) fn spawn_changer_actor_with_placement(
    control: DeviceCatalog,
    drives: Vec<String>,
    node: u8,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    local_placement: bool,
    shared_ie: Option<SharedIeGatewayConfig>,
    drive_statuses: Vec<SharedStatus>,
    open: impl Fn(&PortProbe) -> Result<Box<dyn ScsiTransport + Send>> + Send + Sync + 'static,
) -> Result<(LibraryRuntime, std::thread::JoinHandle<()>)> {
    for drive in &drives {
        super::drive::scope(&control.serial, drive)?;
    }
    let id = control.serial.clone();
    let scoped = scoped_sender(id.clone(), events)?;
    let (exec, inbox) = mpsc::channel();
    let runtime = LibraryRuntime {
        id: id.clone(),
        group: id,
        drives: 0,
        directory_file: None,
        exec,
        status: Arc::new(Mutex::new(RaftNodeStatus::default())),
    };
    let (ready, initialized) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name(format!("ltfsd-changer-{}", runtime.id))
        .spawn(move || {
            Worker {
                control,
                drives,
                node,
                events: scoped,
                writable,
                shared_ie,
                local_placement,
                drive_statuses,
            }
            .run(Arc::new(open), inbox, ready)
        })?;
    super::multilib::wait_actor_ready(initialized, handle).map(|handle| (runtime, handle))
}

struct Worker {
    control: DeviceCatalog,
    drives: Vec<String>,
    node: u8,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    shared_ie: Option<SharedIeGatewayConfig>,
    local_placement: bool,
    drive_statuses: Vec<SharedStatus>,
}

struct Active {
    claim: DeviceClaim,
    reload: Option<uuid::Uuid>,
    device: GuardedTransport,
    rejection_check: Instant,
    observed_recall: Option<(uuid::Uuid, Instant)>,
    inventory_due: Instant,
    pending_inventory: Option<Snapshot>,
    onboarding_confirmed: bool,
    onboard_check: Option<(OnboardCheck, Instant)>,
    onboard_inventory_ready: bool,
    retry_fc_inventory: bool,
    onboard_missed_checks: u8,
    rescan_due: Instant,
    pending_rescan: Option<(ManagementRequest, ChangerRescanSample)>,
    moves: media_move::MoveProgress,
    stopped_export_move: Option<shared_ie::StoppedMove<uuid::Uuid>>,
    // The Moving phase binds both command and original station lock.
    stopped_intake_move: Option<shared_ie::StoppedMove<crate::managed_catalog::IntakePhase>>,
    shared_export_due: Instant,
    expiry_due: Instant,
    expiry_after: [Option<Vec<u8>>; 2],
    deferred_exports: std::collections::BTreeSet<uuid::Uuid>,
    // A cancelled or failed FDB write cannot make this round retry a
    // rejected authorization. Only the catalog may complete cleanup.
    stopped_door: Option<(uuid::Uuid, crate::managed_catalog::DoorDecision)>,
    stopped_export: Option<(
        uuid::Uuid,
        Option<crate::scsi::transport::IeLockState>,
        crate::managed_catalog::CleanupReason,
    )>,
    stopped_intake: Option<(
        uuid::Uuid,
        crate::scsi::transport::IeLockState,
        crate::managed_catalog::CleanupReason,
    )>,
    intake_retry: Instant,
    import_due: Instant,
    assign_due: Instant,
    device_due: Instant,
    reclaim_due: Instant,
    reclaim_cleanup_after: Option<Vec<u8>>,
    device_command: Option<(uuid::Uuid, uuid::Uuid)>,
    assign_command: Option<(uuid::Uuid, uuid::Uuid)>,
}

#[cfg(all(test, feature = "fdb"))]
fn fixture_worker(
    control: DeviceCatalog,
    drive: String,
    claim: DeviceClaim,
    raw: crate::scsi::onboarding_test_fixture::SimTransport,
) -> (Worker, Active, Arc<Permission>) {
    let permit = Arc::new(Permission::default());
    let deadline = Instant::now() + Duration::from_secs(120);
    for phase in [Phase::Fencing, Phase::Execution, Phase::Serving] {
        assert!(permit.renew(claim.round, phase, deadline));
    }
    let device = GuardedTransport::new(Box::new(raw), permit.clone(), claim.round);
    let mut active = Active::new(claim, None, device);
    active.onboarding_confirmed = true;
    let worker = Worker {
        control,
        drives: vec![drive],
        node: claim.node,
        events: mpsc::channel().0,
        writable: false,
        shared_ie: None,
        local_placement: true,
        drive_statuses: Vec::new(),
    };
    (worker, active, permit)
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) struct FixtureHomeWait {
    worker: Worker,
    active: Active,
    permit: Arc<Permission>,
    trace: Arc<Mutex<Vec<u8>>>,
}

#[cfg(all(test, feature = "fdb"))]
impl FixtureHomeWait {
    pub(crate) async fn begin(
        control: DeviceCatalog,
        drive: String,
        claim: DeviceClaim,
        raw: crate::scsi::onboarding_test_fixture::SimTransport,
    ) -> Result<Self> {
        let trace = raw.fixture_command_log_handle();
        let (worker, mut active, permit) = fixture_worker(control, drive, claim, raw);
        assert!(worker.poll_move(&mut active, &permit).await?);
        trace.lock().unwrap().clear();
        Ok(Self {
            worker,
            active,
            permit,
            trace,
        })
    }
    pub(crate) async fn confirm_arrival(mut self) -> Result<Vec<u8>> {
        self.active.moves.verify_watch_before_deadline();
        // The MOVE, inventory observation and FDB completion are separate ticks.
        for _ in 0..3 {
            assert!(
                self.worker
                    .poll_move(&mut self.active, &self.permit)
                    .await?
            );
            self.active.moves.advance_fixture_tick();
        }
        Ok(self.trace.lock().unwrap().clone())
    }

    pub(crate) async fn resume(mut self) -> Result<Vec<u8>> {
        self.active.moves.verify_watch_before_deadline();
        assert!(
            self.worker
                .poll_move(&mut self.active, &self.permit)
                .await?
        );
        Ok(self.trace.lock().unwrap().clone())
    }
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_home_poll(
    control: DeviceCatalog,
    drive: String,
    claim: DeviceClaim,
    raw: crate::scsi::onboarding_test_fixture::SimTransport,
) -> Result<Vec<u8>> {
    let log = raw.fixture_command_log_handle();
    let (worker, mut active, permit) = fixture_worker(control, drive, claim, raw);
    assert!(worker.poll_move(&mut active, &permit).await?);
    Ok(log.lock().unwrap().clone())
}

/// The original read worker still owns the loaded volume. Run a regular
/// management task through preparation, drive UNLOAD, MOVE and FDB completion.
#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_reader_home(
    control: DeviceCatalog,
    owner: crate::managed_catalog::DriveReadOwner,
    claim: DeviceClaim,
    pool: uuid::Uuid,
    library: &crate::scsi::onboarding_test_fixture::SimLibrary,
) {
    use crate::managed_catalog::ManagementRequest;
    use crate::scsi::cdb::opcode;
    let serial = &control.serial;
    let route = control.route;
    let catalog = &control.catalog;
    let barcode = library.loaded_barcode(0).unwrap();
    let assignment = catalog
        .tape_assignment(serial, &barcode)
        .await
        .unwrap()
        .unwrap();
    let operation = uuid::Uuid::new_v4();
    let request = ManagementRequest::parse(serde_json::json!({
        "version":1, "library": serial, "namespace":route.route.namespace,"epoch":1,
        "operation":operation, "change":{"kind":"media-move","pool":pool,
        "volume":owner.volume,"revision":assignment.revision,"barcode":barcode,"destination":"homeslot"}
    })).unwrap();
    let raw = library.changer();
    let log = raw.fixture_command_log_handle();
    let moves = library.move_commands();
    let (worker, mut active, permit) =
        fixture_worker(control.clone(), owner.drive.clone(), claim, raw);
    assert!(
        catalog
            .fixture_confirmed_unload(owner.volume)
            .await
            .is_none()
    );
    assert!(
        catalog
            .reader_unload_boundary(serial, owner.volume)
            .await
            .unwrap()
            .1
    );
    catalog
        .admit_changer_move(serial, route, &request)
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    while catalog
        .next_changer_move(serial, route, claim)
        .await
        .unwrap()
        .is_some()
    {
        assert!(Instant::now() < deadline, "reader return did not finish");
        worker.poll_move(&mut active, &permit).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        catalog.fixture_confirmed_unload(owner.volume).await,
        Some(operation)
    );
    assert!(
        catalog
            .active_drive_read_owner(serial, route, &owner.drive)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(library.move_commands(), moves + 1);
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|&&op| op == opcode::MOVE_MEDIUM)
            .count(),
        1
    );
    let raw = library.changer();
    let mut changer = crate::changer::commands::MediumChanger::new(&raw);
    let map = changer.load_address_map().unwrap().clone();
    let elements = changer.read_all_status().unwrap();
    assert!(
        elements
            .iter()
            .any(|e| e.address == map.dt_start && !e.full)
    );
    assert!(elements.iter().any(|e| e.address == map.storage_start
        && e.full
        && e.volume_tag.as_deref() == Some(barcode.as_str())));
}

/// Run the actual changer state machine for a pending simulated cold read.
#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn fixture_cold_recall(
    control: DeviceCatalog,
    drive: String,
    claim: DeviceClaim,
    raw: crate::scsi::onboarding_test_fixture::SimTransport,
) -> Result<()> {
    let (worker, mut active, permit) = fixture_worker(control, drive.clone(), claim, raw);
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if worker
            .control
            .catalog
            .active_drive_read_owner(&worker.control.serial, worker.control.route, &drive)
            .await
            .map_err(catalog)?
            .is_some()
        {
            return Ok(());
        }
        worker.tick(&mut active, &permit).await?;
        if Instant::now() >= deadline {
            return Err(unavailable(
                "simulated cold recall did not publish loaded owner",
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Active {
    fn new(claim: DeviceClaim, reload: Option<uuid::Uuid>, device: GuardedTransport) -> Self {
        Self {
            claim,
            reload,
            device,
            rejection_check: Instant::now(),
            observed_recall: None,
            inventory_due: Instant::now(),
            pending_inventory: None,
            onboarding_confirmed: false,
            onboard_check: None,
            onboard_inventory_ready: false,
            retry_fc_inventory: false,
            onboard_missed_checks: 0,
            rescan_due: Instant::now(),
            pending_rescan: None,
            moves: media_move::MoveProgress::default(),
            stopped_export_move: None,
            stopped_intake_move: None,
            shared_export_due: Instant::now(),
            expiry_due: Instant::now(),
            expiry_after: Default::default(),
            deferred_exports: Default::default(),
            stopped_door: None,
            stopped_export: None,
            stopped_intake: None,
            intake_retry: Instant::now(),
            import_due: Instant::now(),
            assign_due: Instant::now(),
            device_due: Instant::now(),
            reclaim_due: Instant::now(),
            reclaim_cleanup_after: None,
            device_command: None,
            assign_command: None,
        }
    }
}

fn onboard_check_wait(active: &Active, now: Instant) -> Option<Duration> {
    active
        .onboard_check
        .as_ref()
        .and_then(|(_, deadline)| {
            deadline
                .checked_duration_since(now)
                .filter(|remaining| !remaining.is_zero())
                .map(|remaining| remaining.min(Duration::from_millis(100)))
        })
        .filter(|_| !active.onboarding_confirmed)
}

impl Worker {
    fn event(&self, event: ExecEvent) {
        let _ = self.events.send(NodeInput::Exec(event));
    }

    async fn check_onboard_devices(&self, active: &mut Active, permit: &Permission) -> Result<()> {
        if active.onboarding_confirmed || !active.onboard_inventory_ready {
            return Ok(());
        }
        let Some(permit_deadline) = permit.deadline(active.claim.round, Phase::Serving) else {
            return Ok(());
        };
        let now = Instant::now();
        if let Some((check, deadline)) = active.onboard_check
            && now < deadline
        {
            if let Err(error) = reservation::verify_initial_online_holder(
                &active.device,
                active.claim.reservation(),
                active.device.fence_nexus,
            ) {
                if reservation::ownership_lost(&error) {
                    permit.close(active.claim.round);
                }
                self.clear_onboard_proof(active).await;
                active.onboard_check = None;
                if !reservation::ownership_lost(&error) && !is_superseded_round_error(&error) {
                    self.record_missed_onboard_check(
                        active,
                        permit,
                        &format!("onboard_changer_pr_failed: {error}"),
                    )
                    .await;
                }
                return Err(error);
            }
            let Some(permit_deadline) = permit.deadline(active.claim.round, Phase::Serving) else {
                self.clear_onboard_proof(active).await;
                active.onboard_check = None;
                return Ok(());
            };
            let result = self
                .control
                .catalog
                .finish_onboard_check(&self.control.serial, check, deadline.min(permit_deadline))
                .await;
            match result {
                Ok(online) => active.onboarding_confirmed = online,
                Err(error) => {
                    log::debug!("带库 {} 纳管就绪核对失败：{error}", self.control.serial);
                    active.onboard_check = None;
                    self.clear_onboard_proof(active).await;
                    if !matches!(error.domain(), CatalogError::OwnerFenced) {
                        self.record_missed_onboard_check(
                            active,
                            permit,
                            &format!("onboard_catalog_check_failed: {error}"),
                        )
                        .await;
                    }
                }
            }
        } else if permit_deadline.saturating_duration_since(now) >= ONBOARD_CHECK_WINDOW {
            if active.onboard_check.take().is_some() {
                self.record_missed_onboard_check(active, permit, ONBOARD_PROOF_TIMEOUT)
                    .await;
            }
            let check = OnboardCheck {
                id: uuid::Uuid::new_v4(),
                changer: active.claim,
            };
            let result = tokio::time::timeout(
                ONBOARD_CHECK_WINDOW,
                self.control
                    .catalog
                    .start_onboard_check(&self.control.serial, check),
            )
            .await;
            match result {
                Ok(Ok(OnboardCheckStart::Started)) => {
                    active.onboard_check = Some((check, now + ONBOARD_CHECK_WINDOW));
                }
                Ok(Ok(OnboardCheckStart::AlreadyOnline)) => active.onboarding_confirmed = true,
                Ok(Ok(OnboardCheckStart::WaitingToResume)) => active.onboard_missed_checks = 0,
                Ok(Err(error)) => {
                    log::debug!("带库 {} 开始纳管就绪核对失败：{error}", self.control.serial);
                    if !matches!(error.domain(), CatalogError::OwnerFenced) {
                        self.record_missed_onboard_check(
                            active,
                            permit,
                            &format!("onboard_catalog_check_failed: {error}"),
                        )
                        .await;
                    }
                }
                Err(_) => {
                    self.record_missed_onboard_check(
                        active,
                        permit,
                        "onboard_catalog_check_failed: 读取纳管核验状态超时",
                    )
                    .await;
                }
            }
        }
        Ok(())
    }

    async fn record_missed_onboard_check(
        &self,
        active: &mut Active,
        permit: &Permission,
        reason: &str,
    ) {
        if reason == ONBOARD_PROOF_TIMEOUT
            && self.drive_statuses.iter().any(|status| {
                !status
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .executor_ready
            })
        {
            // After a rebind, the changer can serve while drives still wait
            // for reassignment. Only count a missed proof when all drives serve.
            return;
        }
        active.onboard_missed_checks = active.onboard_missed_checks.saturating_add(1);
        if active.onboard_missed_checks >= 3
            && self
                .record_serving_onboard_failure(permit, active.claim, reason)
                .await
                .is_some()
        {
            active.onboard_missed_checks = 0;
        }
    }

    async fn record_serving_onboard_failure(
        &self,
        permit: &Permission,
        claim: DeviceClaim,
        reason: &str,
    ) -> Option<bool> {
        let Ok(deadline) = self.operation_deadline(permit, claim.round, Duration::from_millis(250))
        else {
            return None;
        };
        let result = tokio::time::timeout_at(
            deadline,
            self.control.catalog.mark_changer_onboard_blocked(
                &self.control.serial,
                self.control.route,
                claim,
                &reason[..reason.floor_char_boundary(2048)],
            ),
        )
        .await;
        if let Ok(Err(error)) = &result {
            log::warn!("带库 {} 写入纳管阻塞状态失败：{error}", self.control.serial);
        }
        let record = match result {
            Ok(Ok(record)) => record,
            _ => {
                let deadline = self
                    .operation_deadline(permit, claim.round, Duration::from_millis(250))
                    .ok()?;
                tokio::time::timeout_at(
                    deadline,
                    self.control.catalog.changer_onboard_after_timeout(
                        &self.control.serial,
                        self.control.route,
                        claim,
                    ),
                )
                .await
                .ok()?
                .ok()?
            }
        };
        Some(record.is_some_and(|r| {
            r.namespace == self.control.route.route.namespace
                && r.phase == LibraryOnboardPhase::Blocked
                && r.auto_resume
                && r.changer_target_port.is_some()
        }))
    }

    async fn clear_onboard_proof(&self, active: &Active) {
        if !active.onboarding_confirmed {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                self.control.catalog.clear_onboard_proof(
                    &self.control.serial,
                    &self.control.serial,
                    active.claim,
                ),
            )
            .await;
        }
    }

    async fn fence(
        &self,
        round: u64,
        permit: &Arc<Permission>,
        open: &OpenChanger,
    ) -> Result<Active> {
        let claim = DeviceClaim {
            node: self.node,
            round,
        };
        if !permit.allows(round, Phase::Fencing) {
            return Err(unavailable("机械手缺少本轮隔离许可"));
        }
        super::device_handoff::require_onboarding_probe(&self.control, &self.control.serial)
            .await?;
        let mut device = GuardedTransport::new(open()?, permit.clone(), round);
        let control = &self.control;
        let scope = super::device_handoff::reconcile_onboarding_pr(
            control,
            &self.control.serial,
            &device,
            claim,
        )
        .await?;
        super::device_handoff::require_onboarding_progress(control, &self.control.serial).await?;
        let reload =
            super::device_handoff::acquire_with_nexus(control, &control.serial, &device, claim)
                .await?;
        let reload = reload.map(|(operation, nexus)| {
            device.fence_nexus = nexus;
            operation
        });
        if reload.is_none() {
            let observed = reservation::read_handoff_status(&device)?;
            let mut scope = match scope {
                Some(path) if path.is_bound_to(&device)? => Some(path),
                _ => None,
            };
            let mut stopped = None;
            if let Some((old, _, path, intent)) =
                permit.stopped_move().filter(|(old, ..)| *old < round)
            {
                let prior = DeviceClaim {
                    node: self.node,
                    round: old,
                };
                let key = prior.reservation().0;
                if observed.keys == [key]
                    && observed.holder == Some((key, reservation::PR_TYPE_EXCLUSIVE_ACCESS))
                {
                    let proof =
                        reservation::complete_fc_registration_evidence(&device, observed.clone())?;
                    if proof.scope != Some(path)
                        || !proof.confirms(key, Some(path))
                        || !path.is_bound_to(&device)?
                        || control
                            .catalog
                            .predecessor_nexus(
                                &control.serial,
                                control.route,
                                &control.serial,
                                prior,
                            )
                            .await
                            .map_err(catalog)?
                            != Some(path)
                        || !permit.allows(round, Phase::Fencing)
                    {
                        return Err(unavailable("无法核实原搬带轮次的独占预留或 FC 路径"));
                    }
                    scope = Some(path);
                    stopped = Some((prior, intent));
                }
            }
            let plan = control
                .catalog
                .begin_changer_fence(
                    &control.serial,
                    control.route,
                    claim,
                    &observed,
                    scope,
                    stopped,
                )
                .await
                .map_err(catalog)?;
            let (outcome, nexus) = super::device_handoff::fence_with_dispatch_nexus(
                control,
                &control.serial,
                &device,
                claim,
                plan,
                &observed,
            )?;
            match outcome {
                FenceOutcome::Fenced { .. } => {
                    device.fence_nexus = nexus;
                }
                FenceOutcome::Unconfirmed { reason, .. } => return Err(unavailable(reason)),
                _ => return Err(unavailable("机械手持久预留未确认")),
            }
        }
        Ok(Active::new(claim, reload, device))
    }

    async fn recover(&self, active: &mut Active, permit: &Permission) -> Result<()> {
        let control = &self.control;
        super::device_handoff::require_onboarding_progress(control, &control.serial).await?;
        // An online library may still have original tasks to reconcile while
        // release stops fresh inventory publication.
        let onboard = tokio::time::timeout(
            ONBOARD_CHECK_WINDOW,
            control
                .catalog
                .get_library_onboard_by_serial(&control.serial),
        )
        .await
        .map_err(|_| unavailable("读取带库纳管状态超时"))?
        .map_err(catalog)?;
        if onboard
            .as_ref()
            .is_some_and(|record| record.namespace != control.route.route.namespace)
        {
            return Err(catalog(CatalogError::OwnerFenced));
        }
        active.onboarding_confirmed =
            onboard.is_none_or(|record| record.phase == LibraryOnboardPhase::Online);
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        if let Some(operation) = active.reload {
            let claim = active.claim;
            let _activity = permit.begin_device_activity(claim.round)?;
            let checked = super::executor::operation_guard::Guard::new(&active.device, || {
                futures_executor::block_on(control.catalog.require_device_acquire_issue(
                    &control.serial,
                    control.route,
                    &control.serial,
                    operation,
                    claim,
                ))
                .map_err(catalog)?;
                reservation::verify_holder(&active.device, claim.reservation())
            });
            let snapshot = super::executor::management::capture_changer(
                &checked,
                &control.serial,
                &self.drives,
                claim.node,
                claim.round,
            )?;
            checked.verify_proof()?;
            control
                .catalog
                .confirm_device_acquire(
                    &control.serial,
                    control.route,
                    &control.serial,
                    operation,
                    claim,
                    &crate::managed_catalog::DeviceAcquireEvidence::Changer(snapshot.observation),
                )
                .await
                .map_err(catalog)?;
            active.reload = None;
            return Ok(());
        }
        self.control
            .catalog
            .confirm_recall_changer(&self.control.serial, self.control.route, active.claim)
            .await
            .map_err(catalog)
    }

    fn inventory_deadline(&self, permit: &Permission, round: u64) -> Result<tokio::time::Instant> {
        self.operation_deadline(permit, round, INVENTORY_RPC_BUDGET)
    }

    fn operation_deadline(
        &self,
        permit: &Permission,
        round: u64,
        budget: Duration,
    ) -> Result<tokio::time::Instant> {
        permit
            .deadline(round, Phase::Serving)
            .map(|end| tokio::time::Instant::from_std(end.min(Instant::now() + budget)))
            .ok_or_else(|| crate::error::TapeError::OwnershipLost {
                device: self.control.serial.clone(),
                detail: "机械手库存观测的执行许可已失效".into(),
            })
    }

    fn capture_inventory(&self, active: &Active, permit: &Permission) -> Result<Snapshot> {
        let claim = active.claim;
        let _activity = permit.begin_device_activity(claim.round)?;
        reservation::verify_holder(&active.device, claim.reservation())?;
        let sample = super::executor::management::capture_changer(
            &active.device,
            &self.control.serial,
            &self.drives,
            claim.node,
            claim.round,
        )?;
        reservation::verify_holder_without_ua_retry(&active.device, claim.reservation())?;
        Ok(sample)
    }

    async fn refresh_inventory(&self, active: &mut Active, permit: &Permission) -> Result<()> {
        if Instant::now() < active.inventory_due {
            return Ok(());
        }
        active.onboard_inventory_ready = false;
        active.inventory_due = Instant::now() + INVENTORY_RPC_BUDGET;
        let claim = active.claim;
        let control = &self.control;
        let admission = tokio::time::timeout_at(
            self.inventory_deadline(permit, claim.round)?,
            super::executor::DeviceActivityAdmission::begin_inventory(control, claim),
        )
        .await
        .map_err(|_| unavailable("机械手库存准入查询超时"))?
        .map_err(catalog)?;
        let Some(mut admission) = admission else {
            active.pending_inventory = None;
            active.inventory_due = Instant::now()
                + if active.onboarding_confirmed {
                    INVENTORY_INTERVAL
                } else {
                    Duration::from_secs(1)
                };
            return Ok(());
        };
        if let Some(sample) = &active.pending_inventory
            && !sample.observation["observed_at"]
                .as_str()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                .is_some_and(crate::managed_catalog::inventory_observation_is_fresh)
        {
            let was_recorded = tokio::time::timeout_at(
                self.inventory_deadline(permit, claim.round)?,
                control.catalog.changer_inventory_was_recorded(
                    &control.serial,
                    control.route,
                    claim,
                    &sample.observation,
                ),
            )
            .await
            .map_err(|_| unavailable("过期机械手库存原回执查询超时"))?
            .map_err(catalog)?;
            log::debug!(
                "带库 {} 过期库存已核对，原样本已发布：{was_recorded}",
                control.serial
            );
            active.pending_inventory = None;
            if active.onboard_check.take().is_some() {
                self.clear_onboard_proof(active).await;
            }
        }
        if active.pending_inventory.is_none()
            || active
                .pending_inventory
                .as_ref()
                .and_then(|sample| sample.element_placements.as_ref())
                .is_some_and(|placements| {
                    active.device.changer_inventory_revision()
                        != Some(placements.inventory_revision)
                })
        {
            admission.set_commands_confirmed(false);
            let sample = self.capture_inventory(active, permit);
            admission.set_commands_confirmed(active.device.commands_confirmed());
            match sample {
                Ok(sample) => active.pending_inventory = Some(sample),
                Err(error) => {
                    if !is_superseded_round_error(&error) {
                        let automatic_fc = self
                            .record_serving_onboard_failure(
                                permit,
                                claim,
                                &format!("initial_inventory_failed: {error}"),
                            )
                            .await;
                        // Only initial transport loss can retire a serving path.
                        // Invalid inventory content still requires correction.
                        active.retry_fc_inventory = !active.onboarding_confirmed
                            && automatic_fc == Some(true)
                            && matches!(
                                error,
                                crate::error::TapeError::ScsiHost(_)
                                    | crate::error::TapeError::Busy { .. }
                            );
                    }
                    return Err(error);
                }
            }
        } else {
            admission.set_commands_confirmed(false);
            let held = reservation::verify_holder(&active.device, claim.reservation());
            admission.set_commands_confirmed(active.device.commands_confirmed());
            held?;
        }
        drop(admission);
        let sample = active
            .pending_inventory
            .as_ref()
            .expect("captured inventory");
        let recorded = tokio::time::timeout_at(
            self.inventory_deadline(permit, claim.round)?,
            control.catalog.publish_changer_inventory(
                &control.serial,
                control.route,
                claim,
                &sample.observation,
                &sample.rows,
                sample.element_placements.as_ref().map(|proof| &proof.slots),
                self.shared_ie
                    .as_ref()
                    .map(SharedIeGatewayConfig::inventory_policy),
            ),
        )
        .await;
        if let Ok(Err(error)) = &recorded
            && matches!(
                error.domain(),
                crate::managed_catalog::CatalogError::Invalid(_)
            )
        {
            active.pending_inventory = None;
        }
        let recorded = recorded
            .map_err(|_| unavailable("机械手库存发布回执超时"))
            .and_then(|res| res.map_err(catalog));
        if let Err(error) = recorded {
            if !is_superseded_round_error(&error) {
                self.record_serving_onboard_failure(
                    permit,
                    claim,
                    &format!("initial_inventory_failed: {error}"),
                )
                .await;
            }
            return Err(error);
        }
        active.pending_inventory = None;
        active.onboard_inventory_ready = true;
        active.inventory_due = Instant::now()
            + if active.onboarding_confirmed {
                INVENTORY_INTERVAL
            } else {
                Duration::from_secs(1)
            };
        Ok(())
    }

    async fn poll_rescan(&self, active: &mut Active, permit: &Permission) -> Result<bool> {
        if Instant::now() < active.rescan_due {
            return Ok(active.pending_rescan.is_some());
        }
        let claim = active.claim;
        let control = &self.control;
        active.rescan_due = Instant::now() + Duration::from_secs(1);
        if active.pending_rescan.is_none() {
            let request = tokio::time::timeout_at(
                self.inventory_deadline(permit, claim.round)?,
                control
                    .catalog
                    .begin_next_changer_rescan(&control.serial, control.route, claim),
            )
            .await
            .map_err(|_| unavailable("机械手重扫原任务查询超时"))?;
            let Some(request) = (match request {
                Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => {
                    return Ok(false);
                }
                other => other.map_err(catalog)?,
            }) else {
                return Ok(false);
            };
            let sample = match self.capture_inventory(active, permit) {
                Ok(value) => ChangerRescanSample::Inventory(value.observation),
                Err(error) if reservation::ownership_lost(&error) => return Err(error),
                Err(error) => failed_rescan(crate::ltfs::label::ltfs_time_now(), error.to_string()),
            };
            active.pending_rescan = Some((request, sample));
        }
        let (request, sample) = active.pending_rescan.as_ref().expect("rescan sample");
        reservation::verify_holder(&active.device, claim.reservation())?;
        let result = tokio::time::timeout_at(
            self.inventory_deadline(permit, claim.round)?,
            control.catalog.complete_changer_rescan(
                &control.serial,
                control.route,
                claim,
                request,
                sample,
            ),
        )
        .await
        .map_err(|_| unavailable(format!("机械手重扫 {} 发布回执超时", request.operation())))?;
        if let Err(error) = result {
            if matches!(error.domain(), CatalogError::Invalid(_))
                && let ChangerRescanSample::Inventory(value) = sample
            {
                // Validation rejected the entire transaction. Keep the original
                // capture time and report the failure without another device read.
                let time = value["observed_at"]
                    .as_str()
                    .expect("capture time")
                    .to_owned();
                active.pending_rescan.as_mut().expect("rescan sample").1 =
                    failed_rescan(time, error.to_string());
                return Ok(true);
            }
            let detail = format!("机械手重扫 {} 原回执尚未确认：{error}", request.operation());
            return Err(if matches!(error.domain(), CatalogError::OwnerFenced) {
                crate::error::TapeError::OwnershipLost {
                    device: control.serial.clone(),
                    detail,
                }
            } else {
                unavailable(detail)
            });
        }
        active.pending_rescan = None;
        active.pending_inventory = None;
        active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
        Ok(true)
    }

    async fn tick(&self, active: &mut Active, permit: &Permission) -> Result<()> {
        if !active.onboarding_confirmed {
            if onboard_check_wait(active, Instant::now()).is_none() {
                self.refresh_inventory(active, permit).await?;
            }
            self.check_onboard_devices(active, permit).await?;
            if !active.onboarding_confirmed {
                return Ok(());
            }
            self.event(ExecEvent::ChangerOnline {
                round: active.claim.round,
            });
        }
        if let Some(config) = &self.shared_ie
            && Instant::now() >= active.expiry_due
        {
            active.expiry_due = Instant::now() + Duration::from_secs(1);
            let control = &self.control;
            let sweep = |intake: bool| {
                tokio::time::timeout(
                    INVENTORY_RPC_BUDGET,
                    control.catalog.expire_ie_waiters(
                        control.route,
                        &control.serial,
                        active.claim,
                        config.management_domain(),
                        intake,
                        active.expiry_after[usize::from(intake)].as_deref(),
                    ),
                )
            };
            let (batch, intake) = tokio::join!(sweep(false), sweep(true));
            for (index, result) in [batch, intake].into_iter().enumerate() {
                let name = ["批次", "入库"][index];
                match result {
                    Ok(Ok((next, skipped))) => {
                        active.expiry_after[index] = next;
                        if skipped > 0 {
                            log::warn!("共享 I/E {name}等待队列保留了 {skipped} 条异常记录");
                        }
                    }
                    Ok(Err(error)) => log::warn!("共享 I/E {name}等待期限检查失败：{error}"),
                    Err(_) => log::warn!("共享 I/E {name}等待期限检查超时"),
                }
            }
        }
        if active.pending_rescan.is_some() {
            self.poll_rescan(active, permit).await?;
            return Ok(());
        }
        if self.shared_ie.is_some()
            && shared_ie_door::within_permit(
                permit,
                active.claim.round,
                self.poll_ie_door(active, permit),
            )
            .await?
        {
            active.inventory_due = Instant::now();
            return Ok(());
        }
        if self.shared_ie.is_some() && Instant::now() >= active.intake_retry {
            // Lock acquisition and locked verification run on separate ticks. The
            // latter can require both an issuance attestation and a fresh grant.
            let budget = INVENTORY_RPC_BUDGET + 2 * super::http::shared_ie_gateway::AUTH_TIMEOUT;
            let result = tokio::time::timeout_at(
                self.operation_deadline(permit, active.claim.round, budget)?,
                Box::pin(self.poll_ie_intake(active, permit)),
            )
            .await
            .map_err(|_| unavailable("共享 I/E 入库回执超时"))
            .and_then(|result| result);
            if result.is_err() {
                active.intake_retry = Instant::now() + Duration::from_secs(1);
            }
            if result? {
                return Ok(());
            }
        }
        if self.shared_ie.is_some()
            && tokio::time::timeout_at(
                // A new plan can require authorization at selection, before
                // interlocking and after interlocking. Never outlive the lease.
                self.operation_deadline(
                    permit,
                    active.claim.round,
                    INVENTORY_RPC_BUDGET + 3 * super::http::shared_ie_gateway::AUTH_TIMEOUT,
                )?,
                Box::pin(self.poll_shared_export(active, permit)),
            )
            .await
            .map_err(|_| unavailable("共享出库回执超时"))??
        {
            return Ok(());
        }
        if shared_ie_door::within_permit(permit, active.claim.round, self.poll_move(active, permit))
            .await?
        {
            return Ok(());
        }
        if self.writable
            && tokio::time::timeout_at(
                self.inventory_deadline(permit, active.claim.round)?,
                self.poll_import(active, permit),
            )
            .await
            .map_err(|_| unavailable("导入机械原任务回执超时"))??
        {
            return Ok(());
        }
        if tokio::time::timeout_at(
            self.inventory_deadline(permit, active.claim.round)?,
            self.poll_assign(active, permit),
        )
        .await
        .map_err(|_| unavailable("分配机械任务回执超时"))??
        {
            return Ok(());
        }
        if self.writable
            && tokio::time::timeout_at(
                self.inventory_deadline(permit, active.claim.round)?,
                self.poll_device_task(active, permit),
            )
            .await
            .map_err(|_| unavailable("介质维护原任务回执超时"))??
        {
            return Ok(());
        }
        let control = &self.control;
        if self.writable
            && tokio::time::timeout_at(
                self.inventory_deadline(permit, active.claim.round)?,
                self.prepare_reclaim(active, permit),
            )
            .await
            .map_err(|_| unavailable("原回收布局确认超时"))??
        {
            return Ok(());
        }
        let recall = control
            .catalog
            .pending_drive_recall(&control.serial, control.route)
            .await;
        let Some(recall) = (match recall {
            Err(error) if matches!(error.domain(), CatalogError::PoolBusy) => return Ok(()),
            other => other.map_err(catalog)?,
        }) else {
            if active.observed_recall.take().is_some() {
                active.pending_inventory = None;
                active.inventory_due = Instant::now();
            }
            return if self.poll_rescan(active, permit).await? {
                Ok(())
            } else {
                self.refresh_inventory(active, permit).await
            };
        };
        if active.observed_recall.is_none_or(|(id, _)| id != recall.id) {
            active.observed_recall = Some((recall.id, Instant::now()));
        }
        let waited = active.observed_recall.unwrap().1.elapsed();
        let Some(recall) = control
            .catalog
            .update_drive_recall_wait(&control.serial, control.route, active.claim, recall, waited)
            .await
            .map_err(catalog)?
        else {
            // A deferred upload can requeue with the same original ID
            // immediately after its unstarted recall was cleared.
            active.observed_recall = None;
            active.pending_inventory = None;
            active.inventory_due = Instant::now();
            return self.refresh_inventory(active, permit).await;
        };
        if let Some(proof) = &recall.unload_rejection {
            let changed = proof
                .inventory
                .is_some_and(|proof| proof.revision != active.device.changer_inventory_revision());
            if changed || Instant::now() >= active.rejection_check {
                active.rejection_check = Instant::now() + Duration::from_secs(3);
                let _activity = permit.begin_device_activity(active.claim.round)?;
                verify_rejected_inventory(control, active.claim, &active.device, &recall).await?;
            }
            return Ok(());
        }
        if !matches!(
            recall.phase,
            RecallPhase::Waiting
                | RecallPhase::Accepted { .. }
                | RecallPhase::Moving { .. }
                | RecallPhase::Unthreaded { .. }
                | RecallPhase::Returning { .. }
        ) {
            return Ok(());
        }
        control
            .catalog
            .check_recall_changer(&control.serial, control.route, active.claim)
            .await
            .map_err(catalog)?;
        // Cover the entire inventory proof, including the first PR IN and
        // the Waiting, Moving and Returning reconciliation passes.
        let _activity = permit.begin_device_activity(active.claim.round)?;
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        let mut robot = MediumChanger::new(&active.device);
        let map = robot.load_address_map()?.clone();
        let inventory = robot.read_all_status()?;
        reservation::verify_holder_without_ua_retry(&active.device, active.claim.reservation())?;
        if recall
            .phase
            .plan()
            .and_then(|p| p.eviction.as_ref())
            .is_some_and(|old| old.map != map)
        {
            return Err(unavailable("召回让驱地址图已变化，保留原计划核对"));
        }
        match &recall.phase {
            RecallPhase::Waiting => {
                if let Some(plan) = self
                    .select(&recall, &active.device, &map, &inventory)
                    .await?
                {
                    log::debug!("召回 {} 提议驱动器 {}", recall.id, plan.drive);
                    control
                        .catalog
                        .advance_drive_recall(
                            &control.serial,
                            control.route,
                            active.claim,
                            &recall,
                            &RecallPhase::Offered { plan },
                        )
                        .await
                        .map_err(catalog)?;
                }
            }
            RecallPhase::Unthreaded { plan }
                if matches_eviction(
                    &active.device,
                    &inventory,
                    plan,
                    EvictionPosition::Unthreaded,
                ) =>
            {
                let phase = RecallPhase::Returning {
                    plan: plan.clone(),
                    changer: active.claim,
                };
                if control
                    .catalog
                    .advance_drive_recall(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &phase,
                    )
                    .await
                    .map_err(catalog)?
                {
                    let old = plan.eviction.as_ref().expect("归槽计划");
                    log::info!("冷读 {} 开始归槽 {}", recall.id, old.barcode);
                    reservation::verify_holder(&active.device, active.claim.reservation())?;
                    active.device.with_move_intent(
                        ChangerMoveIntent {
                            operation: recall.id,
                            command: None,
                            source: plan.destination,
                            destination: old.home,
                        },
                        || robot.move_medium_once(plan.destination, old.home),
                    )?;
                }
            }
            RecallPhase::Returning { plan, .. }
                if matches_eviction(&active.device, &inventory, plan, EvictionPosition::Home) =>
            {
                let next = if plan.eviction_only {
                    RecallPhase::Waiting
                } else {
                    RecallPhase::Accepted { plan: plan.clone() }
                };
                control
                    .catalog
                    .advance_drive_recall(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &next,
                    )
                    .await
                    .map_err(catalog)?;
            }
            RecallPhase::Accepted { plan }
                if matches_inventory(&active.device, &inventory, &recall.barcode, plan, false) =>
            {
                let phase = RecallPhase::Moving {
                    plan: plan.clone(),
                    changer: active.claim,
                };
                if control
                    .catalog
                    .advance_drive_recall(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &phase,
                    )
                    .await
                    .map_err(catalog)?
                {
                    log::info!("冷读 {} 开始向驱动器 {} 移带", recall.id, plan.drive);
                    reservation::verify_holder(&active.device, active.claim.reservation())?;
                    active.device.with_move_intent(
                        ChangerMoveIntent {
                            operation: recall.id,
                            command: None,
                            source: plan.source,
                            destination: plan.destination,
                        },
                        || robot.move_medium_once(plan.source, plan.destination),
                    )?;
                }
            }
            RecallPhase::Moving { plan, changer }
                if matches_inventory(&active.device, &inventory, &recall.barcode, plan, true) =>
            {
                control
                    .catalog
                    .advance_drive_recall(
                        &control.serial,
                        control.route,
                        active.claim,
                        &recall,
                        &RecallPhase::Moved {
                            plan: plan.clone(),
                            changer: *changer,
                        },
                    )
                    .await
                    .map_err(catalog)?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn select(
        &self,
        recall: &DriveRecall,
        device: &dyn ScsiTransport,
        map: &ElementAddressMap,
        inventory: &[ElementStatus],
    ) -> Result<Option<RecallPlan>> {
        let Some(density) = super::scheduling::barcode_density(&recall.barcode).map(recall_density)
        else {
            return Ok(None);
        };
        let Some(source) = unique_cartridge(inventory, &recall.barcode).filter(|row| {
            row.element_type == ElementType::Storage && accessible(row) && !row.is_cleaning()
        }) else {
            return Ok(None);
        };
        let mounted = inventory
            .iter()
            .filter(|row| row.element_type == ElementType::DataTransfer && row.full)
            .filter_map(|row| row.volume_tag.as_deref())
            .collect::<Vec<_>>();
        use RecallCandidateKind::{BlockedByMountLimit, FreeMount, Load};
        let mut empty_destination_blocked = false;
        // Only free a slot on another drive after seeing a compatible empty
        // destination and exhausting the direct placements.
        for (occupied, allow_writer, kind) in [
            (false, false, Load),
            (true, false, Load),
            (true, true, Load),
            (false, false, BlockedByMountLimit),
            (true, false, FreeMount),
            (true, true, FreeMount),
        ] {
            if allow_writer && !recall.may_rotate_writer() {
                continue;
            }
            if kind == FreeMount && !empty_destination_blocked {
                break;
            }
            let mut least_recent: Option<(RecallPlan, i64)> = None;
            for row in inventory
                .iter()
                .filter(|row| row.full == occupied && !row.exception && !row.disabled)
            {
                let Some(drive) = row
                    .drive_serial()
                    .filter(|d| self.drives.iter().any(|s| s == d))
                else {
                    continue;
                };
                if unique_drive(inventory, drive).is_none() {
                    continue;
                }
                let loading = if occupied {
                    let Some((barcode, home)) =
                        row.volume_tag.as_deref().zip(row.source_address).filter(
                            |(barcode, home)| {
                                !row.is_cleaning()
                                    && unique_cartridge(inventory, barcode).is_some()
                                    && inventory.iter().any(|slot| {
                                        slot.address == *home
                                            && slot.element_type == ElementType::Storage
                                            && !slot.full
                                            && accessible(slot)
                                    })
                            },
                        )
                    else {
                        continue;
                    };
                    Some((barcode, home, device.element_media_identity(row.address)))
                } else if accessible(row) {
                    None
                } else {
                    continue;
                };
                if let Some((plan, recent)) = self
                    .control
                    .catalog
                    .select_recall_plan(
                        &self.control.serial,
                        self.control.route,
                        recall,
                        RecallCandidate {
                            map,
                            drive,
                            density,
                            source: source.address,
                            destination: row.address,
                            loaded: loading,
                            mounted: &mounted,
                            other_drives: if allow_writer { &self.drives } else { &[] },
                            allow_writer,
                            kind,
                        },
                    )
                    .await
                    .map_err(catalog)?
                {
                    if kind == BlockedByMountLimit {
                        empty_destination_blocked = true;
                        break;
                    }
                    if !occupied || allow_writer {
                        return Ok(Some(plan));
                    }
                    if least_recent
                        .as_ref()
                        .is_none_or(|(_, selected)| recent < *selected)
                    {
                        least_recent = Some((plan, recent));
                    }
                }
            }
            if let Some((plan, _)) = least_recent {
                return Ok(Some(plan));
            }
        }
        Ok(None)
    }

    fn run(
        self,
        open: Arc<probe::Open>,
        inbox: mpsc::Receiver<ExecRequest>,
        ready: mpsc::Sender<std::io::Result<()>>,
    ) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let placement_runtime = match self
            .local_placement
            .then(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
            })
            .transpose()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let probe_permission = Arc::new(std::sync::OnceLock::<Arc<Permission>>::new());
        use super::drive::probe::{Evidence, Schedule};
        use super::executor::DeviceKind;
        let schedule = Arc::new(Schedule::default());
        let probe = super::multilib::DeviceProbe::spawn(
            format!("ltfsd-changer-probe-{}", self.control.serial),
            {
                let open = open.clone();
                let events = self.events.clone();
                let control = self.control.clone();
                let permission = probe_permission.clone();
                let schedule = schedule.clone();
                let node = self.node;
                move |stop| {
                    let mut recheck = probe::Recheck::default();
                    let mut next_placement_check = Instant::now();
                    let mut last_placement = None;
                    while !stop.load(Ordering::Acquire) {
                        if recheck.requires_check()
                            || (!schedule.defer(Instant::now(), DeviceKind::Changer)
                                && !schedule.defer_drive_wait(Instant::now(), |owner| {
                                    let start = Instant::now();
                                    let budget = Duration::from_millis(50);
                                    futures_executor::block_on(
                                        control.catalog.changer_waits_for_drive(
                                            &control.serial,
                                            control.route,
                                            owner,
                                            budget,
                                        ),
                                    )
                                    .unwrap_or(false)
                                        && start.elapsed() < budget
                                }))
                        {
                            schedule.begin_probe();
                            let observation = recheck.observe(
                                open.as_ref(),
                                permission.get().map(Arc::as_ref),
                                node,
                                &control,
                            );
                            let report = match &observation {
                                ExecEvent::Capability { eligible: true, .. } => {
                                    schedule.checked(Evidence::Full)
                                }
                                // MOVE progress cannot qualify a candidate.
                                ExecEvent::ChangerMoveProgress { .. } => {
                                    schedule.checked(Evidence::Limited);
                                    true
                                }
                                _ => {
                                    schedule.expedite();
                                    true
                                }
                            };
                            if report && events.send(NodeInput::Exec(observation)).is_err() {
                                break;
                            }
                        }
                        if let Some(runtime) = &placement_runtime
                            && Instant::now() >= next_placement_check
                        {
                            next_placement_check = Instant::now() + Duration::from_secs(1);
                            let pair = runtime.block_on(async {
                                tokio::time::timeout(
                                    Duration::from_millis(250),
                                    control
                                        .catalog
                                        .reclaim_drive_placement(&control.serial, control.route),
                                )
                                .await
                            });
                            if let Ok(Ok(pair)) = pair
                                && pair != last_placement
                            {
                                last_placement = pair.clone();
                                if events
                                    .send(NodeInput::Exec(ExecEvent::ReclaimPlacement(pair)))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        if !recheck.confirm_now {
                            std::thread::park_timeout(schedule.sleep_budget(
                                Instant::now(),
                                Duration::from_millis(250),
                                DeviceKind::Changer,
                            ));
                        }
                    }
                }
            },
        );
        let probe = match probe {
            Ok(probe) => probe,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        // Only independent probes report timeouts to placement. The fence
        // and handoff paths receive the original device error unchanged.
        let open: Arc<OpenChanger> = Arc::new(move || open(&PortProbe::default()));
        let mut permission: Option<Arc<Permission>> = None;
        let mut active: Option<Active> = None;
        let mut last_release_check = Instant::now();
        let shutdown = loop {
            let proving_onboard = active
                .as_ref()
                .and_then(|a| onboard_check_wait(a, Instant::now()));
            // The short proof window is serviced before the periodic FDB release poll.
            // Explicit Stop and Shutdown messages still interrupt recv_timeout.
            if proving_onboard.is_none() && last_release_check.elapsed() >= Duration::from_secs(1) {
                let held = active
                    .as_ref()
                    .zip(permission.as_deref())
                    .and_then(|(a, permit)| {
                        permit
                            .allows(a.claim.round, Phase::Serving)
                            .then_some((a.claim, &a.device as &dyn ScsiTransport))
                    });
                match runtime.block_on(super::device_handoff::poll_release(
                    &self.control,
                    &self.control.serial,
                    held,
                    None,
                    open.as_ref(),
                )) {
                    Ok(true) => {
                        if let Some((a, permit)) = active.take().zip(permission.as_deref()) {
                            permit.close(a.claim.round);
                            runtime.block_on(self.clear_onboard_proof(&a));
                            self.event(ExecEvent::Lost {
                                round: a.claim.round,
                                reason: "机械手已确认交还".into(),
                            });
                        }
                    }
                    Err(error) if reservation::ownership_lost(&error) => {
                        if let Some((a, permit)) = active.take().zip(permission.as_deref()) {
                            permit.close(a.claim.round);
                            runtime.block_on(self.clear_onboard_proof(&a));
                            self.event(ExecEvent::Lost {
                                round: a.claim.round,
                                reason: error.to_string(),
                            });
                        }
                    }
                    Err(error) => {
                        log::debug!("带库 {} 机械手交还等待核验：{error}", self.control.serial)
                    }
                    Ok(false) => {}
                }
                last_release_check = Instant::now();
            }
            let wait = active
                .as_ref()
                .and_then(|a| onboard_check_wait(a, Instant::now()))
                .unwrap_or(Duration::from_millis(250));
            let message = match active.as_mut() {
                Some(active) => active.moves.receive(&inbox, wait),
                None => inbox.recv_timeout(wait),
            };
            match message {
                Ok(ExecRequest::AttachPermission { permission: permit })
                    if permission.is_none() =>
                {
                    let _ = permit.device_probe.set(schedule.clone());
                    let _ = probe_permission.set(permit.clone());
                    permission = Some(permit)
                }
                Ok(ExecRequest::Takeover { round }) => {
                    if active.as_ref().is_some_and(|a| a.claim.round >= round) {
                        continue;
                    }
                    let Some(permit) = permission.as_ref() else {
                        continue;
                    };
                    if let Some(old) = active.take() {
                        runtime.block_on(self.clear_onboard_proof(&old));
                    }
                    match runtime.block_on(self.fence(round, permit, open.as_ref())) {
                        Ok(changer) => {
                            active = Some(changer);
                            self.event(ExecEvent::Fenced { round });
                        }
                        Err(error) => {
                            log::warn!(
                                "带库 {} 机械手第 {} 轮隔离失败：{error}",
                                self.control.serial,
                                round
                            );
                            permit.close_for_classification(round);
                            #[cfg(feature = "onboarding-test-fixtures")]
                            if crate::scsi::onboarding_test_fixture::DELAY_FENCE_RESULT.get()
                                == Some(&self.control.serial)
                            {
                                std::thread::sleep(Duration::from_millis(300));
                            }
                            // Another initiator may have already recorded this
                            // outage. A paused probe must observe its retry mode
                            // without recording a new failure or moving its timer.
                            let blocked = if is_superseded_round_error(&error) {
                                Ok(None)
                            } else if matches!(error, crate::error::TapeError::OnboardPaused) {
                                runtime.block_on(
                                    self.control
                                        .catalog
                                        .get_library_onboard_by_serial(&self.control.serial),
                                )
                            } else {
                                runtime.block_on(self.control.catalog.mark_device_onboard_blocked(
                                    &self.control.serial,
                                    self.control.route,
                                    &self.control.serial,
                                    DeviceClaim {
                                        node: self.node,
                                        round,
                                    },
                                    &format!("changer_fence_failed: {error}"),
                                ))
                            };
                            let auto_fc_resume = match blocked {
                                Ok(Some(record)) => {
                                    record.phase == LibraryOnboardPhase::Blocked
                                        && record.namespace == self.control.route.route.namespace
                                        && record.auto_resume
                                        && record.changer_target_port.is_some()
                                }
                                Ok(None) => false,
                                Err(fdb_err) => {
                                    log::warn!(
                                        "带库 {} 无法核实机械手隔离阻塞状态（原错误：{error}，FDB 错误：{fdb_err}）",
                                        self.control.serial
                                    );
                                    false
                                }
                            };
                            self.event(ExecEvent::FenceFailed {
                                auto_fc_resume,
                                round,
                                reason: error.to_string(),
                            });
                        }
                    }
                }
                Ok(ExecRequest::Recover { round }) => {
                    if let (Some(a), Some(permit)) = (
                        active.as_mut().filter(|a| a.claim.round == round),
                        permission.as_ref(),
                    ) {
                        match runtime.block_on(self.recover(a, permit)) {
                            Ok(()) => self.event(ExecEvent::Serving {
                                round,
                                summary: "机械手 PR 已核验".into(),
                            }),
                            Err(error) => {
                                if !is_superseded_round_error(&error)
                                    && !matches!(error, crate::error::TapeError::OnboardPaused)
                                    && let Err(fdb_err) = runtime.block_on(
                                        self.control.catalog.mark_device_onboard_blocked(
                                            &self.control.serial,
                                            self.control.route,
                                            &self.control.serial,
                                            DeviceClaim {
                                                node: self.node,
                                                round,
                                            },
                                            &format!("changer_recover_failed: {error}"),
                                        ),
                                    )
                                {
                                    log::warn!(
                                        "带库 {} 在阶段 changer_recover 写入 blocked 状态失败（原错误：{error}；FDB 错误：{fdb_err}）",
                                        self.control.serial
                                    );
                                }
                                permit.close(round);
                                runtime.block_on(self.clear_onboard_proof(a));
                                active = None;
                                self.event(ExecEvent::Lost {
                                    round,
                                    reason: error.to_string(),
                                });
                            }
                        }
                    }
                }
                Ok(ExecRequest::Stop { round, .. }) => {
                    if active
                        .as_ref()
                        .is_some_and(|a| round.is_none_or(|r| r == a.claim.round))
                        && let (Some(a), Some(permit)) = (active.take(), permission.as_ref())
                    {
                        runtime.block_on(super::drive::stop_with_quiescence(
                            &self.control,
                            &self.control.serial,
                            a.claim,
                            &a.device,
                            permit,
                            round.is_none(),
                        ));
                        runtime.block_on(self.clear_onboard_proof(&a));
                    }
                }
                Ok(ExecRequest::Shutdown { done }) => break done,
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if last_release_check.elapsed() >= Duration::from_secs(1)
                        && active
                            .as_ref()
                            .and_then(|a| onboard_check_wait(a, Instant::now()))
                            .is_none()
                    {
                        continue;
                    }
                    if let (Some(a), Some(permit)) = (active.as_mut(), permission.as_deref())
                        && permit.allows(a.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.tick(a, permit))
                    {
                        if a.retry_fc_inventory {
                            let round = a.claim.round;
                            permit.close(round);
                            self.event(ExecEvent::FenceFailed {
                                round,
                                auto_fc_resume: true,
                                reason: error.to_string(),
                            });
                            runtime.block_on(self.clear_onboard_proof(a));
                            active = None;
                        } else if reservation::ownership_lost(&error) {
                            let round = a.claim.round;
                            permit.close(round);
                            runtime.block_on(self.clear_onboard_proof(a));
                            active = None;
                            self.event(ExecEvent::Lost {
                                round,
                                reason: error.to_string(),
                            });
                        } else {
                            log::warn!("带库 {} 机械手检查未完成：{error}", self.control.serial);
                        }
                    }
                }
                _ => {}
            }
        };
        if let (Some(a), Some(permit)) = (active.take(), permission.as_deref()) {
            runtime.block_on(super::drive::stop_with_quiescence(
                &self.control,
                &self.control.serial,
                a.claim,
                &a.device,
                permit,
                shutdown.is_some(),
            ));
            runtime.block_on(self.clear_onboard_proof(&a));
        }
        drop(probe);
        if let Some(done) = shutdown {
            let _ = done.send(());
        }
    }
}

fn accessible(row: &ElementStatus) -> bool {
    row.accessible == Some(true) && !row.exception && !row.disabled
}

fn unique_cartridge<'a>(
    inventory: &'a [ElementStatus],
    barcode: &str,
) -> Option<&'a ElementStatus> {
    let mut rows = inventory
        .iter()
        .filter(|r| r.full && r.volume_tag.as_deref() == Some(barcode));
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

fn unique_drive<'a>(inventory: &'a [ElementStatus], serial: &str) -> Option<&'a ElementStatus> {
    let mut rows = inventory
        .iter()
        .filter(|r| r.drive_serial() == Some(serial));
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

fn matches_inventory(
    device: &dyn ScsiTransport,
    inventory: &[ElementStatus],
    barcode: &str,
    plan: &RecallPlan,
    moved: bool,
) -> bool {
    // Accepted can outlive the changer that confirmed the eviction.
    // Verify both cartridges in this snapshot before the second MOVE.
    if !moved
        && plan.eviction.is_some()
        && !matches_eviction(device, inventory, plan, EvictionPosition::Home)
    {
        return false;
    }
    let source = inventory
        .iter()
        .find(|row| row.address == plan.source && row.element_type == ElementType::Storage);
    let destination =
        unique_drive(inventory, &plan.drive).filter(|row| row.address == plan.destination);
    let loaded_address = if moved { plan.destination } else { plan.source };
    source.is_some_and(|r| accessible(r) && r.full != moved)
        && destination.is_some_and(|r| {
            !r.exception
                && !r.disabled
                && (moved || accessible(r))
                && r.full == moved
                && (!moved || r.source_address.is_none_or(|home| home == plan.source))
        })
        && unique_cartridge(inventory, barcode).is_some_and(|r| r.address == loaded_address)
}

pub(super) async fn verify_rejected_inventory(
    control: &DeviceCatalog,
    claim: DeviceClaim,
    device: &dyn ScsiTransport,
    recall: &DriveRecall,
) -> Result<()> {
    let RecallPhase::Unthreading { plan } = &recall.phase else {
        return Err(unavailable("退带拒绝缺少原意图"));
    };
    let version = control
        .catalog
        .refresh_rejected_recall_inventory(&control.serial, control.route, claim, recall, None)
        .await
        .map_err(catalog)?;
    reservation::verify_holder(device, claim.reservation())?;
    let revision = device.changer_inventory_revision();
    let mut robot = MediumChanger::new(device);
    let map = robot.load_address_map()?.clone();
    let inventory = robot.read_all_status()?;
    if plan.eviction.as_ref().is_none_or(|old| old.map != map)
        || !matches_eviction(device, &inventory, plan, EvictionPosition::Threaded)
    {
        return Err(unavailable("召回退带拒绝后原装载或归槽位置待核验"));
    }
    reservation::verify_holder_without_ua_retry(device, claim.reservation())?;
    if device.changer_inventory_revision() != revision {
        return Err(unavailable("退带拒绝核验期间库存已变化"));
    }
    control
        .catalog
        .refresh_rejected_recall_inventory(
            &control.serial,
            control.route,
            claim,
            recall,
            Some((version, revision)),
        )
        .await
        .map(|_| ())
        .map_err(catalog)
}

#[derive(Clone, Copy, PartialEq)]
enum EvictionPosition {
    Threaded,
    Unthreaded,
    Home,
}

fn matches_eviction(
    device: &dyn ScsiTransport,
    inventory: &[ElementStatus],
    plan: &RecallPlan,
    position: EvictionPosition,
) -> bool {
    let returned = position == EvictionPosition::Home;
    let Some(old) = &plan.eviction else {
        return false;
    };
    let home = inventory
        .iter()
        .find(|r| r.address == old.home && r.element_type == ElementType::Storage);
    let drive = unique_drive(inventory, &plan.drive).filter(|row| row.address == plan.destination);
    let loaded_address = if returned { old.home } else { plan.destination };
    home.is_some_and(|r| accessible(r) && r.full == returned)
        && drive.is_some_and(|r| {
            // A refused UNLOAD leaves a threaded cartridge. The drive
            // independently proves readiness and reads the label.
            !r.exception
                && !r.disabled
                && r.accessible == Some(position != EvictionPosition::Threaded)
                && r.full != returned
                && (returned || r.source_address.is_none_or(|address| address == old.home))
        })
        && unique_cartridge(inventory, &old.barcode).is_some_and(|r| r.address == loaded_address)
        && old
            .media_identity
            .is_none_or(|id| device.element_media_identity(loaded_address) == Some(id))
}

#[test]
fn accepted_recall_rechecks_the_evicted_cartridge_before_loading() {
    use super::drive::offline_return::Response;
    use uuid::Uuid;
    let (map, mut rows) = super::executor::test_inventory();
    let id = Uuid::new_v4();
    let home = map.storage_start;
    let plan: RecallPlan = serde_json::from_value(serde_json::json!({
        "drive":"SIMDRV0000","claim":{"node":1,"round":1},"density":1,
        "source":home+1,"destination":map.dt_start,
        "eviction":{"volume":Uuid::new_v4(),"pool":Uuid::new_v4(),
        "barcode":"TEST01L8","home":home,"map":map,"media_identity":id}
    }))
    .unwrap();
    let source = rows.iter_mut().find(|r| r.address == home + 1).unwrap();
    source.full = true;
    source.volume_tag = Some("T002L8".into());
    for identity in [Some(id), None, Some(Uuid::new_v4())] {
        let device = Response::medium(identity.map(|i| (home, i)));
        assert_eq!(
            matches_inventory(&device, &rows, "T002L8", &plan, false),
            identity == Some(id)
        );
    }
    let slot = rows.iter_mut().find(|r| r.address == home).unwrap();
    slot.full = false;
    slot.volume_tag = None;
    assert!(!matches_inventory(
        &Response::medium(Some((home, id))),
        &rows,
        "T002L8",
        &plan,
        false
    ));
    for address in [home, home + 1] {
        let drive = rows.iter_mut().find(|r| r.address == map.dt_start).unwrap();
        drive.source_address = Some(address);
        drive.full = true;
        drive.volume_tag = Some("TEST01L8".into());
        assert_eq!(
            matches_eviction(
                &Response::medium(Some((map.dt_start, id))),
                &rows,
                &plan,
                EvictionPosition::Unthreaded
            ),
            address == home
        );
    }
}

#[cfg(test)]
mod onboard_tests {
    use super::*;
    use crate::daemon::multilib::LibraryConfig;
    use crate::managed_catalog::{LibraryOnboardInput, LibraryOnboardOutcome, ManagedCatalog};
    use crate::scsi::{
        onboarding_test_fixture::SimLibrary,
        reservation::onboard_pr_fixture::{PrRead, ReadFault},
    };
    use uuid::Uuid;

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手与驱动器"]
    async fn successor_settles_original_recall_while_library_release_drains() {
        Box::pin(exercise_release_and_reload(false, false, false, false)).await;
    }
    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手与驱动器"]
    async fn release_proof_with_unknown_device_response_blocks_the_same_claim() {
        Box::pin(exercise_release_and_reload(false, false, false, true)).await;
    }
    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，模拟设备"]
    async fn reload_lost_register_reply_fences_successor_even_without_a_holder() {
        Box::pin(exercise_release_and_reload(true, false, false, false)).await;
    }
    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟设备"]
    async fn reload_lost_authority_after_reserve_cannot_publish() {
        Box::pin(exercise_release_and_reload(false, true, false, false)).await;
    }
    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟机械手，执行中触发 88h 超时"]
    async fn same_node_rechecks_interrupted_recall_without_repeating_move() {
        Box::pin(exercise_release_and_reload(false, false, true, false)).await;
    }
    async fn exercise_release_and_reload(
        register_took_effect: bool,
        lost_after_reserve: bool,
        same_node: bool,
        release_proof_fault: bool,
    ) {
        use crate::logical_library::{CreateLogicalLibrary, LogicalLibraryResources};
        use crate::managed_catalog::{
            DriveReadOwner, LibraryHandoffPhase, LogicalLibraryCreation, PoolRecord,
        };
        use crate::scsi::onboarding_test_fixture::SimCartridge;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let namespace = Uuid::new_v4();
        let serial = format!("DRAIN-{namespace}");
        let drive = format!("DRV-{serial}");
        let route = catalog
            .onboard_test_library_with_drives(&serial, namespace, &[&drive])
            .await
            .unwrap();
        let mut worker = Worker {
            control: DeviceCatalog {
                catalog: catalog.clone(),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            drives: vec![drive.clone()],
            node: 1,
            events: mpsc::channel().0,
            writable: false,
            local_placement: false,
            shared_ie: None,
            drive_statuses: Vec::new(),
        };
        let devices = SimLibrary::with_serials(&serial, worker.drives.clone(), 8, 1);
        devices.enable_changer_pr();
        let open = |node| {
            let devices = devices.clone();
            move || Ok(Box::new(devices.changer_as(node)) as Box<dyn ScsiTransport + Send>)
        };
        let permit = Arc::new(Permission::default());
        let deadline = Instant::now() + Duration::from_secs(25);
        assert!(permit.renew(1, Phase::Fencing, deadline));
        let mut original = worker.fence(1, &permit, &open(1)).await.unwrap();
        assert!(permit.renew(1, Phase::Execution, deadline));
        worker.recover(&mut original, &permit).await.unwrap();
        if same_node {
            probe::recovery_tests::track_activity(&permit);
        }
        assert!(permit.renew(1, Phase::Serving, deadline));

        let data_lun = devices.drive_as(0, 1);
        let claim = original.claim;
        let before = reservation::read_handoff_status(&data_lun).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&serial, route, &drive, claim, &before)
            .await
            .unwrap();
        assert!(matches!(
            super::super::device_handoff::fence_after_intent(
                &worker.control,
                &drive,
                &data_lun,
                claim,
                plan,
                &before,
            )
            .unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        catalog
            .begin_drive_read_recovery(&serial, route, &drive, claim)
            .await
            .unwrap();
        catalog
            .confirm_idle_read_drive(&serial, route, &drive, claim, (1, 0))
            .await
            .unwrap();

        let map = MediumChanger::new(&original.device)
            .load_address_map()
            .unwrap()
            .clone();
        worker
            .refresh_inventory(&mut original, &permit)
            .await
            .unwrap();
        let logical = Uuid::new_v4();
        assert!(matches!(
            catalog
                .create_logical_library(
                    &serial,
                    route,
                    None,
                    CreateLogicalLibrary {
                        version: 1,
                        id: logical,
                        name: "drain".into(),
                        resources: LogicalLibraryResources {
                            drives: vec![drive.clone()],
                            storage_slots: vec![map.storage_start],
                            ie_slots: vec![],
                        },
                    }
                )
                .await
                .unwrap(),
            LogicalLibraryCreation::Created(_)
        ));
        devices
            .insert_cartridge(SimCartridge::blank("T002L8", 1024 * 1024), 0)
            .unwrap();
        let pool = Uuid::new_v4();
        let volume = Uuid::new_v4();
        catalog
            .create_drive_admin_pool(
                &serial,
                route,
                Some(logical),
                &PoolRecord {
                    id: pool,
                    library_serial: serial.clone(),
                    name: "drain-recall".into(),
                    file_limit: 1,
                    created_at_millis: 1,
                    policy: Default::default(),
                    revision: 1,
                },
            )
            .await
            .unwrap();
        let (recall, _) = catalog
            .request_recall_fixture(&serial, route, pool, volume)
            .await;
        let plan = RecallPlan {
            drive: drive.clone(),
            claim,
            density: 1,
            source: map.storage_start,
            destination: map.dt_start,
            eviction: None,
            eviction_only: false,
        };
        let offered = RecallPhase::Offered { plan: plan.clone() };
        assert!(
            catalog
                .advance_drive_recall(&serial, route, claim, &recall, &offered)
                .await
                .unwrap()
        );
        let recall = catalog
            .pending_drive_recall(&serial, route)
            .await
            .unwrap()
            .unwrap();
        assert!(
            catalog
                .advance_drive_recall(
                    &serial,
                    route,
                    claim,
                    &recall,
                    &RecallPhase::Accepted { plan: plan.clone() }
                )
                .await
                .unwrap()
        );
        if same_node {
            Box::pin(probe::recovery_tests::recheck_recall(
                &worker, original, permit, devices,
            ))
            .await;
            return;
        }
        worker.tick(&mut original, &permit).await.unwrap();
        assert_eq!(devices.move_commands(), 1);
        assert_eq!(devices.loaded_barcode(0).as_deref(), Some("T002L8"));
        let moving = catalog
            .pending_drive_recall(&serial, route)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            moving.phase,
            RecallPhase::Moving {
                plan: plan.clone(),
                changer: claim
            }
        );

        // A MOVE in this round has completed physically, but no clean stop
        // proof exists. A new successful INQUIRY cannot authorize local rekey.
        assert!(
            catalog
                .changer_reentry_blocked(&serial, route, claim)
                .await
                .unwrap()
        );
        let release = Uuid::new_v4();
        assert!(matches!(
            catalog.begin_drive_ha_release(&serial, route, release).await,
            Err(error) if matches!(error.domain(), CatalogError::LibraryHandoffBusy(ids) if ids.contains(&moving.id))
        ));
        assert!(
            catalog
                .library_handoff(&serial, route, Some(release))
                .await
                .unwrap()
                .is_none()
        );
        catalog.drive_ha_admitting(&serial, route).await.unwrap();

        permit.close(1);
        worker.node = 2;
        assert!(permit.renew(2, Phase::Fencing, deadline));
        let mut successor = worker.fence(2, &permit, &open(2)).await.unwrap();
        assert!(permit.renew(2, Phase::Execution, deadline));
        worker.recover(&mut successor, &permit).await.unwrap();
        assert!(
            !catalog
                .changer_reentry_blocked(&serial, route, claim)
                .await
                .unwrap()
        );
        assert!(permit.renew(2, Phase::Serving, deadline));
        worker.tick(&mut successor, &permit).await.unwrap();
        assert_eq!(devices.move_commands(), 1);
        let moved = catalog
            .pending_drive_recall(&serial, route)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved.id, moving.id);
        assert_eq!(
            moved.phase,
            RecallPhase::Moved {
                plan,
                changer: claim
            }
        );
        catalog
            .publish_recalled_drive(
                &serial,
                route,
                &DriveReadOwner {
                    drive: drive.clone(),
                    claim,
                    volume,
                },
            )
            .await
            .unwrap();

        use crate::ltfs::{
            mkltfs::{MkltfsOptions, mkltfs},
            volume::LtfsVolume,
        };
        crate::tape::commands::TapeDrive::new(&data_lun)
            .load()
            .unwrap();
        mkltfs(
            &data_lun,
            &MkltfsOptions {
                volume_id: "T002L8".into(),
                volume_uuid: Some(volume),
                ..Default::default()
            },
        )
        .unwrap();
        let mut media = LtfsVolume::mount(&data_lun).unwrap();
        media.set_reservation_guard(Some(claim.reservation()));
        media
            .append_bytes("/before-release", b"committed on DP")
            .unwrap();
        media.sync().unwrap();
        let stale = devices.cartridge("T002L8").unwrap();
        media.commit().unwrap();
        let expected = media.verified_committed_index_construct().unwrap();
        catalog.fixture_release_index(&serial, expected).await;
        drop(media);
        let synced = devices.cartridge("T002L8").unwrap();

        let observation = catalog
            .begin_changer_inventory_observation(&serial, route, successor.claim)
            .await
            .unwrap()
            .expect("当前机械手允许后台库存读取");
        let rejected = catalog
            .begin_drive_ha_release(&serial, route, release)
            .await;
        assert!(
            matches!(&rejected, Err(error) if matches!(error.domain(), CatalogError::LibraryHandoffBusy(_))),
            "{rejected:?}"
        );
        assert!(
            catalog
                .library_handoff(&serial, route, Some(release))
                .await
                .unwrap()
                .is_none()
        );
        catalog
            .finish_release_read_activity(&observation)
            .await
            .unwrap();
        catalog
            .begin_drive_ha_release(&serial, route, release)
            .await
            .unwrap();

        let index = crate::managed_catalog::ActiveIndexIdentity::from(expected);
        let writer = catalog
            .bind_volume_writer(
                &serial,
                route,
                &DriveReadOwner {
                    drive: drive.clone(),
                    claim,
                    volume,
                },
            )
            .await
            .unwrap();
        assert!(
            catalog
                .verify_acquired_drive_volume(&serial, route, writer, index, true)
                .await
                .is_err(),
            "尚未封存的交还不能恢复写驱"
        );

        use super::super::device_handoff::poll_release;
        assert!(
            catalog
                .require_offline_drive_release_drained(&serial, route, release)
                .await
                .is_err(),
            "离线补证不能绕过原介质封存"
        );
        assert!(
            !poll_release(
                &worker.control,
                &serial,
                Some((successor.claim, &successor.device)),
                None,
                &open(2),
            )
            .await
            .unwrap(),
            "首次轮询只封存原装载范围"
        );
        assert!(
            !poll_release(
                &worker.control,
                &serial,
                Some((successor.claim, &successor.device)),
                None,
                &open(2),
            )
            .await
            .unwrap(),
            "驱动器未提交索引证明时不能释放机械手"
        );
        assert!(
            catalog
                .verify_acquired_drive_volume(&serial, route, writer, index, true)
                .await
                .unwrap(),
            "交还接任必须能核对已封存卷的原 DP 索引"
        );
        let mut conflicting = index;
        conflicting.sha256[0] ^= 1;
        for (observed, complete) in [(index, false), (conflicting, true)] {
            assert!(
                !catalog
                    .verify_acquired_drive_volume(&serial, route, writer, observed, complete)
                    .await
                    .unwrap(),
                "不能恢复位置不完整或索引身份不同的卷"
            );
        }
        let open_drive = || Ok(Box::new(devices.drive_as(0, 1)) as Box<dyn ScsiTransport + Send>);
        if release_proof_fault {
            use crate::scsi::{
                cdb::opcode,
                onboarding_test_fixture::{Fault, FaultAction},
            };
            data_lun.inject(Fault {
                opcode: opcode::READ_6,
                action: FaultAction::HostError(0x03),
                after: 0,
                remaining: 1,
            });
            assert!(
                poll_release(
                    &worker.control,
                    &drive,
                    Some((claim, &data_lun)),
                    Some(std::env::temp_dir().as_path()),
                    &open_drive,
                )
                .await
                .is_err()
            );
            assert!(
                catalog
                    .require_offline_drive_release_drained(&serial, route, release)
                    .await
                    .is_err(),
                "索引观测失败不能放行设备释放"
            );
            let before = data_lun.command_log().len();
            assert!(
                poll_release(
                    &worker.control,
                    &drive,
                    Some((claim, &data_lun)),
                    Some(std::env::temp_dir().as_path()),
                    &open_drive,
                )
                .await
                .is_err()
            );
            assert_eq!(data_lun.command_log().len(), before);
            reservation::verify_holder(&data_lun, claim.reservation()).unwrap();
            return;
        }
        if !register_took_effect && !lost_after_reserve {
            assert!(devices.with_cartridge_mut("T002L8", |media| *media = stale));
            assert!(
                poll_release(
                    &worker.control,
                    &drive,
                    Some((claim, &data_lun)),
                    Some(std::env::temp_dir().as_path()),
                    &open_drive,
                )
                .await
                .is_err()
            );
            reservation::verify_holder(&data_lun, claim.reservation()).unwrap();
            reservation::verify_holder(&successor.device, successor.claim.reservation()).unwrap();
            assert!(devices.with_cartridge_mut("T002L8", |media| *media = synced));
        }
        assert!(
            !poll_release(
                &worker.control,
                &drive,
                Some((claim, &data_lun)),
                Some(std::env::temp_dir().as_path()),
                &open_drive,
            )
            .await
            .unwrap(),
            "封存同代 DP/IP Full 后才能释放 PR"
        );
        assert!(
            poll_release(
                &worker.control,
                &serial,
                Some((successor.claim, &successor.device)),
                None,
                &open(2),
            )
            .await
            .unwrap()
        );
        catalog
            .require_offline_drive_release_drained(&serial, route, release)
            .await
            .unwrap();
        assert!(super::super::executor::require_handoff_released(&data_lun).is_err());
        if !register_took_effect && !lost_after_reserve {
            use crate::scsi::{
                cdb::opcode,
                onboarding_test_fixture::{Fault, FaultAction},
            };
            data_lun.inject(Fault {
                opcode: opcode::PERSISTENT_RESERVE_OUT,
                action: FaultAction::HostError(0x03),
                after: 1,
                remaining: 1,
            });
            assert!(
                poll_release(
                    &worker.control,
                    &drive,
                    Some((claim, &data_lun)),
                    None,
                    &open_drive
                )
                .await
                .is_err_and(|error| reservation::ownership_lost(&error))
            );
            let partial = reservation::read_handoff_status(&data_lun).unwrap();
            assert!(partial.holder.is_none());
            assert!(partial.keys.contains(&claim.reservation().0));
            let before = data_lun.command_log().len();
            assert!(
                !poll_release(&worker.control, &drive, None, None, &open_drive)
                    .await
                    .unwrap()
            );
            assert!(!data_lun.command_log()[before..].contains(&opcode::PERSISTENT_RESERVE_OUT));
            // Supply the device outcome independently of the release actor.
            reservation::clear_reload_registration(&data_lun, claim.reservation()).unwrap();
            // Lose the FDB confirmation after both PR commands have completed.
            // A successor must not dispatch or publish the original command.
            assert!(
                !poll_release(&worker.control, &drive, None, None, &open_drive)
                    .await
                    .unwrap()
            );
            assert_eq!(
                catalog
                    .library_handoff(&serial, route, Some(release))
                    .await
                    .unwrap()
                    .unwrap()
                    .phase,
                LibraryHandoffPhase::Releasing
            );
            let original = catalog
                .library_handoff(&serial, route, Some(release))
                .await
                .unwrap()
                .unwrap();
            let before_observation = data_lun.command_log().len();
            let proof = reservation::read_handoff_status(&data_lun).unwrap();
            assert!(proof.keys.is_empty() && proof.holder.is_none());
            let proof = reservation::read_handoff_status(&successor.device).unwrap();
            assert!(proof.keys.is_empty() && proof.holder.is_none());
            let completed = catalog
                .complete_offline_drive_release(route, &original, &original.devices)
                .await
                .unwrap();
            assert_eq!(completed.operation, release);
            assert!(
                !data_lun.command_log()[before_observation..]
                    .contains(&opcode::PERSISTENT_RESERVE_OUT)
            );
        } else {
            assert!(
                poll_release(
                    &worker.control,
                    &drive,
                    Some((claim, &data_lun)),
                    Some(std::env::temp_dir().as_path()),
                    &open_drive
                )
                .await
                .unwrap()
            );
        }
        assert_eq!(
            catalog
                .library_handoff(&serial, route, Some(release))
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryHandoffPhase::Released
        );
        assert_eq!(devices.move_commands(), 1);
        use super::super::device_handoff::fence_acquire;
        use crate::scsi::{
            device::ScsiResult,
            transport::{FcTargetPort, ScsiWriteDispatch},
        };
        enum Visibility {
            Conflict,
            LoseReserveReply,
            LoseOnRead(std::cell::Cell<bool>),
            Full,
            Hidden,
            InvalidRtpi,
        }
        struct Refuse<'a>(&'a dyn ScsiTransport, Option<&'a dyn Fn()>, Visibility);
        impl ScsiTransport for Refuse<'_> {
            fn identity(&self) -> &str {
                self.0.identity()
            }
            fn pr_initiator_port(&self) -> Option<u64> {
                if matches!(self.2, Visibility::Hidden) {
                    None
                } else {
                    self.0.pr_initiator_port()
                }
            }
            fn pr_target_port(&self) -> Option<FcTargetPort> {
                match self.2 {
                    Visibility::Hidden => None,
                    Visibility::Conflict
                    | Visibility::LoseReserveReply
                    | Visibility::LoseOnRead(_)
                    | Visibility::Full => self.0.pr_target_port(),
                    Visibility::InvalidRtpi => Some(FcTargetPort {
                        relative_id: Some(0),
                        ..self.0.pr_target_port()?
                    }),
                }
            }
            fn execute_read(&self, c: &[u8], buf: &mut [u8], t: u32) -> Result<ScsiResult> {
                if let Visibility::LoseOnRead(flag) = &self.2
                    && flag.replace(false)
                {
                    return Err(crate::error::TapeError::OwnershipLost {
                        device: self.identity().into(),
                        detail: "reserve readback".into(),
                    });
                }
                self.0.execute_read(c, buf, t)
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                Err(unavailable("模拟许可撤销"))
            }
            fn execute_write_with_dispatch(
                &self,
                c: &[u8],
                buf: &[u8],
                t: u32,
            ) -> ScsiWriteDispatch {
                if matches!(self.2, Visibility::Conflict) {
                    return ScsiWriteDispatch::Dispatched(Err(
                        crate::error::TapeError::ReservationConflict {
                            device: self.identity().into(),
                        },
                    ));
                }
                if let Visibility::LoseOnRead(flag) = &self.2 {
                    let reply = self.0.execute_write(c, buf, t).unwrap();
                    flag.set(c[1] & 31 == 1);
                    return ScsiWriteDispatch::Dispatched(Ok(reply));
                }
                if matches!(self.2, Visibility::LoseReserveReply) {
                    let reply = self.0.execute_write(c, buf, t).unwrap();
                    if c[1] & 31 == 1 {
                        return ScsiWriteDispatch::Dispatched(Err(unavailable(
                            "模拟 RESERVE 成功后丢失回执",
                        )));
                    }
                    return ScsiWriteDispatch::Dispatched(Ok(reply));
                }
                if let Some(before_refusal) = self.1 {
                    before_refusal();
                    ScsiWriteDispatch::NotDispatched(unavailable("模拟许可撤销"))
                } else {
                    ScsiWriteDispatch::Dispatched(self.execute_write(c, buf, t))
                }
            }
        }
        let acquire = Uuid::new_v4();
        catalog
            .begin_library_acquire(&serial, route, acquire, release)
            .await
            .unwrap();
        let device = devices.changer_as(2);
        let next = DeviceClaim {
            node: 2,
            round: 100,
        };
        let another = DeviceClaim {
            node: 3,
            round: 101,
        };
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
        device.inject(Fault {
            opcode: crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x28,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        assert!(
            fence_acquire(&worker.control, &serial, &device, next)
                .await
                .is_err()
        );
        catalog
            .begin_library_acquire(&serial, route, acquire, release)
            .await
            .unwrap();
        assert!(matches!(
            catalog
                .device_acquire_work(&serial, route, &serial)
                .await
                .unwrap(),
            Some((crate::managed_catalog::DeviceAcquireWork::Waiting(_), _))
        ));
        assert!(
            fence_acquire(
                &worker.control,
                &serial,
                &Refuse(&device, None, Visibility::Conflict),
                next
            )
            .await
            .is_err()
        );
        catalog
            .begin_library_acquire(&serial, route, acquire, release)
            .await
            .unwrap();
        assert!(
            matches!(
                catalog
                    .device_acquire_work(&serial, route, &serial)
                    .await
                    .unwrap(),
                Some((crate::managed_catalog::DeviceAcquireWork::Waiting(_), _))
            ),
            "REGISTER reservation conflict must not latch Issued"
        );
        let attempted = std::cell::Cell::new(false);
        let mark = || attempted.set(true);
        assert!(
            fence_acquire(
                &worker.control,
                &serial,
                &Refuse(&device, Some(&mark), Visibility::Hidden),
                next
            )
            .await
            .is_err()
        );
        let competing = || {
            assert!(
                futures_executor::block_on(fence_acquire(
                    &worker.control,
                    &serial,
                    &devices.changer_as(3),
                    another
                ))
                .is_err()
            );
            assert_eq!(
                futures_executor::block_on(catalog.library_handoff(&serial, route, Some(acquire)))
                    .unwrap()
                    .unwrap()
                    .phase,
                LibraryHandoffPhase::Blocked
            );
        };
        {
            assert!(
                fence_acquire(
                    &worker.control,
                    &serial,
                    &Refuse(&device, Some(&competing), Visibility::Full),
                    next
                )
                .await
                .is_err()
            );
            assert_eq!(
                (
                    attempted.get(),
                    catalog
                        .library_handoff(&serial, route, Some(acquire))
                        .await
                        .unwrap()
                        .unwrap()
                        .phase
                ),
                (false, LibraryHandoffPhase::Acquiring)
            );
        }
        if lost_after_reserve {
            let outcome = fence_acquire(
                &worker.control,
                &serial,
                &Refuse(
                    &devices.changer_as(3),
                    None,
                    Visibility::LoseOnRead(std::cell::Cell::new(false)),
                ),
                another,
            )
            .await;
            assert!(
                matches!(&outcome,Err(e) if reservation::ownership_lost(e)),
                "{outcome:?}"
            );
            assert!(
                matches!(catalog.device_acquire_work(&serial,route,&serial).await.unwrap(),Some((crate::managed_catalog::DeviceAcquireWork::Issued(id,owner),_)) if id==acquire && owner==another)
            );
            return;
        }
        assert_eq!(
            fence_acquire(
                &worker.control,
                &serial,
                &Refuse(&devices.changer_as(3), None, Visibility::LoseReserveReply),
                another
            )
            .await
            .unwrap(),
            Some(acquire)
        );
        // Lose actual majority permission after REGISTER. No subsequent PR IN
        // can run on the expired grant, even to settle this attempt.
        if register_took_effect {
            use super::super::device_handoff::permit_fixture::CutPermit;
            use crate::daemon::permission::GuardedTransport;
            use std::sync::atomic::{AtomicUsize, Ordering};
            let writes = Arc::new(AtomicUsize::new(0));
            let permit = Arc::new(Permission::default());
            assert!(permit.renew(
                next.round,
                Phase::Fencing,
                Instant::now() + Duration::from_secs(15)
            ));
            let guarded = GuardedTransport::new(
                Box::new(CutPermit {
                    io: devices.drive_as(0, 2),
                    permit: permit.clone(),
                    round: next.round,
                    before_dispatch: false,
                    close_after_dispatch: true,
                    after_unit_attention: false,
                    writes: writes.clone(),
                }),
                permit.clone(),
                next.round,
            );
            assert!(
                fence_acquire(&worker.control, &drive, &guarded, next)
                    .await
                    .is_err()
            );
            assert!(!permit.allows(next.round, Phase::Fencing));
            assert_eq!(writes.load(Ordering::Relaxed), 1);
        } else {
            assert!(
                fence_acquire(
                    &worker.control,
                    &drive,
                    &Refuse(&data_lun, None, Visibility::Full),
                    next
                )
                .await
                .is_err()
            );
        }
        assert_eq!(
            catalog
                .begin_library_acquire(&serial, route, acquire, release)
                .await
                .unwrap()
                .phase,
            LibraryHandoffPhase::Acquiring
        );
        let incomplete = devices.drive_as(0, 3);
        assert!(
            fence_acquire(
                &worker.control,
                &drive,
                &Refuse(&incomplete, Some(&mark), Visibility::InvalidRtpi),
                another
            )
            .await
            .is_err()
        );
        assert!(!attempted.get());
        assert_eq!(
            catalog
                .library_handoff(&serial, route, Some(acquire))
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryHandoffPhase::Blocked
        );
        assert!(
            matches!(catalog.device_acquire_work(&serial,route,&drive).await.unwrap(),Some((crate::managed_catalog::DeviceAcquireWork::Issued(id, original),_)) if id==acquire && original==next)
        );
        assert!(
            fence_acquire(&worker.control, &drive, &devices.drive_as(0, 3), another)
                .await
                .is_err()
        );
        let after = reservation::read_handoff_status(&data_lun).unwrap();
        assert_eq!(after.holder, None);
        assert_eq!(
            after.keys,
            if register_took_effect {
                vec![next.reservation().0]
            } else {
                vec![]
            }
        );
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手与驱动器"]
    async fn invalid_pr_reads_during_final_onboard_check_block_then_recover_original_operation() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = Arc::new(ManagedCatalog::open(Some(&cluster)).unwrap());
        let namespace = Uuid::new_v4();
        let serial = format!("PR-CHECK-{namespace}");
        let drive = format!("DRV-{namespace}");
        let drives = vec![drive.clone()];
        let LibraryOnboardOutcome::Admitted { route, .. } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                namespace,
                changer_serial: serial.clone(),
                drive_serials: drives.clone(),
                name: None,
                changer_target_port: None,
                auto_resume: Some(true),
                requested_changer_target_port: None,
            })
            .await
            .unwrap()
        else {
            panic!("模拟带库应成功登记");
        };
        catalog
            .confirm_onboard_raft_registration(&LibraryConfig {
                changer_serial: serial.clone(),
                changer_target_port: None,
                drive_serials: drives.clone(),
            })
            .await
            .unwrap();
        let permit = Arc::new(Permission::default());
        let deadline = Instant::now() + Duration::from_secs(25);
        assert!(permit.renew(1, Phase::Fencing, deadline));
        let worker = Worker {
            control: DeviceCatalog {
                catalog: catalog.clone(),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            drives: drives.clone(),
            node: 1,
            events: mpsc::channel().0,
            writable: false,
            local_placement: false,
            shared_ie: None,
            drive_statuses: vec![Arc::new(Mutex::new(RaftNodeStatus::default()))],
        };
        let devices = SimLibrary::with_serials(serial.clone(), drives, 8, 1);
        devices.enable_changer_pr();
        let fault = Arc::new(Mutex::new(None));
        let open = {
            let devices = devices.clone();
            let fault = fault.clone();
            move || {
                Ok(Box::new(PrRead(devices.changer_as(1), fault.clone()))
                    as Box<dyn ScsiTransport + Send>)
            }
        };
        let mut active = worker.fence(1, &permit, &open).await.unwrap();
        assert!(permit.renew(1, Phase::Execution, deadline));
        worker.recover(&mut active, &permit).await.unwrap();
        assert!(permit.renew(1, Phase::Serving, deadline));
        worker
            .refresh_inventory(&mut active, &permit)
            .await
            .unwrap();
        assert!(active.onboard_inventory_ready);
        let data_lun = devices.drive_as(0, 1);
        let claim = active.claim;
        let before = reservation::read_handoff_status(&data_lun).unwrap();
        let plan = catalog
            .begin_drive_read_fence(&serial, route, &drive, claim, &before)
            .await
            .unwrap();
        assert!(matches!(
            super::super::device_handoff::fence_after_intent(
                &worker.control,
                &drive,
                &data_lun,
                claim,
                plan,
                &before,
            )
            .unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        catalog
            .begin_drive_read_recovery(&serial, route, &drive, claim)
            .await
            .unwrap();
        catalog
            .confirm_idle_read_drive(&serial, route, &drive, claim, (0, 0))
            .await
            .unwrap();
        let wait_for_resume = || async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !catalog
                    .may_advance_onboard_device(&serial, &serial)
                    .await
                    .unwrap()
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("纳管自动续跑退避未结束");
        };
        for fault_mode in [
            ReadFault::TruncatedKeys,
            ReadFault::ChangedGeneration,
            ReadFault::ExtraRegistration,
            ReadFault::NonLuScope,
        ] {
            wait_for_resume().await;
            worker
                .record_missed_onboard_check(&mut active, &permit, ONBOARD_PROOF_TIMEOUT)
                .await;
            worker
                .check_onboard_devices(&mut active, &permit)
                .await
                .unwrap();
            let (check, _) = active.onboard_check.unwrap();
            // Make the changer check the last barrier. If it accepts the
            // malformed snapshot then every other proof is already present.
            assert!(
                catalog
                    .publish_onboard_drive_proof(&serial, &drive, claim, check)
                    .await
                    .unwrap()
            );
            *fault.lock().unwrap() = Some(fault_mode);
            let result = worker.check_onboard_devices(&mut active, &permit).await;
            match fault_mode {
                ReadFault::TruncatedKeys => assert!(matches!(
                    result,
                    Err(crate::error::TapeError::InvalidResponse { .. })
                )),
                _ => assert!(matches!(result, Err(crate::error::TapeError::NotReady(_)))),
            }
            assert_ne!(
                catalog
                    .get_library_onboard_by_serial(&serial)
                    .await
                    .unwrap()
                    .unwrap()
                    .phase,
                LibraryOnboardPhase::Online
            );
        }
        let blocked = catalog
            .get_library_onboard_by_serial(&serial)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);
        assert!(
            blocked
                .reason
                .unwrap()
                .starts_with("onboard_changer_pr_failed:")
        );

        wait_for_resume().await;
        worker.drive_statuses[0].lock().unwrap().executor_ready = true;
        let rescan_due = Instant::now();
        active.rescan_due = rescan_due;
        worker.tick(&mut active, &permit).await.unwrap();
        let (check, deadline) = active.onboard_check.unwrap();
        assert_eq!(active.rescan_due, rescan_due);
        assert_eq!(
            onboard_check_wait(&active, deadline - Duration::from_millis(20)),
            Some(Duration::from_millis(20))
        );
        assert!(onboard_check_wait(&active, deadline).is_none());
        assert!(
            catalog
                .publish_onboard_drive_proof(&serial, &drive, claim, check)
                .await
                .unwrap()
        );
        worker.tick(&mut active, &permit).await.unwrap();
        assert_eq!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryOnboardPhase::Online
        );
    }
}
