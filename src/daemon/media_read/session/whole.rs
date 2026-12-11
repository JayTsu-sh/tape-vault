use super::*;
use crate::scsi::buffer::TransferBuffer;
use std::io;
use std::sync::mpsc::sync_channel;

pub(super) fn read_whole_body(
    device: &dyn ScsiTransport,
    label: &LtfsLabel,
    plan: &VerifiedPhysicalPlan,
    writer: &mut DigestingFile,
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
                transfer_fixed_batches(
                    original.take().expect("新批读缓冲"),
                    batch_bytes,
                    |bytes| drive.read_fixed_batch(bytes),
                    |bytes| writer.write_all(bytes),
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

/// Two buffers alternate between a guarded producer and an ordered disk sink.
/// The drive stays on the caller's thread. Only complete batches enter the queue.
fn transfer_fixed_batches(
    mut buffer: TransferBuffer,
    bytes: u64,
    mut read: impl FnMut(&mut [u8]) -> Result<bool>,
    mut write: impl FnMut(&[u8]) -> io::Result<()> + Send,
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
            |_| Err(io::Error::from(io::ErrorKind::StorageFull)),
        );
        assert!(matches!(result, Err(TapeError::Io(e)) if e.kind() == io::ErrorKind::StorageFull));
        assert!(reads <= 2);
    }
}
