//! Fixed wire replies. Any additional command, including a retry, fails the test.
use super::*;
use crate::scsi::cdb;
use crate::scsi::reservation::{self, ReservationKey};
use crate::scsi::sense::SenseInfo;
use std::cell::RefCell;

type Reply = (Vec<u8>, Result<Vec<u8>>);
struct Responses(RefCell<std::vec::IntoIter<Reply>>);

impl ScsiTransport for Responses {
    fn identity(&self) -> &str {
        "fixed-response"
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
        let (expected, reply) = self.0.borrow_mut().next().expect("unexpected CDB");
        assert_eq!(cdb, expected);
        let data = reply?;
        buf[..data.len()].copy_from_slice(&data);
        Ok(ScsiResult {
            status: 0,
            sense: SenseInfo::from_bytes(&[]),
            transferred: data.len(),
            duration_ms: 1,
        })
    }
    fn execute_write(&self, cdb: &[u8], param: &[u8], _: u32) -> Result<ScsiResult> {
        let (expected, reply) = self.0.borrow_mut().next().expect("unexpected PR OUT");
        assert_eq!([cdb, param].concat(), expected);
        reply?;
        Ok(ScsiResult {
            status: 0,
            sense: SenseInfo::from_bytes(&[]),
            transferred: param.len(),
            duration_ms: 1,
        })
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.execute_read(cdb, &mut [], timeout)
    }
}

fn ua(asc: u8, ascq: u8) -> TapeError {
    let raw = [0x72, 6, asc, ascq, 0, 0, 0, 0];
    TapeError::ScsiCommand {
        status: 2,
        sense_key: 6,
        asc,
        ascq,
        sense: Some(Box::new(SenseInfo::from_bytes(&raw))),
    }
}

fn holder_replies(key: ReservationKey) -> [Reply; 2] {
    let mut keys = vec![0; 16];
    keys[7] = 8;
    keys[8..].copy_from_slice(&key.0.to_be_bytes());
    let mut holder = keys.clone();
    holder.resize(24, 0);
    holder[7] = 16;
    holder[21] = reservation::PR_TYPE_EXCLUSIVE_ACCESS;
    [
        (cdb::persistent_reserve_in(0, 1024).to_vec(), Ok(keys)),
        (cdb::persistent_reserve_in(1, 1024).to_vec(), Ok(holder)),
    ]
}

fn legacy_reader(
    key: ReservationKey,
    more: impl IntoIterator<Item = Reply>,
) -> (reservation::ReadHolderCheck, Responses) {
    let raw = [0x72, 5, 0x24, 0, 0, 0, 0, 0];
    let unsupported =
        crate::scsi::device::finish_command(2, SenseInfo::from_bytes(&raw), 0, 1, "fixed")
            .unwrap_err();
    let mut replies = vec![(
        cdb::persistent_reserve_in(3, 1024).to_vec(),
        Err(unsupported),
    )];
    replies.extend(holder_replies(key));
    replies.extend(more);
    let drive = Responses(RefCell::new(replies.into_iter()));
    let check = reservation::ReadHolderCheck::default();
    let before = drive.0.borrow().len();
    check.verify(&drive, key, || Ok(())).unwrap();
    assert_eq!(drive.0.borrow().len(), before - 3);
    (check, drive)
}

#[test]
fn read_holder_check_falls_back_once_and_detects_holder_loss() {
    let key = ReservationKey::new(1, 7);
    let (check, drive) = legacy_reader(
        key,
        holder_replies(key)
            .into_iter()
            .chain(holder_replies(ReservationKey::new(1, 8))),
    );
    check.verify(&drive, key, || Ok(())).unwrap();
    assert_eq!(drive.0.borrow().len(), 2);
    let error = check.verify(&drive, key, || Ok(())).unwrap_err();
    assert!(reservation::ownership_lost(&error));
    // READ KEYS already excluded our key. No further CDB is permitted.
    let pending = drive.0.borrow();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.as_slice()[0].0, cdb::persistent_reserve_in(1, 1024));
}

#[test]
fn legacy_read_holder_check_stops_if_authority_expires_between_commands() {
    let key = ReservationKey::new(1, 7);
    let (check, drive) = legacy_reader(key, holder_replies(key));
    let authorized = std::cell::Cell::new(true);
    let result = check.verify(&drive, key, || {
        if authorized.replace(false) {
            Ok(())
        } else {
            Err(TapeError::NotReady(
                "测试读许可在第一条 PR IN 后到期".into(),
            ))
        }
    });
    assert!(matches!(result, Err(TapeError::NotReady(_))));
    assert_eq!(drive.0.borrow().len(), 1);
}

#[test]
fn legacy_read_holder_check_does_not_consume_unit_attention() {
    let key = ReservationKey::new(1, 7);
    let (check, drive) = legacy_reader(
        key,
        [(
            cdb::persistent_reserve_in(0, 1024).to_vec(),
            Err(ua(0x29, 0)),
        )],
    );
    let error = check.verify(&drive, key, || Ok(())).unwrap_err();
    assert!(reservation::ownership_lost(&error));
    assert_eq!(
        error.sense_info().unwrap().current_condition(),
        Some((6, 0x29, 0))
    );
    assert_eq!(drive.0.borrow().len(), 0);
}
