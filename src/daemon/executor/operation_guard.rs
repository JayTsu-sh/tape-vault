use crate::error::{Result, TapeError};
use crate::scsi::device::ScsiResult;
#[cfg(feature = "fdb")]
use crate::scsi::reservation::{self, ReservationKey};
use crate::scsi::transport::ScsiTransport;
use std::sync::Mutex;

/// Only a complete current CHECK CONDITION is a confirmed device rejection.
/// Raw host/driver failures and deferred or truncated sense keep the result unknown.
pub(in crate::daemon) fn confirmed_device_failure(error: &TapeError) -> bool {
    matches!(error,TapeError::ScsiCommand{status:2,sense_key,asc,ascq,sense}
        if !matches!(sense_key,2|6|0x0b) && sense.as_deref().and_then(|raw|raw.current_condition())==Some((*sense_key,*asc,*ascq)))
}

// A hardware or medium error can indicate partial motion. Only a complete
// current ILLEGAL REQUEST proves that the submitted command was rejected.
pub(in crate::daemon) fn current_device_rejection(error: &TapeError) -> Option<&[u8]> {
    if crate::scsi::reservation::ownership_lost(error) || !confirmed_device_failure(error) {
        return None;
    }
    match error {
        TapeError::ScsiCommand {
            sense_key: 5,
            sense: Some(sense),
            ..
        } => Some(sense.raw_bytes()),
        _ => None,
    }
}

pub(in crate::daemon) fn confirmed_response(cdb: &[u8], error: &TapeError) -> bool {
    if crate::scsi::reservation::ownership_lost(error) {
        return false;
    }
    if confirmed_device_failure(error) {
        return true;
    }
    let TapeError::ScsiCommand {
        status: 2,
        sense_key,
        asc,
        ascq,
        sense,
    } = error
    else {
        return false;
    };
    if sense.as_deref().and_then(|raw| raw.current_condition()) != Some((*sense_key, *asc, *ascq)) {
        return false;
    }
    // TUR reports an actual not-ready state. Existing, bounded UA retries
    // remain valid only for position-independent commands; reset/preemption,
    // incomplete sense and sequential data commands never get this exception.
    (*sense_key == 2 && cdb.first() == Some(&0x00))
        || (*sense_key == 6
            && matches!(
                cdb.first(),
                Some(
                    0x00 | 0x01
                        | 0x04
                        | 0x07
                        | 0x12
                        | 0x15
                        | 0x1a
                        | 0x1b
                        | 0x2b
                        | 0x34
                        | 0x44
                        | 0x55
                        | 0x5a
                        | 0x8c
                        | 0x8d
                        | 0x92
                        | 0xa5
                        | 0xb8
                )
            ))
}

type Preflight<'a> = &'a dyn Fn(&[u8]) -> Result<()>;
#[cfg(feature = "fdb")]
type CompletionCheck<'a> = &'a dyn Fn(&[u8], &ScsiResult) -> Result<()>;

#[cfg(feature = "fdb")]
struct CheckpointHolder<'a> {
    key: ReservationKey,
    writer: &'a dyn Fn() -> Result<()>,
}

#[cfg(feature = "fdb")]
struct FixedBodyWriteLane<'a> {
    handle: uuid::Uuid,
    _scope: crate::scsi::transport::GuardedLaneScope<'a>,
}

/// 每条 CDB 前后核实原任务；一次失权即锁定此实例，不能因依赖恢复自行续写。
pub(in crate::daemon) struct Guard<'a, F> {
    inner: &'a dyn ScsiTransport,
    authority: F,
    writes: Option<&'a std::sync::atomic::AtomicBool>,
    preflight: Option<Preflight<'a>>,
    #[cfg(feature = "fdb")]
    completion_check: Option<CompletionCheck<'a>>,
    lost: Mutex<Option<String>>,
    command_unconfirmed: std::sync::atomic::AtomicBool,
    latch_unit_attention: bool,
    #[cfg(feature = "fdb")]
    checkpoint_holder: Option<CheckpointHolder<'a>>,
    #[cfg(feature = "fdb")]
    fixed_body_authority: Option<&'a dyn Fn() -> Result<()>>,
    #[cfg(feature = "fdb")]
    fixed_body_lane: Mutex<Option<FixedBodyWriteLane<'a>>>,
}

impl<'a, F: Fn() -> Result<()>> Guard<'a, F> {
    pub(in crate::daemon) fn new(inner: &'a dyn ScsiTransport, authority: F) -> Self {
        Self {
            inner,
            authority,
            writes: None,
            preflight: None,
            #[cfg(feature = "fdb")]
            completion_check: None,
            lost: Mutex::new(None),
            command_unconfirmed: std::sync::atomic::AtomicBool::new(false),
            latch_unit_attention: false,
            #[cfg(feature = "fdb")]
            checkpoint_holder: None,
            #[cfg(feature = "fdb")]
            fixed_body_authority: None,
            #[cfg(feature = "fdb")]
            fixed_body_lane: Mutex::new(None),
        }
    }

    pub(in crate::daemon) fn track_dispatch(
        mut self,
        writes: &'a std::sync::atomic::AtomicBool,
    ) -> Self {
        self.writes = Some(writes);
        self
    }

    /// Verify command preconditions that the command itself can invalidate.
    pub(in crate::daemon) fn with_preflight(mut self, preflight: Preflight<'a>) -> Self {
        self.preflight = Some(preflight);
        self
    }

    /// Require a positively validated transport response before the post-command
    /// authority observation. A failed or unconfirmed completion forbids that query.
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn with_completion_check(mut self, check: CompletionCheck<'a>) -> Self {
        self.completion_check = Some(check);
        self
    }

    /// A read that brackets several tape operations with one pair of
    /// observations must abandon the entire observation on Unit Attention.
    pub(in crate::daemon) fn new_bracketed_read(
        inner: &'a dyn ScsiTransport,
        authority: F,
    ) -> Self {
        Self {
            latch_unit_attention: true,
            ..Self::new(inner, authority)
        }
    }

    /// The checkpoint's writer check is independent of the physical holder
    /// check so the latter can be issued once, still under the original task.
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn with_checkpoint_holder(
        mut self,
        key: ReservationKey,
        writer: &'a dyn Fn() -> Result<()>,
    ) -> Self {
        self.checkpoint_holder = Some(CheckpointHolder { key, writer });
        self
    }

    /// On the managed actor's fixed-record body path, the exclusive PR is
    /// checked before the first WRITE and at the next control command. Each
    /// body CDB still checks the original FDB task before and after dispatch.
    /// The transport's per-CDB majority permit and physical PR remain active.
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn with_fixed_body_authority(
        mut self,
        authority: &'a dyn Fn() -> Result<()>,
    ) -> Self {
        self.fixed_body_authority = Some(authority);
        self
    }

    fn check(&self) -> Result<()> {
        #[cfg(feature = "fdb")]
        if self.fixed_body_authority.is_some() {
            let mut lane = self
                .fixed_body_lane
                .lock()
                .map_err(|_| TapeError::ReadIntegrity("固定正文执行通道状态损坏"))?;
            // Keep exclusion through the holder/authority check that closes
            // the body bracket, including before the physical WFM barrier.
            let result = self.check_authority(&self.authority);
            drop(lane.take());
            return result;
        }
        self.check_authority(&self.authority)
    }

    fn check_authority(&self, authority: &dyn Fn() -> Result<()>) -> Result<()> {
        let mut lost = self.lost.lock().map_err(|_| TapeError::OwnershipLost {
            device: self.inner.identity().into(),
            detail: "设备命令权限状态损坏".into(),
        })?;
        if let Some(detail) = lost.as_ref() {
            return Err(TapeError::OwnershipLost {
                device: self.inner.identity().into(),
                detail: detail.clone(),
            });
        }
        if let Err(error) = authority() {
            let detail = format!("原设备任务执行权不可用: {error}");
            *lost = Some(detail.clone());
            return Err(TapeError::OwnershipLost {
                device: self.inner.identity().into(),
                detail,
            });
        }
        Ok(())
    }

    /// Check the latched result after a caller collected or wrapped an error.
    /// A final unknown CDB must not disappear behind a successful helper result.
    pub(in crate::daemon) fn verify_proof(&self) -> Result<()> {
        self.check()
    }

    pub(in crate::daemon) fn commands_resolved(&self) -> bool {
        !self
            .command_unconfirmed
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn invoke(
        &self,
        cdb: &[u8],
        operation: impl FnOnce() -> Result<ScsiResult>,
    ) -> Result<ScsiResult> {
        self.authorize(cdb)?;
        self.finish(cdb, operation(), self.latch_unit_attention)
    }

    fn authorize(&self, cdb: &[u8]) -> Result<()> {
        self.check()?;
        if let Some(preflight) = self.preflight {
            preflight(cdb)?;
        }
        Ok(())
    }

    /// A stale observation declines this dispatch. The caller can query the
    /// actual mode again. An issued MODE SELECT never uses this fallback.
    pub(in crate::daemon) fn try_write_at_epoch(
        &self,
        epoch: u64,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
    ) -> Result<bool> {
        self.authorize(cdb)?;
        // The PR capability check can itself advance the session epoch.
        if self.inner.session_epoch() != Some(epoch) {
            return Ok(false);
        }
        let result = self
            .dispatch_write(cdb, data, timeout)
            .and_then(ScsiResult::into_good);
        if let Err(error) = &result
            && current_device_rejection(error).is_none()
        {
            self.latch_unconfirmed(error);
            return result.map(|_| true);
        }
        self.finish(cdb, result, true).map(|_| true)
    }

    pub(in crate::daemon) fn latch_unconfirmed(&self, error: &TapeError) {
        self.command_unconfirmed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut lost) = self.lost.lock() {
            *lost = Some(format!("原设备命令结果未确认: {error}"));
        }
    }

    #[cfg(feature = "fdb")]
    fn is_fixed_body_write(cdb: &[u8], bytes: usize) -> bool {
        use crate::tape::commands::{BATCH_RECORD_BYTES, MAX_BATCH_RECORDS};
        let [crate::scsi::cdb::opcode::WRITE_6, 1, high, mid, low, 0] = cdb else {
            return false;
        };
        let records = u32::from_be_bytes([0, *high, *mid, *low]) as usize;
        (1..=MAX_BATCH_RECORDS).contains(&records) && bytes == records * BATCH_RECORD_BYTES
    }

    #[cfg(feature = "fdb")]
    fn invoke_fixed_body_write(
        &self,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
        task: &dyn Fn() -> Result<()>,
    ) -> Result<ScsiResult> {
        let mut lane = self
            .fixed_body_lane
            .lock()
            .map_err(|_| TapeError::ReadIntegrity("固定正文执行通道状态损坏"))?;
        if lane.is_none() {
            // No previous proof: verify the physical holder once before any
            // body command. A transport without a qualified local lane keeps
            // the old per-command full authority checks.
            if let Some(handle) = self.inner.guarded_handle_id() {
                let scope = self.inner.pin_guarded_lane(Some(handle))?;
                self.check_authority(&self.authority)?;
                *lane = Some(FixedBodyWriteLane {
                    handle,
                    _scope: scope,
                });
            } else {
                self.check_authority(&self.authority)?;
            }
        } else if let Err(error) = self.check_authority(task) {
            drop(lane.take());
            return Err(error);
        }
        let Some(proof) = lane.as_ref() else {
            drop(lane);
            if let Some(preflight) = self.preflight {
                preflight(cdb)?;
            }
            return self.finish(cdb, self.dispatch_write(cdb, data, timeout), true);
        };
        let handle = proof.handle;
        if self.inner.guarded_handle_id() != Some(handle) {
            let error = TapeError::ReadIntegrity("固定正文原设备执行通道已改变");
            self.latch_unconfirmed(&error);
            drop(lane.take());
            return Err(error);
        }
        if let Some(preflight) = self.preflight
            && let Err(error) = preflight(cdb)
        {
            self.latch_unconfirmed(&error);
            drop(lane.take());
            return Err(error);
        }
        let result = self.dispatch_write(cdb, data, timeout).and_then(|value| {
            if value.sense.sense_key == 6
                || value.sense.ili
                || value.sense.eom
                || value.sense.filemark
            {
                return Err(TapeError::ScsiCommand {
                    status: value.status,
                    sense_key: value.sense.sense_key,
                    asc: value.sense.asc,
                    ascq: value.sense.ascq,
                    sense: Some(Box::new(value.sense)),
                });
            }
            let value = value.into_good()?;
            if value.transferred != data.len() || !value.valid_transfer_count() {
                return Err(TapeError::InvalidResponse {
                    expected: data.len(),
                    actual: value.transferred,
                });
            }
            Ok(value)
        });
        match result {
            Ok(value) if self.inner.guarded_handle_id() == Some(handle) => {
                if let Err(error) = self.check_authority(task) {
                    drop(lane.take());
                    return Err(error);
                }
                Ok(value)
            }
            Ok(_) => {
                let error = TapeError::ReadIntegrity("固定正文原设备执行通道已改变");
                self.latch_unconfirmed(&error);
                drop(lane.take());
                Err(error)
            }
            Err(error) => {
                // A confirmed rejection permits one authority observation;
                // unknown CDBs must not be followed by another device query.
                let authority = if confirmed_response(cdb, &error) {
                    self.check_authority(&self.authority)
                } else {
                    Ok(())
                };
                self.latch_unconfirmed(&error);
                drop(lane.take());
                match authority {
                    Err(TapeError::OwnershipLost { device, detail }) => {
                        Err(TapeError::OwnershipLost {
                            device,
                            detail: format!("{detail}；设备命令同时失败：{error}"),
                        })
                    }
                    _ => Err(error),
                }
            }
        }
    }

    fn dispatch_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
        let Some(writes) = self.writes else {
            return self.inner.execute_write(cdb, data, timeout);
        };
        let dispatch = self.inner.execute_write_with_dispatch(cdb, data, timeout);
        // Reservation conflict and complete current UA both reject this
        // conditional REGISTER before execution.
        // Never reset the latch for earlier writes or uncertain sense.
        if let crate::scsi::transport::ScsiWriteDispatch::Dispatched(result) = &dispatch {
            let rejected_register = matches!(cdb, [0x5f,action,..] if action & 0x1f == crate::scsi::reservation::SA_OUT_REGISTER)
                && result.as_ref().is_err_and(|e| {
                    matches!(e, TapeError::ReservationConflict { .. })
                        || crate::scsi::reservation::current_unit_attention(e)
                });
            if !rejected_register {
                writes.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        dispatch.into_result()
    }

    fn finish(
        &self,
        cdb: &[u8],
        result: Result<ScsiResult>,
        latch_unit_attention: bool,
    ) -> Result<ScsiResult> {
        #[cfg(feature = "fdb")]
        if let Some(check) = self.completion_check {
            match &result {
                Ok(value) => {
                    if let Err(error) = check(cdb, value) {
                        self.latch_unconfirmed(&error);
                        return Err(error);
                    }
                }
                Err(error) => {
                    self.latch_unconfirmed(error);
                    return result;
                }
            }
        }
        let result = match result {
            Ok(value) if latch_unit_attention && value.sense.sense_key == 6 => {
                Err(TapeError::ScsiCommand {
                    status: value.status,
                    sense_key: value.sense.sense_key,
                    asc: value.sense.asc,
                    ascq: value.sense.ascq,
                    sense: Some(Box::new(value.sense)),
                })
            }
            result => result,
        };

        if let Err(error) = &result
            && (!confirmed_response(cdb, error)
                || latch_unit_attention
                    && matches!(error, TapeError::ScsiCommand { sense_key: 6, .. }))
        {
            self.latch_unconfirmed(error);
            return result;
        }
        // A confirmed rejection can coincide with loss of authority. Surface
        // both before the caller drops this guard or waits on a catalog write.
        match (result, self.check()) {
            (Err(error), Err(TapeError::OwnershipLost { device, detail })) => {
                Err(TapeError::OwnershipLost {
                    device,
                    detail: format!("{detail}；设备命令同时失败：{error}"),
                })
            }
            (Err(error), _) => Err(error),
            (Ok(value), checked) => {
                checked?;
                Ok(value)
            }
        }
    }
}

impl<F: Fn() -> Result<()>> ScsiTransport for Guard<'_, F> {
    crate::scsi::transport::forward_fc_path!(inner);
    #[cfg(feature = "fdb")]
    fn guarded_holder_snapshot(
        &self,
        request: reservation::HolderSnapshot<'_>,
    ) -> Option<Result<()>> {
        let checkpoint = self.checkpoint_holder.as_ref()?;
        if self.fixed_body_authority.is_some() {
            return None;
        }
        // This child exists only for the complete snapshot. It keeps the same
        // writer checks, command hooks and guarded transport for every PR IN.
        // Even an identical raw CDB on the parent retains full PR pre/post.
        let snapshot = Guard {
            preflight: self.preflight,
            completion_check: self.completion_check,
            ..Guard::new_bracketed_read(self.inner, checkpoint.writer)
        };
        // Latch parser errors too, even if a caller discards the probe result.
        let result = self.check_authority(&|| request.verify(&snapshot, checkpoint.key));
        if !snapshot.commands_resolved() {
            self.command_unconfirmed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        Some(result)
    }

    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, || self.inner.execute_no_data(cdb, timeout))
    }
    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, || self.inner.execute_read(cdb, data, timeout))
    }
    fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
        #[cfg(feature = "fdb")]
        if let Some(task) = self.fixed_body_authority
            && self.inner.execution_guard().is_some()
            && Self::is_fixed_body_write(cdb, data.len())
        {
            return self.invoke_fixed_body_write(cdb, data, timeout, task);
        }
        self.invoke(cdb, || self.dispatch_write(cdb, data, timeout))
    }
    fn identity(&self) -> &str {
        self.inner.identity()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.inner.medium_change_token()
    }

    fn supports_single_medium_mutation(&self) -> bool {
        self.inner.supports_single_medium_mutation()
    }

    fn verify_single_medium_mutation(
        &self,
        opcode: u8,
        previous: [u8; 32],
        previous_session: u64,
        current: [u8; 32],
        current_session: u64,
    ) -> bool {
        self.inner.verify_single_medium_mutation(
            opcode,
            previous,
            previous_session,
            current,
            current_session,
        )
    }

    fn ie_station_continuity(&self, address: u16) -> Option<[u8; 24]> {
        self.check().ok()?;
        self.inner.ie_station_continuity(address)
    }
    fn changer_inventory_revision(&self) -> Option<[u8; 24]> {
        self.check().ok()?;
        self.inner.changer_inventory_revision()
    }
    fn storage_placement(&self, address: u16) -> Option<[u8; 24]> {
        self.check().ok()?;
        self.inner.storage_placement(address)
    }
    fn session_epoch(&self) -> Option<u64> {
        self.inner.session_epoch()
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.inner.execution_guard()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TapeError;
    use crate::scsi::device::ScsiResult;

    #[cfg(feature = "fdb")]
    #[test]
    fn unload_final_holder_read_cannot_retry_across_medium_change() {
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimLibrary};
        use crate::scsi::{cdb, reservation};
        let library = SimLibrary::new(1, 1, 1);
        let device = library.drive(0);
        let key = reservation::ReservationKey(42);
        reservation::fence(&device, key).unwrap();
        let checked = Guard::new_bracketed_read(&device, || {
            reservation::verify_holder_without_ua_retry(&device, key)
        });
        checked.verify_proof().unwrap();
        device.inject(Fault {
            opcode: cdb::opcode::PERSISTENT_RESERVE_IN,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x28,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        assert!(checked.verify_proof().is_err());
        reservation::verify_holder(&device, key).unwrap();
        assert!(checked.verify_proof().is_err());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn deferred_checkpoint_verifies_one_holder_snapshot_and_still_guards_raw_pr() {
        use crate::daemon::executor::monitor::Tracked;
        use crate::daemon::permission::{GuardedTransport, Permission, Phase};
        use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
        use crate::scsi::{cdb, reservation};
        use std::cell::Cell;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let device = library.drive(0);
        let key = reservation::ReservationKey(42);
        reservation::fence(&device, key).unwrap();
        let trace = device.fixture_command_log_handle();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(10)));
        let guarded = GuardedTransport::new(Box::new(device), permit, 1);
        let tracked = Tracked::new(&guarded, "deferred-index");
        let checks = Cell::new(0);
        let check_task = || -> Result<()> {
            checks.set(checks.get() + 1);
            Ok(())
        };
        let checked = Guard::new_bracketed_read(&tracked, || {
            check_task()?;
            reservation::verify_holder_without_ua_retry(&guarded, key)
        })
        .with_checkpoint_holder(key, &check_task);
        let pr = cdb::opcode::PERSISTENT_RESERVE_IN;
        trace.lock().unwrap().clear();
        reservation::verify_holder_without_ua_retry(&checked, key).unwrap();
        assert_eq!(*trace.lock().unwrap(), [pr, pr]);
        assert_eq!(
            checks.get(),
            4,
            "check the writer before and after each PR IN"
        );

        trace.lock().unwrap().clear();
        checked
            .execute_read(&cdb::persistent_reserve_in(0, 1024), &mut [0; 1024], 1_000)
            .unwrap();
        assert_eq!(*trace.lock().unwrap(), [pr, pr, pr, pr, pr]);

        trace.lock().unwrap().clear();
        checked
            .execute_no_data(&cdb::test_unit_ready(), 1_000)
            .unwrap();
        assert_eq!(
            *trace.lock().unwrap(),
            [pr, pr, cdb::opcode::TEST_UNIT_READY, pr, pr]
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn deferred_checkpoint_latches_holder_or_command_failure_before_next_dispatch() {
        use crate::daemon::executor::monitor::Tracked;
        use crate::daemon::permission::{GuardedTransport, Permission, Phase};
        use crate::scsi::cdb::{self, opcode::PERSISTENT_RESERVE_IN as PR};
        use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimLibrary};
        use std::cell::Cell;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        #[derive(Clone, Copy, Debug)]
        enum Loss {
            Writer(u8),
            Permit,
            Preflight,
            Completion,
            Transport,
            Key,
            Registration,
            FcPath,
        }
        for (loss, reads) in [
            (Loss::Writer(1), 0),
            (Loss::Writer(2), 1),
            (Loss::Writer(3), 1),
            (Loss::Writer(4), 2),
            (Loss::Permit, 1),
            (Loss::Preflight, 0),
            (Loss::Completion, 1),
            (Loss::Transport, 1),
            (Loss::Key, 0),
            (Loss::Registration, 1),
            (Loss::FcPath, 1),
        ] {
            let library = SimLibrary::new(1, 1, 1);
            let device = library.drive(0);
            let key = ReservationKey(42);
            reservation::fence(&device, key).unwrap();
            let trace = device.fixture_command_log_handle();
            if matches!(loss, Loss::Registration) {
                reservation::release_and_unregister(&device, key).unwrap();
            }
            if matches!(loss, Loss::Transport) {
                device.inject(Fault {
                    opcode: PR,
                    action: FaultAction::HostError(1),
                    after: 0,
                    remaining: 1,
                });
            }
            let permit = Arc::new(Permission::default());
            assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(10)));
            let mut guarded = GuardedTransport::new(Box::new(device), permit.clone(), 1);
            if matches!(loss, Loss::FcPath) {
                guarded.fence_nexus = Some(reservation::FcPrNexus::read(&guarded).unwrap());
            }
            let tracked = Tracked::new(&guarded, "deferred-index");
            let checks = Cell::new(0);
            let writer = || {
                checks.set(checks.get() + 1);
                if matches!(loss, Loss::Writer(n) if checks.get() == n) {
                    return Err(TapeError::ReadIntegrity("原写入轮次已失效"));
                }
                if matches!(loss, Loss::Permit) && checks.get() == 2 {
                    permit.close(1);
                }
                Ok(())
            };
            let preflight = |_: &[u8]| {
                if matches!(loss, Loss::Preflight) {
                    return Err(TapeError::ReadIntegrity("命令前置条件失效"));
                }
                Ok(())
            };
            let completion = |_: &[u8], _: &ScsiResult| {
                if matches!(loss, Loss::Completion) {
                    return Err(TapeError::ReadIntegrity("命令未确认"));
                }
                Ok(())
            };
            let checked = Guard::new_bracketed_read(&tracked, || {
                writer()?;
                reservation::verify_holder_without_ua_retry(&guarded, key)
            })
            .with_checkpoint_holder(key, &writer)
            .with_preflight(&preflight)
            .with_completion_check(&completion);
            if matches!(loss, Loss::FcPath) {
                trace.lock().unwrap().clear();
                reservation::verify_holder_without_ua_retry(&checked, key).unwrap();
                assert_eq!(*trace.lock().unwrap(), [PR]);
                assert_eq!(checks.get(), 2);
                library.set_drive_pr_nexus(0, 0, 0x5000_0000_0000_0001, 1);
            }
            let requested = if matches!(loss, Loss::Key) {
                ReservationKey(43)
            } else {
                key
            };
            trace.lock().unwrap().clear();
            let error =
                reservation::verify_holder_without_ua_retry(&checked, requested).unwrap_err();
            assert!(
                matches!(error, TapeError::OwnershipLost { .. }),
                "{loss:?}: {error}"
            );
            assert!(checked.verify_proof().is_err());
            assert!(
                checked
                    .execute_no_data(&cdb::test_unit_ready(), 1_000)
                    .is_err()
            );
            assert_eq!(*trace.lock().unwrap(), vec![PR; reads], "{loss:?}");
            if matches!(loss, Loss::Transport | Loss::Completion) {
                assert!(!checked.commands_resolved());
            }
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn managed_fixed_write_checks_original_task_per_cdb_and_pr_at_boundaries() {
        use crate::daemon::executor::monitor::Tracked;
        use crate::daemon::permission::{GuardedTransport, Permission, Phase};
        use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary};
        use crate::scsi::{cdb, reservation};
        use crate::tape::commands::{BATCH_RECORD_BYTES, TapeDrive};
        use std::cell::Cell;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let device = library.drive(0);
        let key = reservation::ReservationKey(42);
        reservation::fence(&device, key).unwrap();
        let trace = device.fixture_command_log_handle();
        let permit = Arc::new(Permission::default());
        assert!(permit.renew(1, Phase::Serving, Instant::now() + Duration::from_secs(10)));
        let guarded = GuardedTransport::new(Box::new(device), permit.clone(), 1);
        let tracked = Tracked::new(&guarded, "write");
        let checks = Cell::new(0);
        let check_task = || -> Result<()> {
            checks.set(checks.get() + 1);
            Ok(())
        };
        let full_authority = || {
            check_task()?;
            reservation::verify_holder_without_ua_retry(&guarded, key)
        };
        let checked = Guard::new_bracketed_read(&tracked, full_authority)
            .with_fixed_body_authority(&check_task);
        let tape = TapeDrive::new(&checked);
        let payload = vec![0x5a; BATCH_RECORD_BYTES];
        let mut command_checks = 0;
        tape.with_fixed_batches(
            || Ok(()),
            || {
                let before = checks.get();
                for _ in 0..3 {
                    tape.write_fixed_batch(&payload)?;
                }
                command_checks = checks.get() - before;
                Ok(())
            },
        )
        .unwrap()
        .unwrap();
        checked
            .execute_no_data(&cdb::write_filemarks(0), 1_000)
            .unwrap()
            .require_good()
            .unwrap();
        checked.verify_proof().unwrap();
        let commands = trace.lock().unwrap();
        let writes: Vec<_> = commands
            .iter()
            .enumerate()
            .filter_map(|(index, opcode)| (*opcode == cdb::opcode::WRITE_6).then_some(index))
            .collect();
        assert_eq!(writes.len(), 3);
        assert_eq!(
            command_checks, 6,
            "original task must be checked before and after each WRITE"
        );
        assert!(commands[..writes[0]].contains(&cdb::opcode::PERSISTENT_RESERVE_IN));
        assert!(
            !commands[writes[0] + 1..writes[2]].contains(&cdb::opcode::PERSISTENT_RESERVE_IN),
            "physical PR checks must be outside the continuous fixed WRITE window: {commands:?}"
        );
        assert!(commands[writes[2] + 1..].contains(&cdb::opcode::PERSISTENT_RESERVE_IN));
        drop(commands);

        // With active original FDB task authority, the target still rejects
        // writes once a distinct I_T nexus takes the exclusive reservation.
        // After that rejection even a subsequent attempted WRITE may not be
        // dispatched, and an ordinary mode restore cannot bypass the latch.
        tape.with_fixed_batches(
            || Ok(()),
            || -> Result<()> {
                tape.write_fixed_batch(&payload)?;
                let contender = library.drive_as(0, 1);
                let next_key = reservation::ReservationKey(43);
                reservation::fence(&contender, next_key)?;
                reservation::verify_holder(&contender, next_key)?;
                let error = tape.write_fixed_batch(&payload).unwrap_err();
                assert!(reservation::ownership_lost(&error), "{error}");
                let count = trace.lock().unwrap().len();
                assert!(tape.write_fixed_batch(&payload).is_err());
                assert_eq!(
                    trace.lock().unwrap().len(),
                    count,
                    "latched guard dispatched another command"
                );
                Err(error)
            },
        )
        .unwrap_err();
        assert!(checked.verify_proof().is_err());
    }

    #[test]
    fn readiness_and_safe_unit_attention_require_complete_current_sense() {
        struct Response {
            key: u8,
            asc: u8,
            ascq: u8,
            response: u8,
            length: usize,
        }
        impl ScsiTransport for Response {
            fn identity(&self) -> &str {
                "response-fixture"
            }
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                let mut raw = [0; 18];
                raw[0] = self.response;
                raw[2] = self.key;
                raw[7] = 10;
                raw[12] = self.asc;
                raw[13] = self.ascq;
                Err(TapeError::ScsiCommand {
                    status: 2,
                    sense_key: self.key,
                    asc: self.asc,
                    ascq: self.ascq,
                    sense: Some(Box::new(crate::scsi::sense::SenseInfo::from_bytes(
                        &raw[..self.length],
                    ))),
                })
            }
            fn execute_read(&self, cdb: &[u8], _: &mut [u8], timeout: u32) -> Result<ScsiResult> {
                self.execute_no_data(cdb, timeout)
            }
            fn execute_write(&self, cdb: &[u8], _: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.execute_no_data(cdb, timeout)
            }
        }
        for (opcode, key, asc, ascq, response, length, known) in [
            (0x00, 2, 4, 1, 0x70, 18, true),
            (0x1b, 2, 4, 1, 0x70, 18, false),
            (0x1b, 6, 0x28, 0, 0x70, 18, true),
            (0xb8, 6, 0x28, 0, 0x70, 18, true),
            (0x8c, 6, 0x28, 0, 0x70, 18, true),
            (0x08, 6, 0x28, 0, 0x70, 18, false),
            (0x0a, 6, 0x28, 0, 0x70, 18, false),
            (0x10, 6, 0x28, 0, 0x70, 18, false),
            (0x11, 6, 0x28, 0, 0x70, 18, false),
            (0x19, 6, 0x28, 0, 0x70, 18, false),
            (0x00, 6, 0x29, 0, 0x70, 18, false),
            (0x00, 6, 0x2a, 3, 0x70, 18, false),
            (0x00, 2, 4, 1, 0x71, 18, false),
            (0x1b, 6, 0x28, 0, 0x71, 18, false),
            (0x00, 2, 4, 1, 0x70, 13, false),
            (0x1b, 6, 0x28, 0, 0x70, 17, false),
        ] {
            let device = Response {
                key,
                asc,
                ascq,
                response,
                length,
            };
            let checked = Guard::new(&device, || Ok(()));
            assert!(checked.execute_no_data(&[opcode], 100).is_err());
            assert_eq!(
                checked.verify_proof().is_ok(),
                known,
                "opcode={opcode:x}, key={key}, response={response:x}, length={length}"
            );
            if key == 6 && known {
                let bracketed = Guard::new_bracketed_read(&device, || Ok(()));
                assert!(bracketed.execute_no_data(&[opcode], 100).is_err());
                assert!(bracketed.verify_proof().is_err());
            }
        }
    }
}
