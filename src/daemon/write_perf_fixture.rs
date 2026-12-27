//! Opt-in isolated test counters. Only compiled into the test executable.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static RECEIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static RECEIVE_CALLS: AtomicU64 = AtomicU64::new(0);
static READER_BYTES: AtomicU64 = AtomicU64::new(0);
static READER_CALLS: AtomicU64 = AtomicU64::new(0);
static SEND_NS: AtomicU64 = AtomicU64::new(0);
static PREFETCH_SWAP_BYTES: AtomicU64 = AtomicU64::new(0);
static PREFETCH_SWAP_CALLS: AtomicU64 = AtomicU64::new(0);
static RECEIVE_NS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn start() {
    assert!(!ACTIVE.swap(true, Ordering::Relaxed));
}

pub(crate) fn copy(bytes: usize, receive: bool) {
    if ACTIVE.load(Ordering::Relaxed) {
        let (bytes_counter, calls_counter) = if receive {
            (&RECEIVE_BYTES, &RECEIVE_CALLS)
        } else {
            (&READER_BYTES, &READER_CALLS)
        };
        bytes_counter.fetch_add(bytes as u64, Ordering::Relaxed);
        calls_counter.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn channel_time(elapsed: std::time::Duration, send: bool) {
    if ACTIVE.load(Ordering::Relaxed) {
        let counter = if send { &SEND_NS } else { &RECEIVE_NS };
        counter.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }
}

pub(crate) fn prefetch_swap(bytes: usize) {
    if ACTIVE.load(Ordering::Relaxed) {
        PREFETCH_SWAP_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
        PREFETCH_SWAP_CALLS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn finish() -> serde_json::Value {
    assert!(ACTIVE.swap(false, Ordering::Relaxed));
    let reset = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
    let rss = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("VmHWM:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
                    .map(|kb| kb * 1024)
            })
        });
    serde_json::json!({
        "receive_overflow_copy": {"bytes": reset(&RECEIVE_BYTES), "calls": reset(&RECEIVE_CALLS)},
        "direct_reader_copy": {"bytes": reset(&READER_BYTES), "calls": reset(&READER_CALLS)},
        "prefetch_swap": {"bytes": reset(&PREFETCH_SWAP_BYTES), "calls": reset(&PREFETCH_SWAP_CALLS)},
        "range_reorder_copy": null, "digest_copy": null, "submit_copy": null,
        "send_channel_elapsed_sum_ns": reset(&SEND_NS),
        "receive_channel_elapsed_sum_ns": reset(&RECEIVE_NS),
        "process_lifetime_rss_peak_bytes": rss
    })
}
