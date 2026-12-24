//! A request-local view of the exact FDB read authority. The drive worker
//! continues to own the durable device activity and hardware reservation.
use crate::error::{Result, TapeError};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const VALID_FOR: Duration = Duration::from_secs(1);
const REFRESH: Duration = Duration::from_millis(200);

pub(super) struct ReadDeadline(Mutex<Option<Instant>>);

impl ReadDeadline {
    fn new(started: Instant) -> Self {
        Self(Mutex::new(Some(started + VALID_FOR)))
    }

    pub(super) fn check(&self, now: Instant) -> Result<()> {
        self.while_valid(|| now, || Ok(()))
    }

    fn while_valid<T>(
        &self,
        now: impl FnOnce() -> Instant,
        action: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut deadline = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if deadline.is_some_and(|deadline| now() < deadline) {
            return action();
        }
        *deadline = None;
        Err(TapeError::NotReady("正文读取的 FDB 许可已失效".into()))
    }

    fn while_both_valid<T>(
        &self,
        follower: &Self,
        now: impl FnOnce() -> Instant,
        proof: impl FnOnce() -> Result<()>,
        enqueue: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        // Both leases are independent. All paired publication follows
        // the physical head-to-follower lock order.
        assert!(!std::ptr::eq(self, follower));
        let mut head = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let mut next = follower.0.lock().unwrap_or_else(|error| error.into_inner());
        proof()?;
        let now = now();
        if head.is_some_and(|deadline| now < deadline)
            && next.is_some_and(|deadline| now < deadline)
        {
            return enqueue();
        }
        if head.is_some_and(|deadline| now >= deadline) {
            *head = None;
        }
        if next.is_some_and(|deadline| now >= deadline) {
            *next = None;
        }
        Err(TapeError::NotReady("连续读前缀的读取许可已失效".into()))
    }

    fn renew(&self, started: Instant, now: Instant) -> bool {
        let mut deadline = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if deadline.is_some_and(|deadline| now < deadline) && now < started + VALID_FOR {
            *deadline = Some(started + VALID_FOR);
            return true;
        }
        *deadline = None;
        false
    }

    fn close(&self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

pub(in crate::daemon::media_read) struct ReadLease {
    deadline: Arc<ReadDeadline>,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl ReadLease {
    pub(super) fn start(
        mut authorize: impl FnMut() -> Result<()> + Send + 'static,
        cancelled: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let started = Instant::now();
        authorize()?;
        let deadline = Arc::new(ReadDeadline::new(started));
        deadline.check(Instant::now())?;
        let (stop, stopped) = mpsc::channel();
        let keep = deadline.clone();
        let worker = thread::Builder::new()
            .name("ltfsd-read-lease".into())
            .spawn(move || {
                let mut next = started + REFRESH;
                while stopped.recv_timeout(next.saturating_duration_since(Instant::now()))
                    == Err(mpsc::RecvTimeoutError::Timeout)
                {
                    let started = Instant::now();
                    if keep.check(started).is_err() {
                        cancelled();
                        return;
                    }
                    if let Err(error) = authorize() {
                        keep.close();
                        log::warn!("正文读取 FDB 续期失败: {error}");
                        cancelled();
                        return;
                    }
                    if !keep.renew(started, Instant::now()) {
                        cancelled();
                        return;
                    }
                    next = started + REFRESH;
                }
            })?;
        Ok(Self {
            deadline,
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    pub(in crate::daemon::media_read) fn check(&self) -> Result<()> {
        self.deadline.check(Instant::now())
    }

    pub(super) fn deadline_proof(&self) -> Arc<ReadDeadline> {
        self.deadline.clone()
    }

    #[cfg(test)]
    pub(super) fn revoke(&self) {
        self.deadline.close();
    }

    /// The final frame must enter the HTTP channel before revocation can finish.
    /// The action must be nonblocking and must never call FDB.
    pub(super) fn publish_frame(&self, enqueue: impl FnOnce() -> Result<()>) -> Result<()> {
        self.deadline.while_valid(Instant::now, enqueue)
    }

    pub(super) fn publish_follower_prefix(
        &self,
        follower: &Self,
        proof: impl FnOnce() -> Result<()>,
        enqueue: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.deadline
            .while_both_valid(&follower.deadline, Instant::now, proof, enqueue)
    }
}

impl Drop for ReadLease {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.deadline.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_publication_checks_both_deadlines_after_local_proof() {
        let start = Instant::now();
        for expires_head in [false, true] {
            let short = ReadDeadline::new(start);
            let long = ReadDeadline::new(start + REFRESH);
            let (head, follower) = if expires_head {
                (&short, &long)
            } else {
                (&long, &short)
            };
            let clock = std::cell::Cell::new(start + VALID_FOR - Duration::from_millis(1));
            let result = head.while_both_valid(
                follower,
                || clock.get(),
                || {
                    clock.set(start + VALID_FOR);
                    Ok(())
                },
                || -> Result<()> { panic!("任一许可截止后不能发送前缀") },
            );
            assert!(result.is_err());
            assert!(short.check(start + VALID_FOR).is_err());
            assert!(long.check(start + VALID_FOR).is_ok());
        }
    }

    #[test]
    fn an_expired_or_revoked_read_cannot_be_renewed_by_a_late_reply() {
        let start = Instant::now();
        let lease = ReadDeadline::new(start);
        assert!(lease.check(start).is_ok());
        assert!(lease.renew(start + REFRESH, start + REFRESH));
        let expired = start + REFRESH + VALID_FOR;
        assert!(lease.check(expired).is_err());
        assert!(!lease.renew(expired, expired));

        let lease = ReadDeadline::new(start);
        lease.close();
        assert!(!lease.renew(start + REFRESH, start + REFRESH));
        assert!(
            lease
                .while_valid(
                    || start + REFRESH,
                    || -> Result<()> {
                        panic!("已撤销的读取许可不得发布终帧");
                    }
                )
                .is_err()
        );
    }
}
