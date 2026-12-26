//! Bounded FIFO coalescing of fully spooled native uploads. Never cross a
//! control/read/prepare request or combine competing logical identities.
use super::*;
use crate::managed_catalog::ActiveFileRequest;
use crate::scsi::buffer::TransferBuffer;
use crate::tape::commands::BATCH_RECORD_BYTES as RECORD;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const QUEUED_RECORDS: usize = 2;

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

    pub(in crate::daemon) fn stream() -> (Self, DirectSender) {
        let (sender, receiver) = tokio::sync::mpsc::channel(QUEUED_RECORDS);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(tokio::sync::Notify::new());
        let reader = DirectReader {
            receiver,
            stopped: stopped.clone(),
            block: DirectRecord::default(),
            transfer: false,
            eof: false,
            cancelled: cancelled.clone(),
        };
        (
            Self::Stream(DirectBody {
                reader: Arc::new(Mutex::new(Some(reader))),
                input: sender.downgrade(),
                stopped,
                cancelled: cancelled.clone(),
            }),
            DirectSender {
                sender,
                cancelled,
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
            let copied = self.read_into(aligned.as_mut_slice());
            self.len = copied;
            self.aligned = Some(aligned);
        }
        let frame = data.split_to(n);
        if let Some(aligned) = &mut self.aligned {
            aligned.as_mut_slice()[self.len..self.len + n].copy_from_slice(&frame);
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

    fn read_into(&mut self, out: &mut [u8]) -> usize {
        use bytes::Buf;
        let mut n = 0;
        while n < out.len()
            && let Some(frame) = self.frames.front_mut()
        {
            let count = (out.len() - n).min(frame.len());
            frame.copy_to_slice(&mut out[n..n + count]);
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
        self.sender.send(Some(record)).await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "直接上传消费者已停止")
        })
    }

    pub(in crate::daemon) async fn finish(mut self) -> std::io::Result<()> {
        self.sender.send(None).await.map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "直接上传消费者已停止")
        })?;
        self.verified = true;
        Ok(())
    }
}

impl Drop for DirectSender {
    fn drop(&mut self) {
        if !self.verified {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone)]
pub struct DirectBody {
    input: tokio::sync::mpsc::WeakSender<Option<DirectRecord>>,
    stopped: Arc<tokio::sync::Notify>,
    reader: Arc<Mutex<Option<DirectReader>>>,
    cancelled: Arc<AtomicBool>,
}

impl std::fmt::Debug for DirectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectBody")
    }
}

impl DirectBody {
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
        self.cancelled.store(true, Ordering::Release);
        self.stopped.notify_one();
    }

    pub(in crate::daemon) fn require_live(&self) -> std::io::Result<()> {
        require_live(&self.cancelled)
    }

    /// No original media reservation may be created for an empty or already
    /// cancelled stream. Retain exactly one complete record for the writer.
    pub(in crate::daemon) fn prime(&self) -> std::io::Result<()> {
        self.require_live()?;
        let mut slot = self.reader.lock().unwrap_or_else(|err| err.into_inner());
        let reader = slot
            .as_mut()
            .ok_or_else(|| std::io::Error::other("直接上传正文只能消费一次"))?;
        if reader.block.is_empty() {
            match futures_executor::block_on(tokio::task::unconstrained(reader.receiver.recv())) {
                Some(Some(record)) if record.len == RECORD && !record.continues => {
                    reader.block = record
                }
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
        let next = futures_executor::block_on(tokio::task::unconstrained(async {
            tokio::select! {
                biased;
                _ = self.stopped.notified() => None,
                data = self.receiver.recv() => data,
            }
        }));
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
            n += self.block.read_into(&mut out[n..]);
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
            if self.transfer {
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
        Ok(self.block.read_into(buffer))
    }
}

pub(in crate::daemon) struct QueuedWrite {
    pub request: ActiveFileRequest,
    pub body: WriteBody,
    pub reply: Sender<std::result::Result<u64, ReadError>>,
}

fn compatible(batch: &[QueuedWrite], next: &ActiveFileRequest) -> bool {
    let first = &batch[0].request;
    first.pool_id.is_some()
        && next.pool_id == first.pool_id
        && next.namespace == first.namespace
        && next.library_serial == first.library_serial
        && next.barcode == first.barcode
        && batch.iter().all(|saved| {
            let saved = &saved.request;
            (saved.parent != next.parent || saved.name != next.name)
                && (saved.parent_path != next.parent_path || saved.name != next.name)
                && saved.file_id != next.file_id
                && (saved.request_epoch != next.request_epoch
                    || saved.operation_id != next.operation_id)
        })
}

/// The drive actor may accept a ready staged request at a physical file
/// boundary. Retain the first incompatible, read or control message in the
/// normal deferred slot, and never wait for a future request here.
pub(in crate::daemon) struct RollingWriteQueue<'a> {
    receiver: &'a Receiver<ExecRequest>,
    deferred: &'a mut Option<ExecRequest>,
    policy: super::super::file_service::BatchPolicy,
    drive: (u64, u64),
}

impl<'a> RollingWriteQueue<'a> {
    pub(in crate::daemon) fn new(
        receiver: &'a Receiver<ExecRequest>,
        deferred: &'a mut Option<ExecRequest>,
        policy: super::super::file_service::BatchPolicy,
        drive: (u64, u64),
    ) -> Self {
        Self {
            receiver,
            deferred,
            policy,
            drive,
        }
    }

    #[cfg(feature = "hardware-fault-tests")]
    pub(in crate::daemon) fn take_ready(
        &mut self,
        group: &[QueuedWrite],
        eligible: impl FnOnce(&ActiveFileRequest) -> bool,
    ) -> Option<QueuedWrite> {
        if self.deferred.is_some()
            || group.iter().any(|write| write.body.file().is_none())
            || group.len()
                >= self
                    .policy
                    .max_files
                    .clamp(1, crate::managed_catalog::MAX_DEFERRED_GROUP_FILES)
        {
            return None;
        }
        let bytes = group.iter().try_fold(0u64, |sum, write| {
            sum.checked_add(write.request.expected_size)
        })?;
        let next = self.receiver.try_recv().ok()?;
        match next {
            ExecRequest::WriteLoadedDrive {
                round,
                epoch,
                intent,
                body,
                reply,
            } if (round, epoch) == self.drive
                && body.file().is_some()
                && compatible(group, &intent)
                && bytes
                    .checked_add(intent.expected_size)
                    .is_some_and(|total| total <= self.policy.max_bytes)
                && eligible(&intent) =>
            {
                Some(QueuedWrite {
                    request: *intent,
                    body,
                    reply,
                })
            }
            other => {
                *self.deferred = Some(other);
                None
            }
        }
    }
}

pub(in crate::daemon) fn collect_for(
    first: QueuedWrite,
    rx: &Receiver<ExecRequest>,
    deferred: &mut Option<ExecRequest>,
    policy: super::super::file_service::BatchPolicy,
    drive: (u64, u64),
) -> Vec<QueuedWrite> {
    assert!(deferred.is_none());
    if first.body.file().is_none() {
        return vec![first];
    }
    let mut bytes = first.request.expected_size;
    let mut batch = vec![first];
    // Reuse the existing policy, with one catalog-page-sized hard ceiling.
    // A short fixed deadline bounds added latency even under continuous load.
    let limit = policy.max_files.clamp(1, 128);
    let deadline = Instant::now()
        + policy
            .idle
            .min(policy.max_wait)
            .min(Duration::from_millis(50));
    while batch.len() < limit && bytes < policy.max_bytes {
        let next = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(next) => next,
            Err(_) => break,
        };
        let next = match next {
            ExecRequest::WriteLoadedDrive {
                round,
                epoch,
                intent,
                body,
                reply,
            } if drive == (round, epoch) => Ok((intent, body, reply)),
            other => Err(other),
        };
        let (intent, body, reply) = match next {
            Ok(values) => values,
            Err(other) => {
                *deferred = Some(other);
                break;
            }
        };
        if body.file().is_some()
            && compatible(&batch, &intent)
            && bytes
                .checked_add(intent.expected_size)
                .is_some_and(|size| size <= policy.max_bytes)
        {
            bytes += intent.expected_size;
            batch.push(QueuedWrite {
                request: *intent,
                body,
                reply,
            });
        } else {
            let (round, epoch) = drive;
            *deferred = Some(ExecRequest::WriteLoadedDrive {
                round,
                epoch,
                intent,
                body,
                reply,
            });
            break;
        }
    }
    batch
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
            reply: value.reply,
        })
        .unwrap();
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

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn rolling_queue_accepts_only_the_ready_compatible_prefix_without_waiting() {
        let first = queued(None, 3);
        let (tx, rx) = channel();
        let mut deferred = None;
        let mut group = vec![first];
        let second = queued(Some(&group[0].request), 4);
        let second_id = second.request.operation_id;
        enqueue(&tx, second);
        tx.send(ExecRequest::Stop {
            round: Some(DRIVE.0),
            reason: "control boundary".into(),
        })
        .unwrap();
        let third = queued(Some(&group[0].request), 5);
        let third_id = third.request.operation_id;
        enqueue(&tx, third);
        let mut rolling = RollingWriteQueue::new(&rx, &mut deferred, BatchPolicy::default(), DRIVE);
        let second = rolling.take_ready(&group, |_| true).unwrap();
        assert_eq!(second.request.operation_id, second_id);
        group.push(second);
        assert!(rolling.take_ready(&group, |_| true).is_none());
        assert!(rolling.take_ready(&group, |_| true).is_none());
        assert!(matches!(deferred, Some(ExecRequest::Stop { .. })));
        match rx.try_recv().unwrap() {
            ExecRequest::WriteLoadedDrive { intent, .. } => {
                assert_eq!(intent.operation_id, third_id)
            }
            _ => panic!("control boundary consumed following request"),
        }
    }

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn rolling_queue_preserves_over_budget_or_direct_head() {
        let first = queued(None, 3);
        let (tx, rx) = channel();
        let mut deferred = None;
        let group = vec![first];
        let over = queued(Some(&group[0].request), 6);
        let over_id = over.request.operation_id;
        enqueue(&tx, over);
        let mut rolling = RollingWriteQueue::new(
            &rx,
            &mut deferred,
            BatchPolicy {
                max_bytes: 8,
                ..BatchPolicy::default()
            },
            DRIVE,
        );
        assert!(rolling.take_ready(&group, |_| true).is_none());
        assert!(
            matches!(deferred.take(), Some(ExecRequest::WriteLoadedDrive { intent, .. }) if intent.operation_id == over_id)
        );
        let mut direct = queued(Some(&group[0].request), 4);
        let (body, _sender) = WriteBody::stream();
        direct.body = body;
        let direct_id = direct.request.operation_id;
        enqueue(&tx, direct);
        let mut rolling = RollingWriteQueue::new(&rx, &mut deferred, BatchPolicy::default(), DRIVE);
        assert!(rolling.take_ready(&group, |_| true).is_none());
        assert!(
            matches!(deferred, Some(ExecRequest::WriteLoadedDrive { intent, .. }) if intent.operation_id == direct_id)
        );
    }

    #[cfg(feature = "hardware-fault-tests")]
    #[test]
    fn direct_first_group_never_consumes_a_rolling_peer() {
        let mut first = queued(None, 3);
        let (body, _sender) = WriteBody::stream();
        first.body = body;
        let (tx, rx) = channel();
        enqueue(&tx, queued(Some(&first.request), 4));
        let mut deferred = None;
        let mut rolling = RollingWriteQueue::new(&rx, &mut deferred, BatchPolicy::default(), DRIVE);
        assert!(rolling.take_ready(&[first], |_| true).is_none());
        assert!(deferred.is_none());
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn direct_writer_starts_without_waiting_or_consuming_ready_peer() {
        let mut first = queued(None, 3);
        let (body, _sender) = WriteBody::stream();
        first.body = body;
        let second = queued(Some(&first.request), 4);
        let (tx, rx) = channel();
        enqueue(&tx, second);
        let mut deferred = None;
        let batch = collect_for(first, &rx, &mut deferred, BatchPolicy::default(), DRIVE);
        assert_eq!(batch.len(), 1);
        assert!(deferred.is_none());
        assert!(matches!(
            rx.try_recv(),
            Ok(ExecRequest::WriteLoadedDrive { .. })
        ));
    }

    #[test]
    fn fifo_barrier_preserves_read_before_later_write() {
        let first = queued(None, 3);
        let second = queued(Some(&first.request), 4);
        let third = queued(Some(&first.request), 5);
        let (tx, rx) = channel();
        enqueue(&tx, second);
        tx.send(ExecRequest::ReadLoadedDrive {
            round: DRIVE.0,
            volume: Uuid::new_v4(),
            target: super::super::LoadedRead::File {
                path: "/barrier".into(),
                pool: Uuid::new_v4(),
                object: None,
            },
            reply: channel().0,
        })
        .unwrap();
        enqueue(&tx, third);
        let mut deferred = None;
        assert_eq!(
            collect_for(first, &rx, &mut deferred, BatchPolicy::default(), DRIVE).len(),
            2
        );
        assert!(matches!(
            deferred,
            Some(ExecRequest::ReadLoadedDrive { .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(ExecRequest::WriteLoadedDrive { .. })
        ));
    }

    #[test]
    fn byte_limit_and_competing_identity_remain_queued_in_order() {
        for conflict in [
            "path",
            "inode",
            "operation",
            "pool",
            "barcode",
            "bytes",
            "overflow",
        ] {
            let first = queued(
                None,
                if conflict == "overflow" {
                    u64::MAX - 1
                } else {
                    3
                },
            );
            let mut next = queued(Some(&first.request), 4);
            match conflict {
                "path" => next.request.name = first.request.name.clone(),
                "inode" => next.request.file_id = first.request.file_id,
                "operation" => next.request.operation_id = first.request.operation_id,
                "pool" => next.request.pool_id = Some(Uuid::new_v4()),
                "barcode" => next.request.barcode = Some("OTHERL8".into()),
                _ => {}
            }
            let (tx, rx) = channel();
            enqueue(&tx, next);
            let mut deferred = None;
            let policy = BatchPolicy {
                max_bytes: if conflict == "bytes" { 6 } else { u64::MAX },
                ..Default::default()
            };
            assert_eq!(
                collect_for(first, &rx, &mut deferred, policy, DRIVE).len(),
                1,
                "{conflict}"
            );
            assert!(
                matches!(deferred, Some(ExecRequest::WriteLoadedDrive { .. })),
                "{conflict}"
            );
        }
    }

    #[test]
    fn page_ceiling_bounds_spools_and_zero_wait_still_drains_ready_work() {
        let first = queued(None, 0);
        let (tx, rx) = channel();
        for _ in 0..129 {
            enqueue(&tx, queued(Some(&first.request), 0));
        }
        let mut deferred = None;
        let policy = BatchPolicy {
            idle: Duration::ZERO,
            ..Default::default()
        };
        assert_eq!(
            collect_for(first, &rx, &mut deferred, policy, DRIVE).len(),
            128
        );
        assert!(deferred.is_none());
        assert_eq!(rx.try_iter().count(), 2);
    }
}
