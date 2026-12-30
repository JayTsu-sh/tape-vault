//! Opt-in isolated test counters. Only compiled into the test executable.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static RECEIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static RECEIVE_CALLS: AtomicU64 = AtomicU64::new(0);
static READER_BYTES: AtomicU64 = AtomicU64::new(0);
static READER_CALLS: AtomicU64 = AtomicU64::new(0);
static RANGE_ORIGINAL_BYTES: AtomicU64 = AtomicU64::new(0);
static SEND_NS: AtomicU64 = AtomicU64::new(0);
static PREFETCH_SWAP_BYTES: AtomicU64 = AtomicU64::new(0);
static PREFETCH_SWAP_CALLS: AtomicU64 = AtomicU64::new(0);
static RECEIVE_NS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn start() {
    assert!(!ACTIVE.swap(true, Ordering::Relaxed));
    crate::scsi::buffer::audit::begin();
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

// The isolated workload retains each immutable source until version GET.
// Check both the original allocation and the position after lane ordering.
pub(crate) fn verify_range_pages(body: axum::body::Body, source: bytes::Bytes) -> axum::body::Body {
    use futures_util::TryStreamExt;
    if !ACTIVE.load(Ordering::Relaxed) {
        return body;
    }
    let mut offset = 0;
    axum::body::Body::from_stream(body.into_data_stream().inspect_ok(move |page| {
        let end = offset + page.len();
        assert!(
            page.as_ptr() == source[offset..end].as_ptr(),
            "Range page was copied or delivered out of order at offset {offset}"
        );
        RANGE_ORIGINAL_BYTES.fetch_add(page.len() as u64, Ordering::Relaxed);
        offset = end;
    }))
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
    let (start, peak, end) = crate::scsi::buffer::audit::snapshot();
    let reset = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
    let original = reset(&RANGE_ORIGINAL_BYTES);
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
        "range_original_bytes": (original != 0).then_some(original),
        "range_reorder_copy": null, "digest_copy": null, "submit_copy": null,
        "send_channel_elapsed_sum_ns": reset(&SEND_NS),
        "receive_channel_elapsed_sum_ns": reset(&RECEIVE_NS),
        "transfer_start_bytes": start,
        "transfer_peak_bytes": peak,
        "transfer_end_bytes": end,
        "process_lifetime_rss_peak_bytes": rss
    })
}
