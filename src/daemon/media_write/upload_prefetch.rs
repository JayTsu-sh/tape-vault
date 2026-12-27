//! Bounded producer of page-aligned LTFS batches. The producer fills the
//! next transfer during WRITE. A successful transfer goes to the digest
//! worker, and only a returned buffer may be given back to the producer.
use super::{Result, TapeError, UploadChunkDigests, catalog_error};
use crate::ltfs::volume::BlockSource;
use crate::scsi::buffer::TransferBuffer;
use std::io::{self, Read};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

const CHUNK_BYTES: usize = 2 * 1024 * 1024;
pub(super) const PREFETCH_MIN_BYTES: u64 = 4 * CHUNK_BYTES as u64;

type Batch = (TransferBuffer, usize);

pub(super) struct PrefetchedReader {
    receiver: Receiver<Option<Batch>>,
    current: Option<Batch>,
    offset: usize,
    record: usize,
    recycle: SyncSender<TransferBuffer>,
    eof: bool,
}

impl PrefetchedReader {
    fn ready(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.current.as_ref().is_some_and(|(_, n)| self.offset < *n) {
            return Ok(true);
        }
        if let Some((buffer, _)) = self.current.take() {
            let _ = self.recycle.try_send(buffer);
        }
        self.offset = 0;
        self.current = self
            .receiver
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "上传预读未完成"))?;
        self.eof = self.current.is_none();
        Ok(!self.eof)
    }
}

impl BlockSource for PrefetchedReader {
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
        let (buffer, n) = self.current.as_ref().unwrap();
        if buffer.as_slice().len() != out.as_slice().len() || *n < used || *n - used >= record {
            return Err(TapeError::ReadIntegrity("预读批次与写驱长度不符"));
        }
        if *n == used {
            // No copy on the hot path. Return the spare immediately so input
            // and hashing can progress while the drive owns this batch.
            let (filled, _) = self.current.take().unwrap();
            let spare = std::mem::replace(out, filled);
            let _ = self.recycle.try_send(spare);
        } else {
            // One mixed batch at EOF: retain its short variable record until
            // the drive has left fixed mode. Never send it as a full record.
            out.as_mut_slice()[..used].copy_from_slice(&buffer.as_slice()[..used]);
            self.offset = used;
        }
        Ok(())
    }
}

fn produce<R: Read>(
    mut source: UploadChunkDigests<R>,
    sender: SyncSender<Option<Batch>>,
    available: Receiver<TransferBuffer>,
    batch: usize,
    buffers: usize,
) -> Result<Vec<[u8; 32]>> {
    let mut new_buffers = buffers;
    loop {
        let mut bytes = match available.try_recv() {
            Ok(bytes) => bytes,
            Err(_) if new_buffers > 0 => {
                new_buffers -= 1;
                TransferBuffer::try_new(batch)
                    .map_err(|_| TapeError::NotReady("上传预读缓冲分配失败".into()))?
            }
            Err(_) => available
                .recv()
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?,
        };
        let mut filled = 0;
        while filled < batch {
            match source.read(&mut bytes.as_mut_slice()[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        if filled == 0 {
            break;
        }
        sender
            .send(Some((bytes, filled)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "上传写带已停止"))?;
        if filled < batch {
            break;
        }
    }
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

pub(super) fn append<R: Read + Send>(
    source: UploadChunkDigests<R>,
    record: usize,
    fixed: Option<usize>,
    write: impl FnOnce(&mut PrefetchedReader) -> Result<u64>,
) -> Result<Vec<[u8; 32]>> {
    std::thread::scope(|scope| {
        if record == 0 || record > 8 << 20 {
            return Err(TapeError::ReadIntegrity("预读记录大小无效"));
        }
        let batch = fixed.unwrap_or_else(|| (CHUNK_BYTES / record).max(1) * record);
        if batch == 0 || batch > 8 << 20 || !batch.is_multiple_of(record) {
            return Err(TapeError::ReadIntegrity("预读批次与记录不对齐"));
        }
        // Cap producer-owned batches at the original 8 MiB payload budget.
        let buffers = ((8 << 20) / batch).clamp(1, 4);
        let (sender, receiver) = sync_channel(buffers);
        let (recycle, available) = sync_channel(buffers);
        let worker = std::thread::Builder::new()
            .name("ltfsd-upload-prefetch".into())
            .spawn_scoped(scope, move || {
                produce(source, sender, available, batch, buffers)
            })?;
        let mut reader = PrefetchedReader {
            receiver,
            current: None,
            offset: 0,
            record,
            recycle,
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
            let digests = append(source, record, Some(batch), |reader| {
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
        let digests = append(source, 513, None, |reader| {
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
            append(source(), 512, None, |reader| {
                while reader.next_block()?.is_some() {}
                Ok(0)
            })
            .is_err()
        );
        assert!(matches!(
            append(source(), 512, None, |_reader| Err(TapeError::NotReady(
                "失权".into()
            ))),
            Err(TapeError::NotReady(_))
        ));
    }
}
