//! End-to-end QoS, modelled on RustDesk `video_qos.rs` (algorithm
//! reference only, written from scratch) and extended in Stage 1 to be
//! BWE-first with lag/packet-loss fallback.
//!
//! Changes are applied hot via `Encoder::set_quality` / capture pacing --
//! the stream never restarts, so gear changes are invisible to the viewer.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QosState {
    pub bitrate_kbps: u32,
    pub fps: u32,
}

/// Structured reason for the most recent automatic downgrade decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DowngradeReason {
    /// Target bitrate capped by `min(max_bitrate, BWE * BWE_SAFETY_MARGIN)`.
    BweCap,
    /// Packet loss threshold triggered downgrade (severe immediate or sustained).
    PacketLoss,
    /// Sustained high viewer lag (not a single micro-spike with zero loss).
    SustainedLag,
    /// BWE unavailable/zero; fell back to legacy lag-based downgrade.
    LagFallback,
}

impl DowngradeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BweCap => "bwe_cap",
            Self::PacketLoss => "packet_loss",
            Self::SustainedLag => "sustained_lag",
            Self::LagFallback => "lag_fallback",
        }
    }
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
    last_reason: Option<DowngradeReason>,
    bwe_init_kbps: Option<u32>,
    bwe_samples: u32,
    bwe_proven: bool,
}

/// Hard safety ceiling for user-requested manual locked presets (40 Mbps).
pub const MANUAL_MAX_BITRATE_KBPS: u32 = 40_000;

/// Safety margin applied to sender BWE estimate when capping target bitrate.
/// Reserves 15% headroom for audio, DataChannel input, RTCP/TWCC, and IDR spikes.
pub const BWE_SAFETY_MARGIN: f32 = 0.85;
/// Ignore zero or uninitialized tiny BWE estimates (< 100 kbps) and fall back
/// to lag-based QoS instead of crushing bitrate to an unusable value.
pub const BWE_MIN_VALID_KBPS: u32 = 100;
/// Floor for the BWE-derived ceiling (see effective_ceiling hotfix note).
pub const BWE_CEILING_FLOOR_KBPS: u32 = 4_000;
/// Consecutive BWE samples required to prove a flat estimate that stayed near init.
pub const BWE_PROVE_SAMPLES: u32 = 5;

/// Packet loss (%) that counts as a moderate congestion sample.
pub const LOSS_BAD_PCT: f32 = 2.0;
/// Packet loss (%) that triggers an immediate step-down.
pub const LOSS_SEVERE_PCT: f32 = 5.0;

/// Lag above this (ms) counts as bad.
pub const LAG_BAD_MS: u32 = 80;
/// Lag above this (ms) triggers an immediate step-down ONLY when BWE is
/// unavailable or packet loss is present (prevents false downgrade on a lone
/// zero-loss lag spike during window dragging, as seen in the dell baseline).
pub const LAG_SEVERE_MS: u32 = 150;
/// Extreme receiver lag that still steps down despite healthy BWE/loss.
pub const LAG_EXTREME_MS: u32 = 600;
/// Lag below this (ms) counts as good enough to consider raising.
pub const LAG_GOOD_MS: u32 = 40;
/// Consecutive good samples required before raising bitrate/fps (~8s at 1Hz,
/// slightly more responsive than the Stage 0 value of 10).
pub const GOOD_STREAK_UP: u32 = 8;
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
            last_reason: None,
            bwe_init_kbps: None,
            bwe_samples: 0,
            bwe_proven: false,
        }
    }

    pub fn last_reason(&self) -> Option<DowngradeReason> {
        self.last_reason
    }

    pub fn last_reason_str(&self) -> Option<&'static str> {
        self.last_reason.map(DowngradeReason::as_str)
    }

    pub fn max_bitrate(&self) -> u32 {
        self.max_bitrate
    }

    /// Reset BWE anti-deadlock state when a new P2P session connects so a
    /// previous session's proven estimate cannot immediately clamp the new one.
    #[cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
    pub fn reset_bwe_state(&mut self) {
        self.bwe_init_kbps = None;
        self.bwe_samples = 0;
        self.bwe_proven = false;
    }

    /// Compute the effective auto-QoS bitrate ceiling given an optional BWE estimate (bps).
    /// Anti-deadlock: an unproved initial BWE estimate (still within ±5% of the first
    /// seen value and fewer than `BWE_PROVE_SAMPLES` samples observed) will NOT clamp
    /// the current target downward.
    fn effective_ceiling(&mut self, bwe_bps: Option<u64>) -> (u32, bool) {
        if let Some(bps) = bwe_bps {
            let bwe_kbps = (bps / 1000) as u32;
            if bwe_kbps >= BWE_MIN_VALID_KBPS {
                self.bwe_samples = self.bwe_samples.saturating_add(1);
                let init = *self.bwe_init_kbps.get_or_insert(bwe_kbps);
                if !self.bwe_proven {
                    let delta = bwe_kbps.abs_diff(init);
                    if delta * 20 > init || self.bwe_samples >= BWE_PROVE_SAMPLES {
                        self.bwe_proven = true;
                    } else {
                        return (self.max_bitrate, false);
                    }
                }
                // Hotfix 2026-12-29: BWE under-reads badly when the app is
                // sending far below capacity (static screen), spiralling the
                // target to the floor. Never let the BWE ceiling push the
                // target below BWE_CEILING_FLOOR_KBPS; lag/loss step-down
                // still protects genuinely weak links.
                let capped = ((bwe_kbps as f32) * BWE_SAFETY_MARGIN) as u32;
                let floored = capped.max(BWE_CEILING_FLOOR_KBPS.min(self.max_bitrate));
                return (floored.clamp(self.min_bitrate, self.max_bitrate), true);
            }
        }
        (self.max_bitrate, false)
    }

    /// Backward-compatible lag-only entry point (treats BWE as unavailable).
    pub fn on_lag(&mut self, lag_ms: u32) -> Option<QosState> {
        self.on_sample(lag_ms, None, None)
    }

    /// Stage 1 BWE-first QoS decision:
    /// - Target bitrate ceiling is `min(max_bitrate, bwe * 0.85)` when BWE is valid.
    /// - Packet loss (`>=5%` immediate, `>=2%` sustained) acts as congestion fallback.
    /// - Single zero-loss lag spike with valid BWE does NOT trigger downgrade;
    ///   sustained lag (`BAD_STREAK_DOWN` consecutive samples) does.
    /// - When BWE is unavailable/0, falls back cleanly to lag-based QoS.
    pub fn on_sample(
        &mut self,
        lag_ms: u32,
        bwe_bps: Option<u64>,
        loss_pct: Option<f32>,
    ) -> Option<QosState> {
        if self.manual {
            return None;
        }
        let (ceiling, has_bwe) = self.effective_ceiling(bwe_bps);
        let loss = loss_pct.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(0.0);

        // 1. Severe packet loss reacts immediately regardless of BWE.
        if loss >= LOSS_SEVERE_PCT {
            self.bad_streak = 0;
            self.good_streak = 0;
            return self.step_down(DowngradeReason::PacketLoss);
        }

        // 2. Enforce BWE safety ceiling when valid.
        if has_bwe && self.state.bitrate_kbps > ceiling {
            self.state.bitrate_kbps = ceiling.max(self.min_bitrate);
            self.bad_streak = 0;
            self.good_streak = 0;
            self.last_reason = Some(DowngradeReason::BweCap);
            return Some(self.state);
        }

        // 3. Moderate packet loss counts as congestion.
        if loss >= LOSS_BAD_PCT {
            self.bad_streak += 1;
            self.good_streak = 0;
            if self.bad_streak >= BAD_STREAK_DOWN {
                self.bad_streak = 0;
                return self.step_down(DowngradeReason::PacketLoss);
            }
            return None;
        }

        // 4. Lag fallback.
        if lag_ms > LAG_BAD_MS {
            self.bad_streak += 1;
            self.good_streak = 0;
            if has_bwe {
                // Receiver jitter-buffer lag with low loss is not congestion;
                // stepping bitrate/fps down makes frames sparser and lag worse.
                // Only extreme lag steps down.
                if lag_ms > LAG_EXTREME_MS && self.bad_streak >= BAD_STREAK_DOWN {
                    self.bad_streak = 0;
                    return self.step_down(DowngradeReason::SustainedLag);
                }
                return None;
            }
            // P2P with active net_feedback reporting clean loss (< 2%) but no
            // str0m BWE (NullPacer default): ignore transient single-sample
            // jitter spikes during IDR/window-drag, and only step down when
            // severe lag persists across BAD_STREAK_DOWN consecutive samples.
            let has_clean_loss = loss_pct.is_some_and(|v| v.is_finite() && v >= 0.0 && v < LOSS_BAD_PCT);
            if has_clean_loss {
                if lag_ms > LAG_SEVERE_MS && self.bad_streak >= BAD_STREAK_DOWN {
                    self.bad_streak = 0;
                    return self.step_down(DowngradeReason::SustainedLag);
                }
                return None;
            }
            // No valid BWE and no loss telemetry (WHEP relay / legacy viewer):
            // legacy fallback (immediate on severe >150ms, 3 samples moderate).
            if lag_ms > LAG_SEVERE_MS || self.bad_streak >= BAD_STREAK_DOWN {
                self.bad_streak = 0;
                return self.step_down(DowngradeReason::LagFallback);
            }
            return None;
        }

        // 5. Healthy sample -> steady recovery capped by `effective_ceiling`.
        if lag_ms < LAG_GOOD_MS && loss < LOSS_BAD_PCT {
            self.good_streak += 1;
            self.bad_streak = 0;
            if self.good_streak >= GOOD_STREAK_UP {
                self.good_streak = 0;
                return self.step_up(ceiling);
            }
            return None;
        }

        self.good_streak = 0;
        self.bad_streak = 0;
        None
    }

    fn step_down(&mut self, reason: DowngradeReason) -> Option<QosState> {
        // Bitrate first (fps cuts don't save bytes on a bitrate-controlled encoder).
        if self.state.bitrate_kbps > self.min_bitrate {
            self.state.bitrate_kbps =
                ((self.state.bitrate_kbps as f32 * 0.75) as u32).max(self.min_bitrate);
            self.last_reason = Some(reason);
            return Some(self.state);
        }
        if self.state.fps > self.min_fps {
            self.state.fps = (self.state.fps / 2).max(self.min_fps);
            self.last_reason = Some(reason);
            return Some(self.state);
        }
        None
    }

    fn step_up(&mut self, ceiling: u32) -> Option<QosState> {
        let cap = ceiling.max(self.min_bitrate);
        if self.state.fps < self.max_fps && self.state.bitrate_kbps >= cap / 2 {
            self.state.fps = (self.state.fps * 2).min(self.max_fps);
            self.last_reason = None;
            return Some(self.state);
        }
        if self.state.bitrate_kbps < cap {
            let grown = ((self.state.bitrate_kbps as f32 * 1.25) as u32)
                .max(self.state.bitrate_kbps.saturating_add(200));
            self.state.bitrate_kbps = grown.min(cap);
            self.last_reason = None;
            return Some(self.state);
        }
        if self.state.fps < self.max_fps {
            self.state.fps = (self.state.fps * 2).min(self.max_fps);
            self.last_reason = None;
            return Some(self.state);
        }
        None
    }

    /// Direct set (control channel / tests), clamped.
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
        self.last_reason = None;
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_lag_cuts_bitrate_first_when_bwe_unavailable() {
        let mut q = Qos::new(2000, 30, 2500, 60);
        assert!(q.on_lag(100).is_none());
        assert!(q.on_lag(100).is_none());
        let s = q.on_lag(100).unwrap();
        assert_eq!(s.bitrate_kbps, 1500);
        assert_eq!(s.fps, 30);
        assert_eq!(q.last_reason(), Some(DowngradeReason::LagFallback));
        // Severe lag (>150ms) cuts immediately on fallback path.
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
        assert_eq!(q.last_reason(), None);
    }

    #[test]
    fn unproved_initial_bwe_does_not_cap_target_until_proven() {
        let mut q = Qos::new(7600, 60, 12000, 60);
        // First 4 samples stuck at initial 4 Mbps must NOT cap 7.6 Mbps target.
        for _ in 0..(BWE_PROVE_SAMPLES - 1) {
            assert!(q.on_sample(25, Some(4_000_000), Some(0.0)).is_none());
            assert_eq!(q.state.bitrate_kbps, 7600);
        }
        // On the 5th sample proved -> cap would be 3400, floored to 4000 (hotfix).
        let s = q.on_sample(25, Some(4_000_000), Some(0.0)).unwrap();
        assert_eq!(s.bitrate_kbps, BWE_CEILING_FLOOR_KBPS);
        assert_eq!(q.last_reason(), Some(DowngradeReason::BweCap));
    }

    #[test]
    fn reset_bwe_state_rearms_anti_deadlock() {
        let mut q = Qos::new(7600, 60, 12000, 60);
        // Prove BWE via movement from 4M -> 6M.
        assert!(q.on_sample(25, Some(4_000_000), Some(0.0)).is_none());
        let s = q.on_sample(25, Some(6_000_000), Some(0.0)).unwrap();
        assert_eq!(s.bitrate_kbps, 5100);
        // Reconnect: reset state and raise target back to 7600.
        q.set_manual(Some(7600), Some(60), Some(true));
        q.reset_bwe_state();
        // Unproved initial 4 Mbps must not clamp again until proven.
        assert!(q.on_sample(25, Some(4_000_000), Some(0.0)).is_none());
        assert_eq!(q.state.bitrate_kbps, 7600);
    }

    #[test]
    fn bwe_caps_target_bitrate_with_safety_margin_once_moved() {
        let mut q = Qos::new(8000, 60, 12000, 60);
        // Initial 4 Mbps unproved.
        assert!(q.on_sample(25, Some(4_000_000), Some(0.0)).is_none());
        // Moves to 6 Mbps (>5% change) -> proven -> 6000 * 0.85 = 5100 kbps cap.
        let s = q.on_sample(25, Some(6_000_000), Some(0.0)).unwrap();
        assert_eq!(s.bitrate_kbps, 5100);
        assert_eq!(q.last_reason(), Some(DowngradeReason::BweCap));
    }

    #[test]
    fn single_lag_spike_with_zero_loss_and_valid_bwe_does_not_downgrade() {
        let mut q = Qos::new(7600, 60, 12000, 60);
        // Warm up / prove BWE (initial 4M -> 20M).
        assert!(q.on_sample(20, Some(4_000_000), Some(0.0)).is_none());
        assert!(q.on_sample(20, Some(20_000_000), Some(0.0)).is_none());
        // Simulate dell baseline: 103ms / 180ms lag spike with 0% loss and proven 20 Mbps BWE.
        assert!(q.on_sample(103, Some(20_000_000), Some(0.0)).is_none());
        assert!(q.on_sample(180, Some(20_000_000), Some(0.0)).is_none());
        // Sustained moderate lag with healthy BWE/loss does NOT downgrade (hotfix).
        assert!(q.on_sample(110, Some(20_000_000), Some(0.0)).is_none());
        assert_eq!(q.state.bitrate_kbps, 7600);
        // Extreme lag (>600ms) with bad streak already built still steps down.
        let s = q.on_sample(700, Some(20_000_000), Some(0.0)).unwrap();
        assert_eq!(s.bitrate_kbps, 5700);
        assert_eq!(q.last_reason(), Some(DowngradeReason::SustainedLag));
    }

    #[test]
    fn severe_packet_loss_downgrades_immediately() {
        let mut q = Qos::new(8000, 60, 12000, 60);
        let s = q.on_sample(20, Some(20_000_000), Some(6.0)).unwrap();
        assert_eq!(s.bitrate_kbps, 6000);
        assert_eq!(q.last_reason(), Some(DowngradeReason::PacketLoss));
    }

    #[test]
    fn zero_bwe_is_ignored_and_does_not_crush_bitrate() {
        let mut q = Qos::new(6000, 60, 12000, 60);
        assert!(q.on_sample(20, Some(0), Some(0.0)).is_none());
        assert_eq!(q.state.bitrate_kbps, 6000);
    }

    #[test]
    fn step_up_respects_bwe_ceiling() {
        let mut q = Qos::new(2000, 30, 12000, 60);
        // 3 Mbps BWE -> cap 2550 kbps
        for _ in 0..(GOOD_STREAK_UP - 1) {
            let _ = q.on_sample(20, Some(3_000_000), Some(0.0));
        }
        let s = q.on_sample(20, Some(3_000_000), Some(0.0)).unwrap();
        assert!(s.bitrate_kbps <= 2550);
    }

    #[test]
    fn zero_loss_p2p_without_bwe_ignores_single_lag_spike_but_steps_down_on_sustained_severe_lag() {
        let mut q = Qos::new(8000, 60, 12000, 60);
        // Single severe lag spike with 0% loss (e.g. IDR/window-drag) must NOT downgrade immediately.
        assert!(q.on_sample(180, None, Some(0.0)).is_none());
        assert_eq!(q.state.bitrate_kbps, 8000);
        assert!(q.on_sample(180, None, Some(0.0)).is_none());
        assert_eq!(q.state.bitrate_kbps, 8000);
        // 3 consecutive severe lag samples (>150ms) step down cleanly.
        let s = q.on_sample(180, None, Some(0.0)).unwrap();
        assert_eq!(s.bitrate_kbps, 6000);
        assert_eq!(q.last_reason(), Some(DowngradeReason::SustainedLag));
    }

    #[test]
    fn manual_unlocks_above_legacy_12m_auto_cap() {
        let mut q = Qos::new(2500, 30, 12000, 60);
        let s = q.set_manual(Some(24000), Some(60), Some(false));
        assert_eq!(s.bitrate_kbps, 24000);
        assert_eq!(s.fps, 60);
        assert!(q.manual);
        assert!(q.on_sample(500, Some(1_000_000), Some(20.0)).is_none());
        let s_max = q.set_manual(Some(99999), Some(999), Some(false));
        assert_eq!(s_max.bitrate_kbps, MANUAL_MAX_BITRATE_KBPS);
        assert_eq!(s_max.fps, 60);
        let s_auto = q.set_manual(None, None, Some(true));
        assert!(!q.manual);
        assert_eq!(s_auto.bitrate_kbps, 12000);
    }
}
