//! One admission budget per S3 listener. The existing owned permit stays
//! attached to the response or forwarded operation until it is dropped.
use super::super::MAX_CONNECTIONS;
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{Duration, Instant, timeout_at};

pub struct RequestLimit {
    capacity: Mutex<Capacity>,
    permits: Arc<Semaphore>,
}

struct Capacity {
    limit: usize,
    // Shrinking cannot revoke an outstanding permit. Retire any excess
    // as it comes back, before admitting another request.
    issued: usize,
    waiting: VecDeque<Arc<Notify>>,
}

// Registration reserves one queue place and establishes its FIFO position
// together. Cancellation, timeout and successful dispatch all remove it.
struct WaitingPut<'a> {
    capacity: &'a Mutex<Capacity>,
    turn: Arc<Notify>,
}

impl Drop for WaitingPut<'_> {
    fn drop(&mut self) {
        let next = {
            let mut capacity = self.capacity.lock().unwrap();
            let queue = &mut capacity.waiting;
            let Some(index) = queue.iter().position(|turn| Arc::ptr_eq(turn, &self.turn)) else {
                return;
            };
            queue.remove(index);
            if index != 0 {
                return;
            }
            queue.front().cloned()
        };
        if let Some(next) = next {
            // notify_one also remembers the turn if its task has not yet polled.
            next.notify_one();
        }
    }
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
                waiting: VecDeque::new(),
            }),
            permits: Arc::new(Semaphore::new(Self::DEFAULT)),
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
        let deadline = Instant::now() + Duration::from_millis(100);
        let (queued, first) = {
            let mut capacity = self.capacity.lock().unwrap();
            if Instant::now() >= deadline {
                return None;
            }
            let waiting = capacity.waiting.len();
            if waiting == 0
                && let Some(permit) = capacity.acquire(&self.permits)
            {
                return Some(permit);
            }
            // Leave at least one connection for non-waiting requests.
            // During shrink, include outstanding permits above the new limit.
            if waiting >= capacity.limit || capacity.issued + waiting >= MAX_CONNECTIONS - 1 {
                return None;
            }
            let queued = WaitingPut {
                capacity: &self.capacity,
                turn: Arc::new(Notify::new()),
            };
            capacity.waiting.push_back(queued.turn.clone());
            (queued, waiting == 0)
        };
        if !first {
            timeout_at(deadline, queued.turn.notified()).await.ok()?;
        }
        // Only the FIFO head waits for a permit. Dropping the acquire future
        // also returns a permit granted before its next poll.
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
    async fn waiting_puts_leave_room_for_other_http_requests() {
        for (active, queued) in [(8, 8), (128, 127), (254, 1), (255, 0), (256, 0)] {
            let gate = RequestLimit::default();
            gate.set(active).unwrap();
            let permits: Vec<_> = (0..active).map(|_| gate.acquire().unwrap()).collect();
            let mut waiters = Vec::new();
            for _ in 0..queued {
                let mut put = Box::pin(gate.acquire_put());
                assert!(put.as_mut().now_or_never().is_none());
                waiters.push(put);
            }
            assert!(
                matches!(gate.acquire_put().now_or_never(), Some(None)),
                "limit {active}"
            );
            drop(waiters);
            drop(permits);
            assert!(gate.acquire().is_some());
        }
    }

    #[tokio::test]
    async fn cancelling_a_middle_waiter_and_woken_head_preserves_fifo() {
        let gate = RequestLimit::default();
        gate.set(3).unwrap();
        let active = gate.acquire().unwrap();
        let _others = [gate.acquire().unwrap(), gate.acquire().unwrap()];
        let mut first = Box::pin(gate.acquire_put());
        let mut middle = Box::pin(gate.acquire_put());
        let mut third = Box::pin(gate.acquire_put());
        assert!(first.as_mut().now_or_never().is_none());
        assert!(middle.as_mut().now_or_never().is_none());
        assert!(third.as_mut().now_or_never().is_none());
        drop(middle);
        let mut last = Box::pin(gate.acquire_put());
        assert!(last.as_mut().now_or_never().is_none());
        drop(active);
        drop(first);
        assert!(last.as_mut().now_or_never().is_none());
        let admitted = third.await.unwrap();
        assert!(gate.acquire().is_none());
        drop(admitted);
        drop(last.await.unwrap());
        assert!(gate.acquire().is_some());
    }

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
