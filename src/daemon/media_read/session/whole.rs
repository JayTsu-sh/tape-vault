use super::*;
use crate::scsi::buffer::TransferBuffer;
use std::io;
use std::sync::mpsc::sync_channel;

pub(super) fn read_whole_body<F: Fn() -> Result<()>>(
    device: &Guard<'_, F>,
    label: &LtfsLabel,
    plan: &VerifiedPhysicalPlan,
    writer: &mut DigestingFile,
    bracketed: &Cell<bool>,
    trusted: Option<&crate::managed_catalog::RangeChecksums>,
) -> Result<Duration> {
    let mut extents = plan.extents();
    let extent = extents.next().transpose()?;
    let record = u64::from(plan.block_size());
    let batch_bytes = plan.length() / RANGE_CHUNK_BYTES * RANGE_CHUNK_BYTES;
    if let Some(extent) = extent
        && extent.file_offset == 0
        && extent.byte_offset == 0
        && extent.byte_count == plan.length()
        && extents.next().is_none()
        && record == BATCH_RECORD_BYTES as u64
        && batch_bytes >= MIN_FIXED_READ_BYTES
        && let Some(batch_end) = extent.start_block.checked_add(batch_bytes / record)
        && batch_end <= u64::from(u32::MAX)
    {
        let partition = crate::ltfs::volume::partition_char_to_num(
            extent.partition,
            [label.index_partition, label.data_partition],
        )?;
        let drive = TapeDrive::new(device);
        let mut buffer =
            TransferBuffer::try_new(RANGE_CHUNK_BYTES as usize).map_err(std::io::Error::other)?;
        drive.read_forward_to(
            partition,
            extent.start_block,
            &mut buffer.as_mut_slice()[..BATCH_RECORD_BYTES],
        )?;
        let mut original = Some(buffer);
        let mut offset = 0;
        let mut wait = Duration::ZERO;
        if let Some((complete, scratch, buffer_wait)) = drive.with_fixed_batches(
            || Ok(()),
            || {
                read_spool_batches(
                    device,
                    original.take().expect("新批读缓冲"),
                    batch_bytes,
                    bracketed,
                    trusted.filter(|_| batch_bytes == plan.length()),
                    |bytes| writer.write_all(bytes).map_err(Into::into),
                )
            },
        )? {
            original = Some(scratch);
            offset = complete;
            wait = buffer_wait;
            let next = extent.start_block + offset / record;
            if offset != batch_bytes {
                // The ILI batch may have advanced the physical position without
                // producing data. Resume at the first record not sent to the writer.
                drive.locate(partition, next, true)?;
            }
            if !drive.position_matches(partition, next)? {
                return Err(TapeError::NotReady("正文固定块批读后的带位不符".into()));
            }
        }
        let mut buffer = original.expect("尾段读取缓冲");
        while offset < plan.length() {
            let read = drive.read_block(&mut buffer.as_mut_slice()[..BATCH_RECORD_BYTES])?;
            if read == 0 {
                return Err(TapeError::Ltfs(format!(
                    "文件 {} 的 extent 提前结束",
                    plan.path()
                )));
            }
            let count = (read as u64).min(plan.length() - offset) as usize;
            writer.write_all(&buffer.as_slice()[..count])?;
            offset += count as u64;
        }
        log::info!(target: "tape_rs::ltfs::volume", "读取 {}: {} 字节", plan.path(), offset);
        Ok(wait)
    } else {
        crate::ltfs::volume::read_extent_plan_sequential_to_writer(
            device,
            label,
            plan.path(),
            plan.length(),
            plan.extents(),
            writer,
        )?;
        Ok(Duration::ZERO)
    }
}

fn read_spool_batches<F: Fn() -> Result<()>>(
    checked: &Guard<'_, F>,
    buffer: TransferBuffer,
    bytes: u64,
    bracketed: &Cell<bool>,
    trusted: Option<&crate::managed_catalog::RangeChecksums>,
    mut write: impl FnMut(&[u8]) -> Result<()> + Send,
) -> Result<(u64, TransferBuffer, Duration)> {
    // The native response remains private until its complete SHA-256 and
    // final execution proof match. Only an already trusted exact 2 MiB
    // checksum sequence qualifies fixed body reads for this window.
    let Some(trusted) = trusted.filter(|checksums| {
        checksums.first_offset == 0
            && bytes.is_multiple_of(RANGE_CHUNK_BYTES)
            && checksums.digests.len() as u64 == bytes / RANGE_CHUNK_BYTES
    }) else {
        let drive = TapeDrive::new(checked);
        return transfer_fixed_batches(
            buffer,
            bytes,
            |buffer| drive.read_fixed_batch(buffer),
            write,
        );
    };
    let mut hashes = trusted.digests.iter();
    with_body_pr_window(checked, bracketed, |read| {
        transfer_fixed_batches(buffer, bytes, read, |data| {
            let actual: [u8; 32] = Sha256::digest(data).into();
            if hashes.next() != Some(&actual) {
                return Err(TapeError::ReadIntegrity("原对象正文分块摘要不符"));
            }
            write(data)
        })
    })
}

/// Two buffers alternate between a guarded producer and an ordered disk sink.
/// The drive stays on the caller's thread. Only complete batches enter the queue.
fn transfer_fixed_batches(
    mut buffer: TransferBuffer,
    bytes: u64,
    mut read: impl FnMut(&mut [u8]) -> Result<bool>,
    mut write: impl FnMut(&[u8]) -> Result<()> + Send,
) -> Result<(u64, TransferBuffer, Duration)> {
    let spare = TransferBuffer::try_new(RANGE_CHUNK_BYTES as usize).map_err(io::Error::other)?;
    std::thread::scope(|scope| {
        let (ready_tx, ready_rx) = sync_channel::<TransferBuffer>(1);
        let (free_tx, free_rx) = sync_channel(2);
        let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "正文暂存线程已结束");
        free_tx.send(spare).map_err(|_| stopped())?;
        let sink = std::thread::Builder::new().spawn_scoped(scope, move || -> Result<()> {
            for completed in ready_rx {
                write(completed.as_slice())?;
                if free_tx.send(completed).is_err() {
                    break;
                }
            }
            Ok(())
        })?;
        let mut offset = 0;
        let mut wait = Duration::ZERO;
        let received = (|| -> Result<_> {
            while offset < bytes && read(buffer.as_mut_slice())? {
                ready_tx.send(buffer).map_err(|_| stopped())?;
                let start = Instant::now();
                buffer = free_rx.recv().map_err(|_| stopped())?;
                wait += start.elapsed();
                offset += RANGE_CHUNK_BYTES;
            }
            Ok((offset, buffer, wait))
        })();
        drop(ready_tx);
        let written = sink
            .join()
            .map_err(|_| io::Error::other("正文暂存线程异常退出"))?;
        match received {
            Err(error) if !matches!(&error, TapeError::Io(e) if e.kind() == io::ErrorKind::BrokenPipe) => {
                Err(error)
            }
            result => written.and(result),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_spool_batches_use_the_bounded_pr_window() {
        use crate::daemon::executor::monitor::Tracked;
        use crate::scsi::cdb::opcode::{PERSISTENT_RESERVE_IN, READ_6};
        use crate::scsi::onboarding_test_fixture::{LogicalObject, SimCartridge, SimLibrary};
        use crate::scsi::reservation::{ReadHolderCheck, fence};

        let batch_count = 8;
        let input = vec![0x3d; batch_count * RANGE_CHUNK_BYTES as usize];
        let trusted = crate::managed_catalog::RangeChecksums {
            first_offset: 0,
            digests: input
                .chunks_exact(RANGE_CHUNK_BYTES as usize)
                .map(|chunk| Sha256::digest(chunk).into())
                .collect(),
        };
        let mut cartridge = SimCartridge::blank("MODELTO8", 8 << 30);
        cartridge.partitions[0].objects = input
            .chunks_exact(BATCH_RECORD_BYTES)
            .map(|record| LogicalObject::Record(record.to_vec()))
            .collect();
        cartridge.partitions[0].flushed = cartridge.partitions[0].objects.len();
        let library = SimLibrary::new(1, 1, 1);
        library.insert_cartridge(cartridge, 0).unwrap();
        library.load_into_drive("MODELTO8", 0).unwrap();
        let device = library.drive(0);
        let key = ReservationKey::new(1, 6);
        fence(&device, key).unwrap();
        let tracked = Tracked::new(&device, "sequential_read");
        let holder = ReadHolderCheck::default();
        let bracketed = Cell::new(false);
        let checkpoints = Cell::new(0);
        let local_checks = Cell::new(0);
        let checked = Guard::new(&tracked, || {
            local_checks.set(local_checks.get() + 1);
            if !bracketed.get() {
                checkpoints.set(checkpoints.get() + 1);
                holder.verify(&tracked, key, || Ok(()))?;
            }
            Ok(())
        });
        let drive = TapeDrive::new(&checked);
        let mut actual = Vec::new();
        let transferred = drive
            .with_fixed_batches(
                || Ok(()),
                || {
                    let before = device.command_log().len();
                    checkpoints.set(0);
                    local_checks.set(0);
                    let result = read_spool_batches(
                        &checked,
                        TransferBuffer::new(RANGE_CHUNK_BYTES as usize),
                        input.len() as u64,
                        &bracketed,
                        Some(&trusted),
                        |data| actual.write_all(data).map_err(Into::into),
                    )?;
                    let commands = device.command_log();
                    let body = &commands[before..];
                    assert_eq!(body.iter().filter(|&&op| op == READ_6).count(), batch_count);
                    assert!(body.contains(&PERSISTENT_RESERVE_IN));
                    // At worst a time-triggered refresh before each later READ,
                    // plus the leading and closing proof, never two per READ.
                    assert!(
                        checkpoints.get() <= batch_count + 1,
                        "{} PR holder checks",
                        checkpoints.get()
                    );
                    assert!(local_checks.get() >= 2 * batch_count);
                    assert!(!bracketed.get());
                    Ok(result.0)
                },
            )
            .unwrap();
        assert_eq!(transferred, Some(input.len() as u64));
        assert_eq!(actual, input);
    }

    #[test]
    fn fixed_read_window_stops_after_loss_partial_and_unit_attention() {
        use crate::daemon::executor::monitor::Tracked;
        use crate::daemon::permission::{GuardedTransport, Permission, Phase};
        use crate::scsi::cdb::opcode::READ_6;
        use crate::scsi::onboarding_test_fixture::{
            Fault, FaultAction, LogicalObject, SimCartridge, SimLibrary,
        };
        use crate::scsi::reservation::{ReadHolderCheck, fence};

        for failure in 0..4 {
            let mut cartridge = SimCartridge::blank("MODELTO8", 8 << 30);
            cartridge.partitions[0].objects = (0..12)
                .map(|_| LogicalObject::Record(vec![0x41; BATCH_RECORD_BYTES]))
                .collect();
            cartridge.partitions[0].flushed = cartridge.partitions[0].objects.len();
            let library = SimLibrary::new(1, 1, 1);
            library.insert_cartridge(cartridge, 0).unwrap();
            library.load_into_drive("MODELTO8", 0).unwrap();
            let device = library.drive(0);
            let key = ReservationKey::new(1, 6);
            fence(&device, key).unwrap();
            let trace = device.fixture_command_log_handle();
            if failure >= 2 {
                device.inject(Fault {
                    opcode: READ_6,
                    action: if failure == 2 {
                        FaultAction::GoodShort(BATCH_RECORD_BYTES)
                    } else {
                        FaultAction::CheckCondition {
                            sense_key: 6,
                            asc: 0x29,
                            ascq: 0,
                        }
                    },
                    after: 1,
                    remaining: 1,
                });
            }
            let permit = Arc::new(Permission::default());
            assert!(permit.renew(6, Phase::Serving, Instant::now() + Duration::from_secs(30)));
            let guarded = GuardedTransport::new(Box::new(device), permit.clone(), 6);
            let tracked = Tracked::new(&guarded, "sequential_read");
            let holder = ReadHolderCheck::default();
            let bracketed = Cell::new(false);
            let checked = Guard::new(&tracked, || {
                if !permit.allows(6, Phase::Serving) {
                    return Err(TapeError::NotReady("read permit lost".into()));
                }
                if !bracketed.get() {
                    holder.verify(&tracked, key, || Ok(()))?;
                }
                Ok(())
            });
            let drive = TapeDrive::new(&checked);
            let mut buffer = TransferBuffer::new(RANGE_CHUNK_BYTES as usize);
            let stopped = Cell::new(0);
            let result = drive.with_fixed_batches(
                || Ok(()),
                || {
                    with_body_pr_window(&checked, &bracketed, |read| {
                        assert!(read(buffer.as_mut_slice())?);
                        if failure == 0 {
                            let contender = library.drive_as(0, 1);
                            fence(&contender, ReservationKey::new(2, 7))?;
                        } else if failure == 1 {
                            permit.close(6);
                        }
                        let error = read(buffer.as_mut_slice()).unwrap_err();
                        stopped.set(trace.lock().unwrap().len());
                        assert!(read(buffer.as_mut_slice()).is_err());
                        assert_eq!(trace.lock().unwrap().len(), stopped.get());
                        Err::<(), _>(error)
                    })
                },
            );
            assert!(result.is_err());
            assert!(stopped.get() != 0);
            assert_eq!(
                trace.lock().unwrap().len(),
                stopped.get(),
                "failure {failure} restored mode or issued another CDB"
            );
            assert!(!bracketed.get());
        }
    }

    #[test]
    fn second_read_proceeds_while_first_batch_is_still_writing() {
        let (started, first_write) = sync_channel(1);
        let (proceed, second_read) = sync_channel(1);
        let timeout = Duration::from_secs(5);
        let mut reads = 0;
        let mut writes = Vec::new();
        let observed = &mut writes;
        let (complete, _, _) = transfer_fixed_batches(
            TransferBuffer::new(RANGE_CHUNK_BYTES as usize),
            2 * RANGE_CHUNK_BYTES,
            |buffer| {
                reads += 1;
                if reads == 2 {
                    first_write
                        .recv_timeout(timeout)
                        .map_err(io::Error::other)?;
                    proceed.send(()).map_err(io::Error::other)?;
                }
                buffer.fill(reads);
                Ok(true)
            },
            move |buffer| {
                if observed.is_empty() {
                    started.send(()).map_err(io::Error::other)?;
                    second_read
                        .recv_timeout(timeout)
                        .map_err(io::Error::other)?;
                }
                assert!(buffer.iter().all(|&byte| byte == buffer[0]));
                observed.push(buffer[0]);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(complete, 2 * RANGE_CHUNK_BYTES);
        assert_eq!(writes, [1, 2]);
    }

    #[test]
    fn spool_error_stops_the_pipeline_and_is_reported() {
        let mut reads = 0;
        let result = transfer_fixed_batches(
            TransferBuffer::new(RANGE_CHUNK_BYTES as usize),
            4 * RANGE_CHUNK_BYTES,
            |_| {
                reads += 1;
                Ok(true)
            },
            |_| Err(io::Error::from(io::ErrorKind::StorageFull).into()),
        );
        assert!(matches!(result, Err(TapeError::Io(e)) if e.kind() == io::ErrorKind::StorageFull));
        assert!(reads <= 2);
    }
}
