use std::io::{self, Write};
use std::pin::Pin;
use std::sync::atomic::{
    AtomicBool, AtomicU64,
    Ordering::{Relaxed, Release},
};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::HttpBody;
use bytes::Bytes;
use hyper::body::{Frame as HttpFrame, SizeHint};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, mpsc, watch};
use tokio::task::coop::unconstrained;
use uuid::Uuid;

use super::super::executor::ReadError;
use crate::error::{Result as TapeResult, TapeError};
use crate::managed_catalog::{CopyLayoutBinding, RANGE_CHUNK_BYTES, RangeChecksums};
use crate::scsi::buffer::TransferBuffer;
use crate::tape::commands::{BATCH_RECORDS, MAX_BATCH_RECORDS};

pub(crate) const MAX_RANGE_MIB: u64 = 256;
pub(crate) const MAX_RANGE_BYTES: u64 = MAX_RANGE_MIB << 20;
const MAX_BATCH_CHUNKS: usize = MAX_BATCH_RECORDS / BATCH_RECORDS;

#[derive(Debug, Default)]
pub(super) struct StreamReadTiming {
    pub(super) buffer_wait_us: AtomicU64,
    pub(super) buffer_empty: AtomicU64,
    pub(super) chunk_hash_us: AtomicU64,
    pub(super) whole_hash_us: AtomicU64,
    pub(super) send_us: AtomicU64,
    pub(super) buffer_hold_us: AtomicU64,
}

fn observe(counter: &AtomicU64, since: Instant) {
    counter.fetch_add(since.elapsed().as_micros() as u64, Relaxed);
}

fn batch_bytes_for_length(whole: bool, length: u64, configured: Option<usize>) -> usize {
    let chunk = RANGE_CHUNK_BYTES as usize;
    if !whole || length < 4 * RANGE_CHUNK_BYTES {
        return chunk;
    }
    configured.unwrap_or_else(|| {
        // At least four batches of useful work amortize larger aligned
        // buffers. Range reads retain their existing two MiB bound.
        if length >= (4 * MAX_BATCH_CHUNKS * chunk) as u64 {
            MAX_BATCH_CHUNKS * chunk
        } else if length >= (8 * chunk) as u64 {
            2 * chunk
        } else {
            chunk
        }
    })
}

pub(super) fn buffer_bytes(whole: bool, length: u64) -> usize {
    static WHOLE_BATCH: OnceLock<Option<usize>> = OnceLock::new();
    let chunk = RANGE_CHUNK_BYTES as usize;
    let configured = *WHOLE_BATCH.get_or_init(|| {
        match std::env::var("TAPE_RS_WHOLE_READ_BATCH_MIB").as_deref() {
            Ok("8") => Some(MAX_BATCH_CHUNKS * chunk),
            Ok("4") => Some(2 * chunk),
            Ok("2") => Some(chunk),
            _ => None,
        }
    });
    batch_bytes_for_length(whole, length, configured)
}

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

#[derive(Debug, Clone, Copy)]
pub(crate) enum StreamReadRequest {
    Range(RangeRequest),
    S3Range {
        start: u64,
        end: u64,
    },
    Whole {
        object: Option<(Uuid, u64)>,
        length: u64,
    },
}

impl StreamReadRequest {
    pub(crate) fn range_bounds(self) -> Option<(u64, u64)> {
        match self {
            Self::Range(request) => Some((request.start, request.end)),
            Self::S3Range { start, end } => Some((start, end)),
            Self::Whole { .. } => None,
        }
    }
}

/// Speculative metadata and buffers held only for the existing admitted
/// request. It grants no tape access and cannot be forwarded to another node.
pub struct PreparedWholeRead {
    binding: CopyLayoutBinding,
    checksums: RangeChecksums,
    buffers: Vec<TransferBuffer>,
}

impl std::fmt::Debug for PreparedWholeRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedWholeRead")
            .field("buffers", &self.buffers.len())
            .finish_non_exhaustive()
    }
}

impl PreparedWholeRead {
    pub(crate) fn new(
        binding: CopyLayoutBinding,
        checksums: RangeChecksums,
        length: u64,
    ) -> io::Result<Self> {
        let batch_bytes = buffer_bytes(true, length);
        let buffers = allocate_buffers(stream_buffers(length, true, batch_bytes), batch_bytes)?;
        Ok(Self {
            binding,
            checksums,
            buffers,
        })
    }

    pub(super) fn matching(
        self,
        binding: &CopyLayoutBinding,
    ) -> Option<(RangeChecksums, Vec<TransferBuffer>)> {
        (self.binding == *binding).then_some((self.checksums, self.buffers))
    }
}

fn stream_buffers(length: u64, whole: bool, batch_bytes: usize) -> usize {
    if length <= RANGE_CHUNK_BYTES || (whole && length == batch_bytes as u64) {
        1
    } else if whole {
        4
    } else {
        2
    }
}

fn allocate_buffers(count: usize, bytes: usize) -> io::Result<Vec<TransferBuffer>> {
    (0..count)
        .map(|_| TransferBuffer::try_new(bytes).map_err(io::Error::other))
        .collect()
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
    cancel: watch::Sender<bool>,
    // A timed out HTTP request cannot return the permit while the drive still runs.
    _permit: Arc<OwnedSemaphorePermit>,
}

pub(crate) fn pipe(
    permit: Arc<OwnedSemaphorePermit>,
    timeout: Duration,
) -> (RangeOutput, mpsc::Receiver<RangeFrame>) {
    let (sender, receiver) = mpsc::channel(2);
    let (expire, expired) = watch::channel(false);
    let cancel = expire.clone();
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
            cancel,
            _permit: permit,
        },
        receiver,
    )
}

impl RangeOutput {
    pub(super) fn cancellation(&self) -> watch::Sender<bool> {
        self.cancel.clone()
    }

    pub(crate) fn check_live(&self) -> io::Result<()> {
        if self.sender.is_closed() || *self.expired.borrow() {
            return Err(disconnected());
        }
        Ok(())
    }

    pub(super) fn receiver_closed(&self) -> bool {
        self.sender.is_closed()
    }

    // This is the only sender after the verifier exits. Claim room for the
    // final frame before proving the read, so a slow client cannot postpone
    // its publication beyond the final authorization checks.
    pub(super) fn wait_to_complete(&self) -> io::Result<()> {
        self.check_live()?;
        let mut expired = self.expired.clone();
        futures_executor::block_on(unconstrained(async {
            tokio::select! {
                biased;
                _ = expired.wait_for(|expired| *expired) => Err(disconnected()),
                result = self.sender.reserve() => result.map(|_| ()).map_err(|_| disconnected()),
            }
        }))
    }

    pub(super) fn try_send_verified(&self, bytes: Bytes) -> io::Result<()> {
        self.check_live()?;
        self.sender
            .try_send(RangeFrame::Data(bytes))
            .map_err(|_| disconnected())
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
        futures_executor::block_on(unconstrained(async {
            tokio::select! {
                biased;
                _ = expired.wait_for(|expired| *expired) => Err(disconnected()),
                result = self.sender.send(frame) => result.map_err(|_| disconnected()),
            }
        }))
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
    timing: Option<(Arc<StreamReadTiming>, Instant)>,
}

impl AsRef<[u8]> for BodyBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.bytes.as_ref().expect("owned range buffer").as_slice()[self.start..self.end]
    }
}

impl Drop for BodyBuffer {
    fn drop(&mut self) {
        if let Some((timing, since)) = &self.timing {
            observe(&timing.buffer_hold_us, *since);
        }
        if let Some(bytes) = self.bytes.take() {
            let _ = self.recycle.try_send(bytes);
        }
    }
}

struct UnverifiedChunk {
    body: BodyBuffer,
    len: usize,
    sha256: [[u8; 32]; MAX_BATCH_CHUNKS],
    last: bool,
}

impl UnverifiedChunk {
    fn data(&self) -> &[u8] {
        &self.body.bytes.as_ref().expect("range buffer").as_slice()[..self.len]
    }

    fn verify_chunks(&self, timing: Option<&StreamReadTiming>) -> TapeResult<()> {
        let start = timing.map(|_| Instant::now());
        for (index, chunk) in self.data().chunks(RANGE_CHUNK_BYTES as usize).enumerate() {
            let digest: [u8; 32] = Sha256::digest(chunk).into();
            if digest != self.sha256[index] {
                return Err(TapeError::ReadIntegrity("磁带范围正文 SHA-256 不符"));
            }
        }
        if let Some((timing, start)) = timing.zip(start) {
            observe(&timing.chunk_hash_us, start);
        }
        Ok(())
    }

    fn finish(self, whole: Option<&mut Sha256>, timing: Option<&StreamReadTiming>) -> Bytes {
        if let Some(whole) = whole {
            let start = timing.map(|_| Instant::now());
            whole.update(self.data());
            if let Some((timing, start)) = timing.zip(start) {
                observe(&timing.whole_hash_us, start);
            }
        }
        Bytes::from_owner(self.body)
    }
}

fn verify_whole(proof: Option<(Sha256, [u8; 32])>) -> TapeResult<()> {
    if let Some((hash, expected)) = proof
        && <[u8; 32]>::from(hash.finalize()) != expected
    {
        return Err(TapeError::ReadIntegrity("磁带整对象 SHA-256 不符"));
    }
    Ok(())
}

fn missing_chunk() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "范围正文或摘要缺失")
}

// Only validated batches enter this stage. The whole digest and the client
// consume them in tape order, with the last batch reserved for final proofs.
fn finish_stream(
    mut next: impl FnMut() -> TapeResult<UnverifiedChunk>,
    output: &RangeOutput,
    whole: Option<[u8; 32]>,
    timing: Option<&StreamReadTiming>,
    verified_body: Option<&AtomicBool>,
) -> TapeResult<Bytes> {
    let mut sha = whole.map(|_| Sha256::new());
    loop {
        let chunk = next()?;
        output.check_live()?;
        let last = chunk.last;
        let body = chunk.finish(sha.as_mut(), timing);
        if last {
            verify_whole(sha.zip(whole))?;
            if let Some(verified_body) = verified_body {
                verified_body.store(true, Release);
            }
            return Ok(body);
        }
        let start = timing.map(|_| Instant::now());
        output.send(RangeFrame::Data(body))?;
        if let Some((timing, start)) = timing.zip(start) {
            observe(&timing.send_us, start);
        }
    }
}

pub(super) struct StreamReadOptions<'a> {
    prepared: Option<Vec<TransferBuffer>>,
    timing: Option<&'a Arc<StreamReadTiming>>,
    batch_bytes: usize,
    parallel_hash: bool,
    pub(super) verified_body: Option<&'a AtomicBool>,
}

impl<'a> StreamReadOptions<'a> {
    pub(super) fn new(
        whole_length: Option<u64>,
        prepared: Option<Vec<TransferBuffer>>,
        timing: Option<&'a Arc<StreamReadTiming>>,
    ) -> Self {
        static PARALLEL_HASH: OnceLock<Option<bool>> = OnceLock::new();
        Self {
            prepared,
            timing,
            verified_body: None,
            batch_bytes: buffer_bytes(whole_length.is_some(), whole_length.unwrap_or_default()),
            parallel_hash: whole_length.is_some_and(|len| {
                len > RANGE_CHUNK_BYTES
                    && PARALLEL_HASH
                        .get_or_init(|| {
                            match std::env::var("TAPE_RS_WHOLE_READ_PARALLEL_SHA256").as_deref() {
                                Ok("0") => Some(false),
                                Ok("1") => Some(true),
                                _ => None,
                            }
                        })
                        .unwrap_or(len >= 16 * RANGE_CHUNK_BYTES)
            }),
        }
    }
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
    record_window: usize,
    pending: mpsc::Sender<UnverifiedChunk>,
    recycle: mpsc::Sender<TransferBuffer>,
    available: mpsc::Receiver<TransferBuffer>,
    timing: Option<&'a Arc<StreamReadTiming>>,
}

impl<'a> RangeWriter<'a> {
    #[cfg(test)]
    pub(crate) fn stream(
        request: RangeRequest,
        checksums: RangeChecksums,
        expanded_end: u64,
        output: &'a RangeOutput,
        read: impl FnOnce(&mut Self) -> TapeResult<()>,
    ) -> TapeResult<Bytes> {
        Self::stream_with_digest(
            request,
            checksums,
            expanded_end,
            output,
            None,
            StreamReadOptions::new(None, None, None),
            read,
        )
    }

    pub(super) fn stream_with_digest(
        request: RangeRequest,
        checksums: RangeChecksums,
        expanded_end: u64,
        output: &'a RangeOutput,
        whole: Option<[u8; 32]>,
        StreamReadOptions {
            prepared,
            timing,
            batch_bytes,
            parallel_hash,
            verified_body,
        }: StreamReadOptions<'a>,
        read: impl FnOnce(&mut Self) -> TapeResult<()>,
    ) -> TapeResult<Bytes> {
        let length = expanded_end.saturating_sub(checksums.first_offset);
        let buffers = stream_buffers(length, whole.is_some(), batch_bytes);
        let (recycle, available) = mpsc::channel(buffers);
        let pool = match prepared {
            Some(pool)
                if pool.len() == buffers
                    && pool.iter().all(|buf| buf.as_slice().len() == batch_bytes) =>
            {
                pool
            }
            _ => allocate_buffers(buffers, batch_bytes)?,
        };
        for buffer in pool {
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
            // A confirmed short fixed READ can use variable records in
            // the same buffer and verify the assembled batch as a unit.
            record_window: if buffers == 1 {
                batch_bytes
            } else {
                RANGE_CHUNK_BYTES as usize
            },
            pending,
            recycle,
            available,
            timing,
        };
        let timing = timing.map(Arc::as_ref);
        if buffers == 1 && length > RANGE_CHUNK_BYTES {
            log::debug!("单批整读正文缓冲数量={buffers} 单缓冲字节={batch_bytes}");
        }
        // Keep the verifier concurrent with tape-mode restoration and
        // positioning when one transfer contains several checksum blocks.
        if length <= RANGE_CHUNK_BYTES {
            read(&mut writer)?;
            output.check_live()?;
            let chunk = chunks.try_recv().map_err(|_| missing_chunk())?;
            if !chunk.last {
                return Err(missing_chunk().into());
            }
            chunk.verify_chunks(timing)?;
            let mut sha = whole.map(|_| Sha256::new());
            let body = chunk.finish(sha.as_mut(), timing);
            verify_whole(sha.zip(whole))?;
            return Ok(body);
        }
        // Each buffer is owned by exactly one stage.
        // Join before publishing the terminal frame, including on a read failure.
        std::thread::scope(|scope| {
            let verify = std::thread::Builder::new()
                .name("ltfsd-range-verify".into())
                .spawn_scoped(scope, move || {
                    let next_verified = || {
                        let chunk = chunks.blocking_recv().ok_or_else(missing_chunk)?;
                        output.check_live()?;
                        chunk.verify_chunks(timing)?;
                        Ok(chunk)
                    };
                    if !parallel_hash {
                        return finish_stream(next_verified, output, whole, timing, verified_body);
                    }
                    std::thread::scope(|scope| {
                        let (sender, verified) = std::sync::mpsc::sync_channel(buffers);
                        let chunk_worker = std::thread::Builder::new()
                            .name("ltfsd-chunk-verify".into())
                            .spawn_scoped(scope, move || {
                                let mut next_verified = next_verified;
                                loop {
                                    let next = next_verified();
                                    let last = next.as_ref().map_or(true, |chunk| chunk.last);
                                    if sender.send(next).is_err() || last {
                                        break;
                                    }
                                }
                            })?;
                        let result = finish_stream(
                            || verified.recv().map_err(|_| missing_chunk())?,
                            output,
                            whole,
                            timing,
                            verified_body,
                        );
                        drop(verified);
                        chunk_worker
                            .join()
                            .map_err(|_| io::Error::other("分块摘要校验线程退出"))?;
                        result
                    })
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
            let left = self.expanded_end - self.offset;
            let buffer = self.buffer()?;
            let chunks = (left / RANGE_CHUNK_BYTES).min(buffer.len() as u64 / RANGE_CHUNK_BYTES);
            // Finish an uneven extent with supported smaller CDBs.
            let chunks = 1_u64 << chunks.ilog2();
            let count = (chunks * RANGE_CHUNK_BYTES) as usize;
            if !read(&mut buffer[..count])? {
                // A confirmed ILI consumed tape records but did not contribute a
                // checksum block. The caller must restore mode and re-position.
                return Ok(Some(self.offset));
            }
            self.check_live()?;
            self.publish(count)?;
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
            if transferred == 0 {
                return Err(TapeError::ReadIntegrity("已发布范围的正文提前结束"));
            }
            if transferred > target.len() {
                return Err(TapeError::InvalidResponse {
                    expected: target.len(),
                    actual: transferred,
                });
            }
            Ok(remaining.min(transferred as u64) as usize)
        };
        while self.offset < self.expanded_end {
            self.check_live()?;
            let remaining = self.expanded_end - self.offset - self.filled as u64;
            if self.filled + record_size <= self.record_window {
                let filled = self.filled;
                let buffer = self.buffer()?;
                let used = next_record(&mut buffer[filled..][..record_size], remaining)?;
                self.check_live()?;
                self.consume(used)?;
            } else {
                // 非末尾短记录会使下条记录跨过校验块边界。仍按原逻辑裁剪并校验。
                if scratch.is_none() {
                    scratch = Some(TransferBuffer::try_new(record_size).map_err(io::Error::other)?);
                }
                let target = scratch
                    .as_mut()
                    .expect("allocated record scratch")
                    .as_mut_slice();
                let used = next_record(target, remaining)?;
                self.write_all(&target[..used])?;
            }
        }
        Ok(())
    }

    fn next_buffer(&mut self) -> io::Result<()> {
        self.check_live()?;
        match self.available.try_recv() {
            Ok(buffer) => {
                self.buffer = Some(buffer);
                return Ok(());
            }
            Err(mpsc::error::TryRecvError::Disconnected) => return Err(disconnected()),
            Err(mpsc::error::TryRecvError::Empty) => {}
        }
        let start = self.timing.map(|timing| {
            timing.buffer_empty.fetch_add(1, Relaxed);
            Instant::now()
        });
        let mut expired = self.output.expired.clone();
        // This wait runs on the dedicated drive thread inside a synchronous
        // read. It cannot return to the Tokio scheduler to refill its budget.
        self.buffer = futures_executor::block_on(unconstrained(async {
            tokio::select! {
                biased;
                _ = self.pending.closed() => None,
                _ = self.output.sender.closed() => None,
                _ = expired.wait_for(|expired| *expired) => None,
                buffer = self.available.recv() => buffer,
            }
        }));
        if let Some((timing, start)) = self.timing.zip(start) {
            observe(&timing.buffer_wait_us, start);
        }
        self.buffer.as_ref().map(|_| ()).ok_or_else(disconnected)
    }

    fn check_live(&self) -> io::Result<()> {
        if self.pending.is_closed() {
            return Err(disconnected());
        }
        self.output.check_live()
    }

    fn chunk_length(&self) -> usize {
        (self.expanded_end - self.offset).min(self.record_window as u64) as usize
    }

    fn consume(&mut self, count: usize) -> io::Result<()> {
        self.filled += count;
        let want = self.chunk_length();
        if self.filled < want {
            return Ok(());
        }
        self.publish(want)
    }

    fn publish(&mut self, count: usize) -> io::Result<()> {
        let chunks = count.div_ceil(RANGE_CHUNK_BYTES as usize);
        let expected = self
            .checksums
            .digests
            .get(self.index..self.index + chunks)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "范围正文摘要缺失"))?;
        let mut sha256 = [[0; 32]; MAX_BATCH_CHUNKS];
        sha256[..chunks].copy_from_slice(expected);
        self.index += chunks;
        let next = self.offset + count as u64;
        let body = BodyBuffer {
            bytes: self.buffer.take(),
            start: (self.request.start.max(self.offset) - self.offset) as usize,
            end: (self.request.end.min(next) - self.offset) as usize,
            recycle: self.recycle.clone(),
            timing: self
                .timing
                .map(|timing| (Arc::clone(timing), Instant::now())),
        };
        self.offset = next;
        self.filled = 0;
        self.pending
            .try_send(UnverifiedChunk {
                body,
                len: count,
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

    #[test]
    fn whole_read_batch_size_tracks_object_length_and_explicit_configuration() {
        let m = 1 << 20;
        assert_eq!(batch_bytes_for_length(true, 1 << 20, None), 2 * m);
        assert_eq!(batch_bytes_for_length(true, 8 << 20, None), 2 * m);
        assert_eq!(batch_bytes_for_length(true, 16 << 20, None), 4 * m);
        assert_eq!(batch_bytes_for_length(true, 2 << 30, None), 8 * m);
        assert_eq!(batch_bytes_for_length(false, 2 << 30, None), 2 * m);
        assert_eq!(batch_bytes_for_length(true, 2 << 30, Some(2 * m)), 2 * m);
    }

    #[tokio::test]
    async fn leading_body_signal_requires_the_whole_digest() {
        let length = 2 * RANGE_CHUNK_BYTES;
        let data = vec![23; length as usize];
        let request = RangeRequest {
            file: Uuid::new_v4(),
            version: 1,
            start: 0,
            end: length,
        };
        for valid in [false, true] {
            let expected = RangeChecksums {
                first_offset: 0,
                digests: data
                    .chunks_exact(RANGE_CHUNK_BYTES as usize)
                    .map(|part| Sha256::digest(part).into())
                    .collect(),
            };
            let signal = AtomicBool::new(false);
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            let (output, mut receiver) = pipe(Arc::new(permit), Duration::from_secs(5));
            let mut options = StreamReadOptions::new(Some(length), None, None);
            options.verified_body = Some(&signal);
            let result = RangeWriter::stream_with_digest(
                request,
                expected,
                length,
                &output,
                Some(if valid {
                    Sha256::digest(&data).into()
                } else {
                    [0; 32]
                }),
                options,
                |writer| Ok(writer.write_all(&data)?),
            );
            assert!(matches!(receiver.try_recv(), Ok(RangeFrame::Data(_))));
            assert!(receiver.try_recv().is_err());
            assert_eq!(signal.load(std::sync::atomic::Ordering::Acquire), valid);
            assert_eq!(result.is_ok(), valid);
        }
    }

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
    fn drive_can_recycle_more_than_128_buffers_without_returning_to_tokio() {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::spawn(async {
                    let permit = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
                    let (output, _receiver) = pipe(permit, Duration::from_secs(30));
                    let (recycle, available) = mpsc::channel(1);
                    let (pending, _chunks) = mpsc::channel(1);
                    recycle.try_send(TransferBuffer::new(4096)).unwrap();
                    let mut writer = RangeWriter {
                        request: RangeRequest {
                            file: Uuid::nil(),
                            version: 1,
                            start: 0,
                            end: 0,
                        },
                        output: &output,
                        checksums: RangeChecksums {
                            first_offset: 0,
                            digests: Vec::new(),
                        },
                        expanded_end: 0,
                        index: 0,
                        offset: 0,
                        buffer: None,
                        filled: 0,
                        record_window: RANGE_CHUNK_BYTES as usize,
                        pending,
                        recycle,
                        available,
                        timing: None,
                    };
                    for _ in 0..130 {
                        writer.next_buffer().unwrap();
                        writer
                            .recycle
                            .try_send(writer.buffer.take().unwrap())
                            .unwrap();
                    }
                })
                .await
                .unwrap();
            });
            done.send(()).unwrap();
        });
        result
            .recv_timeout(Duration::from_secs(3))
            .expect("驱动器同步循环必须能继续取得缓冲");
    }

    #[tokio::test]
    async fn one_batch_whole_get_returns_one_verified_body_after_fixed_or_variable_read() {
        let chunk = RANGE_CHUNK_BYTES as usize;
        let input = [
            vec![11; chunk],
            vec![13; chunk],
            vec![17; chunk],
            vec![19; chunk],
        ]
        .concat();
        let request = RangeRequest {
            file: Uuid::new_v4(),
            version: 1,
            start: 0,
            end: input.len() as u64,
        };
        let checksum: [u8; 32] = Sha256::digest(&input).into();
        assert_eq!(stream_buffers(request.end, true, input.len()), 1);
        assert_eq!(stream_buffers(request.end + 1, true, input.len()), 4);
        assert_eq!(stream_buffers(request.end, false, chunk), 2);

        // Exercise fixed success, ILI fallback, a bad whole checksum and a bad
        // constituent chunk. Alternate preallocated and fresh buffers.
        for (fallback, bad_whole, bad_chunk, prepared) in [
            (false, false, false, false),
            (true, false, false, true),
            (false, true, false, true),
            (false, false, true, false),
        ] {
            let (output, mut receiver) = pipe(
                Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap()),
                Duration::from_secs(30),
            );
            let mut checksums = RangeChecksums {
                first_offset: 0,
                digests: input
                    .chunks(chunk)
                    .map(|data| Sha256::digest(data).into())
                    .collect(),
            };
            if bad_chunk {
                checksums.digests[1] = [0; 32];
            }
            let parallel_hash = prepared;
            let prepared = prepared.then(|| allocate_buffers(1, input.len()).unwrap());
            let mut anchor = 0;
            let result = RangeWriter::stream_with_digest(
                request,
                checksums,
                request.end,
                &output,
                Some(if bad_whole { [0; 32] } else { checksum }),
                StreamReadOptions {
                    prepared,
                    timing: None,
                    batch_bytes: input.len(),
                    parallel_hash,
                    verified_body: None,
                },
                |writer| {
                    assert_eq!(writer.available.len(), 1);
                    let retry = writer.read_batches(|buffer| {
                        assert_eq!(buffer.len(), input.len());
                        anchor = buffer.as_ptr() as usize;
                        if !fallback {
                            buffer.copy_from_slice(&input);
                        }
                        Ok(!fallback)
                    })?;
                    if fallback {
                        assert_eq!(retry, Some(0));
                        // A half-record first and last exercise the real
                        // short-record boundary and its bounded scratch.
                        let record = 512 << 10;
                        let mut at = 0;
                        writer.read_records(record, |buffer| {
                            let count = if at == 0 {
                                record / 2
                            } else {
                                record.min(input.len() - at)
                            };
                            buffer[..count].copy_from_slice(&input[at..at + count]);
                            at += count;
                            Ok(count)
                        })?;
                        assert_eq!(at, input.len());
                    }
                    Ok(())
                },
            );
            if bad_whole || bad_chunk {
                assert!(matches!(result, Err(TapeError::ReadIntegrity(_))));
                assert!(receiver.try_recv().is_err());
                continue;
            }
            let body = result.unwrap();
            assert_eq!(body.as_ptr() as usize, anchor);
            assert_eq!(body.as_ref(), input.as_slice());
            // The stream-owning caller publishes only under its read lease.
            assert!(receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn whole_read_verifies_each_checksum_and_uses_smaller_batches_at_the_tail() {
        let chunk_bytes = RANGE_CHUNK_BYTES as usize;
        let input = [
            vec![11; chunk_bytes],
            vec![17; chunk_bytes],
            vec![23; chunk_bytes],
            vec![31; chunk_bytes],
            vec![37; chunk_bytes],
            vec![41; chunk_bytes],
            vec![43; chunk_bytes],
            vec![29; 17],
        ]
        .concat();
        let request = RangeRequest {
            file: Uuid::new_v4(),
            version: 1,
            start: 0,
            end: input.len() as u64,
        };
        // The real range reader receives these digests from the catalog before streaming.
        let checksums = RangeChecksums {
            first_offset: 0,
            digests: input
                .chunks(chunk_bytes)
                .map(|chunk| Sha256::digest(chunk).into())
                .collect(),
        };
        let expected_digest = Sha256::digest(&input).into();
        let permit = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
        let (output, receiver) = pipe(permit.clone(), Duration::from_secs(5));
        let expected = input.clone();
        let producer = tokio::task::spawn_blocking(move || {
            let mut cursor = 0;
            let mut io_sizes = Vec::new();
            let mut first_address = 0;
            let result = RangeWriter::stream_with_digest(
                request,
                checksums,
                request.end,
                &output,
                Some(expected_digest),
                StreamReadOptions {
                    prepared: None,
                    timing: None,
                    batch_bytes: 4 * chunk_bytes,
                    parallel_hash: true,
                    verified_body: None,
                },
                |writer| {
                    writer.read_batches(|buffer| {
                        if cursor == 0 {
                            first_address = buffer.as_ptr() as usize;
                        }
                        io_sizes.push(buffer.len());
                        buffer.copy_from_slice(&input[cursor..cursor + buffer.len()]);
                        cursor += buffer.len();
                        Ok(true)
                    })?;
                    writer.read_records(512 << 10, |buffer| {
                        buffer[..17].copy_from_slice(&input[cursor..]);
                        Ok(17)
                    })
                },
            )
            .unwrap();
            assert_eq!(io_sizes, [4 * chunk_bytes, 2 * chunk_bytes, chunk_bytes]);
            assert_eq!(result.as_ref(), &[29; 17]);
            output.complete(Ok(Some(result)));
            first_address
        });
        let mut body = RangeBody {
            first: None,
            receiver,
            remaining: request.end,
            _permit: permit,
        };
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first.as_ref(), &expected[..4 * chunk_bytes]);
        let tail = body.collect().await.unwrap().to_bytes();
        assert_eq!(first.as_ptr() as usize, producer.await.unwrap());
        assert_eq!(tail.as_ref(), &expected[4 * chunk_bytes..]);
    }

    #[tokio::test]
    async fn full_get_never_sends_the_last_frame_when_whole_digest_disagrees() {
        let request = RangeRequest {
            file: Uuid::new_v4(),
            version: 1,
            start: 0,
            end: 2 * RANGE_CHUNK_BYTES,
        };
        let permit = Arc::new(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap());
        let (out, receiver) = pipe(permit.clone(), Duration::from_secs(3));
        let producer = tokio::task::spawn_blocking(move || {
            let input = vec![29; RANGE_CHUNK_BYTES as usize];
            let chunks = RangeChecksums {
                first_offset: 0,
                digests: vec![Sha256::digest(&input).into(); 2],
            };
            let result = RangeWriter::stream_with_digest(
                request,
                chunks,
                request.end,
                &out,
                Some([0; 32]),
                StreamReadOptions {
                    parallel_hash: true,
                    ..StreamReadOptions::new(Some(request.end), None, None)
                },
                |writer| {
                    writer
                        .read_batches(|slot| {
                            slot.copy_from_slice(&input);
                            Ok(true)
                        })
                        .map(|_| ())
                },
            );
            assert!(matches!(
                result,
                Err(TapeError::ReadIntegrity("磁带整对象 SHA-256 不符"))
            ));
            out.complete(
                result
                    .map(Some)
                    .map_err(|error| ReadError::Failed(error.to_string())),
            );
        });
        let mut body = RangeBody {
            first: None,
            receiver,
            remaining: request.end,
            _permit: permit,
        };
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(first.len(), RANGE_CHUNK_BYTES as usize);
        assert!(body.frame().await.unwrap().is_err());
        producer.await.unwrap();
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
