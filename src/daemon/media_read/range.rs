use std::io::{self, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::HttpBody;
use bytes::Bytes;
use hyper::body::{Frame as HttpFrame, SizeHint};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use uuid::Uuid;

use super::super::executor::ReadError;
use crate::error::{Result as TapeResult, TapeError};
use crate::managed_catalog::{RANGE_CHUNK_BYTES, RangeChecksums};
use crate::scsi::buffer::TransferBuffer;

pub(crate) const MAX_RANGE_MIB: u64 = 256;
pub(crate) const MAX_RANGE_BYTES: u64 = MAX_RANGE_MIB << 20;

#[derive(Debug, Clone, Copy)]
pub struct RangeRequest {
    pub(crate) file: Uuid,
    pub(crate) version: u64,
    pub(crate) start: u64,
    pub(crate) end: u64,
}

impl RangeRequest {
    pub(crate) fn continues(self, previous: Self) -> bool {
        self.file == previous.file
            && self.version == previous.version
            && self.start == previous.end
            && self.start.is_multiple_of(RANGE_CHUNK_BYTES)
    }
}

pub(crate) enum RangeFrame {
    Data(Bytes),
    Unsupported,
    Failed(ReadError),
}

#[derive(Debug)]
pub struct RangeOutput {
    sender: mpsc::Sender<RangeFrame>,
    deadline: tokio::task::AbortHandle,
    expired: watch::Receiver<bool>,
    // A timed out HTTP request cannot return the permit while the drive still runs.
    _permit: Arc<OwnedSemaphorePermit>,
}

pub(crate) fn pipe(
    permit: Arc<OwnedSemaphorePermit>,
    timeout: Duration,
) -> (RangeOutput, mpsc::Receiver<RangeFrame>) {
    let (sender, receiver) = mpsc::channel(2);
    let (expire, expired) = watch::channel(false);
    let deadline = tokio::spawn(async move {
        tokio::time::sleep(timeout).await;
        let _ = expire.send(true);
    })
    .abort_handle();
    (
        RangeOutput {
            sender,
            deadline,
            expired,
            _permit: permit,
        },
        receiver,
    )
}

impl RangeOutput {
    pub(crate) fn check_live(&self) -> io::Result<()> {
        if self.sender.is_closed() || *self.expired.borrow() {
            return Err(disconnected());
        }
        Ok(())
    }

    pub(crate) fn complete(self, result: Result<Option<Bytes>, ReadError>) {
        let frame = match result {
            Ok(Some(last)) => RangeFrame::Data(last),
            Ok(None) => RangeFrame::Unsupported,
            Err(error) => RangeFrame::Failed(error),
        };
        let _ = self.send(frame);
    }

    // The caller has joined the body producer, leaving this as the only sender.
    pub(crate) fn can_complete_without_waiting(&self) -> bool {
        self.sender.capacity() != 0 && self.check_live().is_ok()
    }

    fn send(&self, frame: RangeFrame) -> io::Result<()> {
        self.check_live()?;
        let mut expired = self.expired.clone();
        futures_executor::block_on(async {
            tokio::select! {
                biased;
                _ = expired.wait_for(|expired| *expired) => Err(disconnected()),
                result = self.sender.send(frame) => result.map_err(|_| disconnected()),
            }
        })
    }
}

impl Drop for RangeOutput {
    fn drop(&mut self) {
        self.deadline.abort();
    }
}

fn disconnected() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "范围读取的客户端连接已关闭或超时",
    )
}

pub(crate) struct RangeBody {
    pub(crate) first: Option<Bytes>,
    pub(crate) receiver: mpsc::Receiver<RangeFrame>,
    pub(crate) remaining: u64,
    pub(crate) _permit: Arc<OwnedSemaphorePermit>,
}

impl HttpBody for RangeBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<HttpFrame<Bytes>, Self::Error>>> {
        if self.remaining == 0 {
            return Poll::Ready(None);
        }
        let frame = if let Some(first) = self.first.take() {
            Some(RangeFrame::Data(first))
        } else {
            std::task::ready!(self.receiver.poll_recv(cx))
        };
        let bytes = match frame {
            Some(RangeFrame::Data(bytes))
                if !bytes.is_empty() && bytes.len() as u64 <= self.remaining =>
            {
                bytes
            }
            Some(RangeFrame::Failed(error)) => {
                return Poll::Ready(Some(Err(io::Error::other(error.to_string()))));
            }
            _ => {
                return Poll::Ready(Some(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "范围正文未完整返回",
                ))));
            }
        };
        self.remaining -= bytes.len() as u64;
        Poll::Ready(Some(Ok(HttpFrame::data(bytes))))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

struct BodyBuffer {
    bytes: Option<TransferBuffer>,
    start: usize,
    end: usize,
    recycle: mpsc::Sender<TransferBuffer>,
}

impl AsRef<[u8]> for BodyBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes.as_ref().expect("owned range buffer").as_slice()[self.start..self.end]
    }
}

impl Drop for BodyBuffer {
    fn drop(&mut self) {
        if let Some(bytes) = self.bytes.take() {
            let _ = self.recycle.try_send(bytes);
        }
    }
}

struct UnverifiedChunk {
    body: BodyBuffer,
    len: usize,
    sha256: [u8; 32],
    last: bool,
}

impl UnverifiedChunk {
    fn verify(self) -> TapeResult<Bytes> {
        let data = self.body.bytes.as_ref().expect("range buffer").as_slice();
        let digest: [u8; 32] = Sha256::digest(&data[..self.len]).into();
        if digest != self.sha256 {
            return Err(TapeError::ReadIntegrity("磁带范围正文 SHA-256 不符"));
        }
        Ok(Bytes::from_owner(self.body))
    }
}

fn missing_chunk() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "范围正文或摘要缺失")
}

pub(crate) struct RangeWriter<'a> {
    request: RangeRequest,
    output: &'a RangeOutput,
    checksums: RangeChecksums,
    expanded_end: u64,
    index: usize,
    offset: u64,
    buffer: Option<TransferBuffer>,
    filled: usize,
    pending: mpsc::Sender<UnverifiedChunk>,
    recycle: mpsc::Sender<TransferBuffer>,
    available: mpsc::Receiver<TransferBuffer>,
}

impl<'a> RangeWriter<'a> {
    pub(crate) fn stream(
        request: RangeRequest,
        checksums: RangeChecksums,
        expanded_end: u64,
        output: &'a RangeOutput,
        read: impl FnOnce(&mut Self) -> TapeResult<()>,
    ) -> TapeResult<Bytes> {
        let pipelined = expanded_end.saturating_sub(checksums.first_offset) > RANGE_CHUNK_BYTES;
        let buffers = if pipelined { 2 } else { 1 };
        let (recycle, available) = mpsc::channel(buffers);
        for _ in 0..buffers {
            let buffer =
                TransferBuffer::try_new(RANGE_CHUNK_BYTES as usize).map_err(io::Error::other)?;
            assert!(recycle.try_send(buffer).is_ok(), "free range buffer slot");
        }
        let (pending, mut chunks) = mpsc::channel(buffers);
        let mut writer = Self {
            request,
            output,
            offset: checksums.first_offset,
            checksums,
            expanded_end,
            index: 0,
            buffer: None,
            filled: 0,
            pending,
            recycle,
            available,
        };
        // A single checksum chunk is the last frame. Verify it on the
        // reader and return it to the caller for the final read proofs.
        if !pipelined {
            read(&mut writer)?;
            output.check_live()?;
            return chunks.try_recv().map_err(|_| missing_chunk())?.verify();
        }
        // Each of the two transfer buffers is owned by exactly one stage.
        // Join before publishing the terminal frame, including on a read failure.
        std::thread::scope(|scope| {
            let verify = std::thread::Builder::new()
                .name("ltfsd-range-verify".into())
                .spawn_scoped(scope, move || -> TapeResult<Bytes> {
                    while let Some(chunk) = chunks.blocking_recv() {
                        output.check_live()?;
                        let last = chunk.last;
                        let body = chunk.verify()?;
                        if last {
                            return Ok(body);
                        }
                        output.send(RangeFrame::Data(body))?;
                    }
                    Err(missing_chunk().into())
                })?;
            let read = read(&mut writer);
            drop(writer);
            let verified = verify
                .join()
                .map_err(|_| io::Error::other("范围正文校验线程退出"))?;
            match (read, verified) {
                (Err(TapeError::Io(read)), Err(error @ TapeError::ReadIntegrity(_)))
                    if read.kind() == io::ErrorKind::BrokenPipe =>
                {
                    Err(error)
                }
                (Err(error), _) => Err(error),
                (Ok(()), result) => result,
            }
        })
    }

    pub(crate) fn buffer(&mut self) -> io::Result<&mut [u8]> {
        self.check_live()?;
        if self.buffer.is_none() {
            self.next_buffer()?;
        }
        Ok(self
            .buffer
            .as_mut()
            .ok_or_else(disconnected)?
            .as_mut_slice())
    }

    pub(crate) fn read_batches(
        &mut self,
        mut read: impl FnMut(&mut [u8]) -> TapeResult<bool>,
    ) -> TapeResult<Option<u64>> {
        while self.expanded_end - self.offset >= RANGE_CHUNK_BYTES {
            if !read(self.buffer()?)? {
                // A confirmed ILI consumed tape records but did not contribute a
                // checksum block. The caller must restore mode and re-position.
                return Ok(Some(self.offset));
            }
            self.check_live()?;
            self.consume(RANGE_CHUNK_BYTES as usize)?;
        }
        Ok(None)
    }

    pub(crate) fn read_records(
        &mut self,
        record_size: usize,
        mut read: impl FnMut(&mut [u8]) -> TapeResult<usize>,
    ) -> TapeResult<()> {
        if record_size == 0 || record_size > RANGE_CHUNK_BYTES as usize {
            return Err(TapeError::Ltfs("范围读取的记录大小超出缓冲区".into()));
        }
        let mut scratch = None;
        let mut next_record = |target: &mut [u8], remaining: u64| {
            let transferred = read(target)?;
            if transferred == 0 || transferred > target.len() {
                return Err(TapeError::Ltfs(format!(
                    "范围正文记录长度异常: {transferred}，剩余 {remaining} 字节"
                )));
            }
            Ok(remaining.min(transferred as u64) as usize)
        };
        while self.offset < self.expanded_end {
            self.check_live()?;
            let remaining = self.expanded_end - self.offset - self.filled as u64;
            if self.filled + record_size <= RANGE_CHUNK_BYTES as usize {
                let filled = self.filled;
                let buffer = self.buffer()?;
                let used = next_record(&mut buffer[filled..][..record_size], remaining)?;
                self.check_live()?;
                self.consume(used)?;
            } else {
                // 非末尾短记录会使下条记录跨过校验块边界。仍按原逻辑裁剪并校验。
                let target = scratch
                    .get_or_insert_with(|| TransferBuffer::new(record_size))
                    .as_mut_slice();
                let used = next_record(target, remaining)?;
                self.write_all(&target[..used])?;
            }
        }
        Ok(())
    }

    fn next_buffer(&mut self) -> io::Result<()> {
        let mut expired = self.output.expired.clone();
        self.buffer = futures_executor::block_on(async {
            tokio::select! {
                biased;
                _ = self.pending.closed() => None,
                _ = self.output.sender.closed() => None,
                _ = expired.wait_for(|expired| *expired) => None,
                buffer = self.available.recv() => buffer,
            }
        });
        self.buffer.as_ref().map(|_| ()).ok_or_else(disconnected)
    }

    fn check_live(&self) -> io::Result<()> {
        if self.pending.is_closed() {
            return Err(disconnected());
        }
        self.output.check_live()
    }

    fn chunk_length(&self) -> usize {
        (self.expanded_end - self.offset).min(RANGE_CHUNK_BYTES) as usize
    }

    fn consume(&mut self, count: usize) -> io::Result<()> {
        self.filled += count;
        let want = self.chunk_length();
        if self.filled < want {
            return Ok(());
        }
        let sha256 = *self
            .checksums
            .digests
            .get(self.index)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "范围正文摘要缺失"))?;
        self.index += 1;
        let next = self.offset + want as u64;
        let body = BodyBuffer {
            bytes: self.buffer.take(),
            start: (self.request.start.max(self.offset) - self.offset) as usize,
            end: (self.request.end.min(next) - self.offset) as usize,
            recycle: self.recycle.clone(),
        };
        self.offset = next;
        self.filled = 0;
        self.pending
            .try_send(UnverifiedChunk {
                body,
                len: want,
                sha256,
                last: next == self.expanded_end,
            })
            .map_err(|_| disconnected())
    }
}

impl Write for RangeWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.check_live()?;
        let count = (self.chunk_length() - self.filled).min(data.len());
        if count == 0 {
            return Ok(0);
        }
        let filled = self.filled;
        let buffer = self.buffer()?;
        buffer[filled..filled + count].copy_from_slice(&data[..count]);
        self.consume(count)?;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use tokio::sync::Semaphore;

    #[tokio::test]
    async fn full_response_pipe_cannot_keep_device_busy_for_the_next_range() {
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let (output, mut receiver) = pipe(Arc::new(permit), Duration::from_secs(5));
        assert!(output.can_complete_without_waiting());
        for _ in 0..2 {
            output
                .send(RangeFrame::Data(Bytes::from_static(b"part")))
                .unwrap();
        }
        assert!(!output.can_complete_without_waiting());
        assert!(receiver.recv().await.is_some());
        assert!(output.can_complete_without_waiting());
        drop(receiver);
        assert!(!output.can_complete_without_waiting());
    }
    #[tokio::test]
    async fn verified_range_returns_the_same_memory_filled_by_the_reader() {
        let record_size = 512 * 1024;
        let input = vec![23; record_size + 17];
        let request = RangeRequest {
            file: Uuid::new_v4(),
            version: 1,
            start: 3,
            end: input.len() as u64,
        };
        let permits = Arc::new(Semaphore::new(1));
        let (output, mut receiver) = pipe(
            Arc::new(permits.try_acquire_owned().unwrap()),
            Duration::from_secs(5),
        );
        let expected = RangeChecksums {
            first_offset: 0,
            digests: vec![Sha256::digest(&input).into()],
        };
        let mut source = input.chunks(record_size);
        let mut first_address = None;
        let body = RangeWriter::stream(request, expected, request.end, &output, |writer| {
            assert_eq!(writer.available.len(), 1, "单块请求只需一个正文缓冲");
            writer.read_records(record_size, |slot| {
                first_address.get_or_insert(slot.as_ptr() as usize);
                assert_eq!(slot.as_ptr() as usize % 4096, 0);
                let record = source.next().unwrap();
                slot[..record.len()].copy_from_slice(record);
                Ok(record.len())
            })
        })
        .unwrap();
        assert_eq!(body.as_ptr() as usize, first_address.unwrap() + 3);
        assert_eq!(body.as_ref(), &input[3..]);
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn a_bad_later_chunk_leaves_the_http_body_incomplete() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let request = RangeRequest {
                file: Uuid::new_v4(),
                version: 1,
                start: 0,
                end: 2 * RANGE_CHUNK_BYTES,
            };
            let permits = Arc::new(Semaphore::new(1));
            let permit = Arc::new(permits.try_acquire_owned().unwrap());
            let (output, mut receiver) = pipe(permit.clone(), Duration::from_secs(5));
            let producer = tokio::task::spawn_blocking(move || {
                let good = vec![19; RANGE_CHUNK_BYTES as usize];
                let expected = RangeChecksums {
                    first_offset: 0,
                    digests: vec![Sha256::digest(&good).into(), [0; 32]],
                };
                let result =
                    RangeWriter::stream(request, expected, request.end, &output, |writer| {
                        let mut copied = 0;
                        writer.read_records(512 << 10, |slot| {
                            // The first short record makes a later record span the checksum boundary.
                            let count = if copied == 0 {
                                slot.len() - 1
                            } else {
                                slot.len()
                            };
                            slot[..count].fill(19);
                            copied += count;
                            Ok(count)
                        })
                    });
                assert!(matches!(result, Err(TapeError::ReadIntegrity(_))));
                output.complete(Err(ReadError::Failed("范围正文校验失败".into())));
            });
            let Some(RangeFrame::Data(first)) = receiver.recv().await else {
                panic!("首个已校验块应可立即读取")
            };
            let mut body = RangeBody {
                first: Some(first),
                receiver,
                remaining: request.end,
                _permit: permit,
            };
            let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
            assert_eq!(first.len() as u64, RANGE_CHUNK_BYTES);
            assert!(first.iter().all(|byte| *byte == 19));
            assert!(body.frame().await.unwrap().is_err());
            producer.await.unwrap();
        });
    }
}
