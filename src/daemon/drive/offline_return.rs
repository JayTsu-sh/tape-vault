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

#[cfg(test)]
mod drive_evidence {
    use super::*;
    use crate::scsi::{
        cdb,
        device::{ScsiResult, finish_command},
        sense::SenseInfo,
    };

    struct CheckCondition<'a>(&'a [u8], &'a [u8]);

    impl ScsiTransport for CheckCondition<'_> {
        fn identity(&self) -> &str {
            "fixed"
        }
        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
        fn execute_no_data(&self, cdb: &[u8], _: u32) -> Result<ScsiResult> {
            assert_eq!(cdb, self.0);
            finish_command(2, SenseInfo::from_bytes(self.1), 0, 1, self.identity())
        }
    }

    #[test]
    fn empty_drive_and_unload_recovery_require_current_complete_tur() {
        let tur = cdb::test_unit_ready();
        for raw in [
            &[0x73, 2, 4, 2, 0, 0, 0, 0][..],
            &[0x72, 2, 0x3a],
            &[0x72, 2, 0x3a, 0, 0, 0, 0, 1],
        ] {
            let device = CheckCondition(&tur, raw);
            assert!(observed_media_unthreaded(&TapeDrive::new(&device)).is_err());
            assert!(no_medium(&device).is_err());
        }
        for (asc, ascq, empty) in [(4, 2, false), (0x3a, 0, true)] {
            let device = CheckCondition(&tur, &[0x72, 2, asc, ascq, 0, 0, 0, 0]);
            assert!(observed_media_unthreaded(&TapeDrive::new(&device)).unwrap());
            assert_eq!(no_medium(&device).unwrap(), empty);
        }
    }

    #[test]
    fn non_good_completion_cannot_prove_ready_or_successful_unload() {
        for raw in [
            &[0x72, 0, 0, 0, 0, 0, 0, 0][..],
            &[0x73, 1, 0, 0, 0, 0, 0, 0],
            &[],
        ] {
            let tur = CheckCondition(&cdb::test_unit_ready(), raw);
            assert!(TapeDrive::new(&tur).test_unit_ready().is_err());
            for load in [false, true] {
                let device = CheckCondition(&cdb::load_unload(load), raw);
                let err = TapeDrive::new(&device).set_threaded_once(load).unwrap_err();
                assert_eq!(err.sense_info().unwrap().raw_bytes(), raw);
            }
        }
    }
}

/// The lab operator supplies an already isolated drive and cartridge. This
/// test does not move media or write cartridge contents.
#[test]
#[ignore = "requires an explicitly isolated physical tape drive"]
fn physical_current_tur_and_threading() {
    use crate::ltfs::mam::{ATTR_BARCODE, Mam};
    use crate::scsi::{device::ScsiDevice, inquiry::read_unit_serial};

    assert_eq!(
        std::env::var("TAPE_RS_LAB_TUR_ACCEPTANCE").as_deref(),
        Ok("1")
    );
    let path = std::env::var("TAPE_RS_LAB_DRIVE").unwrap();
    let serial = std::env::var("TAPE_RS_LAB_DRIVE_SERIAL").unwrap();
    let mode = std::env::var("TAPE_RS_LAB_TUR_MODE").unwrap();
    let device = ScsiDevice::open(&path).unwrap();
    assert_eq!(read_unit_serial(&device).as_deref(), Some(serial.as_str()));
    let tape = TapeDrive::new(&device);
    let before = reservation::read_status(&device).unwrap();
    assert!(before.keys.is_empty() && before.holder.is_none());
    if mode == "empty" {
        assert!(no_medium(&device).unwrap());
        assert!(observed_media_unthreaded(&tape).unwrap());
        println!("{serial}: current TUR confirms empty drive");
        return;
    }
    assert_eq!(mode, "cycle");
    let barcode = std::env::var("TAPE_RS_LAB_BARCODE").unwrap();
    let round = std::env::var("TAPE_RS_LAB_PR_ROUND")
        .unwrap()
        .parse()
        .unwrap();
    let key = reservation::ReservationKey::new(250, round);
    println!("{serial}: test reservation {:016x}", key.0);
    reservation::reserve_for_reload(&device, key).unwrap();
    let verify = || reservation::verify_holder(&device, key).unwrap();
    let verify_barcode = || {
        verify();
        let mam = Mam::new(&device)
            .read_attribute(ATTR_BARCODE)
            .unwrap()
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&mam.value)
                .unwrap()
                .trim_matches(['\0', ' ']),
            barcode
        );
    };
    verify_barcode();
    assert!(!no_medium(&device).unwrap());
    verify();
    tape.set_threaded_once(false).unwrap();
    verify();
    assert!(observed_media_unthreaded(&tape).unwrap());
    verify();
    tape.set_threaded_once(true).unwrap();
    verify_barcode();
    assert!(tape.test_unit_ready_once().is_ok());
    verify();
    tape.set_threaded_once(false).unwrap();
    verify();
    assert!(observed_media_unthreaded(&tape).unwrap());
    reservation::release_and_unregister(&device, key).unwrap();
    let after = reservation::read_status(&device).unwrap();
    assert!(after.keys.is_empty() && after.holder.is_none());
    println!("{serial}: {barcode} unload/load/unload confirmed, reservation released");
}
