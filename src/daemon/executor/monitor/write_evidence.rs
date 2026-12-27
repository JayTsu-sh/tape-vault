use super::*;
use crate::scsi::{cdb, device::ScsiResult, sense::SenseInfo};

struct Reply {
    status: u8,
    sense: Vec<u8>,
    transferred: usize,
}

impl Reply {
    fn response(&self) -> Result<ScsiResult> {
        Ok(ScsiResult {
            status: self.status,
            sense: SenseInfo::from_bytes(&self.sense),
            transferred: self.transferred,
            duration_ms: 1,
        })
    }
}

impl ScsiTransport for Reply {
    fn identity(&self) -> &str {
        "strict-response-fixture"
    }
    fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
        self.response()
    }
    fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
        self.response()
    }
    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        self.response()
    }
}

#[test]
fn managed_filemark_and_attribute_require_good_and_preserve_original_sense() {
    let raw = vec![0x72, 0, 0, 0, 0, 0, 0, 0];
    let fixture = Reply {
        status: 2,
        sense: raw.clone(),
        transferred: 0,
    };
    let cdb = cdb::write_filemarks(0);
    let tracked = Tracked::new(&fixture, "deferred-index");
    assert!(tracked.execute_no_data(&cdb, 1).is_err());
    let observation = tracked
        .write_fault()
        .expect("filemark fault must survive upper validation");
    assert_eq!(observation.fault, WriteFault::Unknown);
    let evidence = observation.error;
    assert_eq!(evidence.cdb, cdb);
    assert_eq!(evidence.status, Some(2));
    assert_eq!(evidence.raw_sense, raw);
    let tracked = Tracked::new(&fixture, "deferred-index");
    let cdb = cdb::write_attribute(true, 0, 16);
    assert!(tracked.execute_write(&cdb, &[0; 16], 1).is_err());
    let observation = tracked
        .write_fault()
        .expect("attribute write fault must survive upper validation");
    assert_eq!(observation.fault, WriteFault::Unknown);
    let evidence = observation.error;
    assert_eq!(evidence.cdb, cdb);
    assert_eq!(evidence.status, Some(2));
    assert_eq!(evidence.raw_sense, raw);
}

#[test]
fn managed_short_write_retains_compound_status_and_sense_instead_of_replacing_it() {
    let mut raw = vec![0; 18];
    raw[0] = 0x70;
    raw[2] = 0x40; // EOM with NO SENSE; finish_command can return Ok.
    raw[7] = 10;
    let fixture = Reply {
        status: 2,
        sense: raw.clone(),
        transferred: 3,
    };
    let tracked = Tracked::new(&fixture, "write");
    let command = cdb::write_6(false, 4);
    assert!(tracked.execute_write(&command, &[0; 4], 1).is_err());
    let observation = tracked
        .write_fault()
        .expect("short write must retain original response");
    assert_eq!(observation.fault, WriteFault::Unknown);
    let evidence = observation.error;
    assert_eq!(evidence.cdb, command);
    assert_eq!(evidence.status, Some(2));
    assert_eq!(evidence.sense_key, Some(0));
    assert_eq!(evidence.raw_sense, raw);
    assert_eq!(
        observation.transfer,
        Some(WriteTransferEvidence {
            requested_bytes: 4,
            transferred_bytes: 3
        })
    );
}

#[test]
fn managed_index_read_preserves_valid_filemark_without_false_isolation() {
    let mut raw = vec![0; 18];
    raw[0] = 0x70;
    raw[2] = 0x80;
    raw[7] = 10;
    let fixture = Reply {
        status: 2,
        sense: raw,
        transferred: 0,
    };
    let tracked = Tracked::new(&fixture, "deferred-index");
    let result = tracked
        .execute_read(&cdb::read_6(false, 4), &mut [0; 4], 1)
        .unwrap();
    assert!(result.sense.filemark);
    assert!(tracked.write_fault().is_none());
}

#[test]
fn managed_recovery_can_observe_current_blank_check_eod_without_stopping_the_lane() {
    struct Eod;
    impl ScsiTransport for Eod {
        fn identity(&self) -> &str {
            "eod-fixture"
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            Err(TapeError::ScsiCommand {
                status: 2,
                sense_key: 8,
                asc: 0,
                ascq: 5,
                sense: Some(Box::new(SenseInfo::from_bytes(&[
                    0x72, 8, 0, 5, 0, 0, 0, 0,
                ]))),
            })
        }
        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            self.execute_no_data(&[], 1)
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            self.execute_no_data(&[], 1)
        }
    }
    let tracked = Tracked::new(&Eod, "recover-writer");
    assert!(
        tracked
            .execute_read(&cdb::read_6(false, 4), &mut [0; 4], 1)
            .is_err()
    );
    assert!(
        tracked
            .execute_no_data(&[opcode::SPACE_6, 1, 0, 0, 1, 0], 1)
            .is_err()
    );
    assert!(tracked.write_fault().is_none());
}

#[test]
fn guarded_write_stops_before_next_command_after_strict_response_fault() {
    use crate::daemon::executor::operation_guard::Guard;
    struct Counting {
        calls: Cell<usize>,
    }
    impl ScsiTransport for Counting {
        fn identity(&self) -> &str {
            "counting-strict-fixture"
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            self.calls.set(self.calls.get() + 1);
            Reply {
                status: 2,
                sense: vec![0x72, 0, 0, 0, 0, 0, 0, 0],
                transferred: 0,
            }
            .response()
        }
        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            self.execute_no_data(&[], 1)
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            self.execute_no_data(&[], 1)
        }
    }
    let fixture = Counting {
        calls: Cell::new(0),
    };
    let tracked = Tracked::new(&fixture, "recover-writer");
    let guard = Guard::new_bracketed_read(&tracked, || {
        if tracked.write_fault().is_some() {
            return Err(TapeError::NotReady("隔离待持久化".into()));
        }
        Ok(())
    });
    assert!(guard.execute_no_data(&cdb::write_filemarks(0), 1).is_err());
    assert!(
        guard
            .execute_write(&cdb::write_6(false, 4), &[0; 4], 1)
            .is_err()
    );
    assert_eq!(fixture.calls.get(), 1);
    let fault = tracked.write_fault().unwrap();
    assert_eq!(fault.error.cdb, cdb::write_filemarks(0));
    assert_eq!(
        fault.transfer,
        Some(WriteTransferEvidence {
            requested_bytes: 0,
            transferred_bytes: 0
        })
    );
}

#[test]
fn managed_recovery_preserves_current_no_sense_bop_space_response() {
    let mut raw = vec![0; 18];
    raw[0] = 0x70;
    raw[2] = 0x40; // EOM, NO SENSE
    raw[7] = 10;
    raw[13] = 4; // Beginning-of-partition
    let fixture = Reply {
        status: 2,
        sense: raw,
        transferred: 0,
    };
    let tracked = Tracked::new(&fixture, "recover-writer");
    let response = tracked.execute_no_data(&cdb::space(1, -1), 1).unwrap();
    assert_eq!(response.status, 2);
    assert!(response.sense.eom);
    assert!(tracked.write_fault().is_none());
    assert!(
        tracked
            .execute_no_data(&cdb::write_filemarks(0), 1)
            .is_err()
    );
    assert!(tracked.write_fault().is_some());
}

#[test]
fn simulated_tape_reverse_space_at_bop_remains_position_verifiable() {
    use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary, SimQuirks};
    use crate::tape::commands::TapeDrive;
    let library = SimLibrary::new(1, 2, 1);
    library.set_quirks(SimQuirks::default());
    library
        .insert_cartridge(SimCartridge::blank("D00010L8", 8 << 30), 0)
        .unwrap();
    library.load_into_drive("D00010L8", 0).unwrap();
    let device = library.drive(0);
    let tracked = Tracked::new(&device, "recover-writer");
    let drive = TapeDrive::new(&tracked);
    drive.space_filemarks(-1).unwrap();
    assert_eq!(drive.read_position().unwrap().block_number, 0);
    assert!(tracked.write_fault().is_none());
}

#[test]
fn invalid_sg_write_residual_retains_status_sense_and_signed_count() {
    let fixture = Reply {
        status: 0,
        sense: vec![],
        transferred: 0,
    };
    let tracked = Tracked::new(&fixture, "write");
    let raw = vec![0x72, 0, 0, 0, 0, 0, 0, 0];
    let error = TapeError::ScsiWriteResidual {
        status: 0,
        requested: 16,
        residual: -1,
        sense: Box::new(SenseInfo::from_bytes(&raw)),
    };
    tracked.note_error(&cdb::write_6(false, 16), &error, None);
    let fault = tracked.write_fault().unwrap();
    assert_eq!(fault.fault, WriteFault::Unknown);
    assert_eq!(fault.error.status, Some(0));
    assert_eq!(fault.error.raw_sense, raw);
    assert!(fault.error.message.contains("requested=16, resid=-1"));
    assert!(fault.transfer.is_none());
}

#[test]
fn simulated_sg_check_condition_error_retains_reported_transfer_and_blocks_next_write() {
    use crate::daemon::executor::operation_guard::Guard;
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimCartridge, SimLibrary};
    let library = SimLibrary::new(1, 2, 1);
    library
        .insert_cartridge(SimCartridge::blank("D00010L8", 8 << 30), 0)
        .unwrap();
    library.load_into_drive("D00010L8", 0).unwrap();
    let device = library.drive(0);
    device.inject(Fault {
        opcode: opcode::WRITE_6,
        action: FaultAction::SgCheckCondition {
            sense_key: 5,
            asc: 0x24,
            ascq: 0,
            residual: 128,
        },
        after: 0,
        remaining: 1,
    });
    let tracked = Tracked::new(&device, "write");
    let guard = Guard::new_bracketed_read(&tracked, || {
        if tracked.write_fault().is_some() {
            return Err(TapeError::NotReady("隔离待持久化".into()));
        }
        Ok(())
    });
    let command = cdb::write_6(false, 512);
    assert!(guard.execute_write(&command, &[0; 512], 1).is_err());
    let observation = tracked
        .write_fault()
        .expect("contradictory refusal and partial transfer");
    assert_eq!(observation.fault, WriteFault::Unknown);
    assert_eq!(
        observation.transfer,
        Some(WriteTransferEvidence {
            requested_bytes: 512,
            transferred_bytes: 384,
        })
    );
    assert_eq!(observation.error.status, Some(2));
    assert_eq!(observation.error.sense_key, Some(5));
    assert!(guard.execute_write(&command, &[0; 512], 1).is_err());
    assert_eq!(
        device
            .command_log()
            .iter()
            .filter(|&&opcode| opcode == cdb::opcode::WRITE_6)
            .count(),
        1
    );
}

#[test]
fn long_sg_sense_cannot_truncate_signed_transfer_diagnostic() {
    let fixture = Reply {
        status: 0,
        sense: vec![],
        transferred: 0,
    };
    let tracked = Tracked::new(&fixture, "write");
    let mut raw = vec![0x55; 255];
    raw[0] = 0x72;
    raw[1] = 5;
    raw[2] = 0x24;
    raw[3] = 0;
    raw[7] = 247;
    let hdr = crate::scsi::sg_io::SgIoHdr {
        status: 2,
        driver_status: 8,
        dxfer_len: 512,
        resid: 512,
        sb_len_wr: 255,
        ..Default::default()
    };
    let command = cdb::write_6(false, 512);
    let error = crate::scsi::device::decode_completion(&command, &hdr, &raw, "test").unwrap_err();
    tracked.note_error(&command, &error, None);
    let observation = tracked.error().unwrap();
    assert!(
        observation
            .message
            .contains("requested=512 transferred=0 residual=512")
    );
    assert!(tracked.write_fault().is_none());
}

#[test]
fn sg_full_transfer_and_refusal_is_unknown() {
    let fixture = Reply {
        status: 0,
        sense: vec![],
        transferred: 0,
    };
    let tracked = Tracked::new(&fixture, "write");
    let raw = [0x72, 5, 0x24, 0, 0, 0, 0, 0];
    let hdr = crate::scsi::sg_io::SgIoHdr {
        status: 2,
        driver_status: 8,
        dxfer_len: 512,
        sb_len_wr: 8,
        ..Default::default()
    };
    let command = cdb::write_6(false, 512);
    let error = crate::scsi::device::decode_completion(&command, &hdr, &raw, "test").unwrap_err();
    tracked.note_error(&command, &error, None);
    let observation = tracked.write_fault().unwrap();
    assert_eq!(observation.fault, WriteFault::Unknown);
}

#[test]
fn deferred_index_filemark_must_transfer_zero_bytes() {
    let mut raw = vec![0; 18];
    raw[0] = 0x70;
    raw[2] = 0x80;
    raw[7] = 10;
    let fixture = Reply {
        status: 2,
        sense: raw,
        transferred: 1,
    };
    assert!(
        crate::tape::commands::TapeDrive::new(&fixture)
            .deferred_read_index_record(&mut [0; 4])
            .is_err()
    );
}

#[test]
fn reverse_space_bop_requires_valid_signed_residual() {
    struct SgBop;
    impl ScsiTransport for SgBop {
        fn identity(&self) -> &str {
            "sg-bop"
        }
        fn execute_no_data(&self, cdb: &[u8], _: u32) -> Result<ScsiResult> {
            let mut raw = [0; 18];
            raw[0] = 0x70;
            raw[2] = 0x40;
            raw[7] = 10;
            raw[13] = 4;
            let hdr = crate::scsi::sg_io::SgIoHdr {
                status: 2,
                sb_len_wr: 18,
                resid: -1,
                ..Default::default()
            };
            crate::scsi::device::decode_completion(cdb, &hdr, &raw, self.identity())
        }
        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }
    let tracked = Tracked::new(&SgBop, "write");
    assert!(tracked.execute_no_data(&cdb::space(1, -1), 1).is_err());
    assert!(tracked.write_fault().is_some());
}
