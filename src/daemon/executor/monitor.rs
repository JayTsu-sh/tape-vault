//! All probes run on the existing fenced owner, between foreground requests.
//! Never LOAD, position, MOVE, write, or mount a cartridge just for monitoring.
use super::*;
use crate::ltfs::mam::{ATTR_MAXIMUM_CAPACITY, ATTR_REMAINING_CAPACITY, Mam};
use crate::managed_catalog::{
    TapeCapacity, TapeMonitorError, TapeMonitorSample, WriteFault, WriteTransferEvidence,
};
use crate::scsi::cdb::opcode;
use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
pub(in crate::daemon) struct BodyReadTiming {
    positioned_at: Option<Instant>,
    last_read_returned: Option<Instant>,
    pr_since_read: Duration,
    pub first_read_delay: Duration,
    pub read_time: Duration,
    pub read_gaps: Duration,
    pub gap_pr_time: Duration,
    pub calls: u64,
    pub requested_bytes: u64,
}

impl BodyReadTiming {
    pub fn elapsed(self) -> Duration {
        self.last_read_returned
            .zip(self.positioned_at)
            .map_or(Duration::ZERO, |(end, start)| end - start)
    }

    pub fn command_span(self) -> Duration {
        self.elapsed().saturating_sub(self.first_read_delay)
    }

    pub fn since_last_read(self) -> Duration {
        self.last_read_returned
            .map_or(Duration::ZERO, |end| end.elapsed())
    }
}

#[derive(Clone)]
pub(in crate::daemon) struct WriteFaultObservation {
    pub(in crate::daemon) fault: WriteFault,
    pub(in crate::daemon) error: TapeMonitorError,
    pub(in crate::daemon) transfer: Option<WriteTransferEvidence>,
}

/// Captures the actual failing opcode, rather than guessing from an outer
/// upload/read label (mount and commit also issue MAM and positioning CDBs).
pub(in crate::daemon) struct Tracked<'a> {
    device: &'a dyn ScsiTransport,
    operation: &'a str,
    error: Mutex<Option<TapeMonitorError>>,
    write_fault: Mutex<Option<WriteFaultObservation>>,
    body: Cell<Option<BodyReadTiming>>,
    #[cfg(all(test, feature = "fdb"))]
    fixture_reads: Cell<u64>,
    #[cfg(feature = "fdb")]
    last_write: Cell<Option<Instant>>,
}
impl<'a> Tracked<'a> {
    pub fn new(device: &'a dyn ScsiTransport, operation: &'a str) -> Self {
        Self {
            device,
            operation,
            error: Mutex::new(None),
            write_fault: Mutex::new(None),
            body: Cell::new(None),
            #[cfg(all(test, feature = "fdb"))]
            fixture_reads: Cell::new(0),
            #[cfg(feature = "fdb")]
            last_write: Cell::new(None),
        }
    }
    /// Arm just before confirming the target, after any discarded gap records.
    pub fn time_body_from_position(&self) {
        self.body.set(Some(BodyReadTiming::default()));
    }
    fn returned(&self, cdb: &[u8], result: &Result<crate::scsi::device::ScsiResult>) {
        // A mismatched READ POSITION can lead to LOCATE. Only the last
        // positioning command before the first payload READ sets the clock.
        if matches!(
            cdb.first().copied(),
            Some(opcode::READ_POSITION | opcode::LOCATE_16)
        ) && result
            .as_ref()
            .is_ok_and(|reply| reply.status == crate::scsi::sg_io::SCSI_STATUS_GOOD)
            && let Some(mut body) = self.body.get()
            && body.last_read_returned.is_none()
        {
            body.positioned_at = Some(Instant::now());
            self.body.set(Some(body));
        }

        if let Err(error) = result {
            self.note_error(cdb, error, None);
        }
    }

    fn note_error(
        &self,
        cdb: &[u8],
        error: &TapeError,
        response: Option<(&crate::scsi::device::ScsiResult, usize)>,
    ) {
        // Reservation loss belongs to the execution fence, not the tape.
        if ownership_lost(error) {
            return;
        }
        if cdb.starts_with(&[0x5e, crate::scsi::reservation::SA_IN_READ_FULL_STATUS])
            && crate::scsi::reservation::full_status_unsupported(error)
        {
            return;
        }
        if (cdb == crate::scsi::cdb::mode_sense_10(0x3f, 16)
            || cdb == crate::scsi::cdb::mode_select_10(true, false, 16))
            && crate::tape::commands::block_mode_rejected(error)
        {
            return;
        }
        let (status, sense_key, asc, ascq, sense) = if let Some((reply, _)) = response {
            (
                Some(reply.status),
                Some(reply.sense.sense_key),
                Some(reply.sense.asc),
                Some(reply.sense.ascq),
                Some(&reply.sense),
            )
        } else {
            match error {
                TapeError::ScsiCommand {
                    status,
                    sense_key,
                    asc,
                    ascq,
                    sense,
                } => (
                    Some(*status),
                    Some(*sense_key),
                    Some(*asc),
                    Some(*ascq),
                    sense.as_deref(),
                ),
                TapeError::ScsiWriteResidual { status, sense, .. } => (
                    Some(*status),
                    Some(sense.sense_key),
                    Some(sense.asc),
                    Some(sense.ascq),
                    Some(sense.as_ref()),
                ),
                TapeError::ScsiStatus { status, .. } => (Some(*status), None, None, None, None),
                _ => (None, None, None, None, None),
            }
        };
        let sg = sense.and_then(|sense| sense.sg_completion());
        // An SG residual may accompany a failed write. When present, use the
        // signed original rather than a normalized reply count; it is a
        // transfer diagnostic, not physical write progress.
        let transfer = if let Some(sg) = sg {
            if response.is_some()
                || matches!(
                    cdb.first(),
                    Some(&opcode::WRITE_6 | &opcode::WRITE_FILEMARKS_6 | &opcode::WRITE_ATTRIBUTE)
                )
            {
                sg.reported_transferred()
                    .map(|bytes| WriteTransferEvidence {
                        requested_bytes: u64::from(sg.requested_len()),
                        transferred_bytes: u64::from(bytes),
                    })
            } else {
                None
            }
        } else {
            response.map(|(reply, requested)| WriteTransferEvidence {
                requested_bytes: requested as u64,
                transferred_bytes: reply.transferred as u64,
            })
        };
        let message = if let Some(transfer) = transfer {
            format!(
                "requested={} transferred={} residual={}; {error}",
                transfer.requested_bytes,
                transfer.transferred_bytes,
                i128::from(transfer.requested_bytes) - i128::from(transfer.transferred_bytes)
            )
        } else if let Some(sg) = sg {
            let transferred = sg
                .reported_transferred()
                .map_or_else(|| "unknown".into(), |bytes| bytes.to_string());
            format!(
                "requested={} transferred={} residual={}; {error}",
                sg.requested_len(),
                transferred,
                sg.resid()
            )
        } else {
            error.to_string()
        };
        let evidence = TapeMonitorError {
            operation: self.operation.into(),
            cdb: cdb.to_vec(),
            observed_at: crate::ltfs::label::ltfs_time_now(),
            status,
            sense_key,
            asc,
            ascq,
            raw_sense: sense.map(|s| s.raw_bytes().to_vec()).unwrap_or_default(),
            received_sense_len: sense.map_or(0, |s| s.received_len()),
            message: message.chars().take(500).collect(),
        };
        // Normal read/SPACE EOD probes during an LTFS mount can return a
        // complete current BLANK CHECK (EOD). The old mount intentionally
        // consumes that response without attributing a write fault.
        let expected_read_eod =
            matches!(cdb.first().copied(), Some(opcode::READ_6 | opcode::SPACE_6))
                && evidence.status == Some(2)
                && sense.and_then(|sense| sense.current_condition()) == Some((8, 0, 5));
        if self.managed_write() && !expected_read_eod {
            let path_lost = matches!(error, TapeError::ScsiHost(1 | 0x0e | 0x0f));
            let fault = WriteFault::classify(&evidence, path_lost).or_else(|| {
                if matches!(error, TapeError::ScsiWriteResidual { .. }) {
                    return Some(WriteFault::Unknown);
                }
                // A refusal with a nonzero reported SG write transfer is
                // ambiguous even when the full write was transferred.
                transfer
                    .filter(|value| {
                        value.transferred_bytes != 0
                            && (value.transferred_bytes != value.requested_bytes
                                || (sg.is_some()
                                    && matches!(
                                        cdb.first(),
                                        Some(&opcode::WRITE_6 | &opcode::WRITE_ATTRIBUTE)
                                    )))
                    })
                    .map(|_| WriteFault::Unknown)
            });
            if let Some(fault) = fault {
                let mut saved = self.write_fault.lock().unwrap_or_else(|e| e.into_inner());
                if saved.is_none() {
                    *saved = Some(WriteFaultObservation {
                        fault,
                        error: evidence.clone(),
                        transfer,
                    });
                }
            }
        }
        *self.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(evidence);
    }

    /// Strict command failures can be represented as an Ok transport reply.
    /// Validate before the caller loses the reply, and preserve the original
    /// status, raw sense and transfer counts together even on a short reply.
    fn finish_strict(
        &self,
        cdb: &[u8],
        result: Result<crate::scsi::device::ScsiResult>,
        requested: usize,
        exact: bool,
    ) -> Result<crate::scsi::device::ScsiResult> {
        if let Ok(reply) = &result {
            let expected = if exact {
                requested
            } else {
                reply.transferred.min(requested)
            };
            if let Err(error) =
                crate::tape::commands::require_strict_deferred_response(reply, expected)
            {
                self.note_error(cdb, &error, Some((reply, requested)));
                return Err(error);
            }
        }
        self.returned(cdb, &result);
        result
    }
    fn managed_write(&self) -> bool {
        matches!(
            self.operation,
            "write"
                | "deferred-index"
                | "deferred-ip-maintenance"
                | "recover-writer"
                | "verify-writer-boundary"
        )
    }
    pub fn write_fault(&self) -> Option<WriteFaultObservation> {
        self.write_fault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    #[cfg(feature = "fdb")]
    pub fn last_write(&self) -> Option<Instant> {
        self.last_write.get()
    }
    #[cfg(all(test, feature = "fdb"))]
    pub(in crate::daemon) fn fixture_read_count(&self) -> u64 {
        self.fixture_reads.get()
    }
    pub fn body_read_timing(&self) -> BodyReadTiming {
        self.body.get().unwrap_or_default()
    }
    pub fn error(&self) -> Option<TapeMonitorError> {
        self.error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
impl ScsiTransport for Tracked<'_> {
    crate::scsi::transport::forward_fc_path!(device);
    fn wait_for_device_path(&self, deadline: Instant) -> Result<bool> {
        self.device.wait_for_device_path(deadline)
    }

    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<crate::scsi::device::ScsiResult> {
        let result = self.device.execute_no_data(cdb, timeout);
        if self.managed_write() {
            // The ordinary LTFS back_fm contract checks READ POSITION after
            // reverse SPACE. A complete current NO SENSE + EOM is the normal
            // BOP response, not successful persistence or a write fault.
            let at_bop = cdb == crate::scsi::cdb::space(1, -1)
                && result.as_ref().is_ok_and(|reply| {
                    reply.status == crate::scsi::sg_io::SCSI_STATUS_CHECK_CONDITION
                        && reply.transferred == 0
                        && reply.valid_transfer_count()
                        && reply.sense.eom
                        && !reply.sense.ili
                        && !reply.sense.filemark
                        && matches!(reply.sense.current_condition(), Some((0, 0, 0 | 4)))
                });
            if !at_bop {
                return self.finish_strict(cdb, result, 0, true);
            }
        }
        self.returned(cdb, &result);
        result
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        out: &mut [u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        #[cfg(all(test, feature = "fdb"))]
        if cdb.first() == Some(&opcode::READ_6) {
            self.fixture_reads.set(self.fixture_reads.get() + 1);
        }
        let measured = self
            .body
            .get()
            .filter(|body| body.positioned_at.is_some())
            .filter(|_| {
                matches!(
                    cdb.first().copied(),
                    Some(opcode::READ_6 | opcode::PERSISTENT_RESERVE_IN)
                )
            })
            .map(|body| (body, Instant::now()));
        let result = self.device.execute_read(cdb, out, timeout);
        if let Some((mut body, start)) = measured {
            let end = Instant::now();
            if cdb.first() == Some(&opcode::READ_6) {
                if let Some(previous) = body.last_read_returned {
                    body.read_gaps += start - previous;
                    body.gap_pr_time += body.pr_since_read;
                } else if let Some(located) = body.positioned_at {
                    body.first_read_delay = start - located;
                }
                body.calls += 1;
                body.requested_bytes += out.len() as u64;
                body.read_time += end - start;
                body.last_read_returned = Some(end);
                body.pr_since_read = Duration::ZERO;
            } else {
                body.pr_since_read += end - start;
            }
            self.body.set(Some(body));
        }
        if self.managed_write() {
            match cdb.first().copied() {
                Some(opcode::READ_POSITION) => {
                    return self.finish_strict(cdb, result, out.len(), true);
                }
                Some(opcode::READ_ATTRIBUTE | opcode::MODE_SENSE_6 | opcode::MODE_SENSE_10) => {
                    return self.finish_strict(cdb, result, out.len(), false);
                }
                _ => {}
            }
        }
        self.returned(cdb, &result);
        result
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
    ) -> Result<crate::scsi::device::ScsiResult> {
        let result = self.device.execute_write(cdb, data, timeout);
        let managed = self.managed_write();
        let result = if managed {
            self.finish_strict(cdb, result, data.len(), true)
        } else {
            result
        };
        #[cfg(feature = "fdb")]
        if cdb.first() == Some(&opcode::WRITE_6)
            && result
                .as_ref()
                .is_ok_and(|reply| reply.status == crate::scsi::sg_io::SCSI_STATUS_GOOD)
        {
            self.last_write.set(Some(Instant::now()));
        }
        // A block-mode change requires GOOD; NO SENSE is acceptable for
        // some READ replies but cannot prove the new mode was selected.
        let result = if cdb == crate::scsi::cdb::mode_select_10(true, false, 16) {
            result.and_then(crate::scsi::device::ScsiResult::into_good)
        } else {
            result
        };
        if !managed {
            self.returned(cdb, &result);
        }
        result
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
    fn session_epoch(&self) -> Option<u64> {
        self.device.session_epoch()
    }
    fn medium_change_token(&self) -> Option<[u8; 32]> {
        self.device.medium_change_token()
    }
    fn supports_single_medium_mutation(&self) -> bool {
        self.device.supports_single_medium_mutation()
    }
    fn verify_single_medium_mutation(
        &self,
        opcode: u8,
        previous: [u8; 32],
        previous_session: u64,
        current: [u8; 32],
        current_session: u64,
    ) -> bool {
        self.device.verify_single_medium_mutation(
            opcode,
            previous,
            previous_session,
            current,
            current_session,
        )
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.device.execution_guard()
    }
}

fn lost(error: impl std::fmt::Display) -> ReadError {
    ReadError::Lost(format!("磁带监控权威不可用: {error}"))
}

pub(super) async fn index_state(
    epoch: u64,
    control: &DeviceCatalog,
    barcode: &str,
    index: crate::managed_catalog::ActiveIndexIdentity,
    import_required: bool,
) -> std::result::Result<(), ReadError> {
    control
        .catalog
        .record_tape_monitor(
            &control.serial,
            control.route,
            epoch,
            barcode,
            index.volume_uuid,
            None,
            None,
            Some((index, import_required)),
        )
        .await
        .map_err(lost)?;
    Ok(())
}

pub(in crate::daemon) fn capacity(
    device: &dyn ScsiTransport,
    partition: u8,
) -> Result<TapeCapacity> {
    let mam = Mam::with_partition(device, partition);
    // Both values must be present and checked. Never substitute zero for an
    // unavailable attribute or use saturating arithmetic as a capacity proof.
    let maximum = mam.read_u64(ATTR_MAXIMUM_CAPACITY)?;
    let remaining = mam.read_u64(ATTR_REMAINING_CAPACITY)?;
    let (maximum, remaining) = maximum
        .zip(remaining)
        .and_then(|(m, r)| m.checked_mul(1 << 20).zip(r.checked_mul(1 << 20)))
        .filter(|(m, r)| *m > 0 && *m <= i64::MAX as u64 && r <= m)
        .ok_or_else(|| {
            TapeError::NotReady(format!("分区 {partition} 的真实 MAM 容量缺失或无效"))
        })?;
    Ok(TapeCapacity {
        partition,
        maximum,
        remaining,
    })
}

fn collect<T>(
    result: Result<T>,
    errors: &mut Vec<String>,
) -> std::result::Result<Option<T>, ReadError> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(e) if ownership_lost(&e) => Err(lost(e)),
        Err(e) => {
            errors.push(e.to_string().chars().take(240).collect());
            Ok(None)
        }
    }
}

pub(in crate::daemon) fn capture_sample(
    device: &dyn ScsiTransport,
    drive: &str,
) -> std::result::Result<TapeMonitorSample, ReadError> {
    let tape = TapeDrive::new(device);
    let mut errors = Vec::new();
    // Ready is checked without loading. Unthreaded or absent cartridges are
    // not grounds to attribute a previous medium's alerts to this barcode.
    let ready = collect(tape.test_unit_ready(), &mut errors)? == Some(true);
    if !ready && errors.is_empty() {
        errors.push("磁带未就绪，保留未知状态".into());
    }
    let (alerts, write_protected, data, index) = if ready {
        // Single, full-size LOG SENSE only. No automatic retry after a possibly
        // consumed TapeAlert response, including malformed/truncated replies.
        let mut alerts = collect(tape.read_tape_alerts(), &mut errors)?;
        if let Some(alerts) = alerts.as_mut() {
            alerts.sort_unstable();
        }
        let wp = collect(tape.write_protected(), &mut errors)?;
        // This project's LTFS labels fix a=index/P0 and b=data/P1. We only
        // sample sessions already identity-verified by this owner.
        let data = collect(capacity(device, 1), &mut errors)?;
        let index = collect(capacity(device, 0), &mut errors)?;
        (alerts, wp, data, index)
    } else {
        (None, None, None, None)
    };
    Ok(TapeMonitorSample {
        drive_serial: drive.into(),
        observed_at: crate::ltfs::label::ltfs_time_now(),
        write_protected,
        data,
        index,
        alerts,
        errors,
    })
}

#[cfg(test)]
mod body_timing;

#[cfg(test)]
mod write_evidence;
