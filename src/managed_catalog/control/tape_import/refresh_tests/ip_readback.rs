//! Intervene only at an observable physical boundary in the isolated SG fixture.
use crate::scsi::cdb::{self, opcode};
use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimCommandTiming, SimTransport};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum IpFault {
    Overwrite,
    RecoveryOverwrite,
    DataMutation,
    MoveBeforeSettlement,
    MissingBaseline,
    BaselineHostError,
    MissingFinal,
    FinalAttention,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum IpOutcome {
    WithHints,
    WithoutHints,
    RejectVcr,
    RejectMutation,
    RejectHost,
    RejectAttention,
}

impl IpOutcome {
    pub(super) fn expect_stop(
        self,
        error: Option<&crate::error::TapeError>,
        trace: &[SimCommandTiming],
    ) -> bool {
        use crate::error::TapeError;
        match self {
            Self::WithHints | Self::WithoutHints => return false,
            Self::RejectMutation => {
                assert!(
                    matches!(error, Some(TapeError::ReadIntegrity(_))),
                    "{error:?}"
                );
                assert_eq!(
                    trace.iter().filter(|c| c.cdb[0] == opcode::WRITE_6).count(),
                    1
                );
                assert!(!trace.iter().any(|c| c.cdb[0] == opcode::LOAD_UNLOAD));
                return true;
            }
            Self::RejectVcr => assert!(
                matches!(error, Some(TapeError::ReadIntegrity(msg)) if msg.contains("VCR")),
                "expected VCR error, got {error:?}"
            ),
            Self::RejectAttention => {
                let sense = error.and_then(TapeError::sense_info).expect("original UA");
                assert_eq!((sense.sense_key, sense.asc, sense.ascq), (6, 0x28, 0));
            }
            Self::RejectHost => assert!(
                matches!(error, Some(TapeError::ScsiHost(3))),
                "expected host error, got {error:?}"
            ),
        }
        let last = trace.last().unwrap();
        assert!(
            vcr_read(&last.cdb),
            "no more commands after failed VCR verification"
        );
        true
    }
}

fn vcr_read(cdb: &[u8]) -> bool {
    cdb[0] == opcode::READ_ATTRIBUTE && cdb[8..10] == crate::ltfs::mam::ATTR_VCR.to_be_bytes()
}

impl IpFault {
    // Force an already sealed plan for all remount cases.
    pub(super) fn scenario(self) -> (bool, IpOutcome) {
        match self {
            Self::DataMutation | Self::MoveBeforeSettlement => (false, IpOutcome::RejectMutation),
            Self::Overwrite => (false, IpOutcome::RejectVcr),
            Self::RecoveryOverwrite | Self::MissingFinal => (true, IpOutcome::RejectVcr),
            Self::FinalAttention => (true, IpOutcome::RejectAttention),
            Self::MissingBaseline => (true, IpOutcome::WithoutHints),
            Self::BaselineHostError => (true, IpOutcome::RejectHost),
        }
    }

    fn due(self, cdb: &[u8], trace: &[SimCommandTiming]) -> bool {
        if self == Self::MoveBeforeSettlement {
            return cdb[0] == opcode::PERSISTENT_RESERVE_IN
                && trace.last().is_some_and(|cmd| vcr_read(&cmd.cdb))
                && trace
                    .iter()
                    .any(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE);
        }
        if self == Self::DataMutation {
            return cdb[0] == opcode::LOCATE_16
                && cdb[3] == 0
                && trace
                    .iter()
                    .any(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE);
        }
        if matches!(self, Self::MissingBaseline | Self::BaselineHostError) {
            // Remount flushes both partitions after the IP WRITE.
            return vcr_read(cdb)
                && trace
                    .iter()
                    .rev()
                    .take_while(|cmd| cmd.cdb[0] != opcode::WRITE_6)
                    .filter(|cmd| cmd.cdb == cdb::write_filemarks(0))
                    .count()
                    >= 2;
        }
        let Some(mam) = trace
            .iter()
            .rposition(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE && cmd.cdb[7] == 1)
        else {
            return false;
        };
        let after = &trace[mam + 1..];
        if matches!(self, Self::MissingFinal | Self::FinalAttention) {
            return vcr_read(cdb) && after.iter().any(|cmd| cmd.cdb == cdb::locate_eod_16(1));
        }
        cdb[0] == opcode::LOCATE_16
            && cdb[3] == 1
            && after.iter().any(|cmd| cmd.cdb == cdb::locate_eod_16(0))
    }

    pub(super) fn inject(self, device: &mut SimTransport, other: SimTransport) -> Arc<AtomicBool> {
        let timing = device.fixture_timing_handle();
        let faults = device.fixture_fault_handle();
        let changed = Arc::new(AtomicBool::new(false));
        let injected = changed.clone();
        device.before_command = Some(Box::new(move |cdb| {
            if injected.load(Ordering::Acquire)
                || !timing
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(_, trace)| self.due(cdb, trace))
            {
                return;
            }
            match self {
                Self::MoveBeforeSettlement => {
                    crate::tape::commands::TapeDrive::new(&other)
                        .deferred_locate(1, None)
                        .unwrap();
                }
                Self::DataMutation => {
                    // A zero-count WFM at EOD can leave even VCR and all bytes
                    // unchanged. It is still an unauthorized intervening CDB.
                    let tape = crate::tape::commands::TapeDrive::new(&other);
                    tape.deferred_locate(1, None).unwrap();
                    tape.deferred_body_barrier().unwrap();
                }
                Self::Overwrite | Self::RecoveryOverwrite => {
                    let tape = crate::tape::commands::TapeDrive::new(&other);
                    tape.deferred_locate(0, Some(crate::ltfs::volume::P0_INDEX_BLOCK))
                        .unwrap();
                    tape.deferred_write_record(b"other index").unwrap();
                    tape.deferred_filemark(1, false).unwrap();
                }
                Self::MissingBaseline
                | Self::BaselineHostError
                | Self::MissingFinal
                | Self::FinalAttention => {
                    // A valid four-byte empty attribute list supplies no VCR.
                    faults.lock().unwrap().push(Fault {
                        opcode: opcode::READ_ATTRIBUTE,
                        action: if self == Self::BaselineHostError {
                            FaultAction::HostError(3)
                        } else if self == Self::FinalAttention {
                            FaultAction::CheckCondition {
                                sense_key: 6,
                                asc: 0x28,
                                ascq: 0,
                            }
                        } else {
                            FaultAction::GoodShort(4)
                        },
                        after: 0,
                        remaining: 1,
                    });
                }
            }
            injected.store(true, Ordering::Release);
        }));
        changed
    }
}

pub(super) fn assert_final_full_readback(
    trace: &[SimCommandTiming],
    dp_start: u64,
    missing_baseline: bool,
) -> [Vec<usize>; 2] {
    let barrier = trace
        .iter()
        .rposition(|cmd| cmd.cdb == cdb::write_filemarks(0) && cmd.status == Some(0))
        .unwrap();
    let tail = &trace[barrier + 1..];
    // A fresh IP write has its own pre-MAM readback. Only compare the
    // final verification after VCI repair with the remount sequence.
    let tail = match tail
        .iter()
        .rposition(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
    {
        Some(last) => &tail[last + 1..],
        None => tail,
    };
    let locates: Vec<_> = tail
        .iter()
        .filter(|cmd| cmd.cdb[0] == opcode::LOCATE_16)
        .map(|cmd| cmd.cdb.as_slice())
        .collect();
    let ip = cdb::locate_16(0, crate::ltfs::volume::P0_INDEX_BLOCK - 1, true, false);
    let dp = cdb::locate_16(1, dp_start - 1, true, false);
    let ip_end = cdb::locate_eod_16(0);
    let dp_end = cdb::locate_eod_16(1);
    let readbacks = [
        (ip.as_slice(), ip_end.as_slice()),
        (dp.as_slice(), dp_end.as_slice()),
    ]
    .map(|(start, end)| {
        let begin = tail.iter().position(|r| r.cdb == start).unwrap();
        let eod = tail.iter().position(|r| r.cdb == end).unwrap();
        let reads = &tail[begin + 1..eod];
        let records: Vec<_> = reads
            .iter()
            .filter(|r| r.cdb[0] == opcode::READ_6)
            .map(|r| r.transferred_bytes.unwrap())
            .collect();
        assert!(records.len() >= 3, "opening mark, XML and closing mark");
        assert_eq!(
            reads
                .iter()
                .filter(|r| r.cdb[0] == opcode::READ_POSITION)
                .count(),
            records.len() + 1
        );
        assert_eq!(tail[eod + 1].cdb[0], opcode::READ_POSITION);
        records
    });
    if missing_baseline {
        assert!(
            !trace[barrier + 1..]
                .iter()
                .any(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
        );
        assert_eq!(locates, [dp, dp_end, ip, ip_end, dp_end]);
        return readbacks;
    }
    assert_eq!(locates, [ip, ip_end, dp, dp_end]);
    let end = tail
        .iter()
        .rposition(|cmd| cmd.cdb == cdb::locate_eod_16(1))
        .unwrap();
    let last_vcr = tail.iter().rposition(|cmd| vcr_read(&cmd.cdb)).unwrap();
    assert!(last_vcr > end, "final VCR must also cover the return to DP");
    readbacks
}
