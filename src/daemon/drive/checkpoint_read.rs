//! A serialized GET may move the tape without invalidating the original
//! published directory. This receipt is only consumed by idle maintenance;
//! ordinary upload admission never sees the retained session.
use super::*;
use crate::ltfs::volume::DeferredVolumeSession;
use crate::scsi::cdb::{self, opcode};
use crate::scsi::device::ScsiResult;
use crate::scsi::transport::shared_medium_evidence;
use std::cell::Cell;

/// Read-only movement evidence for the same local execution lane. Optional
/// observation has no extra device commands and never retries a read.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Lane {
    epoch: u64,
    guard: (u64, usize),
    handle: uuid::Uuid,
    token: Option<[u8; 32]>,
}

impl Lane {
    fn current(device: &dyn ScsiTransport) -> Option<Self> {
        Some(Self {
            epoch: device.session_epoch()?,
            guard: device.execution_guard()?,
            handle: device.guarded_handle_id()?,
            token: shared_medium_evidence(device).ok()?,
        })
    }
}

pub(super) struct CheckpointReadSession {
    session: Box<DeferredVolumeSession>,
    lane: Lane,
    key: reservation::ReservationKey,
    vcr: Option<Vec<u8>>,
}

impl CheckpointReadSession {
    pub(super) fn begin(
        session: Box<DeferredVolumeSession>,
        device: &dyn ScsiTransport,
        key: reservation::ReservationKey,
    ) -> Option<Self> {
        session.paged_route_witness(device, key)?;
        Some(Self {
            session,
            lane: Lane::current(device)?,
            key,
            vcr: None,
        })
    }

    pub(super) fn observe<'a>(&self, device: &'a dyn ScsiTransport) -> Option<ReadObserver<'a>> {
        if Lane::current(device)? != self.lane {
            return None;
        }
        // GuardedTransport's proof id is invalidated by any sibling dispatch,
        // changed path, or unconfirmed command. Observe that existing proof
        // without pinning: an optional receipt must never alter GET admission
        // or suppress normal path revalidation. Idle maintenance pins the
        // same still-current proof before reanchoring EOD.
        Some(ReadObserver {
            device,
            lane: Cell::new(self.lane),
            failed: Cell::new(false),
        })
    }

    pub(super) fn finish_read(
        &mut self,
        device: &dyn ScsiTransport,
        read: &super::super::media_read::ReadSession,
        route: crate::managed_catalog::ActiveLibraryRoute,
        observed_epoch: Option<u64>,
    ) -> bool {
        let Some(now) = Lane::current(device) else {
            return false;
        };
        if Some(now.epoch) != observed_epoch
            || now.guard != self.lane.guard
            || now.handle != self.lane.handle
            || now.token != self.lane.token
        {
            return false;
        }
        let Some(vcr) = read.checkpoint_read_vcr(
            device,
            route,
            self.key,
            self.lane.epoch,
            self.session.checkpoint_read_base(),
            self.session.checkpoint_read_label(),
        ) else {
            return false;
        };
        if self
            .vcr
            .as_ref()
            .is_some_and(|previous| !crate::ltfs::mam::vcr_matches(previous, vcr))
        {
            return false;
        }
        self.vcr = Some(vcr.to_vec());
        self.lane = now;
        true
    }

    /// Consume only from an idle checkpoint. Validate actual EOD after the
    /// read, then hand the fully reanchored session to the original exact
    /// paged-prefix / seal / issue / retirement protocol.
    pub(super) fn restore(
        mut self,
        device: &dyn ScsiTransport,
        key: reservation::ReservationKey,
    ) -> Result<Option<Box<DeferredVolumeSession>>> {
        if self.key != key || Lane::current(device) != Some(self.lane) {
            return Ok(None);
        }
        let Some(vcr) = self.vcr.as_deref() else {
            return Ok(None);
        };
        if !self
            .session
            .checkpoint_read_reanchor(device, key, self.lane.epoch, vcr)?
        {
            return Ok(None);
        }
        Ok(Some(self.session))
    }
}

// Only the current, complete sense conditions used by strict variable-record
// reads may advance this optional receipt. A normal read remains free to
// accept device-specific boundary behavior; such behavior does not qualify
// the background checkpoint optimization.
fn confirmed_read_boundary(cdb: &[u8], requested: usize, reply: &ScsiResult) -> bool {
    let sense = &reply.sense;
    cdb.first() == Some(&opcode::READ_6)
        && cdb.get(1).is_some_and(|flags| flags & 1 == 0)
        && reply.status == 2
        && !sense.eom
        && reply.valid_transfer_count()
        && ((sense.filemark
            && !sense.ili
            && matches!(sense.current_condition(), Some((0, 0, 0 | 1)))
            && reply.transferred == 0)
            || (sense.ili
                && !sense.filemark
                && sense.current_condition() == Some((0, 0, 0))
                && sense.information.is_some_and(|info| {
                    info > 0
                        && (info as usize) < requested
                        && reply.transferred == requested - info as usize
                })))
}

fn known_sg_completion(reply: &ScsiResult) -> bool {
    reply.sense.sg_completion().is_none_or(|sg| {
        sg.status == reply.status
            && sg.host_status == 0
            && matches!(sg.driver_status, 0 | 0x08 | 0x80 | 0x88)
    })
}

pub(super) struct ReadObserver<'a> {
    device: &'a dyn ScsiTransport,
    lane: Cell<Lane>,
    failed: Cell<bool>,
}

impl ReadObserver<'_> {
    fn discard(&self) {
        self.failed.set(true);
    }

    pub(super) fn observed_epoch(&self) -> Option<u64> {
        (!self.failed.get() && Lane::current(self.device) == Some(self.lane.get()))
            .then(|| self.lane.get().epoch)
    }

    fn invoke(
        &self,
        cdb: &[u8],
        requested: usize,
        payload: Option<&[u8]>,
        call: impl FnOnce() -> Result<ScsiResult>,
    ) -> Result<ScsiResult> {
        let prior = self.lane.get();
        let block_mode = payload.is_some_and(|data| {
            cdb == cdb::mode_select_10(true, false, 16)
                && data.len() == 16
                && data[..3] == [0; 3]
                && data[4..7] == [0; 3]
                && data[7] == 8
                && data[8..13] == [0; 5]
                && [0, crate::tape::commands::BATCH_RECORD_BYTES]
                    .contains(&(u32::from_be_bytes([0, data[13], data[14], data[15]]) as usize))
        });
        let readonly = payload.is_none()
            && matches!(
                cdb.first().copied(),
                Some(
                    opcode::TEST_UNIT_READY
                        | opcode::INQUIRY
                        | opcode::MODE_SENSE_6
                        | opcode::MODE_SENSE_10
                        | opcode::LOG_SENSE
                        | opcode::PERSISTENT_RESERVE_IN
                        | opcode::READ_6
                        | opcode::REWIND
                        | opcode::SPACE_6
                        | opcode::READ_POSITION
                        | opcode::REPORT_DENSITY_SUPPORT
                        | opcode::LOCATE_16
                        | opcode::READ_ATTRIBUTE
                )
            );
        if self.observed_epoch().is_none() || (!readonly && !block_mode) {
            self.discard();
            return call();
        }
        let result = call();
        let Ok(reply) = result.as_ref() else {
            self.discard();
            return result;
        };
        // A confirmed variable-record ILI/filemark is an ordinary tape read
        // boundary, not a medium change. Other sense conditions discard the
        // optional proof (the existing reader still handles the reply).
        let boundary = confirmed_read_boundary(cdb, requested, reply);
        let clean = crate::tape::commands::require_strict_deferred_response(
            reply,
            if block_mode {
                requested
            } else {
                reply.transferred
            },
        )
        .is_ok()
            && reply.transferred <= requested;
        let moved = crate::scsi::transport::changes_session(cdb) || reply.status != 0;
        let Some(epoch) = prior.epoch.checked_add(u64::from(moved)) else {
            self.discard();
            return result;
        };
        let after = Lane { epoch, ..prior };
        if !known_sg_completion(reply)
            || (!clean && !boundary)
            || Lane::current(self.device) != Some(after)
        {
            self.discard();
        } else {
            self.lane.set(after);
        }
        result
    }
}

impl ScsiTransport for ReadObserver<'_> {
    crate::scsi::transport::forward_fc_path!(device);
    fn identity(&self) -> &str {
        self.device.identity()
    }
    fn execution_guard(&self) -> Option<(u64, usize)> {
        self.device.execution_guard()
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
    fn wait_for_device_path(&self, deadline: Instant) -> Result<bool> {
        let result = self.device.wait_for_device_path(deadline);
        if !matches!(result, Ok(false)) {
            self.discard();
        }
        result
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, 0, None, || self.device.execute_no_data(cdb, timeout))
    }
    fn execute_read(&self, cdb: &[u8], out: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, out.len(), None, || {
            self.device.execute_read(cdb, out, timeout)
        })
    }
    fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.invoke(cdb, data.len(), Some(data), || {
            self.device.execute_write(cdb, data, timeout)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecheckedPath {
        calls: Cell<usize>,
    }

    impl ScsiTransport for RecheckedPath {
        fn identity(&self) -> &str {
            "fixture"
        }
        fn session_epoch(&self) -> Option<u64> {
            Some(7)
        }
        fn execution_guard(&self) -> Option<(u64, usize)> {
            Some((1, 2))
        }
        fn guarded_handle_id(&self) -> Option<uuid::Uuid> {
            Some(uuid::Uuid::nil())
        }
        fn has_sg_session_epoch(&self) -> bool {
            true
        }
        fn wait_for_device_path(&self, _: Instant) -> Result<bool> {
            Ok(true)
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            self.calls.set(self.calls.get() + 1);
            Ok(ScsiResult {
                status: 0,
                sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
                transferred: 0,
                duration_ms: 0,
            })
        }
        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }

    #[test]
    fn path_recheck_disables_optional_read_receipt_without_rejecting_original_commands() {
        let device = RecheckedPath {
            calls: Cell::new(0),
        };
        let observer = ReadObserver {
            device: &device,
            lane: Cell::new(Lane::current(&device).unwrap()),
            failed: Cell::new(false),
        };
        assert_eq!(observer.observed_epoch(), Some(7));
        assert!(observer.wait_for_device_path(Instant::now()).unwrap());
        assert!(observer.observed_epoch().is_none());
        observer
            .execute_no_data(&cdb::test_unit_ready(), 1000)
            .unwrap()
            .require_good()
            .unwrap();
        assert_eq!(device.calls.get(), 1);
        assert!(observer.observed_epoch().is_none());
    }

    fn boundary_reply(raw: &[u8], transferred: usize) -> ScsiResult {
        ScsiResult {
            status: 2,
            sense: crate::scsi::sense::SenseInfo::from_bytes(raw),
            transferred,
            duration_ms: 0,
        }
    }

    #[test]
    fn read_receipt_accepts_only_complete_current_filemark_or_ili() {
        let command = cdb::read_6(false, 128);
        let filemark = [0x70, 0, 0x80, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let ili = [0xf0, 0, 0x20, 0, 0, 0, 64, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(confirmed_read_boundary(
            &command,
            128,
            &boundary_reply(&filemark, 0)
        ));
        assert!(confirmed_read_boundary(
            &command,
            128,
            &boundary_reply(&ili, 64)
        ));
        let mut deferred = filemark;
        deferred[0] = 0x71;
        let mut mixed = filemark;
        mixed[2] |= 0x20;
        let mut eom = filemark;
        eom[2] |= 0x40;
        let mut other_condition = filemark;
        other_condition[12] = 0x11;
        for raw in [
            &deferred[..],
            &filemark[..13],
            &mixed,
            &eom,
            &other_condition,
        ] {
            assert!(!confirmed_read_boundary(
                &command,
                128,
                &boundary_reply(raw, 0)
            ));
        }
        assert!(!confirmed_read_boundary(
            &command,
            128,
            &boundary_reply(&ili, 63)
        ));
        assert!(!confirmed_read_boundary(
            &command,
            128,
            &boundary_reply(&filemark, 1)
        ));
        assert!(!confirmed_read_boundary(
            &cdb::read_6(true, 1),
            128,
            &boundary_reply(&filemark, 0)
        ));

        // Non-current sense must still return the original GET response;
        // dropping the optimization must never turn a GET into an error.
        let device = RecheckedPath {
            calls: Cell::new(0),
        };
        let observer = ReadObserver {
            device: &device,
            lane: Cell::new(Lane::current(&device).unwrap()),
            failed: Cell::new(false),
        };
        let reply = observer
            .invoke(&command, 128, None, || Ok(boundary_reply(&deferred, 0)))
            .unwrap();
        assert_eq!(reply.status, 2);
        assert_eq!(reply.sense.raw_bytes(), deferred);
        assert_eq!(reply.transferred, 0);
        assert!(observer.observed_epoch().is_none());
    }

    #[test]
    fn read_receipt_rejects_unconfirmed_sg_host_or_driver_completion() {
        let raw = [0x70, 0, 0x80, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let mut hdr = crate::scsi::sg_io::SgIoHdr {
            status: 2,
            dxfer_len: 128,
            resid: 128,
            driver_status: 8,
            ..Default::default()
        };
        let make_reply = |hdr: &crate::scsi::sg_io::SgIoHdr| ScsiResult {
            status: 2,
            sense: crate::scsi::sense::SenseInfo::from_sg(&raw, hdr),
            transferred: 0,
            duration_ms: 0,
        };
        assert!(known_sg_completion(&make_reply(&hdr)));
        hdr.host_status = 3;
        assert!(!known_sg_completion(&make_reply(&hdr)));
        hdr.host_status = 0;
        hdr.driver_status = 4;
        assert!(!known_sg_completion(&make_reply(&hdr)));
    }
}
