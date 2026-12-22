//! Process-local queue samples. No target settings or wire metrics.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::TrySendError;
use std::time::Duration;

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) const LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Check readiness before swapping so a lone request during cooldown is retained.
pub(crate) fn take_keyframe_request(flag: &AtomicBool, ready: bool) -> bool {
    ready && flag.swap(false, Ordering::Relaxed)
}

/// Count only overflow while the peer is active, not channel shutdown.
pub(crate) fn note_failed_send<T>(
    error: TrySendError<T>,
    connected: bool,
    overflow: &AtomicU64,
    keyframe: &AtomicBool,
) {
    if !connected {
        return;
    }
    if matches!(error, TrySendError::Full(_)) {
        overflow.fetch_add(1, Ordering::Relaxed);
    }
    // Retain the existing keyframe request on an active failed send.
    keyframe.store(true, Ordering::Relaxed);
}

#[derive(Default)]
pub(crate) struct QueueWindow {
    samples: u64,
    max_wait: Option<Duration>,
    peak_load: usize,
    overflow: u64,
}

impl QueueWindow {
    pub(crate) fn record_wait(&mut self, wait: Duration) {
        self.samples += 1;
        self.max_wait = Some(self.max_wait.map_or(wait, |old| old.max(wait)));
    }

    pub(crate) fn record_load(&mut self, load: usize) {
        self.peak_load = self.peak_load.max(load);
    }

    pub(crate) fn record_drops(&mut self, count: u64) {
        self.overflow += count;
    }

    pub(crate) fn summary(&self, stage: &str, load_name: &str, capacity: usize) -> Option<String> {
        if self.samples == 0 && self.overflow == 0 {
            return None;
        }
        let wait = self
            .max_wait
            .map_or_else(|| "unknown".to_owned(), |v| v.as_micros().to_string());
        let load = if self.samples > 0 {
            self.peak_load.to_string()
        } else {
            "unknown".to_owned()
        };
        Some(format!(
            "video_queue stage={stage} capacity={capacity} samples={} wait_peak_us={wait} {load_name}={load} overflow_drops={}",
            self.samples, self.overflow
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_measured_peak_and_window_drop_count() {
        let mut window = QueueWindow::default();
        assert!(window.summary("mac_encoded", "pop_depth_peak", 8).is_none());
        window.record_wait(Duration::from_micros(430));
        window.record_load(3);
        window.record_wait(Duration::from_millis(12));
        window.record_load(2);
        window.record_drops(2);
        window.record_drops(1);
        assert_eq!(
            std::mem::take(&mut window).summary("mac_encoded", "pop_depth_peak", 8).unwrap(),
            "video_queue stage=mac_encoded capacity=8 samples=2 wait_peak_us=12000 pop_depth_peak=3 overflow_drops=3"
        );
        assert!(window.summary("mac_encoded", "pop_depth_peak", 8).is_none());
    }

    #[test]
    fn overflow_without_a_dequeue_keeps_age_and_load_unknown() {
        let mut window = QueueWindow::default();
        window.record_drops(4);
        assert_eq!(
            window.summary("p2p", "drain_batch_peak", 8).unwrap(),
            "video_queue stage=p2p capacity=8 samples=0 wait_peak_us=unknown drain_batch_peak=unknown overflow_drops=4"
        );
    }

    #[test]
    fn zero_wait_is_a_measurement_not_unknown() {
        let mut window = QueueWindow::default();
        window.record_wait(Duration::ZERO);
        window.record_load(1);
        assert!(window.summary("p2p", "drain_batch_peak", 8).unwrap().contains("wait_peak_us=0"));
    }

    #[test]
    fn real_channel_full_is_counted_but_shutdown_and_inactive_full_are_not() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let overflow = AtomicU64::new(0);
        let flag = AtomicBool::new(false);
        tx.try_send(1).unwrap();
        note_failed_send(tx.try_send(2).unwrap_err(), false, &overflow, &flag);
        assert!(!take_keyframe_request(&flag, true));
        note_failed_send(tx.try_send(3).unwrap_err(), true, &overflow, &flag);
        assert!(take_keyframe_request(&flag, true));
        assert_eq!(rx.recv().unwrap(), 1);
        drop(rx);
        note_failed_send(tx.try_send(4).unwrap_err(), true, &overflow, &flag);
        assert_eq!(overflow.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_single_request_is_not_consumed_during_cooldown() {
        let flag = AtomicBool::new(false);
        assert!(!take_keyframe_request(&flag, true));
        flag.store(true, Ordering::Relaxed);
        assert!(!take_keyframe_request(&flag, false));
        assert!(!take_keyframe_request(&flag, false));
        assert!(take_keyframe_request(&flag, true));
        assert!(!take_keyframe_request(&flag, true));
    }
}
