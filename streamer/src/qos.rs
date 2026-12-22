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
    manual_max_bitrate: u32,
    min_fps: u32,
    max_fps: u32,
    good_streak: u32,
    bad_streak: u32,
    pub manual: bool,
}

/// Hard safety ceiling for user-requested manual locked presets (40 Mbps).
/// Allows "Original / Ultra" P2P sessions on 2.5K/4K/Retina screens to exceed
/// legacy agent `--max-bitrate-kbps 12000` without breaking auto-QoS bounds.
pub const MANUAL_MAX_BITRATE_KBPS: u32 = 40_000;

/// Lag above this (ms) counts as bad. RustDesk uses 150ms of
/// end-to-end delay; our sample is browser jitter-buffer delay
/// only (capture/encode/network/decode add on top), so react
/// earlier.
pub const LAG_BAD_MS: u32 = 80;
/// Lag above this (ms) triggers an immediate single-sample step-down.
pub const LAG_SEVERE_MS: u32 = 150;
/// Lag below this (ms) counts as good enough to consider raising.
pub const LAG_GOOD_MS: u32 = 40;
/// Consecutive good samples required before raising bitrate/fps (~10s at 1Hz).
pub const GOOD_STREAK_UP: u32 = 10;
/// Consecutive moderate bad samples required before stepping down (~3s at 1Hz).
pub const BAD_STREAK_DOWN: u32 = 3;

impl Qos {
    pub fn new(start_bitrate: u32, start_fps: u32, max_bitrate: u32, max_fps: u32) -> Self {
        let manual_max_bitrate = max_bitrate.max(MANUAL_MAX_BITRATE_KBPS);
        Self {
            state: QosState {
                bitrate_kbps: start_bitrate,
                fps: start_fps,
            },
            min_bitrate: 600,
            max_bitrate,
            manual_max_bitrate,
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
            // React immediately on severe lag (>150ms), or after 3 moderate samples
            // to avoid false downgrades from brief Wi-Fi micro-jitter.
            if lag_ms > LAG_SEVERE_MS || self.bad_streak >= BAD_STREAK_DOWN {
                self.bad_streak = 0;
                return self.step_down();
            }
            return None;
        }
        if lag_ms < LAG_GOOD_MS {
            self.good_streak += 1;
            self.bad_streak = 0;
            // Raise steadily (~10s per step) so a transient dip recovers within ~1min
            // instead of staying stuck at low bitrate, while avoiding QSV IDR thrash.
            if self.good_streak >= GOOD_STREAK_UP {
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
                ((self.state.bitrate_kbps as f32 * 0.75) as u32).max(self.min_bitrate);
            return Some(self.state);
        }
        if self.state.fps > self.min_fps {
            self.state.fps = (self.state.fps / 2).max(self.min_fps);
            return Some(self.state);
        }
        None
    }

    fn step_up(&mut self) -> Option<QosState> {
        // Restore fps first once bitrate has room, then grow bitrate steadily.
        if self.state.fps < self.max_fps && self.state.bitrate_kbps >= self.max_bitrate / 2 {
            self.state.fps = (self.state.fps * 2).min(self.max_fps);
            return Some(self.state);
        }
        if self.state.bitrate_kbps < self.max_bitrate {
            let grown = ((self.state.bitrate_kbps as f32 * 1.25) as u32)
                .max(self.state.bitrate_kbps.saturating_add(200));
            self.state.bitrate_kbps = grown.min(self.max_bitrate);
            return Some(self.state);
        }
        if self.state.fps < self.max_fps {
            self.state.fps = (self.state.fps * 2).min(self.max_fps);
            return Some(self.state);
        }
        None
    }

    /// Direct set (control channel / tests), clamped.
    /// Optionally switches manual lock (`auto_qos = Some(false)` keeps the preset fixed
    /// and permits manual bitrates up to `manual_max_bitrate`).
    pub fn set_manual(
        &mut self,
        bitrate_kbps: Option<u32>,
        fps: Option<u32>,
        auto_qos: Option<bool>,
    ) -> QosState {
        if let Some(auto) = auto_qos {
            self.manual = !auto;
        }
        let ceiling = if self.manual {
            self.manual_max_bitrate
        } else {
            self.max_bitrate
        };
        if let Some(b) = bitrate_kbps {
            self.state.bitrate_kbps = b.clamp(self.min_bitrate, ceiling);
        } else if !self.manual && self.state.bitrate_kbps > self.max_bitrate {
            self.state.bitrate_kbps = self.max_bitrate;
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
        // Moderate lag (>80ms) requires 3 consecutive samples before cutting.
        assert!(q.on_lag(100).is_none());
        assert!(q.on_lag(100).is_none());
        let s = q.on_lag(100).unwrap();
        assert_eq!(s.bitrate_kbps, 1500);
        assert_eq!(s.fps, 30);
        // Severe lag (>150ms) cuts immediately on first sample.
        let s2 = q.on_lag(180).unwrap();
        assert_eq!(s2.bitrate_kbps, 1125);
    }

    #[test]
    fn fps_only_at_bitrate_floor() {
        let mut q = Qos::new(600, 30, 2500, 60);
        let s = q.on_lag(500).unwrap();
        assert_eq!(s.fps, 15);
    }

    #[test]
    fn good_lag_recovers_steadily() {
        let mut q = Qos::new(800, 15, 2500, 60);
        for _ in 0..(GOOD_STREAK_UP - 1) {
            assert!(q.on_lag(30).is_none());
        }
        let s = q.on_lag(30).unwrap();
        assert_eq!(s.bitrate_kbps, 1000);
    }

    #[test]
    fn manual_unlocks_above_legacy_12m_auto_cap() {
        let mut q = Qos::new(2500, 30, 12000, 60);
        // Manual preset can request 24 Mbps even when CLI auto cap is 12 Mbps.
        let s = q.set_manual(Some(24000), Some(60), Some(false));
        assert_eq!(s.bitrate_kbps, 24000);
        assert_eq!(s.fps, 60);
        assert!(q.manual);
        assert!(q.on_lag(500).is_none());
        // Still clamped at hard safety ceiling (40 Mbps).
        let s_max = q.set_manual(Some(99999), Some(999), Some(false));
        assert_eq!(s_max.bitrate_kbps, MANUAL_MAX_BITRATE_KBPS);
        assert_eq!(s_max.fps, 60);
        // Switching back to auto QoS clamps back to auto ceiling.
        let s_auto = q.set_manual(None, None, Some(true));
        assert!(!q.manual);
        assert_eq!(s_auto.bitrate_kbps, 12000);
    }
}
