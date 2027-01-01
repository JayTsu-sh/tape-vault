use super::*;
use crate::daemon::executor::{
    monitor::{Tracked, capture_sample},
    operation_guard::Guard,
};
use crate::managed_catalog::{ActiveIndexIdentity, TapeMonitorSample};

const INTERVAL: Duration = Duration::from_secs(30);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

pub(super) struct TapePoll {
    due: Instant,
    pending: Option<(DriveReadOwner, String, TapeMonitorSample)>,
}

impl TapePoll {
    pub(super) fn new() -> Self {
        Self {
            due: Instant::now(),
            pending: None,
        }
    }

    fn start_if_due(&mut self, idle: impl FnOnce() -> bool) -> bool {
        let now = Instant::now();
        // A request can arrive while recall, spooling or maintenance
        // runs after the idle timeout. Yield before acquiring the busy
        // claim. A consumed TapeAlert still needs its original retry.
        if now < self.due || (self.pending.is_none() && !idle()) {
            return false;
        }
        self.due = now + INTERVAL;
        true
    }
}

impl Worker {
    pub(super) async fn poll_tape(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        idle: impl FnOnce() -> bool,
    ) -> Result<()> {
        let poll = &mut active.tape_poll;
        if let Some((owner, _, _)) = &poll.pending
            && active.owner.as_ref() != Some(owner)
        {
            poll.pending = None;
        }
        let Some(owner) = active.owner.as_ref() else {
            return Ok(());
        };
        if !poll.start_if_due(idle) {
            return Ok(());
        }
        let control = &self.control;
        let _activity = permit.begin_device_activity(owner.claim.round)?;
        let authorize = || {
            futures_executor::block_on(control.catalog.require_drive_read_owner(
                &control.serial,
                control.route,
                owner,
            ))
            .map_err(catalog)?;
            reservation::verify_holder(&active.device, owner.claim.reservation())
        };
        let checked = Guard::new_bracketed_read(&active.device, authorize);
        let mut admission = super::super::executor::DeviceActivityAdmission::begin(control, owner)
            .await
            .map_err(catalog)?;
        admission.set_commands_confirmed(false);
        let sampled: Result<()> = async {
            if poll.pending.is_none() {
                let barcode = self.monitored_barcode(owner).await?;
                let sample = capture_sample(&checked, &self.drive)
                    .map_err(|error| unavailable(error.to_string()))?;
                checked.verify_proof()?;
                poll.pending = Some((owner.clone(), barcode, sample));
            } else {
                checked.verify_proof()?;
            }
            Ok(())
        }
        .await;
        admission.set_commands_confirmed(active.device.commands_confirmed());
        drop(admission);
        sampled?;
        let (owner, barcode, sample) = poll.pending.as_ref().expect("captured TapeAlert");
        if let Err(error) = control
            .catalog
            .record_loaded_tape_monitor(
                &control.serial,
                control.route,
                owner,
                barcode,
                Some(sample),
                None,
                None,
            )
            .await
        {
            poll.due = Instant::now() + RETRY_INTERVAL;
            return Err(catalog(error));
        }
        poll.pending = None;
        Ok(())
    }

    async fn monitored_barcode(&self, owner: &DriveReadOwner) -> Result<String> {
        let control = &self.control;
        control
            .catalog
            .volume_placement(owner.volume)
            .await
            .map_err(catalog)?
            .filter(|p| {
                p.library_serial == control.serial && p.namespace == control.route.route.namespace
            })
            .map(|p| p.barcode)
            .ok_or_else(|| unavailable("监控卷没有对应的 FDB 位置"))
    }

    pub(super) async fn persist_write_fault(
        &self,
        owner: &DriveReadOwner,
        epoch: u64,
        tracked: &Tracked<'_>,
    ) -> Option<TapeError> {
        let observation = tracked.write_fault()?;
        let evidence = observation.error;
        // Do not issue a diagnostic PR after an uncertain command. The saved
        // original writer authority permits evidence persistence across a
        // takeover, and local execution stays stopped if it cannot be confirmed.
        let control = &self.control;
        let outcome = control
            .catalog
            .record_write_isolation(
                &control.serial,
                control.route,
                owner,
                Some(epoch),
                uuid::Uuid::new_v4(),
                observation.fault,
                &evidence,
                observation.transfer,
            )
            .await;
        let detail = match outcome {
            Ok(()) => format!("写带故障已隔离：{}", evidence.message),
            Err(error) => format!(
                "写带故障隔离记录未确认：{error}；原错误：{}",
                evidence.message
            ),
        };
        Some(TapeError::OwnershipLost {
            device: owner.drive.clone(),
            detail,
        })
    }

    // Both checkpoint callers have just closed their guarded commands with
    // verify_proof(). During SG home the original lane remains held. Only
    // record that completed observation, with no new device admission or PR
    // retry that could consume a notice or hide loss of the reservation.
    #[cfg(feature = "fdb")]
    pub(super) async fn note_checked_checkpoint(
        &self,
        owner: &DriveReadOwner,
        permit: &Permission,
        device: &GuardedTransport,
        tracked: &Tracked<'_>,
        index: ActiveIndexIdentity,
    ) {
        if device.checking_sg_home() {
            if permit.allows(owner.claim.round, Phase::Serving) && device.commands_confirmed() {
                self.persist_tape_io(owner, None, Some(index)).await;
            }
            return;
        }
        self.note_tape_io(owner, permit, device, tracked, Some(index))
            .await;
    }

    pub(super) async fn note_tape_io(
        &self,
        owner: &DriveReadOwner,
        permit: &Permission,
        device: &GuardedTransport,
        tracked: &Tracked<'_>,
        index: Option<ActiveIndexIdentity>,
    ) {
        let error = if index.is_none() {
            tracked.error()
        } else {
            None
        };
        if (index.is_none() && error.is_none()) || !permit.allows(owner.claim.round, Phase::Serving)
        {
            return;
        }
        let control = &self.control;
        let Ok(mut observation) =
            super::super::executor::DeviceActivityAdmission::begin(control, owner).await
        else {
            return;
        };
        observation.set_commands_confirmed(false);
        let result = reservation::verify_holder(tracked, owner.claim.reservation());
        observation.set_commands_confirmed(device.commands_confirmed());
        drop(observation);
        if result.is_err() {
            return;
        }
        self.persist_tape_io(owner, error.as_ref(), index).await;
    }

    async fn persist_tape_io(
        &self,
        owner: &DriveReadOwner,
        error: Option<&crate::managed_catalog::TapeMonitorError>,
        index: Option<ActiveIndexIdentity>,
    ) {
        let control = &self.control;
        let outcome = async {
            let barcode = self.monitored_barcode(owner).await?;
            control
                .catalog
                .record_loaded_tape_monitor(
                    &control.serial,
                    control.route,
                    owner,
                    &barcode,
                    None,
                    error,
                    index,
                )
                .await
                .map_err(catalog)
        }
        .await;
        if let Err(error) = outcome {
            log::warn!(
                "驱动器 {} 卷 {} I/O 监控未持久化：{error}",
                self.drive,
                owner.volume
            );
        }
    }

    pub(super) async fn note_catalog_read(
        &self,
        owner: &DriveReadOwner,
        permit: &Permission,
        device: &GuardedTransport,
        tracked: &Tracked<'_>,
        completed: bool,
    ) {
        if !completed {
            // An unknown completion forbids even a diagnostic PR snapshot.
            if !device.commands_confirmed() {
                return;
            }
            if let Some(error) = tracked.error()
                && error.cdb == crate::scsi::cdb::mode_select_10(true, false, 16)
            {
                // The read has fenced this mode transition. The generic
                // monitor must not issue a fresh PR on that device turn.
                log::warn!(
                    "驱动器 {} 块模式切换需重新隔离核验：{}",
                    self.drive,
                    error.message
                );
                return;
            }
            self.note_tape_io(owner, permit, device, tracked, None)
                .await;
            return;
        }
        let control = &self.control;
        if let Err(error) = control
            .catalog
            .record_loaded_read_access(&control.serial, control.route, owner)
            .await
        {
            log::warn!(
                "驱动器 {} 卷 {} 更新最近读取失败：{error}",
                self.drive,
                owner.volume
            );
        }
    }
}

#[test]
fn queued_foreground_defers_new_tape_sample_without_losing_order_or_deadline() {
    let (tx, rx) = mpsc::channel();
    let mut poll = TapePoll::new();
    let due = poll.due;
    let mut deferred = None;
    for round in [1, 2] {
        tx.send(ExecRequest::Takeover { round }).unwrap();
    }
    for _ in 0..2 {
        assert!(!poll.start_if_due(|| background_queue_idle(&rx, &mut deferred)));
        assert_eq!(poll.due, due);
    }
    assert!(matches!(
        deferred.take(),
        Some(ExecRequest::Takeover { round: 1 })
    ));
    assert!(!poll.start_if_due(|| background_queue_idle(&rx, &mut deferred)));
    assert!(matches!(
        deferred.take(),
        Some(ExecRequest::Takeover { round: 2 })
    ));
    assert!(poll.start_if_due(|| background_queue_idle(&rx, &mut deferred)));
    assert!(!poll.start_if_due(|| panic!("未到期不应检查队列")));
    drop(tx);
    let mut closing = TapePoll::new();
    assert!(!closing.start_if_due(|| background_queue_idle(&rx, &mut deferred)));
}

#[test]
fn consumed_tape_alert_keeps_its_persistence_retry() {
    let mut poll = TapePoll::new();
    poll.pending = Some((
        DriveReadOwner {
            drive: "TD8".into(),
            claim: crate::managed_catalog::DeviceClaim { node: 1, round: 11 },
            volume: uuid::Uuid::new_v4(),
        },
        "T00001L8".into(),
        TapeMonitorSample {
            drive_serial: "TD8".into(),
            observed_at: "2026-12-30T00:00:00Z".into(),
            write_protected: None,
            data: None,
            index: None,
            alerts: Some(vec![1]),
            errors: vec![],
        },
    ));
    assert!(poll.start_if_due(|| panic!("持久化已读取的告警不应再申请采样")));
    assert_eq!(poll.pending.unwrap().2.alerts, Some(vec![1]));
}
