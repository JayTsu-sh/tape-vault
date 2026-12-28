use super::*;
use crate::scsi::{cdb, device::ScsiResult, sense::SenseInfo};

struct Replies {
    position_status: u8,
    fail_read: Cell<bool>,
}

impl ScsiTransport for Replies {
    fn identity(&self) -> &str {
        "timing-fixture"
    }

    fn execute_no_data(&self, cmd: &[u8], timeout: u32) -> Result<ScsiResult> {
        assert_eq!(cmd[0], opcode::LOCATE_16);
        self.execute_read(cmd, &mut [], timeout)
    }

    fn execute_read(&self, cmd: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
        let status = match cmd[0] {
            opcode::READ_POSITION | opcode::LOCATE_16 => self.position_status,
            opcode::READ_6 if self.fail_read.get() => {
                return Err(std::io::Error::other("read failed").into());
            }
            opcode::READ_6 => 0,
            _ => panic!("unexpected command"),
        };
        Ok(ScsiResult {
            status,
            sense: SenseInfo::from_bytes(&[]),
            transferred: buf.len(),
            duration_ms: 0,
        })
    }

    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        panic!("unexpected write")
    }
}

#[test]
fn confirmed_position_starts_window_and_failed_read_closes_span() {
    let replies = Replies {
        position_status: 0,
        fail_read: Cell::new(false),
    };
    let tracked = Tracked::new(&replies, "read");
    tracked.time_body_from_position();
    tracked
        .execute_read(&cdb::read_position(), &mut [0; 32], 1)
        .unwrap();
    assert_eq!(tracked.body_read_timing().elapsed(), Duration::ZERO);
    let idle = Instant::now();
    std::thread::sleep(Duration::from_millis(1));
    let waited = idle.elapsed();
    let read = cdb::read_6(false, 4);
    tracked.execute_read(&read, &mut [0; 4], 1).unwrap();
    let first = tracked.body_read_timing();
    assert_eq!(first.calls, 1);
    assert!(first.first_read_delay >= waited);
    replies.fail_read.set(true);
    let before_failure = Instant::now();
    assert!(tracked.execute_read(&read, &mut [0; 4], 1).is_err());
    assert_eq!(tracked.error().unwrap().cdb, read);
    let timing = tracked.body_read_timing();
    assert!(timing.last_read_returned.unwrap() >= before_failure);
    assert_eq!((timing.calls, timing.requested_bytes), (2, 8));
    assert_eq!(timing.first_read_delay, first.first_read_delay);
    assert_eq!(timing.command_span(), timing.read_time + timing.read_gaps);
    assert_eq!(
        timing.elapsed(),
        timing.first_read_delay + timing.command_span()
    );
}

#[test]
fn rejected_position_does_not_start_a_window() {
    let replies = Replies {
        position_status: 2,
        fail_read: Cell::new(false),
    };
    let tracked = Tracked::new(&replies, "read");
    tracked.time_body_from_position();
    tracked
        .execute_read(&cdb::read_position(), &mut [0; 32], 1)
        .unwrap();
    tracked
        .execute_no_data(&cdb::locate_16(1, 42, true, false), 1)
        .unwrap();
    tracked
        .execute_read(&cdb::read_6(false, 4), &mut [0; 4], 1)
        .unwrap();
    assert_eq!(tracked.body_read_timing().calls, 0);
}

#[test]
fn locate_replaces_position_only_before_first_read() {
    let replies = Replies {
        position_status: 0,
        fail_read: Cell::new(false),
    };
    let tracked = Tracked::new(&replies, "read");
    tracked.time_body_from_position();
    tracked
        .execute_read(&cdb::read_position(), &mut [0; 32], 1)
        .unwrap();
    let before_locate = Instant::now();
    tracked
        .execute_no_data(&cdb::locate_16(1, 42, true, false), 1)
        .unwrap();
    let start = tracked.body_read_timing().positioned_at.unwrap();
    assert!(start >= before_locate);
    tracked
        .execute_read(&cdb::read_6(false, 4), &mut [0; 4], 1)
        .unwrap();
    tracked
        .execute_read(&cdb::read_position(), &mut [0; 32], 1)
        .unwrap();
    assert_eq!(tracked.body_read_timing().positioned_at, Some(start));
    tracked.time_body_from_position();
    assert_eq!(tracked.body_read_timing().command_span(), Duration::ZERO);
    assert_eq!(tracked.body_read_timing().calls, 0);
}
