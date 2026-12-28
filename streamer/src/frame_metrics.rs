//! Process-local frame pipeline latency ring buffer (Stage 0 measurement only).
//!
//! Uses only the local monotonic clock (`std::time::Duration` from `Instant::elapsed()`).
//! Strictly bounded memory, zero external dependencies, never alters QoS/encoding behavior.

use std::time::Duration;

#[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
pub(crate) const DEFAULT_WINDOW_CAPACITY: usize = 256;

#[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
pub(crate) const DEFAULT_SAMPLE_STRIDE: u64 = 1;

/// Summary percentiles for one local pipeline stage, expressed in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct StageStats {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub n: usize,
}

impl StageStats {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(crate) fn to_json(self) -> serde_json::Value {
        serde_json::json!({
            "p50": self.p50_ms,
            "p95": self.p95_ms,
            "n": self.n,
        })
    }
}

/// Fixed-capacity ring buffer storing microsecond durations as `u32` (max ~71.5 min).
#[derive(Debug, Clone)]
pub(crate) struct DurationRing {
    buf: Vec<u32>,
    cap: usize,
    next: usize,
    len: usize,
    sample_stride: u64,
    seen: u64,
    skipped: u64,
}

impl DurationRing {
    pub(crate) fn new(capacity: usize, sample_stride: u64) -> Self {
        let cap = capacity.max(1);
        let stride = sample_stride.max(1);
        Self {
            buf: Vec::with_capacity(cap),
            cap,
            next: 0,
            len: 0,
            sample_stride: stride,
            seen: 0,
            skipped: 0,
        }
    }

    pub(crate) fn record(&mut self, dur: Duration) {
        let idx = self.seen;
        self.seen = self.seen.saturating_add(1);
        if self.sample_stride > 1 && idx % self.sample_stride != 0 {
            self.skipped = self.skipped.saturating_add(1);
            return;
        }
        let micros = dur.as_micros().min(u32::MAX as u128) as u32;
        if self.buf.len() < self.cap {
            self.buf.push(micros);
            self.len = self.buf.len();
            self.next = if self.len == self.cap { 0 } else { self.len };
        } else {
            self.buf[self.next] = micros;
            self.next = (self.next + 1) % self.cap;
            self.len = self.cap;
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn skipped(&self) -> u64 {
        self.skipped
    }

    pub(crate) fn stats(&self) -> Option<StageStats> {
        if self.len == 0 {
            return None;
        }
        let mut sorted = self.buf[..self.len].to_vec();
        sorted.sort_unstable();
        let p50_us = percentile_nearest_rank(&sorted, 50)?;
        let p95_us = percentile_nearest_rank(&sorted, 95)?;
        Some(StageStats {
            p50_ms: round_2dp(p50_us as f64 / 1000.0),
            p95_ms: round_2dp(p95_us as f64 / 1000.0),
            n: self.len,
        })
    }
}

/// Nearest-rank percentile on a non-empty ascending slice.
pub(crate) fn percentile_nearest_rank(sorted: &[u32], p: u8) -> Option<u32> {
    if sorted.is_empty() {
        return None;
    }
    let clamped = p.min(100) as usize;
    let rank = ((sorted.len() - 1) * clamped) / 100;
    Some(sorted[rank])
}

#[inline]
fn round_2dp(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Aggregated per-stage timing collector for one streaming session.
#[derive(Debug, Clone)]
pub(crate) struct FrameMetrics {
    pub capacity: usize,
    pub sample_stride: u64,
    pub capture: DurationRing,
    pub encode: DurationRing,
    pub queue_wait: DurationRing,
    pub send: DurationRing,
    pub sender_total: DurationRing,
}

impl Default for FrameMetrics {
    fn default() -> Self {
        Self::new(DEFAULT_WINDOW_CAPACITY, DEFAULT_SAMPLE_STRIDE)
    }
}

impl FrameMetrics {
    pub(crate) fn new(capacity: usize, sample_stride: u64) -> Self {
        Self {
            capacity: capacity.max(1),
            sample_stride: sample_stride.max(1),
            capture: DurationRing::new(capacity, sample_stride),
            encode: DurationRing::new(capacity, sample_stride),
            queue_wait: DurationRing::new(capacity, sample_stride),
            send: DurationRing::new(capacity, sample_stride),
            sender_total: DurationRing::new(capacity, sample_stride),
        }
    }

    pub(crate) fn record_capture(&mut self, dur: Duration) {
        self.capture.record(dur);
    }

    pub(crate) fn record_encode(&mut self, dur: Duration) {
        self.encode.record(dur);
    }

    #[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub(crate) fn record_queue_wait(&mut self, dur: Duration) {
        self.queue_wait.record(dur);
    }

    #[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub(crate) fn record_send(&mut self, dur: Duration) {
        self.send.record(dur);
    }

    #[cfg_attr(not(any(test, target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub(crate) fn record_sender_total(&mut self, dur: Duration) {
        self.sender_total.record(dur);
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(crate) fn snapshot_json_with_queue(
        &self,
        external_queue_wait: Option<StageStats>,
    ) -> serde_json::Value {
        let queue = external_queue_wait.or_else(|| self.queue_wait.stats());
        serde_json::json!({
            "clock": "sender_monotonic",
            "sample_stride": self.sample_stride,
            "window_capacity": self.capacity,
            "capture_ms": self.capture.stats().map(StageStats::to_json),
            "encode_ms": self.encode.stats().map(StageStats::to_json),
            "queue_wait_ms": queue.map(StageStats::to_json),
            "send_ms": self.send.stats().map(StageStats::to_json),
            "sender_total_ms": self.sender_total.stats().map(StageStats::to_json),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_ring_returns_none() {
        let ring = DurationRing::new(16, 1);
        assert_eq!(ring.len(), 0);
        assert!(ring.stats().is_none());
        assert_eq!(percentile_nearest_rank(&[], 50), None);
    }

    #[test]
    fn zero_duration_is_recorded_as_zero_not_none() {
        let mut ring = DurationRing::new(4, 1);
        ring.record(Duration::ZERO);
        let s = ring.stats().expect("stats must exist");
        assert_eq!(s.n, 1);
        assert_eq!(s.p50_ms, 0.0);
        assert_eq!(s.p95_ms, 0.0);
    }

    #[test]
    fn computes_p50_and_p95_on_unsorted_samples() {
        let mut ring = DurationRing::new(16, 1);
        // 1..=10 ms in scrambled order
        for ms in [9, 2, 7, 1, 10, 4, 6, 3, 8, 5] {
            ring.record(Duration::from_millis(ms));
        }
        let s = ring.stats().unwrap();
        assert_eq!(s.n, 10);
        // sorted indices 0..=9: (9*50)/100 = 4 -> 5ms; (9*95)/100 = 8 -> 9ms
        assert_eq!(s.p50_ms, 5.0);
        assert_eq!(s.p95_ms, 9.0);
    }

    #[test]
    fn ring_wraps_around_and_evicts_oldest() {
        let mut ring = DurationRing::new(4, 1);
        for ms in [100, 200, 300, 400] {
            ring.record(Duration::from_millis(ms));
        }
        // Overwrite oldest two entries (100, 200) with 5, 6
        ring.record(Duration::from_millis(5));
        ring.record(Duration::from_millis(6));
        assert_eq!(ring.len(), 4);
        let s = ring.stats().unwrap();
        // Remaining set sorted: [5, 6, 300, 400]
        assert_eq!(s.n, 4);
        assert_eq!(s.p50_ms, 6.0);
        assert_eq!(s.p95_ms, 300.0);
    }

    #[test]
    fn sampling_stride_records_every_nth_sample() {
        let mut ring = DurationRing::new(8, 3);
        for ms in 1..=7 {
            ring.record(Duration::from_millis(ms));
        }
        // indices 0, 3, 6 recorded -> 1ms, 4ms, 7ms
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.skipped(), 4);
        let s = ring.stats().unwrap();
        assert_eq!(s.p50_ms, 4.0);
    }

    #[test]
    fn clamps_huge_duration_without_overflow() {
        let mut ring = DurationRing::new(2, 1);
        ring.record(Duration::from_secs(100_000));
        let s = ring.stats().unwrap();
        assert_eq!(s.n, 1);
        assert!(s.p50_ms > 4_000_000.0);
    }
}
