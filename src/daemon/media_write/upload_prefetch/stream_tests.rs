use super::*;
use crate::ltfs::{
    mkltfs::{MkltfsOptions, mkltfs},
    volume::{LtfsVolume, managed_write_batch_bytes},
};
use crate::managed_catalog::ContentDigest;
use crate::scsi::{
    cdb::opcode,
    device::ScsiResult,
    onboarding_test_fixture::{SimCartridge, SimLibrary, SimTransport},
    transport::ScsiTransport,
};
use crate::tape::commands::BATCH_RECORD_BYTES as RECORD;
use sha2::{Digest, Sha256};
use std::cell::RefCell;

struct Trace {
    device: SimTransport,
    on_write: Option<Box<dyn Fn(usize)>>,
    writes: RefCell<Vec<(usize, usize)>>,
}

impl Trace {
    fn formatted() -> Self {
        let library = SimLibrary::new(1, 2, 1);
        library
            .insert_cartridge(SimCartridge::blank("T00001L8", 8 << 30), 0)
            .unwrap();
        library.load_into_drive("T00001L8", 0).unwrap();
        let device = library.drive(0);
        mkltfs(&device, &MkltfsOptions::default()).unwrap();
        Self {
            device,
            on_write: None,
            writes: RefCell::default(),
        }
    }
}

impl ScsiTransport for Trace {
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
        self.device.execute_no_data(cdb, timeout)
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout: u32) -> Result<ScsiResult> {
        self.device.execute_read(cdb, buf, timeout)
    }
    fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout: u32) -> Result<ScsiResult> {
        if cdb[0] == opcode::WRITE_6 {
            self.writes
                .borrow_mut()
                .push((buf.as_ptr() as usize, buf.len()));
            if let Some(observe) = &self.on_write {
                observe(self.writes.borrow().len());
            }
        }
        self.device.execute_write(cdb, buf, timeout)
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
}

#[test]
fn prefetch_finishes_with_only_one_buffer_under_allocation_pressure() {
    let device = Trace::formatted();
    let mut volume = LtfsVolume::mount(&device).unwrap();
    let data = vec![0x39; (8 << 20) + 17];
    let length = data.len() as u64;
    let source = UploadChunkDigests::new(
        &data[..],
        length,
        ContentDigest::Sha256(Sha256::digest(&data).into()),
    );
    let mut buffer = Some(TransferBuffer::new(2 << 20));
    let digests = append_with_allocator(
        source,
        None,
        RECORD,
        Some(2 << 20),
        None,
        |_| buffer.take(),
        |reader| volume.append_managed_blocks("/limited", reader, None, length, 2),
    )
    .unwrap();
    assert_eq!(device.writes.borrow().len(), 5);
    assert_eq!(
        digests,
        data.chunks(CHUNK_BYTES)
            .map(|bytes| <[u8; 32]>::from(Sha256::digest(bytes)))
            .collect::<Vec<_>>()
    );
    volume.sync_batch().unwrap();
    let mut readback = Vec::new();
    volume
        .read_file_to_writer("/limited", &mut readback)
        .unwrap();
    assert_eq!(readback, data);
}

#[test]
fn fragmented_first_record_is_the_start_of_the_aligned_write() {
    use crate::daemon::executor::write_queue::WriteBody;
    use bytes::Bytes;
    for (size, writes, first_bytes) in [
        (RECORD, 1, RECORD),
        (RECORD + 3073, 2, RECORD),
        ((8 << 20) + 3073, 5, 2 << 20),
    ] {
        let data = Bytes::from((0..size).map(|i| (i % 251) as u8).collect::<Vec<_>>());
        let length = data.len() as u64;
        let digest: [u8; 32] = Sha256::digest(&data).into();
        let (body, sender) = WriteBody::stream();
        let input = data.clone();
        let http = std::thread::spawn(move || {
            // Every record, including the 3073-byte tail, needs more than 128 frames.
            let fragments = (0..input.len())
                .step_by(19)
                .map(move |n| Ok::<_, io::Error>(input.slice(n..(n + 19).min(input.len()))));
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(crate::daemon::http::receive_stream(
                    axum::body::Body::from_stream(futures_util::stream::iter(fragments)),
                    sender,
                    length,
                    digest,
                    std::time::Duration::from_secs(30),
                ))
        });
        body.prime_direct().unwrap();
        let input = body.media_source();
        let (reader, first) = input.direct().unwrap().open_transfer().unwrap();
        let ptr = first
            .as_ref()
            .expect("overflow must own the first transfer")
            .as_slice()
            .as_ptr();
        let source = UploadChunkDigests::new(reader, length, ContentDigest::Sha256(digest));
        let device = Trace::formatted();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        let hashes = append(
            source,
            input.direct(),
            RECORD,
            managed_write_batch_bytes(RECORD as u32, length, 2),
            first,
            |reader| volume.append_managed_blocks("/fragmented", reader, None, length, 2),
        )
        .unwrap();
        http.join().unwrap().unwrap();
        assert_eq!(device.writes.borrow()[0], (ptr as usize, first_bytes));
        assert_eq!(device.writes.borrow().len(), writes);
        assert_eq!(
            hashes,
            data.chunks(CHUNK_BYTES)
                .map(|bytes| <[u8; 32]>::from(Sha256::digest(bytes)))
                .collect::<Vec<_>>()
        );
        volume.sync_batch().unwrap();
        let mut readback = Vec::new();
        volume
            .read_file_to_writer("/fragmented", &mut readback)
            .unwrap();
        assert_eq!(readback, data);
    }
}

#[test]
fn fragmented_input_goes_straight_to_write_including_the_short_tail() {
    let device = Trace::formatted();
    let mut volume = LtfsVolume::mount(&device).unwrap();
    let size = (8 << 20) + 3 * RECORD + 17;
    let mut data = vec![0x63; size];
    data[8 << 20] = 0x41;
    data[size - 1] = 0xb1;
    // Record each destination offered to the input. The consumer cannot
    // replace any full or short batch with a second copy before WRITE.
    struct Input<'a> {
        data: &'a [u8],
        destinations: Vec<(usize, usize)>,
    }
    impl Read for Input<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let count = buf.len().min(RECORD);
            let n = self.data.read(&mut buf[..count])?;
            if n != 0 {
                self.destinations.push((buf.as_ptr() as usize, n));
            }
            Ok(n)
        }
    }
    let mut input = Input {
        data: &data,
        destinations: Vec::new(),
    };
    let digest = ContentDigest::Sha256(Sha256::digest(&data).into());
    let source = UploadChunkDigests::new(&mut input, size as u64, digest);
    let fixed = managed_write_batch_bytes(RECORD as u32, size as u64, 8);
    let hashes = append(source, None, RECORD, fixed, None, |reader| {
        volume.append_managed_blocks("/data", reader, None, size as u64, 8)
    })
    .unwrap();
    let writes = device.writes.take();
    assert_eq!(
        writes.iter().map(|&(_, n)| n).collect::<Vec<_>>(),
        [2 << 20, 2 << 20, 2 << 20, 2 << 20, 3 * RECORD, 17]
    );
    let actual = writes
        .into_iter()
        .flat_map(|(ptr, len)| {
            (0..len)
                .step_by(RECORD)
                .map(move |offset| (ptr + offset, (len - offset).min(RECORD)))
        })
        .collect::<Vec<_>>();
    assert_eq!(actual, input.destinations);
    let expected: Vec<[u8; 32]> = data
        .chunks(2 << 20)
        .map(|bytes| Sha256::digest(bytes).into())
        .collect();
    assert_eq!(hashes, expected);
    volume.sync_batch().unwrap();
    let mut readback = Vec::new();
    volume.read_file_to_writer("/data", &mut readback).unwrap();
    assert_eq!(readback, data);
}

#[test]
fn cancelled_detached_short_record_cannot_be_returned_to_writer() {
    use crate::daemon::executor::write_queue::WriteBody;
    use bytes::Bytes;
    let data = Bytes::from(vec![0x38; 3073]);
    let length = data.len() as u64;
    let digest = Sha256::digest(&data).into();
    let (body, sender) = WriteBody::stream();
    let frames = futures_util::stream::iter(
        (0..data.len())
            .step_by(19)
            .map(move |i| Ok::<_, io::Error>(data.slice(i..(i + 19).min(data.len())))),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(crate::daemon::http::receive_stream(
            axum::body::Body::from_stream(frames),
            sender,
            length,
            digest,
            std::time::Duration::from_secs(5),
        ))
        .unwrap();
    let stream = body.media_source();
    let direct = stream.direct().unwrap();
    let (mut reader, first) = direct
        .open_deferred_transfer(length, RECORD, false)
        .unwrap();
    assert_eq!(
        &first.as_ref().unwrap().as_slice()[..length as usize],
        vec![0x38; length as usize]
    );
    direct.stop_reading();
    let failed = append_deferred(
        &mut reader,
        length,
        direct,
        RECORD,
        None,
        first,
        |prefetched| {
            // A completed receive buffer does not grant authority to expose bytes
            // after cancellation, even before the producer reads another frame.
            assert!(prefetched.next_block().is_err());
            Err(TapeError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cancelled",
            )))
        },
    );
    assert!(failed.is_err());
}

#[test]
fn first_write_error_stops_prefetch_even_while_the_http_sender_is_idle() {
    use crate::daemon::executor::write_queue::WriteBody;
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
    let (body, sender) = WriteBody::stream();
    let (finished, result) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let device = Trace::formatted();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        let length = 8 << 20;
        let stream = body.media_source();
        let source = UploadChunkDigests::new(
            stream.open_body().unwrap(),
            length,
            ContentDigest::Sha256([0; 32]),
        );
        device.device.inject(Fault {
            opcode: opcode::WRITE_6,
            action: FaultAction::CheckCondition {
                sense_key: 3,
                asc: 0x0c,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        let failed = append(
            source,
            stream.direct(),
            RECORD,
            Some(2 << 20),
            None,
            |reader| volume.append_managed_blocks("/failed", reader, None, length, 8),
        );
        let _ = finished.send((failed, device.writes.take(), volume.writable()));
    });
    // One complete batch. Neither a subsequent record nor EOF is available.
    futures_executor::block_on(async {
        for _ in 0..4 {
            sender.send_record(vec![0x5a; RECORD]).await.unwrap();
        }
    });
    let outcome = result.recv_timeout(std::time::Duration::from_secs(4));
    drop(sender);
    writer.join().unwrap();
    let (failed, writes, writable) = outcome.expect("device failure must interrupt the idle input");
    assert!(
        matches!(failed, Err(TapeError::ScsiCommand { sense_key: 3, .. })),
        "{failed:?}"
    );
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].1, 2 << 20);
    assert!(!writable);
}

#[test]
fn eight_mib_prefetch_starts_first_write_before_two_buffer_read_ahead() {
    exercise_eager_eight_mib_prefetch(true);
}

#[test]
fn eight_mib_prefetch_keeps_making_progress_when_second_buffer_allocation_fails() {
    exercise_eager_eight_mib_prefetch(false);
}

fn exercise_eager_eight_mib_prefetch(second_buffer: bool) {
    use crate::daemon::executor::write_queue::WriteBody;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    const BATCH: usize = 8 << 20;
    const SIZE: usize = 64 << 20;
    let (body, sender) = WriteBody::stream();
    let (progress, records) = channel();
    let (release, first_write) = channel();
    let producer = std::thread::spawn(move || {
        futures_executor::block_on(async {
            for n in 1..=SIZE / RECORD {
                if n == BATCH / RECORD + 1 {
                    first_write.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                sender.send_record(vec![n as u8; RECORD]).await?;
                progress.send(n).unwrap();
            }
            sender.finish().await
        })
    });
    let mut drive = Trace::formatted();
    drive.on_write = Some(Box::new(move |write| {
        if write != 1 {
            return;
        }
        // The producer withheld every record after the first batch until
        // this WRITE was dispatched. Two existing prefetch credits can now
        // fill two additional batches while the drive is still busy.
        release.send(()).unwrap();
        let ahead = if second_buffer { 3 } else { 2 };
        for n in 1..=ahead * BATCH / RECORD + 2 {
            assert_eq!(records.recv_timeout(Duration::from_secs(5)), Ok(n));
        }
        assert_eq!(
            records.recv_timeout(Duration::from_millis(250)),
            Err(RecvTimeoutError::Timeout),
        );
    }));
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    let input = body.media_source();
    let source = UploadChunkDigests::new(
        input.open_body().unwrap(),
        SIZE as u64,
        ContentDigest::Sha256([0; 32]),
    );
    let mut allocations = 0;
    append_with_allocator(
        source,
        input.direct(),
        RECORD,
        Some(BATCH),
        None,
        |size| {
            allocations += 1;
            (allocations == 1 || second_buffer).then(|| TransferBuffer::new(size))
        },
        |reader| volume.append_managed_blocks("/eager", reader, None, SIZE as u64, 8),
    )
    .unwrap();
    producer.join().unwrap().unwrap();
    assert_eq!(drive.writes.borrow().len(), SIZE / BATCH);
    volume.sync_batch().unwrap();
    let mut data = Vec::new();
    volume.read_file_to_writer("/eager", &mut data).unwrap();
    assert_eq!(data.len(), SIZE);
    assert!(
        data.chunks_exact(RECORD)
            .enumerate()
            .all(|(i, r)| r.iter().all(|&b| b == (i + 1) as u8))
    );
}

#[test]
fn stalled_drive_backpressures_http_and_recovers_one_batch_after_repeated_waits() {
    exercise_prefetch_pressure(true);
}

#[test]
fn failed_expansion_keeps_the_last_available_buffer_when_the_drive_falls_behind() {
    exercise_prefetch_pressure(false);
}

fn exercise_prefetch_pressure(allow_growth: bool) {
    use crate::daemon::executor::write_queue::WriteBody;
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;
    // Delay two consecutive input batches while the sender has more data.
    struct Paced(Box<dyn Read + Send>, usize);
    impl Read for Paced {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if (8..16).contains(&self.1) {
                std::thread::sleep(Duration::from_millis(50));
            }
            self.1 += 1;
            self.0.read(out)
        }
    }

    let (body, sender) = WriteBody::stream();
    let (progress, records) = channel();
    let producer = std::thread::spawn(move || {
        futures_executor::block_on(async {
            for n in 1..=32 {
                sender.send_record(vec![n; RECORD]).await?;
                progress.send(n).unwrap();
            }
            sender.finish().await
        })
    });
    let mut drive = Trace::formatted();
    drive.on_write = Some(Box::new(move |write| {
        let expected = match write {
            // Four records per batch plus two queued HTTP records.
            1 => 1..11,                   // first WRITE + one batch ahead
            4 if !allow_growth => 11..23, // expansion failed, still one ahead
            5 if !allow_growth => 23..27, // cannot retire the last buffer
            4 => 11..27,                  // two input waits, now two ahead
            5 => 27..27,                  // device fell behind, retire one credit
            6 => 27..31,                  // back to one ahead
            _ => return,
        };
        for n in expected {
            assert_eq!(
                records.recv_timeout(Duration::from_secs(5)),
                Ok(n),
                "WRITE {write}"
            );
        }
        assert_eq!(
            records.recv_timeout(Duration::from_millis(250)),
            Err(RecvTimeoutError::Timeout),
            "WRITE {write}"
        );
    }));
    let mut volume = LtfsVolume::mount(&drive).unwrap();
    let input = body.media_source();
    let size = 16 << 20;
    let source = UploadChunkDigests::new(
        Paced(input.open_body().unwrap(), 0),
        size,
        ContentDigest::Sha256([0; 32]),
    );
    let mut attempts = 0;
    append_with_allocator(
        source,
        input.direct(),
        RECORD,
        Some(2 << 20),
        None,
        |bytes| {
            attempts += 1;
            (attempts == 1 || allow_growth).then(|| TransferBuffer::new(bytes))
        },
        |reader| volume.append_managed_blocks("/paced", reader, None, size, 2),
    )
    .unwrap();
    assert!(
        attempts >= 2,
        "the pressure scenario must attempt expansion"
    );
    producer.join().unwrap().unwrap();
    assert_eq!(drive.writes.borrow().len(), 8);
}

#[test]
fn first_write_uses_the_largest_supported_four_batch_size() {
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
    const MIB: usize = 1 << 20;
    for (size, cap, expected) in [
        (0, 8, 0),
        (8 * MIB - 1, 8, RECORD),
        (8 * MIB, 8, 2 * MIB),
        (16 * MIB, 8, 4 * MIB),
        (32 * MIB, 8, 8 * MIB),
        (256 * MIB, 8, 8 * MIB),
        (2048 * MIB, 8, 8 * MIB),
        (256 * MIB, 4, 4 * MIB),
        (256 * MIB, 2, 2 * MIB),
        (256 * MIB, 0, RECORD),
    ] {
        let device = Trace::formatted();
        let mut volume = LtfsVolume::mount(&device).unwrap();
        // Stop after the first transfer, including at the 2 GiB boundary.
        device.device.inject(Fault {
            opcode: opcode::WRITE_6,
            action: FaultAction::CheckCondition {
                sense_key: 3,
                asc: 0x0c,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        let mut input = io::repeat(0x37).take(size as u64);
        let result = volume.append_managed_file("/size", &mut input, None, size as u64, cap);
        let writes = device.writes.take();
        if size == 0 {
            assert_eq!(result.unwrap(), 0);
            assert!(writes.is_empty());
            assert!(
                volume
                    .pending_file_node("/size")
                    .unwrap()
                    .extents
                    .is_empty()
            );
        } else {
            assert!(matches!(
                result,
                Err(TapeError::ScsiCommand { sense_key: 3, .. })
            ));
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].1, expected, "size={size} cap={cap}");
        }
    }
}

#[test]
#[ignore = "仅模拟带，长流回读时模拟器需要约 2 GiB 内存"]
fn large_direct_writes_match_records_and_published_hashes() {
    use crate::daemon::executor::write_queue::WriteBody;
    use crate::ltfs::index::XATTR_SHA256;
    struct Verify {
        count: usize,
        block: Vec<u8>,
    }
    impl io::Write for Verify {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            for bytes in buf.chunks(RECORD) {
                assert_eq!(bytes, &self.block[..bytes.len()]);
            }
            self.count += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // Independent SHA-256 of 0x37 repeated to each size (Python hashlib).
    for (mib, cap, commands, expected) in [
        (
            256,
            8,
            32,
            "19f8d4720f0aede94f4e1dfd11d56f3d9442609eda4603c82b67e2bea9c3efdb",
        ),
        (
            256,
            4,
            64,
            "19f8d4720f0aede94f4e1dfd11d56f3d9442609eda4603c82b67e2bea9c3efdb",
        ),
        (
            2048,
            8,
            256,
            "0d1d24bee0808782a06780d4832404815df4d02a07da64e223bdbe4f93018f75",
        ),
    ] {
        let drive = Trace::formatted();
        let mut volume = LtfsVolume::mount(&drive).unwrap();
        let (body, sender) = WriteBody::stream();
        let size = mib << 20;
        let producer = std::thread::spawn(move || {
            futures_executor::block_on(async {
                for _ in 0..(size / RECORD) {
                    sender.send_record(vec![0x37; RECORD]).await.unwrap();
                }
                sender.finish().await.unwrap();
            })
        });
        let input = body.media_source();
        let source = UploadChunkDigests::new(
            input.open_body().unwrap(),
            size as u64,
            ContentDigest::Sha256([0; 32]),
        );
        let fixed = managed_write_batch_bytes(RECORD as u32, size as u64, cap);
        let hashes = append(source, input.direct(), RECORD, fixed, None, |reader| {
            volume.append_managed_blocks("/large", reader, None, size as u64, cap)
        })
        .unwrap();
        producer.join().unwrap();
        let writes = drive.writes.take();
        assert_eq!(writes.len(), commands);
        assert!(writes.iter().all(|(_, n)| *n == cap << 20));
        let chunk: [u8; 32] = Sha256::digest(vec![0x37; 2 << 20]).into();
        assert_eq!(hashes, vec![chunk; mib / 2]);
        volume.sync_batch().unwrap();
        assert_eq!(
            volume
                .index()
                .find_file("/large")
                .unwrap()
                .xattr(XATTR_SHA256),
            Some(expected)
        );
        let mut actual = Verify {
            count: 0,
            block: vec![0x37; RECORD],
        };
        volume.read_file_to_writer("/large", &mut actual).unwrap();
        assert_eq!(actual.count, size);
    }
}
