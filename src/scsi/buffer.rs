//! 页对齐的用户缓冲区；只调整 Vec 内的切片，不引入裸指针所有权。

const ALIGNMENT: usize = 4096;

pub(crate) struct TransferBuffer {
    storage: Vec<u8>,
    start: usize,
    len: usize,
}

impl TransferBuffer {
    pub(crate) fn new(len: usize) -> Self {
        Self::try_new(len).expect("无法分配传输缓冲区")
    }

    pub(crate) const fn storage_bytes(len: usize) -> usize {
        len.saturating_add(ALIGNMENT - 1)
    }

    pub(crate) fn try_new(len: usize) -> Result<Self, std::collections::TryReserveError> {
        let capacity = Self::storage_bytes(len);
        let mut storage = Vec::new();
        #[cfg(not(all(test, feature = "hardware-fault-tests")))]
        storage.try_reserve_exact(capacity)?;
        #[cfg(all(test, feature = "hardware-fault-tests"))]
        audit::reserve(&mut storage, capacity)?;
        storage.resize(capacity, 0);
        let start = (storage.as_ptr() as usize).wrapping_neg() & (ALIGNMENT - 1);
        Ok(Self {
            storage,
            start,
            len,
        })
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.storage[self.start..self.start + self.len]
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.storage[self.start..self.start + self.len]
    }
}

#[cfg(feature = "fdb")]
impl AsRef<[u8]> for TransferBuffer {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

// One process per sample. Count live backing allocations, including
// alignment and buffers already present when the measurement starts.
#[cfg(all(test, feature = "hardware-fault-tests"))]
pub(crate) mod audit {
    use super::TransferBuffer;
    use std::sync::Mutex;

    struct Usage {
        live: usize,
        start: usize,
        peak: usize,
    }

    static USAGE: Mutex<Usage> = Mutex::new(Usage {
        live: 0,
        start: 0,
        peak: 0,
    });

    // Serialize the allocation itself with accounting. Keep buffer
    // initialization and all I/O outside this test-only lock.
    pub(super) fn reserve(
        storage: &mut Vec<u8>,
        capacity: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        let mut usage = USAGE.lock().unwrap();
        storage.try_reserve_exact(capacity)?;
        usage.live += storage.capacity();
        usage.peak = usage.peak.max(usage.live);
        Ok(())
    }

    impl Drop for TransferBuffer {
        fn drop(&mut self) {
            let mut usage = USAGE.lock().unwrap();
            let capacity = self.storage.capacity();
            drop(std::mem::take(&mut self.storage));
            usage.live -= capacity;
        }
    }

    pub(crate) fn begin() {
        let mut usage = USAGE.lock().unwrap();
        usage.start = usage.live;
        usage.peak = usage.live;
    }

    pub(crate) fn snapshot() -> (usize, usize, usize) {
        let usage = USAGE.lock().unwrap();
        (usage.start, usage.peak, usage.live)
    }

    #[test]
    #[ignore = "isolated process, transfer capacity counters"]
    fn transfer_peak_includes_existing_buffers_and_resets_between_windows() {
        let first = TransferBuffer::new(512 << 10);
        let first_capacity = first.storage.capacity();
        begin();
        assert!(TransferBuffer::try_new(usize::MAX).is_err());
        assert_eq!(snapshot(), (first_capacity, first_capacity, first_capacity));
        let second = TransferBuffer::new(8 << 20);
        let second_capacity = second.storage.capacity();
        let moved = first;
        let combined = first_capacity + second_capacity;
        assert_eq!(snapshot(), (first_capacity, combined, combined));
        drop(second);
        assert_eq!(snapshot(), (first_capacity, combined, first_capacity));
        begin();
        drop(moved);
        assert_eq!(snapshot(), (first_capacity, first_capacity, 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_transfer_buffers_preserve_length_and_last_byte() {
        for len in [0, 1, 511, 512, 4096, 524288, 524289] {
            let mut buffer = TransferBuffer::new(len);
            let bytes = buffer.as_mut_slice();
            assert_eq!(bytes.len(), len);
            assert_eq!(bytes.as_ptr() as usize % ALIGNMENT, 0);
            if let Some(last) = bytes.last_mut() {
                *last = 0x5a;
                assert_eq!(buffer.as_mut_slice()[len - 1], 0x5a);
            }
        }
    }
}
