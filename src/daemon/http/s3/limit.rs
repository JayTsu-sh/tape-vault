//! One admission budget per S3 listener. The existing owned permit stays
//! attached to the response or forwarded operation until it is dropped.
use super::super::MAX_CONNECTIONS;
use std::io;
use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub struct RequestLimit {
    limit: Mutex<usize>,
    permits: Arc<Semaphore>,
}

impl Default for RequestLimit {
    fn default() -> Self {
        Self {
            limit: Mutex::new(Self::DEFAULT),
            permits: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        }
    }
}

impl RequestLimit {
    pub const DEFAULT: usize = 8;

    pub fn current(&self) -> usize {
        *self.limit.lock().unwrap()
    }

    pub fn set(&self, value: usize) -> io::Result<usize> {
        if !(1..=MAX_CONNECTIONS).contains(&value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "S3 在途请求上限须为 1 到 256",
            ));
        }
        Ok(std::mem::replace(&mut *self.limit.lock().unwrap(), value))
    }

    pub(super) fn acquire(&self) -> Option<OwnedSemaphorePermit> {
        // Serialize the check and acquisition with other admissions and reloads.
        // Concurrent releases can only increase availability. Shrinking does not
        // revoke existing permits or create a second pool of slots.
        let limit = self.limit.lock().unwrap();
        if MAX_CONNECTIONS - self.permits.available_permits() >= *limit {
            return None;
        }
        self.permits.clone().try_acquire_owned().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
