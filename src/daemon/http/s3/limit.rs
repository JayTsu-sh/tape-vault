//! One admission budget per S3 listener. The existing owned permit stays
//! attached to the response or forwarded operation until it is dropped.
use super::super::MAX_CONNECTIONS;
use std::io;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Duration, Instant, timeout_at};

pub struct RequestLimit {
    capacity: Mutex<Capacity>,
    permits: Arc<Semaphore>,
    waiting: Semaphore,
    turn: tokio::sync::Mutex<()>,
}

struct Capacity {
    limit: usize,
    // Shrinking cannot revoke an outstanding permit. Retire any excess
    // as it comes back, before admitting another request.
    issued: usize,
}

impl Capacity {
    fn acquire(&mut self, permits: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
        if self.issued > self.limit {
            self.issued -= permits.forget_permits(self.issued - self.limit);
            if self.issued > self.limit {
                return None;
            }
        }
        permits.clone().try_acquire_owned().ok()
    }
}

impl Default for RequestLimit {
    fn default() -> Self {
        Self {
            capacity: Mutex::new(Capacity {
                limit: Self::DEFAULT,
                issued: Self::DEFAULT,
            }),
            permits: Arc::new(Semaphore::new(Self::DEFAULT)),
            waiting: Semaphore::new(MAX_CONNECTIONS),
            turn: tokio::sync::Mutex::new(()),
        }
    }
}

impl RequestLimit {
    pub const DEFAULT: usize = 8;

    pub fn current(&self) -> usize {
        self.capacity.lock().unwrap().limit
    }

    pub fn set(&self, value: usize) -> io::Result<usize> {
        if !(1..=MAX_CONNECTIONS).contains(&value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "S3 在途请求上限须为 1 到 256",
            ));
        }
        let mut capacity = self.capacity.lock().unwrap();
        if value > capacity.issued {
            self.permits.add_permits(value - capacity.issued);
            capacity.issued = value;
        }
        Ok(std::mem::replace(&mut capacity.limit, value))
    }

    pub(super) fn acquire(&self) -> Option<OwnedSemaphorePermit> {
        self.capacity.lock().unwrap().acquire(&self.permits)
    }

    pub(super) async fn acquire_put(&self) -> Option<OwnedSemaphorePermit> {
        let _queued = {
            let mut capacity = self.capacity.lock().unwrap();
            let waiting = MAX_CONNECTIONS - self.waiting.available_permits();
            if waiting == 0
                && let Some(permit) = capacity.acquire(&self.permits)
            {
                return Some(permit);
            }
            if waiting >= capacity.limit {
                return None;
            }
            self.waiting.try_acquire().ok()?
        };
        let deadline = Instant::now() + Duration::from_millis(100);
        // Only the FIFO head can claim a slot. Dropping this future cancels
        // both waits and returns any slot granted before its next poll.
        let _turn = timeout_at(deadline, self.turn.lock()).await.ok()?;
        loop {
            let permit = timeout_at(deadline, self.permits.clone().acquire_owned())
                .await
                .ok()?
                .ok()?;
            let mut capacity = self.capacity.lock().unwrap();
            // timeout_at may return a ready permit even after the timer fired.
            if Instant::now() >= deadline {
                return None;
            }
            if capacity.issued == capacity.limit {
                return Some(permit);
            }
            permit.forget();
            capacity.issued -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    #[tokio::test]
    async fn expired_put_cannot_claim_a_concurrent_release() {
        let gate = RequestLimit::default();
        gate.set(1).unwrap();
        let active = gate.acquire().unwrap();
        let mut put = Box::pin(gate.acquire_put());
        assert!(put.as_mut().now_or_never().is_none());
        // Both timer and permit are ready before the waiter is polled again.
        tokio::time::sleep(Duration::from_millis(105)).await;
        drop(active);
        assert!(put.await.is_none());
        let _next = gate.acquire_put().await.unwrap();
        assert!(gate.acquire().is_none());
    }

    #[tokio::test]
    async fn reload_wakes_only_the_oldest_put_and_preserves_the_new_limit() {
        let gate = RequestLimit::default();
        gate.set(2).unwrap();
        let a = gate.acquire().unwrap();
        let b = gate.acquire().unwrap();
        let mut first = Box::pin(gate.acquire_put());
        let mut second = Box::pin(gate.acquire_put());
        assert!(first.as_mut().now_or_never().is_none());
        assert!(second.as_mut().now_or_never().is_none());
        gate.set(3).unwrap();
        assert!(second.as_mut().now_or_never().is_none());
        let admitted = first.await.expect("扩容后无需等待旧请求完成");
        gate.set(1).unwrap();
        drop(a);
        drop(b);
        assert!(second.as_mut().now_or_never().is_none());
        assert!(gate.acquire().is_none());
        drop(admitted);
        drop(second); // The client cancelled after wakeup but before dispatch.
        let _only = gate.acquire().unwrap();
        assert!(gate.acquire().is_none());
    }

    #[test]
    fn cloned_routers_share_default_slots_until_response_drop() {
        let gate = Arc::new(RequestLimit::default());
        assert_eq!(gate.current(), 8);
        let other = gate.clone();
        let mut requests: Vec<_> = (0..RequestLimit::DEFAULT)
            .map(|_| gate.acquire().unwrap())
            .collect();
        let body = crate::daemon::http::with_permit(
            axum::body::Body::from("slow"),
            requests.pop().unwrap(),
        );
        assert!(other.acquire().is_none());
        drop(body);
        let _last = other.acquire().unwrap();
        assert!(gate.acquire().is_none());
    }

    #[test]
    fn maximum_limit_is_bounded() {
        let gate = RequestLimit::default();
        gate.set(256).unwrap();
        let permits: Vec<_> = (0..256).map(|_| gate.acquire().unwrap()).collect();
        assert!(gate.acquire().is_none());
        drop(permits);
        gate.set(1).unwrap();
        let _permit = gate.acquire().unwrap();
        assert!(gate.acquire().is_none());
    }

    #[test]
    fn lowering_drains_inflight_and_raising_keeps_the_same_permits() {
        let gate = RequestLimit::default();
        gate.set(2).unwrap();
        let a = gate.acquire().unwrap();
        let b = gate.acquire().unwrap();
        assert!(gate.acquire().is_none());
        gate.set(1).unwrap();
        drop(a);
        assert!(gate.acquire().is_none());
        assert!(gate.set(0).is_err());
        assert!(gate.set(257).is_err());
        assert_eq!(gate.current(), 1);
        gate.set(3).unwrap();
        let _c = gate.acquire().unwrap();
        let _d = gate.acquire().unwrap();
        assert!(gate.acquire().is_none());
        drop(b);
        assert!(gate.acquire().is_some());
    }
}
