//! 本地执行许可。截止时间从发起多数派确认时计算，不从迟到的回复计算。
//! 关闭或过期的轮次不可复活；新轮次必须重新隔离设备。

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::error::{Result, TapeError};
use crate::scsi::cdb::opcode;
use crate::scsi::device::ScsiResult;
use crate::scsi::transport::ScsiTransport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Fencing,
    Execution,
    Serving,
}

mod activity;
pub(super) use activity::ActivityUpdate;
pub use activity::{DeviceActivityGuard, DeviceActivityState};

#[derive(Debug, Default)]
pub struct Permission {
    state: Mutex<Option<Grant>>,
    activity: activity::ActivityRegistry,
}

#[derive(Debug)]
struct Grant {
    round: u64,
    phase: Phase,
    deadline: Instant,
    closed: bool,
    classifying_failure: bool,
}

impl Permission {
    #[cfg(feature = "fdb")]
    pub(super) fn device_busy(&self, round: u64) -> bool {
        self.activity.busy(round)
    }

    /// Wait for the exact busy claim before starting Serving-phase device I/O.
    pub fn begin_device_activity(&self, round: u64) -> Result<DeviceActivityGuard<'_>> {
        // Recovery is never eligible for a healthy rebalance. Its existing
        // Execution lease and per-CDB checks remain the device authority.
        if self.allows(round, Phase::Execution) {
            return Ok(self.activity.recovering(round));
        }
        let deadline =
            self.deadline(round, Phase::Serving)
                .ok_or_else(|| TapeError::OwnershipLost {
                    device: "library".into(),
                    detail: "当前设备执行许可不可用".into(),
                })?;
        self.activity
            .begin(round, deadline, || self.allows(round, Phase::Serving))
    }
    pub(super) fn enable_activity(&self, node: u64, instance: u64) {
        self.activity.enable(node, instance);
    }
    pub(super) fn set_activity_waker(&self, wake: std::sync::mpsc::Sender<super::net::NodeInput>) {
        self.activity.set_waker(wake);
    }
    pub(super) fn next_activity(&self) -> Option<ActivityUpdate> {
        self.activity.next()
    }
    pub(super) fn observe_activity(&self, proof: Option<&DeviceActivityState>) {
        self.activity.observe(proof);
    }

    pub fn renew(&self, round: u64, phase: Phase, deadline: Instant) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if round == 0 || deadline <= now {
            return false;
        }
        if let Some(old) = state.as_ref() {
            if round < old.round
                || (round == old.round && (old.closed || old.deadline <= now || phase < old.phase))
            {
                return false;
            }
            if round == old.round && deadline <= old.deadline && phase == old.phase {
                return true;
            }
        }
        *state = Some(Grant {
            round,
            phase,
            deadline,
            closed: false,
            classifying_failure: false,
        });
        drop(state);
        if phase == Phase::Serving {
            self.activity.serving(round);
        }
        true
    }

    pub fn allows(&self, round: u64, phase: Phase) -> bool {
        self.deadline(round, phase).is_some()
    }

    /// 返回仍有效的截止时间，供内核 VIP 地址寿命使用；不得据此延长许可。
    pub fn deadline(&self, round: u64, phase: Phase) -> Option<Instant> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|g| {
                g.round == round && !g.closed && g.phase == phase && g.deadline > Instant::now()
            })
            .map(|g| g.deadline)
    }

    // Revoke immediately, but leave the coordinator the remainder of the
    // existing grant to receive the actual failure classification. A closed
    // grant never permits I/O or renewal, even during this interval.
    #[cfg(feature = "fdb")]
    pub(super) fn close_for_classification(&self, round: u64) {
        self.close_inner(round, true);
    }

    pub(super) fn classifying_failure(&self, round: u64, now: Instant) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|g| g.round == round && g.classifying_failure && g.deadline > now)
    }

    pub fn close(&self, round: u64) {
        self.close_inner(round, false);
    }

    fn close_inner(&self, round: u64, classifying: bool) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.as_ref().is_none_or(|g| g.round < round) {
            *state = Some(Grant {
                round,
                phase: Phase::Fencing,
                deadline: Instant::now(),
                closed: true,
                classifying_failure: false,
            });
        } else if let Some(g) = state.as_mut().filter(|g| g.round == round) {
            g.classifying_failure = classifying && !g.closed;
            g.closed = true;
        }
        drop(state);
        self.activity.close(round);
    }
}

/// 在每条 CDB 提交前、返回后核验许可。已在内核执行的命令不能由时钟撤销；
/// 新 owner 仍必须执行设备级 PREEMPT AND ABORT 和回读，不能把许可超时当作隔离成功。
pub struct GuardedTransport {
    inner: Box<dyn ScsiTransport + Send>,
    permission: Arc<Permission>,
    round: u64,
    #[cfg(feature = "fdb")]
    pub(super) fence_nexus: Option<crate::scsi::reservation::FcPrNexus>,
    command_unconfirmed: Arc<AtomicBool>,
}

impl GuardedTransport {
    pub fn new(
        inner: Box<dyn ScsiTransport + Send>,
        permission: Arc<Permission>,
        round: u64,
    ) -> Self {
        Self {
            inner,
            permission,
            round,
            #[cfg(feature = "fdb")]
            fence_nexus: None,
            command_unconfirmed: Arc::new(AtomicBool::new(false)),
        }
    }

    // A second handle to the same LUN must retain this round's unresolved commands.
    #[cfg(feature = "fdb")]
    pub(super) fn for_same_device(&self, inner: Box<dyn ScsiTransport + Send>) -> Self {
        Self {
            inner,
            permission: Arc::clone(&self.permission),
            round: self.round,
            fence_nexus: self.fence_nexus,
            command_unconfirmed: Arc::clone(&self.command_unconfirmed),
        }
    }

    #[cfg(feature = "fdb")]
    pub(super) fn commands_confirmed(&self) -> bool {
        !self.command_unconfirmed.load(Ordering::Acquire)
    }

    fn check_completion(&self, result: &Result<ScsiResult>) {
        if matches!(
            result,
            Err(TapeError::Io(_)
                | TapeError::Nix(_)
                | TapeError::ScsiHost(_)
                | TapeError::ScsiDriver(_))
        ) {
            self.command_unconfirmed.store(true, Ordering::Release);
        }
    }

    fn check(&self, cdb: &[u8]) -> Result<Instant> {
        let pr = matches!(cdb.first(), Some(0x5e | 0x5f | 0x12));
        // Execution 阶段只能释放/注销自己的 PR，不可重新注册或抢回。
        let changes_pr = cdb.first() == Some(&0x5f)
            && !matches!(cdb.get(1).map(|v| v & 0x1f), Some(0x00 | 0x02 | 0x06));
        let fencing = || self.permission.deadline(self.round, Phase::Fencing);
        let active = || {
            self.permission
                .deadline(self.round, Phase::Execution)
                .or_else(|| self.permission.deadline(self.round, Phase::Serving))
        };
        pr.then(fencing)
            .flatten()
            .or_else(|| (!changes_pr).then(active).flatten())
            .ok_or_else(|| TapeError::OwnershipLost {
                device: self.identity().to_string(),
                detail: format!("轮次 {} 的多数派执行许可已失效或阶段不符", self.round),
            })
    }

    fn check_before_dispatch(&self, cdb: &[u8]) -> Result<()> {
        let deadline = self.check(cdb)?;
        if self.inner.wait_for_device_path(deadline)? {
            self.check(cdb)?;
            // Tape READ admission can include a shorter PR window than the
            // device lease. End the read so a new attempt rechecks that proof.
            if cdb.first() == Some(&opcode::READ_6) {
                return Err(TapeError::OwnershipLost {
                    device: self.identity().to_owned(),
                    detail: "路径已重新核验，发出磁带 READ 前须重新完成读取准入".into(),
                });
            }
        }
        Ok(())
    }
}

impl ScsiTransport for GuardedTransport {
    #[cfg(feature = "fdb")]
    fn prepare_write_buffer(&self, bytes: usize) {
        self.inner.prepare_write_buffer(bytes);
    }

    #[cfg(feature = "fdb")]
    fn fenced_fc_path(&self) -> Option<(u64, u64, u16)> {
        self.fence_nexus
            .map(|n| (n.initiator, n.target, n.relative_target))
    }
    fn verified_non_fc(&self) -> bool {
        self.inner.verified_non_fc()
    }
    fn opened_fc_target(&self) -> Option<u64> {
        self.inner.opened_fc_target()
    }
    fn pr_initiator_port(&self) -> Option<u64> {
        self.inner.pr_initiator_port()
    }

    fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
        self.inner.pr_target_port()
    }

    fn wait_for_device_path(&self, permit_deadline: Instant) -> Result<bool> {
        let deadline = self.check(&[])?.min(permit_deadline);
        let rechecked = self.inner.wait_for_device_path(deadline)?;
        self.check(&[])?;
        Ok(rechecked)
    }

    fn execute_no_data(&self, cdb: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        self.check_before_dispatch(cdb)?;
        let result = self.inner.execute_no_data(cdb, timeout_ms);
        self.check_completion(&result);
        let result = result?;
        self.check(cdb)?;
        Ok(result)
    }

    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        self.check_before_dispatch(cdb)?;
        let result = self.inner.execute_read(cdb, buf, timeout_ms);
        self.check_completion(&result);
        let result = result?;
        self.check(cdb)?;
        Ok(result)
    }

    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        self.execute_write_with_dispatch(cdb, buf, timeout_ms)
            .into_result()
    }

    fn execute_write_with_dispatch(
        &self,
        cdb: &[u8],
        buf: &[u8],
        timeout_ms: u32,
    ) -> crate::scsi::transport::ScsiWriteDispatch {
        use crate::scsi::transport::ScsiWriteDispatch::{Dispatched, NotDispatched};
        if let Err(error) = self.check_before_dispatch(cdb) {
            return NotDispatched(error);
        }
        if cdb.first() == Some(&0x5f)
            && matches!(cdb.get(1).map(|v| v & 0x1f), Some(0x00 | 0x06))
            && !self.permission.allows(self.round, Phase::Fencing)
            && buf.get(8..16) != Some(&[0u8; 8][..])
        {
            return NotDispatched(TapeError::OwnershipLost {
                device: self.identity().into(),
                detail: "持有期间禁止重新注册 PR".into(),
            });
        }
        let result = self.inner.execute_write(cdb, buf, timeout_ms);
        self.check_completion(&result);
        Dispatched(result.and_then(|result| {
            self.check(cdb)?;
            Ok(result)
        }))
    }

    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.inner.medium_change_token()
    }
    fn ie_station_continuity(&self, address: u16) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.ie_station_continuity(address)
    }
    fn ie_lock_state(
        &self,
        address: u16,
        operation: uuid::Uuid,
    ) -> Result<crate::scsi::transport::IeLockState> {
        self.check(&[])?;
        self.inner.ie_lock_state(address, operation)
    }

    fn acquire_ie_lock(
        &self,
        address: u16,
        operation: uuid::Uuid,
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<[u8; 24]> {
        self.check(&[])?;
        let lock = self.inner.acquire_ie_lock(address, operation, holder)?;
        self.check(&[])?;
        Ok(lock)
    }

    fn release_ie_lock(
        &self,
        address: u16,
        operation: uuid::Uuid,
        token: [u8; 24],
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        self.check(&[])?;
        self.inner
            .release_ie_lock(address, operation, token, holder)?;
        self.check(&[]).map(|_| ())
    }

    fn drive_mount_generation(
        &self,
        address: u16,
    ) -> Option<crate::scsi::transport::DriveMountGeneration> {
        self.check(&[]).ok()?;
        self.inner.drive_mount_generation(address)
    }

    fn element_media_identity(&self, address: u16) -> Option<uuid::Uuid> {
        self.check(&[]).ok()?;
        self.inner.element_media_identity(address)
    }

    fn ie_slot_generation(&self, address: u16) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.ie_slot_generation(address)
    }

    fn ie_door_scope(&self) -> Option<Vec<u16>> {
        self.check(&[]).ok()?;
        self.inner.ie_door_scope()
    }

    fn ie_door_cycle(
        &self,
        operation: uuid::Uuid,
    ) -> Result<Option<crate::scsi::transport::IeDoorCycle>> {
        self.check(&[])?;
        self.inner.ie_door_cycle(operation)
    }

    fn ie_door_revision(&self) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.ie_door_revision()
    }

    fn revoke_unused_ie_door(
        &self,
        operation: uuid::Uuid,
        revision: [u8; 24],
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<bool> {
        self.check(&[])?;
        let revoked = self
            .inner
            .revoke_unused_ie_door(operation, revision, holder)?;
        self.check(&[])?;
        Ok(revoked)
    }

    fn open_ie_door(
        &self,
        scope: &[u16],
        pickup: Option<crate::scsi::transport::IePickupProof>,
        operation: uuid::Uuid,
        revision: [u8; 24],
        holder: crate::scsi::reservation::ReservationKey,
    ) -> Result<()> {
        self.check(&[])?;
        self.inner
            .open_ie_door(scope, pickup, operation, revision, holder)?;
        self.check(&[]).map(|_| ())
    }

    fn changer_inventory_revision(&self) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.changer_inventory_revision()
    }
    fn storage_placement(&self, address: u16) -> Option<[u8; 24]> {
        self.check(&[]).ok()?;
        self.inner.storage_placement(address)
    }
    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        Some((self.round, Arc::as_ptr(&self.permission) as usize))
    }
    fn identity(&self) -> &str {
        self.inner.identity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scsi::transport::ScsiWriteDispatch;
    use std::time::Duration;

    #[cfg(feature = "fdb")]
    #[test]
    fn closing_for_classification_never_keeps_execution_rights() {
        let p = Permission::default();
        let end = Instant::now() + Duration::from_secs(3);
        assert!(p.renew(10, Phase::Fencing, end));
        p.close_for_classification(10);
        assert!(p.classifying_failure(10, Instant::now()));
        assert!(!p.allows(10, Phase::Fencing));
        assert!(!p.renew(10, Phase::Fencing, end));
        assert!(!p.classifying_failure(10, end));
        assert!(p.renew(11, Phase::Fencing, end));
        assert!(!p.classifying_failure(11, Instant::now()));
    }

    struct RecheckedPath(Option<Arc<Permission>>);

    impl ScsiTransport for RecheckedPath {
        fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
            if let Some(permit) = &self.0 {
                permit.close(1);
            }
            Ok(true)
        }

        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("路径核验期间执行许可失效，不得发令");
        }

        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }

        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }

        fn identity(&self) -> &str {
            "TEST"
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn unconfirmed_command_on_a_second_handle_blocks_the_shared_stop_proof() {
        struct TransportLost;

        impl ScsiTransport for TransportLost {
            fn identity(&self) -> &str {
                "TEST"
            }

            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }

            fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
                Err(TapeError::ScsiHost(3))
            }

            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }

        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let owner = GuardedTransport::new(Box::new(TransportLost), permit, 1);
        assert!(owner.commands_confirmed());
        let loan = owner.for_same_device(Box::new(TransportLost));
        assert!(matches!(
            loan.execute_read(&[0x12], &mut [0; 8], 1_000),
            Err(TapeError::ScsiHost(3))
        ));
        drop(loan);
        assert!(!owner.commands_confirmed());
    }

    #[test]
    fn path_recheck_requires_fresh_tape_read_admission() {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let device = GuardedTransport::new(Box::new(RecheckedPath(None)), permit, 1);
        let cdb = crate::scsi::cdb::read_6(true, 1);
        assert!(matches!(
            device.execute_read(&cdb, &mut [0; 8], 1_000),
            Err(TapeError::OwnershipLost { .. })
        ));
    }

    #[test]
    fn path_recheck_revalidates_permission_before_dispatch() {
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(5)));
        let device =
            GuardedTransport::new(Box::new(RecheckedPath(Some(permit.clone()))), permit, 1);
        assert!(matches!(
            device.execute_write_with_dispatch(&[0x0a], &[0], 1_000),
            ScsiWriteDispatch::NotDispatched(TapeError::OwnershipLost { .. })
        ));
    }
}

#[cfg(all(test, feature = "fdb"))]
mod authority_tests;
