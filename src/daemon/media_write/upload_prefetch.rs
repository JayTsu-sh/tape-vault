//! Bounded producer of page-aligned LTFS batches. The producer fills the
//! next transfer during WRITE. A successful transfer goes to the digest
//! worker, and only a returned buffer may be given back to the producer.
use super::{Result, TapeError, UploadChunkDigests, catalog_error};
use crate::daemon::executor::write_queue::DirectBody;
use crate::ltfs::volume::BlockSource;
use crate::scsi::buffer::TransferBuffer;
use std::io::{self, Read};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};

const CHUNK_BYTES: usize = 2 * 1024 * 1024;
pub(super) const PREFETCH_MIN_BYTES: u64 = 4 * CHUNK_BYTES as u64;

pub(super) fn batch_bytes(record: usize, length: u64, fixed: Option<usize>) -> usize {
    fixed.unwrap_or_else(|| {
        if length < PREFETCH_MIN_BYTES {
            record
        } else {
            (CHUNK_BYTES / record).max(1) * record
        }
    })
}

type Batch = (TransferBuffer, usize);

enum Credit {
    Allocate,
    Primed(TransferBuffer),
    Reuse(TransferBuffer),
    Retire(TransferBuffer),
}

// In addition to the drive's two to four buffers, allow at most four 4 MiB or
// two 8 MiB buffers including the alignment space of each allocation.
const MAX_BUFFERS: usize = 4;
const PREFETCH_STORAGE: usize = MAX_BUFFERS * TransferBuffer::storage_bytes(4 << 20);

pub(super) struct PrefetchedReader<'a> {
    direct: Option<&'a DirectBody>,
    receiver: Receiver<Option<Batch>>,
    current: Option<Batch>,
    offset: usize,
    record: usize,
    recycle: SyncSender<Credit>,
    target: usize,
    limit: usize,
    waited: bool,
    previous_wait: Option<bool>,
    eof: bool,
}

impl Drop for PrefetchedReader<'_> {
    fn drop(&mut self) {
        if !self.eof
            && let Some(body) = self.direct
        {
            body.stop_reading();
        }
    }
}

impl PrefetchedReader<'_> {
    fn ready(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.current.as_ref().is_some_and(|(_, n)| self.offset < *n) {
            if let Some(body) = self.direct {
                body.require_live()?;
            }
            return Ok(true);
        }
        if let Some((buffer, _)) = self.current.take() {
            let _ = self.recycle.try_send(Credit::Reuse(buffer));
        }
        self.offset = 0;
        let interrupted = || io::Error::new(io::ErrorKind::UnexpectedEof, "上传预读未完成");
        self.waited = false;
        self.current = match self.receiver.try_recv() {
            Ok(ready) => ready,
            Err(TryRecvError::Empty) => {
                self.waited = true;
                self.receiver.recv().map_err(|_| interrupted())?
            }
            Err(TryRecvError::Disconnected) => return Err(interrupted()),
        };
        if let Some(body) = self.direct {
            body.require_live()?;
        }
        self.eof = self.current.is_none();
        Ok(!self.eof)
    }
}

impl BlockSource for PrefetchedReader<'_> {
    fn next_block(&mut self) -> Result<Option<&[u8]>> {
        if !self.ready()? {
            return Ok(None);
        }
        let (buffer, used) = self.current.as_ref().unwrap();
        let start = self.offset;
        self.offset = (*used).min(start + self.record);
        Ok(Some(&buffer.as_slice()[start..self.offset]))
    }

    fn fill_fixed_batch(
        &mut self,
        out: &mut TransferBuffer,
        used: usize,
        record: usize,
    ) -> Result<()> {
        if !self.ready()? || self.offset != 0 || self.record != record {
            return Err(TapeError::ReadIntegrity("预读批次起点或记录大小不符"));
        }
        let (filled, n) = self.current.take().unwrap();
        if filled.as_slice().len() != out.as_slice().len() || n != used {
            return Err(TapeError::ReadIntegrity("预读批次与写驱长度不符"));
        }
        let spare = std::mem::replace(out, filled);
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        crate::daemon::write_perf_fixture::prefetch_swap(used);
        if let Some(body) = self.direct {
            // Ignore startup. Grow by one only on two consecutive waits
            // with more input queued. Immediate delivery indicates backlog:
            // retire a returned spare, never a buffer owned by WRITE or SHA.
            let starting = self.previous_wait.is_none();
            let starved = !starting && self.waited && body.has_queued_input();
            let repeated = self.previous_wait.replace(starved) == Some(true) && starved;
            if !starting && !self.waited && self.target > 1 {
                self.target -= 1;
                let _ = self.recycle.try_send(Credit::Retire(spare));
                return Ok(());
            }
            if repeated && self.target < self.limit {
                self.previous_wait = Some(false);
                self.target += 1;
                let _ = self.recycle.try_send(Credit::Reuse(spare));
                let _ = self.recycle.try_send(Credit::Allocate);
                return Ok(());
            }
        }
        let _ = self.recycle.try_send(Credit::Reuse(spare));
        Ok(())
    }
}

fn produce<R: Read>(
    mut source: UploadChunkDigests<R>,
    sender: SyncSender<Option<Batch>>,
    available: Receiver<Credit>,
    batch: usize,
    record: usize,
    allocate: impl FnMut(usize) -> Option<TransferBuffer>,
) -> Result<Vec<[u8; 32]>> {
    let size = source.length();
    produce_batches(
        &mut source,
        size,
        &sender,
        available,
        batch,
        record,
        allocate,
        |source, data| source.observe(data),
    )?;
    // EOF is an explicit success message, issued only once the exact source
    // length and chunk digests are verified. Disconnect is a read error.
    let digests = source
        .finish()
        .map_err(|error| catalog_error("确认上传分块摘要", error))?;
    sender
        .send(None)
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
    Ok(digests)
}

/// Fill each credited buffer directly from the source. The caller owns
/// the digest contract and sends EOF only after its source reports EOF.
fn produce_batches<R: Read + ?Sized>(
    source: &mut R,
    mut remaining: u64,
    sender: &SyncSender<Option<Batch>>,
    available: Receiver<Credit>,
    batch: usize,
    record: usize,
    mut allocate: impl FnMut(usize) -> Option<TransferBuffer>,
    mut observe_primed: impl FnMut(&mut R, &[u8]) -> io::Result<()>,
) -> Result<()> {
    // The target counts requested credits. Only the producer knows how
    // many allocations actually succeeded. Never retire its last buffer.
    let mut allocated = 0;
    while remaining != 0 {
        let credit = available
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
        let mut filled = 0;
        let mut bytes = match credit {
            Credit::Primed(buffer) => {
                if allocated != 0 || buffer.as_slice().len() != batch {
                    return Err(TapeError::ReadIntegrity("直传首记录与预读批次不符"));
                }
                allocated += 1;
                filled = remaining.min(record as u64) as usize;
                observe_primed(source, &buffer.as_slice()[..filled])?;
                buffer
            }
            Credit::Retire(_) if allocated > 1 => {
                allocated -= 1;
                continue;
            }
            Credit::Reuse(buffer) | Credit::Retire(buffer) => buffer,
            Credit::Allocate => match allocate(batch) {
                Some(buffer) => {
                    allocated += 1;
                    buffer
                }
                None if allocated > 0 => continue,
                None => return Err(TapeError::NotReady("上传预读缓冲分配失败".into())),
            },
        };
        // Leave the last short record in its own buffer. The last fixed
        // WRITE can now take ownership without copying its complete records.
        let mut used = remaining.min(batch as u64) as usize;
        if used >= record {
            used -= used % record;
        }
        source.read_exact(&mut bytes.as_mut_slice()[filled..used])?;
        remaining -= used as u64;
        sender
            .send(Some((bytes, used)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
    }
    loop {
        match source.read(&mut [0]) {
            Ok(0) => break,
            Ok(_) => return Err(TapeError::ReadIntegrity("上传正文超过原长度")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) fn append<R: Read + Send>(
    source: UploadChunkDigests<R>,
    direct: Option<&DirectBody>,
    record: usize,
    fixed: Option<usize>,
    first: Option<TransferBuffer>,
    write: impl FnOnce(&mut PrefetchedReader) -> Result<u64>,
) -> Result<Vec<[u8; 32]>> {
    append_with_allocator(
        source,
        direct,
        record,
        fixed,
        first,
        |len| TransferBuffer::try_new(len).ok(),
        write,
    )
}

fn append_with_allocator<R: Read + Send>(
    source: UploadChunkDigests<R>,
    direct: Option<&DirectBody>,
    record: usize,
    fixed: Option<usize>,
    first: Option<TransferBuffer>,
    allocate: impl FnMut(usize) -> Option<TransferBuffer> + Send,
    write: impl FnOnce(&mut PrefetchedReader) -> Result<u64>,
) -> Result<Vec<[u8; 32]>> {
    let length = source.length();
    append_producer(
        length,
        direct,
        record,
        fixed,
        first,
        move |sender, available, batch, record| {
            produce(source, sender, available, batch, record, allocate)
        },
        write,
    )
}

/// Deferred input already observes whole and chunk digests plus the original
/// segment proof in RecordingReader. Keep that reader on the producer, so a
/// completed batch can be moved directly into the fixed WRITE destination.
#[cfg(feature = "fdb")]
pub(super) fn append_deferred(
    source: &mut (dyn Read + Send),
    length: u64,
    direct: &DirectBody,
    record: usize,
    fixed: Option<usize>,
    first: Option<TransferBuffer>,
    write: impl FnOnce(&mut PrefetchedReader) -> Result<u64>,
) -> Result<()> {
    append_producer(
        length,
        Some(direct),
        record,
        fixed,
        first,
        move |sender, available, batch, record| {
            produce_batches(
                source,
                length,
                &sender,
                available,
                batch,
                record,
                |len| TransferBuffer::try_new(len).ok(),
                // The original RecordingReader observed the primed record
                // before giving this allocation to its producer.
                |_, _| Ok(()),
            )?;
            sender
                .send(None)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
            Ok(())
        },
        write,
    )
}

fn append_producer<T: Send>(
    length: u64,
    direct: Option<&DirectBody>,
    record: usize,
    fixed: Option<usize>,
    first: Option<TransferBuffer>,
    produce: impl FnOnce(SyncSender<Option<Batch>>, Receiver<Credit>, usize, usize) -> Result<T> + Send,
    write: impl FnOnce(&mut PrefetchedReader) -> Result<u64>,
) -> Result<T> {
    std::thread::scope(|scope| {
        if record == 0 || record > 8 << 20 {
            return Err(TapeError::ReadIntegrity("预读记录大小无效"));
        }
        let batch = batch_bytes(record, length, fixed);
        if batch == 0 || batch > 8 << 20 || !batch.is_multiple_of(record) {
            return Err(TapeError::ReadIntegrity("预读批次与记录不对齐"));
        }
        // Spools and variable records retain the previous payload budget.
        // For 8 MiB direct writes, issue both existing prefetch credits at
        // startup. The first ready batch is consumed immediately, even if
        // the producer has not filled the second.
        let (target, limit) = if direct.is_some() && length < PREFETCH_MIN_BYTES {
            (1, 1)
        } else if direct.is_some() && fixed.is_some() {
            let limit = (PREFETCH_STORAGE / TransferBuffer::storage_bytes(batch)).min(MAX_BUFFERS);
            let target = if batch == 8 << 20 { limit } else { 1 };
            (target, limit)
        } else {
            let buffers = ((8 << 20) / batch).clamp(1, MAX_BUFFERS);
            (buffers, buffers)
        };
        let (sender, receiver) = sync_channel(limit);
        let (recycle, available) = sync_channel(limit);
        let mut first = first;
        for _ in 0..target {
            recycle
                .send(first.take().map_or(Credit::Allocate, Credit::Primed))
                .map_err(|_| TapeError::NotReady("上传预读启动失败".into()))?;
        }
        let worker = std::thread::Builder::new()
            .name("ltfsd-upload-prefetch".into())
            .spawn_scoped(scope, move || produce(sender, available, batch, record))?;
        let mut reader = PrefetchedReader {
            direct,
            receiver,
            current: None,
            offset: 0,
            record,
            recycle,
            target,
            limit,
            waited: false,
            previous_wait: None,
            eof: false,
        };
        let append = write(&mut reader);
        let eof = reader.eof;
        // Never join a producer while retaining a full channel. Dropping the
        // receiver also stops any read-ahead after a device or authority error.
        drop(reader);
        let produced = worker
            .join()
            .unwrap_or_else(|_| Err(TapeError::Io(io::Error::other("上传预读线程异常退出"))));
        // Keep the device/authority failure even when cancellation also stops
        // the producer. A disconnected input instead reports the source error.
        match (append, produced) {
            (Err(TapeError::Io(error)), Err(source))
                if error.kind() == io::ErrorKind::UnexpectedEof =>
            {
                Err(source)
            }
            (Err(error), _) => Err(error),
            (Ok(_), _) if !eof => {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "写带未消费完整上传正文").into())
            }
            (Ok(_), produced) => produced,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_catalog::ContentDigest;
    use sha2::{Digest, Sha256};
    use std::io::Cursor;

    #[test]
    fn aligned_batches_exchange_ownership_and_preserve_variable_tail() {
        let batch = 8 << 20;
        let record = 512 << 10;
        for tail in [0, 17, record + 17] {
            let data: Vec<u8> = (0..batch * 2 + tail).map(|n| (n % 241) as u8).collect();
            let source = UploadChunkDigests::new(
                Cursor::new(&data),
                data.len() as u64,
                ContentDigest::Sha256(Sha256::digest(&data).into()),
            );
            let digests = append(source, None, record, Some(batch), None, |reader| {
                let mut out = TransferBuffer::new(batch);
                let mut offset = 0;
                while data.len() - offset >= record {
                    let n = ((data.len() - offset) / record * record).min(batch);
                    let ptr = out.as_slice().as_ptr();
                    reader.fill_fixed_batch(&mut out, n, record)?;
                    if n == batch {
                        assert_ne!(out.as_slice().as_ptr(), ptr);
                    }
                    assert_eq!(&out.as_slice()[..n], &data[offset..offset + n]);
                    offset += n;
                }
                if offset != data.len() {
                    assert_eq!(reader.next_block()?.unwrap(), &data[offset..]);
                }
                assert!(reader.next_block()?.is_none());
                Ok(data.len() as u64)
            })
            .unwrap();
            assert_eq!(
                digests,
                data.chunks(CHUNK_BYTES)
                    .map(|d| <[u8; 32]>::from(Sha256::digest(d)))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn prefetch_preserves_bytes_and_chunk_digests_across_partial_reads() {
        let input: Vec<_> = (0..PREFETCH_MIN_BYTES as usize + 17)
            .map(|n| (n % 251) as u8)
            .collect();
        let expected: Vec<[u8; 32]> = input
            .chunks(CHUNK_BYTES)
            .map(|chunk| Sha256::digest(chunk).into())
            .collect();
        let source = UploadChunkDigests::new(
            Cursor::new(&input),
            input.len() as u64,
            ContentDigest::Sha256(Sha256::digest(&input).into()),
        );
        let mut output = Vec::new();
        let digests = append(source, None, 513, None, None, |reader| {
            while let Some(record) = reader.next_block()? {
                output.extend_from_slice(record);
            }
            Ok(output.len() as u64)
        })
        .unwrap();
        assert_eq!(output, input);
        assert_eq!(digests, expected);
    }

    #[test]
    fn prefetch_short_source_and_early_writer_failure_are_errors() {
        let source = || {
            UploadChunkDigests::new(
                Cursor::new(vec![0; PREFETCH_MIN_BYTES as usize]),
                PREFETCH_MIN_BYTES + 1,
                ContentDigest::Sha256([0; 32]),
            )
        };
        assert!(
            append(source(), None, 512, None, None, |reader| {
                while reader.next_block()?.is_some() {}
                Ok(0)
            })
            .is_err()
        );
        assert!(matches!(
            append(source(), None, 512, None, None, |_reader| Err(
                TapeError::NotReady("失权".into())
            )),
            Err(TapeError::NotReady(_))
        ));
    }
}

#[cfg(test)]
mod stream_tests;
