//! Digest the exact fixed-batch buffers returned from successful writes.
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread::{Builder, Scope, ScopedJoinHandle};

use crate::error::{Result, TapeError};
use crate::scsi::buffer::TransferBuffer;

type Batch = (TransferBuffer, usize);

fn stopped() -> TapeError {
    TapeError::Io(std::io::Error::other("写带摘要线程异常退出"))
}

#[derive(Default)]
pub(super) struct DigestFailure(AtomicBool);

impl DigestFailure {
    pub(super) fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Acquire) {
            Err(stopped())
        } else {
            Ok(())
        }
    }

    fn mark(&self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct RecyclePool {
    allocated: usize,
    limit: usize,
}

impl RecyclePool {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            allocated: 2,
            limit,
        }
    }

    pub(super) fn next(
        &mut self,
        available: &Receiver<TransferBuffer>,
        failure: &DigestFailure,
        allocate: impl FnOnce() -> Option<TransferBuffer>,
    ) -> Result<TransferBuffer> {
        failure.check()?;
        match available.try_recv() {
            Ok(buffer) => {
                failure.check()?;
                return Ok(buffer);
            }
            Err(TryRecvError::Disconnected) => return Err(stopped()),
            Err(TryRecvError::Empty) => {}
        }
        failure.check()?;
        if self.allocated < self.limit {
            if let Some(buffer) = allocate() {
                failure.check()?;
                self.allocated += 1;
                return Ok(buffer);
            }
            // Allocation pressure falls back to the already allocated pool.
            self.limit = self.allocated;
        }
        let buffer = available.recv().map_err(|_| stopped())?;
        failure.check()?;
        Ok(buffer)
    }

    pub(super) fn allocated(&self) -> usize {
        self.allocated
    }
}

/// Start all needed workers before dispatching the first fixed WRITE.
/// Both digest streams preserve tape order. The digest workers allocate no
/// transfer buffers, and neither can return a buffer to the writer alone.
pub(super) fn spawn<'scope, 'env: 'scope>(
    scope: &'scope Scope<'scope, 'env>,
    failure: &'scope DigestFailure,
    completed: Receiver<Batch>,
    recycle: SyncSender<TransferBuffer>,
    md5: Option<impl FnMut(&[u8]) + Send + 'scope>,
    sha256: Option<impl FnMut(&[u8]) + Send + 'scope>,
) -> Result<ScopedJoinHandle<'scope, Result<()>>> {
    match (md5, sha256) {
        (Some(mut md5), Some(mut sha256)) => {
            let (submit, input) = sync_channel::<(Arc<TransferBuffer>, usize)>(0);
            let (done, hashed) = sync_channel(0);
            let sha_worker = Builder::new()
                .name("ltfsd-write-sha256".into())
                .spawn_scoped(scope, move || {
                    while let Ok((buffer, used)) = input.recv() {
                        if catch_unwind(AssertUnwindSafe(|| sha256(&buffer.as_slice()[..used])))
                            .is_err()
                        {
                            failure.mark();
                            return Err(stopped());
                        }
                        drop(buffer);
                        if done.send(()).is_err() {
                            break;
                        }
                    }
                    Ok(())
                })?;
            Ok(Builder::new()
                .name("ltfsd-write-digest".into())
                .spawn_scoped(scope, move || {
                    // Even if the local hash worker panics, explicitly join
                    // the SHA worker instead of unwinding the drive scope.
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        while let Ok((buffer, used)) = completed.recv() {
                            let shared = Arc::new(buffer);
                            submit.send((shared.clone(), used)).map_err(|_| stopped())?;
                            md5(&shared.as_slice()[..used]);
                            hashed.recv().map_err(|_| stopped())?;
                            let buffer = Arc::try_unwrap(shared).map_err(|_| stopped())?;
                            if recycle.send(buffer).is_err() {
                                break;
                            }
                        }
                        Ok(())
                    }))
                    .map_err(|_| stopped())
                    .and_then(|result| result);
                    if result.is_err() {
                        failure.mark();
                    }
                    // Both channels must close before waiting on a failed or
                    // idle worker. Acknowledgments never outlive the buffer.
                    drop(submit);
                    drop(hashed);
                    if result.is_err() {
                        // Tell the writer about a known digest failure now,
                        // even while the peer is finishing its last buffer.
                        drop(completed);
                        drop(recycle);
                    }
                    result.and(
                        sha_worker
                            .join()
                            .map_err(|_| stopped())
                            .and_then(|result| result),
                    )
                })?)
        }
        (mut md5, mut sha256) => Ok(Builder::new()
            .name("ltfsd-write-digest".into())
            .spawn_scoped(scope, move || {
                while let Ok((buffer, used)) = completed.recv() {
                    let data = &buffer.as_slice()[..used];
                    if catch_unwind(AssertUnwindSafe(|| {
                        if let Some(hash) = md5.as_mut() {
                            hash(data);
                        }
                        if let Some(hash) = sha256.as_mut() {
                            hash(data);
                        }
                    }))
                    .is_err()
                    {
                        failure.mark();
                        return Err(stopped());
                    }
                    if recycle.send(buffer).is_err() {
                        break;
                    }
                }
                Ok(())
            })?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;
    use std::time::Duration;

    #[test]
    fn recycle_starvation_grows_only_to_the_pool_limit() {
        let (recycle, available) = sync_channel(4);
        let (result, outcome) = sync_channel(1);
        std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let mut pool = RecyclePool::new(4);
                let first = pool
                    .next(&available, &DigestFailure::default(), || {
                        Some(TransferBuffer::new(8))
                    })
                    .unwrap();
                let second = pool
                    .next(&available, &DigestFailure::default(), || {
                        Some(TransferBuffer::new(8))
                    })
                    .unwrap();
                result.send((first, second)).unwrap();
                pool.next(&available, &DigestFailure::default(), || {
                    panic!("pool limit exceeded")
                })
                .unwrap()
            });
            // The digest worker has not recycled any buffer. Keep its channel open.
            match outcome.recv_timeout(Duration::from_secs(2)) {
                Ok((first, second)) => {
                    let address = first.as_slice().as_ptr() as usize;
                    assert_ne!(address, second.as_slice().as_ptr() as usize);
                    recycle.send(first).unwrap();
                    let returned = worker.join().unwrap();
                    assert_eq!(returned.as_slice().as_ptr() as usize, address);
                }
                Err(error) => {
                    drop(recycle);
                    let _ = worker.join();
                    panic!("starved pool did not grow: {error}");
                }
            }
        });
    }

    #[test]
    fn recycle_precedes_growth_and_allocation_failure_disables_growth() {
        let (recycle, available) = sync_channel(4);
        let mut pool = RecyclePool::new(4);
        let original = TransferBuffer::new(8);
        let address = original.as_slice().as_ptr() as usize;
        recycle.send(original).unwrap();
        let original = pool
            .next(&available, &DigestFailure::default(), || {
                panic!("recycled buffer available")
            })
            .unwrap();
        assert_eq!(original.as_slice().as_ptr() as usize, address);
        let original = pool
            .next(&available, &DigestFailure::default(), || {
                recycle.send(original).unwrap();
                None
            })
            .unwrap();
        assert_eq!(pool.allocated(), 2);
        assert_eq!(pool.limit, 2);
        assert_eq!(original.as_slice().as_ptr() as usize, address);
        drop(recycle);
        assert!(
            pool.next(&available, &DigestFailure::default(), || panic!(
                "disconnected digest worker"
            ))
            .is_err()
        );
        assert_eq!(pool.allocated(), 2);
    }

    #[test]
    fn both_digests_can_progress_on_the_same_written_buffer() {
        let mut buffer = TransferBuffer::new(4096);
        buffer.as_mut_slice()[..4].copy_from_slice(b"body");
        let address = buffer.as_slice().as_ptr() as usize;
        let (written, completed) = sync_channel(1);
        let (recycle, available) = sync_channel(1);
        written.send((buffer, 4)).unwrap();
        drop(written);
        let (left, right_started) = sync_channel(1);
        let (right, left_started) = sync_channel(1);
        let failure = DigestFailure::default();
        std::thread::scope(|scope| {
            spawn(
                scope,
                &failure,
                completed,
                recycle,
                Some(move |data: &[u8]| {
                    assert_eq!(data, b"body");
                    assert_eq!(data.as_ptr() as usize, address);
                    left.send(()).unwrap();
                    left_started
                        .recv_timeout(Duration::from_secs(2))
                        .expect("SHA-256 did not run alongside MD5");
                }),
                Some(move |data: &[u8]| {
                    assert_eq!(data, b"body");
                    assert_eq!(data.as_ptr() as usize, address);
                    right.send(()).unwrap();
                    right_started
                        .recv_timeout(Duration::from_secs(2))
                        .expect("MD5 did not run alongside SHA-256");
                }),
            )
            .unwrap()
            .join()
            .unwrap()
            .unwrap()
        });
        assert_eq!(
            available.recv().unwrap().as_slice().as_ptr() as usize,
            address
        );
    }

    #[test]
    fn sha_panic_signals_failure_even_with_recycled_buffer_and_md5_blocked() {
        let (written, completed) = sync_channel(3);
        let (recycle, available) = sync_channel(4);
        recycle.send(TransferBuffer::new(8)).unwrap();
        let (started, md5_started) = sync_channel(0);
        let (release, md5_release) = sync_channel(0);
        let failure = DigestFailure::default();
        std::thread::scope(|scope| {
            let worker = spawn(
                scope,
                &failure,
                completed,
                recycle,
                Some(move |_: &[u8]| {
                    started.send(()).unwrap();
                    md5_release.recv().unwrap();
                }),
                Some(move |_: &[u8]| {
                    md5_started.recv().unwrap();
                    panic!("injected SHA failure");
                }),
            )
            .unwrap();
            written.send((TransferBuffer::new(8), 4)).unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while failure.check().is_ok() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            let rejected = failure.check().is_err();
            let mut pool = RecyclePool::new(4);
            let refused_recycle = pool
                .next(&available, &failure, || panic!("ready buffer"))
                .is_err();
            release.send(()).unwrap();
            drop(written);
            assert!(worker.join().unwrap().is_err());
            assert!(rejected && refused_recycle);
            assert!(available.recv().is_ok());
        });
    }

    #[test]
    fn failed_md5_disconnects_writer_before_waiting_for_sha256() {
        let (written, completed) = sync_channel(3);
        let (recycle, available) = sync_channel(4);
        let (started, sha_started) = sync_channel(0);
        let (release, sha_release) = sync_channel(0);
        let failure = DigestFailure::default();
        std::thread::scope(|scope| {
            let worker = spawn(
                scope,
                &failure,
                completed,
                recycle,
                Some(move |_: &[u8]| {
                    sha_started.recv_timeout(Duration::from_secs(2)).unwrap();
                    panic!("injected MD5 failure");
                }),
                Some(move |_: &[u8]| {
                    started.send(()).unwrap();
                    sha_release.recv().unwrap();
                }),
            )
            .unwrap();
            written.send((TransferBuffer::new(8), 4)).unwrap();
            let disconnected = matches!(
                available.recv_timeout(Duration::from_secs(2)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            );
            let send_failed = matches!(
                written.try_send((TransferBuffer::new(8), 4)),
                Err(std::sync::mpsc::TrySendError::Disconnected(_))
            );
            let mut pool = RecyclePool::new(4);
            let no_growth = if disconnected {
                pool.next(&available, &DigestFailure::default(), || {
                    panic!("digest failed; pool must not grow")
                })
                .is_err()
            } else {
                false
            };
            release.send(()).unwrap();
            drop(written);
            assert!(worker.join().unwrap().is_err());
            assert!(disconnected && send_failed && no_growth);
        });
    }

    #[test]
    fn failed_digests_do_not_recycle_an_unverified_buffer() {
        let buffer = TransferBuffer::new(4096);
        let (written, completed) = sync_channel(1);
        let (recycle, available) = sync_channel(1);
        written.send((buffer, 4)).unwrap();
        drop(written);
        let (left, right_started) = sync_channel(1);
        let (right, left_started) = sync_channel(1);
        let failure = DigestFailure::default();
        let result = std::thread::scope(|scope| {
            spawn(
                scope,
                &failure,
                completed,
                recycle,
                Some(move |_: &[u8]| {
                    left.send(()).unwrap();
                    left_started.recv_timeout(Duration::from_secs(2)).unwrap();
                    panic!("injected MD5 failure");
                }),
                Some(move |_: &[u8]| {
                    right.send(()).unwrap();
                    right_started.recv_timeout(Duration::from_secs(2)).unwrap();
                    panic!("injected SHA-256 failure");
                }),
            )
            .unwrap()
            .join()
        });
        assert!(result.unwrap().is_err());
        assert!(available.try_recv().is_err());
    }

    #[test]
    fn digest_streams_keep_order_and_ignore_unused_buffer_bytes() {
        for (md5_enabled, sha_enabled) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let mut md5_bytes = Vec::new();
            let mut sha_bytes = Vec::new();
            let failure = DigestFailure::default();
            std::thread::scope(|scope| {
                let (written, completed) = sync_channel(1);
                let (recycle, available) = sync_channel(2);
                let worker = spawn(
                    scope,
                    &failure,
                    completed,
                    recycle,
                    md5_enabled.then(|| |data: &[u8]| md5_bytes.extend_from_slice(data)),
                    sha_enabled.then(|| |data: &[u8]| sha_bytes.extend_from_slice(data)),
                )
                .unwrap();
                let mut buffer = TransferBuffer::new(4096);
                let address = buffer.as_slice().as_ptr() as usize;
                for data in [b"body".as_slice(), b"-fixed", b"-order"] {
                    buffer.as_mut_slice().fill(0xff);
                    buffer.as_mut_slice()[..data.len()].copy_from_slice(data);
                    written.send((buffer, data.len())).unwrap();
                    buffer = available.recv_timeout(Duration::from_secs(2)).unwrap();
                    assert_eq!(buffer.as_slice().as_ptr() as usize, address);
                }
                drop(written);
                worker.join().unwrap().unwrap();
            });
            assert_eq!(
                md5_bytes,
                if md5_enabled {
                    b"body-fixed-order".as_slice()
                } else {
                    b""
                }
            );
            assert_eq!(
                sha_bytes,
                if sha_enabled {
                    b"body-fixed-order".as_slice()
                } else {
                    b""
                }
            );
        }
    }
}
