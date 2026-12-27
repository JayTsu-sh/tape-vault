//! Digest the exact fixed-batch buffers returned from successful writes.
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::{Builder, Scope, ScopedJoinHandle};

use crate::error::{Result, TapeError};
use crate::scsi::buffer::TransferBuffer;

type Batch = (TransferBuffer, usize);

fn stopped() -> TapeError {
    TapeError::Io(std::io::Error::other("写带摘要线程异常退出"))
}

/// Start all needed workers before dispatching the first fixed WRITE.
/// Both digest streams preserve tape order. No additional transfer buffer
/// is allocated, and neither digest can return a buffer to the writer alone.
pub(super) fn spawn<'scope, 'env: 'scope>(
    scope: &'scope Scope<'scope, 'env>,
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
                        sha256(&buffer.as_slice()[..used]);
                        drop(buffer);
                        if done.send(()).is_err() {
                            break;
                        }
                    }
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
                    // Both channels must close before waiting on a failed or
                    // idle worker. Acknowledgments never outlive the buffer.
                    drop(submit);
                    drop(hashed);
                    result.and(sha_worker.join().map_err(|_| stopped()))
                })?)
        }
        (mut md5, mut sha256) => Ok(Builder::new()
            .name("ltfsd-write-digest".into())
            .spawn_scoped(scope, move || {
                while let Ok((buffer, used)) = completed.recv() {
                    let data = &buffer.as_slice()[..used];
                    if let Some(hash) = md5.as_mut() {
                        hash(data);
                    }
                    if let Some(hash) = sha256.as_mut() {
                        hash(data);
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
        std::thread::scope(|scope| {
            spawn(
                scope,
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
    fn failed_digests_do_not_recycle_an_unverified_buffer() {
        let buffer = TransferBuffer::new(4096);
        let (written, completed) = sync_channel(1);
        let (recycle, available) = sync_channel(1);
        written.send((buffer, 4)).unwrap();
        drop(written);
        let (left, right_started) = sync_channel(1);
        let (right, left_started) = sync_channel(1);
        let result = std::thread::scope(|scope| {
            spawn(
                scope,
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
            std::thread::scope(|scope| {
                let (written, completed) = sync_channel(1);
                let (recycle, available) = sync_channel(2);
                let worker = spawn(
                    scope,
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
