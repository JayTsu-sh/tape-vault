//! Bounded FIFO coalescing of fully spooled native uploads. Never cross a
//! control/read/prepare request or combine competing logical identities.
use super::*;
use crate::managed_catalog::ActiveFileRequest;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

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
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let cancelled = Arc::new(AtomicBool::new(false));
        let reader = DirectReader {
            receiver,
            block: std::io::Cursor::new(Vec::new()),
            eof: false,
            cancelled: cancelled.clone(),
        };
        (
            Self::Stream(DirectBody {
                reader: Arc::new(Mutex::new(Some(reader))),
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

pub(in crate::daemon) struct DirectSender {
    sender: tokio::sync::mpsc::Sender<Option<Vec<u8>>>,
    cancelled: Arc<AtomicBool>,
    verified: bool,
}

impl DirectSender {
    pub(in crate::daemon) async fn send_record(&self, record: Vec<u8>) -> std::io::Result<()> {
        if record.len() != crate::tape::commands::BATCH_RECORD_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "直接上传正文记录长度无效",
            ));
        }
        self.send_chunk(record).await
    }

    pub(in crate::daemon) async fn send_chunk(&self, record: Vec<u8>) -> std::io::Result<()> {
        if record.is_empty() || record.len() > crate::tape::commands::BATCH_RECORD_BYTES {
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
    reader: Arc<Mutex<Option<DirectReader>>>,
    cancelled: Arc<AtomicBool>,
}

impl std::fmt::Debug for DirectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectBody")
    }
}

impl DirectBody {
    pub(in crate::daemon) fn require_live(&self) -> std::io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "直接上传已取消",
            ));
        }
        Ok(())
    }

    /// No original media reservation may be created for an empty or already
    /// cancelled stream. Retain exactly one complete record for the writer.
    pub(in crate::daemon) fn prime(&self) -> std::io::Result<()> {
        self.require_live()?;
        let mut slot = self.reader.lock().unwrap_or_else(|err| err.into_inner());
        let reader = slot
            .as_mut()
            .ok_or_else(|| std::io::Error::other("直接上传正文只能消费一次"))?;
        if reader.block.get_ref().is_empty() {
            match futures_executor::block_on(tokio::task::unconstrained(reader.receiver.recv())) {
                Some(Some(record)) if record.len() == crate::tape::commands::BATCH_RECORD_BYTES => {
                    reader.block = std::io::Cursor::new(record)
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

    pub(in crate::daemon) fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.prime()?;
        self.reader
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take()
            .map(|reader| Box::new(reader) as Box<dyn std::io::Read + Send>)
            .ok_or_else(|| std::io::Error::other("直接上传正文只能消费一次"))
    }
}

struct DirectReader {
    receiver: tokio::sync::mpsc::Receiver<Option<Vec<u8>>>,
    block: std::io::Cursor<Vec<u8>>,
    eof: bool,
    cancelled: Arc<AtomicBool>,
}

impl std::io::Read for DirectReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.eof || buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "直接上传已取消",
                ));
            }
            let read = self.block.read(buffer)?;
            if read != 0 {
                return Ok(read);
            }
            // The drive actor runs synchronous tape I/O within a Tokio
            // runtime. A cooperative yield here would require that runtime
            // to poll again while this blocking reader still holds it.
            match futures_executor::block_on(tokio::task::unconstrained(self.receiver.recv())) {
                Some(Some(bytes)) => self.block = std::io::Cursor::new(bytes),
                Some(None) => {
                    self.eof = true;
                    return Ok(0);
                }
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "直接上传未收到已核验 EOF",
                    ));
                }
            }
        }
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
