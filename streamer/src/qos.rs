//! End-to-end QoS, modelled on RustDesk `video_qos.rs` (algorithm
//! reference only, written from scratch): drive bitrate/fps from the
//! *viewer's* measured lag, cut bitrate first and fps last, raise
//! slowly only after sustained good lag. Changes are applied hot via
//! `Encoder::set_quality` / capture pacing -- the stream never
//! restarts, so gear changes are invisible to the viewer.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QosState {
    pub bitrate_kbps: u32,
    pub fps: u32,
}

pub struct Qos {
    pub state: QosState,
    min_bitrate: u32,
    max_bitrate: u32,
    min_fps: u32,
    max_fps: u32,
    good_streak: u32,
    bad_streak: u32,
    pub manual: bool,
}

/// Lag above this (ms) counts as bad. RustDesk uses 150ms of
/// end-to-end delay; our sample is browser jitter-buffer delay
/// only (capture/encode/network/decode add on top), so react
/// earlier.
pub const LAG_BAD_MS: u32 = 80;
/// Lag below this (ms) counts as good enough to consider raising.
pub const LAG_GOOD_MS: u32 = 40;

impl Qos {
    pub fn new(start_bitrate: u32, start_fps: u32, max_bitrate: u32, max_fps: u32) -> Self {
        Self {
            state: QosState {
                bitrate_kbps: start_bitrate,
                fps: start_fps,
            },
            min_bitrate: 600,
            max_bitrate,
            min_fps: 10,
            max_fps,
            good_streak: 0,
            bad_streak: 0,
            manual: false,
        }
    }

    /// Feed one lag sample (viewer jitter-buffer / frame age, ms).
    /// Returns Some(new state) when a hot adjustment should apply.
    pub fn on_lag(&mut self, lag_ms: u32) -> Option<QosState> {
        if self.manual {
            return None;
        }
        if lag_ms > LAG_BAD_MS {
            self.bad_streak += 1;
            self.good_streak = 0;
            // React immediately on high lag (>120ms), or after 2 moderate samples.
            if lag_ms > 120 || self.bad_streak >= 2 {
                self.bad_streak = 0;
                return self.step_down();
            }
            return None;
        }
        if lag_ms < LAG_GOOD_MS {
            self.good_streak += 1;
            self.bad_streak = 0;
            // Raise very slowly: Intel QSV emits a forced keyframe on every
            // bitrate change, so oscillating wastes latency and bandwidth.
            if self.good_streak >= 30 {
                self.good_streak = 0;
                return self.step_up();
            }
            return None;
        }
        self.good_streak = 0;
        self.bad_streak = 0;
        None
    }

    fn step_down(&mut self) -> Option<QosState> {
        // Bitrate first (RustDesk: fps cuts don't save bytes on a
        // bitrate-controlled encoder), fps only at the floor.
        if self.state.bitrate_kbps > self.min_bitrate {
            self.state.bitrate_kbps =
                ((self.state.bitrate_kbps as f32 * 0.7) as u32).max(self.min_bitrate);
            return Some(self.state);
        }
        if self.state.fps > self.min_fps {
            self.state.fps = (self.state.fps / 2).max(self.min_fps);
            return Some(self.state);
        }
        None
    }

    fn step_up(&mut self) -> Option<QosState> {
        // Restore fps first, then bitrate -- inverse of step_down.
        if self.state.fps < self.max_fps && self.state.bitrate_kbps >= self.max_bitrate / 2 {
            self.state.fps = (self.state.fps * 2).min(self.max_fps);
            return Some(self.state);
        }
        if self.state.bitrate_kbps < self.max_bitrate {
            self.state.bitrate_kbps =
                ((self.state.bitrate_kbps as f32 * 1.15) as u32).min(self.max_bitrate);
            return Some(self.state);
        }
        if self.state.fps < self.max_fps {
            self.state.fps = (self.state.fps * 2).min(self.max_fps);
            return Some(self.state);
        }
        None
    }

    /// Direct set (control channel / tests), clamped.
    /// Optionally switches manual lock (`auto_qos = Some(false)` keeps the preset fixed).
    pub fn set_manual(
        &mut self,
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
    ) -> QosState {
        if let Some(auto) = auto_qos {
            self.manual = !auto;
        }
        if let Some(b) = bitrate_kbps {
            self.state.bitrate_kbps = b.clamp(self.min_bitrate, self.max_bitrate);
        }
        if let Some(f) = fps {
            self.state.fps = f.clamp(self.min_fps, self.max_fps);
        }
        self.good_streak = 0;
        self.bad_streak = 0;
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_lag_cuts_bitrate_first() {
        let mut q = Qos::new(2000, 30, 2500, 60);
        assert!(q.on_lag(100).is_none());
        let s = q.on_lag(100).unwrap();
        assert_eq!(s.bitrate_kbps, 1400);
        assert_eq!(s.fps, 30);
        // High lag (>120ms) cuts immediately on first sample.
        let s2 = q.on_lag(180).unwrap();
        assert_eq!(s2.bitrate_kbps, 980);
    }

    #[test]
    fn fps_only_at_bitrate_floor() {
        let mut q = Qos::new(600, 30, 2500, 60);
        let s = q.on_lag(500).unwrap();
        assert_eq!(s.fps, 15);
    }

    #[test]
    fn good_lag_raises_slowly() {
        let mut q = Qos::new(800, 15, 2500, 60);
        for _ in 0..29 {
            assert!(q.on_lag(30).is_none());
        }
        assert!(q.on_lag(30).is_some());
    }

    #[test]
    fn set_clamps() {
        let mut q = Qos::new(800, 15, 2500, 60);
        let s = q.set_manual(Some(99999), Some(999), Some(false));
        assert_eq!(s.bitrate_kbps, 2500);
        assert_eq!(s.fps, 60);
        assert!(q.manual);
        assert!(q.on_lag(500).is_none());
    }
}
