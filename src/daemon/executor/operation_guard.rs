use crate::error::{Result, TapeError};
use crate::scsi::device::ScsiResult;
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

/// 每条 CDB 前后核实原任务；一次失权即锁定此实例，不能因依赖恢复自行续写。
pub(in crate::daemon) struct Guard<'a, F> {
    inner: &'a dyn ScsiTransport,
    authority: F,
    writes: Option<&'a std::sync::atomic::AtomicBool>,
    preflight: Option<Preflight<'a>>,
    lost: Mutex<Option<String>>,
    latch_unit_attention: bool,
}

impl<'a, F: Fn() -> Result<()>> Guard<'a, F> {
    pub(in crate::daemon) fn new(inner: &'a dyn ScsiTransport, authority: F) -> Self {
        Self {
            inner,
            authority,
            writes: None,
            preflight: None,
            lost: Mutex::new(None),
            latch_unit_attention: false,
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

    fn check(&self) -> Result<()> {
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
        if let Err(error) = (self.authority)() {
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

    fn latch_unconfirmed(&self, error: &TapeError) {
        if let Ok(mut lost) = self.lost.lock() {
            *lost = Some(format!("原设备命令结果未确认: {error}"));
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
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, || self.inner.execute_no_data(cdb, timeout))
    }
    fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, || self.inner.execute_read(cdb, data, timeout))
    }
    fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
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
