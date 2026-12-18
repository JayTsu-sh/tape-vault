//! 固定响应。用命令计数核对复位后的重试行为。
use super::*;
use crate::scsi::{cdb::opcode, device::ScsiResult, sense::SenseInfo};
use std::cell::Cell;
use uuid::Uuid;

pub(crate) struct Response {
    medium: Option<(u16, Uuid)>,
    command: u8,
    sense: Cell<Option<(u8, u8, u8)>>,
    calls: Cell<usize>,
}
impl Response {
    pub(crate) fn medium(medium: Option<(u16, Uuid)>) -> Self {
        Self {
            medium,
            command: opcode::TEST_UNIT_READY,
            sense: Cell::new(None),
            calls: Cell::new(0),
        }
    }
}
impl ScsiTransport for Response {
    fn identity(&self) -> &str {
        "fixed-response"
    }
    fn element_media_identity(&self, address: u16) -> Option<Uuid> {
        self.medium.filter(|(a, _)| *a == address).map(|(_, id)| id)
    }
    fn execute_no_data(&self, cdb: &[u8], _: u32) -> Result<ScsiResult> {
        assert_eq!(cdb[0], self.command);
        self.calls.set(self.calls.get() + 1);
        if let Some((sense_key, asc, ascq)) = self.sense.take() {
            return Err(TapeError::ScsiCommand {
                status: 2,
                sense_key,
                asc,
                ascq,
                sense: Some(Box::new(SenseInfo::from_bytes(&[
                    0x72, sense_key, asc, ascq, 0, 0, 0, 0,
                ]))),
            });
        }
        Ok(ScsiResult {
            status: 0,
            sense: SenseInfo::from_bytes(&[]),
            transferred: 0,
            duration_ms: 1,
        })
    }
    fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
        panic!("unexpected read")
    }
    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        panic!("unexpected write")
    }
}

#[test]
fn recovery_probe_stops_on_reset_even_when_ready_on_the_next_call() {
    for (asc, ascq) in [(0x29, 0), (0x29, 2), (0x2a, 3)] {
        let drive = Response::medium(None);
        drive.sense.set(Some((6, asc, ascq)));
        assert!(reservation::ownership_lost(&no_medium(&drive).unwrap_err()));
        assert_eq!(drive.calls.get(), 1);
        assert!(!no_medium(&drive).unwrap());
    }
    for (asc, ascq) in [(0x28, 0), (0x2a, 1)] {
        let drive = Response::medium(None);
        drive.sense.set(Some((6, asc, ascq)));
        assert!(!no_medium(&drive).unwrap());
        assert_eq!(drive.calls.get(), 2);
    }
    let drive = Response {
        command: opcode::LOCATE_16,
        ..Response::medium(None)
    };
    drive.sense.set(Some((6, 0x29, 0)));
    let checked = super::super::executor::operation_guard::Guard::new(&drive, || Ok(()));
    let err = read_label_only(&checked).unwrap_err();
    assert!(reservation::ownership_lost(&err), "{err}");
    assert!(checked.verify_proof().is_err());
    assert_eq!(drive.calls.get(), 1);
}

#[test]
fn reclaim_mount_requires_original_identity_until_sealed_source_leaves() {
    let id = Uuid::new_v4();
    let mount = RecallMount {
        address: 1,
        identity: Some(id),
        volume: Uuid::new_v4(),
    };
    let verify =
        |drive: &Response, returning| reclaim::verify_reclaim_mount(drive, Some(mount), returning);
    let empty = Response::medium(None);
    empty.sense.set(Some((2, 0x3a, 0)));
    assert!(verify(&empty, false).is_err());
    verify(&empty, true).unwrap();
    for returning in [false, true] {
        verify(&Response::medium(Some((1, id))), returning).unwrap();
        assert!(verify(&Response::medium(None), returning).is_err());
        assert!(verify(&Response::medium(Some((1, Uuid::new_v4()))), returning).is_err());
    }
}
