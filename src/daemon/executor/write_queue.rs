//! Bounded FIFO coalescing of fully spooled native uploads. Never cross a
//! control/read/prepare request or combine competing logical identities.
use super::*;
use crate::managed_catalog::ActiveFileRequest;
use std::os::fd::AsRawFd;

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

    pub(in crate::daemon) fn media_source(&self) -> crate::daemon::media_write::UploadSource {
        use crate::daemon::media_write::UploadSource;
        match self {
            Self::File(file) => {
                UploadSource::Spool(format!("/proc/self/fd/{}", file.as_raw_fd()).into())
            }
            Self::Stream(stream) => UploadSource::Direct(stream.clone()),
        }
    }

    pub(in crate::daemon) fn stream() -> (Self, tokio::sync::mpsc::Sender<Option<Vec<u8>>>) {
        let (sender, receiver) = tokio::sync::mpsc::channel(2);
        let reader = DirectReader {
            receiver,
            block: std::io::Cursor::new(Vec::new()),
            eof: false,
        };
        (
            Self::Stream(DirectBody(std::sync::Arc::new(std::sync::Mutex::new(
                Some(reader),
            )))),
            sender,
        )
    }
}

#[derive(Clone)]
pub struct DirectBody(std::sync::Arc<std::sync::Mutex<Option<DirectReader>>>);

impl std::fmt::Debug for DirectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DirectBody")
    }
}

impl DirectBody {
    pub(in crate::daemon) fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
        self.0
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
}

impl std::io::Read for DirectReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.eof || buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let read = self.block.read(buffer)?;
            if read != 0 {
                return Ok(read);
            }
            match futures_executor::block_on(self.receiver.recv()) {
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
