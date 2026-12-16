//! The physical library's changer actor. It owns no data LUN.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use crate::changer::commands::MediumChanger;
use crate::changer::element::{ElementAddressMap, ElementStatus, ElementType};
use crate::error::Result;
use crate::managed_catalog::{
    CatalogError, ChangerRescanSample, DeviceClaim, DriveRecall, ManagementRequest,
    RecallCandidate, RecallCandidateKind, RecallPhase, RecallPlan,
};
use crate::scsi::reservation::{self, FenceOutcome};
use crate::scsi::transport::ScsiTransport;

use super::drive::{catalog, recall_density, unavailable};
use super::executor::management::changer_snapshot::Snapshot;
use super::executor::{DeviceCatalog, ExecEvent, ExecRequest};
use super::http::shared_ie_gateway::SharedIeGatewayConfig;
use super::multilib::{LibraryRuntime, scoped_sender};
use super::net::NodeInput;
use super::node::RaftNodeStatus;
use super::permission::{GuardedTransport, Permission, Phase};

mod assign;
mod device;
mod intake;
mod media_move;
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
    for drive in &drives {
        super::drive::scope(&control.serial, drive)?;
    }
    let id = control.serial.clone();
    let scoped = scoped_sender(id.clone(), events);
    let (exec, inbox) = mpsc::channel();
    let runtime = LibraryRuntime {
        id: id.clone(),
        group: id,
        drives: 0,
        directory_file: None,
        exec,
        status: Arc::new(Mutex::new(RaftNodeStatus::default())),
    };
    std::thread::Builder::new()
        .name(format!("ltfsd-changer-{}", runtime.id))
        .spawn(move || {
            Worker {
                control,
                drives,
                node,
                events: scoped,
                writable,
                shared_ie,
            }
            .run(Arc::new(open), inbox)
        })?;
    Ok(runtime)
}

struct Worker {
    control: DeviceCatalog,
    drives: Vec<String>,
    node: u8,
    events: mpsc::Sender<NodeInput>,
    writable: bool,
    shared_ie: Option<SharedIeGatewayConfig>,
}

struct Active {
    claim: DeviceClaim,
    reload: Option<uuid::Uuid>,
    device: GuardedTransport,
    rejection_check: Instant,
    observed_recall: Option<(uuid::Uuid, Instant)>,
    inventory_due: Instant,
    pending_inventory: Option<Snapshot>,
    rescan_due: Instant,
    pending_rescan: Option<(ManagementRequest, ChangerRescanSample)>,
    moves: media_move::MoveProgress,
    stopped_export_move: Option<shared_ie::StoppedMove<uuid::Uuid>>,
    // The Moving phase binds both command and original station lock.
    stopped_intake_move: Option<shared_ie::StoppedMove<crate::managed_catalog::IntakePhase>>,
    shared_export_due: Instant,
    expiry_due: Instant,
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
            rescan_due: Instant::now(),
            pending_rescan: None,
            moves: media_move::MoveProgress::default(),
            stopped_export_move: None,
            stopped_intake_move: None,
            shared_export_due: Instant::now(),
            expiry_due: Instant::now(),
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

#[cfg(test)]
pub(super) async fn check_single_return_identity(
    control: &DeviceCatalog,
    claim: DeviceClaim,
    sim: &crate::scsi::sim::SimLibrary,
    original: uuid::Uuid,
) {
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(30)
    ));
    let mut device = sim.changer_as(u32::from(claim.node));
    let log = Arc::new(Mutex::new(Vec::new()));
    device.share_command_log(log.clone());
    let mut active = Active::new(
        claim,
        None,
        GuardedTransport::new(Box::new(device), permit.clone(), claim.round),
    );
    let worker = Worker {
        control: control.clone(),
        drives: vec!["SIMDRV0000".into()],
        node: claim.node,
        events: mpsc::channel().0,
        writable: true,
        shared_ie: None,
    };
    let pending = async || {
        !control
            .catalog
            .pending_move_execution_fixture(control.route.route.namespace, &control.serial)
            .await
            .is_null()
    };
    for (identity, expected_drive) in [
        (uuid::Uuid::new_v4(), true),
        (original, false),
        (uuid::Uuid::new_v4(), false),
        (original, false),
    ] {
        sim.change_cartridge_identity("T001L8", identity);
        active.moves = Default::default();
        assert!(worker.poll_move(&mut active, &permit).await.unwrap());
        assert_eq!(sim.loaded_barcode(0).is_some(), expected_drive);
        assert!(pending().await);
    }
    assert!(worker.poll_move(&mut active, &permit).await.unwrap());
    assert!(!pending().await);
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|&&op| op == crate::scsi::cdb::opcode::MOVE_MEDIUM)
            .count(),
        1
    );
}

#[cfg(test)]
pub(super) async fn assert_home_wait_is_quiet(
    control: &DeviceCatalog,
    claim: DeviceClaim,
    sim: &crate::scsi::sim::SimLibrary,
) {
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(30)
    ));
    let mut device = sim.changer_as(u32::from(claim.node));
    let log = Arc::new(Mutex::new(Vec::new()));
    device.share_command_log(log.clone());
    let mut active = Active::new(
        claim,
        None,
        GuardedTransport::new(Box::new(device), permit.clone(), claim.round),
    );
    let worker = Worker {
        control: control.clone(),
        drives: vec!["SIMDRV0000".into()],
        node: claim.node,
        events: mpsc::channel().0,
        writable: true,
        shared_ie: None,
    };
    for _ in 0..3 {
        active.moves = Default::default();
        assert!(worker.poll_move(&mut active, &permit).await.unwrap());
    }
    assert!(log.lock().unwrap().is_empty(), "等待补证不应访问设备");
}

#[cfg(test)]
pub(super) async fn interrupt_intake_fixture(
    control: &DeviceCatalog,
    claim: DeviceClaim,
    config: &SharedIeGatewayConfig,
    drives: &[String],
    sim: &crate::scsi::sim::SimLibrary,
) {
    use crate::managed_catalog::IntakePhase;
    use crate::scsi::cdb::opcode;
    let permit = Arc::new(Permission::default());
    assert!(permit.renew(
        claim.round,
        Phase::Serving,
        Instant::now() + Duration::from_secs(30)
    ));
    let mut device = sim.changer_as(u32::from(claim.node));
    let log = Arc::new(Mutex::new(Vec::new()));
    device.share_command_log(log.clone());
    let mut active = Active::new(
        claim,
        None,
        GuardedTransport::new(Box::new(device), permit.clone(), claim.round),
    );
    let worker = Worker {
        control: control.clone(),
        drives: drives.to_vec(),
        node: claim.node,
        events: mpsc::channel().0,
        writable: true,
        shared_ie: Some(config.clone()),
    };
    let work = async || {
        control
            .catalog
            .ie_intake_work(control.route, &control.serial, claim)
            .await
            .unwrap()
            .unwrap()
    };
    assert!(worker.poll_ie_intake(&mut active, &permit).await.unwrap());
    log.lock().unwrap().clear();
    sim.fail_second_locked_map_read();
    {
        let mut pending = std::pin::pin!(worker.poll_ie_intake(&mut active, &permit));
        std::future::poll_fn(|cx| {
            assert!(pending.as_mut().poll(cx).is_pending());
            if log
                .lock()
                .unwrap()
                .iter()
                .filter(|&&op| op == opcode::MODE_SENSE_10)
                .count()
                >= 2
            {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
    }
    let IntakePhase::Moving { command, lock } = work().await.phase else {
        panic!("缺少已提交的 MOVE 意图")
    };
    assert!(worker.poll_ie_intake(&mut active, &permit).await.unwrap());
    assert_eq!(work().await.phase, IntakePhase::NotIssued { command, lock });
    assert!(worker.poll_ie_intake(&mut active, &permit).await.unwrap());
    assert_eq!(
        work().await.phase,
        IntakePhase::Unlocking {
            lock,
            arrived: false
        }
    );
    assert!(worker.poll_ie_intake(&mut active, &permit).await.unwrap());
    assert!(!log.lock().unwrap().contains(&opcode::MOVE_MEDIUM));
}

impl Worker {
    fn event(&self, event: ExecEvent) {
        let _ = self.events.send(NodeInput::Exec(event));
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
        let device = GuardedTransport::new(open()?, permit.clone(), round);
        let control = &self.control;
        let reload =
            super::device_handoff::fence_acquire(control, &control.serial, &device, claim).await?;
        if reload.is_none() {
            let observed = reservation::read_handoff_status(&device)?;
            let previous = control
                .catalog
                .begin_recall_changer(&control.serial, control.route, claim, &observed)
                .await
                .map_err(catalog)?;
            match reservation::fence_expected(
                &device,
                claim.reservation(),
                previous.map(DeviceClaim::reservation),
            )? {
                FenceOutcome::Fenced { .. } => {}
                FenceOutcome::Unconfirmed { reason, .. } => return Err(unavailable(reason)),
                _ => return Err(unavailable("机械手持久预留未确认")),
            }
        }
        Ok(Active::new(claim, reload, device))
    }

    async fn recover(&self, active: &mut Active, permit: &Permission) -> Result<()> {
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        if let Some(operation) = active.reload {
            let claim = active.claim;
            let control = &self.control;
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
        active.inventory_due = Instant::now() + INVENTORY_RPC_BUDGET;
        let claim = active.claim;
        let control = &self.control;
        let authorized = tokio::time::timeout_at(
            self.inventory_deadline(permit, claim.round)?,
            control
                .catalog
                .can_observe_changer_inventory(&control.serial, control.route, claim),
        )
        .await
        .map_err(|_| unavailable("机械手库存准入查询超时"))?
        .map_err(catalog)?;
        if !authorized {
            active.pending_inventory = None;
            active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
            return Ok(());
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
            active.pending_inventory = Some(self.capture_inventory(active, permit)?);
        } else {
            reservation::verify_holder(&active.device, claim.reservation())?;
        }
        let sample = active
            .pending_inventory
            .as_ref()
            .expect("captured inventory");
        let published = tokio::time::timeout_at(
            self.inventory_deadline(permit, claim.round)?,
            control.catalog.publish_changer_inventory(
                &control.serial,
                control.route,
                claim,
                &sample.observation,
                sample.element_placements.as_ref().map(|proof| &proof.slots),
                self.shared_ie
                    .as_ref()
                    .map(SharedIeGatewayConfig::inventory_policy),
            ),
        )
        .await
        .map_err(|_| unavailable("机械手库存发布回执超时"))?;
        if published
            .as_ref()
            .is_err_and(|error| matches!(error.domain(), CatalogError::Invalid(_)))
        {
            active.pending_inventory = None;
        }
        published.map_err(catalog)?;
        active.pending_inventory = None;
        active.inventory_due = Instant::now() + INVENTORY_INTERVAL;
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
        if self.shared_ie.is_some() && Instant::now() >= active.expiry_due {
            active.expiry_due = Instant::now() + Duration::from_secs(1);
            let control = &self.control;
            if let Err(error) = tokio::time::timeout(
                INVENTORY_RPC_BUDGET,
                control
                    .catalog
                    .expire_ie_waiters(control.route, &control.serial, active.claim),
            )
            .await
            .map_err(|_| unavailable("共享 I/E 等待期限检查超时"))
            .and_then(|r| r.map_err(catalog))
            {
                log::warn!("共享 I/E 等待期限检查失败，保留在途任务：{error}");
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
        reservation::verify_holder(&active.device, active.claim.reservation())?;
        let _activity = if matches!(
            recall.phase,
            RecallPhase::Accepted { .. } | RecallPhase::Unthreaded { .. }
        ) {
            Some(permit.begin_device_activity(active.claim.round)?)
        } else {
            None
        };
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
                    robot.move_medium_once(plan.destination, old.home)?;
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
                    robot.move_medium_once(plan.source, plan.destination)?;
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

    fn run(self, open: Arc<OpenChanger>, inbox: mpsc::Receiver<ExecRequest>) {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let probe = std::thread::spawn({
            let stop = stop.clone();
            let open = open.clone();
            let events = self.events.clone();
            let control = self.control.clone();
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok();
                let mut next_placement_check = Instant::now();
                let mut last_placement = None;
                while !stop.load(Ordering::Acquire) {
                    let eligible = open().is_ok();
                    if events
                        .send(NodeInput::Exec(ExecEvent::Capability {
                            // Like the gateway, advertise one eligibility slot.
                            // The runtime itself owns zero data drives.
                            drives: usize::from(eligible),
                            eligible,
                        }))
                        .is_err()
                    {
                        break;
                    }
                    if let Some(runtime) = &runtime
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
                    std::thread::park_timeout(Duration::from_millis(250));
                }
            }
        });
        let mut permission: Option<Arc<Permission>> = None;
        let mut active: Option<Active> = None;
        let mut last_release_check = Instant::now();
        let shutdown = loop {
            if last_release_check.elapsed() >= Duration::from_secs(1) {
                last_release_check = Instant::now();
                let held = active
                    .as_ref()
                    .zip(permission.as_deref())
                    .and_then(|(a, permit)| {
                        permit
                            .allows(a.claim.round, Phase::Serving)
                            .then_some((a.claim, &a.device as &dyn ScsiTransport))
                    });
                match runtime.block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        super::device_handoff::poll_release(
                            &self.control,
                            &self.control.serial,
                            held,
                            open.as_ref(),
                        ),
                    )
                    .await
                }) {
                    Ok(Ok(true)) => {
                        if let Some((a, permit)) = active.take().zip(permission.as_deref()) {
                            permit.close(a.claim.round);
                            self.event(ExecEvent::Lost {
                                round: a.claim.round,
                                reason: "机械手已确认交还".into(),
                            });
                        }
                    }
                    Ok(Err(error)) => {
                        log::debug!("带库 {} 机械手交还等待核验：{error}", self.control.serial)
                    }
                    _ => {}
                }
            }
            match inbox.recv_timeout(Duration::from_millis(250)) {
                Ok(ExecRequest::AttachPermission { permission: permit })
                    if permission.is_none() =>
                {
                    permission = Some(permit)
                }
                Ok(ExecRequest::Takeover { round }) => {
                    if active.as_ref().is_some_and(|a| a.claim.round >= round) {
                        continue;
                    }
                    let Some(permit) = permission.as_ref() else {
                        continue;
                    };
                    active = None;
                    match runtime.block_on(self.fence(round, permit, open.as_ref())) {
                        Ok(changer) => {
                            active = Some(changer);
                            self.event(ExecEvent::Fenced { round });
                        }
                        Err(error) => {
                            permit.close(round);
                            self.event(ExecEvent::FenceFailed {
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
                                active = None;
                                permit.close(round);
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
                        permit.close(a.claim.round);
                    }
                }
                Ok(ExecRequest::Shutdown { done }) => break done,
                Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let (Some(a), Some(permit)) = (active.as_mut(), permission.as_deref())
                        && permit.allows(a.claim.round, Phase::Serving)
                        && let Err(error) = runtime.block_on(self.tick(a, permit))
                    {
                        if reservation::ownership_lost(&error) {
                            let round = a.claim.round;
                            active = None;
                            permit.close(round);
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
            permit.close(a.claim.round);
        }
        stop.store(true, Ordering::Release);
        probe.thread().unpark();
        let _ = probe.join();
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
    use crate::scsi::sim::{SimCartridge, SimLibrary};
    let sim = SimLibrary::new(1, 4, 1);
    sim.insert_cartridge(SimCartridge::blank("T001L8", 1 << 20), 0)
        .unwrap();
    sim.insert_cartridge(SimCartridge::blank("T002L8", 1 << 20), 2)
        .unwrap();
    let device = sim.changer_as(2);
    let mut robot = MediumChanger::new(&device);
    let map = robot.load_address_map().unwrap().clone();
    let plan: RecallPlan = serde_json::from_value(serde_json::json!({
        "drive":"SIMDRV0000","claim":{"node":1,"round":1},"density":1,
        "source":map.storage_start+2,"destination":map.dt_start,
        "eviction":{"volume":uuid::Uuid::new_v4(),"pool":uuid::Uuid::new_v4(),
        "barcode":"T001L8","home":map.storage_start,"map":map,"media_identity":device.element_media_identity(map.storage_start)}
    }))
    .unwrap();
    let eligible = || {
        matches_inventory(
            &device,
            &robot.read_all_status().unwrap(),
            "T002L8",
            &plan,
            false,
        )
    };
    assert!(eligible());
    let original = sim.cartridge("T001L8").unwrap();
    sim.remove_test_storage(0, "T001L8");
    assert!(!eligible());
    sim.insert_cartridge(SimCartridge::blank("T003L8", 1 << 20), 0)
        .unwrap();
    assert!(!eligible());
    sim.remove_test_storage(0, "T003L8");
    sim.insert_cartridge(SimCartridge::blank("T001L8", 1 << 20), 0)
        .unwrap();
    assert!(!eligible(), "同码替换不能作为原卷到位证据");
    sim.remove_test_storage(0, "T001L8");
    sim.insert_cartridge(original, 0).unwrap();
    assert!(eligible());

    sim.load_into_drive("T001L8", 0).unwrap();
    crate::tape::commands::TapeDrive::new(&sim.drive(0))
        .unload()
        .unwrap();
    for (address, allowed) in [(map.storage_start, true), (map.storage_start + 1, false)] {
        sim.set_drive_source_address(0, Some(address));
        assert_eq!(
            matches_eviction(
                &device,
                &robot.read_all_status().unwrap(),
                &plan,
                EvictionPosition::Unthreaded
            ),
            allowed
        );
    }
}
