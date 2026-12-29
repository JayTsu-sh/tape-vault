//! Bounded scheduling of ready managed uploads. Never cross a
//! control/read/prepare request or combine competing logical identities.
use super::*;
use crate::managed_catalog::ActiveFileRequest;
use crate::scsi::buffer::TransferBuffer;
use crate::tape::commands::BATCH_RECORD_BYTES as RECORD;
use std::os::fd::AsRawFd;
#[cfg(feature = "fdb")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const QUEUED_RECORDS: usize = 2;

// A direct intake holds two queued records, one reader/primed record,
// one producer record and, on fragmented input, up to one 8 MiB aligned
// transfer. Credits count receive windows, excluding the drive's existing
// transfer-buffer pool. Each concurrent Range lane adds one record.
const DIRECT_WINDOW_CREDITS: usize = QUEUED_RECORDS + 2 + (8 << 20) / RECORD;
const NODE_WINDOW_CREDITS: usize = 32 * DIRECT_WINDOW_CREDITS;

fn node_windows() -> &'static Arc<Semaphore> {
    static WINDOWS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    WINDOWS.get_or_init(|| Arc::new(Semaphore::new(NODE_WINDOW_CREDITS)))
}

#[derive(Clone)]
pub(in crate::daemon) struct UploadWindow {
    state: Arc<WindowState>,
}

struct WindowState {
    _credit: OwnedSemaphorePermit,
    #[cfg_attr(not(feature = "fdb"), allow(dead_code))]
    lanes: usize,
    cancelled: Arc<AtomicBool>,
    cancel_signal: tokio::sync::watch::Sender<bool>,
    stopped: Arc<tokio::sync::Notify>,
}

impl UploadWindow {
    pub(in crate::daemon) fn acquire(lanes: usize) -> std::io::Result<Self> {
        Self::acquire_from(node_windows(), lanes)
    }

    pub(in crate::daemon) fn acquire_from(
        windows: &Arc<Semaphore>,
        lanes: usize,
    ) -> std::io::Result<Self> {
        let count = DIRECT_WINDOW_CREDITS
            .checked_add(lanes)
            .and_then(|count| u32::try_from(count).ok())
            .ok_or_else(|| std::io::Error::other("直写接收窗口预算溢出"))?;
        let permit = windows.clone().try_acquire_many_owned(count).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::WouldBlock, "直写接收窗口预算已满")
        })?;
        Ok(Self {
            state: Arc::new(WindowState {
                _credit: permit,
                lanes,
                cancelled: Arc::new(AtomicBool::new(false)),
                cancel_signal: tokio::sync::watch::channel(false).0,
                stopped: Arc::new(tokio::sync::Notify::new()),
            }),
        })
    }

    pub(in crate::daemon) fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    fn signal_cancelled(&self) {
        self.state.cancelled.store(true, Ordering::Release);
        self.state.cancel_signal.send_replace(true);
    }

    pub(in crate::daemon) fn cancellation(&self) -> tokio::sync::watch::Receiver<bool> {
        self.state.cancel_signal.subscribe()
    }

    pub(in crate::daemon) fn cancel(&self) {
        self.signal_cancelled();
        self.state.stopped.notify_one();
    }
}

#[derive(Debug)]
pub enum WriteBody {
    File(std::fs::File),
    Stream(DirectBody),
}

impl From<std::fs::File> for WriteBody {
    fn from(file: std::fs::File) -> Self {
        Self::File(file)
    }
}

impl WriteBody {
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn ready_for(&self, size: u64) -> bool {
        match self {
            Self::File(_) => true,
            Self::Stream(body) => {
                let records = size.div_ceil(RECORD as u64).min(QUEUED_RECORDS as u64) as usize;
                let ready = body.ready.load(Ordering::Acquire);
                // A fragmented next record may fill the bounded channel
                // before its final piece. Full backpressure also shows supply.
                let full = body
                    .input
                    .upgrade()
                    .is_some_and(|sender| sender.capacity() == 0);
                body.require_live().is_ok()
                    && if records == 0 {
                        body.finished.load(Ordering::Acquire)
                    } else {
                        ready != 0 && (ready >= records || full)
                    }
            }
        }
    }

    #[cfg(feature = "fdb")]
    fn needs_more_range_input(&self, size: u64) -> bool {
        match self {
            Self::File(_) => false,
            Self::Stream(body) => {
                // A first frame in each Range lane says nothing about the
                // next contiguous bytes or its sustained delivery rate. With
                // a small file waiting for publication, accept a Range only
                // when the entire candidate is already in the direct window.
                // The final complete record is sent only after verified EOF.
                body._window
                    .as_ref()
                    .is_some_and(|window| window.state.lanes != 0)
                    && (body.ready.load(Ordering::Acquire) as u64) < size.div_ceil(RECORD as u64)
            }
        }
    }

    pub(in crate::daemon) fn file(&self) -> Option<&std::fs::File> {
        match self {
            Self::File(file) => Some(file),
            Self::Stream(_) => None,
        }
    }

    pub(in crate::daemon) fn prime_direct(&self) -> std::io::Result<()> {
        match self {
            Self::File(_) => Ok(()),
            Self::Stream(body) => body.prime(),
        }
    }

    pub(in crate::daemon) fn media_source(&self) -> crate::daemon::media_write::UploadSource {
        use crate::daemon::media_write::UploadSource;
        match self {
            Self::File(file) => {
                UploadSource::Spool(format!("/proc/self/fd/{}", file.as_raw_fd()).into())
            }
            Self::Stream(stream) => UploadSource::Direct(stream.clone()),
        }
    }

    #[cfg(test)]
    pub(in crate::daemon) fn stream() -> (Self, DirectSender) {
        Self::stream_inner(None)
    }

    pub(in crate::daemon) fn try_stream() -> std::io::Result<(Self, DirectSender)> {
        Ok(Self::stream_with_window(UploadWindow::acquire(0)?))
    }

    pub(in crate::daemon) fn stream_with_window(window: UploadWindow) -> (Self, DirectSender) {
        Self::stream_inner(Some(window))
    }

    fn stream_inner(window: Option<UploadWindow>) -> (Self, DirectSender) {
        let (sender, receiver) = tokio::sync::mpsc::channel(QUEUED_RECORDS);
        let cancelled = window
            .as_ref()
            .map(|window| window.state.cancelled.clone())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let stopped = window
            .as_ref()
            .map(|window| window.state.stopped.clone())
            .unwrap_or_else(|| Arc::new(tokio::sync::Notify::new()));
        #[cfg(feature = "fdb")]
        let ready = Arc::new(AtomicUsize::new(0));
        #[cfg(feature = "fdb")]
        let finished = Arc::new(AtomicBool::new(false));
        let reader = DirectReader {
            receiver,
            stopped: stopped.clone(),
            block: DirectRecord::default(),
            transfer: false,
            eof: false,
            cancelled: cancelled.clone(),
            _window: window.clone(),
        };
        (
            Self::Stream(DirectBody {
                reader: Arc::new(Mutex::new(Some(reader))),
                input: sender.downgrade(),
                stopped,
                cancelled: cancelled.clone(),
                _window: window.clone(),
                #[cfg(feature = "fdb")]
                ready: ready.clone(),
                #[cfg(feature = "fdb")]
                finished: finished.clone(),
            }),
            DirectSender {
                sender,
                cancelled,
                _window: window,
                #[cfg(feature = "fdb")]
                ready,
                #[cfg(feature = "fdb")]
                finished,
                verified: false,
            },
        )
    }
}

/// Retain the original HTTP pages until the drive fills an aligned buffer.
/// Bound the page references too: one-byte frames can pin whole allocations.
/// On first-record overflow we don't yet have a consumer. Start its final
/// transfer here so admission still requires a complete record.
#[derive(Default)]
pub(in crate::daemon) struct DirectRecord {
    frames: std::collections::VecDeque<bytes::Bytes>,
    len: usize,
    aligned: Option<TransferBuffer>,
    // A prefix may fill the private transfer, but cannot complete a read.
    continues: bool,
}

#[derive(Clone, Copy)]
pub(in crate::daemon) enum RecordDestination {
    Drive(u64),
    WholeRecords,
}

impl DirectRecord {
    pub(in crate::daemon) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(in crate::daemon) fn take_ready(
        &mut self,
        data: &mut bytes::Bytes,
        remaining: u64,
        destination: RecordDestination,
    ) -> std::io::Result<Option<Self>> {
        const MAX_FRAMES: usize = 128;
        // Even if the reader, both queue slots and the producer all
        // hold pieces of one record, it pins at most MAX_FRAMES slices.
        const PIECE_FRAMES: usize = MAX_FRAMES / (QUEUED_RECORDS + 2);
        let position = match destination {
            RecordDestination::Drive(length) => length - remaining - data.len() as u64,
            RecordDestination::WholeRecords => self.len as u64,
        };
        let offset = (position % RECORD as u64) as usize;
        let n = (RECORD - offset).min(data.len());
        if self.frames.len() == MAX_FRAMES {
            let bytes = match destination {
                // Forwarding and deferred uploads consume whole records.
                RecordDestination::WholeRecords => RECORD,
                RecordDestination::Drive(length) => {
                    crate::daemon::media_write::direct_transfer_bytes(length)
                }
            };
            let mut aligned = TransferBuffer::try_new(bytes)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
            let copied = self.read_into(aligned.as_mut_slice(), true);
            self.len = copied;
            self.aligned = Some(aligned);
        }
        let frame = data.split_to(n);
        if let Some(aligned) = &mut self.aligned {
            aligned.as_mut_slice()[self.len..self.len + n].copy_from_slice(&frame);
            #[cfg(all(test, feature = "hardware-fault-tests"))]
            crate::daemon::write_perf_fixture::copy(n, true);
        } else {
            self.frames.push_back(frame);
        }
        self.len += n;
        // Never release the record's last fragment before verified EOF.
        if remaining == 0 && data.is_empty() {
            return Ok(None);
        }
        if offset + n == RECORD {
            return Ok(Some(std::mem::take(self)));
        }
        if position >= RECORD as u64 && self.frames.len() == PIECE_FRAMES {
            self.continues = true;
            return Ok(Some(std::mem::take(self)));
        }
        Ok(None)
    }

    pub(in crate::daemon) fn into_frames(mut self) -> impl Iterator<Item = bytes::Bytes> {
        self.freeze();
        self.frames.into_iter()
    }

    fn freeze(&mut self) {
        if let Some(aligned) = self.aligned.take() {
            self.frames
                .push_back(bytes::Bytes::from_owner(aligned).slice(..self.len));
        }
    }

    fn read_into(&mut self, out: &mut [u8], _receive: bool) -> usize {
        use bytes::Buf;
        let mut n = 0;
        while n < out.len()
            && let Some(frame) = self.frames.front_mut()
        {
            let count = (out.len() - n).min(frame.len());
            frame.copy_to_slice(&mut out[n..n + count]);
            #[cfg(all(test, feature = "hardware-fault-tests"))]
            {
                crate::daemon::write_perf_fixture::copy(count, _receive);
                if !_receive {
                    crate::shared_copy_audit::observe(
                        crate::shared_copy_audit::Stage::Reader,
                        &out[n..n + count],
                    );
                }
            }
            n += count;
            if frame.is_empty() {
                self.frames.pop_front();
            }
        }
        self.len -= n;
        n
    }
}

pub(in crate::daemon) struct DirectSender {
    sender: tokio::sync::mpsc::Sender<Option<DirectRecord>>,
    cancelled: Arc<AtomicBool>,
    verified: bool,
    _window: Option<UploadWindow>,
    #[cfg(feature = "fdb")]
    ready: Arc<AtomicUsize>,
    #[cfg(feature = "fdb")]
    finished: Arc<AtomicBool>,
}

impl DirectSender {
    #[cfg(test)]
    pub(in crate::daemon) async fn send_record(&self, record: Vec<u8>) -> std::io::Result<()> {
        if record.len() != RECORD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "直接上传正文记录长度无效",
            ));
        }
        let mut block = DirectRecord::default();
        block.len = record.len();
        block.frames.push_back(record.into());
        self.send_chunk(block).await
    }

    pub(in crate::daemon) async fn send_chunk(&self, record: DirectRecord) -> std::io::Result<()> {
        if record.is_empty() || record.len > RECORD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "无效的流式正文长度",
            ));
        }
        #[cfg(feature = "fdb")]
        let complete = !record.continues;
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        let send_start = Instant::now();
        self.sender.send(Some(record)).await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "直接上传消费者已停止")
        })?;
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        crate::daemon::write_perf_fixture::channel_time(send_start.elapsed(), true);
        #[cfg(feature = "fdb")]
        if complete {
            self.ready.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    pub(in crate::daemon) async fn finish(mut self) -> std::io::Result<()> {
        self.sender.send(None).await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "直接上传消费者已停止")
        })?;
        self.verified = true;
        #[cfg(feature = "fdb")]
        self.finished.store(true, Ordering::Release);
        Ok(())
    }
}

impl Drop for DirectSender {
    fn drop(&mut self) {
        if !self.verified {
            if let Some(window) = &self._window {
                window.signal_cancelled();
            } else {
                self.cancelled.store(true, Ordering::Release);
            }
        }
    }
}

#[derive(Clone)]
pub struct DirectBody {
    input: tokio::sync::mpsc::WeakSender<Option<DirectRecord>>,
    stopped: Arc<tokio::sync::Notify>,
    reader: Arc<Mutex<Option<DirectReader>>>,
    _window: Option<UploadWindow>,
    #[cfg(feature = "fdb")]
    ready: Arc<AtomicUsize>,
    #[cfg(feature = "fdb")]
    finished: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl std::fmt::Debug for DirectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectBody")
    }
}

impl DirectBody {
    #[cfg(feature = "fdb")]
    fn shared_ready(&self, size: u64) -> bool {
        if size == 0
            || size >= RECORD as u64
            || !self.finished.load(Ordering::Acquire)
            || self.ready.load(Ordering::Acquire) != 1
            || self
                ._window
                .as_ref()
                .is_none_or(|window| window.state.lanes != 0)
            || self.require_live().is_err()
        {
            return false;
        }
        // Finished means the producer has already enqueued verified EOF.
        // Inspect the first record without consuming any body frames or
        // waiting. Leaving it primed is also valid for the ordinary reader.
        let mut slot = self.reader.lock().unwrap_or_else(|err| err.into_inner());
        let Some(reader) = slot.as_mut() else {
            return false;
        };
        if reader.block.is_empty() && !reader.eof {
            match reader.receiver.try_recv() {
                Ok(Some(record)) => reader.block = record,
                Ok(None) => reader.eof = true,
                Err(_) => return false,
            }
        }
        !reader.eof
            && reader.block.len as u64 == size
            && !reader.block.continues
            && self.require_live().is_ok()
    }

    // Never hold a strong sender while waiting for input: a disconnect
    // must still wake the reader. This observation grants no I/O authority.
    pub(in crate::daemon) fn has_queued_input(&self) -> bool {
        self.input
            .upgrade()
            .is_some_and(|sender| sender.capacity() < sender.max_capacity())
    }

    // A failed WRITE can finish before the next HTTP frame arrives. Wake
    // the sole reader even when the sender is still waiting on the network.
    pub(in crate::daemon) fn stop_reading(&self) {
        if let Some(window) = &self._window {
            window.cancel();
        } else {
            self.cancelled.store(true, Ordering::Release);
            self.stopped.notify_one();
        }
    }

    pub(in crate::daemon) fn require_live(&self) -> std::io::Result<()> {
        require_live(&self.cancelled)
    }

    /// Prime one complete physical record (including a verified short final
    /// record), or the explicit verified EOF for an empty upload.
    pub(in crate::daemon) fn prime(&self) -> std::io::Result<()> {
        self.require_live()?;
        let mut slot = self.reader.lock().unwrap_or_else(|err| err.into_inner());
        let reader = slot
            .as_mut()
            .ok_or_else(|| std::io::Error::other("直接上传正文只能消费一次"))?;
        if reader.block.is_empty() && !reader.eof {
            match futures_executor::block_on(tokio::task::unconstrained(reader.receiver.recv())) {
                Some(Some(record)) if !record.is_empty() && !record.continues => {
                    reader.block = record
                }
                Some(None) => reader.eof = true,
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "直接上传首记录未完整接收",
                    ));
                }
            }
        }
        self.require_live()
    }

    fn take_reader(&self) -> std::io::Result<DirectReader> {
        self.prime()?;
        self.reader
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
            .ok_or_else(|| std::io::Error::other("直接上传正文只能消费一次"))
    }

    pub(in crate::daemon) fn open_transfer(
        &self,
    ) -> std::io::Result<(Box<dyn std::io::Read + Send>, Option<TransferBuffer>)> {
        let mut reader = self.take_reader()?;
        reader.transfer = true;
        let first = reader.block.aligned.take();
        if first.is_some() {
            reader.block.len = 0;
        }
        Ok((Box::new(reader), first))
    }

    /// The first fragmented record may already own its final aligned batch.
    /// Only detach it when the consumer expects that exact allocation and
    /// the complete record (or verified final short record) is present.
    pub(in crate::daemon) fn open_deferred_transfer(
        &self,
        size: u64,
        batch: usize,
        fixed: bool,
    ) -> std::io::Result<(Box<dyn std::io::Read + Send>, Option<TransferBuffer>)> {
        let mut reader = self.take_reader()?;
        let record = size.min(RECORD as u64) as usize;
        let first = if record != 0
            && reader.block.len == record
            && reader
                .block
                .aligned
                .as_ref()
                .is_some_and(|buffer| buffer.as_slice().len() == batch)
        {
            reader.block.len = 0;
            reader.block.aligned.take()
        } else {
            reader.block.freeze();
            None
        };
        // Only a known complete-record destination can consume the bounded
        // continuation pieces without assembling a separate private record.
        reader.transfer = fixed || first.is_some();
        Ok((Box::new(reader), first))
    }

    pub(in crate::daemon) fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        let mut reader = self.take_reader()?;
        reader.block.freeze();
        Ok(Box::new(reader))
    }
}

struct DirectReader {
    stopped: Arc<tokio::sync::Notify>,
    receiver: tokio::sync::mpsc::Receiver<Option<DirectRecord>>,
    block: DirectRecord,
    transfer: bool,
    eof: bool,
    cancelled: Arc<AtomicBool>,
    _window: Option<UploadWindow>,
}

fn require_live(cancelled: &AtomicBool) -> std::io::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "直接上传已取消",
        ));
    }
    Ok(())
}

impl DirectReader {
    fn receive(&mut self) -> std::io::Result<()> {
        // The drive actor runs synchronous tape I/O within a Tokio runtime.
        // A cooperative yield would need that runtime to poll the actor again.
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        let receive_start = Instant::now();
        let next = futures_executor::block_on(tokio::task::unconstrained(async {
            tokio::select! {
                biased;
                _ = self.stopped.notified() => None,
                data = self.receiver.recv() => data,
            }
        }));
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        crate::daemon::write_perf_fixture::channel_time(receive_start.elapsed(), false);
        match next {
            Some(Some(mut block)) => {
                block.freeze();
                self.block = block;
            }
            Some(None) if !self.block.continues => self.eof = true,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "直接上传未收到已核验 EOF",
                ));
            }
        }
        Ok(())
    }

    // The caller owns the transfer exclusively. No part of a fragmented
    // record is returned until its final, verified piece has arrived.
    fn fill_record(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0;
        loop {
            n += self.block.read_into(&mut out[n..], false);
            if !self.block.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "直传记录超过写缓冲",
                ));
            }
            if !self.block.continues {
                return Ok(n);
            }
            self.receive()?;
            require_live(&self.cancelled)?;
        }
    }
}

impl std::io::Read for DirectReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.eof || buffer.is_empty() {
            return Ok(0);
        }
        require_live(&self.cancelled)?;
        if self.block.is_empty() {
            self.receive()?;
            require_live(&self.cancelled)?;
        }
        if self.block.continues {
            if self.transfer || buffer.len() >= RECORD {
                return self.fill_record(buffer);
            }
            // Legacy Read callers may offer sub-record destinations. Keep
            // their incomplete record private until all pieces are verified.
            let mut record = TransferBuffer::try_new(RECORD)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
            self.block.len = self.fill_record(record.as_mut_slice())?;
            self.block.aligned = Some(record);
            self.block.freeze();
        }
        Ok(self.block.read_into(buffer, false))
    }
}

/// The combined final transfer is charged to the same node budget before
/// any single-use member source is opened. It remains charged until the
/// final physical allocation has been dropped.
#[cfg(feature = "fdb")]
pub(in crate::daemon) struct SharedInputGrant {
    credit: OwnedSemaphorePermit,
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) struct BudgetedSharedRecords {
    pub(in crate::daemon) packed: crate::managed_catalog::shared_records::PackedSharedRecords,
    _grant: SharedInputGrant,
}

#[cfg(feature = "fdb")]
impl SharedInputGrant {
    fn acquire(bytes: u64) -> Option<Self> {
        Self::acquire_from(node_windows(), bytes)
    }

    fn acquire_from(windows: &Arc<Semaphore>, bytes: u64) -> Option<Self> {
        if bytes == 0 {
            return None;
        }
        let allocation = TransferBuffer::storage_bytes(usize::try_from(bytes).ok()?);
        let count = u32::try_from(allocation.div_ceil(RECORD)).ok()?;
        let credit = windows.clone().try_acquire_many_owned(count).ok()?;
        Some(Self { credit })
    }

    pub(in crate::daemon) fn pack<'a>(
        self,
        plan: crate::managed_catalog::shared_records::SharedRecordPlan,
        bodies: impl IntoIterator<Item = &'a WriteBody>,
    ) -> crate::error::Result<BudgetedSharedRecords> {
        use crate::error::TapeError;
        use crate::managed_catalog::shared_records::PackedSharedRecords;
        let budget = self.credit.num_permits() * RECORD;
        let bodies = bodies.into_iter().collect::<Vec<_>>();
        if plan.storage_bytes() > budget || plan.members().len() != bodies.len() {
            return Err(TapeError::ReadIntegrity("共享正文缓冲预算或原成员不符"));
        }
        let mut sources = Vec::with_capacity(bodies.len());
        for (member, body) in plan.members().iter().zip(bodies) {
            let WriteBody::Stream(body) = body else {
                return Err(TapeError::ReadIntegrity("共享正文必须来自直接上传"));
            };
            if !body.shared_ready(member.intent().expected_size) {
                return Err(TapeError::ReadIntegrity("共享正文原接收窗口已改变"));
            }
            sources.push(body);
        }
        // No allocation of another private record: eligibility guarantees one
        // complete verified short record. A fragmented input may already own
        // a bounded aligned buffer; open() exposes only its original bytes.
        // PackedSharedRecords::fill transfers them to the charged final slices.
        let readers = sources
            .into_iter()
            .map(DirectBody::open)
            .collect::<std::io::Result<Vec<_>>>()?;
        let packed = PackedSharedRecords::fill(plan, readers, budget)?;
        Ok(BudgetedSharedRecords {
            packed,
            _grant: self,
        })
    }
}

/// Admission and ordering evidence recorded by the request producer.
#[derive(Clone, Copy, Debug)]
pub struct WriteArrival {
    pub independent: bool,
    /// The original request has a verified, plan-free parent identity.
    /// Unproven descriptors can participate in FIFO admission but may not yield.
    pub parent_plan_free: bool,
    pub at: Instant,
}

pub(in crate::daemon) struct QueuedWrite {
    pub queue: WriteArrival,
    pub request: ActiveFileRequest,
    pub body: WriteBody,
    pub reply: Sender<std::result::Result<u64, ReadError>>,
}

fn compatible(batch: &[QueuedWrite], next: &ActiveFileRequest) -> bool {
    compatible_requests(
        &batch.iter().map(|saved| &saved.request).collect::<Vec<_>>(),
        next,
    )
}

fn compatible_requests(batch: &[&ActiveFileRequest], next: &ActiveFileRequest) -> bool {
    let first = batch[0];
    first.pool_id.is_some()
        && next.pool_id == first.pool_id
        && next.namespace == first.namespace
        && next.library_serial == first.library_serial
        && batch.iter().all(|saved| {
            // The actor is already bound to one loaded volume. An unspecified
            // target is compatible with a fixed target only after the actor
            // verifies that explicit constraint against its actual barcode.
            (saved.barcode.is_none() || next.barcode.is_none() || saved.barcode == next.barcode)
                && (saved.parent != next.parent || saved.name != next.name)
                && (saved.parent_path != next.parent_path || saved.name != next.name)
                && saved.file_id != next.file_id
                && (saved.request_epoch != next.request_epoch
                    || saved.operation_id != next.operation_id)
        })
}

/// Metadata-only prefix of the actual drive actor queue. It may contain the
/// first barrier, but no candidate after that barrier is examined.
#[cfg(feature = "fdb")]
#[derive(Default)]
pub(in crate::daemon) struct AdaptiveQueue {
    prefix: std::collections::VecDeque<ExecRequest>,
    yielded: std::collections::HashSet<uuid::Uuid>,
    samples: [std::collections::VecDeque<(f64, Duration)>; 2],
}

#[cfg(feature = "fdb")]
const LOOKAHEAD: usize = 16;
#[cfg(feature = "fdb")]
pub(in crate::daemon) const SMALL: u64 = 1 << 20;
#[cfg(feature = "fdb")]
const TARGET: Duration = Duration::from_secs(5);

#[cfg(feature = "fdb")]
fn independent(request: &ActiveFileRequest, queue: WriteArrival) -> bool {
    queue.independent && request.expected_version.is_none() && request.parent_path == b"/"
}

#[cfg(feature = "fdb")]
fn queued_request(message: ExecRequest) -> Option<QueuedWrite> {
    if let ExecRequest::WriteLoadedDrive {
        intent,
        body,
        queue,
        reply,
        ..
    } = message
    {
        Some(QueuedWrite {
            request: *intent,
            body,
            queue,
            reply,
        })
    } else {
        None
    }
}

#[cfg(feature = "fdb")]
fn as_candidate(
    message: &ExecRequest,
    drive: (u64, u64),
) -> Option<(&ActiveFileRequest, &WriteBody, WriteArrival)> {
    match message {
        ExecRequest::WriteLoadedDrive {
            round,
            epoch,
            intent,
            body,
            queue,
            ..
        } if (*round, *epoch) == drive && independent(intent, *queue) => {
            Some((intent, body, *queue))
        }
        _ => None,
    }
}

#[cfg(feature = "fdb")]
impl AdaptiveQueue {
    pub(in crate::daemon) fn pop_front(&mut self) -> Option<ExecRequest> {
        self.prefix.pop_front()
    }

    pub(in crate::daemon) fn is_empty(&self) -> bool {
        self.prefix.is_empty()
    }

    fn fill(&mut self, receiver: &Receiver<ExecRequest>, drive: (u64, u64)) {
        while self.prefix.len() < LOOKAHEAD
            && self
                .prefix
                .back()
                .is_none_or(|message| as_candidate(message, drive).is_some())
        {
            let Ok(message) = receiver.try_recv() else {
                break;
            };
            self.prefix.push_back(message);
        }
    }

    fn cost(&self, bytes: u64, small_only: bool) -> Duration {
        // Group body time includes reservation work and command gaps.
        let samples = &self.samples[usize::from(small_only)];
        let initial = 100.0 * (1 << 20) as f64;
        let observed = samples
            .iter()
            .map(|(rate, _)| *rate)
            .reduce(f64::min)
            .unwrap_or(initial);
        let rate = if samples.len() < 3 {
            observed.min(initial)
        } else {
            observed
        };
        Duration::try_from_secs_f64(bytes as f64 / rate.max(1.0)).unwrap_or(Duration::MAX)
    }

    fn tail(&self, small_only: bool) -> Duration {
        let mut tails = self.samples[usize::from(small_only)]
            .iter()
            .map(|(_, tail)| *tail)
            .collect::<Vec<_>>();
        tails.sort_unstable();
        let p95 = tails
            .len()
            .saturating_mul(95)
            .div_ceil(100)
            .saturating_sub(1);
        let initial = Duration::from_secs(3);
        let observed = tails.get(p95).copied().unwrap_or(initial);
        let tail = if tails.len() < 3 {
            observed.max(initial)
        } else {
            observed
        };
        tail.saturating_add(Duration::from_millis(500))
    }

    fn observe(&mut self, bytes: u64, small_only: bool, body: Duration, tail: Duration) {
        if bytes != 0 && !body.is_zero() {
            let samples = &mut self.samples[usize::from(small_only)];
            if samples.len() == 20 {
                samples.pop_front();
            }
            samples.push_back((bytes as f64 / body.as_secs_f64(), tail));
        }
    }

    fn fits(&self, arrival: Instant, bytes: u64, small_only: bool) -> bool {
        arrival
            .elapsed()
            .saturating_add(self.cost(bytes, small_only))
            .saturating_add(self.tail(small_only))
            <= TARGET
    }

    // Fixed paging cannot include the small file. Budget both the fixed
    // group and the following small group's own barrier and publication.
    fn fits_before_small(&self, arrival: Instant, fixed_bytes: u64) -> bool {
        arrival
            .elapsed()
            .saturating_add(self.cost(fixed_bytes, false))
            .saturating_add(self.tail(false))
            .saturating_add(self.cost(SMALL, true))
            .saturating_add(self.tail(true))
            <= TARGET
    }

    pub(in crate::daemon) fn select_initial(
        &mut self,
        first: QueuedWrite,
        receiver: &Receiver<ExecRequest>,
        drive: (u64, u64),
        eligible: impl Fn(&ActiveFileRequest) -> bool,
    ) -> QueuedWrite {
        let protected = self.yielded.remove(&first.request.operation_id);
        self.yielded.retain(|id| {
            self.prefix.iter().any(|message| {
                as_candidate(message, drive)
                    .is_some_and(|(request, _, _)| request.operation_id == *id)
            })
        });
        if protected {
            return first;
        }
        if !first.queue.parent_plan_free
            || !independent(&first.request, first.queue)
            || (first.body.ready_for(first.request.expected_size)
                && !first
                    .body
                    .needs_more_range_input(first.request.expected_size)
                && first.request.expected_size <= SMALL)
            || !eligible(&first.request)
        {
            return first;
        }
        self.fill(receiver, drive);
        let mut seen = vec![&first.request];
        let mut choice = None;
        let mut preceding_bytes = first.request.expected_size;
        let mut preceding_may_stall = !first.body.ready_for(preceding_bytes)
            || first.body.needs_more_range_input(preceding_bytes);
        let mut small_only = preceding_bytes <= SMALL;
        for (position, message) in self.prefix.iter().enumerate() {
            let Some((request, body, arrival)) = as_candidate(message, drive) else {
                break;
            };
            if !arrival.parent_plan_free
                || !eligible(request)
                || !compatible_requests(&seen, request)
            {
                break;
            }
            seen.push(request);
            small_only &= request.expected_size <= SMALL;
            if request.expected_size <= SMALL
                && body.ready_for(request.expected_size)
                && !body.needs_more_range_input(request.expected_size)
                && (preceding_may_stall
                    || !self.fits(
                        arrival.at,
                        preceding_bytes.saturating_add(request.expected_size),
                        small_only,
                    ))
            {
                choice = Some(position);
                break;
            }
            preceding_bytes = preceding_bytes.saturating_add(request.expected_size);
            preceding_may_stall |= !body.ready_for(request.expected_size)
                || body.needs_more_range_input(request.expected_size);
        }
        let Some(position) = choice else { return first };
        self.yielded.insert(first.request.operation_id);
        self.yielded
            .extend(self.prefix.iter().take(position).filter_map(|message| {
                as_candidate(message, drive).map(|(request, _, _)| request.operation_id)
            }));
        let next = self
            .prefix
            .remove(position)
            .and_then(queued_request)
            .expect("selected write");
        let (round, epoch) = drive;
        self.prefix.push_front(ExecRequest::WriteLoadedDrive {
            round,
            epoch,
            intent: Box::new(first.request),
            body: first.body,
            queue: first.queue,
            reply: first.reply,
        });
        log::info!(
            "写入调度 待写文件让行 protected_files={}",
            self.yielded.len()
        );
        next
    }
}

pub(in crate::daemon) struct RollingWriteQueue<'a> {
    receiver: &'a Receiver<ExecRequest>,
    policy: super::super::file_service::BatchPolicy,
    drive: (u64, u64),
    #[cfg(feature = "fdb")]
    state: &'a mut AdaptiveQueue,
    #[cfg(feature = "fdb")]
    observation: Option<(u64, bool, Duration, Instant)>,
    #[cfg(not(feature = "fdb"))]
    _deferred: &'a mut Option<ExecRequest>,
}

impl<'a> RollingWriteQueue<'a> {
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn new(
        receiver: &'a Receiver<ExecRequest>,
        state: &'a mut AdaptiveQueue,
        policy: super::super::file_service::BatchPolicy,
        drive: (u64, u64),
    ) -> Self {
        Self {
            receiver,
            state,
            observation: None,
            policy,
            drive,
        }
    }

    #[cfg(not(feature = "fdb"))]
    pub(in crate::daemon) fn new(
        receiver: &'a Receiver<ExecRequest>,
        deferred: &'a mut Option<ExecRequest>,
        policy: super::super::file_service::BatchPolicy,
        drive: (u64, u64),
    ) -> Self {
        Self {
            receiver,
            _deferred: deferred,
            policy,
            drive,
        }
    }

    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn body_completed(
        &mut self,
        bytes: u64,
        small_only: bool,
        started: Instant,
        last_write: Instant,
    ) {
        self.observation = Some((
            bytes,
            small_only,
            last_write.saturating_duration_since(started),
            last_write,
        ));
    }

    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn replies_sent(&mut self) {
        if let Some((bytes, small_only, body, last_write)) = self.observation.take() {
            self.state
                .observe(bytes, small_only, body, last_write.elapsed());
        }
    }

    /// A dependency discovered before reservation remains at the original
    /// queue position. It will execute the ordered single-request path.
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn stop_at(&mut self, mut write: QueuedWrite) {
        write.queue.independent = false;
        let (round, epoch) = self.drive;
        self.state.prefix.push_front(ExecRequest::WriteLoadedDrive {
            round,
            epoch,
            intent: Box::new(write.request),
            body: write.body,
            queue: write.queue,
            reply: write.reply,
        });
    }

    /// Preview a bounded compatible typed prefix, without waiting for followers. The
    /// bounded receive prefix is left untouched until metadata/resource
    /// preflight passes. No body is primed or consumed here.
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn preview_ready_paged(
        &mut self,
        writes: &[QueuedWrite],
        slots: u64,
        eligible: impl Fn(&ActiveFileRequest) -> bool,
    ) -> Option<Vec<ActiveFileRequest>> {
        fn eligible_body(
            request: &ActiveFileRequest,
            body: &WriteBody,
            arrival: WriteArrival,
        ) -> bool {
            independent(request, arrival)
                && crate::daemon::media_write::paged_fixed_request_selected(request)
                && matches!(body, WriteBody::Stream(body) if body._window.is_some())
        }
        let [first] = writes else {
            return None;
        };
        let limit = crate::managed_catalog::DeferredManifestFormat::PagedRegistration
            .group_file_limit()
            .min(self.policy.max_files.max(1))
            .min(usize::try_from(slots).unwrap_or(usize::MAX));
        if limit == 0
            || !eligible_body(&first.request, &first.body, first.queue)
            || !eligible(&first.request)
            || first.request.expected_size > crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES
        {
            return None;
        }
        self.state.fill(self.receiver, self.drive);
        let mut seen = vec![&first.request];
        let mut total = first.request.expected_size;
        // Bound the arrival span, not the time spent qualifying the drive
        // or checking metadata. Both previews see the same original arrivals,
        // even when independent HTTP producers enqueue out of timestamp order.
        let mut oldest = first.queue.at;
        let mut newest = first.queue.at;
        // The fixed prefix contains no small files, but a FIFO-only small
        // request behind it cannot yield to the front in select_initial.
        let waiting_small = self
            .state
            .prefix
            .iter()
            .filter_map(|message| match message {
                ExecRequest::WriteLoadedDrive {
                    round,
                    epoch,
                    intent,
                    queue,
                    ..
                } if (*round, *epoch) == self.drive && intent.expected_size <= SMALL => {
                    Some(queue.at)
                }
                _ => None,
            })
            .min();
        // The leader already owns the next execution slot, so it can prime
        // a streaming source as usual. Do not wait for any follower.
        let followers = if self.state.yielded.is_empty() {
            limit - 1
        } else {
            0
        };
        for message in self.state.prefix.iter().take(followers) {
            let Some((request, body, arrival)) = as_candidate(message, self.drive) else {
                break;
            };
            if !eligible_body(request, body, arrival)
                || !eligible(request)
                || request.parent != first.request.parent
                || !compatible_requests(&seen, request)
            {
                log::debug!("分页封组 后继不相容 files={}", seen.len());
                break;
            }
            if !body.ready_for(request.expected_size)
                || body.needs_more_range_input(request.expected_size)
            {
                log::debug!("分页封组 后继供数不足 files={}", seen.len());
                break;
            }
            let Some(next_total) = total.checked_add(request.expected_size) else {
                break;
            };
            oldest = oldest.min(arrival.at);
            newest = newest.max(arrival.at);
            if newest.duration_since(oldest) >= self.policy.max_wait {
                log::debug!("分页封组 到达时间跨度已达上限 files={}", seen.len());
                break;
            }
            if next_total
                > self
                    .policy
                    .max_bytes
                    .min(crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES)
            {
                log::debug!("分页封组 正文字节上限 files={}", seen.len());
                break;
            }
            if waiting_small.is_some_and(|at| !self.state.fits_before_small(at, next_total)) {
                log::debug!("分页封组 排队小文件等待预算 files={}", seen.len());
                break;
            }
            total = next_total;
            seen.push(request);
        }
        Some(seen.into_iter().cloned().collect())
    }

    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn take_ready_paged(
        &mut self,
        writes: &mut Vec<QueuedWrite>,
        slots: u64,
        expected: &[ActiveFileRequest],
        eligible: impl Fn(&ActiveFileRequest) -> bool,
    ) -> bool {
        let Some(current) = self.preview_ready_paged(writes, slots, eligible) else {
            return false;
        };
        // Preflight can outlive a follower's eligibility or a small file's
        // slack. Keep only the prefix checked in both snapshots, in order.
        let count = current.len().min(expected.len());
        if count == 0 || current[..count] != expected[..count] {
            return false;
        }
        log::debug!(
            "分页选组 files={} preflight={} leader_wait_ms={} buffered={}",
            count,
            expected.len(),
            writes[0].queue.at.elapsed().as_millis(),
            self.state.prefix.len(),
        );
        for _ in 1..count {
            writes.push(
                self.state
                    .pop_front()
                    .and_then(queued_request)
                    .expect("paged ready prefix"),
            );
        }
        true
    }

    /// A ready prefix may be packed as one shared group. A qualified paged
    /// session can also start or append a lone verified short record.
    /// Never wait for input or cross a control request, protected arrival, or
    /// incompatible parent/target. The queue is unchanged if no physical
    /// record is saved or the final allocation cannot be charged.
    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn take_ready_shared(
        &mut self,
        writes: &mut Vec<QueuedWrite>,
        slots: u64,
        byte_limit: u64,
        allow_short_singleton: bool,
        eligible: impl Fn(&ActiveFileRequest) -> bool,
    ) -> Option<SharedInputGrant> {
        fn ready(request: &ActiveFileRequest, body: &WriteBody, arrival: WriteArrival) -> bool {
            independent(request, arrival)
                && arrival.parent_plan_free
                && matches!(
                    request.expected_digest,
                    crate::managed_catalog::ContentDigest::Sha256(_)
                )
                && matches!(body, WriteBody::Stream(body) if body.shared_ready(request.expected_size))
        }
        let [first] = writes.as_slice() else {
            return None;
        };
        let limit = self
            .policy
            .max_files
            .min(crate::managed_catalog::MAX_DEFERRED_GROUP_FILES)
            .min(usize::try_from(slots).unwrap_or(usize::MAX));
        if limit < if allow_short_singleton { 1 } else { 2 }
            || !self.state.yielded.is_empty()
            || !ready(&first.request, &first.body, first.queue)
            || !eligible(&first.request)
        {
            return None;
        }
        self.state.fill(self.receiver, self.drive);
        let mut seen = vec![&first.request];
        let mut total = first.request.expected_size;
        if total > byte_limit {
            return None;
        }
        let mut oldest = first.queue.at;
        for message in self.state.prefix.iter().take(limit - 1) {
            let Some((request, body, arrival)) = as_candidate(message, self.drive) else {
                break;
            };
            if !ready(request, body, arrival)
                || !eligible(request)
                || request.parent != first.request.parent
                || request.barcode != first.request.barcode
                || !compatible_requests(&seen, request)
            {
                break;
            }
            let bytes = total.checked_add(request.expected_size)?;
            let earliest = oldest.min(arrival.at);
            if bytes > self.policy.max_bytes.min(byte_limit)
                || !self.state.fits(earliest, bytes, true)
            {
                break;
            }
            seen.push(request);
            total = bytes;
            oldest = earliest;
        }
        let mut count = seen.len();
        if total.div_ceil(RECORD as u64) >= count as u64 {
            if !allow_short_singleton {
                return None;
            }
            count = 1;
            total = first.request.expected_size;
        }
        let grant = SharedInputGrant::acquire(total)?;
        for _ in 1..count {
            writes.push(
                self.state
                    .pop_front()
                    .and_then(queued_request)
                    .expect("shared ready prefix"),
            );
        }
        Some(grant)
    }

    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn take_ready(
        &mut self,
        group: &[QueuedWrite],
        eligible: impl Fn(&ActiveFileRequest) -> bool,
    ) -> Option<QueuedWrite> {
        self.take_ready_with_member_limit(
            group,
            crate::managed_catalog::MAX_DEFERRED_GROUP_FILES,
            eligible,
        )
    }

    #[cfg(feature = "fdb")]
    pub(in crate::daemon) fn take_ready_with_member_limit(
        &mut self,
        group: &[QueuedWrite],
        member_limit: usize,
        eligible: impl Fn(&ActiveFileRequest) -> bool,
    ) -> Option<QueuedWrite> {
        if !self.state.yielded.is_empty()
            || group
                .iter()
                .any(|write| !independent(&write.request, write.queue))
            || group.len() >= self.policy.max_files.clamp(1, member_limit)
        {
            log::debug!("写入封组 原顺序保护或成员上限 files={}", group.len());
            return None;
        }
        self.state.fill(self.receiver, self.drive);
        let Some((request, body, arrival)) = self
            .state
            .prefix
            .front()
            .and_then(|message| as_candidate(message, self.drive))
        else {
            log::debug!("写入封组 无就绪相容后继 files={}", group.len());
            return None;
        };
        let total = group.iter().try_fold(request.expected_size, |sum, write| {
            sum.checked_add(write.request.expected_size)
        })?;
        if !body.ready_for(request.expected_size)
            || (!group.is_empty() && !compatible(group, request))
            || !eligible(request)
            || total
                > self
                    .policy
                    .max_bytes
                    .min(crate::managed_catalog::MAX_DEFERRED_GROUP_BYTES)
        {
            log::debug!("写入封组 后继未就绪或超过准入预算 files={}", group.len());
            return None;
        }
        // Completed group members need only the cost of the next member.
        // Protect the earliest eligible small request in the bounded prefix.
        let small_only = request.expected_size <= SMALL
            && group
                .iter()
                .all(|write| write.request.expected_size <= SMALL);
        let mut earliest = group
            .iter()
            .filter(|write| write.request.expected_size <= SMALL)
            .map(|write| write.queue.at)
            .min();
        if request.expected_size <= SMALL {
            earliest = earliest.into_iter().chain([arrival.at]).min();
        }
        let mut seen = group.iter().map(|write| &write.request).collect::<Vec<_>>();
        seen.push(request);
        for message in self.state.prefix.iter().skip(1) {
            let Some((next, _, queued)) = as_candidate(message, self.drive) else {
                break;
            };
            if !eligible(next) || !compatible_requests(&seen, next) {
                break;
            }
            seen.push(next);
            if next.expected_size <= SMALL {
                if body.needs_more_range_input(request.expected_size)
                    || !self.state.fits(
                        queued.at,
                        request.expected_size.saturating_add(next.expected_size),
                        small_only,
                    )
                {
                    log::debug!("写入封组 排队小文件等待预算 files={}", group.len());
                    return None;
                }
                earliest = earliest.into_iter().chain([queued.at]).min();
            }
        }
        if earliest.is_some_and(|at| {
            body.needs_more_range_input(request.expected_size)
                || !self.state.fits(at, request.expected_size, small_only)
        }) {
            log::debug!("写入封组 已写小文件等待预算 files={}", group.len());
            return None;
        }
        self.state.pop_front().and_then(queued_request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::file_service::BatchPolicy;
    use crate::managed_catalog::ContentDigest;
    use std::sync::mpsc::channel;
    use uuid::Uuid;

    const DRIVE: (u64, u64) = (1, 2);

    fn queued(template: Option<&ActiveFileRequest>, size: u64) -> QueuedWrite {
        let request = match template {
            Some(saved) => ActiveFileRequest {
                name: Uuid::new_v4().to_string().into_bytes(),
                file_id: Uuid::new_v4(),
                operation_id: Uuid::new_v4(),
                expected_size: size,
                ..saved.clone()
            },
            None => ActiveFileRequest {
                namespace: Uuid::new_v4(),
                parent: Uuid::new_v4(),
                parent_path: b"/".to_vec(),
                name: b"first".to_vec(),
                file_id: Uuid::new_v4(),
                expected_version: None,
                operation_id: Uuid::new_v4(),
                request_epoch: 1,
                library_serial: "QUEUE".into(),
                pool_id: Some(Uuid::new_v4()),
                barcode: None,
                expected_size: size,
                expected_digest: ContentDigest::Sha256([1; 32]),
            },
        };
        QueuedWrite {
            request,
            queue: WriteArrival {
                independent: true,
                parent_plan_free: true,
                at: Instant::now(),
            },
            body: std::fs::File::open("/dev/null").unwrap().into(),
            reply: channel().0,
        }
    }

    fn enqueue(tx: &Sender<ExecRequest>, value: QueuedWrite) {
        tx.send(ExecRequest::WriteLoadedDrive {
            round: DRIVE.0,
            epoch: DRIVE.1,
            intent: Box::new(value.request),
            body: value.body,
            queue: value.queue,
            reply: value.reply,
        })
        .unwrap();
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn adaptive_queue_yields_large_file_once_and_preserves_read_barrier() {
        let first = queued(None, 2 << 30);
        let first_id = first.request.operation_id;
        let small = queued(Some(&first.request), 1 << 20);
        let small_id = small.request.operation_id;
        let (tx, rx) = channel();
        enqueue(&tx, small);
        tx.send(ExecRequest::Stop {
            round: Some(DRIVE.0),
            reason: "barrier".into(),
        })
        .unwrap();
        let mut state = AdaptiveQueue::default();
        let first = state.select_initial(first, &rx, DRIVE, |_| true);
        assert_eq!(first.request.operation_id, small_id);
        let next = state.pop_front().unwrap();
        let first = queued_request(next).unwrap();
        assert_eq!(first.request.operation_id, first_id);
        enqueue(&tx, queued(Some(&first.request), 1 << 20));
        let first = state.select_initial(first, &rx, DRIVE, |_| true);
        assert_eq!(first.request.operation_id, first_id);
        assert!(matches!(state.pop_front(), Some(ExecRequest::Stop { .. })));
        assert!(rx.try_recv().is_ok());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn shared_ready_requires_verified_eof() {
        let (body, sender) = WriteBody::try_stream().unwrap();
        let WriteBody::Stream(body) = body else {
            unreachable!()
        };
        let mut record = DirectRecord::default();
        let size = 32;
        let mut frame = bytes::Bytes::from(vec![7; size]);
        assert!(
            record
                .take_ready(&mut frame, 0, RecordDestination::WholeRecords)
                .unwrap()
                .is_none()
        );
        futures_executor::block_on(sender.send_chunk(record)).unwrap();
        assert!(!body.shared_ready(size as u64));
        futures_executor::block_on(sender.finish()).unwrap();
        assert!(body.shared_ready(size as u64));
        assert!(body.shared_ready(size as u64));
        let mut output = Vec::new();
        std::io::Read::read_to_end(&mut body.open().unwrap(), &mut output).unwrap();
        assert_eq!(output, vec![7; size]);
    }

    #[cfg(feature = "fdb")]
    fn ready_small(
        template: Option<&ActiveFileRequest>,
        size: usize,
        coalesced: bool,
    ) -> QueuedWrite {
        let mut write = queued(template, size as u64);
        let (body, sender) = WriteBody::try_stream().unwrap();
        let mut record = DirectRecord::default();
        let frame_size = if coalesced { 1 } else { size };
        for offset in (0..size).step_by(frame_size) {
            let len = frame_size.min(size - offset);
            let mut frame = bytes::Bytes::from(vec![9; len]);
            record
                .take_ready(
                    &mut frame,
                    (size - offset - len) as u64,
                    RecordDestination::WholeRecords,
                )
                .unwrap();
        }
        futures_executor::block_on(async {
            sender.send_chunk(record).await.unwrap();
            sender.finish().await.unwrap();
        });
        write.body = body;
        write
    }

    #[cfg(feature = "fdb")]
    fn supply_paged(sender: &DirectSender) {
        futures_executor::block_on(async {
            for _ in 0..QUEUED_RECORDS {
                sender.send_record(vec![9; RECORD]).await.unwrap();
            }
        });
    }

    #[cfg(feature = "fdb")]
    fn ready_paged(
        windows: &Arc<Semaphore>,
        template: Option<&ActiveFileRequest>,
        at: Instant,
    ) -> (QueuedWrite, DirectSender) {
        let mut write = queued(template, 8 << 20);
        let (body, sender) =
            WriteBody::stream_with_window(UploadWindow::acquire_from(windows, 0).unwrap());
        supply_paged(&sender);
        write.queue.at = at;
        write.body = body;
        (write, sender)
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn paged_recheck_keeps_the_leader_when_a_small_file_arrives_during_preflight() {
        let (tx, rx) = channel();
        let windows = Arc::new(Semaphore::new(2 * DIRECT_WINDOW_CREDITS));
        let start = Instant::now() - Duration::from_secs(79);
        let (mut first, _first) = ready_paged(&windows, None, start);
        first.queue.parent_plan_free = false;
        let (second, _second) = ready_paged(&windows, Some(&first.request), start);
        let small = queued(Some(&first.request), SMALL);
        let second_id = second.request.operation_id;
        enqueue(&tx, second);

        let mut state = AdaptiveQueue::default();
        let first = state.select_initial(first, &rx, DRIVE, |_| true);
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        let mut writes = vec![first];
        let expected = rolling.preview_ready_paged(&writes, 17, |_| true).unwrap();
        assert_eq!(expected.len(), 2);
        // Even a fresh small file needs a separate group and barrier.
        enqueue(&tx, small);
        assert!(rolling.take_ready_paged(&mut writes, 17, &expected, |_| true));
        assert_eq!(writes.len(), 1);
        assert_eq!(state.prefix.len(), 2);
        assert_eq!(
            queued_request(state.pop_front().unwrap())
                .unwrap()
                .request
                .operation_id,
            second_id
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn paged_prefix_can_expand_with_two_fast_tails_but_protects_an_overdue_small_file() {
        for (age, count) in [(Duration::ZERO, 2), (TARGET, 1)] {
            let windows = Arc::new(Semaphore::new(2 * DIRECT_WINDOW_CREDITS));
            let now = Instant::now();
            let (first, _first) = ready_paged(&windows, None, now);
            let (second, _second) = ready_paged(&windows, Some(&first.request), now);
            let mut small = queued(Some(&first.request), SMALL);
            small.queue.at = now - age;
            let (tx, rx) = channel();
            enqueue(&tx, second);
            enqueue(&tx, small);
            let mut state = AdaptiveQueue::default();
            for _ in 0..3 {
                for small_only in [false, true] {
                    state.observe(
                        SMALL,
                        small_only,
                        Duration::from_millis(10),
                        Duration::from_millis(200),
                    );
                }
            }
            let mut rolling =
                RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
            assert_eq!(
                rolling
                    .preview_ready_paged(&[first], 17, |_| true)
                    .unwrap()
                    .len(),
                count
            );
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn paged_ready_prefix_survives_qualification_but_excludes_late_arrivals() {
        let (tx, rx) = channel();
        let windows = Arc::new(Semaphore::new(3 * DIRECT_WINDOW_CREDITS));
        let policy = BatchPolicy::default();
        // TD8 label qualification can take 79 s before the first preview.
        let start = Instant::now() - Duration::from_secs(79);
        let (first, _first) = ready_paged(&windows, None, start);
        let (second, _second) = ready_paged(
            &windows,
            Some(&first.request),
            start + Duration::from_millis(1),
        );
        let (late, _late) = ready_paged(&windows, Some(&first.request), start + policy.max_wait);
        let expected = [first.request.clone(), second.request.clone()];
        let late_id = late.request.operation_id;
        enqueue(&tx, second);
        enqueue(&tx, late);
        let mut writes = vec![first];
        let mut state = AdaptiveQueue::default();
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, policy, DRIVE);
        assert_eq!(
            rolling
                .preview_ready_paged(&writes, 17, |_| true)
                .as_deref(),
            Some(expected.as_slice())
        );
        assert!(rolling.take_ready_paged(&mut writes, 17, &expected, |_| true));
        assert_eq!(writes.len(), 2);
        let next = queued_request(state.pop_front().unwrap()).unwrap();
        assert_eq!(next.request.operation_id, late_id);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn paged_preview_leaves_unready_or_ineligible_prefix_unconsumed() {
        let windows = Arc::new(Semaphore::new(17 * DIRECT_WINDOW_CREDITS));
        let ready =
            || WriteBody::stream_with_window(UploadWindow::acquire_from(&windows, 0).unwrap());
        let mut first = queued(None, 8 << 20);
        let (body, sender) = ready();
        supply_paged(&sender);
        first.body = body;
        let mut senders = vec![sender];
        let mut expected = vec![first.request.clone()];
        let (tx, rx) = channel();
        for ordinal in 1..17 {
            let mut candidate = queued(Some(&first.request), 8 << 20);
            let (body, sender) = ready();
            if ordinal < 16 {
                supply_paged(&sender);
            }
            candidate.body = body;
            expected.push(candidate.request.clone());
            senders.push(sender);
            enqueue(&tx, candidate);
        }
        let mut writes = vec![first];
        let mut state = AdaptiveQueue::default();
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        assert_eq!(
            rolling.preview_ready_paged(&writes, 17, |_| true),
            Some(expected[..16].to_vec())
        );
        assert_eq!(rolling.state.prefix.len(), 16);
        assert_eq!(
            rolling.preview_ready_paged(&writes, 1, |_| true),
            Some(expected[..1].to_vec())
        );
        supply_paged(&senders[16]);
        assert_eq!(
            rolling.preview_ready_paged(&writes, 16, |_| true),
            Some(expected[..16].to_vec())
        );
        let last = expected[16].operation_id;
        assert!(
            rolling
                .preview_ready_paged(&writes, 17, |r| r.operation_id != last)
                .as_deref()
                == Some(&expected[..16])
        );
        assert_eq!(rolling.state.prefix.len(), 16);
        assert_eq!(
            rolling.preview_ready_paged(&writes, 17, |_| true),
            Some(expected.clone())
        );
        let mut changed = expected.clone();
        changed.swap(15, 16);
        assert!(!rolling.take_ready_paged(&mut writes, 17, &changed, |_| true));
        assert_eq!(writes.len(), 1);
        assert_eq!(rolling.state.prefix.len(), 16);
        assert!(rolling.take_ready_paged(&mut writes, 17, &expected, |_| true));
        assert_eq!(
            writes.iter().map(|w| w.request.clone()).collect::<Vec<_>>(),
            expected
        );
        assert!(rolling.state.prefix.is_empty());
        assert!(
            writes
                .iter()
                .all(|w| w.body.ready_for(w.request.expected_size))
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn shared_ready_prefix_preserves_barrier_and_unconsumed_fallback() {
        let first = ready_small(None, 100 << 10, false);
        let second = ready_small(Some(&first.request), 100 << 10, false);
        let coalesced = ready_small(Some(&first.request), 129, true);
        let third_id = coalesced.request.operation_id;
        let (tx, rx) = channel();
        enqueue(&tx, second);
        enqueue(&tx, coalesced);
        enqueue(&tx, ready_small(Some(&first.request), 100 << 10, false));
        let mut state = AdaptiveQueue::default();
        let mut writes = vec![first];
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        let grant = rolling
            .take_ready_shared(&mut writes, 3, u64::MAX, false, |_| true)
            .expect("two ready short files save a record");
        assert_eq!(writes.len(), 3);
        assert_eq!(grant.credit.num_permits(), 1);
        drop(grant);
        let third = writes.pop().unwrap();
        assert_eq!(third.request.operation_id, third_id);
        assert!(
            state.pop_front().is_some(),
            "bounded group must retain fourth candidate"
        );
        let WriteBody::Stream(body) = third.body else {
            unreachable!()
        };
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut body.open().unwrap(), &mut data).unwrap();
        assert_eq!(data, vec![9; 129]);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn shared_final_transfer_credit_is_bounded_and_released() {
        let pool = Arc::new(Semaphore::new(1));
        // The aligned transfer allocates up to 4095 bytes of alignment
        // padding even for exactly one logical record.
        assert!(SharedInputGrant::acquire_from(&pool, RECORD as u64).is_none());
        let grant = SharedInputGrant::acquire_from(&pool, RECORD as u64 - 4095).unwrap();
        assert!(SharedInputGrant::acquire_from(&pool, 1).is_none());
        drop(grant);
        assert_eq!(pool.available_permits(), 1);
    }

    #[test]
    fn ordinary_and_range_share_receive_window_without_charging_clones_twice() {
        let pool = Arc::new(tokio::sync::Semaphore::new(2 * DIRECT_WINDOW_CREDITS + 8));
        let ordinary = UploadWindow::acquire_from(&pool, 0).unwrap();
        let range = UploadWindow::acquire_from(&pool, 8).unwrap();
        assert_eq!(pool.available_permits(), 0);
        assert!(UploadWindow::acquire_from(&pool, 0).is_err());
        let ordinary_clone = ordinary.clone();
        drop(ordinary);
        assert_eq!(pool.available_permits(), 0);
        let (body, sender) = WriteBody::stream_with_window(range.clone());
        let crate::daemon::media_write::UploadSource::Direct(source) = body.media_source() else {
            panic!("direct")
        };
        drop(range);
        drop(body);
        drop(ordinary_clone);
        assert_eq!(pool.available_permits(), DIRECT_WINDOW_CREDITS);
        drop(sender);
        assert_eq!(pool.available_permits(), DIRECT_WINDOW_CREDITS);
        drop(source);
        assert_eq!(pool.available_permits(), 2 * DIRECT_WINDOW_CREDITS + 8);
    }

    #[test]
    fn cancelled_range_window_rejects_primed_candidate_and_retains_credit() {
        let pool = Arc::new(Semaphore::new(DIRECT_WINDOW_CREDITS + 4));
        let window = UploadWindow::acquire_from(&pool, 4).unwrap();
        let (body, sender) = WriteBody::stream_with_window(window.clone());
        futures_executor::block_on(sender.send_record(vec![7; RECORD])).unwrap();
        body.prime_direct().unwrap();
        window.cancel();
        assert_eq!(
            body.prime_direct().unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        assert_eq!(pool.available_permits(), 0);
        drop(window);
        drop(body);
        assert_eq!(pool.available_permits(), 0);
        drop(sender);
        assert_eq!(pool.available_permits(), DIRECT_WINDOW_CREDITS + 4);
    }

    #[test]
    fn direct_reader_crosses_tokio_cooperative_budget() {
        use std::io::Read;
        let (body, sender) = WriteBody::stream();
        let WriteBody::Stream(body) = body else {
            unreachable!()
        };
        let producer = std::thread::spawn(move || {
            futures_executor::block_on(async {
                for record in 0..260 {
                    sender
                        .send_record(vec![
                            record as u8;
                            crate::tape::commands::BATCH_RECORD_BYTES
                        ])
                        .await
                        .unwrap();
                }
                sender.finish().await.unwrap();
            });
        });
        let (done, result) = channel();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    let mut reader = body.open().unwrap();
                    let mut record = vec![0; crate::tape::commands::BATCH_RECORD_BYTES];
                    for expected in 0..260 {
                        reader.read_exact(&mut record).unwrap();
                        assert!(record.iter().all(|byte| *byte == expected as u8));
                    }
                    assert_eq!(reader.read(&mut record).unwrap(), 0);
                });
            done.send(()).unwrap();
        });
        result
            .recv_timeout(Duration::from_secs(15))
            .expect("同步正文读取跨过 Tokio 调度预算");
        producer.join().unwrap();
    }

    #[test]
    fn cancelled_direct_input_is_rejected_before_media_admission() {
        let (body, sender) = WriteBody::stream();
        drop(sender);
        assert_eq!(
            body.prime_direct().unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        let (body, sender) = WriteBody::stream();
        futures_executor::block_on(
            sender.send_record(vec![1; crate::tape::commands::BATCH_RECORD_BYTES]),
        )
        .unwrap();
        drop(sender);
        assert_eq!(
            body.prime_direct().unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        let (body, sender) = WriteBody::stream();
        futures_executor::block_on(async {
            sender
                .send_record(vec![2; crate::tape::commands::BATCH_RECORD_BYTES])
                .await
                .unwrap();
            sender.finish().await.unwrap();
        });
        body.prime_direct().unwrap();
        let crate::daemon::media_write::UploadSource::Direct(body) = body.media_source() else {
            panic!("direct body")
        };
        let mut reader = body.open().unwrap();
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut bytes).unwrap();
        assert_eq!(bytes, vec![2; crate::tape::commands::BATCH_RECORD_BYTES]);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn adaptive_queue_does_not_skip_any_large_file_twice() {
        let first = queued(None, 2 << 30);
        let second = queued(Some(&first.request), 2 << 30);
        let second_id = second.request.operation_id;
        let small = queued(Some(&first.request), 1 << 20);
        let (tx, rx) = channel();
        enqueue(&tx, second);
        enqueue(&tx, small);
        let mut state = AdaptiveQueue::default();
        assert_eq!(
            state
                .select_initial(first, &rx, DRIVE, |_| true)
                .request
                .expected_size,
            1 << 20
        );
        let first = queued_request(state.pop_front().unwrap()).unwrap();
        let _ = state.select_initial(first, &rx, DRIVE, |_| true);
        let second = queued_request(state.pop_front().unwrap()).unwrap();
        enqueue(&tx, queued(Some(&second.request), 1 << 20));
        assert_eq!(
            state
                .select_initial(second, &rx, DRIVE, |_| true)
                .request
                .operation_id,
            second_id
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn rolling_queue_accepts_ready_prefix_eight_large_files_and_stops_at_control() {
        let first = queued(None, 256 << 20);
        let (tx, rx) = channel();
        for _ in 0..7 {
            enqueue(&tx, queued(Some(&first.request), 256 << 20));
        }
        tx.send(ExecRequest::Stop {
            round: Some(DRIVE.0),
            reason: "control".into(),
        })
        .unwrap();
        enqueue(&tx, queued(Some(&first.request), 256 << 20));
        let mut state = AdaptiveQueue::default();
        let mut group = vec![first];
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        while let Some(next) = rolling.take_ready(&group, |_| true) {
            group.push(next);
        }
        assert_eq!(group.len(), 8);
        assert!(matches!(state.pop_front(), Some(ExecRequest::Stop { .. })));
        assert!(rx.try_recv().is_ok());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn rolling_queue_can_start_second_ready_original_after_first_closes() {
        let first = queued(None, 256 << 20);
        let (tx, rx) = channel();
        for _ in 0..15 {
            enqueue(&tx, queued(Some(&first.request), 256 << 20));
        }
        tx.send(ExecRequest::Stop {
            round: Some(DRIVE.0),
            reason: "control".into(),
        })
        .unwrap();
        let mut state = AdaptiveQueue::default();
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        let mut group = vec![first];
        while let Some(next) = rolling.take_ready_with_member_limit(&group, 8, |_| true) {
            group.push(next);
        }
        assert_eq!(group.len(), 8);
        let mut second = vec![
            rolling
                .take_ready_with_member_limit(&[], 8, |_| true)
                .unwrap(),
        ];
        while let Some(next) = rolling.take_ready_with_member_limit(&second, 8, |_| true) {
            second.push(next);
        }
        assert_eq!(second.len(), 8);
        assert!(
            rolling
                .take_ready_with_member_limit(&[], 8, |_| true)
                .is_none()
        );
        assert!(matches!(state.pop_front(), Some(ExecRequest::Stop { .. })));
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn rolling_queue_protects_small_file_and_stops_on_unready_direct_input() {
        let first = queued(None, 1 << 20);
        let mut next = queued(Some(&first.request), 256 << 20);
        let (tx, rx) = channel();
        enqueue(&tx, next);
        let mut state = AdaptiveQueue::default();
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        assert!(rolling.take_ready(&[first], |_| true).is_none());
        next = queued_request(state.pop_front().unwrap()).unwrap();
        let (body, _sender) = WriteBody::stream();
        next.body = body;
        let first = queued(Some(&next.request), 256 << 20);
        enqueue(&tx, next);
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        assert!(rolling.take_ready(&[first], |_| true).is_none());
        assert!(state.pop_front().is_some());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn adaptive_lookahead_is_bounded_and_stops_at_identity_and_replica_boundaries() {
        for barrier in ["limit", "identity", "replica"] {
            let first = queued(None, 2 << 30);
            let id = first.request.operation_id;
            let (tx, rx) = channel();
            if barrier == "limit" {
                for _ in 0..16 {
                    enqueue(&tx, queued(Some(&first.request), 2 << 30));
                }
            } else {
                let mut next = queued(Some(&first.request), 2 << 30);
                if barrier == "identity" {
                    next.request.name = first.request.name.clone();
                } else {
                    next.queue.independent = false;
                }
                enqueue(&tx, next);
            }
            enqueue(&tx, queued(Some(&first.request), 1 << 20));
            let mut state = AdaptiveQueue::default();
            let first = state.select_initial(first, &rx, DRIVE, |_| true);
            assert_eq!(first.request.operation_id, id, "{barrier}");
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn initial_reordering_requires_parent_plan_proof_for_entire_prefix() {
        for dependency in 0..3 {
            let mut first = queued(None, 2 << 30);
            let mut second = queued(Some(&first.request), 2 << 30);
            let mut small = queued(Some(&first.request), 1 << 20);
            [&mut first, &mut second, &mut small][dependency]
                .queue
                .parent_plan_free = false;
            let ids = [
                first.request.operation_id,
                second.request.operation_id,
                small.request.operation_id,
            ];
            let (tx, rx) = channel();
            enqueue(&tx, second);
            enqueue(&tx, small);
            let mut state = AdaptiveQueue::default();
            let first = state.select_initial(first, &rx, DRIVE, |_| true);
            assert_eq!(first.request.operation_id, ids[0]);
            assert_eq!(
                queued_request(state.pop_front().unwrap_or_else(|| rx.try_recv().unwrap()))
                    .unwrap()
                    .request
                    .operation_id,
                ids[1]
            );
            assert_eq!(
                queued_request(state.pop_front().unwrap_or_else(|| rx.try_recv().unwrap()))
                    .unwrap()
                    .request
                    .operation_id,
                ids[2]
            );
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn rolling_ready_direct_member_respects_hard_limit_and_preserves_later_write() {
        let first = queued(None, 256 << 20);
        let (tx, rx) = channel();
        let mut next = queued(Some(&first.request), 256 << 20);
        let (body, sender) = WriteBody::stream();
        next.body = body;
        futures_executor::block_on(sender.send_record(vec![1; RECORD])).unwrap();
        let direct_id = next.request.operation_id;
        assert!(
            !next.body.ready_for(256 << 20),
            "一个记录不足以推断大文件持续供数"
        );
        futures_executor::block_on(sender.send_record(vec![2; RECORD])).unwrap();
        enqueue(&tx, next);
        for _ in 0..16 {
            enqueue(&tx, queued(Some(&first.request), 256 << 20));
        }
        let mut state = AdaptiveQueue::default();
        let mut rolling = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        let mut group = vec![first];
        let direct = rolling.take_ready(&group, |_| true).unwrap();
        assert_eq!(direct.request.operation_id, direct_id);
        group.push(direct);
        while let Some(next) = rolling.take_ready(&group, |_| true) {
            group.push(next);
        }
        assert_eq!(group.len(), 16);
        assert!(state.pop_front().is_some());
        drop(sender);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn rolling_candidate_with_discovered_dependency_keeps_queue_position() {
        let first = queued(None, 256 << 20);
        let next = queued(Some(&first.request), 256 << 20);
        let id = next.request.operation_id;
        let after = queued(Some(&first.request), 256 << 20);
        let after_id = after.request.operation_id;
        let (tx, rx) = channel();
        enqueue(&tx, next);
        enqueue(&tx, after);
        let mut state = AdaptiveQueue::default();
        let mut queue = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        let group = [first];
        let next = queue.take_ready(&group, |_| true).unwrap();
        queue.stop_at(next);
        assert!(queue.take_ready(&group, |_| true).is_none());
        let next = queued_request(state.pop_front().unwrap()).unwrap();
        assert_eq!(next.request.operation_id, id);
        assert!(!next.queue.independent);
        assert_eq!(
            queued_request(state.pop_front().unwrap())
                .unwrap()
                .request
                .operation_id,
            after_id
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn range_candidates_are_costed_at_whole_file_length() {
        for (lanes, first_bytes, bytes, accepted) in [
            (4, 1 << 20, 64 << 20, false),
            (8, 1 << 20, 2 << 30, false),
            (4, 1 << 20, 1 << 20, true),
            (4, 256 << 20, 64 << 20, true),
        ] {
            let mut first = queued(None, first_bytes);
            first.queue.at = Instant::now() - Duration::from_secs(1);
            let mut candidate = queued(Some(&first.request), bytes);
            let pool = Arc::new(Semaphore::new(DIRECT_WINDOW_CREDITS + lanes));
            let window = UploadWindow::acquire_from(&pool, lanes).unwrap();
            let (body, sender) = WriteBody::stream_with_window(window);
            // The direct stream has only its initial contiguous prefix. A
            // Range lane is never its own queue candidate.
            futures_executor::block_on(async {
                sender.send_record(vec![0; RECORD]).await.unwrap();
                sender.send_record(vec![1; RECORD]).await.unwrap();
            });
            candidate.body = body;
            let (tx, rx) = channel();
            enqueue(&tx, candidate);
            let mut state = AdaptiveQueue::default();
            for _ in 0..3 {
                state.observe(
                    200 << 20,
                    false,
                    Duration::from_secs(1),
                    Duration::from_secs(3),
                );
            }
            let mut queue = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
            assert_eq!(
                queue.take_ready(&[first], |_| true).is_some(),
                accepted,
                "{lanes} lanes"
            );
            if !accepted {
                assert!(state.pop_front().is_some());
            }
            drop(sender);
            assert_eq!(pool.available_permits(), DIRECT_WINDOW_CREDITS + lanes);
        }
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn short_small_burst_accepts_fitting_large_file_then_seals() {
        let first = queued(None, 1 << 20);
        let (tx, rx) = channel();
        for _ in 0..3 {
            enqueue(&tx, queued(Some(&first.request), 1 << 20));
        }
        enqueue(&tx, queued(Some(&first.request), 64 << 20));
        enqueue(&tx, queued(Some(&first.request), 256 << 20));
        let mut state = AdaptiveQueue::default();
        let mut queue = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        let mut group = vec![first];
        while let Some(next) = queue.take_ready(&group, |_| true) {
            group.push(next);
        }
        assert_eq!(group.len(), 5);
        assert_eq!(group[4].request.expected_size, 64 << 20);
        assert_eq!(
            queued_request(state.pop_front().unwrap())
                .unwrap()
                .request
                .expected_size,
            256 << 20
        );
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn sustained_small_group_stops_at_elapsed_wait_and_quiet_queue_seals() {
        let mut first = queued(None, 1 << 20);
        first.queue.at = Instant::now() - Duration::from_secs(2);
        let (tx, rx) = channel();
        enqueue(&tx, queued(Some(&first.request), 1 << 20));
        let mut state = AdaptiveQueue::default();
        let mut queue = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        assert!(queue.take_ready(&[first], |_| true).is_none());
        let first = queued_request(state.pop_front().unwrap()).unwrap();
        let mut queue = RollingWriteQueue::new(&rx, &mut state, BatchPolicy::default(), DRIVE);
        assert!(queue.take_ready(&[first], |_| true).is_none());
    }
}
